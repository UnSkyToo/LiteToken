use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::collect::{self, SourceStats, SyncStats};
use crate::domain::{
    Query, Report, ReviewExemption, Source, SourceCoverages, SourcePaths, UsageOptions, UsagePage,
    UsagePosition,
};
use crate::store::{ReportReader, Store};

#[cfg(test)]
mod tests;

const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(15);
const BACKGROUND_SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);
const DATABASE_NAME: &str = "usage.sqlite3";
const PREFERENCES_NAME: &str = "settings.json";
const SYNC_STATE_NAME: &str = "sync-state.json";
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

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    WarmIndigo,
    ClassicTeal,
    #[default]
    #[serde(other)]
    NeutralBlue,
}

impl Theme {
    pub const fn index(self) -> i32 {
        match self {
            Self::NeutralBlue => 0,
            Self::WarmIndigo => 1,
            Self::ClassicTeal => 2,
        }
    }

    pub const fn from_index(index: i32) -> Self {
        match index {
            1 => Self::WarmIndigo,
            2 => Self::ClassicTeal,
            _ => Self::NeutralBlue,
        }
    }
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
    Coverage {
        request_id: u64,
        coverage: Option<SourceCoverages>,
    },
    UsagePage {
        request_id: u64,
        page: Option<UsagePage>,
    },
    Sync {
        status: String,
        busy: bool,
    },
    CodexReviewPricingChanged,
    SettingsFinished {
        request_id: u64,
        saved: bool,
    },
    Error(String),
}

enum Request {
    Sync(bool),
    Settings(SourcePaths, Option<(u64, Theme)>),
    CodexReviewPricing(bool),
}

enum ReadTarget {
    Report(ReportTarget),
    Coverage,
    UsagePage(UsageOptions, UsagePosition),
}

impl ReadTarget {
    fn same_slot(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Report(a), Self::Report(b)) => a == b,
            (Self::Coverage, Self::Coverage) | (Self::UsagePage(..), Self::UsagePage(..)) => true,
            _ => false,
        }
    }
}

enum ReadRequest {
    Query {
        target: ReadTarget,
        id: u64,
        query: Query,
    },
    ReleaseCache,
}

impl ReadRequest {
    fn is_usage_page(&self) -> bool {
        matches!(
            self,
            Self::Query {
                target: ReadTarget::UsagePage(..),
                ..
            }
        )
    }

    fn is_quick_report(&self) -> bool {
        matches!(
            self,
            Self::Query {
                target: ReadTarget::Report(ReportTarget::Quick),
                ..
            }
        )
    }
}

#[derive(Default)]
struct ReadQueue {
    pending: VecDeque<ReadRequest>,
    usage_generation: u64,
}

impl ReadQueue {
    fn cancel_usage_page(&mut self) {
        self.usage_generation = self.usage_generation.wrapping_add(1);
        self.pending.retain(|request| !request.is_usage_page());
    }

    fn next(&mut self) -> Option<ReadRequest> {
        if self.pending.front().is_some_and(ReadRequest::is_usage_page)
            && let Some(quick) = self.pending.iter().position(ReadRequest::is_quick_report)
        {
            return self.pending.remove(quick);
        }
        self.pending.pop_front()
    }

