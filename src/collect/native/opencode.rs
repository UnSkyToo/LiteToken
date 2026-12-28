use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;

use siphasher::sip128::{Hasher128, SipHasher24};
use std::hash::{Hash, Hasher};

use super::{
    BATCH_BYTES, BATCH_EVENTS, Batch, Format, ScanError, SourceStats, archive_stamp,
    complete_file_result, disjoint_tokens, file_key, home, import, metadata, nonempty_env,
    usable_model, visit_directory,
};
use crate::adapters::ParseError;
use crate::domain::{Cursor, Source, Tokens, UsageEvent, fingerprint};
use crate::ingestion::{Attribution, IngestEvent, scoped_key};
use crate::store::Store;

mod directories;
mod prefetch;
mod wal;
pub(in crate::collect) use directories::directory_paths;
pub(in crate::collect) use prefetch::{Prefetch, prefetch};
#[cfg(test)]
mod directory_tests;

const MAX_MESSAGE_BYTES: usize = super::super::MAX_LINE;
// Only the non-billable metadata check may stream beyond the normal message
// budget. Never deserialize large messages into usage or attribution objects.
const MAX_INSPECTION_BYTES: u64 = 64 * 1024 * 1024;

fn roots(configured: &str) -> Vec<PathBuf> {
    let data = nonempty_env("XDG_DATA_HOME")
        .filter(|path| path.is_absolute())
        .or_else(|| home().map(|home| home.join(".local").join("share")))
        .map(|root| root.join("opencode"));
    let explicit = if !configured.is_empty() {
        Some(PathBuf::from(configured))
    } else {
        nonempty_env("OPENCODE_DB").and_then(|path| {
            if path == Path::new(":memory:") {
                None
            } else if path.is_absolute() {
                Some(path)
            } else {
                data.as_ref().map(|root| root.join(path))
            }
        })
    };
    explicit.or(data).into_iter().collect()
}

fn databases(root: &Path, stats: &mut SourceStats) -> std::io::Result<Vec<PathBuf>> {
    let mut databases = Vec::new();
    for file in fs::read_dir(root)? {
        let Ok(file) = file else {
            stats.io_errors += 1;
            continue;
        };
        let name = file.file_name();
        let name = name.to_string_lossy();
        if (name.as_ref() == "opencode.db"
            || (name.starts_with("opencode-") && name.ends_with(".db")))
            && file.file_type().is_ok_and(|kind| kind.is_file())
        {
            databases.push(file.path());
        }
    }
    databases.sort();
    Ok(databases)
}

