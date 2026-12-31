use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant};
#[cfg(test)]
use std::{fs, path::Path, time::UNIX_EPOCH};

use crate::adapters::Parser;
use crate::domain::{Cursor, Source, SourcePaths};
use crate::ingestion::hash_bytes;
use crate::store::Store;

mod files;
mod stream;
use files::{
    RolloutKind, file_key, is_reparse_point, metadata, rollout_kind, rollout_name, roots,
    visit_directory,
};
use stream::{
    archive_decoder, archive_digest, archive_info, archive_stamp, complete_line_end, guard,
    read_line, scan_lines, time_stamp,
};

mod change;
mod claude;
mod codex_inference;
mod codex_lineage;
mod native;
#[cfg(test)]
mod reconciliation_tests;
mod rollouts;
mod scan;
mod staging;
pub(crate) mod titles;
mod verification;
use crate::ingestion::cursor::{Verified, checked_rollout_cursor, rollout_cursor_prefix};
use codex_lineage::LineageCache;

#[derive(Default)]
pub(crate) struct SyncCache {
    pub(crate) lineage: LineageCache,
    checkpoints: verification::Checkpoints,
    opencode: Option<native::opencode::WalWatch>,
    // The preview suppresses progress, and prefetch precedes the first callback.
    pub(crate) stage: ScanStage,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum ScanStage {
    #[default]
    OpenCodePrefetch,
    Reading(Source),
    CodexLinks,
}

use rollouts::{Fingerprint, PlainGrowth, RolloutCatalog, RolloutFile, RolloutPath};

const MAX_LINE: usize = 2 * 1024 * 1024;
const BATCH_EVENTS: usize = 512;
const BATCH_BYTES: u64 = 4 * 1024 * 1024;
const GUARD_BYTES: u64 = 1024;
const READ_BUFFER: usize = 64 * 1024;
const ZSTD_WINDOW_LOG: u32 = 23;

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
    // Reused bytes can contain bad records that weren't parsed in this pass.
    pub reused_skips: bool,
    pub io_errors: u64,
    #[cfg(feature = "diagnostics")]
    pub read_ahead: Duration,
    #[cfg(test)]
    pub claude_verified_bytes: u64,
    #[cfg(test)]
    pub claude_parsed_bytes: u64,
    #[cfg(test)]
    pub codex_price_checks: usize,
}

