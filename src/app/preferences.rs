use crate::i18n::{Language, t};
use std::cell::Cell;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::settings::{Preferences, SettingsState, backup_settings, save_preferences};
use super::{SettingsError, SyncRequests, Theme, Update, UpdateSender};
use crate::domain::SourcePaths;

const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

enum Request {
    Label(String, String),
    Settings(SourcePaths, Option<(u64, Theme)>, Option<(Language, bool)>),
    CodexReviewPricing(bool),
    DiscardFailedDraft(u64),
    Flush(Sender<bool>),
}

pub(super) struct PreferenceWriter {
    requests: Sender<Request>,
    pub(super) updates: UpdateSender,
    unconfirmed: Cell<bool>,
}

impl PreferenceWriter {
    pub(super) fn set_label(&self, key: String, label: String) {
        self.unconfirmed.set(true);
        if self.requests.send(Request::Label(key, label)).is_err() {
            self.updates.publish(Update::LabelSaved(false));
        }
    }
    pub(super) fn start(
        directory: PathBuf,
        settings: Arc<Mutex<SettingsState>>,
        updates: UpdateSender,
        sync: SyncRequests,
    ) -> Result<Self, String> {
        let (requests, incoming) = mpsc::channel();
        let worker = Worker {
            directory,
            settings,
            updates: updates.clone(),
            sync,
        };
        thread::Builder::new()
            .name("litetoken-preferences".into())
            .spawn(move || worker.run(incoming))
            .map_err(|_| t::settings_thread_error().to_owned())?;
        Ok(Self {
            requests,
            updates,
            unconfirmed: Cell::new(false),
        })
    }

    pub(super) fn set_settings(
        &self,
        paths: SourcePaths,
        selection: Option<(u64, Theme)>,
        desktop: Option<(Language, bool)>,
    ) {
        self.unconfirmed.set(true);
        if self
            .requests
            .send(Request::Settings(paths, selection, desktop))
            .is_err()
        {
            self.updates.settings_finished(selection, false);
        }
    }

    pub(super) fn discard_failed_draft(&self, request_id: u64) {
        let _ = self.requests.send(Request::DiscardFailedDraft(request_id));
    }

    pub(super) fn set_pricing(&self, enabled: bool) {
        self.unconfirmed.set(true);
        if self
            .requests
            .send(Request::CodexReviewPricing(enabled))
            .is_err()
        {
            self.updates
                .publish(Update::SettingsError(SettingsError::Pricing));
        }
    }

    pub(super) fn flush(&self) -> Result<(), String> {
        self.unconfirmed.set(false);
        let (reply, result) = mpsc::channel();
        let _ = self.requests.send(Request::Flush(reply));
        match result.recv_timeout(FLUSH_TIMEOUT) {
            Ok(true) => Ok(()),
            Ok(false) => Err(t::preferences_failed().into()),
            Err(_) => Err(t::preferences_unconfirmed().into()),
        }
    }
}

impl Drop for PreferenceWriter {
    fn drop(&mut self) {
        // The desktop calls flush explicitly to report errors. Other callers
        // still get the same bounded wait unless they already did so.
        if self.unconfirmed.get() {
            let _ = self.flush();
        }
    }
}

impl UpdateSender {
    fn settings_finished(&self, selection: Option<(u64, Theme)>, saved: bool) {
        if let Some((request_id, _)) = selection {
            self.publish(Update::SettingsFinished { request_id, saved });
        } else if !saved {
            self.publish(Update::SettingsError(SettingsError::Save));
        }
    }
}

struct Worker {
    directory: PathBuf,
    settings: Arc<Mutex<SettingsState>>,
    updates: UpdateSender,
    sync: SyncRequests,
}

