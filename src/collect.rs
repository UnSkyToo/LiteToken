use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::adapters::Parser;
use crate::domain::{Cursor, IngestRecord, PriorEvent, Source, SourcePaths};
use crate::store::{LegacyCodexCursor, Store, UsageBatch};

mod native;
#[cfg(test)]
mod reconciliation_tests;
mod rollouts;

use rollouts::{
    Fingerprint, PlainGrowth, RolloutCatalog, RolloutFile, RolloutPath, audit_rollouts,
};

const MAX_LINE: usize = 2 * 1024 * 1024;
const BATCH_EVENTS: usize = 512;
const BATCH_BYTES: u64 = 4 * 1024 * 1024;
const GUARD_BYTES: u64 = 1024;
const READ_BUFFER: usize = 64 * 1024;
const ZSTD_WINDOW_LOG: u32 = 23;
const HASH_OFFSET: u64 = 0xcbf29ce484222325;

#[derive(Default)]
pub(crate) struct SourceStats {
    pub paths: Vec<String>,
    pub found: bool,
    pub files: u64,
    pub compressed_files: u64,
    pub changes: usize,
    pub skipped: u64,
    pub io_errors: u64,
}

impl SourceStats {
    fn record_roots(&mut self, roots: &[PathBuf]) {
        self.paths = roots
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    }
}

pub(crate) type SyncStats = [SourceStats; Source::ALL.len()];

pub(crate) fn synchronize(
    store: &mut Store,
    paths: &SourcePaths,
    mut progress: impl FnMut(Source, &SourceStats),
) -> rusqlite::Result<SyncStats> {
    let mut result: SyncStats = std::array::from_fn(|_| SourceStats::default());
    let mut last_progress = Instant::now();
    for (source, stats) in Source::ALL.into_iter().zip(result.iter_mut()) {
        progress(source, stats);
        let mut files = Vec::new();
        let mut report = |stats: &SourceStats| {
            notify(source, stats, &mut last_progress, &mut progress);
        };
        if !matches!(source, Source::Claude | Source::Codex) {
            native::sync(source, paths.get(source), store, stats, &mut report)?;
            continue;
        }
        let mut discover = |path: PathBuf, _: &mut SourceStats| {
            if let Some(kind) = rollout_kind(source, &path) {
                files.push(RolloutPath::new(source, path, kind));
            }
            Ok(())
        };
        let roots = roots(source, paths.get(source));
        stats.record_roots(&roots);
        for root in roots {
            let Some(metadata) = metadata(&root, stats) else {
                continue;
            };
            stats.found = true;
            if metadata.is_file() {
                discover(root, stats)?;
            } else if metadata.is_dir() {
                visit_directory(&root, stats, &mut discover)?;
            }
        }
        let mut catalog = RolloutCatalog::new();
        if source == Source::Codex {
            catalog.extend(files.iter().map(|file| (file.key.as_str(), file)));
            recognize_unrenamed_legacy_scopes(store, &files)?;
            audit_rollouts(store, &catalog)?;
        }
        for kind in [RolloutKind::Plain, RolloutKind::Compressed] {
            for file in files.iter().filter(|file| file.kind == kind) {
                visit_file(source, file, &catalog, store, stats, &mut report)?;
            }
        }
    }
    Ok(result)
}

fn notify(
    source: Source,
    stats: &SourceStats,
    last: &mut Instant,
    progress: &mut impl FnMut(Source, &SourceStats),
) {
    if last.elapsed() >= Duration::from_millis(350) {
        *last = Instant::now();
        progress(source, stats);
    }
}

fn roots(source: Source, path: &str) -> Vec<PathBuf> {
    let configured = path.trim();
    let home = if configured.is_empty() {
        let (variable, fallback) = match source {
            Source::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
            Source::Codex => ("CODEX_HOME", ".codex"),
            _ => return Vec::new(),
        };
        env::var_os(variable)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("USERPROFILE").map(|value| PathBuf::from(value).join(fallback)))
    } else {
        Some(PathBuf::from(configured))
    };
    let Some(home) = home else {
        return Vec::new();
    };
    let defaults: &[&str] = match source {
        Source::Claude => &["projects"],
        Source::Codex => &["sessions", "archived_sessions"],
        _ => return Vec::new(),
    };
    let candidate_roots: Vec<_> = defaults.iter().map(|name| home.join(name)).collect();
    if configured.is_empty() || candidate_roots.iter().any(|path| path.is_dir()) {
        candidate_roots
    } else {
        vec![home]
    }
}

fn metadata(path: &Path, stats: &mut SourceStats) -> Option<fs::Metadata> {
    match fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            stats.io_errors += 1;
            None
        }
    }
}

fn visit_directory(
    path: &Path,
    stats: &mut SourceStats,
    discover: &mut impl FnMut(PathBuf, &mut SourceStats) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let Ok(entries) = fs::read_dir(path) else {
        stats.io_errors += 1;
        return Ok(());
    };
    let mut folders = vec![entries];
    while let Some(entries) = folders.last_mut() {
        let Some(entry) = entries.next() else {
            folders.pop();
            continue;
        };
        let Ok(entry) = entry else {
            stats.io_errors += 1;
            continue;
        };
        match entry.file_type() {
            Ok(kind) if kind.is_file() => {
                discover(entry.path(), stats)?;
            }
            Ok(kind) if kind.is_dir() && folders.len() < 64 => {
                match entry.metadata() {
                    Ok(metadata) if is_reparse_point(&metadata) => continue,
                    Ok(_) => {}
                    Err(_) => {
                        stats.io_errors += 1;
                        continue;
                    }
                }
                match fs::read_dir(entry.path()) {
                    Ok(children) => folders.push(children),
                    Err(_) => stats.io_errors += 1,
                }
            }
            Ok(kind) if kind.is_dir() => stats.io_errors += 1,
            Ok(_) => {}
            Err(_) => stats.io_errors += 1,
        }
    }
    Ok(())
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions, which can form directory cycles.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RolloutKind {
    Plain,
    Compressed,
}

fn rollout_kind(source: Source, path: &Path) -> Option<RolloutKind> {
    let extension = path.extension()?;
    let (kind, plain_name) = if extension.eq_ignore_ascii_case("jsonl") {
        (RolloutKind::Plain, path.file_name()?)
    } else if source == Source::Codex && extension.eq_ignore_ascii_case("zst") {
        let name = path.file_stem()?;
        if !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            return None;
        }
        (RolloutKind::Compressed, name)
    } else {
        return None;
    };
    (source != Source::Codex || !plain_name.eq_ignore_ascii_case("history.jsonl")).then_some(kind)
}

