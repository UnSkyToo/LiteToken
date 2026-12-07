mod icon;
mod slint_dialogs;
mod slint_main;
mod slint_quick;
mod sync_details;
mod usage_details;
mod view;

use std::cell::RefCell;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use chrono::{Days, Local, NaiveDate};
use slint::{Timer, TimerMode};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::DwmSetWindowAttribute,
        Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
    },
    System::{LibraryLoader::GetModuleHandleW, Registry::*, Threading::CreateMutexW},
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetDpiForWindow,
            SetProcessDpiAwarenessContext,
        },
        Input::KeyboardAndMouse::GetDoubleClickTime,
        Shell::*,
        WindowsAndMessaging::*,
    },
};

use crate::app::{Backend, ReportTarget, Theme, Update};
use crate::domain::{Breakdown, GroupBy, Query, Report, SourcePaths};

use icon::{AppIcons, WindowIcons};

const OWNER: &str = "LiteToken.Desktop.Owner.v1";
const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const WM_ACTIVATE_MAIN: u32 = WM_APP + 2;
const WM_BACKEND: u32 = WM_APP + 3;
const WM_CLOSE_OVERVIEW: u32 = WM_APP + 4;
const WM_CLOSE_QUICK: u32 = WM_APP + 5;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const TRAY_CLICK_TIMER: usize = 1;
const REPORT_CACHE_IDLE_DELAY: Duration = Duration::from_secs(30);

