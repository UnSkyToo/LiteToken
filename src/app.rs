mod data;
mod preferences;
mod reads;
mod settings;
mod sync;
#[cfg(test)]
mod tests;

use crate::i18n::{Language, t};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::domain::{Query, Report, Source, SourceCoverages, SourcePaths, UsagePage};

use preferences::PreferenceWriter;
use reads::{ReadQueue, run_reports};
use settings::{SettingsState, load_preferences, load_sync_state};
use sync::{SyncRequests, SyncWorker};

pub use crate::collect::SyncStep;
pub use crate::collect::titles::{LabelReceipt, Labels};
pub use data::DataJob;
pub use settings::{SourceSync, SyncHistory, SyncReceipt, Theme};
pub use sync::{SyncCompletion, SyncMode, SyncRun, SyncStatus, SyncSummary};

const BACKGROUND_SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);
// SQLite's user_version carries the schema version. All readers, the writer
// and pending restores must agree on the same stable filename.
const DATABASE_NAME: &str = "litetoken.sqlite3";
type Wake = Arc<dyn Fn() + Send + Sync>;

/// The selected source, its peers and the history come from one settings lock.
pub struct SyncSnapshot {
    pub paths: SourcePaths,
    pub sources: [Option<SourceSync>; Source::ALL.len()],
    pub history: SyncHistory,
}

pub struct Backend {
    desktop_reports: bool,
    data: data::Files,
    preferences: PreferenceWriter,
    requests: SyncRequests,
    reports: Arc<Mutex<ReadQueue>>,
    report_ready: SyncSender<()>,
    updates: Receiver<Update>,
    settings: Arc<Mutex<SettingsState>>,
    wake: Arc<Mutex<Option<Wake>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReportTarget {
    Main,
    Quick,
}

pub enum Update {
    LabelSaved(bool),
    Labels {
        request_id: u64,
        version: crate::domain::ReportVersion,
        paths_generation: u64,
        labels: Labels,
    },
    DirectoryReviewed(Result<bool, String>),
    Analysis {
        request_id: u64,
        result: Option<Box<crate::store::analysis::Analysis>>,
    },
    DataFinished(Result<String, String>),
    Ranking {
        request_id: u64,
        report: Option<Box<Report>>,
    },
    Report {
        request_id: u64,
        query: Query,
        report: Box<Report>,
        version: crate::domain::ReportVersion,
    },
    ReportStale {
        request_id: u64,
    },
    ReportError {
        request_id: u64,
    },
    Coverage {
        request_id: u64,
        coverage: Option<SourceCoverages>,
    },
    UsagePage {
        request_id: u64,
        page: Option<UsagePage>,
    },
    UsageSummary {
        request_id: u64,
        totals: Option<Box<crate::domain::Totals>>,
    },
    Sync(SyncStatus),
    ReportCacheReleased,
    SettingsFinished {
        request_id: u64,
        saved: bool,
        pricing_changed: bool,
    },
}

#[derive(Clone)]
struct UpdateSender {
    updates: Sender<Update>,
    wake: Arc<Mutex<Option<Wake>>>,
}

impl Backend {
    pub fn open() -> Result<Self, String> {
        let directory = env::var_os("LOCALAPPDATA")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| t::local_data_error().to_owned())?
            .join("LiteToken");
        Self::open_in(directory, BACKGROUND_SYNC_INTERVAL)
    }