fn rollout_name(path: &Path, kind: RolloutKind) -> std::ffi::OsString {
    let name = match kind {
        RolloutKind::Plain => path.file_name(),
        RolloutKind::Compressed => path.file_stem(),
    };
    let name = name.unwrap_or_default();
    if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

fn visit_file(
    source: Source,
    file: &RolloutPath,
    catalog: &RolloutCatalog<'_>,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    stats.files += 1;
    let result = match file.kind {
        RolloutKind::Plain => scan_file(source, file, catalog, store, stats, progress),
        RolloutKind::Compressed => {
            stats.compressed_files += 1;
            scan_archive(file, catalog, store, stats, progress)
        }
    };
    match result {
        Ok(()) => Ok(()),
        Err(ScanError::File) => {
            stats.io_errors += 1;
            Ok(())
        }
        Err(ScanError::Database(error)) => Err(error),
    }
}

enum ScanError {
    File,
    Database(rusqlite::Error),
}

impl From<io::Error> for ScanError {
    fn from(_: io::Error) -> Self {
        Self::File
    }
}

impl From<rusqlite::Error> for ScanError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

fn scan_file(
    source: Source,
    entry: &RolloutPath,
    catalog: &RolloutCatalog<'_>,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let path = &entry.path;
    let file_key = entry.key.as_str();
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    let created = metadata.created().ok();
    let legacy_namespace = namespace(path);
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Plain)?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file);
    let mut cursor = store.cursor(file_key)?.unwrap_or_default();
    let current_format = cursor.state.starts_with(rollout_cursor_prefix(source));
    let legacy = if source == Source::Codex {
        verified_legacy_cursor(store, &mut reader, size, created)?
    } else {
        None
    };
    if legacy.is_some()
        || !current_format
        || !rollout.cursor_matches_handle()
        || cursor.offset > size
        || (cursor.offset != 0 && guard(&mut reader, cursor.offset, created)? != cursor.guard)
    {
        cursor = Cursor::default();
    }
    let complete_size = complete_line_end(&mut reader, cursor.offset, size)?;
    if cursor.offset == complete_size {
        return Ok(());
    }
    rollout.resolve(
        store,
        entry,
        catalog,
        cursor.offset != 0,
        source == Source::Codex && !current_format,
        |requested| {
            let length = requested.unwrap_or(complete_size);
            if length > complete_size {
                return Ok(None);
            }
            Ok(Some(Fingerprint::default().through(&mut reader, length)?))
        },
    )?;
    if source == Source::Codex {
        if store.rollout_audit_pending(&rollout.namespace)? {
            return Ok(());
        }
        let verified_prefix = rollout.verified_prefix(cursor.offset);
        match rollout.verify_plain_growth(
            store,
            entry,
            catalog,
            complete_size,
            cursor.offset,
            |length| verified_prefix.through(&mut reader, length),
        )? {
            PlainGrowth::Compatible => {}
            PlainGrowth::Separate => cursor = Cursor::default(),
            PlainGrowth::Unverified => return Ok(()),
        }
    }
    let legacy_scope = match &legacy {
        Some(old) if old.scope.is_some() => old.scope.clone(),
        Some(old)
            if old.cursor_key == path_key(source, path)
                || (!old.review && rollout.namespace != format!("file-{file_key}")) =>
        {
            Some(legacy_namespace.clone())
        }
        Some(old) => {
            reader.seek(SeekFrom::Start(0))?;
            infer_legacy_scope(
                store,
                &mut reader,
                old,
                rollout.has_known_generation(),
                &rollout.namespace,
                &legacy_namespace,
            )?
        }
        None => None,
    };
    let mut fingerprint = rollout.verified_prefix(cursor.offset);
    reader.seek(SeekFrom::Start(cursor.offset))?;
    let mut parser = Parser::new(
        source,
        &rollout.namespace,
        (cursor.offset != 0).then_some(parser_state(source, &cursor)),
    )
    .with_legacy_namespace(rollout.replay_scope(legacy_namespace));
    if let Some(old) = &legacy {
        parser = parser.with_verified_legacy_prefix(old.length, legacy_scope.clone());
    }
    let mut saved_offset = cursor.offset;
    scan_lines(
        &mut reader,
        complete_size,
        parser,
        cursor.offset,
        |reader, offset, parser, events, skipped| {
            if offset != saved_offset {
                let mut cursor = versioned_checkpoint(source, parser, offset);
                let identity = if parser.uses_file_namespace() {
                    fingerprint = fingerprint.through(reader, offset)?;
                    Some(rollout.identity(fingerprint))
                } else {
                    None
                };
                cursor.guard = guard(reader, offset, created)?;
                let batch = store.begin_batch()?;
                let changes = batch.write_ingested(events)?;
                if let Some(identity) = identity.as_ref() {
                    batch.record_rollout(file_key, &rollout.name, false, identity)?;
                }
                finish_legacy_prefix(
                    &batch,
                    legacy.as_ref(),
                    legacy_scope.as_deref(),
                    saved_offset,
                    offset,
                )?;
                batch.commit(file_key, &cursor)?;
                stats.changes += changes;
                saved_offset = offset;
            }
            stats.skipped += skipped;
            progress(stats);
            Ok(())
        },
    )?;
    Ok(())
}