type DateBounds = (Option<NaiveDate>, Option<NaiveDate>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Range {
    Today,
    Week,
    Month,
    All,
    Dates(NaiveDate, NaiveDate),
}

fn today() -> NaiveDate {
    Local::now().date_naive()
}

impl Range {
    fn bounds(self) -> DateBounds {
        let end = today();
        match self {
            Self::Today => (Some(end), Some(end)),
            Self::Week => (end.checked_sub_days(Days::new(6)), Some(end)),
            Self::Month => (end.checked_sub_days(Days::new(29)), Some(end)),
            Self::All => (None, None),
            Self::Dates(start, end) => (Some(start), Some(end)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Chart {
    Trend,
    Calendar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Metric {
    Tokens,
    Cost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rank {
    Models,
    Sources,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Action {
    Settings,
    Sync,
    SyncDetails,
    Range(Range),
    CustomRange,
    Source(Option<String>),
    Model(Option<String>),
    ToggleRankModel(String),
    Group(GroupBy),
    Chart(Chart),
    Metric(Metric),
    Rank(Rank),
    RankPage(usize),
    CalendarMonth(NaiveDate),
    MainFromQuick,
    Exit,
}

#[derive(Default)]
struct Surface {
    hwnd: HWND,
    request: u64,
    pending: bool,
}

struct DisplayedReport {
    query: Query,
    data: Box<Report>,
}

struct Main {
    surface: Surface,
    range: Range,
    source: Option<String>,
    model: Option<String>,
    group: GroupBy,
    chart: Chart,
    metric: Metric,
    rank: Rank,
    rank_page: usize,
    calendar_month: Option<NaiveDate>,
    report: Option<DisplayedReport>,
    report_error: Option<String>,
    usage_details: usage_details::Details,
}

impl Main {
    fn new() -> Self {
        Self {
            surface: Surface::default(),
            range: Range::Week,
            source: None,
            model: None,
            group: GroupBy::Day,
            chart: Chart::Trend,
            metric: Metric::Tokens,
            rank: Rank::Models,
            rank_page: 0,
            calendar_month: None,
            report: None,
            report_error: None,
            usage_details: usage_details::Details::default(),
        }
    }

    fn query(&self) -> Query {
        let (start, end) = self.range.bounds();
        Query {
            start,
            end,
            source: self.source.clone(),
            model: self.model.clone(),
            group: self.group,
        }
    }

    fn displayed_report(&self) -> Option<&Report> {
        self.report.as_ref().map(|shown| shown.data.as_ref())
    }

    fn ranking_rows(&self) -> &[Breakdown] {
        self.displayed_report()
            .map_or(&[], |report| match self.rank {
                Rank::Models => &report.models,
                Rank::Sources => &report.sources,
            })
    }

    fn ranking_page(&self, with_pager: usize, without_pager: usize) -> (usize, usize, usize) {
        let rows = self.ranking_rows().len();
        let page_size = if rows <= without_pager {
            without_pager
        } else {
            with_pager
        }
        .max(1);
        let pages = rows.div_ceil(page_size);
        (
            self.rank_page.min(pages.saturating_sub(1)),
            pages,
            page_size,
        )
    }

    fn displayed_dates(&self) -> DateBounds {
        self.report.as_ref().map_or_else(
            || self.range.bounds(),
            |shown| (shown.query.start, shown.query.end),
        )
    }

    fn displayed_group(&self) -> GroupBy {
        self.report
            .as_ref()
            .map_or(self.group, |shown| shown.query.group)
    }

    fn apply_report(&mut self, query: Query, data: Box<Report>) {
        let dates_changed = self
            .report
            .as_ref()
            .is_some_and(|shown| (shown.query.start, shown.query.end) != (query.start, query.end));
        if self
            .report
            .as_ref()
            .is_none_or(|shown| shown.query != query)
        {
            self.rank_page = 0;
        }
        if dates_changed {
            self.calendar_month = None;
            self.usage_details.clear_period();
        }
        self.report = Some(DisplayedReport { query, data });
        self.report_error = None;
        self.surface.pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_popup_uses_the_icons_monitor_and_taskbar_edge() {
        let work = RECT {
            left: -1920,
            top: 240,
            right: 0,
            bottom: 1280,
        };
        let bottom = RECT {
            left: -56,
            top: 1280,
            right: -24,
            bottom: 1312,
        };
        let rect = quick_window_rect(bottom, work, (344, 414), 144);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (-540, 647, -24, 1268)
        );

        let top = RECT {
            left: -56,
            top: 208,
            right: -24,
            bottom: 240,
        };
        let rect = quick_window_rect(top, work, (344, 414), 144);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (-540, 252, -24, 873)
        );
    }

    #[test]
    fn displayed_dates_follow_the_report_during_a_range_change() {
        let mut main = Main::new();
        let end = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let week = Query {
            start: end.checked_sub_days(Days::new(6)),
            end: Some(end),
            ..Query::default()
        };
        let month = Query {
            start: end.checked_sub_days(Days::new(29)),
            ..week.clone()
        };
        main.apply_report(week.clone(), Box::default());

        main.range = Range::Month;
        main.surface.pending = true;
        assert_eq!(main.displayed_dates(), (week.start, week.end));
        assert!(main.displayed_report().is_some());

        main.apply_report(month.clone(), Box::default());
        assert_eq!(main.displayed_dates(), (month.start, month.end));
        assert!(!main.surface.pending);
    }
}

struct Quick {
    surface: Surface,
    range: Range,
    metric: Metric,
    report: Option<DisplayedReport>,
}

impl Quick {
    fn displayed_report(&self) -> Option<&Report> {
        self.report.as_ref().map(|shown| shown.data.as_ref())
    }

    fn displayed_dates(&self) -> DateBounds {
        self.report.as_ref().map_or_else(
            || self.range.bounds(),
            |shown| (shown.query.start, shown.query.end),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Main,
    Quick,
}

struct PendingSettings {
    request_id: u64,
    paths: SourcePaths,
    theme: Theme,
}

struct Ui {
    backend: Backend,
    preview_theme: Option<Theme>,
    pending_settings: Option<PendingSettings>,
    owner: HWND,
    icons: AppIcons,
    taskbar_created: u32,
    tray_ready: bool,
    tray_v4: bool,
    tray_click_pending: bool,
    skip_tray_selection: bool,
    quick_blurred_at_tray: Option<Instant>,
    report_cache_timer: Timer,
    sync_details: Option<sync_details::Details>,
    status: String,
    busy: bool,
    error: bool,
    next_request: u64,
    main: Main,
    quick: Quick,
    dashboard: Option<slint_main::Dashboard>,
    quick_panel: Option<slint_main::QuickPanel>,
}

impl Ui {
    fn appearance_theme(&self) -> Theme {
        self.preview_theme
            .or_else(|| self.pending_settings.as_ref().map(|settings| settings.theme))
            .unwrap_or_else(|| self.backend.theme())
    }

    fn is_open(&self, kind: Kind) -> bool {
        match kind {
            Kind::Main => self.dashboard.is_some(),
            Kind::Quick => self.quick_panel.is_some(),
        }
    }

    fn has_open_report_window(&self) -> bool {
        self.is_open(Kind::Main) || self.is_open(Kind::Quick)
    }

    fn schedule_report_cache_release(&self) {
        if !self.has_open_report_window() {
            self.report_cache_timer
                .start(TimerMode::SingleShot, REPORT_CACHE_IDLE_DELAY, || {
                    with_ui(|ui| {
                        if !ui.has_open_report_window() {
                            ui.backend.release_report_cache();
                        }
                    });
                });
        }
    }

    fn surface(&mut self, kind: Kind) -> &mut Surface {
        match kind {
            Kind::Main => &mut self.main.surface,
            Kind::Quick => &mut self.quick.surface,
        }
    }
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|cell| {
        let mut ui = cell.try_borrow_mut().ok()?;
        Some(f(ui.as_mut()?))
    })
}

struct InstanceMutex(HANDLE);

impl Drop for InstanceMutex {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub fn report_error(error: &str) {
    eprintln!("{error}");
    slint_main::show_startup_error(error);
}

pub fn run() -> Result<(), String> {
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let mutex = CreateMutexW(null(), 0, wide("Local\\LiteToken.Desktop.v1").as_ptr());
        let code = GetLastError();
        if mutex.is_null() {
            return Err(format!("无法创建 LiteToken 实例锁（{code}）"));
        }
        let _mutex = InstanceMutex(mutex);
        if code == ERROR_ALREADY_EXISTS {
            for _ in 0..40 {
                let owner = FindWindowW(wide(OWNER).as_ptr(), null());
                if !owner.is_null() {
                    let mut process = 0;
                    GetWindowThreadProcessId(owner, &mut process);
                    AllowSetForegroundWindow(process);
                    if PostMessageW(owner, WM_ACTIVATE_MAIN, 0, 0) != 0 {
                        return Ok(());
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            return Err("LiteToken 正在启动，请稍后再试。".into());
        }

        let backend = Backend::open()?;
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        slint_main::configure()?;
        let instance = GetModuleHandleW(null());
        let mut icons = AppIcons::new(instance);
        let window_icons = icons.window(GetDpiForSystem());
        if !register_class(instance, OWNER, Some(owner_proc), window_icons) {
            return Err("无法注册 LiteToken 窗口。".into());
        }
        UI.with(|cell| {
            *cell.borrow_mut() = Some(Ui {
                backend,
                preview_theme: None,
                pending_settings: None,
                owner: null_mut(),
                icons,
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                tray_ready: false,
                tray_v4: false,
                tray_click_pending: false,
                skip_tray_selection: false,
                quick_blurred_at_tray: None,
                report_cache_timer: Timer::default(),
                sync_details: None,
                status: "正在检查本地数据源…".into(),
                busy: false,
                error: false,
                next_request: 0,
                main: Main::new(),
                quick: Quick {
                    surface: Surface::default(),
                    range: Range::Today,
                    metric: Metric::Tokens,
                    report: None,
                },
                dashboard: None,
                quick_panel: None,
            })
        });
        let owner = CreateWindowExW(
            0,
            wide(OWNER).as_ptr(),
            wide("LiteToken tray").as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if owner.is_null() {
            UI.with(|cell| cell.borrow_mut().take());
            return Err("无法启动 LiteToken 托盘窗口。".into());
        }
        with_ui(|ui| {
            ui.owner = owner;
            let target = owner as usize;
            ui.backend.set_waker(move || {
                PostMessageW(target as HWND, WM_BACKEND, 0, 0);
            });
        });
        register_tray();
        if let Err(error) = show_main(None) {
            quit();
            UI.with(|cell| cell.borrow_mut().take());
            return Err(error);
        }
        PostMessageW(owner, WM_BACKEND, 0, 0);

        let result = slint::run_event_loop_until_quit().map_err(|error| error.to_string());
        quit();
        let _ = UI.with(|cell| cell.borrow_mut().take());
        result
    }
}

unsafe fn register_class(
    instance: HINSTANCE,
    name: &str,
    proc: WNDPROC,
    icons: WindowIcons,
) -> bool {
    let name = wide(name);
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: proc,
        hInstance: instance,
        hIcon: icons.large,
        hIconSm: icons.small,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        lpszClassName: name.as_ptr(),
        ..unsafe { zeroed() }
    };
    unsafe { RegisterClassExW(&class) != 0 }
}

fn set_window_icons(hwnd: HWND) {
    let Some(icons) = with_ui(|ui| ui.icons.window(dpi(hwnd))) else {
        return;
    };
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETICON,
            ICON_SMALL as WPARAM,
            icons.small as LPARAM,
        );
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, icons.large as LPARAM);
    }
}

fn tray_data(owner: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: owner,
        uID: TRAY_ID,
        ..unsafe { zeroed() }
    }
}

fn register_tray() -> bool {
    let dpi = unsafe { GetDpiForSystem() };
    let Some((owner, icon)) = with_ui(|ui| (ui.owner, ui.icons.window(dpi).small)) else {
        return false;
    };
    let mut data = tray_data(owner);
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    data.hIcon = icon;
    data.uCallbackMessage = WM_TRAY;
    let tip = wide("LiteToken · 本地 Token 用量");
    data.szTip[..tip.len()].copy_from_slice(&tip);
    let success = unsafe {
        Shell_NotifyIconW(NIM_ADD, &data) != 0 || Shell_NotifyIconW(NIM_MODIFY, &data) != 0
    };
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    let version4 = success && unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) != 0 };
    with_ui(|ui| {
        ui.tray_ready = success;
        ui.tray_v4 = version4;
    });
    success
}

fn unregister_tray(owner: HWND) {
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &tray_data(owner));
    }
    with_ui(|ui| ui.tray_ready = false);
}

fn tray_anchor(owner: HWND) -> RECT {
    let mut rect: RECT = unsafe { zeroed() };
    let item = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: owner,
        uID: TRAY_ID,
        guidItem: unsafe { zeroed() },
    };
    if unsafe { Shell_NotifyIconGetRect(&item, &mut rect) } < 0 {
        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point);
        }
        rect = RECT {
            left: point.x,
            top: point.y,
            right: point.x + 1,
            bottom: point.y + 1,
        };
    }
    rect
}

