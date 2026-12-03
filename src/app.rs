use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::collect::{self, SourceStats, SyncStats};
use crate::domain::{Query, Report, ReviewExemption, Source, SourcePaths};
use crate::store::Store;

const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(15);
type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct Backend {
    requests: Sender<Request>,
    updates: Receiver<Update>,
    preferences: Arc<Mutex<Preferences>>,
    wake: Arc<Mutex<Option<Wake>>>,
    sync_pending: Arc<AtomicBool>,
}

pub enum Update {
    Report {
        request_id: u64,
        query: Query,
        report: Box<Report>,
    },
    ReportError {
        request_id: u64,
        message: String,
    },
    Sync {
        status: String,
        busy: bool,
    },
    CodexReviewPricingChanged,
    Error(String),
}

enum Request {
    Report(u64, Query),
    Sync(bool),
    SourcePaths(SourcePaths),
    CodexReviewPricing(bool),
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Preferences {
    paths: SourcePaths,
    status: Option<String>,
    codex_review_luna: bool,
    // Preserve date confirmations saved by older versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    review_exemption: Option<ReviewExemption>,
}

struct Worker {
    directory: PathBuf,
    preferences: Arc<Mutex<Preferences>>,
    updates: Sender<Update>,
    wake: Arc<Mutex<Option<Wake>>>,
    sync_pending: Arc<AtomicBool>,
    last_sync: Option<Instant>,
}

impl Backend {
    pub fn open() -> Result<Self, String> {
        let directory = env::var_os("LOCALAPPDATA")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "无法定位 Windows 本地应用数据目录。".to_owned())?
            .join("LiteToken");
        fs::create_dir_all(&directory).map_err(|_| "无法创建 LiteToken 数据目录。".to_owned())?;
        let (preferences, config_error) = load_preferences(&directory);
        let (request_tx, request_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let preferences = Arc::new(Mutex::new(preferences));
        let wake = Arc::new(Mutex::new(None));
        let sync_pending = Arc::new(AtomicBool::new(false));
        let mut worker = Worker {
            directory,
            preferences: Arc::clone(&preferences),
            updates: update_tx,
            wake: Arc::clone(&wake),
            sync_pending: Arc::clone(&sync_pending),
            last_sync: None,
        };
        thread::Builder::new()
            .name("litetoken-worker".into())
            .spawn(move || {
                if config_error {
                    worker.publish(Update::Error(
                        "配置读取失败，可在设置中重新保存日志路径。".into(),
                    ));
                } else {
                    let status = worker.preferences.lock().unwrap().status.clone();
                    if let Some(status) = status {
                        worker.publish(Update::Sync {
                            status,
                            busy: false,
                        });
                    }
                }
                while let Ok(request) = request_rx.recv() {
                    worker.handle(request);
                }
            })
            .map_err(|_| "无法启动 LiteToken 后台线程。".to_owned())?;
        Ok(Self {
            requests: request_tx,
            updates: update_rx,
            preferences,
            wake,
            sync_pending,
        })
    }

    pub fn paths(&self) -> SourcePaths {
        self.preferences.lock().unwrap().paths.clone()
    }

    pub fn set_paths(&self, paths: SourcePaths) {
        let _ = self.requests.send(Request::SourcePaths(paths));
    }

    pub fn codex_review_luna(&self) -> bool {
        self.preferences.lock().unwrap().codex_review_luna
    }

    pub fn set_codex_review_luna(&self, enabled: bool) {
        let _ = self.requests.send(Request::CodexReviewPricing(enabled));
    }

    pub fn set_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        let wake: Wake = Arc::new(wake);
        *self.wake.lock().unwrap() = Some(Arc::clone(&wake));
        wake();
    }