fn complete_line_end(
    reader: &mut (impl Read + Seek),
    committed: u64,
    size: u64,
) -> io::Result<u64> {
    let mut buffer = [0; 4096];
    let mut end = size;
    while end > committed {
        let length = (end - committed).min(buffer.len() as u64) as usize;
        let start = end - length as u64;
        reader.seek(SeekFrom::Start(start))?;
        reader.read_exact(&mut buffer[..length])?;
        if let Some(newline) = memchr::memrchr(b'\n', &buffer[..length]) {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(committed)
}

fn infer_legacy_scope(
    store: &Store,
    reader: &mut impl BufRead,
    old: &LegacyCodexCursor,
    generation_known: bool,
    namespace: &str,
    stem: &str,
) -> Result<Option<String>, ScanError> {
    let mut excluded = BTreeSet::new();
    if old.review {
        // The earlier importer already copied at least part of this file.
        // A residual row could belong to another file whose own rows were
        // removed. Account for those original scopes before repairing it.
        if !generation_known {
            return Ok(None);
        }
        for cursor in store.legacy_repair_cursors()? {
            if cursor.cursor_key != old.cursor_key {
                let Some(scope) = cursor.scope else {
                    return Ok(None);
                };
                excluded.insert(scope);
            }
        }
    }
    let parser = Parser::new(Source::Codex, namespace, None).with_legacy_namespace(stem.to_owned());
    let mut candidates: Option<BTreeSet<String>> = None;
    let mut file_scoped = false;
    let (read, _) = scan_lines(reader, old.length, parser, 0, |_, _, _, records, _| {
        for record in records {
            if let IngestRecord::Usage(record) = record
                && let Some(PriorEvent::File(key)) = &record.prior_event
            {
                file_scoped = true;
                let scopes: BTreeSet<_> = store
                    .legacy_event_scopes(&record.event, key)?
                    .into_iter()
                    .filter(|scope| !excluded.contains(scope))
                    .collect();
                if !scopes.is_empty() {
                    if let Some(candidates) = &mut candidates {
                        candidates.retain(|scope| scopes.contains(scope));
                    } else {
                        candidates = Some(scopes);
                    }
                }
            }
        }
        Ok(())
    })?;
    if read != old.length {
        return Err(ScanError::File);
    }
    if !file_scoped {
        return Ok(Some(stem.to_owned()));
    }
    Ok(candidates
        .filter(|scopes| scopes.len() == 1)
        .and_then(|mut scopes| scopes.pop_first()))
}

fn recognize_unrenamed_legacy_scopes(
    store: &mut Store,
    files: &[RolloutPath],
) -> rusqlite::Result<()> {
    let old = store.legacy_repair_cursors()?;
    if old.is_empty() {
        return Ok(());
    }
    let by_old_path: std::collections::HashMap<_, _> = files
        .iter()
        .map(|entry| (path_key(Source::Codex, &entry.path), entry))
        .collect();
    let proofs: Vec<_> = old
        .into_iter()
        .filter_map(|cursor| {
            if cursor.scope.is_some() {
                return None;
            }
            let entry = by_old_path.get(&cursor.cursor_key)?;
            let mut file = File::open(&entry.path).ok()?;
            let scope = match entry.kind {
                RolloutKind::Plain => {
                    let metadata = file.metadata().ok()?;
                    if cursor.length > metadata.len()
                        || guard(&mut file, cursor.length, metadata.created().ok()).ok()?
                            != cursor.guard
                    {
                        return None;
                    }
                    namespace(&entry.path)
                }
                RolloutKind::Compressed => {
                    if format!("zstd:complete:{}", archive_stamp(&file).ok()?) != cursor.guard {
                        return None;
                    }
                    namespace(Path::new(entry.path.file_stem()?))
                }
            };
            Some((cursor.cursor_key, scope))
        })
        .collect();
    store.remember_legacy_scopes(&proofs)
}

fn finish_legacy_prefix(
    batch: &UsageBatch<'_>,
    old: Option<&LegacyCodexCursor>,
    scope: Option<&str>,
    before: u64,
    after: u64,
) -> rusqlite::Result<()> {
    if let (Some(old), Some(scope)) = (old, scope) {
        if before == 0 && old.scope.is_none() {
            batch.bind_legacy_scope(&old.cursor_key, scope)?;
        }
        if after >= old.length {
            batch.retire_legacy_cursor(&old.cursor_key)?;
        }
    }
    Ok(())
}

fn verified_legacy_cursor(
    store: &Store,
    reader: &mut (impl Read + Seek),
    size: u64,
    created: Option<SystemTime>,
) -> Result<Option<LegacyCodexCursor>, ScanError> {
    let creation_stamp = time_stamp(created);
    if creation_stamp == 0 {
        return Ok(None);
    }
    let mut matched = None;
    for candidate in store.legacy_codex_cursors(creation_stamp, size)? {
        if guard(reader, candidate.length, created)? == candidate.guard
            && matched.replace(candidate).is_some()
        {
            return Ok(None);
        }
    }
    Ok(matched)
}

fn scan_archive(
    entry: &RolloutPath,
    catalog: &RolloutCatalog<'_>,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let path = &entry.path;
    let file_key = entry.key.as_str();
    let file = File::open(path)?;
    let stamp = archive_stamp(&file)?;
    let complete_guard = format!("zstd:complete:{stamp}");
    let pending_guard = format!("zstd:pending:{stamp}");
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Compressed)?;
    let cursor = store.cursor(file_key)?.unwrap_or_default();
    let current_format = cursor
        .state
        .starts_with(rollout_cursor_prefix(Source::Codex))
        && rollout.cursor_matches_handle();
    let legacy = store.legacy_archive_cursor(&complete_guard)?;
    let unchanged = current_format && cursor.guard == complete_guard && legacy.is_none();
    let size = file.metadata()?.len();
    let plain = rollout.matching_plain_copy(store, path, catalog, unchanged, |requested| {
        archive_digest(&file, size, requested)
    })?;
    if unchanged && plain.is_none() {
        return Ok(());
    }

    let mut offset =
        if current_format && cursor.guard == pending_guard && plain.is_none() && legacy.is_none() {
            cursor.offset
        } else {
            0
        };
    rollout.resolve(store, entry, catalog, unchanged, false, |requested| {
        archive_digest(&file, size, requested)
    })?;
    if store.rollout_audit_pending(&rollout.namespace)? {
        return Ok(());
    }
    if let Some(plain) = &plain {
        rollout.use_verified_copy(plain);
    }
    let legacy_namespace = namespace(Path::new(path.file_stem().unwrap_or_default()));
    let legacy_scope = match &legacy {
        Some(old) if old.scope.is_some() => old.scope.clone(),
        Some(old) if old.cursor_key == path_key(Source::Codex, path) => {
            Some(legacy_namespace.clone())
        }
        Some(old) => {
            let decoder = archive_decoder(&file, size)?;
            let mut preview = BufReader::with_capacity(READ_BUFFER, decoder);
            infer_legacy_scope(
                store,
                &mut preview,
                old,
                rollout.has_known_generation(),
                &rollout.namespace,
                &legacy_namespace,
            )?
        }
        None => None,
    };
    let mut decoder = archive_decoder(&file, size)?;
    if offset != 0 && io::copy(&mut (&mut decoder).take(offset), &mut io::sink())? != offset {
        drop(decoder);
        decoder = archive_decoder(&file, size)?;
        offset = 0;
    }

    let mut parser = Parser::new(
        Source::Codex,
        &rollout.namespace,
        (offset != 0).then_some(parser_state(Source::Codex, &cursor)),
    )
    .with_legacy_namespace(rollout.replay_scope(legacy_namespace));
    if let Some(old) = &legacy {
        parser = parser.with_verified_legacy_prefix(old.length, legacy_scope.clone());
    }

    // Keep the archive's batches in one transaction until its final frame is verified.
    let batch = store.begin_batch()?;
    let mut changes = 0;
    let mut skipped = 0;
    let mut reader = BufReader::with_capacity(READ_BUFFER, decoder);
    let (offset, parser) = scan_lines(
        &mut reader,
        u64::MAX,
        parser,
        offset,
        |_, _, _, events, batch_skipped| {
            changes += batch.write_ingested(events)?;
            skipped += batch_skipped;
            progress(stats);
            Ok(())
        },
    )?;
    drop(reader);
    if parser.uses_file_namespace() {
        let fingerprint = rollout.record_archive(&batch, archive_decoder(&file, size)?, offset)?;
        batch.record_rollout(
            file_key,
            &rollout.name,
            true,
            &rollout.identity(fingerprint),
        )?;
    }
    if archive_stamp(&file)? != stamp {
        return Err(ScanError::File);
    }
    let mut cursor = versioned_checkpoint(Source::Codex, &parser, offset);
    cursor.guard = complete_guard;
    finish_legacy_prefix(&batch, legacy.as_ref(), legacy_scope.as_deref(), 0, offset)?;
    batch.commit(file_key, &cursor)?;
    stats.changes += changes;
    stats.skipped += skipped;
    Ok(())
}

fn archive_digest(
    file: &File,
    size: u64,
    requested: Option<u64>,
) -> Result<Option<Fingerprint>, ScanError> {
    let decoder = archive_decoder(file, size)?;
    let fingerprint = Fingerprint::default().read(decoder.take(requested.unwrap_or(u64::MAX)))?;
    Ok(requested
        .is_none_or(|length| length == fingerprint.length())
        .then_some(fingerprint))
}

fn archive_decoder(mut file: &File, size: u64) -> Result<impl Read + '_, ScanError> {
    if size == 0 {
        return Err(ScanError::File);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut decoder = zstd::stream::read::Decoder::new(file.take(size))?;
    decoder.window_log_max(ZSTD_WINDOW_LOG)?;
    Ok(decoder)
}

fn archive_stamp(mut file: &File) -> io::Result<String> {
    let metadata = file.metadata()?;
    let size = metadata.len();
    let physical = guard(&mut file, size, metadata.created().ok())?;
    let modified = time_stamp(metadata.modified().ok());
    Ok(format!("{size:x}:{modified:x}:{physical}"))
}

fn scan_lines<R: BufRead>(
    reader: &mut R,
    size: u64,
    mut parser: Parser,
    mut offset: u64,
    mut batch: impl FnMut(&mut R, u64, &Parser, &[IngestRecord], u64) -> Result<(), ScanError>,
) -> Result<(u64, Parser), ScanError> {
    let mut batch_start = offset;
    let mut line = Vec::with_capacity(4096);
    let mut events = Vec::with_capacity(BATCH_EVENTS);
    let mut skipped = 0;
    while let Some((len, oversized)) = read_line(reader, &mut line, size - offset)? {
        if oversized {
            skipped += 1;
        } else {
            match parser.parse_ingest_line(offset, &line) {
                Ok(Some(event)) => events.push(event),
                Ok(None) => {}
                Err(_) => skipped += 1,
            }
        }
        offset += len;
        if events.len() >= BATCH_EVENTS || offset - batch_start >= BATCH_BYTES {
            batch(reader, offset, &parser, &events, skipped)?;
            batch_start = offset;
            events.clear();
            skipped = 0;
        }
    }
    batch(reader, offset, &parser, &events, skipped)?;
    Ok((offset, parser))
}

fn checkpoint(parser: &Parser, offset: u64) -> Cursor {
    Cursor {
        offset,
        state: parser.checkpoint(),
        guard: String::new(),
    }
}

fn rollout_cursor_prefix(source: Source) -> &'static str {
    if source == Source::Codex {
        "rollout-v5:"
    } else {
        "rollout-v3:"
    }
}

