mod dialog;
mod draw;
mod icon;
mod view;

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use chrono::{Days, Local, NaiveDate};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{LibraryLoader::GetModuleHandleW, Registry::*, Threading::CreateMutexW},
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::{SetScrollInfo, WM_MOUSELEAVE},
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        Shell::*,
        WindowsAndMessaging::*,
    },
};

use crate::app::{Backend, Update};
use crate::domain::{GroupBy, Query, Report, Source, app_label};

use draw::{Box2, Canvas, Theme, scale, unscale, wide};
use icon::{AppIcons, WindowIcons};

const OWNER: &str = "LiteToken.Desktop.Owner.v1";
const WINDOW: &str = "LiteToken.Desktop.View.v1";
const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const WM_ACTIVATE_MAIN: u32 = WM_APP + 2;
const WM_BACKEND: u32 = WM_APP + 3;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const TRAY_CLICK_TIMER: usize = 1;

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
    fn bounds(self) -> (Option<NaiveDate>, Option<NaiveDate>) {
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
    Range(Range),
    CustomRange,
    SourceMenu,
    ModelMenu,
    Source(Option<String>),
    Model(Option<String>),
    Group(GroupBy),
    Chart(Chart),
    Metric(Metric),
    Rank(Rank),
    RankPage(usize),
    CalendarMonth(NaiveDate),
    Day(NaiveDate),
    Period(NaiveDate),
    MainFromQuick,
    Exit,
}

struct Hit {
    rect: Box2,
    action: Action,
    tab: bool,
}

#[derive(Default)]
struct Surface {
    hwnd: HWND,
    hits: Vec<Hit>,
    focus: Option<Action>,
    keyboard_focus: bool,
    hover: Option<Action>,
    pointer: Option<(i32, i32)>,
    pressed: Option<Action>,
    tracking: bool,
    request: u64,
    pending: bool,
    scroll: i32,
}

impl Surface {
    fn action_at(&self, (x, y): (i32, i32)) -> Option<&Action> {
        self.hits
            .iter()
            .find(|hit| hit.rect.contains(x, y + self.scroll))
            .map(|hit| &hit.action)
    }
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
    selected_period: Option<NaiveDate>,
    report: Option<Box<Report>>,
    report_error: Option<String>,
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
            selected_period: None,
            report: None,
            report_error: None,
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
}

struct Quick {
    surface: Surface,
    range: Range,
    metric: Metric,
    report: Option<Box<Report>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Main = 1,
    Quick = 2,
}

struct Ui {
    backend: Backend,
    owner: HWND,
    instance: HINSTANCE,
    icons: AppIcons,
    taskbar_created: u32,
    tray_ready: bool,
    tray_v4: bool,
    tray_click_pending: bool,
    skip_tray_selection: bool,
    quick_blurred_at_tray: Option<Instant>,
    dialog: HWND,
    status: String,
    busy: bool,
    error: bool,
    next_request: u64,
    main: Main,
    quick: Quick,
}

