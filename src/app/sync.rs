use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;

use super::settings::{SYNC_STATE_NAME, SettingsState, save_json};
use super::{DATABASE_NAME, Update, UpdateSender};
use crate::collect;
use crate::domain::{ReportVersion, Source};
use crate::store::Store;
use crate::store::analysis::DirectoryReview;

const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub checked_at: i64,
    pub found: bool,
    pub files: u64,
    pub skipped: u64,
    pub io_errors: u64,
    pub conflicts: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Searching,
    Progress {
        source: Source,
        files: u64,
        changes: usize,
    },
    Finished(SyncSummary),
    Failed,
    IncompatibleDatabase,
    ConfigError,
    Legacy(String),
}

impl SyncStatus {
    pub fn busy(&self) -> bool {
        matches!(self, Self::Searching | Self::Progress { .. })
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
    sync: Option<bool>,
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
            return Err("正在处理另一项目录确认，请稍后再试。".into());
        }
        pending.review = Some((version, review));
        if matches!(
            self.ready.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        ) {
            pending.review = None;
            return Err("无法保存目录确认，请稍后重试。".into());
        }
        Ok(())
    }

    pub(super) fn request(&self, force: bool) {
        let mut pending = self.pending.lock().unwrap();
        if let Some(queued) = pending.sync.as_mut() {
            *queued |= force;
        } else {
            pending.sync = Some(force);
            let _ = self.ready.try_send(());
        }
    }
}

pub(super) struct SyncWorker {
    directory: PathBuf,
    settings: Arc<Mutex<SettingsState>>,
    store: Option<Store>,
    lineage: collect::LineageCache,
    updates: UpdateSender,
    pending: Arc<Mutex<Pending>>,
    requests: Receiver<()>,
    last_sync: Option<Instant>,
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
                store: None,
                lineage: Default::default(),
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
            let config_error = self.settings.lock().unwrap().config_error;
            let received = if config_error {
                self.requests
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                self.requests
                    .recv_timeout(next_background.saturating_duration_since(Instant::now()))
            };
            if received == Err(RecvTimeoutError::Disconnected) {
                return;
            }

            // Claim the slot before scanning. A manual request arriving after
            // this point reserves one follow-up, even during a periodic scan.
            let Pending {
                sync: pending,
                review,
            } = std::mem::take(&mut *self.pending.lock().unwrap());
            if let Some((version, review)) = review {
                let result = if self.settings.lock().unwrap().preferences.codex_review_luna
                    != version.review_luna
                {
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
                        .map_err(|_| "无法保存目录确认，请稍后重试。".to_owned())
                };
                self.updates.publish(Update::DirectoryReviewed(result));
            }
            let due = !config_error && Instant::now() >= next_background;
            if !due && pending.is_none() {
                // A timeout may have claimed a request before its wakeup.
                continue;
            }
            self.sync(due, pending == Some(true));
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

    fn sync(&mut self, due: bool, forced: bool) {
        let (paths, generation, config_error) = {
            let settings = self.settings.lock().unwrap();
            if !due
                && !forced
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
            )
        };
        if config_error {
            self.updates
                .publish_sync(&self.settings, generation, SyncStatus::ConfigError);
            return;
        }
        self.updates
            .publish_sync(&self.settings, generation, SyncStatus::Searching);
        if let Err(status) = self.open_store() {
            self.last_sync = Some(Instant::now());
            self.updates
                .publish_sync(&self.settings, generation, status);
            return;
        }
        let result = self.store.as_mut().and_then(|store| {
            let result = collect::synchronize_cached(
                store,
                &paths,
                forced,
                &mut self.lineage,
                |source, stats| {
                    self.updates.publish_sync(
                        &self.settings,
                        generation,
                        SyncStatus::Progress {
                            source,
                            files: stats.files,
                            changes: stats.changes,
                        },
                    );
                },
            );
            // Coalesce all batches for the same hour. Dirty hours remain
            // readable from their events if maintenance is interrupted.
            let result = result.and_then(|stats| {
                store.refresh_rollups()?;
                Ok(stats)
            });
            store.release_cache();
            result.ok()
        });
        let status = if let Some(stats) = result {
            let (summary, state) = {
                let mut settings = self.settings.lock().unwrap();
                // A path change has already queued a replacement scan. Its
                // diagnostics must not inherit results from the old paths.
                if settings.paths_generation != generation {
                    return;
                }
                let summary = settings.sync.record_sync(Local::now().timestamp(), stats);
                (summary, settings.sync.clone())
            };
            let _ = save_json(&self.directory, SYNC_STATE_NAME, &state);
            SyncStatus::Finished(summary)
        } else {
            self.store = None;
            SyncStatus::Failed
        };
        self.last_sync = Some(Instant::now());
        self.updates
            .publish_sync(&self.settings, generation, status);
    }
}
