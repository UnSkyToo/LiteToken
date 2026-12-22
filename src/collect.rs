use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::adapters::Parser;
use crate::domain::{Cursor, Source, SourcePaths};
use crate::ingestion::IngestRecord;
use crate::store::Store;

mod change;
mod claude;
mod codex;
mod codex_inference;
mod codex_lineage;
mod legacy;
mod native;
#[cfg(test)]
mod reconciliation_tests;
mod rollouts;
pub(crate) mod titles;
pub(crate) use codex_lineage::LineageCache;
pub(crate) use rollouts::file_id;

use legacy::{
    finish_legacy_prefix, infer_legacy_scope, recognize_unrenamed_legacy_scopes,
    verified_legacy_cursor,
};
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
    pub verify_contents: bool,
    pub paths: Vec<String>,
    pub found: bool,
    pub files: u64,
    pub compressed_files: u64,
    pub changes: usize,
    pub conflicts: u64,
    pub skipped: u64,
    pub io_errors: u64,
    #[cfg(test)]
    pub claude_verified_bytes: u64,
    #[cfg(test)]
    pub claude_parsed_bytes: u64,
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

#[cfg(test)]
pub(crate) fn synchronize(
    store: &mut Store,
    paths: &SourcePaths,
    progress: impl FnMut(Source, &SourceStats),
) -> rusqlite::Result<SyncStats> {
    synchronize_with_verification(store, paths, false, progress)
}

#[cfg(test)]
pub(crate) fn synchronize_with_verification(
    store: &mut Store,
    paths: &SourcePaths,
    verify_contents: bool,
    progress: impl FnMut(Source, &SourceStats),
) -> rusqlite::Result<SyncStats> {
    synchronize_cached(
        store,
        paths,
        verify_contents,
        &mut LineageCache::default(),
        progress,
    )
}