unsafe extern "system" fn owner_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => tray_event(hwnd, lp),
        WM_TIMER if wp == TRAY_CLICK_TIMER => {
            if cancel_tray_click(hwnd) {
                show_quick(hwnd);
            }
        }
        WM_ACTIVATE_MAIN => {
            cancel_tray_click(hwnd);
            activate_main(None);
        }
        WM_BACKEND => drain_updates(),
        WM_CLOSE_OVERVIEW => {
            if !with_ui(|ui| ui.tray_ready).unwrap_or(false) && !register_tray() {
                quit();
            } else {
                close_report_window(Kind::Main);
            }
        }
        WM_CLOSE_QUICK => {
            if with_ui(|ui| ui.quick_panel.is_some() && ui.quick.surface.hwnd as usize == wp)
                .unwrap_or(false)
            {
                close_report_window(Kind::Quick);
            }
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            refresh(Kind::Main);
            refresh(Kind::Quick);
        }
        WM_ENDSESSION if wp != 0 => quit(),
        WM_CLOSE => quit(),
        WM_DESTROY => {
            unregister_tray(hwnd);
            with_ui(|ui| ui.backend.set_waker(|| {}));
            let _ = slint::quit_event_loop();
        }
        _ => {
            if with_ui(|ui| ui.taskbar_created == msg).unwrap_or(false) && msg != 0 {
                register_tray();
            } else {
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            }
        }
    }
    0
}

