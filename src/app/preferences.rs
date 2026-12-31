use crate::i18n::{Language, t};
use std::cell::Cell;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::settings::{
    PREFERENCES_NAME, Preferences, SettingsState, backup_settings, save_preferences, stage_json,
};
use super::{SyncRequests, Theme, Update, UpdateSender};
use crate::domain::SourcePaths;

const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

enum Request {
    Label(String, String),
    Settings {
        request_id: u64,
        paths: SourcePaths,
        theme: Theme,
        language: Language,
        review_luna: bool,
    },
    DiscardFailedDraft(u64),
    Flush(Sender<bool>),
}

pub(super) struct PreferenceWriter {
    requests: Sender<Request>,
    pub(super) updates: UpdateSender,
    pub(super) pricing_commit: Arc<Mutex<()>>,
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
        let pricing_commit = Arc::new(Mutex::new(()));
        let worker = Worker {
            directory,
            settings,
            pricing_commit: Arc::clone(&pricing_commit),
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
            pricing_commit,
            unconfirmed: Cell::new(false),
        })
    }

    pub(super) fn set_settings(
        &self,
        paths: SourcePaths,
        theme: Theme,
        language: Language,
        review_luna: bool,
        request_id: u64,
    ) {
        self.unconfirmed.set(true);
        if self
            .requests
            .send(Request::Settings {
                request_id,
                paths,
                theme,
                language,
                review_luna,
            })
            .is_err()
        {
            self.updates.publish(Update::SettingsFinished {
                request_id,
                saved: false,
                pricing_changed: false,
            });
        }
    }

    pub(super) fn discard_failed_draft(&self, request_id: u64) {
        let _ = self.requests.send(Request::DiscardFailedDraft(request_id));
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

struct Worker {
    directory: PathBuf,
    settings: Arc<Mutex<SettingsState>>,
    pricing_commit: Arc<Mutex<()>>,
    updates: UpdateSender,
    sync: SyncRequests,
}

impl Worker {
    fn run(self, requests: Receiver<Request>) {
        let mut failed_draft = None;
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
                Request::Settings {
                    request_id,
                    paths,
                    theme,
                    language,
                    review_luna,
                } => {
                    let result = self.apply_settings(paths, theme, language, review_luna);
                    failed_draft = result.is_err().then_some(request_id);
                    self.updates.publish(Update::SettingsFinished {
                        request_id,
                        saved: result.is_ok(),
                        pricing_changed: matches!(result, Ok((_, true))),
                    });
                    if matches!(result, Ok((true, _))) {
                        self.sync.request(super::SyncMode::Settings);
                    }
                }
                Request::DiscardFailedDraft(id) => {
                    if failed_draft == Some(id) {
                        failed_draft = None;
                    }
                }
                Request::Flush(reply) => {
                    let _ = reply.send(failed_draft.is_none() && label_failures.is_empty());
                }
            }
        }
    }

    fn snapshot(&self) -> (Preferences, bool) {
        let settings = self.settings.lock().unwrap();
        (settings.preferences.clone(), settings.config_error)
    }

    fn apply_settings(
        &self,
        paths: SourcePaths,
        theme: Theme,
        language: Language,
        review: bool,
    ) -> io::Result<(bool, bool)> {
        let paths = SourcePaths {
            claude: paths.claude.trim().to_owned(),
            codex: paths.codex.trim().to_owned(),
            opencode: paths.opencode.trim().to_owned(),
            gemini: paths.gemini.trim().to_owned(),
            antigravity: paths.antigravity.trim().to_owned(),
        };
        let (mut preferences, config_error) = self.snapshot();
        // A pricing change refreshes reports without rescanning logs.
        let resync = config_error || paths != preferences.paths;
        let repriced = review != preferences.codex_review_luna;
        if resync || theme != preferences.theme || language != preferences.language || repriced {
            preferences.language = language;
            preferences.codex_review_luna = review;
            preferences.paths = paths;
            preferences.theme = theme;
            if config_error {
                backup_settings(&self.directory)?;
            }
            let publish = stage_json(&self.directory, PREFERENCES_NAME, &preferences)?;
            // Only the preference worker changes paths. Order the rename with
            // CSV publication and the old scan's COMMIT, without holding the
            // UI settings lock while waiting for either.
            let old_paths = resync.then(|| self.settings.lock().unwrap().paths_cancelled.clone());
            let _commit = repriced.then(|| self.pricing_commit.lock().unwrap());
            let cancelled = old_paths.as_ref().map(|flag| flag.lock().unwrap());
            publish()?;
            let mut settings = self.settings.lock().unwrap();
            if let Some(mut cancelled) = cancelled {
                *cancelled = true;
                settings.paths_cancelled = Default::default();
                settings.paths_generation = settings.paths_generation.wrapping_add(1);
                settings.sync.apply_paths(&preferences.paths);
            }
            settings.preferences = preferences;
            settings.config_error = false;
        }
        Ok((resync, repriced))
    }
}
