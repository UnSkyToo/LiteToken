//! Copy a single committed SQLite snapshot, including any frames still in WAL.
//! Restore is scheduled while running and consumed once under the startup lock.
use super::{
    ReportReader,
    analysis::{Dimension, Selection},
    schema,
};
use crate::domain::Query;
use crate::i18n::t;
use crate::ingestion::file_id;
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use siphasher::sip::SipHasher24;
use std::{
    fs::{self, File},
    hash::Hasher,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempPath};

const JOURNALS: [&str; 3] = ["-wal", "-shm", "-journal"];
const MARKER: &str = "LiteToken-restore-v1 ";

fn io_error(error: io::Error) -> String {
    t::backup_io(error)
}

fn db_error(error: rusqlite::Error) -> String {
    t::db_io(error)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn marker(live_db: &Path) -> PathBuf {
    sibling(live_db, ".restore-pending")
}

fn available(path: &Path) -> Result<(), String> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
        Ok(_) => Err(t::exists(path.display())),
    }
}

fn standalone(path: &Path) -> Result<(), String> {
    for suffix in JOURNALS {
        available(&sibling(path, suffix))?;
    }
    Ok(())
}

fn publish(file: TempPath, destination: &Path) -> Result<(), String> {
    standalone(destination)?;
    file.persist_noclobber(destination)
        .map_err(|e| match e.error.kind() {
            // Some Windows path errors mask a collision. Never retry with overwrite.
            kind if kind == io::ErrorKind::AlreadyExists
                || destination.symlink_metadata().is_ok() =>
            {
                t::exists(destination.display())
            }
            _ => io_error(e.error),
        })
}

// Opening without SQLITE_OPEN_URI prevents a filename from supplying SQLite flags.
fn open(path: &Path, flags: OpenFlags) -> Result<Connection, String> {
    let db = Connection::open_with_flags(path, flags).map_err(db_error)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(db_error)?;
    Ok(db)
}

// One step pins one snapshot even with a concurrent writer. SQLite owns the
// destination transaction and rolls back unfinished copies on finish/drop.
fn copy(source: &Connection, dest: &mut Connection) -> Result<(), String> {
    let backup = Backup::new(source, dest).map_err(db_error)?;
    match backup.step(-1).map_err(db_error)? {
        StepResult::Done => Ok(()),
        _ => Err(t::db_busy().into()),
    }
}

fn check_format(db: &Connection) -> Result<(), String> {
    schema::require_current(db).map_err(|error| {
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::SchemaChanged) {
            t::backup_version(schema::VERSION)
        } else {
            db_error(error)
        }
    })
}

fn integrity(db: &Connection) -> Result<(), String> {
    let result: String = db
        .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))
        .map_err(db_error)?;
    if result != "ok"
        || db
            .prepare("PRAGMA foreign_key_check")
            .map_err(db_error)?
            .exists([])
            .map_err(db_error)?
    {
        return Err(t::integrity_error().into());
    }
    Ok(())
}

fn validate_schema(db: &Connection) -> Result<(), String> {
    schema::require_layout(db).map_err(|_| t::invalid_database().to_owned())
}