fn is_json(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn message_root(root: &Path, configured: &str, databases: &[PathBuf]) -> PathBuf {
    let messages = root.join("storage").join("message");
    if messages.is_dir() || configured.is_empty() || !databases.is_empty() {
        return messages;
    }
    let direct = root.join("message");
    if direct.is_dir() {
        direct
    } else {
        root.to_owned()
    }
}

pub(super) fn sync(
    configured: &str,
    store: &mut Store,
    stats: &mut SourceStats,
    watch: &mut Option<WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    let roots = roots(configured);
    let mut active = watch.take();
    let mut seen_db = false;
    stats.record_roots(&roots);
    for root in roots {
        let Some(info) = metadata(&root, stats) else {
            continue;
        };
        stats.found = true;
        if info.is_file() {
            if is_json(&root) {
                import(
                    Source::OpenCode,
                    Format::OpenCodeJson,
                    &root,
                    store,
                    stats,
                    progress,
                )?;
            } else {
                import_database(&root, store, stats, &mut active, progress)?;
                seen_db = true;
            }
        } else if info.is_dir() {
            let Ok(databases) = databases(&root, stats) else {
                stats.io_errors += 1;
                continue;
            };
            let messages = message_root(&root, configured, &databases);
            if messages.is_dir() {
                let mut discover = |entry: PathBuf, stats: &mut SourceStats| {
                    if is_json(&entry) {
                        import(
                            Source::OpenCode,
                            Format::OpenCodeJson,
                            &entry,
                            store,
                            stats,
                            progress,
                        )?;
                    }
                    Ok(())
                };
                visit_directory(&messages, stats, &mut discover)?;
            }
            for path in databases {
                import_database(&path, store, stats, &mut active, progress)?;
                seen_db = true;
            }
        }
    }
    stats.conflicts = store.opencode_conflicts()?;
    if seen_db && stats.io_errors == 0 && stats.skipped == 0 {
        *watch = active;
    }
    Ok(())
}

fn import_database(
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    watch: &mut Option<WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    stats.files += 1;
    let key = file_key(Source::OpenCode, path);
    let saved = store.cursor(&key)?;
    let result = scan_database(
        path,
        saved.as_ref(),
        stats,
        watch,
        progress,
        |cursor, events| write_batch(store, &key, cursor, events).map_err(ScanError::Database),
    );
    complete_file_result(result, stats)
}

type Messages = Vec<(IngestEvent, u8)>;

fn write_batch(
    store: &mut Store,
    key: &str,
    cursor: &Cursor,
    events: &[(IngestEvent, u8)],
) -> rusqlite::Result<usize> {
    let batch = store.begin_batch()?;
    let changes = batch.write_opencode(key, events)?;
    batch.commit(key, cursor)?;
    Ok(changes)
}

// data_version is comparable only on the same connection. Keep at most
// one read-only connection to an already live WAL, with no open transaction.
// The version catches commits of previously uncommitted WAL pages. File
// stamps separately invalidate replacements and non-SQLite writes.
pub(in crate::collect) struct WalWatch {
    db: crate::external_db::ExternalDb,
    key: String,
    guard: String,
    identity: wal::Identity,
    kv: Option<wal::KvProof>,
    version: i64,
}

impl WalWatch {
    fn reusable(&mut self, path: &Path, stamp: &str, identity: &wal::Identity) -> bool {
        let Some(current) = version(&self.db) else {
            return false;
        };
        if current == self.version {
            return self.guard == stamp && *identity == self.identity;
        }
        // Verify only small, uninterrupted runs of commits confined to
        // existing kv leaf pages. Any ambiguity takes the message path.
        if !self.identity.same_files(identity)
            || self
                .kv
                .as_mut()
                .and_then(|kv| kv.advance(&self.db, path, current))
                .is_none()
        {
            return false;
        }
        self.version = current;
        true
    }
}

fn version(db: &Connection) -> Option<i64> {
    db.query_row("PRAGMA main.data_version", [], |r| r.get(0))
        .ok()
}

fn database_stamp(path: &Path) -> std::io::Result<String> {
    let base = archive_stamp(&File::open(path)?)?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = match File::open(wal) {
        Ok(file) => archive_stamp(&file)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    Ok(format!("sqlite:{base}:{wal}"))
}

fn table(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

fn open_database(
    path: &Path,
    timeout: Option<std::time::Duration>,
) -> rusqlite::Result<crate::external_db::ExternalDb> {
    let db = crate::external_db::open(path)?;
    if let Some(timeout) = timeout {
        db.busy_timeout(timeout)?;
    }
    db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-2048; BEGIN;",
    )?;
    Ok(db)
}

/// Scan only the ID index. Fetch a title only if its source-scoped fingerprint
/// is on the requested page. Never consult message bodies for a name.
pub(in crate::collect) fn session_titles(
    configured: &str,
    wanted: &BTreeSet<&str>,
    mut offer: impl FnMut(&str, &str, Option<i64>, bool),
    mut should_yield: impl FnMut() -> bool,
) {
    if wanted.is_empty() || should_yield() {
        return;
    }
    for root in roots(configured.trim()) {
        let paths = if root.is_dir() {
            databases(&root, &mut SourceStats::default()).unwrap_or_default()
        } else if !is_json(&root) && root.is_file() {
            vec![root]
        } else {
            continue;
        };
        for path in paths {
            if should_yield() {
                return;
            }
            let Ok(db) = open_database(&path, Some(std::time::Duration::ZERO)) else {
                continue;
            };
            // Each layout can be missing or damaged independently.
            for (name, v2) in [("session", false), ("session_v2", true)] {
                if should_yield() {
                    return;
                }
                let _ = read_titles(
                    &db,
                    name,
                    wanted,
                    &mut should_yield,
                    |key, title, updated| offer(key, title, updated, v2),
                );
            }
        }
    }
}

fn read_titles(
    db: &Connection,
    name: &'static str,
    wanted: &BTreeSet<&str>,
    should_yield: &mut impl FnMut() -> bool,
    mut offer: impl FnMut(&str, &str, Option<i64>),
) -> rusqlite::Result<()> {
    if !table(db, name)? {
        return Ok(());
    }
    let mut ids = db.prepare(&format!("SELECT id FROM {name}"))?;
    let mut title = db
        .prepare(&format!(
            "SELECT title,time_updated FROM {name} WHERE id=?1"
        ))
        .or_else(|_| db.prepare(&format!("SELECT title,NULL FROM {name} WHERE id=?1")))?;
    let mut rows = ids.query([])?;
    while let Some(row) = rows.next()? {
        if should_yield() {
            break;
        }
        let Ok(id) = row.get_ref(0)?.as_str() else {
            continue;
        };
        let key = fingerprint(Source::OpenCode, "session", id);
        if wanted.contains(key.as_str()) {
            let _ = title.query_row([id], |row| {
                if let Ok(value) = row.get_ref(0)?.as_str() {
                    offer(&key, value, row.get(1).ok());
                }
                Ok(())
            });
        }
    }
    Ok(())
}

// octet_length reads the column size without materializing a long text value.
// Only expose a blob locator for ordinary rowid tables with an unshadowed alias.
fn v1_query(db: &Connection) -> String {
    let has_rowid = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main'
           AND name='message' AND type='table' AND wr=0)
           AND NOT EXISTS(SELECT 1 FROM pragma_table_xinfo('message') WHERE name='_rowid_' COLLATE NOCASE)",
        [], |row| row.get(0),
    ).unwrap_or(false);
    let locator = if has_rowid {
        "CASE WHEN octet_length(data)>?1 AND typeof(data)='text' THEN _rowid_ END"
    } else {
        "NULL"
    };
    format!(
        "SELECT id, session_id, time_created, time_updated, NULL AS kind,
        CASE WHEN octet_length(data)<=?1 THEN data END AS body, 1 AS layout,
        {locator} AS oversized_row FROM message"
    )
}