impl Ui {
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

pub fn run(backend: Backend) -> Result<(), String> {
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

        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let mut icons = AppIcons::new(instance);
        let window_icons = icons.window(GetDpiForSystem());
        if !register_class(instance, OWNER, Some(owner_proc), window_icons)
            || !register_class(instance, WINDOW, Some(surface_proc), window_icons)
            || !dialog::register(instance, window_icons)
        {
            return Err("无法注册 LiteToken 窗口。".into());
        }
        UI.with(|cell| {
            *cell.borrow_mut() = Some(Ui {
                backend,
                owner: null_mut(),
                instance,
                icons,
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                tray_ready: false,
                tray_v4: false,
                tray_click_pending: false,
                skip_tray_selection: false,
                quick_blurred_at_tray: None,
                dialog: null_mut(),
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
        show_main(None);
        if with_ui(|ui| ui.main.surface.hwnd.is_null()).unwrap_or(true) {
            DestroyWindow(owner);
            UI.with(|cell| cell.borrow_mut().take());
            return Err("无法打开 LiteToken 主窗口。".into());
        }
        PostMessageW(owner, WM_BACKEND, 0, 0);

        let mut msg: MSG = zeroed();
        let result = loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                0 => break Ok(()),
                -1 => break Err(format!("LiteToken 消息循环失败（{}）", GetLastError())),
                _ => {
                    let modal = with_ui(|ui| ui.dialog).unwrap_or(null_mut());
                    if !modal.is_null() && dialog::process_message(modal, &mut msg) {
                        continue;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        };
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
            show_main(None);
        }
        WM_BACKEND => drain_updates(),
        WM_ENDSESSION if wp != 0 => quit(),
        WM_CLOSE => quit(),
        WM_DESTROY => {
            unregister_tray(hwnd);
            with_ui(|ui| ui.backend.set_waker(|| {}));
            unsafe {
                PostQuitMessage(0);
            }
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
            show_main(None);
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
    let Some((quick, blurred)) =
        with_ui(|ui| (ui.quick.surface.hwnd, ui.quick_blurred_at_tray.take()))
    else {
        return;
    };
    if quick.is_null() {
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
        unsafe {
            DestroyWindow(quick);
        }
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

fn popup_menu(hwnd: HWND, x: i32, y: i32, choices: &[(u32, String, bool)]) -> u32 {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        for (id, label, checked) in choices {
            if *id == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            } else {
                let flags = MF_STRING | if *checked { MF_CHECKED } else { MF_UNCHECKED };
                let label = wide(&label.replace('&', "&&"));
                AppendMenuW(menu, flags, *id as usize, label.as_ptr());
            }
        }
        SetForegroundWindow(hwnd);
        let selected = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            x,
            y,
            0,
            hwnd,
            null(),
        );
        DestroyMenu(menu);
        selected as u32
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

fn show_main(selection: Option<(Range, Metric)>) {
    close_quick();
    let Some((dialog, existing, instance)) = with_ui(|ui| {
        if let Some((range, metric)) = selection {
            ui.main.range = range;
            ui.main.source = None;
            ui.main.model = None;
            ui.main.chart = Chart::Trend;
            ui.main.metric = metric;
            ui.main.group = GroupBy::Day;
            ui.main.selected_period = None;
            ui.main.calendar_month = None;
        }
        (ui.dialog, ui.main.surface.hwnd, ui.instance)
    }) else {
        return;
    };
    if !dialog.is_null() {
        unsafe {
            SetForegroundWindow(dialog);
        }
        return;
    }
    if !existing.is_null() {
        unsafe {
            if IsIconic(existing) != 0 {
                ShowWindow(existing, SW_RESTORE);
            }
            SetForegroundWindow(existing);
        }
        request(Kind::Main, selection.is_some());
        with_ui(|ui| ui.backend.sync(false));
        return;
    }

    unsafe {
        let mut cursor = POINT::default();
        GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let work = work_area(monitor);
        let hwnd = CreateWindowExW(
            0,
            wide(WINDOW).as_ptr(),
            wide("LiteToken").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VSCROLL,
            work.left + 10,
            work.top + 10,
            640,
            475,
            null_mut(),
            null_mut(),
            instance,
            Kind::Main as usize as *const c_void,
        );
        if hwnd.is_null() {
            return;
        }
        with_ui(|ui| ui.main.surface.hwnd = hwnd);
        set_title_theme(hwnd);
        let dpi = dpi(hwnd);
        let w = scale(1_112, dpi).min(work.right - work.left - 20);
        let h = scale(800, dpi).min(work.bottom - work.top - 20);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.top + (work.bottom - work.top - h) / 2;
        SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        set_window_icons(hwnd);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        adjust_scroll(hwnd, None);
    }
    request(Kind::Main, true);
    with_ui(|ui| ui.backend.sync(false));
}

fn show_quick(owner: HWND) {
    let Some((existing, instance)) = with_ui(|ui| (ui.dialog, ui.instance)) else {
        return;
    };
    if !existing.is_null() {
        unsafe {
            SetForegroundWindow(existing);
        }
        return;
    }
    let anchor = tray_anchor(owner);
    unsafe {
        let monitor = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
        let work = work_area(monitor);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            wide(WINDOW).as_ptr(),
            wide("LiteToken · 托盘用量").as_ptr(),
            WS_POPUP,
            work.left,
            work.top,
            280,
            240,
            owner,
            null_mut(),
            instance,
            Kind::Quick as usize as *const c_void,
        );
        if hwnd.is_null() {
            return;
        }
        with_ui(|ui| ui.quick.surface.hwnd = hwnd);
        let corner = 3_u32;
        DwmSetWindowAttribute(
            hwnd,
            33,
            (&corner as *const u32).cast(),
            size_of::<u32>() as u32,
        );
        let dpi = dpi(hwnd);
        let gap = scale(8, dpi);
        let w = scale(view::QUICK_WIDTH, dpi).min((work.right - work.left - 2 * gap).max(1));
        let h = scale(view::QUICK_HEIGHT, dpi).min((work.bottom - work.top - 2 * gap).max(1));
        let x = (anchor.right - w)
            .max(work.left + gap)
            .min(work.right - w - gap);
        let preferred = if anchor.top - gap - h >= work.top {
            anchor.top - gap - h
        } else {
            anchor.bottom + gap
        };
        let y = preferred.max(work.top + gap).min(work.bottom - h - gap);
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW);
        SetForegroundWindow(hwnd);
    }
    request(Kind::Quick, true);
    with_ui(|ui| ui.backend.sync(false));
}

fn close_quick() {
    let popup = with_ui(|ui| ui.quick.surface.hwnd).unwrap_or(null_mut());
    if !popup.is_null() {
        unsafe {
            DestroyWindow(popup);
        }
    }
}

fn quit() {
    if let Some((owner, main, quick, dialog)) = with_ui(|ui| {
        (
            ui.owner,
            ui.main.surface.hwnd,
            ui.quick.surface.hwnd,
            ui.dialog,
        )
    }) {
        unsafe {
            for hwnd in [dialog, quick, main, owner] {
                if IsWindow(hwnd) != 0 {
                    DestroyWindow(hwnd);
                }
            }
        }
    }
}

fn request(kind: Kind, clear: bool) {
    let hwnd = with_ui(|ui| {
        if ui.surface(kind).hwnd.is_null() {
            return null_mut();
        }
        ui.next_request = ui.next_request.wrapping_add(1);
        let id = ui.next_request;
        let query = match kind {
            Kind::Main => {
                if clear {
                    ui.main.report = None;
                    ui.main.selected_period = None;
                    ui.main.rank_page = 0;
                }
                ui.main.report_error = None;
                ui.main.query()
            }
            Kind::Quick => {
                if clear {
                    ui.quick.report = None;
                }
                let (start, end) = ui.quick.range.bounds();
                Query {
                    start,
                    end,
                    source: None,
                    model: None,
                    group: GroupBy::Day,
                }
            }
        };
        ui.surface(kind).request = id;
        ui.surface(kind).pending = true;
        ui.backend.request_report(id, query);
        ui.surface(kind).hwnd
    });
    if let Some(hwnd) = hwnd {
        invalidate(hwnd);
    }
}

fn drain_updates() {
    let Some((main, quick, refresh)) = with_ui(|ui| {
        let mut refresh = false;
        while let Some(update) = ui.backend.try_recv() {
            match update {
                Update::Report { request_id, report } => {
                    if !ui.main.surface.hwnd.is_null() && ui.main.surface.request == request_id {
                        ui.main.surface.pending = false;
                        ui.main.report = Some(report);
                        ui.main.report_error = None;
                    } else if !ui.quick.surface.hwnd.is_null()
                        && ui.quick.surface.request == request_id
                    {
                        ui.quick.surface.pending = false;
                        ui.quick.report = Some(report);
                    }
                }
                Update::ReportError {
                    request_id,
                    message,
                } => {
                    if ui.main.surface.request == request_id {
                        ui.main.surface.pending = false;
                        ui.main.report = None;
                        ui.main.report_error = Some(message);
                    } else if ui.quick.surface.request == request_id {
                        ui.quick.surface.pending = false;
                        ui.quick.report = None;
                    }
                }
                Update::Sync { status, busy } => {
                    ui.status = status;
                    ui.busy = busy;
                    ui.error = false;
                    refresh |= !busy;
                }
                Update::Error(error) => {
                    ui.status = error;
                    ui.error = true;
                    ui.busy = false;
                    ui.main.surface.pending = false;
                    ui.quick.surface.pending = false;
                }
            }
        }
        (ui.main.surface.hwnd, ui.quick.surface.hwnd, refresh)
    }) else {
        return;
    };
    for (kind, hwnd) in [(Kind::Main, main), (Kind::Quick, quick)] {
        if !hwnd.is_null() {
            if refresh {
                request(kind, false);
            }
            invalidate(hwnd);
        }
    }
}

fn invalidate(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }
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

unsafe extern "system" fn surface_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let params = unsafe { (*(lp as *const CREATESTRUCTW)).lpCreateParams };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, params as isize);
        }
    }
    let kind = match unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } {
        1 => Kind::Main,
        2 => Kind::Quick,
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    };
    match msg {
        WM_PAINT => paint(hwnd, kind),
        WM_ERASEBKGND => return 1,
        WM_CLOSE => {
            if kind == Kind::Main
                && !with_ui(|ui| ui.tray_ready).unwrap_or(false)
                && !register_tray()
            {
                quit();
            } else {
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
        }
        WM_DESTROY => {
            with_ui(|ui| {
                if ui.surface(kind).hwnd != hwnd {
                    return;
                }
                *ui.surface(kind) = Surface::default();
                match kind {
                    Kind::Main => ui.main.report = None,
                    Kind::Quick => ui.quick.report = None,
                }
            });
        }
        WM_ACTIVATE if kind == Kind::Quick && wp & 0xffff == WA_INACTIVE as usize => {
            close_quick_on_blur(hwnd)
        }
        WM_DPICHANGED => {
            let suggested = unsafe { &*(lp as *const RECT) };
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if kind == Kind::Main {
                set_window_icons(hwnd);
                adjust_scroll(hwnd, None);
            } else {
                with_ui(|ui| {
                    ui.quick.surface.pointer = None;
                    ui.quick.surface.hover = None;
                });
            }
            invalidate(hwnd);
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            set_title_theme(hwnd);
            invalidate(hwnd);
        }
        WM_SIZE => {
            if kind == Kind::Main && wp != SIZE_MINIMIZED as usize {
                adjust_scroll(hwnd, None);
            }
            invalidate(hwnd);
        }
        WM_GETMINMAXINFO if kind == Kind::Main => {
            let info = unsafe { &mut *(lp as *mut MINMAXINFO) };
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let work = work_area(monitor);
            info.ptMinTrackSize.x = scale(676, dpi(hwnd)).min(work.right - work.left);
            info.ptMinTrackSize.y = scale(410, dpi(hwnd)).min(work.bottom - work.top);
        }
        WM_MOUSEMOVE => hover(hwnd, kind, lp),
        WM_MOUSELEAVE => {
            with_ui(|ui| {
                let s = ui.surface(kind);
                s.tracking = false;
                s.hover = None;
                s.pointer = None;
            });
            invalidate(hwnd);
        }
        WM_LBUTTONDOWN => {
            let action = click_at(hwnd, kind, lp);
            with_ui(|ui| {
                let s = ui.surface(kind);
                s.focus = action.clone();
                s.keyboard_focus = false;
                s.pressed = action;
            });
            unsafe {
                SetFocus(hwnd);
                SetCapture(hwnd);
            }
            invalidate(hwnd);
        }
        WM_LBUTTONUP => {
            let hit = click_at(hwnd, kind, lp);
            let pressed = with_ui(|ui| ui.surface(kind).pressed.take()).flatten();
            unsafe {
                ReleaseCapture();
            }
            if let Some(action) = hit.filter(|hit| Some(hit) == pressed.as_ref()) {
                handle_action(hwnd, kind, action);
            }
        }
        WM_CAPTURECHANGED => {
            with_ui(|ui| {
                ui.surface(kind).pressed.take();
            });
        }
        WM_MOUSEWHEEL if kind == Kind::Main => {
            let delta = (wp >> 16) as i16 as i32;
            let current = with_ui(|ui| ui.main.surface.scroll).unwrap_or(0);
            adjust_scroll(hwnd, Some(current - delta * 54 / WHEEL_DELTA as i32));
        }
        WM_VSCROLL if kind == Kind::Main => vertical_scroll(hwnd, (wp & 0xffff) as i32),
        WM_KEYDOWN if key(hwnd, kind, wp as u16) => {}
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    0
}

fn paint(hwnd: HWND, kind: Kind) {
    unsafe {
        let mut paint: PAINTSTRUCT = zeroed();
        let hdc = BeginPaint(hwnd, &mut paint);
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect);
        let dpi = dpi(hwnd);
        let width = unscale(rect.right, dpi);
        if rect.right > 0 && rect.bottom > 0 {
            with_ui(|ui| {
                let theme = Theme::new(dark(), high_contrast());
                let brand_size = scale(view::BRAND_SIZE, dpi);
                let brand = ui.icons.load(brand_size, brand_size);
                let surface = ui.surface(kind);
                let mut canvas = Canvas::new(hdc, rect.right, rect.bottom, dpi, surface.scroll);
                match kind {
                    Kind::Main => {
                        let hits = view::Scene::new(&mut canvas, &theme, &ui.main.surface, brand)
                            .main(&ui.main, width, &ui.status, ui.busy, ui.error);
                        ui.main.surface.hits = hits;
                    }
                    Kind::Quick => {
                        let hits = view::Scene::new(&mut canvas, &theme, &ui.quick.surface, brand)
                            .quick(width, unscale(rect.bottom, dpi), &ui.quick, ui.busy);
                        let surface = &mut ui.quick.surface;
                        surface.hits = hits;
                        surface.hover = surface.pointer.and_then(|p| surface.action_at(p).cloned());
                    }
                }
            });
        }
        EndPaint(hwnd, &paint);
    }
}

fn mouse_point(hwnd: HWND, lp: LPARAM) -> (i32, i32) {
    let dpi = dpi(hwnd);
    (
        unscale(lp as i16 as i32, dpi),
        unscale((lp >> 16) as i16 as i32, dpi),
    )
}

fn click_at(hwnd: HWND, kind: Kind, lp: LPARAM) -> Option<Action> {
    let point = mouse_point(hwnd, lp);
    with_ui(|ui| {
        ui.surface(kind)
            .action_at(point)
            .filter(|action| kind == Kind::Main || !matches!(action, Action::Period(_)))
            .cloned()
    })
    .flatten()
}

fn hover(hwnd: HWND, kind: Kind, lp: LPARAM) {
    let point = mouse_point(hwnd, lp);
    let Some((changed, track)) = with_ui(|ui| {
        let s = ui.surface(kind);
        let action = s.action_at(point).cloned();
        let changed = s.hover != action;
        s.hover = action;
        s.pointer = (kind == Kind::Quick).then_some(point);
        let track = !s.tracking;
        s.tracking = true;
        (changed, track)
    }) else {
        return;
    };
    if track {
        let mut info = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        unsafe {
            TrackMouseEvent(&mut info);
        }
    }
    if changed {
        invalidate(hwnd);
    }
}

fn adjust_scroll(hwnd: HWND, wanted: Option<i32>) {
    let mut rect = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut rect);
    }
    let dpi = dpi(hwnd);
    let height = unscale(rect.bottom, dpi).max(1);
    let content = view::main_height(unscale(rect.right, dpi));
    let limit = (content - height).max(0);
    let Some(position) = with_ui(|ui| {
        let view = &mut ui.main.surface;
        view.scroll = wanted.unwrap_or(view.scroll).clamp(0, limit);
        view.hover = None;
        view.scroll
    }) else {
        return;
    };
    let info = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_ALL | SIF_DISABLENOSCROLL,
        nMin: 0,
        nMax: content - 1,
        nPage: height as u32,
        nPos: position,
        nTrackPos: 0,
    };
    unsafe {
        SetScrollInfo(hwnd, SB_VERT, &info, 1);
    }
    invalidate(hwnd);
}