fn tray_event(owner: HWND, lp: LPARAM) {
    let v4 = with_ui(|ui| ui.tray_v4).unwrap_or(false);
    let event = match (v4, lp as u32) {
        (true, message) => message & 0xffff,
        (false, WM_LBUTTONUP) => NIN_SELECT,
        (false, WM_RBUTTONUP) => WM_CONTEXTMENU,
        (false, message) => message,
    };
    match event {
        WM_LBUTTONDOWN => {
            with_ui(|ui| ui.skip_tray_selection = false);
        }
        WM_LBUTTONDBLCLK => {
            cancel_tray_click(owner);
            with_ui(|ui| {
                ui.skip_tray_selection = true;
                ui.quick_blurred_at_tray = None;
            });
            activate_main(None);
        }
        NIN_SELECT => {
            if !with_ui(|ui| std::mem::take(&mut ui.skip_tray_selection)).unwrap_or(false) {
                toggle_quick(owner, true);
            }
        }
        NIN_KEYSELECT | WM_CONTEXTMENU => {
            cancel_tray_click(owner);
            toggle_quick(owner, false);
        }
        _ => {}
    }
}

fn cancel_tray_click(owner: HWND) -> bool {
    let pending = with_ui(|ui| std::mem::take(&mut ui.tray_click_pending)).unwrap_or(false);
    if pending {
        unsafe { KillTimer(owner, TRAY_CLICK_TIMER) };
    }
    pending
}