const V2: &str = "SELECT id, session_id, time_created, time_updated, type AS kind,
    CASE WHEN octet_length(data)<=?1 THEN data END AS body, 2 AS layout, NULL AS oversized_row
    FROM session_message WHERE type IN ('assistant','compaction')";

// Check a complete JSON document, not a prefix or a substring in user content.
// serde skips unrelated strings and arrays without retaining their contents.
#[derive(Deserialize)]
struct MessageMetadata {
    role: Option<String>,
    #[serde(alias = "usage")]
    tokens: Option<IgnoredAny>,
    cost: Option<IgnoredAny>,
    message: Option<Box<MessageMetadata>>,
}

fn non_usage_message(reader: impl Read, length: u64) -> bool {
    if length > MAX_INSPECTION_BYTES {
        return false;
    }
    let Ok(outer) = serde_json::from_reader::<_, MessageMetadata>(reader) else {
        return false;
    };
    let value = outer.message.as_deref().unwrap_or(&outer);
    value.role.as_deref() == Some("user")
        && outer.role.as_deref().is_none_or(|r| r == "user")
        && value.message.is_none()
        && outer.tokens.is_none()
        && outer.cost.is_none()
        && value.tokens.is_none()
        && value.cost.is_none()
}

// Only a completely parsed, non-billable user message can authorize reuse.
// A WAL snapshot can change without changing the source timestamps, so
// always check the actual bytes, including the middle of very large rows.
fn verified_non_usage(
    mut blob: rusqlite::blob::Blob<'_>,
    proof: &mut super::MessageProof,
    prior: Option<&super::MessageProof>,
) -> bool {
    let length = blob.len() as u64;
    if length > MAX_INSPECTION_BYTES {
        return false;
    }
    let digest = if proof.blocks.len() < super::MAX_BLOCKS {
        let mut hash = SipHasher24::new();
        hash.write(b"opencode-non-usage");
        let mut buf = [0; super::super::READ_BUFFER];
        loop {
            match blob.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hash.write(&buf[..n]),
                Err(_) => return false,
            }
        }
        let digest = format!("{:032x}", hash.finish128().as_u128());
        if prior.and_then(|p| p.blocks.get(proof.blocks.len())) == Some(&digest) {
            proof.blocks.push(digest);
            return true;
        }
        if blob.rewind().is_err() {
            return false;
        }
        Some(digest)
    } else {
        None
    };
    if !non_usage_message(
        BufReader::with_capacity(super::super::READ_BUFFER, blob),
        length,
    ) {
        return false;
    }
    if let Some(digest) = digest {
        proof.blocks.push(digest);
    }
    true
}

// A database stamp includes changes to titles and unrelated tables. Check
// ordered blocks from the same read snapshot, including *all* bytes used by
// the parser. time_updated is not a reliable revision or high-water mark.
#[derive(Hash)]
struct Input {
    id: String,
    session: String,
    created: i64,
    updated: i64,
    kind: Option<String>,
    data: String,
}