fn validate(db: &Connection) -> Result<(), String> {
    check_format(db)?;
    validate_schema(db)?;
    integrity(db)?;
    // SQLite's integrity_check permits text in non-STRICT integer columns.
    let invalid = db
        .query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM report_version WHERE singleton=1
            AND typeof(database_id)='integer' AND typeof(generation)='integer')
         OR EXISTS (SELECT 1 FROM sync_cursors WHERE typeof(byte_offset)<>'integer'
             OR byte_offset<0 OR typeof(state)<>'text' OR typeof(guard)<>'text'
             OR typeof(cursor_key)<>'text')
         OR EXISTS (SELECT 1 FROM usage_events WHERE typeof(timestamp)<>'integer'
             OR timestamp NOT BETWEEN ?1 AND ?2
             OR typeof(source)<>'text' OR typeof(event_key)<>'text'
             OR typeof(model) NOT IN ('text','null')
             OR typeof(source_revision) NOT IN ('integer','null')
             OR typeof(input_tokens) NOT IN ('integer','null')
             OR typeof(output_tokens) NOT IN ('integer','null')
             OR typeof(total_tokens) NOT IN ('integer','null')
             OR typeof(cache_read_tokens) NOT IN ('integer','null')
             OR typeof(cache_write_tokens) NOT IN ('integer','null')
             OR typeof(cache_write_extended_tokens) NOT IN ('integer','null'))
         OR EXISTS (
             WITH RECURSIVE rooted(layer) AS (
                SELECT layer_key FROM gemini_parents p
                WHERE NOT EXISTS (SELECT 1 FROM gemini_parents WHERE layer_key=p.parent_key)
                UNION ALL
                SELECT layer_key FROM gemini_parents JOIN rooted ON parent_key=layer
             )
             SELECT 1 FROM gemini_parents WHERE layer_key NOT IN rooted
         )",
            [
                chrono::DateTime::<chrono::Utc>::MIN_UTC.timestamp(),
                chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp(),
            ],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db_error)?;
    if invalid {
        return Err(t::incomplete_database().into());
    }
    let mut statement = db
        .prepare("SELECT cursor_key,byte_offset,state,guard FROM sync_cursors")
        .map_err(db_error)?;
    let mut cursors = statement.query([]).map_err(db_error)?;
    while let Some(row) = cursors.next().map_err(db_error)? {
        let cursor = crate::domain::Cursor {
            offset: row.get::<_, i64>(1).map_err(db_error)? as u64,
            state: row.get(2).map_err(db_error)?,
            guard: row.get(3).map_err(db_error)?,
        };
        let key = row
            .get_ref(0)
            .map_err(db_error)?
            .as_str()
            .map_err(|_| t::bad_cursor())?;
        if !crate::ingestion::cursor::valid_cursor(key, &cursor)
            || (key.starts_with("opencode:")
                && cursor.guard.starts_with("sqlite:")
                && !super::Store::valid_opencode_origins(db, key, &cursor).map_err(db_error)?)
        {
            return Err(t::bad_cursor().into());
        }
    }
    validate_attribution(db)?;
    let mut costs = db
        .prepare(
            "SELECT recorded_cost_units FROM usage_events WHERE recorded_cost_units IS NOT NULL
             UNION ALL SELECT recorded_cost_units FROM opencode_observations WHERE recorded_cost_units IS NOT NULL",
        )
        .map_err(db_error)?;
    let mut rows = costs.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let cost = row.get_ref(0).map_err(db_error)?;
        if cost
            .as_str()
            .ok()
            .and_then(|value| value.parse::<u128>().ok())
            .is_none()
        {
            return Err(t::invalid_amount().into());
        }
    }
    Ok(())
}