fn vertical_scroll(hwnd: HWND, cmd: i32) {
    let mut info = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_ALL,
        ..unsafe { zeroed() }
    };
    unsafe {
        GetScrollInfo(hwnd, SB_VERT, &mut info);
    }
    let position = match cmd {
        SB_LINEUP => info.nPos - 36,
        SB_LINEDOWN => info.nPos + 36,
        SB_PAGEUP => info.nPos - info.nPage as i32,
        SB_PAGEDOWN => info.nPos + info.nPage as i32,
        SB_TOP => 0,
        SB_BOTTOM => info.nMax,
        SB_THUMBTRACK | SB_THUMBPOSITION => info.nTrackPos,
        _ => return,
    };
    adjust_scroll(hwnd, Some(position));
}

fn move_focus(hwnd: HWND, kind: Kind, key: u16) {
    let reverse = unsafe { GetKeyState(i32::from(VK_SHIFT)) < 0 };
    let hit = with_ui(|ui| {
        let view = ui.surface(kind);
        let candidates: Vec<&Hit> = match view.focus {
            Some(Action::Day(_)) if key != VK_TAB => view
                .hits
                .iter()
                .filter(|hit| matches!(hit.action, Action::Day(_)))
                .collect(),
            Some(Action::Period(_)) if key != VK_TAB => view
                .hits
                .iter()
                .filter(|hit| matches!(hit.action, Action::Period(_)))
                .collect(),
            _ => view.hits.iter().filter(|hit| hit.tab).collect(),
        };
        if candidates.is_empty() {
            return None;
        }
        let mut current = candidates
            .iter()
            .position(|hit| Some(&hit.action) == view.focus.as_ref());
        if current.is_none() && key == VK_TAB {
            current = match view.focus {
                Some(Action::Day(_)) => candidates
                    .iter()
                    .position(|hit| matches!(hit.action, Action::Day(_))),
                Some(Action::Period(_)) => candidates
                    .iter()
                    .position(|hit| matches!(hit.action, Action::Period(_))),
                _ => None,
            };
        }
        let is_calendar = matches!(view.focus, Some(Action::Day(_)));
        let delta = match key {
            VK_TAB if reverse => -1,
            VK_LEFT => -1,
            VK_UP if is_calendar => -7,
            VK_UP => -1,
            VK_DOWN if is_calendar => 7,
            _ => 1,
        };
        let index = current
            .map(|i| (i as i32 + delta).rem_euclid(candidates.len() as i32) as usize)
            .unwrap_or(if delta < 0 { candidates.len() - 1 } else { 0 });
        let hit = candidates[index];
        view.focus = Some(hit.action.clone());
        view.keyboard_focus = true;
        view.hover = None;
        view.pointer = None;
        Some((hit.rect, view.scroll))
    })
    .flatten();
    if let Some((hit, scroll)) = hit {
        if kind == Kind::Main {
            let mut rect = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rect);
            }
            let height = unscale(rect.bottom, dpi(hwnd));
            if hit.y < scroll {
                adjust_scroll(hwnd, Some(hit.y - 10));
            } else if hit.y + hit.h > scroll + height {
                adjust_scroll(hwnd, Some(hit.y + hit.h + 10 - height));
            }
        }
        invalidate(hwnd);
    }
}