impl Input {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            session: row.get(1)?,
            created: row.get(2)?,
            updated: row.get(3)?,
            kind: row.get(4)?,
            data: row.get(5)?,
        })
    }

    fn parse(&self) -> Result<Option<(IngestEvent, u8)>, ParseError> {
        let value: Message<'_> = serde_json::from_str(&self.data).map_err(|_| ParseError::Json)?;
        let Some(event) = value.event(
            self.kind.as_deref(),
            &self.session,
            &self.id,
            self.created,
            self.updated,
            true,
        )?
        else {
            return Ok(None);
        };
        let mut record = IngestEvent::from(event);
        let layout = if self.kind.is_none() {
            record.attribution =
                value.v1_attribution(self.data.as_bytes(), &self.session, &self.id);
            1
        } else {
            record.attribution = Attribution::session(Source::OpenCode, &self.session);
            2
        };
        Ok(Some((record, layout)))
    }
}

fn stable_order(db: &Connection, table: &str) -> bool {
    db.query_row("SELECT count(*)=1 AND min(name)='id' AND min(type)='TEXT' FROM pragma_table_info(?1) WHERE pk>0",[table],|r|r.get(0)).unwrap_or(false)
}

fn marker(path: &Path) -> Option<String> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    // A file marker cannot prove the committed end of a live WAL.
    if Path::new(&wal).try_exists().ok()? {
        return None;
    }
    super::super::change::stamp(&File::open(path).ok()?)
}

#[cfg(test)]
pub(super) mod metrics {
    use std::cell::Cell;
    thread_local! {
        pub(crate) static PARSED:Cell<usize>=const{Cell::new(0)};
        pub(crate) static STREAMS:Cell<usize>=const{Cell::new(0)};
    }
}