fn toggle_quick(owner: HWND, wait_for_double_click: bool) {
    let Some((open, blurred)) =
        with_ui(|ui| (ui.is_open(Kind::Quick), ui.quick_blurred_at_tray.take()))
    else {
        return;
    };
    if !open {
        let milliseconds = unsafe { GetDoubleClickTime() };
        let delay = Duration::from_millis(milliseconds as u64);
        if blurred.is_none_or(|instant| instant.elapsed() > delay) {
            if wait_for_double_click
                && unsafe { SetTimer(owner, TRAY_CLICK_TIMER, milliseconds, None) } != 0
            {
                with_ui(|ui| ui.tray_click_pending = true);
            } else {
                show_quick(owner);
            }
        }
    } else {
        close_report_window(Kind::Quick);
    }
}

fn close_quick_on_blur(hwnd: HWND) {
    if let Some(owner) = with_ui(|ui| ui.owner) {
        let anchor = tray_anchor(owner);
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&mut cursor) } != 0
            && cursor.x >= anchor.left
            && cursor.x < anchor.right
            && cursor.y >= anchor.top
            && cursor.y < anchor.bottom
        {
            with_ui(|ui| ui.quick_blurred_at_tray = Some(Instant::now()));
        }
    }
    // Defer destruction until activation messages have unwound.
    unsafe {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
}

fn work_area(monitor: HMONITOR) -> RECT {
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        info.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1024,
            bottom: 768,
        }
    }
}

fn activate_main(selection: Option<(Range, Metric)>) {
    if let Err(error) = show_main(selection) {
        eprintln!("{error}");
    }
}

fn show_main(selection: Option<(Range, Metric)>) -> Result<(), String> {
    with_ui(|ui| ui.report_cache_timer.stop());
    slint_quick::close();
    if slint_dialogs::focus_open() {
        return Ok(());
    }
    let (open, hwnd) = with_ui(|ui| {
        if let Some((range, metric)) = selection {
            ui.main.range = range;
            ui.main.source = None;
            ui.main.model = None;
            ui.main.chart = Chart::Trend;
            ui.main.metric = metric;
            ui.main.group = GroupBy::Day;
            ui.main.calendar_month = None;
            ui.main.usage_details.leave();
        }
        (ui.is_open(Kind::Main), ui.main.surface.hwnd)
    })
    .ok_or_else(|| "无法初始化 LiteToken 主窗口。".to_owned())?;
    if !open {
        if let Err(error) = slint_main::show() {
            with_ui(|ui| ui.schedule_report_cache_release());
            return Err(error);
        }
    } else if !hwnd.is_null() {
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }
    request(Kind::Main);
    with_ui(|ui| ui.backend.sync(false));
    Ok(())
}

fn show_quick(owner: HWND) {
    if slint_dialogs::focus_open() || with_ui(|ui| ui.is_open(Kind::Quick)).unwrap_or(true) {
        return;
    }
    with_ui(|ui| ui.report_cache_timer.stop());
    if let Err(error) = slint_quick::show(owner, tray_anchor(owner)) {
        with_ui(|ui| ui.schedule_report_cache_release());
        eprintln!("{error}");
    }
}

fn quick_window_rect(anchor: RECT, work: RECT, size: (i32, i32), dpi: u32) -> RECT {
    let work_width = (work.right - work.left).max(1);
    let work_height = (work.bottom - work.top).max(1);
    let gap = scale(8, dpi);
    let x_gap = gap.min((work_width - 1) / 2);
    let y_gap = gap.min((work_height - 1) / 2);
    let width = scale(size.0, dpi).min(work_width - 2 * x_gap);
    let height = scale(size.1, dpi).min(work_height - 2 * y_gap);
    let x = (anchor.right - width).clamp(work.left + x_gap, work.left + work_width - width - x_gap);
    let above = anchor.top - y_gap - height;
    let y = if above >= work.top {
        above
    } else {
        anchor.bottom + y_gap
    };
    let y = y.clamp(work.top + y_gap, work.top + work_height - height - y_gap);
    RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    }
}