    fn should_yield_usage_page(&self, generation: u64) -> bool {
        self.usage_generation != generation || self.pending.iter().any(ReadRequest::is_quick_report)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourceSync {
    pub paths: Vec<String>,
    pub checked_at: i64,
    pub last_success_at: Option<i64>,
    pub found: bool,
    pub files: u64,
    pub compressed_files: u64,
    pub skipped: u64,
    pub io_errors: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Preferences {
    paths: SourcePaths,
    theme: Theme,
    codex_review_luna: bool,
    // Preserve date confirmations saved by older versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    review_exemption: Option<ReviewExemption>,
}

struct SettingsState {
    preferences: Preferences,
    sync: SyncState,
}

#[derive(Clone, Debug, Default, Serialize)]
struct SyncState {
    status: Option<String>,
    configured_paths: SourcePaths,
    source_sync: BTreeMap<String, SourceSync>,
}

impl SyncState {
    fn apply_paths(&mut self, paths: &SourcePaths) {
        if self.configured_paths != *paths {
            self.status = None;
        }
        for source in Source::ALL {
            if self.configured_paths.get(source) != paths.get(source) {
                self.source_sync.remove(source.id());
            }
        }
        self.configured_paths = paths.clone();
    }

    fn record_sync(&mut self, checked: i64, stats: SyncStats) {
        for (source, stats) in Source::ALL.into_iter().zip(stats) {
            let last_success_at = if stats.files != 0 && stats.io_errors == 0 {
                Some(checked)
            } else {
                self.source_sync
                    .get(source.id())
                    .filter(|previous| previous.paths == stats.paths)
                    .and_then(|previous| previous.last_success_at)
            };
            self.source_sync.insert(
                source.id().to_owned(),
                SourceSync {
                    paths: stats.paths,
                    checked_at: checked,
                    last_success_at,
                    found: stats.found,
                    files: stats.files,
                    compressed_files: stats.compressed_files,
                    skipped: stats.skipped,
                    io_errors: stats.io_errors,
                },
            );
        }
    }
}

#[derive(Clone)]
struct UpdateSender {
    updates: Sender<Update>,
    wake: Arc<Mutex<Option<Wake>>>,
}

struct SyncWorker {
    directory: PathBuf,
    settings: Arc<Mutex<SettingsState>>,
    config_error: bool,
    store: Option<Store>,
    updates: UpdateSender,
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

        let mut worker = SyncWorker {
            directory,
            settings: Arc::clone(&settings),
            config_error,
            updates,
            sync_pending: Arc::clone(&sync_pending),
            last_sync: None,
            store: None,
        };
        thread::Builder::new()
            .name("litetoken-sync".into())
            .spawn(move || {
                if config_error {
                    worker.updates.publish(Update::Error(
                        "配置读取失败，可在设置中重新保存日志路径。".into(),
                    ));
                } else {
                    let status = worker.settings.lock().unwrap().sync.status.clone();
                    if let Some(status) = status {
                        worker.updates.publish(Update::Sync {
                            status,
                            busy: false,
                        });
                    }
                }
                worker.open_store();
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

    pub fn request_report(&self, target: ReportTarget, request_id: u64, query: Query) {
        self.request_read(ReadTarget::Report(target), request_id, query);
    }

    pub fn request_usage_page(
        &self,
        request_id: u64,
        query: Query,
        options: UsageOptions,
        position: UsagePosition,
    ) {
        self.request_read(ReadTarget::UsagePage(options, position), request_id, query);
    }

    pub fn request_coverage(
        &self,
        request_id: u64,
        start: Option<NaiveDate>,
        end: Option<NaiveDate>,
    ) {
        self.request_read(
            ReadTarget::Coverage,
            request_id,
            Query {
                start,
                end,
                ..Query::default()
            },
        );
    }

    fn request_read(&self, target: ReadTarget, request_id: u64, query: Query) {
        let mut pending = self.reports.lock().unwrap();
        if matches!(
            target,
            ReadTarget::Report(ReportTarget::Main) | ReadTarget::UsagePage(..)
        ) {
            pending.cancel_usage_page();
        }
        pending
            .pending
            .retain(|request| !matches!(request, ReadRequest::ReleaseCache));
        let previous = pending.pending.iter_mut().find(|pending| {
            matches!(pending, ReadRequest::Query { target: queued, .. } if queued.same_slot(&target))
        });
        let request = ReadRequest::Query {
            target,
            id: request_id,
            query,
        };
        if let Some(previous) = previous {
            *previous = request;
        } else {
            pending.pending.push_back(request);
        }
        drop(pending);
        // A queued wakeup is enough for all pending reads.
        let _ = self.report_ready.try_send(());
    }

    pub fn cancel_usage_page(&self) {
        self.reports.lock().unwrap().cancel_usage_page();
    }

    pub fn release_report_cache(&self) {
        let mut pending = self.reports.lock().unwrap();
        if !matches!(pending.pending.back(), Some(ReadRequest::ReleaseCache)) {
            pending.pending.push_back(ReadRequest::ReleaseCache);
        }
        drop(pending);
        let _ = self.report_ready.try_send(());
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

fn run_reports(
    database: &Path,
    reports: &Mutex<ReadQueue>,
    wakeups: Receiver<()>,
    settings: &Mutex<SettingsState>,
    updates: &UpdateSender,
) {
    let mut reader: Option<ReportReader> = None;
    loop {
        let (next, usage_generation) = {
            let mut reports = reports.lock().unwrap();
            (reports.next(), reports.usage_generation)
        };
        let Some(request) = next else {
            if wakeups.recv().is_err() {
                return;
            }
            continue;
        };
        let ReadRequest::Query { target, id, query } = request else {
            if let Some(reader) = &reader {
                reader.release_cache();
            }
            continue;
        };
        if reader.is_none() {
            reader = ReportReader::open(database).ok();
        }
        let update = match target {
            ReadTarget::Report(_) => {
                let review_luna = settings.lock().unwrap().preferences.codex_review_luna;
                match reader
                    .as_ref()
                    .and_then(|reader| reader.report(&query, review_luna).ok())
                {
                    Some(report) => Update::Report {
                        request_id: id,
                        query,
                        report: Box::new(report),
                    },
                    None => Update::ReportError {
                        request_id: id,
                        message: "无法读取本地用量数据库。".into(),
                    },
                }
            }
            ReadTarget::Coverage => Update::Coverage {
                request_id: id,
                coverage: reader
                    .as_ref()
                    .and_then(|reader| reader.coverage(&query).ok()),
            },
            ReadTarget::UsagePage(options, position) => {
                let review_luna = settings.lock().unwrap().preferences.codex_review_luna;
                let page = reader.as_ref().map(|reader| {
                    reader.usage_page_interruptible(&query, options, &position, review_luna, || {
                        reports
                            .lock()
                            .unwrap()
                            .should_yield_usage_page(usage_generation)
                    })
                });
                let mut reports = reports.lock().unwrap();
                if reports.usage_generation != usage_generation {
                    continue;
                }
                if let Some(Ok(None)) = page {
                    // The tray requested a report mid-scan. Resume this request
                    // after the quick report if the details view still wants it.
                    reports.pending.push_back(ReadRequest::Query {
                        target: ReadTarget::UsagePage(options, position),
                        id,
                        query,
                    });
                    continue;
                }
                Update::UsagePage {
                    request_id: id,
                    page: page.and_then(Result::ok).flatten(),
                }
            }
        };
        if matches!(
            &update,
            Update::ReportError { .. }
                | Update::Coverage { coverage: None, .. }
                | Update::UsagePage { page: None, .. }
        ) {
            reader = None;
        }
        updates.publish(update);
    }
}

impl SyncWorker {
    fn run(&mut self, requests: Receiver<Request>, background_interval: Duration) {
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
                self.sync(force);
                self.sync_pending.store(false, Ordering::Release);
            }
            Request::Settings(paths, selection) => self.apply_settings(paths, selection),
            Request::CodexReviewPricing(enabled) => {
                if self.config_error {
                    self.updates
                        .publish(Update::Error("请先在设置中恢复日志路径。".into()));
                    return;
                }
                let mut preferences = self.settings.lock().unwrap().preferences.clone();
                preferences.codex_review_luna = enabled;
                if self.save_settings(&preferences).is_err() {
                    self.updates
                        .publish(Update::Error("无法保存自动审查估算选项。".into()));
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
            self.updates.publish(Update::Error("无法保存设置。".into()));
        }
        if saved && resync {
            self.sync(true);
        }
    }

    fn save_settings(&mut self, preferences: &Preferences) -> io::Result<()> {
        if self.config_error {
            let source = self.directory.join(PREFERENCES_NAME);
            match fs::read(source) {
                Ok(bytes) => {
                    let stamp = Local::now().timestamp_nanos_opt().unwrap_or_default();
                    let backup = self
                        .directory
                        .join(format!("settings.unreadable-{stamp}.json"));
                    fs::File::create_new(backup)?.write_all(&bytes)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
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

    fn sync(&mut self, force: bool) {
        if self.config_error {
            self.updates
                .publish(Update::Error("配置读取失败，重新保存设置后可同步。".into()));
            return;
        }
        if !force
            && self
                .last_sync
                .is_some_and(|previous| previous.elapsed() < AUTO_SYNC_INTERVAL)
        {
            return;
        }
        self.updates.publish(Update::Sync {
            status: "正在查找本地会话日志…".into(),
            busy: true,
        });
        let paths = self.settings.lock().unwrap().preferences.paths.clone();
        self.open_store();
        let result = self.store.as_mut().and_then(|store| {
            collect::synchronize(store, &paths, |source, stats| {
                self.updates.publish(Update::Sync {
                    status: format!(
                        "正在同步 {} · {} 个文件 · {} 条更新",
                        source.label(),
                        stats.files,
                        stats.changes
                    ),
                    busy: true,
                });
            })
            .ok()
        });
        match result {
            Some(stats) => {
                let status = sync_status(&stats);
                let state = {
                    let mut settings = self.settings.lock().unwrap();
                    settings.sync.status = Some(status.clone());
                    settings.sync.record_sync(Local::now().timestamp(), stats);
                    settings.sync.clone()
                };
                let _ = save_json(&self.directory, SYNC_STATE_NAME, &state);
                self.updates.publish(Update::Sync {
                    status,
                    busy: false,
                });
            }
            None => {
                self.store = None;
                self.updates.publish(Update::Sync {
                    status: "同步失败，已完成的批次保存在本地，可以重试。".into(),
                    busy: false,
                });
            }
        }
        self.last_sync = Some(Instant::now());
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
    match fs::read(directory.join(PREFERENCES_NAME)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(preferences) => (preferences, false),
            Err(_) => (Preferences::default(), true),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Preferences::default(), false),
        Err(_) => (Preferences::default(), true),
    }
}

fn save_preferences(directory: &Path, preferences: &Preferences) -> io::Result<()> {
    save_json(directory, PREFERENCES_NAME, preferences)
}

fn load_sync_state(directory: &Path, paths: &SourcePaths) -> SyncState {
    let bytes = match fs::read(directory.join(SYNC_STATE_NAME)) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::read(directory.join(PREFERENCES_NAME))
        }
        Err(error) => Err(error),
    };
    let value: serde_json::Value = bytes
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut state = SyncState {
        status: value["status"].as_str().map(str::to_owned),
        configured_paths: serde_json::from_value(value["configured_paths"].clone())
            .unwrap_or_else(|_| paths.clone()),
        source_sync: value["source_sync"]
            .as_object()
            .into_iter()
            .flat_map(|sources| sources.iter())
            .filter_map(|(source, state)| {
                serde_json::from_value(state.clone())
                    .ok()
                    .map(|state| (source.clone(), state))
            })
            .collect(),
    };
    state.apply_paths(paths);
    state
}

fn save_json(directory: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let pending = directory.join(format!("{name}.tmp"));
    fs::write(&pending, serde_json::to_vec(value)?)?;
    fs::rename(pending, directory.join(name))
}