// These relations are maintained by the writer and retirement triggers, not
// by SQLite foreign keys. A well-formed database can still contain bad links
// or non-text values in its non-STRICT identifier columns.
fn validate_attribution(db: &Connection) -> Result<(), String> {
    let invalid = t::invalid_attribution();
    let mut stmt = db
        .prepare(
            "SELECT session_key,directory_key,
                typeof(source)='text' AND source<>'' AND typeof(event_key)='text' AND event_key<>''
                AND EXISTS (SELECT 1 FROM usage_events u
                            WHERE u.source=a.source AND u.event_key=a.event_key)
         FROM event_attribution a
         UNION ALL
         SELECT session_key,directory_key,
                typeof(file_key)='text' AND file_key<>'' AND typeof(event_key)='text' AND event_key<>''
                AND (session_key<>'' OR directory_key IS NULL)
                AND EXISTS (SELECT 1 FROM gemini_heads h WHERE h.file_key=g.file_key)
                AND EXISTS (SELECT 1 FROM usage_events u WHERE u.source='gemini' AND u.event_key=g.event_key)
         FROM gemini_attribution g
         UNION ALL
         SELECT project_key,directory_key,project_key<>'' AND directory_key<>''
                AND typeof(path_key)='text' AND path_key<>'' AND
                EXISTS (SELECT 1 FROM gemini_locations l WHERE l.path_key=m.path_key)
         FROM gemini_project_markers m
         UNION ALL
         SELECT session_key,directory_key,session_key<>'' AND directory_key<>'' AND
                EXISTS (SELECT 1 FROM event_attribution a WHERE a.source='agy'
                        AND a.session_key<>'' AND a.session_key=w.session_key)
         FROM antigravity_workspaces w
         UNION ALL
         SELECT session_key,directory_key,
                typeof(event_key)='text' AND event_key<>'' AND typeof(origin)='text' AND origin<>''
                AND CASE pending
                    WHEN 0 THEN EXISTS (SELECT 1 FROM claude_observations o
                        WHERE o.event_key=c.event_key AND o.origin=c.origin)
                    WHEN 1 THEN EXISTS (SELECT 1 FROM claude_pending p
                        WHERE p.event_key=c.event_key AND p.origin=c.origin)
                    ELSE 0 END
         FROM claude_attribution c
         UNION ALL
         SELECT session_key,directory_key,
                typeof(observation_key)='text' AND observation_key<>'' AND (
                    EXISTS (SELECT 1 FROM codex_response_observations o
                            WHERE o.observation_key=x.observation_key)
                    OR (observation_key GLOB 'response:*' AND EXISTS (
                        SELECT 1 FROM usage_events u
                        WHERE u.source='codex' AND u.event_key=x.observation_key)))
         FROM codex_attribution x
         UNION ALL
         SELECT session_key,directory_key,
                typeof(session_key)='text' AND session_key<>'' AND typeof(directory_key)='text'
         FROM codex_directory_context
         UNION ALL
         SELECT session_key,directory_key,session_key<>'' AND typeof(turn_key)='text'
             AND length(turn_key)=32 AND turn_key NOT GLOB '*[^0-9a-f]*'
         FROM codex_turn_context
         UNION ALL
         SELECT session_key,directory_key,session_key<>'' AND typeof(link_key)='text'
             AND length(link_key)=32 AND link_key NOT GLOB '*[^0-9a-f]*'
             AND ((kind=2 AND event_key GLOB 'snapshot:*') OR (kind=3 AND event_key GLOB 'response:*'))
             AND EXISTS(SELECT 1 FROM codex_inference_files f WHERE f.cursor_key=h.cursor_key)
             AND EXISTS(SELECT 1 FROM usage_events u WHERE u.source='codex' AND u.event_key=h.event_key)
         FROM codex_inference_events h
         UNION ALL
         SELECT stamp,NULL,stamp<>'' AND cursor_key GLOB 'codex:*'
             AND EXISTS(SELECT 1 FROM sync_cursors c WHERE c.cursor_key=f.cursor_key)
         FROM codex_inference_files f
         UNION ALL
         SELECT session_key,directory_key,session_key<>'' AND directory_key<>'' AND
             ((kind=4 AND (event_key GLOB 'response:36:*' OR event_key GLOB 'snapshot:36:*'))
              OR (kind=5 AND event_key GLOB 'snapshot:36:*')
              OR (kind=6 AND (event_key GLOB 'response:36:*' OR event_key GLOB 'snapshot:36:*')))
             AND EXISTS(SELECT 1 FROM usage_events u WHERE u.source='codex' AND u.event_key=h.event_key)
         FROM codex_recovery h
         UNION ALL
         SELECT session_key,directory_key,session_key<>'' AND directory_key<>''
            AND typeof(proof)='text' AND length(proof)=32 AND proof NOT GLOB '*[^0-9a-f]*'
            AND typeof(children)='integer' AND children>0 AND confirmed IN (0,1)
            AND EXISTS(SELECT 1 FROM codex_recovery h WHERE h.kind=6 AND h.session_key=r.session_key AND h.directory_key=r.directory_key)
         FROM codex_review r
         UNION ALL
         SELECT session_key,directory_key,session_key<>'' AND directory_key<>''
            AND typeof(proof)='text' AND length(proof)=32 AND proof NOT GLOB '*[^0-9a-f]*'
            AND typeof(children)='integer' AND children>0
         FROM codex_suspended_reviews",
        )
        .map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let mut present = false;
        for column in [0, 1] {
            let Some(value) = row
                .get_ref(column)
                .map_err(db_error)?
                .as_str_or_null()
                .map_err(|_| invalid)?
            else {
                continue;
            };
            // Empty means conflicting evidence. Known IDs are the canonical
            // 128-bit lowercase hex produced by domain::fingerprint.
            if !value.is_empty()
                && (value.len() != 32
                    || !value
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            {
                return Err(invalid.into());
            }
            present = true;
        }
        if !present || !row.get::<_, bool>(2).map_err(db_error)? {
            return Err(invalid.into());
        }
    }
    Ok(())
}