impl SourceStats {
    pub(crate) fn clean(&self) -> bool {
        self.io_errors == 0 && self.conflicts == 0 && self.skipped == 0 && !self.reused_skips
    }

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

#[cfg(test)]
pub(crate) fn synchronize_cached(
    store: &mut Store,
    paths: &SourcePaths,
    verify_contents: bool,
    cache: &mut SyncCache,
    mut progress: impl FnMut(SyncStep, usize),
) -> rusqlite::Result<SyncStats> {
    collect_usage(store, paths, verify_contents, cache, &mut progress)?
        .finish(store, paths, cache, progress)
}

/// All usage writes have committed. The writer can now decide whether to
/// rebuild directory evidence without holding the tray's report request.
pub(crate) struct Collected {
    stats: SyncStats,
    files: Vec<RolloutPath>,
    changes: usize,
    data_version: i64,
}

pub(crate) fn collect_usage(
    store: &mut Store,
    paths: &SourcePaths,
    verify_contents: bool,
    cache: &mut SyncCache,
    progress: &mut dyn FnMut(SyncStep, usize),
) -> rusqlite::Result<Collected> {
    let pass = if verify_contents {
        Pass::Full
    } else {
        Pass::Incremental
    };
    run_pass(store, paths, pass, cache, progress)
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
    Ok(run_pass(store, paths, Pass::Preview, cache, &mut |_, _| {})?.stats)
}

// Share the scan across the preview and reporting callbacks. Only the
// throttled progress notifications need dynamic dispatch.
fn run_pass(
    store: &mut Store,
    paths: &SourcePaths,
    pass: Pass,
    cache: &mut SyncCache,
    progress: &mut dyn FnMut(SyncStep, usize),
) -> rusqlite::Result<Collected> {
    if pass == Pass::Full {
        // Check every source and reconstruct the overlay. Only validated
        // per-file parsing results may survive across full checks.
        cache.opencode = None;
        cache.lineage.invalidate();
    }
    std::thread::scope(|scope| {
        cache.stage = ScanStage::OpenCodePrefetch;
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
) -> rusqlite::Result<Collected> {
    let mut result: SyncStats = std::array::from_fn(|_| SourceStats {
        verify_contents: pass == Pass::Full,
        ..SourceStats::default()
    });
    let data_version = store.data_version()?;
    let mut codex_files = Vec::new();
    let mut prior_changes = 0usize;
    for (source, stats) in Source::ALL.into_iter().zip(result.iter_mut()) {
        cache.stage = ScanStage::Reading(source);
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
        let mut checkpoints = verification::Checkpoints::default();
        if source == Source::Codex {
            catalog.extend(files.iter().map(|file| (file.key.as_str(), file)));
            checkpoints = std::mem::take(&mut cache.checkpoints);
            checkpoints.begin(store, data_version, stats.verify_contents);
        }
        let total = files.len() as u64;
        if total > 0 {
            // A large first file may take seconds before its first commit.
            notify(reading(1, Some(total)), stats, true);
        }
        let mut report = |s: &SourceStats| notify(reading(s.files, Some(total)), s, false);
        let mut responses =
            crate::store::ResponseIndex::resume(data_version, checkpoints.peers.take());
        for kind in [RolloutKind::Plain, RolloutKind::Compressed] {
            let ordered: Vec<_> = files.iter().filter(|file| file.kind == kind).collect();
            for group in ordered.chunks(verification::GROUP_SIZE) {
                let mut checks = if source == Source::Codex && stats.verify_contents {
                    verification::Group::prepare(store, group)?
                } else {
                    verification::Group::default()
                };
                checks.responses = responses;
                checks.checkpoints = checkpoints;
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
                responses = checks.responses;
                checkpoints = checks.checkpoints;
            }
        }
        if source == Source::Codex {
            stats.conflicts = store.codex_replay_conflicts()?;
            checkpoints.finish(store, &catalog);
            checkpoints.peers = responses.filter();
            cache.checkpoints = checkpoints;
            codex_files = files;
        }
        #[cfg(feature = "diagnostics")]
        if pass != Pass::Preview {
            crate::diagnostics::source(started, source, stats);
        }
        prior_changes = prior_changes.saturating_add(stats.changes);
    }
    Ok(Collected {
        stats: result,
        files: codex_files,
        changes: prior_changes,
        data_version,
    })
}

impl Collected {
    pub(crate) fn finish(
        mut self,
        store: &mut Store,
        paths: &SourcePaths,
        cache: &mut SyncCache,
        mut progress: impl FnMut(SyncStep, usize),
    ) -> rusqlite::Result<SyncStats> {
        // Keep the public barrier even when the directory pass is a cache hit.
        cache.stage = ScanStage::CodexLinks;
        progress(SyncStep::CodexLinks, self.changes);
        let mut last = Instant::now();
        let mut report = || {
            if last.elapsed() >= Duration::from_millis(350) {
                last = Instant::now();
                progress(SyncStep::CodexLinks, self.changes);
            }
        };
        codex_lineage::maintain(
            store,
            &paths.codex,
            &mut self.files,
            self.data_version,
            &mut cache.lineage,
            &mut report,
        )?;
        Ok(self.stats)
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
        RolloutKind::Plain => {
            let result = scan::plain(source, file, catalog, store, stats, checks, progress);
            if matches!(result, Err(ScanError::Changed)) {
                // The uncommitted batch was rolled back. Reopen and resume
                // from the last durable checkpoint, at most once per file.
                checks.responses = Default::default();
                scan::plain(source, file, catalog, store, stats, checks, progress)
            } else {
                result
            }
        }
        RolloutKind::Compressed => {
            stats.compressed_files += 1;
            scan::archive(file, catalog, store, stats, checks, progress)
        }
    };
    match result {
        Ok(()) => Ok(()),
        Err(ScanError::File | ScanError::Changed) => {
            stats.io_errors += 1;
            Ok(())
        }
        Err(ScanError::Database(error)) => Err(error),
    }
}

enum ScanError {
    File,
    Changed,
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

#[cfg(test)]
mod tests;
