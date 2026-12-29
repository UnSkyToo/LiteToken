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
mod codex_inference;
mod codex_lineage;
mod native;
#[cfg(test)]
mod reconciliation_tests;
mod rollouts;
mod staging;
pub(crate) mod titles;
mod verification;
use crate::ingestion::cursor::{Verified, checked_rollout_cursor, rollout_cursor_prefix};
use codex_lineage::LineageCache;

#[derive(Default)]
pub(crate) struct SyncCache {
    pub(crate) lineage: LineageCache,
    opencode: Option<native::opencode::WalWatch>,
}

use rollouts::{Fingerprint, PlainGrowth, RolloutCatalog, RolloutFile, RolloutPath};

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
    #[cfg(feature = "diagnostics")]
    pub read_ahead: Duration,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStep {
    /// First pass of a manual refresh, without directory reconstruction.
    Incremental,
    /// Incremental usage is committed. The full check is still pending.
    Verifying,
    Reading {
        source: Source,
        // The current file counts as started, not completed. Only sources
        // that already enumerate a complete catalog have a denominator.
        files: u64,
        total: Option<u64>,
    },
    /// Every source has committed its usage. Only directory evidence follows.
    CodexLinks,
    Rollups,
}

#[cfg(test)]
pub(crate) fn synchronize(
    store: &mut Store,
    paths: &SourcePaths,
    progress: impl FnMut(SyncStep, usize),
) -> rusqlite::Result<SyncStats> {
    synchronize_with_verification(store, paths, false, progress)
}

#[cfg(test)]
pub(crate) fn synchronize_with_verification(
    store: &mut Store,
    paths: &SourcePaths,
    verify_contents: bool,
    progress: impl FnMut(SyncStep, usize),
) -> rusqlite::Result<SyncStats> {
    synchronize_cached(
        store,
        paths,
        verify_contents,
        &mut SyncCache::default(),
        progress,
    )
}

pub(crate) fn synchronize_cached(
    store: &mut Store,
    paths: &SourcePaths,
    verify_contents: bool,
    cache: &mut SyncCache,
    mut progress: impl FnMut(SyncStep, usize),
) -> rusqlite::Result<SyncStats> {
    let pass = if verify_contents {
        Pass::Full
    } else {
        Pass::Incremental
    };
    run_pass(store, paths, pass, cache, &mut progress)
}

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Incremental,
    Preview,
    Full,
}

pub(crate) fn preview_usage(
    store: &mut Store,
    paths: &SourcePaths,
    cache: &mut SyncCache,
) -> rusqlite::Result<SyncStats> {
    run_pass(store, paths, Pass::Preview, cache, &mut |_, _| {})
}

// Share the scan across the preview and reporting callbacks. Only the
// throttled progress notifications need dynamic dispatch.
fn run_pass(
    store: &mut Store,
    paths: &SourcePaths,
    pass: Pass,
    cache: &mut SyncCache,
    progress: &mut dyn FnMut(SyncStep, usize),
) -> rusqlite::Result<SyncStats> {
    if pass == Pass::Full {
        // Check every source and reconstruct the overlay. Only validated
        // per-file parsing results may survive across full checks.
        cache.opencode = None;
        cache.lineage.receipt = None;
    }
    std::thread::scope(|scope| {
        let reader = native::opencode::prefetch(
            scope,
            &paths.opencode,
            store,
            &mut cache.opencode,
            pass == Pass::Full,
        )?;
        scan_sources(store, paths, pass, cache, reader, progress)
    })
}

