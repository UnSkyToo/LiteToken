use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use chrono::{Datelike, NaiveDate};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        Controls::*, HiDpi::AdjustWindowRectExForDpi, Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};

use crate::domain::SourcePaths;

use super::icon::WindowIcons;
use super::{
    Action, Range, dark, dpi,
    draw::{Theme, scale, wide},
    handle_action, high_contrast, invalidate, register_class, set_title_theme, set_window_icons,
    today, with_ui, work_area,
};

const CLASS: &str = "LiteToken.Desktop.Dialog.v1";
const SAVE: i32 = 101;
const CANCEL: i32 = 102;
const RESET: i32 = 103;
const FIRST: i32 = 110;
const SECOND: i32 = 111;
const NOTE: i32 = 112;
const LABEL1: i32 = 113;
const LABEL2: i32 = 114;
const OPENCODE: i32 = 115;
const GEMINI: i32 = 116;
const ANTIGRAVITY: i32 = 117;
const OPENCODE_LABEL: i32 = 118;
const GEMINI_LABEL: i32 = 119;
const ANTIGRAVITY_LABEL: i32 = 120;
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Settings,
    Dates,
}

struct State {
    owner: HWND,
    kind: Kind,
    font: HFONT,
    background: HBRUSH,
    field: HBRUSH,
    theme: Theme,
    invalid: bool,
}

impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
            DeleteObject(self.background);
            DeleteObject(self.field);
        }
    }
}

pub(super) unsafe fn register(instance: HINSTANCE, icons: WindowIcons) -> bool {
    unsafe { register_class(instance, CLASS, Some(proc), icons) }
}