fn versioned_checkpoint(source: Source, parser: &Parser, offset: u64) -> Cursor {
    let mut cursor = checkpoint(parser, offset);
    cursor.state.insert_str(0, rollout_cursor_prefix(source));
    cursor
}

fn parser_state(source: Source, cursor: &Cursor) -> &str {
    cursor
        .state
        .strip_prefix(rollout_cursor_prefix(source))
        .unwrap_or(&cursor.state)
}

fn file_key(source: Source, path: &Path) -> String {
    let canonical = if matches!(source, Source::Claude | Source::Codex) {
        fs::canonicalize(path).ok()
    } else {
        None
    };
    path_key(source, canonical.as_deref().unwrap_or(path))
}

fn path_key(source: Source, path: &Path) -> String {
    format!(
        "{}:{:016x}",
        source.id(),
        hash_bytes(path.as_os_str().as_encoded_bytes())
    )
}

fn namespace(plain_path: &Path) -> String {
    format!(
        "{:016x}",
        hash_bytes(
            plain_path
                .file_stem()
                .unwrap_or_default()
                .as_encoded_bytes()
        )
    )
}

// Only newline-terminated records may advance a checkpoint. Long rows are consumed
// without unbounded allocation and become diagnostics only after their newline arrives.
fn read_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    remaining: u64,
) -> io::Result<Option<(u64, bool)>> {
    line.clear();
    let mut bytes = 0;
    while bytes < remaining {
        let buffer = reader.fill_buf()?;
        let usable = (remaining - bytes).min(buffer.len() as u64) as usize;
        if usable == 0 {
            break;
        }
        let newline = memchr::memchr(b'\n', &buffer[..usable]);
        let length = newline.map_or(usable, |index| index + 1);
        bytes += length as u64;
        if bytes <= MAX_LINE as u64 {
            line.extend_from_slice(&buffer[..length]);
        }
        reader.consume(length);
        if newline.is_some() {
            return Ok(Some((bytes, bytes > MAX_LINE as u64)));
        }
    }
    Ok(None)
}

fn guard(
    reader: &mut (impl Read + Seek),
    offset: u64,
    created: Option<SystemTime>,
) -> io::Result<String> {
    let mut buffer = [0; GUARD_BYTES as usize];
    let length = offset.min(GUARD_BYTES) as usize;
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut buffer[..length])?;
    let head = hash_bytes(&buffer[..length]);
    reader.seek(SeekFrom::Start(offset - length as u64))?;
    reader.read_exact(&mut buffer[..length])?;
    let tail = hash_bytes(&buffer[..length]);
    let created = time_stamp(created);
    Ok(format!("{created:x}:{head:016x}:{tail:016x}"))
}

fn time_stamp(time: Option<SystemTime>) -> u128 {
    time.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos())
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    extend_hash(HASH_OFFSET, bytes)
}