fn scan_database(
    path: &Path,
    saved: Option<&Cursor>,
    stats: &mut SourceStats,
    watch: &mut Option<WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
    mut flush: impl FnMut(&Cursor, &mut Messages) -> Result<usize, ScanError>,
) -> Result<(), ScanError> {
    let stamp = database_stamp(path)?;
    let key = file_key(Source::OpenCode, path);
    let identity = wal::identity(path);
    if let Some(mut old) = watch.take()
        && !stats.verify_contents
        && old.key == key
        && let Some(saved) = saved
        && saved.guard == old.guard
        && let Some(id) = identity.as_ref()
        && old.reusable(path, &stamp, id)
        && wal::identity(path) == identity
    {
        if stamp != saved.guard {
            let cursor = Cursor {
                guard: stamp.clone(),
                ..saved.clone()
            };
            stats.changes += flush(&cursor, &mut Vec::new())?;
        }
        old.guard = stamp;
        old.identity = identity.unwrap();
        *watch = Some(old);
        return Ok(());
    }
    let before = marker(path);
    let prior = saved
        .filter(|cursor| !stats.verify_contents && cursor.guard.starts_with("sqlite:"))
        .and_then(super::MessageProof::read);
    if !stats.verify_contents
        && saved.as_ref().is_some_and(|c| c.guard == stamp)
        && let (Some(saved), Some(mark)) = (
            prior.as_ref().and_then(|p| p.change.as_deref()),
            before.as_deref(),
        )
        && super::super::change::reusable(saved, mark)
        && marker(path) == before
    {
        return Ok(());
    }
    let source_error = |_| ScanError::File;
    #[cfg(test)]
    metrics::STREAMS.set(metrics::STREAMS.get() + 1);
    let boundary = identity.as_ref().and_then(|_| wal::Boundary::read(path));
    let connection = open_database(path, None).map_err(source_error)?;
    let layouts = (
        table(&connection, "message").map_err(source_error)?,
        table(&connection, "session_message").map_err(source_error)?,
    );
    let snapshot = identity.as_ref().and_then(|_| version(&connection));
    let selective = (!layouts.0 || stable_order(&connection, "message"))
        && (!layouts.1 || stable_order(&connection, "session_message"));
    let query = match layouts {
        (true, true) => {
            format!(
                "{} UNION ALL {V2} ORDER BY id, session_id, layout DESC",
                v1_query(&connection)
            )
        }
        (true, false) => format!("{} ORDER BY id", v1_query(&connection)),
        (false, true) => format!("{V2} ORDER BY id"),
        (false, false) => return Err(ScanError::File),
    };
    // The source database already supplies a consistent read transaction.
    // Keep committing independent chunks during a long-running live import.
    let mut events = Vec::with_capacity(BATCH_EVENTS);
    let mut pending: Option<(IngestEvent, u8)> = None;
    let mut buffered_bytes = 0;
    let mut proof = super::MessageProof::default();
    let skipped_before = stats.skipped;
    {
        let mut statement = connection.prepare(&query).map_err(source_error)?;
        let mut rows = statement
            .query([MAX_MESSAGE_BYTES as i64])
            .map_err(source_error)?;
        let mut block: Vec<Input> = Vec::with_capacity(257);
        let mut carry = None;
        loop {
            let mut bytes = 0;
            loop {
                let full = block.len() >= 256 || bytes >= BATCH_BYTES as usize;
                if full && !(selective && layouts == (true, true)) {
                    break;
                }
                let item = if let Some(next) = carry.take() {
                    next
                } else {
                    let Some(row) = rows.next().map_err(source_error)? else {
                        break;
                    };
                    let Ok(item) = Input::read(row) else {
                        if let Ok(rowid) = row.get::<_, i64>(7)
                            && let Ok(blob) =
                                connection.blob_open("main", "message", "data", rowid, true)
                            && verified_non_usage(blob, &mut proof, prior.as_ref())
                        {
                            continue;
                        }
                        stats.skipped += 1;
                        continue;
                    };
                    item
                };
                // Never split a V1/V2 pair between a skipped block and
                // one being replayed. Both layouts have unique text IDs.
                if full
                    && !block
                        .last()
                        .is_some_and(|prev| prev.id == item.id && prev.session == item.session)
                {
                    carry = Some(item);
                    break;
                }
                bytes += item.id.len()
                    + item.session.len()
                    + item.data.len()
                    + item.kind.as_ref().map_or(0, String::len);
                block.push(item);
            }
            if block.is_empty() {
                break;
            }
            let tracked = selective && proof.blocks.len() < super::MAX_BLOCKS;
            if tracked {
                let mut hash = SipHasher24::new();
                layouts.hash(&mut hash);
                block.hash(&mut hash);
                let digest = format!("{:032x}", hash.finish128().as_u128());
                let unchanged = prior
                    .as_ref()
                    .and_then(|p| p.blocks.get(proof.blocks.len()))
                    == Some(&digest);
                proof.blocks.push(digest);
                if unchanged {
                    block.clear();
                    progress(stats);
                    continue;
                }
            }
            for item in block.drain(..) {
                #[cfg(test)]
                metrics::PARSED.set(metrics::PARSED.get() + 1);
                let Ok(parsed) = item.parse() else {
                    if tracked && let Some(key) = proof.blocks.last_mut() {
                        key.clear();
                    }
                    stats.skipped += 1;
                    continue;
                };
                if let Some((record, layout)) = parsed {
                    if let Some((prior, prior_layout)) = &mut pending
                        && prior.event.key == record.event.key
                    {
                        if record.event.revision > prior.event.revision {
                            *prior_layout = layout;
                        }
                        merge_layouts(&mut prior.event, record.event);
                        prior.attribution.merge(record.attribution);
                        continue;
                    }
                    if let Some(ready) = pending.replace((record, layout)) {
                        buffered_bytes += ready.0.event.key.len()
                            + ready.0.event.model.as_ref().map_or(0, String::len);
                        events.push(ready);
                        if events.len() >= BATCH_EVENTS || buffered_bytes >= BATCH_BYTES as usize {
                            stats.changes += flush(&Cursor::default(), &mut events)?;
                            events.clear();
                            buffered_bytes = 0;
                            progress(stats);
                        }
                    }
                }
            }
        }
    }
    let kv = wal::KvProof::capture(&connection, path, boundary);
    connection.execute_batch("COMMIT").map_err(source_error)?;
    if let Some(ready) = pending {
        events.push(ready);
    }
    let cursor = if database_stamp(path)? == stamp {
        proof.change = before
            .filter(|_| stats.skipped == skipped_before)
            .filter(|s| marker(path).as_ref() == Some(s))
            .map(|s| super::super::change::verified(&s));
        Some(Cursor {
            offset: 0,
            state: proof.save()?,
            guard: stamp,
        })
    } else {
        None
    };
    if !events.is_empty() || (cursor.is_some() && saved != cursor.as_ref()) {
        stats.changes += flush(cursor.as_ref().unwrap_or(&Cursor::default()), &mut events)?;
        progress(stats);
    }
    if let Some(cursor) = cursor
        && stats.skipped == skipped_before
        && connection.is_shared()
        && connection.is_autocommit()
        && let (Some(identity), Some(snapshot)) = (identity, snapshot)
        && version(&connection) == Some(snapshot)
        && wal::identity(path).as_ref() == Some(&identity)
    {
        let _ = connection.release_memory();
        *watch = Some(WalWatch {
            db: connection,
            key,
            identity,
            guard: cursor.guard,
            kv,
            version: snapshot,
        });
    }
    Ok(())
}