impl Worker {
    fn run(self, requests: Receiver<Request>) {
        // A successful write to one category cannot acknowledge a failed
        // change to the other. Retrying that change clears its own error.
        let mut settings_saved = true;
        let mut failed_draft = None;
        let mut pricing_saved = true;
        let mut label_failures = std::collections::BTreeSet::new();
        for request in requests {
            match request {
                Request::Label(key, label) => {
                    let (mut prefs, broken) = self.snapshot();
                    if label.is_empty() {
                        prefs.analysis_names.remove(&key);
                    } else {
                        prefs.analysis_names.insert(key.clone(), label);
                    }
                    let ok = !broken && save_preferences(&self.directory, &prefs).is_ok();
                    if ok {
                        self.settings.lock().unwrap().preferences = prefs;
                        label_failures.remove(&key);
                    } else {
                        label_failures.insert(key);
                    }
                    self.updates.publish(Update::LabelSaved(ok));
                }
                Request::Settings(paths, selection, desktop) => {
                    let result = self.apply_settings(paths, selection, desktop);
                    settings_saved = result.is_ok();
                    failed_draft = match (settings_saved, selection, desktop) {
                        (false, Some((id, _)), Some(_)) => Some(id),
                        _ => None,
                    };
                    self.updates.settings_finished(selection, settings_saved);
                    if let Ok((resync, repriced)) = result {
                        if desktop.is_some() {
                            pricing_saved = true;
                        }
                        if repriced {
                            self.updates.publish(Update::CodexReviewPricingChanged);
                        }
                        if resync {
                            self.sync.request(super::SyncMode::Settings);
                        }
                    }
                }
                Request::DiscardFailedDraft(id) => {
                    // Only the rejected draft being abandoned is resolved.
                    // A newer request, label error or pricing failure still counts.
                    if failed_draft == Some(id) {
                        settings_saved = true;
                        failed_draft = None;
                    }
                }
                Request::CodexReviewPricing(enabled) => {
                    pricing_saved = self.apply_pricing(enabled);
                }
                Request::Flush(reply) => {
                    let _ =
                        reply.send(settings_saved && pricing_saved && label_failures.is_empty());
                }
            }
        }
    }

    fn apply_pricing(&self, enabled: bool) -> bool {
        let (mut preferences, config_error) = self.snapshot();
        if config_error {
            self.updates
                .publish(Update::Sync(super::SyncStatus::ConfigError));
            return false;
        }
        preferences.codex_review_luna = enabled;
        if save_preferences(&self.directory, &preferences).is_err() {
            self.updates
                .publish(Update::SettingsError(SettingsError::Pricing));
            return false;
        }
        self.settings.lock().unwrap().preferences = preferences;
        self.updates.publish(Update::CodexReviewPricingChanged);
        true
    }

    fn snapshot(&self) -> (Preferences, bool) {
        let settings = self.settings.lock().unwrap();
        (settings.preferences.clone(), settings.config_error)
    }

    fn apply_settings(
        &self,
        paths: SourcePaths,
        selection: Option<(u64, Theme)>,
        desktop: Option<(Language, bool)>,
    ) -> io::Result<(bool, bool)> {
        let paths = SourcePaths {
            claude: paths.claude.trim().to_owned(),
            codex: paths.codex.trim().to_owned(),
            opencode: paths.opencode.trim().to_owned(),
            gemini: paths.gemini.trim().to_owned(),
            antigravity: paths.antigravity.trim().to_owned(),
        };
        let (mut preferences, config_error) = self.snapshot();
        let changed = paths != preferences.paths;
        let resync = config_error || selection.is_none() || changed;
        let theme = selection.map_or(preferences.theme, |(_, theme)| theme);
        // One settings edit is persisted as a unit. A price-only change
        // invalidates the displayed report but does not rescan the logs.
        let (language, review) =
            desktop.unwrap_or((preferences.language, preferences.codex_review_luna));
        let repriced = review != preferences.codex_review_luna;
        if resync || theme != preferences.theme || language != preferences.language || repriced {
            preferences.language = language;
            preferences.codex_review_luna = review;
            preferences.paths = paths;
            preferences.theme = theme;
            if config_error {
                backup_settings(&self.directory)?;
            }
            save_preferences(&self.directory, &preferences)?;
            let mut settings = self.settings.lock().unwrap();
            if changed || config_error {
                settings.paths_generation = settings.paths_generation.wrapping_add(1);
                settings.sync.apply_paths(&preferences.paths);
            }
            settings.preferences = preferences;
            settings.config_error = false;
        }
        Ok((resync, repriced))
    }
}