    pub fn request_report(&self, request_id: u64, query: Query) {
        let _ = self.requests.send(Request::Report(request_id, query));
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

impl Worker {
    fn publish(&self, update: Update) {
        if self.updates.send(update).is_ok() {
            let wake = self.wake.lock().unwrap().clone();
            if let Some(wake) = wake {
                wake();
            }
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Report(request_id, query) => {
                let review_luna = self.preferences.lock().unwrap().codex_review_luna;
                match self
                    .store()
                    .and_then(|store| store.with_codex_review_luna(review_luna).report(&query))
                {
                    Ok(report) => self.publish(Update::Report {
                        request_id,
                        query,
                        report: Box::new(report),
                    }),
                    Err(_) => self.publish(Update::ReportError {
                        request_id,
                        message: "无法读取本地用量数据库。".into(),
                    }),
                }
            }
            Request::Sync(force) => {
                self.sync(force);
                self.sync_pending.store(false, Ordering::Release);
            }
            Request::SourcePaths(paths) => {
                let mut preferences = self.preferences.lock().unwrap().clone();
                preferences.paths = SourcePaths {
                    claude: paths.claude.trim().to_owned(),
                    codex: paths.codex.trim().to_owned(),
                    opencode: paths.opencode.trim().to_owned(),
                    gemini: paths.gemini.trim().to_owned(),
                    antigravity: paths.antigravity.trim().to_owned(),
                };
                if save_preferences(&self.directory, &preferences).is_err() {
                    self.publish(Update::Error("无法保存日志路径。".into()));
                    return;
                }
                *self.preferences.lock().unwrap() = preferences;
                self.sync(true);
            }
            Request::CodexReviewPricing(enabled) => {
                let mut preferences = self.preferences.lock().unwrap().clone();
                preferences.codex_review_luna = enabled;
                if save_preferences(&self.directory, &preferences).is_err() {
                    self.publish(Update::Error("无法保存自动审查估算选项。".into()));
                    return;
                }
                *self.preferences.lock().unwrap() = preferences;
                self.publish(Update::CodexReviewPricingChanged);
            }
        }
    }

    fn store(&self) -> rusqlite::Result<Store> {
        Store::open(&self.directory.join("usage.sqlite3"))
    }

    fn sync(&mut self, force: bool) {
        if !force
            && self
                .last_sync
                .is_some_and(|previous| previous.elapsed() < AUTO_SYNC_INTERVAL)
        {
            return;
        }
        self.publish(Update::Sync {
            status: "正在查找本地会话日志…".into(),
            busy: true,
        });
        let paths = self.preferences.lock().unwrap().paths.clone();
        let result = self.store().and_then(|mut store| {
            collect::synchronize(&mut store, &paths, |source, stats| {
                self.publish(Update::Sync {
                    status: format!(
                        "正在同步 {} · {} 个文件 · {} 条更新",
                        source.label(),
                        stats.files,
                        stats.changes
                    ),
                    busy: true,
                });
            })
        });
        self.last_sync = Some(Instant::now());
        match result {
            Ok(stats) => {
                let status = sync_status(&stats);
                let mut preferences = self.preferences.lock().unwrap().clone();
                preferences.status = Some(status.clone());
                let _ = save_preferences(&self.directory, &preferences);
                *self.preferences.lock().unwrap() = preferences;
                self.publish(Update::Sync {
                    status,
                    busy: false,
                });
            }
            Err(_) => self.publish(Update::Sync {
                status: "同步失败，已完成的批次保存在本地，可以重试。".into(),
                busy: false,
            }),
        }
    }
}

fn sync_status(stats: &SyncStats) -> String {
    let source = |source: Source, stats: &SourceStats| {
        let state = if stats.compressed_files != 0 {
            format!(
                "{} 个文件（{} 个压缩）",
                stats.files, stats.compressed_files
            )
        } else if stats.files != 0 {
            format!("{} 个文件", stats.files)
        } else if stats.io_errors != 0 {
            "读取受限".into()
        } else if stats.found {
            "暂无日志".into()
        } else {
            "未找到".into()
        };
        format!("{} {state}", source.label())
    };
    let skipped: u64 = stats.iter().map(|stats| stats.skipped).sum();
    let errors: u64 = stats.iter().map(|stats| stats.io_errors).sum();
    let checked = Local::now().format("%m-%d %H:%M");
    let present: Vec<_> = Source::ALL
        .into_iter()
        .zip(stats)
        .filter(|(_, stats)| stats.found || stats.io_errors != 0)
        .map(|(app, stats)| source(app, stats))
        .collect();
    let found = if present.is_empty() {
        "未找到用量数据源".into()
    } else {
        present.join(" · ")
    };
    format!("{checked} · {found} · 跳过 {skipped} 条 · 读取异常 {errors}")
}

fn load_preferences(directory: &Path) -> (Preferences, bool) {
    match fs::read(directory.join("settings.json")) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(preferences) => (preferences, false),
            Err(_) => (Preferences::default(), true),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Preferences::default(), false),
        Err(_) => (Preferences::default(), true),
    }
}

fn save_preferences(directory: &Path, preferences: &Preferences) -> io::Result<()> {
    let pending = directory.join("settings.json.tmp");
    fs::write(&pending, serde_json::to_vec(preferences)?)?;
    fs::rename(pending, directory.join("settings.json"))
}