fn key(hwnd: HWND, kind: Kind, key: u16) -> bool {
    let ctrl = unsafe { GetKeyState(i32::from(VK_CONTROL)) < 0 };
    match key {
        VK_ESCAPE if kind == Kind::Quick => close_quick(),
        VK_TAB | VK_LEFT | VK_UP | VK_RIGHT | VK_DOWN => move_focus(hwnd, kind, key),
        VK_RETURN | VK_SPACE => {
            let action = with_ui(|ui| {
                let surface = ui.surface(kind);
                surface.keyboard_focus = true;
                surface.focus.clone()
            })
            .flatten();
            if let Some(action) = action {
                handle_action(hwnd, kind, action);
                invalidate(hwnd);
            } else {
                move_focus(hwnd, kind, VK_TAB);
            }
        }
        VK_PRIOR | VK_NEXT | VK_HOME | VK_END if kind == Kind::Main => vertical_scroll(
            hwnd,
            match key {
                VK_PRIOR => SB_PAGEUP,
                VK_NEXT => SB_PAGEDOWN,
                VK_HOME => SB_TOP,
                _ => SB_BOTTOM,
            },
        ),
        0x52 if ctrl && kind == Kind::Main => handle_action(hwnd, kind, Action::Sync),
        VK_OEM_COMMA if ctrl && kind == Kind::Main => handle_action(hwnd, kind, Action::Settings),
        _ => return false,
    }
    true
}