fn close_report_window(kind: Kind) {
    if !with_ui(|ui| ui.is_open(kind)).unwrap_or(false) {
        return;
    }
    match kind {
        Kind::Main => slint_main::close(),
        Kind::Quick => slint_quick::close(),
    }
    with_ui(|ui| ui.schedule_report_cache_release());
}

fn quit() {
    with_ui(|ui| ui.report_cache_timer.stop());
    slint_quick::close();
    slint_main::close();
    if let Some(owner) = with_ui(|ui| ui.owner) {
        unsafe {
            if IsWindow(owner) != 0 {
                DestroyWindow(owner);
            }
        }
    }
}

fn request(kind: Kind) {
    let requested = with_ui(|ui| {
        if !ui.is_open(kind) {
            return false;
        }
        ui.next_request = ui.next_request.wrapping_add(1);
        let id = ui.next_request;
        let (target, query) = match kind {
            Kind::Main => {
                ui.main.report_error = None;
                ui.main.usage_details.cancel();
                (ReportTarget::Main, ui.main.query())
            }
            Kind::Quick => {
                let (start, end) = ui.quick.range.bounds();
                (
                    ReportTarget::Quick,
                    Query {
                        start,
                        end,
                        source: None,
                        model: None,
                        group: GroupBy::Day,
                    },
                )
            }
        };
        let surface = ui.surface(kind);
        surface.request = id;
        surface.pending = true;
        ui.backend.request_report(target, id, query);
        true
    });
    if requested == Some(true) {
        refresh(kind);
    }
}

fn drain_updates() {
    let Some((
        surfaces,
        request_report,
        details_changed,
        details_refresh,
        usage_reload,
        usage_changed,
    )) = with_ui(|ui| {
        let mut refresh = false;
        let mut main_changed = false;
        let mut quick_changed = false;
        let mut details_changed = false;
        let mut details_refresh = false;
        let mut usage_reload = false;
        let mut usage_changed = false;
        while let Some(update) = ui.backend.try_recv() {
            match update {
                Update::Report {
                    request_id,
                    query,
                    report,
                } => {
                    if ui.is_open(Kind::Main) && ui.main.surface.request == request_id {
                        ui.main.apply_report(query, report);
                        main_changed = true;
                        usage_reload = true;
                    } else if ui.is_open(Kind::Quick) && ui.quick.surface.request == request_id {
                        ui.quick.surface.pending = false;
                        ui.quick.report = Some(DisplayedReport {
                            query,
                            data: report,
                        });
                        quick_changed = true;
                    }
                }
                Update::ReportError {
                    request_id,
                    message,
                } => {
                    if ui.is_open(Kind::Main) && ui.main.surface.request == request_id {
                        ui.main.surface.pending = false;
                        ui.main.report_error = Some(message);
                        main_changed = true;
                    } else if ui.is_open(Kind::Quick) && ui.quick.surface.request == request_id {
                        ui.quick.surface.pending = false;
                        ui.quick.report = None;
                        quick_changed = true;
                    }
                }
                Update::Coverage {
                    request_id,
                    coverage,
                } => {
                    if let Some(details) = ui.sync_details.as_mut()
                        && details.request_id == request_id
                    {
                        details.coverage = coverage.map_or(
                            sync_details::Coverage::Unavailable,
                            sync_details::Coverage::Ready,
                        );
                        details_changed = true;
                    }
                }
                Update::UsagePage { request_id, page } => {
                    if ui.is_open(Kind::Main) {
                        usage_changed |= ui.main.usage_details.apply(request_id, page);
                    }
                }
                Update::Sync { status, busy } => {
                    details_changed |= ui.sync_details.is_some() && (ui.busy != busy || !busy);
                    details_refresh |= ui.sync_details.is_some() && !busy;
                    ui.status = status;
                    ui.busy = busy;
                    ui.error = false;
                    refresh |= !busy;
                    main_changed = true;
                    quick_changed = true;
                }
                Update::CodexReviewPricingChanged => {
                    refresh = true;
                }
                Update::SettingsFinished { request_id, saved } => {
                    if ui.pending_settings.as_ref().is_some_and(|settings| settings.request_id == request_id) {
                        ui.pending_settings = None;
                        if !saved {
                            ui.status = "无法保存设置。".into();
                            ui.error = true;
                            main_changed = true;
                            quick_changed = true;
                        }
                    }
                }
                Update::Error(error) => {
                    ui.status = error;
                    ui.error = true;
                    ui.busy = false;
                    ui.main.surface.pending = false;
                    ui.quick.surface.pending = false;
                    main_changed = true;
                    quick_changed = true;
                }
            }
        }
        (
            [(Kind::Main, main_changed), (Kind::Quick, quick_changed)],
            refresh,
            details_changed,
            details_refresh,
            usage_reload,
            usage_changed,
        )
    })
    else {
        return;
    };
    for (kind, changed) in surfaces {
        if request_report {
            request(kind);
        } else if changed {
            refresh(kind);
        }
    }
    if details_refresh {
        sync_details::request();
    }
    if details_changed {
        slint_main::refresh_sync_details();
    }
    if usage_reload && !request_report {
        usage_details::first_page();
    } else if usage_changed {
        slint_main::refresh_usage_details();
    }
}