pub(super) fn show(owner: HWND, kind: Kind) {
    let Some((existing, instance, paths, range)) =
        with_ui(|ui| (ui.dialog, ui.instance, ui.backend.paths(), ui.main.range))
    else {
        return;
    };
    if !existing.is_null() {
        unsafe {
            SetForegroundWindow(existing);
        }
        return;
    }
    unsafe {
        if kind == Kind::Dates {
            let init = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_DATE_CLASSES,
            };
            if InitCommonControlsEx(&init) == 0 {
                return;
            }
        }
        let mut origin = RECT::default();
        GetWindowRect(owner, &mut origin);
        let title = wide(match kind {
            Kind::Settings => "数据源设置",
            Kind::Dates => "自选日期",
        });
        let hwnd = CreateWindowExW(
            EX_STYLE,
            wide(CLASS).as_ptr(),
            title.as_ptr(),
            STYLE,
            origin.left + 30,
            origin.top + 30,
            420,
            260,
            owner,
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let theme = Theme::new(dark(), high_contrast());
        let state = Box::new(State {
            owner,
            kind,
            font: null_mut(),
            background: CreateSolidBrush(theme.bg),
            field: CreateSolidBrush(theme.surface),
            theme,
            invalid: false,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        with_ui(|ui| ui.dialog = hwnd);
        set_window_icons(hwnd);
        set_title_theme(hwnd);

        let (focus, save) = match kind {
            Kind::Settings => (settings_controls(hwnd, instance, &paths), "保存"),
            Kind::Dates => (date_controls(hwnd, instance, range), "应用"),
        };
        add_button(hwnd, instance, "取消", CANCEL, false);
        add_button(hwnd, instance, save, SAVE, true);
        if focus.is_null() {
            DestroyWindow(hwnd);
            return;
        }

        let dpi = dpi(hwnd);
        let (w, h) = dimensions(kind);
        let mut size = RECT {
            left: 0,
            top: 0,
            right: scale(w, dpi),
            bottom: scale(h, dpi),
        };
        AdjustWindowRectExForDpi(&mut size, STYLE, 0, EX_STYLE, dpi);
        let width = size.right - size.left;
        let height = size.bottom - size.top;
        let work = work_area(MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST));
        let x = ((origin.left + origin.right - width) / 2)
            .clamp(work.left, (work.right - width).max(work.left));
        let y = ((origin.top + origin.bottom - height) / 2)
            .clamp(work.top, (work.bottom - height).max(work.top));
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        arrange(hwnd, kind, dpi);
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(focus);
    }
}

unsafe fn settings_controls(hwnd: HWND, instance: HINSTANCE, paths: &SourcePaths) -> HWND {
    unsafe {
        let inputs = [
            (LABEL1, "Claude Code 日志目录", FIRST, &paths.claude),
            (LABEL2, "Codex CLI 日志目录", SECOND, &paths.codex),
            (
                OPENCODE_LABEL,
                "OpenCode 数据库或目录",
                OPENCODE,
                &paths.opencode,
            ),
            (GEMINI_LABEL, "Gemini CLI 会话目录", GEMINI, &paths.gemini),
            (
                ANTIGRAVITY_LABEL,
                "Antigravity 会话目录",
                ANTIGRAVITY,
                &paths.antigravity,
            ),
        ]
        .map(|(label, caption, id, value)| {
            add(hwnd, instance, "STATIC", caption, label, 0, 0);
            let input = add(
                hwnd,
                instance,
                "EDIT",
                value,
                id,
                ES_AUTOHSCROLL as u32 | WS_TABSTOP | WS_BORDER,
                0,
            );
            SendMessageW(input, EM_LIMITTEXT, 32_766, 0);
            SendMessageW(
                input,
                EM_SETCUEBANNER,
                0,
                wide("自动查找").as_ptr() as isize,
            );
            input
        });
        add(
            hwnd,
            instance,
            "STATIC",
            "留空时自动查找。保存后将检查增量用量。",
            NOTE,
            0,
            0,
        );
        add_button(hwnd, instance, "恢复自动查找", RESET, false);
        first_input(&inputs)
    }
}

unsafe fn date_controls(hwnd: HWND, instance: HINSTANCE, range: Range) -> HWND {
    let (start, end) = range.bounds();
    let format = wide("yyyy-MM-dd");
    unsafe {
        let inputs = [
            (LABEL1, "开始日期", FIRST, start),
            (LABEL2, "结束日期", SECOND, end),
        ]
        .map(|(label, caption, id, date)| {
            add(hwnd, instance, "STATIC", caption, label, 0, 0);
            let input = add(
                hwnd,
                instance,
                "SysDateTimePick32",
                "",
                id,
                WS_TABSTOP | DTS_SHORTDATEFORMAT,
                0,
            );
            SendMessageW(input, DTM_SETFORMATW, 0, format.as_ptr() as isize);
            let date = date.unwrap_or_else(today);
            let time = SYSTEMTIME {
                wYear: date.year() as u16,
                wMonth: date.month() as u16,
                wDay: date.day() as u16,
                ..zeroed()
            };
            SendMessageW(
                input,
                DTM_SETSYSTEMTIME,
                GDT_VALID as usize,
                (&time as *const SYSTEMTIME) as isize,
            );
            input
        });
        add(
            hwnd,
            instance,
            "STATIC",
            "日期按系统时区计算，包含起止两天。",
            NOTE,
            0,
            0,
        );
        first_input(&inputs)
    }
}

fn first_input(inputs: &[HWND]) -> HWND {
    inputs
        .first()
        .copied()
        .filter(|_| inputs.iter().all(|input| !input.is_null()))
        .unwrap_or(null_mut())
}

unsafe fn add_button(
    hwnd: HWND,
    instance: HINSTANCE,
    caption: &str,
    id: i32,
    default: bool,
) -> HWND {
    let style = if default {
        BS_DEFPUSHBUTTON
    } else {
        BS_PUSHBUTTON
    };
    unsafe {
        add(
            hwnd,
            instance,
            "BUTTON",
            caption,
            id,
            WS_TABSTOP | style as u32,
            0,
        )
    }
}

unsafe fn add(
    hwnd: HWND,
    instance: HINSTANCE,
    class: &str,
    text: &str,
    id: i32,
    style: u32,
    extended: u32,
) -> HWND {
    unsafe {
        CreateWindowExW(
            extended,
            wide(class).as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            0,
            0,
            hwnd,
            id as usize as HMENU,
            instance,
            null(),
        )
    }
}

fn dimensions(kind: Kind) -> (i32, i32) {
    match kind {
        Kind::Settings => (496, 433),
        Kind::Dates => (400, 148),
    }
}

unsafe fn arrange(hwnd: HWND, kind: Kind, dpi: u32) {
    let controls: &[(i32, i32, i32, i32, i32)] = match kind {
        Kind::Settings => &[
            (LABEL1, 20, 18, 450, 22),
            (FIRST, 20, 42, 456, 28),
            (LABEL2, 20, 82, 450, 22),
            (SECOND, 20, 106, 456, 28),
            (OPENCODE_LABEL, 20, 146, 450, 22),
            (OPENCODE, 20, 170, 456, 28),
            (GEMINI_LABEL, 20, 210, 450, 22),
            (GEMINI, 20, 234, 456, 28),
            (ANTIGRAVITY_LABEL, 20, 274, 450, 22),
            (ANTIGRAVITY, 20, 298, 456, 28),
            (NOTE, 20, 342, 456, 27),
            (RESET, 20, 383, 124, 31),
            (CANCEL, 303, 383, 81, 31),
            (SAVE, 395, 383, 81, 31),
        ],
        Kind::Dates => &[
            (LABEL1, 20, 13, 163, 20),
            (LABEL2, 207, 13, 163, 20),
            (FIRST, 20, 35, 163, 29),
            (SECOND, 207, 35, 173, 29),
            (NOTE, 20, 73, 360, 23),
            (CANCEL, 201, 105, 83, 28),
            (SAVE, 296, 105, 84, 28),
        ],
    };
    unsafe {
        let font = CreateFontW(
            -scale(15, dpi),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            wide("Segoe UI").as_ptr(),
        );
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        let old_font = if let Some(state) = state.as_mut() {
            std::mem::replace(&mut state.font, font)
        } else {
            null_mut()
        };
        for (id, x, y, w, h) in controls {
            let control = GetDlgItem(hwnd, *id);
            MoveWindow(
                control,
                scale(*x, dpi),
                scale(*y, dpi),
                scale(*w, dpi),
                scale(*h, dpi),
                1,
            );
            SendMessageW(control, WM_SETFONT, font as usize, 1);
        }
        if !old_font.is_null() {
            DeleteObject(old_font);
        }
    }
}

pub(super) fn process_message(hwnd: HWND, msg: &mut MSG) -> bool {
    unsafe {
        if msg.message == WM_KEYDOWN && (msg.hwnd == hwnd || IsChild(hwnd, msg.hwnd) != 0) {
            let command = match msg.wParam as u16 {
                VK_ESCAPE => Some(CANCEL),
                VK_RETURN => match GetDlgCtrlID(msg.hwnd) {
                    id @ (CANCEL | RESET | SAVE) => Some(id),
                    _ if GetDlgItem(hwnd, SAVE).is_null() => Some(CANCEL),
                    _ => Some(SAVE),
                },
                _ => None,
            };
            if let Some(command) = command {
                SendMessageW(hwnd, WM_COMMAND, command as usize, 0);
                return true;
            }
        }
        IsDialogMessageW(hwnd, msg) != 0
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State };
    if raw.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    match msg {
        WM_CLOSE => unsafe {
            DestroyWindow(hwnd);
        },
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let state = Box::from_raw(raw);
            with_ui(|ui| ui.dialog = null_mut());
            if IsWindow(state.owner) != 0 {
                EnableWindow(state.owner, 1);
                SetForegroundWindow(state.owner);
                SetFocus(state.owner);
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        },
        WM_ERASEBKGND => unsafe {
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect);
            FillRect(wp as HDC, &rect, (*raw).background);
            return 1;
        },
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => unsafe {
            let state = &*raw;
            let note = GetDlgCtrlID(lp as HWND) == NOTE;
            let fg = if note {
                if state.invalid {
                    state.theme.danger
                } else {
                    state.theme.muted
                }
            } else {
                state.theme.text
            };
            let edit = msg == WM_CTLCOLOREDIT;
            SetTextColor(wp as HDC, fg);
            SetBkColor(
                wp as HDC,
                if edit {
                    state.theme.surface
                } else {
                    state.theme.bg
                },
            );
            return if edit { state.field } else { state.background } as isize;
        },
        WM_DPICHANGED => unsafe {
            let r = &*(lp as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            set_window_icons(hwnd);
            arrange(hwnd, (*raw).kind, dpi(hwnd));
            invalidate(hwnd);
        },
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => unsafe {
            let theme = Theme::new(dark(), high_contrast());
            let state = &mut *raw;
            DeleteObject(state.background);
            DeleteObject(state.field);
            state.background = CreateSolidBrush(theme.bg);
            state.field = CreateSolidBrush(theme.surface);
            state.theme = theme;
            set_title_theme(hwnd);
            InvalidateRect(hwnd, null(), 1);
        },
        WM_COMMAND => match (wp & 0xffff) as i32 {
            CANCEL => unsafe {
                DestroyWindow(hwnd);
            },
            RESET => unsafe {
                let empty = [0_u16];
                for input in [FIRST, SECOND, OPENCODE, GEMINI, ANTIGRAVITY] {
                    SetWindowTextW(GetDlgItem(hwnd, input), empty.as_ptr());
                }
                SetFocus(GetDlgItem(hwnd, FIRST));
            },
            SAVE => unsafe {
                save(hwnd, (*raw).kind, raw);
            },
            _ => {}
        },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    0
}

unsafe fn save(hwnd: HWND, kind: Kind, state: *mut State) {
    unsafe {
        if kind == Kind::Settings {
            let paths = SourcePaths {
                claude: text(GetDlgItem(hwnd, FIRST)),
                codex: text(GetDlgItem(hwnd, SECOND)),
                opencode: text(GetDlgItem(hwnd, OPENCODE)),
                gemini: text(GetDlgItem(hwnd, GEMINI)),
                antigravity: text(GetDlgItem(hwnd, ANTIGRAVITY)),
            };
            with_ui(|ui| ui.backend.set_paths(paths));
            DestroyWindow(hwnd);
            return;
        }
        let start = selected_date(GetDlgItem(hwnd, FIRST));
        let end = selected_date(GetDlgItem(hwnd, SECOND));
        if let (Some(start), Some(end)) = (start, end)
            && end >= start
        {
            let parent = (*state).owner;
            DestroyWindow(hwnd);
            handle_action(
                parent,
                super::Kind::Main,
                Action::Range(Range::Dates(start, end)),
            );
            return;
        }
        (*state).invalid = true;
        SetWindowTextW(
            GetDlgItem(hwnd, NOTE),
            wide("请选择有效的日期，截止日期须晚于或等于开始日期。").as_ptr(),
        );
        SetFocus(GetDlgItem(hwnd, SECOND));
    }
}

unsafe fn text(hwnd: HWND) -> String {
    unsafe {
        let mut units = vec![0_u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
        let length = GetWindowTextW(hwnd, units.as_mut_ptr(), units.len() as i32);
        String::from_utf16_lossy(&units[..length.max(0) as usize])
    }
}

unsafe fn selected_date(hwnd: HWND) -> Option<NaiveDate> {
    let mut date: SYSTEMTIME = unsafe { zeroed() };
    let result = unsafe {
        SendMessageW(
            hwnd,
            DTM_GETSYSTEMTIME,
            0,
            (&mut date as *mut SYSTEMTIME) as isize,
        )
    };
    if result == GDT_VALID as isize {
        NaiveDate::from_ymd_opt(date.wYear.into(), date.wMonth.into(), date.wDay.into())
    } else {
        None
    }
}
