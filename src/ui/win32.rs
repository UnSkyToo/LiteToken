use litetoken::i18n::t;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{
            DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR,
            DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
        },
        Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
    },
    System::{
        LibraryLoader::GetModuleHandleW,
        ProcessStatus::K32EmptyWorkingSet,
        Registry::*,
        Threading::{CreateMutexW, GetCurrentProcess},
    },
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

use super::{
    Backend, Kind, UI, Ui, activate_main, close_report_window, drain_updates,
    icon::{AppIcons, WindowIcons},
    refresh, show_main, show_quick, slint_main, slint_quick, with_ui,
};

const OWNER: &str = "LiteToken.Desktop.Owner.v1";
const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const WM_ACTIVATE_MAIN: u32 = WM_APP + 2;
const WM_BACKEND: u32 = WM_APP + 3;
pub(super) const WM_CLOSE_OVERVIEW: u32 = WM_APP + 4;
pub(super) const WM_CLOSE_QUICK: u32 = WM_APP + 5;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const TRAY_CLICK_TIMER: usize = 1;

struct InstanceMutex(HANDLE);

impl Drop for InstanceMutex {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub fn run() -> Result<(), String> {
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let mutex = CreateMutexW(null(), 0, wide("Local\\LiteToken.Desktop.v1").as_ptr());
        let code = GetLastError();
        if mutex.is_null() {
            return Err(t::mutex_error(code));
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
            return Err(t::starting().into());
        }

        let backend = Backend::open()?.with_desktop_reports();
        // Only the process holding the desktop mutex can start a trial.
        #[cfg(feature = "diagnostics")]
        let _diagnostics = litetoken::diagnostics::start(backend.data_directory());
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        slint_main::configure()?;
        let instance = GetModuleHandleW(null());
        let mut icons = AppIcons::new(instance);
        let window_icons = icons.for_dpi(GetDpiForSystem());
        if !register_class(instance, OWNER, Some(owner_proc), window_icons) {
            return Err(t::register_error().into());
        }
        UI.with(|cell| {
            *cell.borrow_mut() = Some(Ui::new(
                backend,
                icons,
                RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            ))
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
            return Err(t::tray_error().into());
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
        // The import can stop after its last committed batch. Settings have
        // a separate writer and must acknowledge pending saves before exit.
        if let Some(ui) = UI.with(|cell| cell.borrow_mut().take()) {
            ui.backend.flush_preferences()?;
        }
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

pub(super) fn set_window_icons(hwnd: HWND) {
    let Some(icons) = with_ui(|ui| ui.icons.for_dpi(dpi(hwnd))) else {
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

pub(super) fn register_tray() -> bool {
    let dpi = unsafe { GetDpiForSystem() };
    let Some((owner, icon)) = with_ui(|ui| (ui.owner, ui.icons.for_dpi(dpi).small)) else {
        return false;
    };
    let mut data = tray_data(owner);
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    data.hIcon = icon;
    data.uCallbackMessage = WM_TRAY;
    let tip = wide(t::tray_tip());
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

pub(super) fn tray_anchor(owner: HWND) -> RECT {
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

pub(super) fn close_quick_on_blur(hwnd: HWND) {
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

pub(super) fn work_area(monitor: HMONITOR) -> RECT {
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

pub(super) fn quick_window_rect(anchor: RECT, work: RECT, size: (i32, i32), dpi: u32) -> RECT {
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

/// Once per transition to tray-only idle, allow Windows to reclaim cold
/// image, font and database pages. Reopening may fault them back in.
/// This does not free live allocations or change the process quota.
pub(super) fn release_idle_pages() {
    // SAFETY: the pseudo-handle is for this process only and is not owned.
    unsafe {
        K32EmptyWorkingSet(GetCurrentProcess());
    }
}

pub(super) fn quit() {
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

pub(super) fn animations_enabled() -> bool {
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

pub(super) fn dpi(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 96 } else { dpi }
}

pub(super) fn dark() -> bool {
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

pub(super) fn high_contrast() -> bool {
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

pub(super) fn set_title_theme(hwnd: HWND, dark: bool, colors: Option<(COLORREF, COLORREF)>) {
    // Preserve native hit testing, snapping and system colors in high contrast.
    let (canvas, ink) = colors.unwrap_or((DWMWA_COLOR_DEFAULT, DWMWA_COLOR_DEFAULT));
    for (attribute, value) in [
        (
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            u32::from(dark && colors.is_some()),
        ),
        (DWMWA_CAPTION_COLOR, canvas),
        (DWMWA_TEXT_COLOR, ink),
    ] {
        // Unsupported attributes fall back to the system title bar.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute as u32,
                (&value as *const u32).cast(),
                size_of::<u32>() as u32,
            );
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

pub(super) fn scale(value: i32, dpi: u32) -> i32 {
    (i64::from(value) * i64::from(dpi) / 96) as i32
}

pub(super) fn restore_main(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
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
        let rect = quick_window_rect(bottom, work, slint_quick::POPUP_SIZE, 144);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (-540, 614, -24, 1268)
        );

        let top = RECT {
            left: -56,
            top: 208,
            right: -24,
            bottom: 240,
        };
        let rect = quick_window_rect(top, work, slint_quick::POPUP_SIZE, 144);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (-540, 252, -24, 906)
        );
    }
}