fn extend_hash(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::domain::Query;

    fn claude(id: &str, input: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"id":"{id}","model":"claude-test","usage":{{"input_tokens":{input},"output_tokens":7,"cache_read_input_tokens":10,"cache_creation_input_tokens":0}}}}}}"#
        )
    }

    fn codex(at: u64, input: u64) -> String {
        format!(
            r#"{{"type":"token_usage_record","timestamp":"2026-12-02T03:00:{at:02}Z","payload":{{"model":"gpt-5.4","usage":{{"input_tokens":{input},"output_tokens":7}}}}}}"#
        )
    }

    fn codex_input(at: u64, input: u64) -> String {
        codex(at, input).replace(r#""output_tokens":7"#, r#""output_tokens":0"#)
    }

    fn archive(data: &[u8]) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        encoder.include_checksum(true).unwrap();
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn codex_archive_keeps_plain_event_keys_across_moves_and_materialization() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("Codex 合成日志");
        let sessions = home.join("sessions").join("2026").join("12").join("02");
        let archives = home.join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archives).unwrap();
        let paths = SourcePaths {
            claude: temp.path().join("absent").display().to_string(),
            codex: home.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let plain = sessions.join("rollout-中文.jsonl");
        let compressed = archives.join("rollout-中文.jsonl.zst");
        let complete = format!("{}\n{{bad}}\n", codex(1, 10));
        fs::write(&plain, &complete).unwrap();
        fs::write(&compressed, archive(complete.as_bytes())).unwrap();
        fs::write(archives.join("history.jsonl.zst"), archive(b"{bad}\n")).unwrap();

        let first = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(first[1].changes, 1);
        assert_eq!(first[1].files, 2);
        assert_eq!(first[1].compressed_files, 1);
        fs::remove_file(&plain).unwrap();
        let moved_dir = archives.join("移动 后");
        fs::create_dir(&moved_dir).unwrap();
        let moved_archive = moved_dir.join("rollout-中文.jsonl.zst");
        fs::rename(&compressed, &moved_archive).unwrap();

        let moved = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(moved[1].changes, 0);
        assert_eq!(moved[1].compressed_files, 1);
        assert_eq!(moved[1].skipped, 1);
        let unchanged = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(unchanged[1].changes, 0);
        assert_eq!(unchanged[1].skipped, 0);
        assert_eq!(unchanged[1].io_errors, 0);

        let updated = format!("{complete}{}\n", codex(2, 20));
        fs::remove_file(&moved_archive).unwrap();
        fs::write(&plain, updated).unwrap();
        let materialized = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(materialized[1].changes, 1);
        let total = store.report(&Query::default()).unwrap().totals;
        assert_eq!(total.records, 2);
        assert_eq!(total.total, Some(44));
    }

    #[test]
    fn codex_archive_retries_truncated_frames_without_committing_their_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rollout 合成.jsonl.zst");
        let paths = SourcePaths {
            claude: temp.path().join("absent").display().to_string(),
            codex: path.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let complete = format!("{}\n", codex(1, 10)).repeat(BATCH_EVENTS + 1);
        // The final checksum is missing, after enough newline-terminated events
        // to otherwise commit a batch. A separate valid frame precedes this one.
        let mut contents = archive(complete.as_bytes());
        contents.extend(archive(b"{bad}\n"));
        fs::write(&path, &contents[..contents.len() - 1]).unwrap();
        for _ in 0..2 {
            let invalid = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(invalid[1].compressed_files, 1);
            assert_eq!(invalid[1].io_errors, 1);
            assert_eq!(invalid[1].changes, 0);
            assert!(
                store
                    .cursor(&file_key(Source::Codex, &path))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(store.report(&Query::default()).unwrap().totals.records, 0);
        }

        fs::write(&path, contents).unwrap();
        let recovered = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(recovered[1].changes, BATCH_EVENTS + 1);
        assert_eq!(recovered[1].skipped, 1);
        assert_eq!(recovered[1].io_errors, 0);
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(17 * (BATCH_EVENTS as u64 + 1))
        );
        let rescanned = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(rescanned[1].changes, 0);
        assert_eq!(rescanned[1].skipped, 0);
    }

    #[test]
    fn codex_archive_replays_a_pending_checkpoint_from_the_previous_importer() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rollout 合成.jsonl.zst");
        let paths = SourcePaths {
            codex: path.display().to_string(),
            ..absent_sources(temp.path())
        };
        let context = "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\"}}\n";
        let first = format!("{}\n", codex(1, 10));
        let last = format!("{}\n", codex(2, 20).replace(r#""model":"gpt-5.4","#, ""));
        let contents = format!("{context}{first}{last}");
        fs::write(&path, archive(contents.as_bytes())).unwrap();

        let name = namespace(Path::new(path.file_stem().unwrap()));
        let mut parser = Parser::new(Source::Codex, &name, None);
        assert!(parser.parse_line(0, context.as_bytes()).unwrap().is_none());
        let event = parser
            .parse_line(context.len() as u64, first.as_bytes())
            .unwrap()
            .unwrap();
        let mut saved = checkpoint(&parser, (context.len() + first.len()) as u64);
        saved.guard = format!(
            "zstd:pending:{}",
            archive_stamp(&File::open(&path).unwrap()).unwrap()
        );
        let key = file_key(Source::Codex, &path);
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        store.apply_batch(&key, &saved, &[event]).unwrap();

        let synced = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(synced[1].changes, 3);
        assert_eq!(synced[1].io_errors, 0);
        let query = Query {
            model: Some("gpt-5.4".into()),
            ..Query::default()
        };
        let totals = store.report(&query).unwrap().totals;
        assert_eq!(totals.records, 2);
        assert_eq!(totals.total, Some(44));
        let completed = store.cursor(&key).unwrap().unwrap();
        assert!(completed.guard.starts_with("zstd:complete:"));
        assert_eq!(completed.offset, contents.len() as u64);
    }

    #[test]
    fn claude_merges_interleaved_fragments_across_sync_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("Claude 合成.jsonl");
        let database = temp.path().join("usage.sqlite3");
        let first = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","model":"claude-sonnet-4-6","usage":{"input_tokens":12,"cache_read_input_tokens":30,"output_tokens":1}}}"#;
        let other = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:01Z","message":{"id":"B","model":"claude-sonnet-4-6","usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}}"#;
        let last = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"cache_creation_input_tokens":8,"output_tokens":5}}}"#;
        fs::write(&log, format!("{first}\n{other}\n")).unwrap();
        let paths = SourcePaths {
            claude: log.display().to_string(),
            ..absent_sources(temp.path())
        };
        {
            let mut store = Store::open(&database).unwrap();
            synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(
                store.report(&Query::default()).unwrap().totals.total,
                Some(2)
            );
        }
        {
            let mut append = fs::OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(append, "{last}").unwrap();
        }
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(totals.records, 2);
        assert_eq!(totals.total, Some(57));
        assert!(!totals.incomplete);
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[0].changes,
            0
        );
    }

    #[test]
    fn claude_zero_only_fragments_complete_counts_without_empty_events() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("usage.jsonl");
        let partial = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","usage":{"input_tokens":12,"cache_read_input_tokens":30,"output_tokens":1}}}"#;
        let other_zero = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:01Z","message":{"id":"B","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#;
        let completes_a = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"cache_creation_input_tokens":0}}}"#;
        fs::write(&log, format!("{partial}\n{other_zero}\n{completes_a}\n")).unwrap();
        let paths = SourcePaths {
            claude: log.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (1, Some(43)));
        assert!(!totals.incomplete);
    }

    #[test]
    fn claude_zero_fragment_keeps_its_model_across_interleaving_and_restart() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("usage.jsonl");
        let database = temp.path().join("usage.sqlite3");
        let first = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#;
        let last = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"output_tokens":5}}}"#;
        fs::write(&log, format!("{first}\n{}\n", claude("B", 1))).unwrap();
        let paths = SourcePaths {
            claude: log.display().to_string(),
            ..absent_sources(temp.path())
        };
        {
            let mut store = Store::open(&database).unwrap();
            synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(store.report(&Query::default()).unwrap().totals.records, 1);
        }
        writeln!(
            fs::OpenOptions::new().append(true).open(&log).unwrap(),
            "{last}"
        )
        .unwrap();
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store
            .report(&Query {
                model: Some("claude-sonnet-4-6".into()),
                ..Query::default()
            })
            .unwrap()
            .totals;
        assert_eq!((totals.records, totals.total), (1, Some(5)));
        assert_eq!(totals.estimated_usd, Some(75_000_000));
    }

    #[test]
    fn claude_same_named_anonymous_logs_keep_separate_records() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("usage.sqlite3");
        let mut store = Store::open(&database).unwrap();
        for (folder, input) in [("甲", 10), ("乙", 20)] {
            let path = temp.path().join(folder).join("usage.jsonl");
            fs::create_dir(path.parent().unwrap()).unwrap();
            let line = format!(
                r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"usage":{{"input_tokens":{input},"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
            );
            fs::write(&path, format!("{line}\n")).unwrap();
            let old = Parser::new(Source::Claude, &namespace(&path), None)
                .parse_line(0, line.as_bytes())
                .unwrap()
                .unwrap();
            store
                .apply_batch(&file_key(Source::Claude, &path), &Cursor::default(), &[old])
                .unwrap();
        }
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(20)
        );
        let paths = SourcePaths {
            claude: temp.path().display().to_string(),
            ..absent_sources(temp.path())
        };
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[0].changes,
            0
        );
    }

    #[test]
    fn codex_fork_origins_are_stable_across_orders_and_missing_response_ids() {
        use serde_json::json;

        let orders = [
            ["A", "B", "C", "D"],
            ["A", "C", "B", "D"],
            ["B", "A", "C", "D"],
            ["B", "C", "A", "D"],
            ["C", "A", "B", "D"],
            ["C", "B", "A", "D"],
        ];
        for (order, mask) in orders
            .into_iter()
            .flat_map(|order| (0..8).map(move |mask| (order, mask)))
        {
            let with_id = [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, true];
            let temp = tempfile::tempdir().unwrap();
            let database = temp.path().join("usage.sqlite3");
            for thread in order {
                let index = (thread.as_bytes()[0] - b'A') as usize;
                let mut meta = json!({"type":"session_meta","payload":{"id":thread}});
                if let Some((parent, cutoff)) = match thread {
                    "B" => Some(("A", 5)),
                    "C" => Some(("B", 8)),
                    _ => None,
                } {
                    meta["payload"]["history_base"] = json!({
                        "thread_id":parent,"end_ordinal_exclusive":cutoff
                    });
                    if with_id[index] || thread == "C" {
                        meta["payload"]["forked_from_id"] = json!(parent);
                        meta["payload"]["forked_from_ordinal_exclusive"] = json!(cutoff);
                    }
                }
                let usage = |ordinal, input, id| {
                    let mut row = json!({
                        "type":"token_usage_record","ordinal":ordinal,
                        "timestamp":"2026-12-02T03:00:01Z",
                        "payload":{"model":"gpt-5.4","usage":{"input_tokens":input,"output_tokens":0}}
                    });
                    if with_id[index] {
                        row["payload"]["response_id"] = json!(id);
                    }
                    row
                };
                let log = temp.path().join(format!("{thread}.jsonl"));
                let mut contents = format!("{meta}\n{}\n", usage(4, 10, "shared"));
                if thread == "B" || thread == "C" {
                    contents.push_str(&format!("{}\n", usage(7, 15, "second")));
                }
                fs::write(&log, contents).unwrap();
                let paths = SourcePaths {
                    codex: log.display().to_string(),
                    ..absent_sources(temp.path())
                };
                synchronize(&mut Store::open(&database).unwrap(), &paths, |_, _| {}).unwrap();
            }
            let mut store = Store::open(&database).unwrap();
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (3, Some(35)),
                "{order:?} {with_id:?}"
            );
            let paths = SourcePaths {
                codex: temp.path().display().to_string(),
                ..absent_sources(temp.path())
            };
            assert_eq!(
                synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
                0
            );
        }
    }

    #[test]
    fn codex_inherited_response_repairs_a_duplicate_even_without_the_parent_file() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("child.jsonl");
        let response = r#"{"type":"token_usage_record","ordinal":4,"timestamp":"2026-12-02T03:00:00Z","payload":{"model":"gpt-5.4","response_id":"same","usage":{"input_tokens":7,"output_tokens":3,"cached_input_tokens":0}}}"#;
        let metadata = r#"{"type":"session_meta","ordinal":5,"payload":{"id":"child","forked_from_id":"parent","forked_from_ordinal_exclusive":5,"history_base":{"thread_id":"parent","end_ordinal_exclusive":5}}}"#;
        fs::write(&child, format!("{metadata}\n{response}\n")).unwrap();
        let paths = SourcePaths {
            codex: child.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        for thread in ["parent", "child"] {
            let mut parser = Parser::new(Source::Codex, "former", None);
            let metadata = format!(r#"{{"type":"session_meta","payload":{{"id":"{thread}"}}}}"#);
            parser.parse_line(0, metadata.as_bytes()).unwrap();
            let event = parser.parse_line(0, response.as_bytes()).unwrap().unwrap();
            store
                .apply_batch(
                    &file_key(Source::Codex, &child),
                    &Cursor::default(),
                    &[event],
                )
                .unwrap();
        }
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(20)
        );
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (1, Some(10)));

        let mut fresh = Store::open(&temp.path().join("child-only.sqlite3")).unwrap();
        synchronize(&mut fresh, &paths, |_, _| {}).unwrap();
        assert_eq!(
            fresh.report(&Query::default()).unwrap().totals.total,
            Some(10)
        );
    }

    #[test]
    fn codex_same_named_files_repair_an_old_collision_when_both_can_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("项目 A/usage.jsonl");
        let second = temp.path().join("项目 B/usage.jsonl");
        for (path, at, input) in [(&first, 1, 10), (&second, 2, 20)] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let content = codex(at, input).replace(r#""output_tokens":7"#, r#""output_tokens":0"#);
            fs::write(path, format!("{content}\n")).unwrap();
        }
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        for file in [&first, &second] {
            let mut parser = Parser::new(Source::Codex, &namespace(file), None);
            let event = parser
                .parse_line(0, &fs::read(file).unwrap())
                .unwrap()
                .unwrap();
            store
                .apply_batch(&file_key(Source::Codex, file), &Cursor::default(), &[event])
                .unwrap();
        }
        let old = store.report(&Query::default()).unwrap().totals;
        assert_eq!((old.records, old.total), (1, Some(20)));

        let mut paths = SourcePaths {
            codex: first.display().to_string(),
            ..absent_sources(temp.path())
        };
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let partial = store.report(&Query::default()).unwrap().totals;
        assert_eq!((partial.records, partial.total), (1, Some(20)));
        paths.codex = temp.path().display().to_string();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let corrected = store.report(&Query::default()).unwrap().totals;
        assert_eq!((corrected.records, corrected.total), (2, Some(30)));
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );

        let mut fresh = Store::open(&temp.path().join("new.sqlite3")).unwrap();
        synchronize(&mut fresh, &paths, |_, _| {}).unwrap();
        let totals = fresh.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
    }

    #[test]
    fn codex_old_projection_does_not_block_a_new_same_named_file() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("项目 A/usage.jsonl");
        let new = temp.path().join("项目 B/usage.jsonl");
        for (path, input) in [(&original, 10), (&new, 20)] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{}\n", codex_input(1, input))).unwrap();
        }
        let old = Parser::new(Source::Codex, &namespace(&original), None)
            .parse_line(0, &fs::read(&original).unwrap())
            .unwrap()
            .unwrap();
        for (index, order) in [[&original, &new], [&new, &original]]
            .into_iter()
            .enumerate()
        {
            let database = temp.path().join(format!("usage-{index}.sqlite3"));
            Store::open(&database)
                .unwrap()
                .apply_batch("legacy", &Cursor::default(), std::slice::from_ref(&old))
                .unwrap();
            for log in order {
                let paths = SourcePaths {
                    codex: log.display().to_string(),
                    ..absent_sources(temp.path())
                };
                synchronize(&mut Store::open(&database).unwrap(), &paths, |_, _| {}).unwrap();
            }
            let mut store = Store::open(&database).unwrap();
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!((totals.records, totals.total), (2, Some(30)));
            let paths = SourcePaths {
                codex: temp.path().display().to_string(),
                ..absent_sources(temp.path())
            };
            assert_eq!(
                synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
                0
            );
        }
    }

    #[test]
    fn codex_archive_and_appended_plain_copy_count_the_prefix_once_in_every_order() {
        for first_source in ["archive", "plain", "both"] {
            let temp = tempfile::tempdir().unwrap();
            let database = temp.path().join("usage.sqlite3");
            let compressed = temp.path().join("archived/usage.jsonl.zst");
            let plain = temp.path().join("sessions/usage.jsonl");
            fs::create_dir(compressed.parent().unwrap()).unwrap();
            fs::create_dir(plain.parent().unwrap()).unwrap();
            let first = format!("{}\n", codex_input(1, 10));
            fs::write(&compressed, archive(first.as_bytes())).unwrap();
            fs::write(&plain, format!("{first}{}\n", codex_input(2, 20))).unwrap();
            let mut store = Store::open(&database).unwrap();
            let mut paths = absent_sources(temp.path());
            if let Some(first) = match first_source {
                "archive" => Some(&compressed),
                "plain" => Some(&plain),
                _ => None,
            } {
                paths.codex = first.display().to_string();
                synchronize(&mut store, &paths, |_, _| {}).unwrap();
            }
            paths.codex = temp.path().display().to_string();
            synchronize(&mut store, &paths, |_, _| {}).unwrap();
            drop(store);
            // An older database can correctly group snapshots of unequal lengths.
            rusqlite::Connection::open(&database)
                .unwrap()
                .pragma_update(None, "user_version", 2)
                .unwrap();
            let mut store = Store::open(&database).unwrap();
            assert_eq!(
                synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
                0
            );
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (2, Some(30)),
                "{first_source}"
            );
            assert_eq!(
                synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
                0
            );
        }
    }

    #[test]
    fn codex_repairs_an_already_counted_archive_when_its_plain_prefix_is_proven() {
        use rusqlite::Connection;

        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("usage.sqlite3");
        let compressed = temp.path().join("usage.jsonl.zst");
        let plain = temp.path().join("usage.jsonl");
        let first = format!("{}\n", codex_input(1, 10));
        fs::write(&compressed, archive(first.as_bytes())).unwrap();
        fs::write(&plain, format!("{first}{}\n", codex_input(2, 20))).unwrap();
        let mut paths = SourcePaths {
            codex: plain.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();

        let fixture = Connection::open(&database).unwrap();
        let name = format!(
            "{:016x}",
            hash_bytes(rollout_name(&plain, RolloutKind::Plain).as_encoded_bytes())
        );
        fixture
            .execute(
                "UPDATE rollout_files SET name_key = 'hidden-from-the-old-importer'",
                [],
            )
            .unwrap();
        paths.codex = compressed.display().to_string();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        fixture
            .execute("UPDATE rollout_files SET name_key = ?1", [&name])
            .unwrap();
        fixture.pragma_update(None, "user_version", 2).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (3, Some(40)));
        drop(fixture);
        drop(store);

        paths.codex = temp.path().display().to_string();
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }

    #[test]
    fn codex_legacy_rename_is_reconciled_with_a_verified_cursor() {
        use rusqlite::Connection;

        for already_duplicated in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let database = temp.path().join("旧版用量.sqlite3");
            let original = temp.path().join("原 名.jsonl");
            let renamed = temp.path().join("新 名.jsonl");
            let contents = format!("{}\n", codex_input(1, 10));
            fs::write(&original, &contents).unwrap();
            let mut store = Store::open(&database).unwrap();
            let file = File::open(&original).unwrap();
            let created = file.metadata().unwrap().created().ok();
            let mut parser = Parser::new(Source::Codex, &namespace(&original), None);
            let event = parser.parse_line(0, contents.as_bytes()).unwrap().unwrap();
            let original_key = path_key(Source::Codex, &original);
            let mut old = checkpoint(&parser, contents.len() as u64);
            old.guard = guard(&mut BufReader::new(file), old.offset, created).unwrap();
            store.apply_batch(&original_key, &old, &[event]).unwrap();
            fs::rename(&original, &renamed).unwrap();
            let paths = SourcePaths {
                codex: renamed.display().to_string(),
                ..absent_sources(temp.path())
            };
            if already_duplicated {
                let fixture = Connection::open(&database).unwrap();
                fixture
                    .execute(
                        "UPDATE sync_cursors SET state='rollout-retired:' WHERE cursor_key=?1",
                        [&original_key],
                    )
                    .unwrap();
                synchronize(&mut store, &paths, |_, _| {}).unwrap();
                assert_eq!(
                    store.report(&Query::default()).unwrap().totals.total,
                    Some(20)
                );
                store.apply_batch(&original_key, &old, &[]).unwrap();
            }
            drop(store);
            Connection::open(&database)
                .unwrap()
                .pragma_update(None, "user_version", if already_duplicated { 2 } else { 0 })
                .unwrap();
            for _ in 0..2 {
                let mut store = Store::open(&database).unwrap();
                synchronize(&mut store, &paths, |_, _| {}).unwrap();
                let totals = store.report(&Query::default()).unwrap().totals;
                assert_eq!(
                    (totals.records, totals.total),
                    (1, Some(10)),
                    "{already_duplicated:?}"
                );
            }
        }
    }

    #[test]
    fn codex_physical_move_and_replaced_filename_keep_their_own_usage() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("usage.jsonl");
        let moved = temp.path().join("移动 后/renamed.jsonl");
        let archived = temp.path().join("usage.jsonl.zst");
        let first = format!("{}\n", codex_input(1, 10));
        fs::write(&original, &first).unwrap();
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let paths = SourcePaths {
            codex: temp.path().display().to_string(),
            ..absent_sources(temp.path())
        };
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        fs::write(&archived, archive(first.as_bytes())).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        fs::create_dir(moved.parent().unwrap()).unwrap();
        fs::rename(&original, &moved).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(10)
        );
        fs::write(&original, format!("{}\n", codex_input(2, 20))).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
        fs::write(&original, format!("{}\n", codex_input(3, 30))).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (3, Some(60)));
    }

    #[test]
    fn codex_rename_and_replace_together_keep_the_same_total_in_both_orders() {
        for moved_first in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let database = temp.path().join("usage.sqlite3");
            let active = temp.path().join("usage.jsonl");
            let moved = temp.path().join("轮换 后.jsonl");
            fs::write(&active, format!("{}\n", codex_input(1, 10))).unwrap();
            let mut store = Store::open(&database).unwrap();
            let paths = SourcePaths {
                codex: temp.path().display().to_string(),
                ..absent_sources(temp.path())
            };
            synchronize(&mut store, &paths, |_, _| {}).unwrap();
            fs::rename(&active, &moved).unwrap();
            fs::write(&active, format!("{}\n", codex_input(2, 20))).unwrap();
            let order = if moved_first {
                [&moved, &active]
            } else {
                [&active, &moved]
            };
            for path in order {
                let file = RolloutPath::new(Source::Codex, path.clone(), RolloutKind::Plain);
                visit_file(
                    Source::Codex,
                    &file,
                    &RolloutCatalog::new(),
                    &mut store,
                    &mut SourceStats::default(),
                    &mut |_| {},
                )
                .unwrap();
            }
            drop(store);
            let mut store = Store::open(&database).unwrap();
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (2, Some(30)),
                "{moved_first:?}"
            );
            assert_eq!(
                synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
                0
            );
        }
    }

    #[test]
    fn codex_replays_a_split_alias_written_by_the_trial_version() {
        use rusqlite::{Connection, params};

        for (version, replacement, archive_first) in [
            (1, 20, false),
            (1, 200, false),
            (1, 200, true),
            (2, 200, false),
            (2, 200, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let database = temp.path().join("usage.sqlite3");
            let plain = temp.path().join("usage.jsonl");
            let compressed = temp.path().join("usage.jsonl.zst");
            let scope = "file-shared-by-trial";
            let first = format!("{}\n", codex_input(1, 10));
            let second = format!("{}\n", codex_input(2, replacement));
            fs::write(&plain, &second).unwrap();
            fs::write(&compressed, archive(first.as_bytes())).unwrap();
            {
                let mut store = Store::open(&database).unwrap();
                for contents in [&first, &second] {
                    let event = Parser::new(Source::Codex, scope, None)
                        .parse_line(0, contents.as_bytes())
                        .unwrap()
                        .unwrap();
                    store
                        .apply_batch("trial", &Cursor::default(), &[event])
                        .unwrap();
                }
                assert_eq!(
                    store.report(&Query::default()).unwrap().totals.total,
                    Some(replacement)
                );
            }
            let old = Connection::open(&database).unwrap();
            if version == 1 {
                old.execute_batch(
                    "DROP INDEX rollout_by_physical_id;
                 ALTER TABLE rollout_files DROP COLUMN physical_id;
                 ALTER TABLE rollout_files DROP COLUMN prior_scope;",
                )
                .unwrap();
            }
            old.pragma_update(None, "user_version", version).unwrap();
            for (path, kind, contents) in [
                (&plain, RolloutKind::Plain, second),
                (&compressed, RolloutKind::Compressed, first),
            ] {
                let key = file_key(Source::Codex, path);
                let name = format!(
                    "{:016x}",
                    hash_bytes(rollout_name(path, kind).as_encoded_bytes())
                );
                old.execute(
                "INSERT INTO rollout_files (cursor_key, name_key, namespace, compressed, content_length, content_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    key,
                    name,
                    scope,
                    matches!(kind, RolloutKind::Compressed),
                    contents.len() as i64,
                    hash_bytes(contents.as_bytes()) as i64
                ],
            )
            .unwrap();
            }
            drop(old);
            let mut store = Store::open(&database).unwrap();
            let paths = SourcePaths {
                codex: temp.path().display().to_string(),
                ..absent_sources(temp.path())
            };
            if version == 2 && archive_first {
                let archive_only = SourcePaths {
                    codex: compressed.display().to_string(),
                    ..paths.clone()
                };
                synchronize(&mut store, &archive_only, |_, _| {}).unwrap();
                let totals = store.report(&Query::default()).unwrap().totals;
                assert_eq!((totals.records, totals.total), (1, Some(replacement)));
            }
            let order = if archive_first {
                [
                    (&compressed, RolloutKind::Compressed),
                    (&plain, RolloutKind::Plain),
                ]
            } else {
                [
                    (&plain, RolloutKind::Plain),
                    (&compressed, RolloutKind::Compressed),
                ]
            };
            let files =
                order.map(|(path, kind)| RolloutPath::new(Source::Codex, path.clone(), kind));
            let catalog = files.iter().map(|file| (file.key.as_str(), file)).collect();
            audit_rollouts(&mut store, &catalog).unwrap();
            for file in &files {
                visit_file(
                    Source::Codex,
                    file,
                    &catalog,
                    &mut store,
                    &mut SourceStats::default(),
                    &mut |_| {},
                )
                .unwrap();
            }
            drop(store);
            let mut store = Store::open(&database).unwrap();
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (2, Some(10 + replacement)),
                "{version} {replacement} {archive_first}"
            );
            assert_eq!(
                synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
                0
            );
        }
    }

    #[test]
    fn codex_only_reuses_one_plain_identity_per_verified_archive() {
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("usage.jsonl.zst");
        let contents = format!("{}\n", codex(1, 10));
        fs::write(&archive_path, archive(contents.as_bytes())).unwrap();
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let paths = SourcePaths {
            codex: temp.path().display().to_string(),
            ..absent_sources(temp.path())
        };
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        for dir in ["first", "second"] {
            let dir = temp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("usage.jsonl"), &contents).unwrap();
        }
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(34)));
    }

    #[test]
    fn codex_verifies_sibling_copies_without_hiding_other_same_named_archives() {
        let temp = tempfile::tempdir().unwrap();
        for dir in ["first", "second", "third"] {
            fs::create_dir(temp.path().join(dir)).unwrap();
        }
        let shared = format!("{}\n", codex(1, 10));
        let other = format!("{}\n", codex(2, 20));
        for dir in ["first", "second"] {
            fs::write(temp.path().join(dir).join("usage.jsonl"), &shared).unwrap();
        }
        fs::write(
            temp.path().join("first/usage.jsonl.zst"),
            archive(shared.as_bytes()),
        )
        .unwrap();
        fs::write(
            temp.path().join("third/usage.jsonl.zst"),
            archive(other.as_bytes()),
        )
        .unwrap();
        let paths = SourcePaths {
            codex: temp.path().display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (3, Some(61)));
    }

    #[test]
    fn incremental_sync_retries_tail_and_handles_truncation_in_unicode_path() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("合成 会话");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("会话 一.jsonl");
        let codex = temp.path().join("absent");
        let paths = SourcePaths {
            claude: dir.display().to_string(),
            codex: codex.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let first = claude("one", 11);
        let second = claude("two", 20);
        let split = second.len() / 2;
        fs::write(&path, format!("{first}\n{{broken}}\n{}", &second[..split])).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(stats[0].changes, 1);
        assert_eq!(stats[0].skipped, 1);
        assert!(!stats[1].found);
        let retry = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(retry[0].changes, 0);
        assert_eq!(retry[0].skipped, 0);

        let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(writer, "{}", &second[split..]).unwrap();
        drop(writer);
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(65)
        );

        fs::write(&path, format!("{first}\n{}\n", claude("three", 30))).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let total = store.report(&Query::default()).unwrap().totals;
        assert_eq!(total.records, 3);
        assert_eq!(total.total, Some(112));
    }

    fn absent_sources(root: &Path) -> SourcePaths {
        let absent = root.join("absent").display().to_string();
        SourcePaths {
            claude: absent.clone(),
            codex: absent.clone(),
            opencode: absent.clone(),
            gemini: absent.clone(),
            antigravity: absent,
        }
    }

    #[test]
    fn a_long_line_is_skipped_once_with_a_bounded_buffer() {
        let mut bytes = vec![b'x'; MAX_LINE + 10];
        bytes.extend_from_slice(b"\nnext\npartial");
        let mut input = BufReader::with_capacity(1024, bytes.as_slice());
        let mut line = Vec::new();
        let first = read_line(&mut input, &mut line, bytes.len() as u64)
            .unwrap()
            .unwrap();
        assert_eq!(first, (MAX_LINE as u64 + 11, true));
        assert!(line.len() <= MAX_LINE);
        let remaining = bytes.len() as u64 - first.0;
        assert_eq!(
            read_line(&mut input, &mut line, remaining).unwrap(),
            Some((5, false))
        );
        assert_eq!(line, b"next\n");
        assert_eq!(
            read_line(&mut input, &mut line, remaining - 5).unwrap(),
            None
        );
    }
}