// V2 sorts first for ties. Rank complete messages by the same revision
// used across scans, which includes completion as well as time_updated.
fn merge_layouts(best: &mut UsageEvent, other: UsageEvent) {
    let counts = |tokens: Tokens| Tokens {
        cache_read: Some(tokens.cache_read.unwrap_or(0)),
        ..tokens
    };
    if other.revision > best.revision {
        *best = other;
    } else if other.revision == best.revision
        && other.timestamp == best.timestamp
        && counts(other.tokens) == counts(best.tokens)
    {
        best.tokens.cache_read = best.tokens.cache_read.or(other.tokens.cache_read);
        best.recorded_cost = best.recorded_cost.or(other.recorded_cost);
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Clock {
    created: Option<i64>,
    completed: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Cache {
    #[serde(deserialize_with = "super::cache_read")]
    read: Option<u64>,
    write: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Usage {
    input: Option<u64>,
    output: Option<u64>,
    reasoning: u64,
    cache: Cache,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Message<'a> {
    #[serde(borrow)]
    message: Option<Box<Message<'a>>>,
    id: Option<String>,
    #[serde(rename = "sessionID", alias = "session_id")]
    session: Option<String>,
    role: String,
    status: String,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    #[serde(rename = "providerID", alias = "providerId")]
    provider_id: Option<String>,
    #[serde(borrow)]
    model: Option<&'a RawValue>,
    time: Clock,
    tokens: Option<Usage>,
    #[serde(borrow)]
    cost: Option<&'a RawValue>,
}

impl Message<'_> {
    fn consistent_with(&self, session: &str, id: &str) -> bool {
        self.session.as_deref().is_none_or(|s| s == session)
            && self.id.as_deref().is_none_or(|i| i == id)
    }

    // Session and message columns are authoritative for SQLite. A copied
    // payload identifying another message cannot establish this one's cwd.
    fn v1_attribution(&self, data: &[u8], session: &str, id: &str) -> Attribution {
        let mut attribution = Attribution::session(Source::OpenCode, session);
        if attribution.session.is_some()
            && !id.trim().is_empty()
            && self.consistent_with(session, id)
            && self
                .message
                .as_ref()
                .is_none_or(|m| m.consistent_with(session, id))
            && let Some(cwd) = directories::cwd(data)
        {
            attribution.directory = Some(fingerprint(Source::OpenCode, "directory", &cwd));
        }
        attribution
    }

    fn event(
        &self,
        kind: Option<&str>,
        session: &str,
        id: &str,
        created: i64,
        updated: i64,
        from_db: bool,
    ) -> Result<Option<UsageEvent>, ParseError> {
        let value = self.message.as_deref().unwrap_or(self);
        let complete = match kind {
            Some("compaction") => matches!(value.status.as_str(), "completed" | "failed"),
            Some("assistant") => value.time.completed.is_some(),
            None => value.role == "assistant" && value.time.completed.is_some(),
            _ => false,
        };
        if !complete {
            return Ok(None);
        }
        if session.trim().is_empty() || id.trim().is_empty() {
            return Err(ParseError::Record);
        }
        let usage = value.tokens.as_ref();
        let tokens = if let Some(usage) = usage {
            let output = match usage.output {
                Some(output) => Some(
                    output
                        .checked_add(usage.reasoning)
                        .ok_or(ParseError::Tokens)?,
                ),
                None => None,
            };
            disjoint_tokens(usage.input, output, usage.cache.read, usage.cache.write)
                .ok_or(ParseError::Tokens)?
        } else {
            Tokens::default()
        };
        let millis = value
            .time
            .created
            .filter(|time| *time > 0)
            .unwrap_or(created);
        if millis <= 0 || chrono::DateTime::from_timestamp_millis(millis).is_none() {
            return Err(ParseError::Timestamp);
        }
        let revision = if from_db {
            updated
                .max(value.time.completed.unwrap_or(0))
                .saturating_mul(1_000)
                .saturating_add(1)
        } else {
            value.time.completed.unwrap_or(millis).saturating_mul(1_000)
        };
        let identity = value.model.and_then(model_identifier);
        let name = value
            .model_id
            .as_deref()
            .and_then(usable_model)
            .or_else(|| identity.as_ref().and_then(|model| usable_model(&model.id)));
        let provider = value.provider_id.as_deref().or_else(|| {
            let nested = identity.as_ref()?;
            (name == usable_model(&nested.id))
                .then_some(nested.provider_id.as_deref())
                .flatten()
        });
        let mut model = crate::pricing::model_with_vendor(
            name,
            provider.and_then(crate::pricing::provider_default),
        );
        // Console-specific IDs use a separate, exact price table.
        if provider == Some("opencode")
            && let Some(id) = model.as_mut()
            && crate::pricing::opencode_console_rates(id).is_some()
        {
            id.insert_str(0, "opencode/");
        }
        // Zero is often a placeholder. Verify the exact free route instead
        // of inferring one from a suffix or from a missing cost.
        let free_route = provider == Some("opencode")
            && matches!(
                model.as_deref(),
                Some(
                    "big-pickle"
                        | "mimo-v2-pro-free"
                        | "muse-ember-1.1-free"
                        | "tidepool-alpha-free"
                        | "iceman-free"
                        | "deepseek-v4.1-flash-free"
                        | "flint-v1.1-free"
                        | "hy4-flash-free"
                        | "mimo-v2.6-flash-free"
                        | "nemotron-3.5-lightning-free"
                        | "nemotron-3.5-super-vl-free"
                        | "subq-savant-1.4-free"
                        | "jev-1.13-free"
                )
            );
        let recorded_cost = value
            .cost
            .and_then(|value| cost_units(value.get()))
            .filter(|amount| *amount != 0 || free_route);
        if usage.is_none_or(|usage| {
            usage.input.unwrap_or_default() == 0
                && usage.output.unwrap_or_default() == 0
                && usage.reasoning == 0
                && usage.cache.read.unwrap_or_default() == 0
                && usage.cache.write == 0
        }) && !recorded_cost.is_some_and(|amount| amount > 0)
        {
            return Ok(None);
        }
        Ok(Some(UsageEvent {
            source: Source::OpenCode,
            key: scoped_key("message", session, id),
            timestamp: millis / 1_000,
            model,
            tokens,
            recorded_cost,
            revision: Some(revision),
        }))
    }
}

#[derive(Deserialize)]
struct Identity {
    #[serde(default)]
    id: String,
    #[serde(rename = "providerID", alias = "providerId")]
    provider_id: Option<String>,
}

fn model_identifier(raw: &RawValue) -> Option<Identity> {
    if raw.get().starts_with('"') {
        Some(Identity {
            id: serde_json::from_str(raw.get()).ok()?,
            provider_id: None,
        })
    } else {
        serde_json::from_str(raw.get()).ok()
    }
}

// OpenCode JSON files contain one message. Bound both ingestion and display lookups.
fn json_data(reader: impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    reader
        .take((MAX_MESSAGE_BYTES + 1) as u64)
        .read_to_end(&mut data)?;
    Ok((data.len() <= MAX_MESSAGE_BYTES).then_some(data))
}

pub(super) fn json_message(
    reader: &mut impl BufRead,
    length: u64,
    path: &Path,
    batch: &mut Batch<'_>,
) -> Result<bool, ScanError> {
    if length > MAX_MESSAGE_BYTES as u64 {
        if !non_usage_message(reader, length) {
            batch.skip();
            return Ok(false);
        }
        return Ok(true);
    }
    let Some(data) = json_data(reader)? else {
        batch.skip();
        return Ok(true);
    };
    let Ok(message) = serde_json::from_slice::<Message<'_>>(&data) else {
        batch.skip();
        return Ok(false);
    };
    let value = message.message.as_deref().unwrap_or(&message);
    let id = value
        .id
        .as_deref()
        .or_else(|| path.file_stem()?.to_str())
        .unwrap_or("");
    let session = value
        .session
        .as_deref()
        .or_else(|| path.parent()?.file_name()?.to_str())
        .unwrap_or("");
    let Ok(event) = message.event(None, session, id, 0, 0, false) else {
        batch.skip();
        return Ok(false);
    };
    if let Some(event) = event {
        let mut record = IngestEvent::from(event);
        // Keep filename fallbacks for the existing usage key only. Moving
        // an anonymous file must not give it a different session or cwd.
        if value.session.is_some()
            && value.id.is_some()
            && !id.trim().is_empty()
            && message.consistent_with(session, id)
        {
            record.attribution = message.v1_attribution(&data, session, id);
        }
        batch.json_message = Some(record);
    }
    Ok(true)
}

fn cost_units(raw: &str) -> Option<u128> {
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (raw, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty()
        || whole
            .bytes()
            .chain(fraction.bytes())
            .any(|ch| !ch.is_ascii_digit())
    {
        return None;
    }
    let digits: u128 = format!("{whole}{fraction}").parse().ok()?;
    let scale = 12_i32
        .checked_add(exponent)?
        .checked_sub(i32::try_from(fraction.len()).ok()?)?;
    if digits == 0 {
        return Some(0);
    }
    if scale >= 0 {
        digits.checked_mul(10_u128.checked_pow(scale as u32)?)
    } else {
        let power = scale.unsigned_abs();
        if power > 38 {
            return Some(0);
        }
        let divisor = 10_u128.checked_pow(power)?;
        Some(digits / divisor + u128::from(digits % divisor >= divisor / 2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_open_code_models_use_only_an_explicit_vendor() {
        let parse = |provider: Option<&str>, model: serde_json::Value, name: Option<&str>| {
            let body = serde_json::json!({
                "role":"assistant","providerID":provider,"modelID":name,"model":model,
                "time":{"created":1000,"completed":2000},
                "tokens":{"input":100,"output":10},"cost":1
            })
            .to_string();
            let message: Message<'_> = serde_json::from_str(&body).unwrap();
            message
                .event(None, "test-session", "test-message", 1000, 2000, true)
                .unwrap()
                .unwrap()
        };
        let inferred = parse(Some("openai"), serde_json::Value::Null, None);
        assert_eq!(inferred.model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(inferred.recorded_cost, Some(1_000_000_000_000));
        let named = parse(Some("openai"), serde_json::Value::Null, Some("explicit-id"));
        assert_eq!(named.key, inferred.key);
        assert_eq!(named.model.as_deref(), Some("openai/explicit-id"));
        assert_eq!(
            parse(Some("openai"), serde_json::Value::Null, Some("gpt-5.4"))
                .model
                .as_deref(),
            Some("gpt-5.4")
        );
        assert_eq!(
            parse(None, serde_json::json!({"providerID":"google"}), None)
                .model
                .as_deref(),
            Some("gemini-3.5-flash-lite")
        );
        assert!(
            parse(Some("gateway"), serde_json::Value::Null, None)
                .model
                .is_none()
        );
    }

    #[test]
    fn keeps_zero_only_for_documented_free_opencode_routes() {
        let recorded = |provider, model, cost: serde_json::Value| {
            let body = serde_json::json!({
                "role": "assistant", "modelID": model, "providerID": provider,
                "time": { "created": 1000, "completed": 2000 },
                "tokens": { "input": 100, "output": 10 }, "cost": cost,
            })
            .to_string();
            let message: Message<'_> = serde_json::from_str(&body).unwrap();
            message
                .event(None, "test-session", "test-message", 1000, 2000, true)
                .unwrap()
                .unwrap()
                .recorded_cost
        };
        assert_eq!(recorded("opencode", "mimo-v2-pro-free", 0.into()), Some(0));
        assert_eq!(recorded("opencode", "big-pickle", 0.into()), Some(0));
        for id in [
            "mimo-v2.6-flash-free",
            "muse-ember-1.1-free",
            "hy4-flash-free",
        ] {
            assert_eq!(recorded("opencode", id, 0.into()), Some(0));
            assert_eq!(recorded("custom", id, 0.into()), None);
            assert_eq!(recorded("opencode", id, serde_json::Value::Null), None);
            assert_eq!(recorded("opencode", id, 1.into()), Some(1_000_000_000_000));
        }
        assert_eq!(recorded("opencode", "custom-free", 0.into()), None);
        assert_eq!(recorded("custom", "big-pickle", 0.into()), None);
        assert_eq!(recorded("opencode", "kimi-k3", 0.into()), None);
        assert_eq!(
            recorded("opencode", "big-pickle", serde_json::Value::Null),
            None
        );
        assert_eq!(
            recorded("opencode", "big-pickle", 1.into()),
            Some(1_000_000_000_000)
        );
    }
}