pub(crate) fn synchronize_cached(
    store: &mut Store,
    paths: &SourcePaths,
    verify_contents: bool,
    lineage: &mut LineageCache,
    mut progress: impl FnMut(Source, &SourceStats),
) -> rusqlite::Result<SyncStats> {
    let mut result: SyncStats = std::array::from_fn(|_| SourceStats {
        verify_contents,
        ..SourceStats::default()
    });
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
        if source == Source::Claude {
            stats.conflicts = store.claude_conflicts()?;
        } else if source == Source::Codex {
            stats.conflicts = store.codex_replay_conflicts()?;
            codex_inference::sync(store, &paths.codex, &files, stats, &mut report)?;
            if verify_contents {
                lineage.clear()
            }
            codex_lineage::sync(store, &paths.codex, &files, lineage, || report(stats))?;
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
    (source != Source::Codex
        || !(plain_name.eq_ignore_ascii_case("history.jsonl")
            || plain_name.eq_ignore_ascii_case("session_index.jsonl")))
    .then_some(kind)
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
    let stamp = change::stamp(&file);
    let metadata = file.metadata()?;
    let size = metadata.len();
    let created = metadata.created().ok();
    let legacy_namespace = namespace(path);
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Plain)?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file);
    let mut cursor = store.cursor(file_key)?.unwrap_or_default();
    if cursor.offset != 0 && !valid_rollout_cursor(source, &cursor) {
        return Err(ScanError::File);
    }
    let codex_history = source == Source::Codex && codex::needs_backfill(&cursor);
    let current_format = cursor.state.starts_with(rollout_cursor_prefix(source)) || codex_history;
    let prior_offset = cursor.offset;
    let old_codex = (source == Source::Codex
        && current_format
        && cursor.offset != 0
        && codex::Verified::read(&cursor).is_none())
    .then_some(cursor.offset);
    let legacy = if source == Source::Codex {
        verified_legacy_cursor(store, &mut reader, size, created)?
    } else {
        None
    };
    let mut checked_prefix = None;
    let upgrading_claude = source == Source::Claude
        && cursor.state.starts_with("rollout-v3:")
        && cursor.offset != 0
        && cursor.offset <= size
        && rollout.cursor_matches_handle()
        && guard(&mut reader, cursor.offset, created)? == cursor.guard;
    let mut reuse_stable_scope = false;
    if source == Source::Claude {
        let origin = rollout.physical_id().unwrap_or(file_key);
        let old_prefix = old_claude_state(&cursor.state).is_some();
        if !(current_format || old_prefix)
            || cursor.offset == 0
            || !rollout.cursor_matches_handle()
            || !rollout.has_prefix_at(cursor.offset)
            || cursor.offset > size
        {
            cursor = Cursor::default();
        } else {
            // Older databases and stale paths of a moved file lack evidence
            // that the physical file's fragments belong to this checkpoint.
            if store.claude_prefix_matches(origin, file_key)? {
                checked_prefix = if old_prefix {
                    Some(claude::backfill_attribution(
                        store,
                        &mut reader,
                        &rollout,
                        file_key,
                        &mut cursor,
                        stats,
                        progress,
                    )?)
                } else {
                    let reusable = stamp.as_deref().filter(|_| cursor.offset == size);
                    claude::verify_prefix(&mut reader, &cursor, reusable, stats)?
                };
                if checked_prefix.is_none() {
                    return Ok(());
                }
            }
            if checked_prefix.is_none_or(|prefix| !rollout.matches_saved_prefix(prefix)) {
                // Stable-only files have no offset keys to retire on correction.
                reuse_stable_scope = !Parser::new(source, "", Some(parser_state(source, &cursor)))
                    .uses_file_namespace();
                cursor = Cursor::default();
            } else if cursor.offset == complete_line_end(&mut reader, cursor.offset, size)? {
                if let Some(stamp) = stamp {
                    cursor.guard = change::verified(&stamp);
                    store.begin_batch()?.commit(file_key, &cursor)?;
                }
                return Ok(());
            }
        }
    } else if legacy.is_some()
        || !current_format
        || !rollout.cursor_matches_handle()
        || cursor.offset > size
        || (cursor.offset != 0 && guard(&mut reader, cursor.offset, created)? != cursor.guard)
    {
        cursor = Cursor::default();
    } else if codex_history && cursor.offset != 0 {
        codex::plain(store, &mut reader, &rollout, file_key, &mut cursor, || {
            progress(stats)
        })?;
    } else if cursor.offset != 0 {
        if let Some(saved) = codex::Verified::read(&cursor)
            && let Some(prefix) = saved.prefix
        {
            if !stats.verify_contents
                && cursor.offset == size
                && let (Some(now), Some(prior)) = (&stamp, &saved.change)
                && change::reusable(prior, now)
                && change::stamp(reader.get_ref()) == stamp
            {
                return Ok(());
            }
            let actual = Fingerprint::default().through(&mut reader, cursor.offset)?;
            if actual == prefix
                && (!rollout.has_prefix_at(cursor.offset) || rollout.matches_saved_prefix(actual))
            {
                if cursor.offset == size
                    && let Some(now) = &stamp
                    && change::stamp(reader.get_ref()) == stamp
                    && !saved
                        .change
                        .as_ref()
                        .is_some_and(|s| change::reusable(s, now))
                {
                    let parser = Parser::new(source, "", Some(parser_state(source, &cursor)));
                    cursor.state = codex::Verified {
                        change: Some(change::verified(now)),
                        ..saved
                    }
                    .save(&parser);
                    store.begin_batch()?.commit(file_key, &cursor)?;
                }
            } else {
                cursor = Cursor::default();
            }
            checked_prefix = Some(actual);
        } else {
            // Pre-digest v7: the edge guard cannot authenticate the middle.
            // Reconstruct state and reconcile stable keys once, in log order.
            cursor = Cursor::default();
        }
    }
    let complete_size = complete_line_end(&mut reader, cursor.offset, size)?;
    if cursor.offset == complete_size {
        return Ok(());
    }
    rollout.resolve(
        store,
        entry,
        catalog,
        cursor.offset != 0 || reuse_stable_scope,
        source == Source::Codex && !current_format,
        |requested| {
            let length = requested.unwrap_or(complete_size);
            if length > complete_size {
                return Ok(None);
            }
            if let Some(prefix) = checked_prefix
                && prefix.length() == length
            {
                return Ok(Some(prefix));
            }
            checked_prefix = Some(Fingerprint::default().through(&mut reader, length)?);
            #[cfg(test)]
            if source == Source::Claude {
                stats.claude_verified_bytes += length;
            }
            Ok(checked_prefix)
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
    let fingerprint = match checked_prefix.filter(|p| p.length() == cursor.offset) {
        Some(prefix) => prefix,
        None if source == Source::Codex && !rollout.has_prefix_at(cursor.offset) => {
            Fingerprint::default().through(&mut reader, cursor.offset)?
        }
        None => rollout.verified_prefix(cursor.offset),
    };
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
    if source == Source::Claude {
        return claude::Log {
            reader,
            stamp,
            complete_size,
            rollout,
            file_key,
            upgrading: upgrading_claude,
        }
        .scan(store, parser, fingerprint, stats, progress);
    }
    let mut saved_offset = cursor.offset;
    let replay = prior_offset != 0 && cursor.offset == 0;
    let origin = rollout.physical_id().unwrap_or(file_key);
    let mut reader = rollouts::DigestReader {
        inner: &mut reader,
        digest: fingerprint,
    };
    if let Some(limit) = old_codex
        && cursor.offset == 0
        && legacy.is_none()
    {
        // Do not publish a new parser checkpoint in the middle of a
        // migration: retrying must also compare the remaining old aliases.
        parser.compare_codex_prefix(limit);
        let batch = store.begin_batch()?;
        let mut changes = 0;
        let mut skipped = 0;
        let (end, parser) = scan_lines(
            &mut reader,
            complete_size,
            parser,
            0,
            |_, _, _, records, count| {
                changes += batch.write_codex_file(records, origin, false)?;
                skipped += count;
                progress(stats);
                Ok(())
            },
        )?;
        if end != complete_size
            || reader.digest.length() != end
            || ((stamp.is_none() || change::stamp(reader.inner.get_ref()) != stamp)
                && Fingerprint::default().through(reader.inner, end)? != reader.digest)
        {
            return Err(ScanError::File);
        }
        if parser.uses_file_namespace() {
            batch.record_rollout(
                file_key,
                &rollout.name,
                false,
                &rollout.identity(reader.digest),
            )?;
        }
        let cursor = Cursor {
            offset: end,
            state: codex::Verified {
                offset: end,
                prefix: Some(reader.digest),
                change: stamp.as_deref().map(change::verified),
            }
            .save(&parser),
            guard: guard(reader.inner, end, created)?,
        };
        batch.commit(file_key, &cursor)?;
        stats.changes += changes;
        stats.skipped += skipped;
        return Ok(());
    }
    scan_lines(
        &mut reader,
        complete_size,
        parser,
        cursor.offset,
        |reader, offset, parser, events, skipped| {
            if reader.digest.length() != offset {
                return Err(ScanError::File);
            }
            if offset != saved_offset {
                let identity = parser
                    .uses_file_namespace()
                    .then(|| rollout.identity(reader.digest));
                let mut change = None;
                if offset == complete_size {
                    if stamp.is_some() && change::stamp(reader.inner.get_ref()) == stamp {
                        change = stamp.as_deref().map(change::verified);
                    } else if Fingerprint::default().through(reader.inner, offset)? != reader.digest
                    {
                        return Err(ScanError::File);
                    }
                }
                let cursor = Cursor {
                    offset,
                    state: codex::Verified {
                        offset,
                        prefix: Some(reader.digest),
                        change,
                    }
                    .save(parser),
                    guard: guard(reader.inner, offset, created)?,
                };
                let batch = store.begin_batch()?;
                let changes = batch.write_codex_file(events, origin, replay)?;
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
    let mut cursor = store.cursor(file_key)?.unwrap_or_default();
    if !valid_rollout_cursor(Source::Codex, &cursor) {
        return Err(ScanError::File);
    }
    let codex_history = codex::needs_backfill(&cursor);
    let current_format = (cursor
        .state
        .starts_with(rollout_cursor_prefix(Source::Codex))
        || codex_history)
        && rollout.cursor_matches_handle();
    let legacy = store.legacy_archive_cursor(&complete_guard)?;
    let unchanged = current_format
        && cursor.guard == complete_guard
        && legacy.is_none()
        && (codex_history || codex::Verified::read(&cursor).is_some());
    let size = file.metadata()?.len();
    let plain = rollout.matching_plain_copy(store, path, catalog, unchanged, |requested| {
        archive_digest(&file, size, requested)
    })?;
    if unchanged && plain.is_none() {
        if codex_history {
            codex::archive(store, &file, &rollout, file_key, &mut cursor, || {
                progress(stats)
            })?;
        }
        return Ok(());
    }

    let mut offset = if current_format
        && !codex_history
        && cursor.guard == pending_guard
        && plain.is_none()
        && legacy.is_none()
    {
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
    if offset == 0
        && current_format
        && cursor.offset != 0
        && codex::Verified::read(&cursor).is_none()
    {
        parser.compare_codex_prefix(cursor.offset);
    }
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
            changes +=
                batch.write_codex_file(events, rollout.physical_id().unwrap_or(file_key), false)?;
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
    let cursor = Cursor {
        offset,
        state: codex::Verified {
            offset,
            prefix: None,
            change: None,
        }
        .save(&parser),
        guard: complete_guard,
    };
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

fn old_claude_state(state: &str) -> Option<&str> {
    state
        .strip_prefix("rollout-v4:")
        .or_else(|| state.strip_prefix("claude-v5:"))
}

fn valid_rollout_cursor(source: Source, cursor: &Cursor) -> bool {
    let Some((version, json)) = cursor.state.split_once(':') else {
        return !cursor.state.starts_with("rollout-") && !cursor.state.starts_with("claude-");
    };
    let recognized = match source {
        Source::Codex => matches!(version, "rollout-v5" | "rollout-v6" | "rollout-v7"),
        Source::Claude => matches!(version, "rollout-v4" | "claude-v5" | "claude-v6"),
        _ => false,
    };
    if !recognized {
        // Other legacy cursors only participate in a full replay.
        return true;
    }
    Parser::valid_checkpoint(
        source,
        json,
        cursor.state.starts_with(rollout_cursor_prefix(source)),
    ) && (source != Source::Codex || codex::valid_proof(cursor, json))
}

/// Only the adapter owning the cursor can validate its serialized state.
/// Non-adapter keys belong to library clients of Store::apply_batch.
pub(crate) fn valid_cursor(key: &str, cursor: &Cursor) -> bool {
    let Some((name, _)) = key.split_once(':') else {
        return true;
    };
    let Some(source) = Source::ALL.into_iter().find(|s| s.id() == name) else {
        return true;
    };
    if cursor == &Cursor::default() {
        return true;
    }
    match source {
        Source::Codex | Source::Claude => {
            if source == Source::Codex
                && matches!(
                    cursor.state.as_str(),
                    "rollout-retired:" | "rollout-review:"
                )
            {
                return true;
            }
            if let Some((version, json)) = cursor.state.split_once(':')
                && (version.starts_with("rollout-") || version.starts_with("claude-"))
            {
                let older = matches!(version, "rollout-v1" | "rollout-v2" | "rollout-v3")
                    || (source == Source::Codex && version == "rollout-v4");
                if older {
                    return serde_json::from_str::<serde_json::Value>(json)
                        .is_ok_and(|v| v.is_object());
                }
                if !(cursor.state.starts_with(rollout_cursor_prefix(source))
                    || (source == Source::Claude && old_claude_state(&cursor.state).is_some())
                    || (source == Source::Codex && codex::needs_backfill(cursor)))
                {
                    return false;
                }
                return valid_rollout_cursor(source, cursor);
            }
            cursor.state.is_empty()
                || serde_json::from_str::<serde_json::Value>(&cursor.state)
                    .is_ok_and(|v| v.is_object())
        }
        _ => native::valid_cursor(source, cursor),
    }
}

fn rollout_cursor_prefix(source: Source) -> &'static str {
    if source == Source::Codex {
        "rollout-v7:"
    } else {
        "claude-v6:"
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
        .or_else(|| old_claude_state(&cursor.state))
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
mod tests;
