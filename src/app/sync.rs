use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;

use super::settings::{
    Preferences, SYNC_STATE_NAME, SettingsState, backup_settings, save_json, save_preferences,
};
use super::{DATABASE_NAME, Request, SettingsError, Theme, Update, UpdateSender};
use crate::collect;
use crate::domain::{Source, SourcePaths};
use crate::store::Store;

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
    ConfigError,
    Legacy(String),
}

impl SyncStatus {
    pub fn busy(&self) -> bool {
        matches!(self, Self::Searching | Self::Progress { .. })
    }
}

pub(super) struct SyncWorker {
    directory: PathBuf,
    settings: Arc<Mutex<SettingsState>>,
    config_error: bool,
    store: Option<Store>,
    updates: UpdateSender,
    sync_pending: Arc<AtomicBool>,
    last_sync: Option<Instant>,
}

impl SyncWorker {
    pub(super) fn new(
        directory: PathBuf,
        settings: Arc<Mutex<SettingsState>>,
        config_error: bool,
        updates: UpdateSender,
        sync_pending: Arc<AtomicBool>,
    ) -> Self {
        Self {
            directory,
            settings,
            config_error,
            updates,
            sync_pending,
            last_sync: None,
            store: None,
        }
    }

    pub(super) fn initialize(&mut self) {
        let status = if self.config_error {
            Some(SyncStatus::ConfigError)
        } else {
            self.settings.lock().unwrap().sync.restored_status()
        };
        if let Some(status) = status {
            self.updates.publish(Update::Sync(status));
        }
        self.open_store();
    }

    pub(super) fn run(&mut self, requests: Receiver<Request>, background_interval: Duration) {
        let mut next_background = Instant::now() + background_interval;
        loop {
            let received = if self.config_error {
                requests.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                requests.recv_timeout(next_background.saturating_duration_since(Instant::now()))
            };
            let request = match received {
                Ok(request) => request,
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    next_background = Instant::now() + background_interval;
                    // An explicit request may have claimed the slot as the wait expired.
                    if self.sync_pending.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    Request::Sync(true)
                }
            };
            self.handle(request);
            if let Some(completed) = self.last_sync {
                next_background = next_background.max(completed + background_interval);
            }
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Sync(force) => {
                let result = self.sync(force);
                self.sync_pending.store(false, Ordering::Release);
                if let Some(status) = result {
                    self.updates.publish(Update::Sync(status));
                }
            }
            Request::Settings(paths, selection) => self.apply_settings(paths, selection),
            Request::CodexReviewPricing(enabled) => {
                if self.config_error {
                    self.updates.publish(Update::Sync(SyncStatus::ConfigError));
                    return;
                }
                let mut preferences = self.settings.lock().unwrap().preferences.clone();
                preferences.codex_review_luna = enabled;
                if self.save_settings(&preferences).is_err() {
                    self.updates
                        .publish(Update::SettingsError(SettingsError::Pricing));
                    return;
                }
                self.settings.lock().unwrap().preferences = preferences;
                self.updates.publish(Update::CodexReviewPricingChanged);
            }
        }
    }

    fn apply_settings(&mut self, paths: SourcePaths, selection: Option<(u64, Theme)>) {
        let paths = SourcePaths {
            claude: paths.claude.trim().to_owned(),
            codex: paths.codex.trim().to_owned(),
            opencode: paths.opencode.trim().to_owned(),
            gemini: paths.gemini.trim().to_owned(),
            antigravity: paths.antigravity.trim().to_owned(),
        };
        let mut preferences = self.settings.lock().unwrap().preferences.clone();
        let resync = self.config_error || selection.is_none() || preferences.paths != paths;
        let theme = selection.map_or(preferences.theme, |(_, theme)| theme);
        let mut saved = true;
        if resync || theme != preferences.theme {
            preferences.paths = paths;
            preferences.theme = theme;
            saved = self.save_settings(&preferences).is_ok();
            if saved {
                let mut settings = self.settings.lock().unwrap();
                settings.sync.apply_paths(&preferences.paths);
                settings.preferences = preferences;
            }
        }
        if let Some((request_id, _)) = selection {
            self.updates
                .publish(Update::SettingsFinished { request_id, saved });
        } else if !saved {
            self.updates
                .publish(Update::SettingsError(SettingsError::Save));
        }
        if saved
            && resync
            && let Some(status) = self.sync(true)
        {
            self.updates.publish(Update::Sync(status));
        }
    }

    fn save_settings(&mut self, preferences: &Preferences) -> io::Result<()> {
        if self.config_error {
            backup_settings(&self.directory)?;
        }
        save_preferences(&self.directory, preferences)?;
        self.config_error = false;
        Ok(())
    }

    fn open_store(&mut self) {
        if self.store.is_none() {
            self.store = Store::open(&self.directory.join(DATABASE_NAME)).ok();
        }
    }

    fn sync(&mut self, force: bool) -> Option<SyncStatus> {
        if self.config_error {
            return Some(SyncStatus::ConfigError);
        }
        if !force
            && self
                .last_sync
                .is_some_and(|previous| previous.elapsed() < AUTO_SYNC_INTERVAL)
        {
            return None;
        }
        self.updates.publish(Update::Sync(SyncStatus::Searching));
        let paths = self.settings.lock().unwrap().preferences.paths.clone();
        self.open_store();
        let result = self.store.as_mut().and_then(|store| {
            let result = collect::synchronize(store, &paths, |source, stats| {
                self.updates.publish(Update::Sync(SyncStatus::Progress {
                    source,
                    files: stats.files,
                    changes: stats.changes,
                }));
            });
            store.release_cache();
            result.ok()
        });
        let status = if let Some(stats) = result {
            let (summary, state) = {
                let mut settings = self.settings.lock().unwrap();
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
        Some(status)
    }
}