fn refresh(kind: Kind) {
    match kind {
        Kind::Main => slint_main::refresh(),
        Kind::Quick => slint_quick::refresh(),
    }
}

fn animations_enabled() -> bool {
    let mut enabled = 0_i32;
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        )
    };
    result != 0 && enabled != 0
}

fn dpi(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 96 } else { dpi }
}

fn dark() -> bool {
    let mut value: u32 = 1;
    let mut length = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize").as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut length,
        )
    };
    status == 0 && value == 0
}

fn high_contrast() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..unsafe { zeroed() }
    };
    let success = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            (&mut contrast as *mut HIGHCONTRASTW).cast(),
            0,
        )
    };
    success != 0 && contrast.dwFlags & HCF_HIGHCONTRASTON != 0
}

fn set_title_theme(hwnd: HWND) {
    let mode = i32::from(dark() && !high_contrast());
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            20,
            (&mode as *const i32).cast(),
            size_of::<i32>() as u32,
        );
    }
}

fn handle_action(kind: Kind, action: Action) {
    match action {
        Action::Settings => slint_dialogs::show_settings(),
        Action::Sync => {
            with_ui(|ui| ui.backend.sync(true));
        }
        Action::SyncDetails => {
            sync_details::open();
            slint_main::refresh_sync_details();
        }
        Action::MainFromQuick => activate_main(with_ui(|ui| (ui.quick.range, ui.quick.metric))),
        Action::Exit => quit(),
        Action::Range(range) => {
            with_ui(|ui| match kind {
                Kind::Main => ui.main.range = range,
                Kind::Quick => ui.quick.range = range,
            });
            request(kind);
        }
        Action::CustomRange => slint_dialogs::show_dates(),
        Action::Source(source) => {
            with_ui(|ui| {
                ui.main.source = source;
                ui.main.model = None;
            });
            request(kind);
        }
        Action::Model(model) => {
            with_ui(|ui| ui.main.model = model);
            request(kind);
        }
        Action::ToggleRankModel(model) => {
            if let Some(next_model) =
                with_ui(|ui| (ui.main.model.as_ref() != Some(&model)).then_some(model))
            {
                handle_action(kind, Action::Model(next_model));
            }
        }
        Action::Group(group) => {
            with_ui(|ui| ui.main.group = group);
            request(kind);
        }
        Action::Chart(chart) => {
            change_main_chart(|main| std::mem::replace(&mut main.chart, chart) != chart);
        }
        Action::Metric(metric) => match kind {
            Kind::Main => {
                change_main_chart(|main| std::mem::replace(&mut main.metric, metric) != metric)
            }
            Kind::Quick => {
                with_ui(|ui| ui.quick.metric = metric);
                refresh(kind);
            }
        },
        Action::Rank(rank) => {
            with_ui(|ui| {
                ui.main.rank = rank;
                ui.main.rank_page = 0;
            });
            refresh(kind);
        }
        Action::RankPage(page) => {
            with_ui(|ui| {
                ui.main.rank_page = page;
            });
            refresh(kind);
        }
        Action::CalendarMonth(month) => {
            with_ui(|ui| {
                ui.main.calendar_month = Some(month);
            });
            refresh(kind);
        }
    }
}

fn change_main_chart(update: impl FnOnce(&mut Main) -> bool) {
    if with_ui(|ui| update(&mut ui.main)) == Some(true) {
        refresh(Kind::Main);
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn scale(value: i32, dpi: u32) -> i32 {
    (i64::from(value) * i64::from(dpi) / 96) as i32
}