fn scan_sources(
    store: &mut Store,
    paths: &SourcePaths,
    pass: Pass,
    cache: &mut SyncCache,
    mut reader: Option<native::opencode::Prefetch<'_>>,
    progress: &mut dyn FnMut(SyncStep, usize),
) -> rusqlite::Result<SyncStats> {
    let mut result: SyncStats = std::array::from_fn(|_| SourceStats {
        verify_contents: pass == Pass::Full,
        ..SourceStats::default()
    });
    let mut codex_files = Vec::new();
    let mut prior_changes = 0usize;
    for (source, stats) in Source::ALL.into_iter().zip(result.iter_mut()) {
        let reading = |files, total| SyncStep::Reading {
            source,
            files,
            total,
        };
        progress(reading(0, None), prior_changes);
        let mut last_progress = Instant::now();
        #[cfg(feature = "diagnostics")]
        let started = last_progress;
        let mut notify = |step, stats: &SourceStats, immediate: bool| {
            if immediate || last_progress.elapsed() >= Duration::from_millis(350) {
                last_progress = Instant::now();
                progress(step, prior_changes.saturating_add(stats.changes));
            }
        };
        let mut files = Vec::new();
        if !matches!(source, Source::Claude | Source::Codex) {
            let mut report = |s: &SourceStats| notify(reading(s.files, None), s, false);
            if source == Source::OpenCode
                && let Some(job) = reader.take()
                && let Some(prepared) = job.join().ok().flatten()
                && prepared.apply(&paths.opencode, store, stats, &mut cache.opencode)?
            {
                report(stats);
            } else {
                native::sync_cached(
                    source,
                    paths.get(source),
                    store,
                    stats,
                    &mut cache.opencode,
                    &mut report,
                )?;
            }
            #[cfg(feature = "diagnostics")]
            if pass != Pass::Preview {
                crate::diagnostics::source(started, source, stats);
            }
            prior_changes = prior_changes.saturating_add(stats.changes);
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
        }
        let total = files.len() as u64;
        if total > 0 {
            // A large first file may take seconds before its first commit.
            notify(reading(1, Some(total)), stats, true);
        }
        let mut report = |s: &SourceStats| notify(reading(s.files, Some(total)), s, false);
        for kind in [RolloutKind::Plain, RolloutKind::Compressed] {
            let ordered: Vec<_> = files.iter().filter(|file| file.kind == kind).collect();
            for group in ordered.chunks(verification::GROUP_SIZE) {
                let mut checks = if source == Source::Codex && stats.verify_contents {
                    verification::Group::prepare(store, group)?
                } else {
                    verification::Group::default()
                };
                for file in group {
                    visit_file(
                        source,
                        file,
                        &catalog,
                        store,
                        stats,
                        &mut checks,
                        &mut report,
                    )?;
                }
                checks.flush(store)?;
            }
        }
        if source == Source::Codex {
            stats.conflicts = store.codex_replay_conflicts()?;
            codex_files = files;
        }
        #[cfg(feature = "diagnostics")]
        if pass != Pass::Preview {
            crate::diagnostics::source(started, source, stats);
        }
        prior_changes = prior_changes.saturating_add(stats.changes);
    }
    if pass == Pass::Preview {
        return Ok(result);
    }
    // This notification is the early read barrier for the tray. No source
    // can add usage or change pricing after it in this synchronization.
    progress(SyncStep::CodexLinks, prior_changes);
    let mut last = Instant::now();
    let mut report = || {
        if last.elapsed() >= Duration::from_millis(350) {
            last = Instant::now();
            progress(SyncStep::CodexLinks, prior_changes);
        }
    };
    let lineage = &mut cache.lineage;
    let (registry, index) = codex_lineage::indexes(store, &paths.codex, &codex_files, lineage)?;
    codex_inference::sync(store, registry, &codex_files, &mut report)?;
    codex_lineage::sync(store, index, &codex_files, lineage, report)?;
    Ok(result)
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
    checks: &mut verification::Group<'_>,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    stats.files += 1;
    progress(stats);
    let result = match file.kind {
        RolloutKind::Plain => scan_file(source, file, catalog, store, stats, checks, progress),
        RolloutKind::Compressed => {
            stats.compressed_files += 1;
            scan_archive(file, catalog, store, stats, checks, progress)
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
    checks: &mut verification::Group<'_>,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let path = &entry.path;
    let file_key = entry.key.as_str();
    let file = File::open(path)?;
    let stamp = change::stamp(&file);
    let metadata = file.metadata()?;
    let size = metadata.len();
    let created = metadata.created().ok();
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Plain)?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file);
    let mut cursor = store.cursor(file_key)?.unwrap_or_default();
    let verified = if cursor.offset != 0 {
        checked_rollout_cursor(source, &cursor).map_err(|_| ScanError::File)?
    } else {
        None
    };
    let prior_offset = cursor.offset;
    let mut continuing_replay = false;
    let mut checked_prefix = None;
    let mut reuse_stable_scope = false;
    if source == Source::Claude {
        let origin = rollout.physical_id().unwrap_or(file_key);
        if cursor.offset == 0
            || !rollout.cursor_matches_handle()
            || !rollout.has_prefix_at(cursor.offset)
            || cursor.offset > size
        {
            cursor = Cursor::default();
        } else {
            if store.claude_prefix_matches(origin, file_key)? {
                // The latest prefix can belong to another path after a move.
                let reusable = stamp.as_deref().filter(|_| cursor.offset == size);
                checked_prefix = claude::verify_prefix(&mut reader, &cursor, reusable, stats)?;
                if checked_prefix.is_none() {
                    return Ok(());
                }
            }
            if checked_prefix.is_none_or(|prefix| !rollout.matches_saved_prefix(prefix)) {
                // Stable-only files have no offset keys to retire on correction.
                reuse_stable_scope =
                    !Parser::new(source, "", parser_state(source, &cursor)).uses_file_namespace();
                cursor = Cursor::default();
            } else if cursor.offset == complete_line_end(&mut reader, cursor.offset, size)? {
                if let Some(stamp) = stamp {
                    cursor.guard = change::verified(&stamp);
                    store.begin_batch()?.commit(file_key, &cursor)?;
                }
                return Ok(());
            }
        }
    } else if !rollout.cursor_matches_handle()
        || cursor.offset > size
        || (cursor.offset != 0 && guard(&mut reader, cursor.offset, created)? != cursor.guard)
    {
        cursor = Cursor::default();
    } else if cursor.offset != 0 {
        let saved = verified.ok_or(ScanError::File)?;
        let prefix = saved.prefix.ok_or(ScanError::File)?;
        continuing_replay = saved.replay;
        if !stats.verify_contents
            && cursor.offset == size
            && let (Some(now), Some(prior)) = (&stamp, &saved.change)
            && change::reusable(prior, now)
            && change::stamp(reader.get_ref()) == stamp
        {
            entry.confirm(now, prefix);
            return Ok(());
        }
        let actual = match checks.digest(path, stamp.as_deref(), cursor.offset) {
            Some(value) => value,
            None => Fingerprint::default().through(&mut reader, cursor.offset)?,
        };
        if actual == prefix
            && (!rollout.has_prefix_at(cursor.offset) || rollout.matches_saved_prefix(actual))
        {
            if cursor.offset == size
                && let Some(now) = &stamp
                && change::stamp(reader.get_ref()) == stamp
                && (stats.verify_contents
                    || !saved
                        .change
                        .as_ref()
                        .is_some_and(|s| change::reusable(s, now)))
            {
                let parser = Parser::new(source, "", parser_state(source, &cursor));
                let state = Verified {
                    change: Some(change::verified(now)),
                    ..saved
                }
                .save(&parser);
                entry.confirm(now, actual);
                checks.renew(store, file_key, cursor, state)?;
                return Ok(());
            }
        } else {
            cursor = Cursor::default();
        }
        checked_prefix = Some(actual);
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
    let fingerprint = match checked_prefix.filter(|p| p.length() == cursor.offset) {
        Some(prefix) => prefix,
        None if source == Source::Codex && !rollout.has_prefix_at(cursor.offset) => {
            Fingerprint::default().through(&mut reader, cursor.offset)?
        }
        None => rollout.verified_prefix(cursor.offset),
    };
    reader.seek(SeekFrom::Start(cursor.offset))?;
    let parser = Parser::new(source, &rollout.namespace, parser_state(source, &cursor))
        .with_previous_scope(rollout.previous_scope());
    if source == Source::Claude {
        return claude::Log {
            reader,
            stamp,
            complete_size,
            rollout,
            file_key,
        }
        .scan(store, parser, fingerprint, stats, progress);
    }
    let mut saved_offset = cursor.offset;
    let replay = continuing_replay || (prior_offset != 0 && cursor.offset == 0);
    let origin = rollout.physical_id().unwrap_or(file_key);
    let mut reader = rollouts::DigestReader {
        inner: &mut reader,
        digest: fingerprint,
    };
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
                let confirmed = change.is_some();
                let cursor = Cursor {
                    offset,
                    state: Verified {
                        offset,
                        prefix: Some(reader.digest),
                        archive: None,
                        change,
                        replay: replay && offset < complete_size,
                    }
                    .save(parser),
                    guard: guard(reader.inner, offset, created)?,
                };
                let batch = store.begin_batch()?;
                if replay && saved_offset == 0 {
                    batch.invalidate_inference(file_key)?;
                }
                let changes = batch.write_codex_file(events, origin, replay)?;
                if let Some(identity) = identity.as_ref() {
                    batch.record_rollout(file_key, &rollout.name, false, identity)?;
                }
                batch.commit(file_key, &cursor)?;
                if confirmed && let Some(mark) = &stamp {
                    entry.confirm(mark, reader.digest);
                }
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
    checks: &mut verification::Group<'_>,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let path = &entry.path;
    let file_key = entry.key.as_str();
    let file = File::open(path)?;
    let before = change::stamp(&file);
    let (size, stamp) = archive_info(&file)?;
    let complete_guard = format!("zstd:complete:{stamp}");
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Compressed)?;
    let cursor = store.cursor(file_key)?.unwrap_or_default();
    let saved = checked_rollout_cursor(Source::Codex, &cursor).map_err(|_| ScanError::File)?;
    let previous = saved.as_ref().and_then(|v| v.archive);
    let trusted = !stats.verify_contents
        && previous.is_some()
        && before.as_deref().is_some_and(|mark| {
            saved
                .as_ref()
                .and_then(|v| v.change.as_deref())
                .is_some_and(|old| change::reusable(old, mark))
        });
    let matching = rollout.cursor_matches_handle() && cursor.guard == complete_guard;
    // Head/tail bytes alone cannot certify a compressed stream. Hash the
    // entire archive on full checks and when its change marker is uncertain.
    let digest = match previous {
        Some(prior) if matching && trusted => prior,
        _ => match checks.digest(path, before.as_deref(), size) {
            Some(value) => value,
            None => Fingerprint::default().through(&mut &file, size)?,
        },
    };
    let unchanged = matching && previous == Some(digest);
    let plain = rollout.matching_plain_copy(store, path, catalog, unchanged, |requested| {
        archive_digest(&file, size, requested)
    })?;
    if unchanged && plain.is_none() {
        if change::stamp(&file) != before || (!trusted && archive_stamp(&file)? != stamp) {
            return Err(ScanError::File);
        }
        if let Some(mark) = before.as_ref() {
            entry.confirm(mark, digest);
        }
        if !trusted && let (Some(mut receipt), Some(mark)) = (saved, before.as_deref()) {
            let parser = Parser::new(Source::Codex, "", parser_state(Source::Codex, &cursor));
            receipt.change = Some(change::verified(mark));
            checks.renew(store, file_key, cursor, receipt.save(&parser))?;
        }
        return Ok(());
    }

    rollout.resolve(store, entry, catalog, unchanged, |requested| {
        archive_digest(&file, size, requested)
    })?;
    if let Some(plain) = &plain {
        rollout.use_verified_copy(plain);
    }
    let decoder = archive_decoder(&file, size)?;
    let parser = Parser::new(Source::Codex, &rollout.namespace, None)
        .with_previous_scope(rollout.previous_scope());

    // Keep the archive's batches in one transaction until its final frame is verified.
    let batch = store.begin_batch()?;
    if previous.is_some_and(|prior| prior != digest) {
        batch.invalidate_inference(file_key)?;
    }
    let mut changes = 0;
    let mut skipped = 0;
    let mut reader = BufReader::with_capacity(READ_BUFFER, decoder);
    let (offset, parser) = scan_lines(
        &mut reader,
        u64::MAX,
        parser,
        0,
        |_, _, _, events, batch_skipped| {
            changes += batch.write_codex_file(
                events,
                rollout.physical_id().unwrap_or(file_key),
                previous.is_some() && !unchanged,
            )?;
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
    if archive_stamp(&file)? != stamp
        || change::stamp(&file) != before
        || (before.is_none() && Fingerprint::default().through(&mut &file, size)? != digest)
    {
        return Err(ScanError::File);
    }
    let cursor = Cursor {
        offset,
        state: Verified {
            offset,
            prefix: None,
            archive: Some(digest),
            change: before.as_deref().map(change::verified),
            replay: false,
        }
        .save(&parser),
        guard: complete_guard,
    };
    batch.commit(file_key, &cursor)?;
    if let Some(mark) = &before {
        entry.confirm(mark, digest);
    }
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

fn archive_stamp(file: &File) -> io::Result<String> {
    archive_info(file).map(|(_, stamp)| stamp)
}

fn archive_info(mut file: &File) -> io::Result<(u64, String)> {
    let metadata = file.metadata()?;
    let size = metadata.len();
    let physical = guard(&mut file, size, metadata.created().ok())?;
    let modified = time_stamp(metadata.modified().ok());
    Ok((size, format!("{size:x}:{modified:x}:{physical}")))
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

fn versioned_checkpoint(source: Source, parser: &Parser, offset: u64) -> Cursor {
    Cursor {
        offset,
        state: format!("{}{}", rollout_cursor_prefix(source), parser.checkpoint()),
        guard: String::new(),
    }
}

fn parser_state(source: Source, cursor: &Cursor) -> Option<&str> {
    cursor.state.strip_prefix(rollout_cursor_prefix(source))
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