    fn open_in(directory: PathBuf, background_interval: Duration) -> Result<Self, String> {
        fs::create_dir_all(&directory).map_err(|_| t::create_data_error().to_owned())?;
        let (preferences, config_error) = load_preferences(&directory);
        preferences.language.activate();
        let data = data::Files::open(directory.clone());
        let sync = if data.restored() || !directory.join(DATABASE_NAME).is_file() {
            // New and restored databases ignore stale diagnostics, but their
            // first saved check must already belong to the configured paths.
            let mut state = settings::SyncState::default();
            state.apply_paths(&preferences.paths);
            state
        } else {
            load_sync_state(&directory, &preferences.paths)
        };
        let (report_ready, report_wakeups) = mpsc::sync_channel(1);
        let (initialized_tx, initialized_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let settings = Arc::new(Mutex::new(SettingsState {
            sync_issue: None,
            preferences,
            // The worker checks saved history against its actual SQLite
            // connection before exposing it to readers or the scheduler.
            sync: Default::default(),
            config_error,
            paths_generation: 0,
            paths_cancelled: Default::default(),
        }));
        let wake = Arc::new(Mutex::new(None));
        let reports = Arc::new(Mutex::new(ReadQueue::default()));
        let updates = UpdateSender {
            updates: update_tx,
            wake: Arc::clone(&wake),
        };

        let database = directory.join(DATABASE_NAME);
        let pending_reports = Arc::clone(&reports);
        let report_settings = Arc::clone(&settings);
        let report_updates = updates.clone();
        thread::Builder::new()
            .name("litetoken-report".into())
            .spawn(move || {
                // Wait for database initialization, then read independently of sync.
                if initialized_rx.recv().is_ok() {
                    run_reports(
                        &database,
                        &pending_reports,
                        report_wakeups,
                        &report_settings,
                        &report_updates,
                    );
                }
            })
            .map_err(|_| t::report_thread_error().to_owned())?;

        let (requests, mut worker) =
            SyncWorker::new(directory.clone(), Arc::clone(&settings), updates.clone());
        let preferences =
            PreferenceWriter::start(directory, Arc::clone(&settings), updates, requests.clone())?;
        thread::Builder::new()
            .name("litetoken-sync".into())
            .spawn(move || {
                worker.initialize(sync);
                let _ = initialized_tx.send(());
                worker.run(background_interval);
            })
            .map_err(|_| t::sync_thread_error().to_owned())?;
        Ok(Self {
            desktop_reports: false,
            data,
            preferences,
            requests,
            reports,
            report_ready,
            updates: update_rx,
            settings,
            wake,
        })
    }

    /// Opt in to the fields consumed by the desktop. Day charts use
    /// Report::trend(), tray reads omit filters, models and fee breakdowns,
    /// and pinned rankings contain only totals and breakdowns.
    pub fn with_desktop_reports(mut self) -> Self {
        self.desktop_reports = true;
        self
    }

    pub fn paths(&self) -> SourcePaths {
        self.settings.lock().unwrap().preferences.paths.clone()
    }

    pub fn analysis_label(&self, key: &str) -> Option<String> {
        self.settings
            .lock()
            .unwrap()
            .preferences
            .analysis_names
            .get(key)
            .cloned()
    }

    pub fn set_analysis_label(&self, key: String, label: &str) -> Result<(), String> {
        let label = label.trim();
        if key.is_empty()
            || key.len() > 120
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == ':' || c == '-')
        {
            return Err(t::unknown_group().into());
        }
        if label.chars().count() > 40
            || label
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\'))
        {
            return Err(t::invalid_name().into());
        }
        self.preferences.set_label(key, label.to_owned());
        Ok(())
    }

    pub fn settings(&self) -> (SourcePaths, Theme) {
        let settings = self.settings.lock().unwrap();
        let preferences = &settings.preferences;
        (preferences.paths.clone(), preferences.theme)
    }

    pub fn source_sync(&self, source: Source) -> (String, Option<SourceSync>) {
        let settings = self.settings.lock().unwrap();
        (
            settings.preferences.paths.get(source).to_owned(),
            settings.sync.source_sync.get(source.id()).cloned(),
        )
    }

    pub fn sync_snapshot(&self) -> SyncSnapshot {
        let state = self.settings.lock().unwrap();
        Self::snapshot(&state)
    }

    fn snapshot(state: &SettingsState) -> SyncSnapshot {
        SyncSnapshot {
            paths: state.preferences.paths.clone(),
            sources: Source::ALL.map(|source| state.sync.source_sync.get(source.id()).cloned()),
            history: state.sync.history,
        }
    }