// Run the real report and both drill-down queries once during background
// staging. The startup path verifies the checksum and the same row contracts.
fn check_restore_reports(reader: &ReportReader) -> Result<(), String> {
    let invalid = t::invalid_report();
    let query = Query::default();
    let (version, report) = reader
        .report_interruptible(&query, false, || false)
        .map_err(|_| invalid)?
        .ok_or(invalid)?;
    for dimension in [Dimension::Session, Dimension::Directory] {
        let selection = Selection {
            dimension,
            ..Selection::default()
        };
        let groups = reader
            .analysis(&query, version, &selection, || false)
            .map_err(|_| invalid)?
            .ok_or(invalid)?;
        if groups.stale || groups.matched != report.totals {
            return Err(invalid.into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Snapshot {
    Backup,
    Restore,
    Safety,
}

fn snapshot(source: &Path, directory: &Path, purpose: Snapshot) -> Result<TempPath, String> {
    let file = NamedTempFile::new_in(directory)
        .map_err(io_error)?
        .into_temp_path();
    let mut dest = open(&file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    {
        let db = open(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.execute_batch("BEGIN").map_err(db_error)?;
        check_format(&db)?;
        copy(&db, &mut dest)?;
    }
    prepare_snapshot(file, dest, purpose)
}

// SQLite can create -wal/-shm even on a read-only connection to a closed
// WAL-mode file. Deny writers and deletion while copying a standalone source,
// then let SQLite initialize its WAL only in our private directory.
#[cfg(windows)]
fn external_snapshot(source: &Path, directory: &Path) -> Result<TempPath, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    if sibling(source, "-wal").is_file() && sibling(source, "-shm").is_file() {
        return snapshot(source, directory, Snapshot::Restore);
    }
    let mut input = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(source)
        .map_err(io_error)?;
    standalone(source)?;
    let mut file = NamedTempFile::new_in(directory).map_err(io_error)?;
    io::copy(&mut input, &mut file).map_err(io_error)?;
    file.as_file().sync_all().map_err(io_error)?;
    let path = file.into_temp_path();
    let dest = open(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    prepare_snapshot(path, dest, Snapshot::Restore)
}

fn prepare_snapshot(
    file: TempPath,
    mut dest: Connection,
    purpose: Snapshot,
) -> Result<TempPath, String> {
    if purpose == Snapshot::Safety {
        check_format(&dest)?;
        validate_schema(&dest)?;
        integrity(&dest)?;
    } else {
        validate(&dest)?;
    }
    let mode: String = dest
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .map_err(db_error)?;
    if mode != "delete" {
        return Err(t::snapshot_failed().into());
    }
    if purpose == Snapshot::Restore {
        // A matching pricing policy cannot prove cached hours are complete.
        // Readers fall back to events until the writer rebuilds the projection.
        let tx = dest.transaction().map_err(db_error)?;
        tx.execute_batch(
            "DELETE FROM report_policy; DELETE FROM report_hourly; DELETE FROM report_overview; DELETE FROM report_dirty;
             DELETE FROM report_price_ranges; DELETE FROM report_owners;",
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        let reader = ReportReader::from_connection(dest);
        check_restore_reports(&reader)?;
        dest = reader.connection;
    }
    dest.close().map_err(|(_, e)| db_error(e))?;
    standalone(&file)?;
    Ok(file)
}

fn directory(path: &Path) -> Result<&Path, String> {
    match path.parent() {
        Some(dir) if dir.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(dir) => Ok(dir),
        None => Err(t::full_name().into()),
    }
}

/// Create a portable SQLite file without overwriting an existing destination.
pub fn create(live_db: &Path, destination: &Path) -> Result<(), String> {
    available(destination)?;
    standalone(destination)?;
    let dir = directory(destination)?;
    if dir.canonicalize().map_err(io_error)?
        == directory(live_db)?.canonicalize().map_err(io_error)?
    {
        let name = destination
            .file_name()
            .ok_or(t::full_name())?
            .to_string_lossy();
        let reserved = JOURNALS.into_iter().chain([".restore-pending"]).any(|s| {
            sibling(live_db, s)
                .file_name()
                .is_some_and(|n| name.eq_ignore_ascii_case(&n.to_string_lossy()))
        });
        if reserved {
            return Err(t::reserved_name().into());
        }
    }
    publish(snapshot(live_db, dir, Snapshot::Backup)?, destination)
}

// This checksum binds the request to the exact staged bytes, including records
// outside the report. It is a local change detector, not an authenticity claim.
fn checksum(path: &Path) -> Result<u64, String> {
    let mut reader = BufReader::new(File::open(path).map_err(io_error)?);
    let mut digest = SipHasher24::new();
    // A second staging of identical bytes should not conflict with a prior
    // copy orphaned by interruption between publishing the file and request.
    digest.write(
        file_id(reader.get_ref())
            .ok_or(t::file_id_error())?
            .as_bytes(),
    );
    loop {
        let bytes = reader.fill_buf().map_err(io_error)?;
        if bytes.is_empty() {
            return Ok(digest.finish());
        }
        digest.write(bytes);
        let len = bytes.len();
        reader.consume(len);
    }
}

fn staged(live_db: &Path, hash: u64) -> PathBuf {
    sibling(live_db, &format!(".restore-{hash:016x}.sqlite3"))
}

/// Only the isolated copy is prepared for restore. No path supplied by the user is stored.
pub fn stage_restore(live_db: &Path, source: &Path) -> Result<(), String> {
    available(&marker(live_db))?;
    if live_db.try_exists().map_err(io_error)? {
        let identity = |path: &Path| {
            file_id(&File::open(path).map_err(io_error)?)
                .ok_or_else(|| t::file_id_error().to_owned())
        };
        if identity(live_db)? == identity(source)? {
            return Err(t::restore_live().into());
        }
    }
    let dir = directory(live_db)?;
    #[cfg(windows)]
    let file = external_snapshot(source, dir)?;
    #[cfg(not(windows))]
    let file = snapshot(source, dir, Snapshot::Restore)?;
    let hash = checksum(&file)?;
    let mut request = NamedTempFile::new_in(dir).map_err(io_error)?;
    write!(request, "{MARKER}{hash:016x}").map_err(io_error)?;
    request.as_file().sync_all().map_err(io_error)?;
    let path = staged(live_db, hash);
    publish(file, &path)?;
    if let Err(error) = request.persist_noclobber(marker(live_db)) {
        let _ = fs::remove_file(path);
        return Err(io_error(error.error));
    }
    Ok(())
}

pub fn pending(live_db: &Path) -> bool {
    marker(live_db).is_file()
}

// Remove the marker before touching the live database. A crash can leave an
// inert temporary file, never a second restore on top of a later import.
fn take_pending(live_db: &Path) -> Result<Option<TempPath>, String> {
    let request = marker(live_db);
    if !request.try_exists().map_err(io_error)? {
        return Ok(None);
    }
    let invalid = t::restore_invalid();
    let metadata = request.symlink_metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(invalid.into());
    }
    let hash = if metadata.len() == (MARKER.len() + 16) as u64 {
        let bytes = fs::read(&request).map_err(io_error)?;
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(|s| s.strip_prefix(MARKER))
            .and_then(|s| u64::from_str_radix(s, 16).ok())
    } else {
        None
    };
    let Some(hash) = hash else {
        // Quarantine an unrecognized file without overwriting another backup
        // or letting a malformed request prevent all future restores.
        let path = tempfile::Builder::new()
            .prefix("invalid-restore-")
            .tempfile_in(directory(live_db)?)
            .map_err(io_error)?
            .into_temp_path()
            .keep()
            .map_err(|e| io_error(e.error))?;
        fs::rename(request, &path).map_err(io_error)?;
        return Err(t::restore_kept(invalid, path.display()));
    };
    fs::remove_file(request).map_err(io_error)?;
    let path = staged(live_db, hash);
    if !path.symlink_metadata().map_err(io_error)?.is_file() || checksum(&path)? != hash {
        return Err(t::restore_invalid().into());
    }
    TempPath::try_from_path(path).map(Some).map_err(io_error)
}

pub fn cancel(live_db: &Path) -> Result<(), String> {
    if let Some(file) = take_pending(live_db)? {
        file.close().map_err(io_error)?;
    }
    Ok(())
}

/// Call once under the single-instance lock, before opening any store. Returns
/// the safety copy if a previous database existed. None also covers first use.
pub fn apply_pending(live_db: &Path) -> Result<Option<PathBuf>, String> {
    let Some(file) = take_pending(live_db)? else {
        return Ok(None);
    };
    standalone(&file)?;
    let source = open(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.execute_batch("BEGIN").map_err(db_error)?;
    validate(&source)?;
    if !live_db.try_exists().map_err(io_error)? {
        drop(source);
        publish(file, live_db)?;
        return Ok(None);
    }
    let previous = sibling(
        live_db,
        &format!(
            ".before-{}.sqlite3",
            chrono::Local::now().format("%Y%m%d-%H%M%S-%f")
        ),
    );
    let original = snapshot(live_db, directory(live_db)?, Snapshot::Safety)?;
    publish(original, &previous)?;
    let mut dest = open(live_db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    copy(&source, &mut dest)?;
    Ok(Some(previous))
}

#[cfg(test)]
mod tests;
