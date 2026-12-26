use crate::i18n::t;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;

use super::settings::{SYNC_STATE_NAME, SettingsState, SyncReceipt, save_json};
use super::{DATABASE_NAME, Update, UpdateSender};
use crate::collect;
use crate::domain::ReportVersion;
use crate::store::Store;
use crate::store::analysis::DirectoryReview;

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
        // Order notifications with the preference commit. Calling the waker
        // under the settings lock would block readers and preference writes.
        let state = settings.lock().unwrap();
        if state.paths_generation == generation && self.updates.send(Update::Sync(status)).is_ok() {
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
            return Err(t::review_busy().into());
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

    pub(super) fn initialize(&mut self) {
        if let Err(SyncStatus::IncompatibleDatabase) = self.open_store() {
            self.updates
                .publish(Update::Sync(SyncStatus::IncompatibleDatabase));
            return;
        }
        let (generation, status) = {
            let settings = self.settings.lock().unwrap();
            self.cache
                .lineage
                .receipt
                .clone_from(&settings.sync.codex_recovery);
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
                    state.sync.history.until_full(Local::now().timestamp()),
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
                    self.open_store()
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

    fn open_store(&mut self) -> Result<(), SyncStatus> {
        if self.store.is_none() {
            let store = Store::open(&self.directory.join(DATABASE_NAME)).map_err(|error| {
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::SchemaChanged) {
                    SyncStatus::IncompatibleDatabase
                } else {
                    SyncStatus::Failed
                }
            })?;
            self.store = Some(store);
        }
        Ok(())
    }

    fn sync(&mut self, due: bool, mode: SyncMode) {
        let forced = mode != SyncMode::Automatic;
        let (paths, generation, config_error, previous, full) = {
            let settings = self.settings.lock().unwrap();
            let history = settings.sync.history;
            let full = forced
                || self.retry_full.map_or_else(
                    || history.until_full(Local::now().timestamp()).is_zero(),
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
        if let Err(status) = self.open_store() {
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                trace.end("store_error", None);
            }
            self.last_sync = Some(Instant::now());
            self.updates
                .publish_sync(&self.settings, generation, status);
            return;
        }
        let mut incremental_receipt = None;
        let result = self.store.as_mut().and_then(|store| {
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
                        && first
                            .iter()
                            .all(|s| s.skipped == 0 && s.io_errors == 0 && s.conflicts == 0)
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
                let mut stats = collect::synchronize_cached(
                    store,
                    &paths,
                    full,
                    &mut self.cache,
                    |step, changes| progress(step, changes_before.saturating_add(changes)),
                )?;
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
                maintenance?;
                Ok((stats, changes))
            });
            store.release_cache();
            result.ok()
        });
        let status = if let Some((stats, changes)) = result {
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
                let mut summary = settings.sync.record_sync(Local::now().timestamp(), stats);
                if let Some(receipt) = incremental_receipt {
                    settings.sync.history.incremental = Some(receipt);
                }
                settings
                    .sync
                    .codex_recovery
                    .clone_from(&self.cache.lineage.receipt);
                let ended = Instant::now();
                summary.completion = Some(SyncCompletion {
                    run,
                    ended,
                    changes,
                });
                if summary.files > 0 && summary.io_errors == 0 {
                    settings
                        .sync
                        .record_duration(mode, ended.duration_since(run.started));
                    if summary.skipped == 0 && summary.conflicts == 0 {
                        let receipt = SyncReceipt {
                            completed_at: summary.checked_at,
                            elapsed_ms: ended.duration_since(run.started).as_millis() as u64,
                        };
                        if full {
                            settings.sync.history.full = Some(receipt);
                            self.retry_full = None;
                        } else {
                            settings.sync.history.incremental = Some(receipt);
                        }
                    }
                }
                (summary, settings.sync.clone())
            };
            let _saved = save_json(&self.directory, SYNC_STATE_NAME, &state);
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                if _saved.is_err() {
                    crate::diagnostics::fault("sync_state_save");
                }
                let outcome =
                    if summary.skipped != 0 || summary.io_errors != 0 || summary.conflicts != 0 {
                        "partial"
                    } else if !summary.found {
                        "no_sources"
                    } else {
                        "ok"
                    };
                trace.end(outcome, Some(changes));
            }
            SyncStatus::Finished(summary)
        } else {
            #[cfg(feature = "diagnostics")]
            if let Some(trace) = trace {
                trace.end("error", None);
            }
            self.store = None;
            self.cache = collect::SyncCache::default();
            SyncStatus::Failed
        };
        self.last_sync = Some(Instant::now());
        self.updates
            .publish_sync(&self.settings, generation, status);
    }
}