    // The desktop is a separate crate. Keep source rows and their warnings
    // on one settings lock without changing public row or callback layouts.
    #[doc(hidden)]
    pub fn desktop_sync_snapshot(
        &self,
        status: &SyncStatus,
    ) -> (SyncSnapshot, [bool; Source::ALL.len()], bool) {
        let state = self.settings.lock().unwrap();
        let snapshot = Self::snapshot(&state);
        let reused = Source::ALL.map(|s| state.sync.reused_skips.contains(s.id()));
        // Consecutive completions can share a wall-clock second. Never attach
        // the next run's warning to an earlier notification still in flight.
        let affected = matches!(status, SyncStatus::Finished(summary)
        if summary.completion.map(|done| done.ended) == state.sync.ended
            && snapshot.sources.iter().zip(reused).any(|(row, bad)| {
                bad && row.as_ref().is_some_and(|s| s.checked_at == summary.checked_at)
            }));
        (snapshot, reused, affected)
    }

    pub fn sync_history(&self) -> SyncHistory {
        self.settings.lock().unwrap().sync.history
    }

    pub fn language(&self) -> Language {
        self.settings.lock().unwrap().preferences.language
    }

    pub fn theme(&self) -> Theme {
        self.settings.lock().unwrap().preferences.theme
    }

    pub fn save_desktop_settings(
        &self,
        paths: SourcePaths,
        theme: Theme,
        language: Language,
        review_luna: bool,
        request_id: u64,
    ) {
        self.preferences
            .set_settings(paths, theme, language, review_luna, request_id);
    }

    pub fn codex_review_luna(&self) -> bool {
        self.settings.lock().unwrap().preferences.codex_review_luna
    }

    /// Stop reporting an explicitly discarded draft at shutdown. No disk writes.
    pub fn discard_failed_draft(&self, request_id: u64) {
        self.preferences.discard_failed_draft(request_id);
    }

    /// Confirm earlier preference writes without waiting for a running import.
    pub fn flush_preferences(&self) -> Result<(), String> {
        self.preferences.flush()
    }

    pub fn set_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        let wake: Wake = Arc::new(wake);
        *self.wake.lock().unwrap() = Some(Arc::clone(&wake));
        wake();
    }

    pub fn sync(&self, force: bool) {
        self.requests.request(if force {
            SyncMode::Manual
        } else {
            SyncMode::Automatic
        });
    }

    /// Opening the tray is a request for current usage, even when another
    /// automatic scan finished in the last few seconds.
    pub fn refresh_tray(&self) {
        self.requests.request_tray();
    }

    pub fn try_recv(&self) -> Option<Update> {
        loop {
            let update = self.updates.try_recv().ok()?;
            if let Update::Labels {
                paths_generation,
                version,
                ..
            } = &update
            {
                let state = self.settings.lock().unwrap();
                if *paths_generation != state.paths_generation
                    || version.review_luna != state.preferences.codex_review_luna
                {
                    continue;
                }
            }
            return Some(update);
        }
    }
}

impl UpdateSender {
    fn publish(&self, update: Update) {
        #[cfg(feature = "diagnostics")]
        match &update {
            Update::SettingsFinished { saved: false, .. } => {
                crate::diagnostics::fault("settings_save")
            }
            Update::LabelSaved(false) => crate::diagnostics::fault("label_save"),
            Update::DirectoryReviewed(Err(_)) => crate::diagnostics::fault("directory_review"),
            Update::DataFinished(Err(_)) => crate::diagnostics::fault("file_operation"),
            Update::Sync(SyncStatus::IncompatibleDatabase) => crate::diagnostics::fault("schema"),
            _ => {}
        }
        if self.updates.send(update).is_ok() {
            self.wake();
        }
    }

    fn wake(&self) {
        let wake = self.wake.lock().unwrap().clone();
        if let Some(wake) = wake {
            wake();
        }
    }
}
