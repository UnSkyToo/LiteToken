mod reads;
mod settings;
mod sync;
#[cfg(test)]
mod tests;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::domain::{Query, Report, Source, SourceCoverages, SourcePaths, UsagePage};

use reads::{ReadQueue, run_reports};
use settings::{SettingsState, load_preferences, load_sync_state};
use sync::SyncWorker;

pub use settings::{SourceSync, Theme};
pub use sync::{SyncStatus, SyncSummary};

const BACKGROUND_SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);
const DATABASE_NAME: &str = "usage.sqlite3";
type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct Backend {
    requests: Sender<Request>,
    reports: Arc<Mutex<ReadQueue>>,
    report_ready: SyncSender<()>,
    updates: Receiver<Update>,
    settings: Arc<Mutex<SettingsState>>,
    wake: Arc<Mutex<Option<Wake>>>,
    sync_pending: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReportTarget {
    Main,
    Quick,
}

pub enum Update {
    Report {
        request_id: u64,
        query: Query,
        report: Box<Report>,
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
    Sync(SyncStatus),
    ReportCacheReleased,
    CodexReviewPricingChanged,
    SettingsFinished {
        request_id: u64,
        saved: bool,
    },
    SettingsError(SettingsError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    Save,
    Pricing,
}

enum Request {
    Sync(bool),
    Settings(SourcePaths, Option<(u64, Theme)>),
    CodexReviewPricing(bool),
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
            .ok_or_else(|| "无法定位 Windows 本地应用数据目录。".to_owned())?
            .join("LiteToken");
        Self::open_in(directory, BACKGROUND_SYNC_INTERVAL)
    }

    fn open_in(directory: PathBuf, background_interval: Duration) -> Result<Self, String> {
        fs::create_dir_all(&directory).map_err(|_| "无法创建 LiteToken 数据目录。".to_owned())?;
        let (preferences, config_error) = load_preferences(&directory);
        let sync = load_sync_state(&directory, &preferences.paths);
        let (request_tx, request_rx) = mpsc::channel();
        let (report_ready, report_wakeups) = mpsc::sync_channel(1);
        let (initialized_tx, initialized_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let settings = Arc::new(Mutex::new(SettingsState { preferences, sync }));
        let wake = Arc::new(Mutex::new(None));
        let sync_pending = Arc::new(AtomicBool::new(false));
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
                // Wait for database creation and migrations, then read independently of sync.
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
            .map_err(|_| "无法启动 LiteToken 报表线程。".to_owned())?;

        let mut worker = SyncWorker::new(
            directory,
            Arc::clone(&settings),
            config_error,
            updates,
            Arc::clone(&sync_pending),
        );
        thread::Builder::new()
            .name("litetoken-sync".into())
            .spawn(move || {
                worker.initialize();
                let _ = initialized_tx.send(());
                worker.run(request_rx, background_interval);
            })
            .map_err(|_| "无法启动 LiteToken 后台线程。".to_owned())?;
        Ok(Self {
            requests: request_tx,
            reports,
            report_ready,
            updates: update_rx,
            settings,
            wake,
            sync_pending,
        })
    }

    pub fn paths(&self) -> SourcePaths {
        self.settings.lock().unwrap().preferences.paths.clone()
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

    pub fn set_paths(&self, paths: SourcePaths) {
        let _ = self.requests.send(Request::Settings(paths, None));
    }

    pub fn theme(&self) -> Theme {
        self.settings.lock().unwrap().preferences.theme
    }

    pub fn set_settings(&self, paths: SourcePaths, theme: Theme, request_id: u64) {
        let _ = self
            .requests
            .send(Request::Settings(paths, Some((request_id, theme))));
    }

    pub fn codex_review_luna(&self) -> bool {
        self.settings.lock().unwrap().preferences.codex_review_luna
    }

    pub fn set_codex_review_luna(&self, enabled: bool) {
        let _ = self.requests.send(Request::CodexReviewPricing(enabled));
    }

    pub fn set_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        let wake: Wake = Arc::new(wake);
        *self.wake.lock().unwrap() = Some(Arc::clone(&wake));
        wake();
    }

    pub fn sync(&self, force: bool) {
        if self.sync_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.requests.send(Request::Sync(force)).is_err() {
            self.sync_pending.store(false, Ordering::Release);
        }
    }

    pub fn try_recv(&self) -> Option<Update> {
        self.updates.try_recv().ok()
    }
}

impl UpdateSender {
    fn publish(&self, update: Update) {
        if self.updates.send(update).is_ok() {
            let wake = self.wake.lock().unwrap().clone();
            if let Some(wake) = wake {
                wake();
            }
        }
    }
}
