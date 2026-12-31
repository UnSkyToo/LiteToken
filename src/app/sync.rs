use crate::i18n::t;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;

use super::settings::{SYNC_STATE_NAME, SettingsState, SyncReceipt, SyncState, stage_json};
use super::{DATABASE_NAME, Update, UpdateSender};
use crate::collect;
use crate::domain::ReportVersion;
use crate::store::Store;
use crate::store::analysis::DirectoryReview;

mod issue;
pub(super) use issue::SyncIssue;

const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(15);

// A queued manual check must not be downgraded by opening another window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SyncMode {
    Automatic,
    Settings,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncRun {
    pub mode: SyncMode,
    pub full: bool,
    pub started: Instant,
    pub previous: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncCompletion {
    pub run: SyncRun,
    pub ended: Instant,
    pub changes: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub checked_at: i64,
    pub completion: Option<SyncCompletion>,
    pub found: bool,
    pub files: u64,
    pub skipped: u64,
    pub io_errors: u64,
    pub conflicts: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Searching(SyncRun),
    Progress {
        run: SyncRun,
        step: collect::SyncStep,
        changes: usize,
    },
    Finished(SyncSummary),
    Failed,
    IncompatibleDatabase,
    ConfigError,
}

impl SyncStatus {
    pub fn busy(&self) -> bool {
        matches!(self, Self::Searching(_) | Self::Progress { .. })
    }
}

impl UpdateSender {
    fn publish_sync(&self, settings: &Mutex<SettingsState>, generation: u64, status: SyncStatus) {
        self.publish_sync_result(settings, generation, status, None);
    }

    fn publish_sync_result(
        &self,
        settings: &Mutex<SettingsState>,
        generation: u64,
        status: SyncStatus,
        issue: Option<SyncIssue>,
    ) {
        // Order notifications with the preference commit. Calling the waker
        // under the settings lock would block readers and preference writes.
        let mut state = settings.lock().unwrap();
        if state.paths_generation == generation && self.updates.send(Update::Sync(status)).is_ok() {
            state.sync_issue = issue.map(|issue| (generation, issue));
            drop(state);
            self.wake();
        }
    }
}

#[derive(Default)]
struct Pending {
    sync: Option<SyncMode>,
    tray: bool,
    review: Option<(ReportVersion, DirectoryReview)>,
}

#[derive(Clone)]
pub(super) struct SyncRequests {
    pending: Arc<Mutex<Pending>>,
    ready: SyncSender<()>,
}

impl SyncRequests {
    pub(super) fn review(
        &self,
        version: ReportVersion,
        review: DirectoryReview,
    ) -> Result<(), String> {
        let mut pending = self.pending.lock().unwrap();
        if pending.review.is_some() {
            return Err(t::job_busy().into());
        }
        pending.review = Some((version, review));
        if matches!(
            self.ready.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        ) {
            pending.review = None;
            return Err(t::review_error().into());
        }
        Ok(())
    }

    pub(super) fn request(&self, mode: SyncMode) {
        self.enqueue(mode, false);
    }

    pub(super) fn request_tray(&self) {
        self.enqueue(SyncMode::Automatic, true);
    }

    fn enqueue(&self, mode: SyncMode, tray: bool) {
        let mut pending = self.pending.lock().unwrap();
        pending.tray |= tray;
        if let Some(queued) = pending.sync.as_mut() {
            *queued = (*queued).max(mode);
        } else {
            pending.sync = Some(mode);
            let _ = self.ready.try_send(());
        }
    }
}

pub(super) struct SyncWorker {
    directory: PathBuf,
    settings: Arc<Mutex<SettingsState>>,
    store: Option<Store>,
    cache: collect::SyncCache,
    updates: UpdateSender,
    pending: Arc<Mutex<Pending>>,
    requests: Receiver<()>,
    last_sync: Option<Instant>,
    retry_full: Option<Instant>,
}

impl SyncWorker {
    pub(super) fn new(
        directory: PathBuf,
        settings: Arc<Mutex<SettingsState>>,
        updates: UpdateSender,
    ) -> (SyncRequests, Self) {
        let (ready, requests) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(Pending::default()));
        (
            SyncRequests {
                pending: Arc::clone(&pending),
                ready,
            },
            Self {
                directory,
                settings,
                updates,
                pending,
                requests,
                last_sync: None,
                retry_full: None,
                store: None,
                cache: Default::default(),
            },
        )
    }

    pub(super) fn initialize(&mut self, saved: SyncState) {
        if let Err((SyncStatus::IncompatibleDatabase, _)) = self.open_store(Some(saved)) {
            self.updates
                .publish(Update::Sync(SyncStatus::IncompatibleDatabase));
            return;
        }
        let (generation, status) = {
            let settings = self.settings.lock().unwrap();
            let status = if settings.config_error {
                Some(SyncStatus::ConfigError)
            } else {
                settings.sync.restored_status()
            };
            (settings.paths_generation, status)
        };
        if let Some(status) = status {
            self.updates
                .publish_sync(&self.settings, generation, status);
        }
    }

    pub(super) fn run(&mut self, background_interval: Duration) {
        let mut next_background = Instant::now() + background_interval;
        loop {
            let (config_error, until_full) = {
                let state = self.settings.lock().unwrap();
                (
                    state.config_error,
                    state.sync.until_full(Local::now().timestamp()),
                )
            };
            // Window opens reset the regular interval, never the daily deadline.
            let now = Instant::now();
            let mut deadline = next_background;
            if self.last_sync.is_some() || !until_full.is_zero() {
                let daily = self.retry_full.unwrap_or(now + until_full);
                deadline = deadline.min(daily);
            }
            let received = if config_error {
                self.requests
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                self.requests
                    .recv_timeout(deadline.saturating_duration_since(now))
            };
            if received == Err(RecvTimeoutError::Disconnected) {
                return;
            }

            // Claim the slot before scanning. A manual request arriving after
            // this point reserves one follow-up, even during a periodic scan.
            let Pending {
                sync: pending,
                review,
                tray,
            } = std::mem::take(&mut *self.pending.lock().unwrap());
            if let Some((version, review)) = review {
                let settings = self.settings.lock().unwrap();
                settings.preferences.language.activate();
                let luna = settings.preferences.codex_review_luna;
                drop(settings);
                let result = if luna != version.review_luna {
                    Ok(false)
                } else {
                    self.open_store(None)
                        .map_err(|_| ())
                        .and_then(|_| {
                            self.store
                                .as_mut()
                                .unwrap()
                                .review_directory(version, &review)
                                .map_err(|_| ())
                        })
                        .map_err(|_| t::review_error().to_owned())
                };
                self.updates.publish(Update::DirectoryReviewed(result));
            }
            let due = !config_error && Instant::now() >= deadline;
            if !due && pending.is_none() {
                // A timeout may have claimed a request before its wakeup.
                continue;
            }
            self.sync(due || tray, pending.unwrap_or(SyncMode::Automatic));
            if let Some(completed) = self.last_sync {
                next_background = completed + background_interval;
            }
        }
    }

    fn open_store(
        &mut self,
        saved: Option<SyncState>,
    ) -> Result<(), (SyncStatus, Option<SyncIssue>)> {
        if self.store.is_none() {
            let path = self.directory.join(DATABASE_NAME);
            // A failed startup never published the saved state. Only retry
            // that read for an existing database, before the first binding.
            let retry_paths = if saved.is_none() && path.is_file() {
                let settings = self.settings.lock().unwrap();
                settings
                    .sync
                    .database_id
                    .is_none()
                    .then(|| settings.preferences.paths.clone())
            } else {
                None
            };
            let store = Store::open(&path).map_err(|error| {
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::SchemaChanged) {
                    (SyncStatus::IncompatibleDatabase, None)
                } else {
                    (SyncStatus::Failed, Some(SyncIssue::Open(error.into())))
                }
            })?;
            let (database_id, _) = store
                .recovery_version()
                .map_err(|error| (SyncStatus::Failed, Some(SyncIssue::Open(error.into()))))?;
            let saved = saved.or_else(|| {
                retry_paths.map(|paths| super::load_sync_state(&self.directory, &paths))
            });
            let mut settings = self.settings.lock().unwrap();
            let first_open = saved.is_some();
            let mut state = saved.unwrap_or_else(|| std::mem::take(&mut settings.sync));
            state.apply_paths(&settings.preferences.paths);
            if state.bind_database(database_id) || first_open {
                self.retry_full = None;
            }
            if first_open {
                self.cache.lineage.receipt.clone_from(&state.codex_recovery);
            }
            settings.sync = state;
            self.store = Some(store);
        }
        Ok(())
    }

    fn sync(&mut self, due: bool, mode: SyncMode) {
        let opened = self.open_store(None);
        let forced = mode != SyncMode::Automatic;
        let (paths, generation, cancelled, config_error, previous, full) = {
            let settings = self.settings.lock().unwrap();
            let history = settings.sync.history;
            let full = forced
                || self.retry_full.map_or_else(
                    || settings.sync.until_full(Local::now().timestamp()).is_zero(),
                    |next| Instant::now() >= next,
                );
            if !due
                && !full
                && self
                    .last_sync
                    .is_some_and(|previous| previous.elapsed() < AUTO_SYNC_INTERVAL)
            {
                return;
            }
            (
                settings.preferences.paths.clone(),
                settings.paths_generation,
                settings.paths_cancelled.clone(),
                settings.config_error,
                if mode == SyncMode::Automatic {
                    (if full {
                        history.full
                    } else {
                        history.incremental
                    })
                    .map(|receipt| Duration::from_millis(receipt.elapsed_ms))
                } else {
                    settings.sync.previous_duration(mode)
                },
                full,
            )
        };
        #[cfg(feature = "diagnostics")]
        let trace =
            crate::diagnostics::active().then(|| crate::diagnostics::Sync::begin(mode, full));
        if config_error {
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                trace.end("config_error", None);
            }
            self.updates
                .publish_sync(&self.settings, generation, SyncStatus::ConfigError);
            return;
        }
        let run = SyncRun {
            mode,
            full,
            started: Instant::now(),
            previous,
        };
        if full {
            // Retry an incomplete daily check later without turning every
            // window open (or an expired deadline) into another full scan.
            self.retry_full = Some(Instant::now() + super::BACKGROUND_SYNC_INTERVAL);
        }
        self.updates
            .publish_sync(&self.settings, generation, SyncStatus::Searching(run));
        if *cancelled.lock().unwrap() {
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                trace.end("superseded", None);
            }
            return;
        }
        if let Err((status, issue)) = opened {
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                trace.end("store_error", None);
            }
            self.last_sync = Some(Instant::now());
            self.updates
                .publish_sync_result(&self.settings, generation, status, issue);
            return;
        }
        let mut incremental_receipt = None;
        let result = {
            let store = self.store.as_mut().unwrap();
            store.set_sync_cancellation(Some(cancelled.clone()));
            #[cfg(feature = "diagnostics")]
            let measured_usage = std::cell::Cell::new(false);
            let progress = |step, changes| {
                #[cfg(feature = "diagnostics")]
                if matches!(
                    step,
                    collect::SyncStep::Verifying | collect::SyncStep::CodexLinks
                ) && !measured_usage.replace(true)
                    && let Some(trace) = &trace
                {
                    trace.usage_ready();
                }
                self.updates.publish_sync(
                    &self.settings,
                    generation,
                    SyncStatus::Progress { run, step, changes },
                );
            };
            let result: rusqlite::Result<_> = (|| {
                // One logical run, one final receipt. Ordinary and scheduled
                // checks don't need a separate pass before verification.
                let mut changes_before = 0usize;
                let preview = if mode == SyncMode::Manual {
                    progress(collect::SyncStep::Incremental, 0);
                    let first = collect::preview_usage(store, &paths, &mut self.cache)?;
                    if self.settings.lock().unwrap().paths_generation != generation {
                        // Finish maintenance for committed rows. The
                        // generation check below discards this old result.
                        return Ok(first);
                    }
                    changes_before = first
                        .iter()
                        .fold(0usize, |n, s| n.saturating_add(s.changes));
                    if first.iter().any(|s| s.files != 0)
                        && first.iter().all(collect::SourceStats::clean)
                    {
                        incremental_receipt = Some(SyncReceipt {
                            completed_at: Local::now().timestamp(),
                            elapsed_ms: run.started.elapsed().as_millis() as u64,
                        });
                    }
                    progress(collect::SyncStep::Verifying, changes_before);
                    Some(first)
                } else {
                    None
                };
                let mut notify =
                    |step, changes| progress(step, changes_before.saturating_add(changes));
                let usage =
                    collect::collect_usage(store, &paths, full, &mut self.cache, &mut notify)?;
                let mut stats = usage.finish(store, &paths, &mut self.cache, notify)?;
                if let Some(first) = preview {
                    for (current, early) in stats.iter_mut().zip(first) {
                        current.changes = current.changes.saturating_add(early.changes);
                        // An invalid line consumed during the first pass
                        // need not be parsed again if its digest matches.
                        current.skipped = current.skipped.max(early.skipped);
                        current.io_errors = current.io_errors.max(early.io_errors);
                    }
                }
                Ok(stats)
            })();
            // Rollup maintenance and queued directory reviews only operate on
            // committed data and do not belong to a source path snapshot.
            store.set_sync_cancellation(None);
            let result = result.map_err(|error| SyncIssue::Scan(self.cache.stage, error.into()));
            // Coalesce all batches for the same hour. Dirty hours remain
            // readable from their events if maintenance is interrupted.
            let result = result.and_then(|stats| {
                let changes = stats
                    .iter()
                    .fold(0usize, |total, row| total.saturating_add(row.changes));
                progress(collect::SyncStep::Rollups, changes);
                #[cfg(feature = "diagnostics")]
                let start = Instant::now();
                let maintenance = store.refresh_rollups();
                #[cfg(feature = "diagnostics")]
                if let Some(trace) = &trace {
                    trace.maintenance(start, maintenance.as_ref().ok().copied());
                }
                maintenance.map_err(|error| SyncIssue::Rollups(error.into()))?;
                Ok((stats, changes))
            });
            store.release_cache();
            result
        };
        let (stats, changes) = match result {
            Ok(done) => done,
            Err(issue) => {
                self.cache = collect::SyncCache::default();
                if *cancelled.lock().unwrap() {
                    #[cfg(feature = "diagnostics")]
                    if let Some(trace) = trace {
                        trace.end("superseded", None);
                    }
                    return;
                }
                #[cfg(feature = "diagnostics")]
                if let Some(trace) = trace {
                    trace.end("error", None);
                }
                self.store = None;
                self.last_sync = Some(Instant::now());
                self.updates.publish_sync_result(
                    &self.settings,
                    generation,
                    SyncStatus::Failed,
                    Some(issue),
                );
                return;
            }
        };
        let (status, issue) = {
            let (summary, state) = {
                let mut settings = self.settings.lock().unwrap();
                // A path change has already queued a replacement scan. Its
                // diagnostics must not inherit results from the old paths.
                if settings.paths_generation != generation {
                    #[cfg(feature = "diagnostics")]
                    if let Some(trace) = trace {
                        trace.end("superseded", Some(changes));
                    }
                    return;
                }
                let clean = stats.iter().all(collect::SourceStats::clean);
                let mut summary = settings.sync.record_sync(Local::now().timestamp(), stats);
                if let Some(receipt) = incremental_receipt {
                    settings.sync.history.incremental = Some(receipt);
                }
                settings
                    .sync
                    .codex_recovery
                    .clone_from(&self.cache.lineage.receipt);
                let ended = Instant::now();
                settings.sync.ended = Some(ended);
                summary.completion = Some(SyncCompletion {
                    run,
                    ended,
                    changes,
                });
                if summary.files > 0 && summary.io_errors == 0 {
                    settings
                        .sync
                        .record_duration(mode, ended.duration_since(run.started));
                    if clean {
                        let receipt = SyncReceipt {
                            completed_at: summary.checked_at,
                            elapsed_ms: ended.duration_since(run.started).as_millis() as u64,
                        };
                        if full {
                            settings.sync.history.full = Some(receipt);
                            settings.sync.unverified_full = false;
                            self.retry_full = None;
                        } else {
                            settings.sync.history.incremental = Some(receipt);
                        }
                    }
                }
                (summary, settings.sync.clone())
            };
            let saved = stage_json(&self.directory, SYNC_STATE_NAME, &state).and_then(|publish| {
                let cancelled = cancelled.lock().unwrap();
                if *cancelled {
                    return Ok(());
                }
                publish()
            });
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                if saved.is_err() {
                    crate::diagnostics::fault("sync_state_save");
                }
                let outcome = summary.diagnostic_outcome(&state);
                trace.end(outcome, Some(changes));
            }
            (
                SyncStatus::Finished(summary),
                saved.err().map(|_| SyncIssue::SaveState),
            )
        };
        self.last_sync = Some(Instant::now());
        self.updates
            .publish_sync_result(&self.settings, generation, status, issue);
    }
}

#[cfg(feature = "diagnostics")]
impl SyncSummary {
    pub(super) fn diagnostic_outcome(&self, state: &SyncState) -> &'static str {
        if self.skipped != 0
            || self.io_errors != 0
            || self.conflicts != 0
            || !state.reused_skips.is_empty()
        {
            "partial"
        } else if !self.found {
            "no_sources"
        } else {
            "ok"
        }
    }
}