fn menu_position(hwnd: HWND, action: &Action) -> POINT {
    let rect = with_ui(|ui| {
        let s = &ui.main.surface;
        s.hits
            .iter()
            .find(|hit| &hit.action == action)
            .map(|hit| (hit.rect, s.scroll))
    })
    .flatten();
    let mut point = POINT::default();
    if let Some((rect, scroll)) = rect {
        point.x = scale(rect.x, dpi(hwnd));
        point.y = scale(rect.y + rect.h - scroll, dpi(hwnd));
        unsafe {
            ClientToScreen(hwnd, &mut point);
        }
    } else {
        unsafe {
            GetCursorPos(&mut point);
        }
    }
    point
}

fn handle_action(hwnd: HWND, kind: Kind, action: Action) {
    match action {
        Action::Settings => dialog::show(hwnd, dialog::Kind::Settings),
        Action::Sync => {
            with_ui(|ui| ui.backend.sync(true));
        }
        Action::MainFromQuick => show_main(with_ui(|ui| (ui.quick.range, ui.quick.metric))),
        Action::Exit => quit(),
        Action::Range(range) => {
            with_ui(|ui| match kind {
                Kind::Main => {
                    ui.main.range = range;
                    ui.main.calendar_month = None;
                }
                Kind::Quick => ui.quick.range = range,
            });
            request(kind, true);
        }
        Action::CustomRange => dialog::show(hwnd, dialog::Kind::Dates),
        Action::SourceMenu => {
            let (current, sources) = with_ui(|ui| {
                (
                    ui.main.source.clone(),
                    ui.main
                        .report
                        .as_ref()
                        .map(|r| r.source_names.clone())
                        .unwrap_or_else(|| {
                            Source::ALL
                                .iter()
                                .map(|source| source.id().to_owned())
                                .collect()
                        }),
                )
            })
            .unwrap_or_default();
            let point = menu_position(hwnd, &Action::SourceMenu);
            let choices = std::iter::once(None)
                .chain(sources.into_iter().map(Some))
                .collect::<Vec<_>>();
            let entries = choices
                .iter()
                .enumerate()
                .map(|(i, source)| {
                    (
                        (i + 1) as u32,
                        source.as_deref().map_or("全部工具", app_label).into(),
                        *source == current,
                    )
                })
                .collect::<Vec<_>>();
            if let Some(choice) =
                choices.get(popup_menu(hwnd, point.x, point.y, &entries).wrapping_sub(1) as usize)
            {
                handle_action(hwnd, kind, Action::Source(choice.clone()));
            }
        }
        Action::ModelMenu => {
            let (current, models) = with_ui(|ui| {
                (
                    ui.main.model.clone(),
                    ui.main
                        .report
                        .as_ref()
                        .map(|r| r.model_names.clone())
                        .unwrap_or_default(),
                )
            })
            .unwrap_or_default();
            let choices = std::iter::once(None)
                .chain(models.into_iter().map(Some))
                .collect::<Vec<_>>();
            let entries = choices
                .iter()
                .enumerate()
                .map(|(i, model)| {
                    (
                        (i + 1) as u32,
                        model
                            .as_deref()
                            .map(view::model_name)
                            .unwrap_or("全部模型")
                            .into(),
                        *model == current,
                    )
                })
                .collect::<Vec<_>>();
            let point = menu_position(hwnd, &Action::ModelMenu);
            if let Some(choice) =
                choices.get(popup_menu(hwnd, point.x, point.y, &entries).wrapping_sub(1) as usize)
            {
                handle_action(hwnd, kind, Action::Model(choice.clone()));
            }
        }
        Action::Source(source) => {
            with_ui(|ui| {
                ui.main.source = source;
                ui.main.model = None;
            });
            request(kind, true);
        }
        Action::Model(model) => {
            with_ui(|ui| ui.main.model = model);
            request(kind, true);
        }
        Action::Group(group) => {
            with_ui(|ui| ui.main.group = group);
            request(kind, true);
        }
        Action::Chart(chart) => {
            with_ui(|ui| ui.main.chart = chart);
            invalidate(hwnd);
        }
        Action::Metric(metric) => {
            with_ui(|ui| match kind {
                Kind::Main => ui.main.metric = metric,
                Kind::Quick => ui.quick.metric = metric,
            });
            invalidate(hwnd);
        }
        Action::Rank(rank) => {
            with_ui(|ui| {
                ui.main.rank = rank;
                ui.main.rank_page = 0;
            });
            invalidate(hwnd);
        }
        Action::RankPage(page) => {
            with_ui(|ui| {
                ui.main.rank_page = page;
                ui.main.surface.focus = Some(Action::Rank(ui.main.rank));
            });
            invalidate(hwnd);
        }
        Action::CalendarMonth(month) => {
            with_ui(|ui| {
                ui.main.calendar_month = Some(month);
                ui.main.surface.focus = Some(Action::Chart(Chart::Calendar));
            });
            invalidate(hwnd);
        }
        Action::Day(date) => {
            with_ui(|ui| {
                ui.main.chart = Chart::Trend;
                ui.main.group = GroupBy::Day;
                ui.main.surface.focus = Some(Action::CustomRange);
            });
            handle_action(hwnd, kind, Action::Range(Range::Dates(date, date)));
        }
        Action::Period(date) => {
            with_ui(|ui| ui.main.selected_period = Some(date));
            invalidate(hwnd);
        }
    }
}
