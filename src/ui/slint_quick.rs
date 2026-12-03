use std::cell::Cell;
use std::mem::size_of_val;
use std::time::Duration;

use litetoken::store::daily_buckets;
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::{
        dpi::{PhysicalPosition, PhysicalSize},
        event::{ElementState, WindowEvent},
        keyboard::{Key, NamedKey},
        platform::windows::WindowAttributesExtWindows,
        window::WindowAttributes,
    },
};
use slint::{CloseRequestResponse, ComponentHandle};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::{Dwm::*, Gdi::*},
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

use crate::{domain::Period, pricing::usd};

use super::slint_main::{Appearance, QuickBar, QuickData, QuickPanel, list, native_handle};
use super::view::{TrendBar, empty_trend, format_count, price_note, short_date, token_count};
use super::{
    Action, DateBounds, Kind, Metric, Range, Surface, Ui, WM_CLOSE_QUICK, animations_enabled,
    close_quick_on_blur, dpi, draw::scale, handle_action, high_contrast, quick_window_rect,
    request, show_classic_quick, with_ui, work_area,
};

const POPUP_SIZE: (i32, i32) = (344, 414);
const MAX_BARS: usize = 32;
const RANGES: [Range; 4] = [Range::Today, Range::Week, Range::Month, Range::All];

#[derive(Clone, Copy)]
struct Placement {
    owner: HWND,
    rect: RECT,
}

thread_local! {
    // Slint calls the Winit attributes hook while constructing the component.
    static PENDING_PLACEMENT: Cell<Option<Placement>> = const { Cell::new(None) };
}

pub(super) fn window_attributes(attributes: WindowAttributes) -> WindowAttributes {
    let Some(placement) = PENDING_PLACEMENT.with(Cell::take) else {
        return attributes;
    };
    let rect = placement.rect;
    attributes
        .with_owner_window(placement.owner as isize)
        .with_skip_taskbar(true)
        .with_decorations(false)
        .with_resizable(false)
        .with_active(false)
        .with_position(PhysicalPosition::new(rect.left, rect.top))
        .with_inner_size(PhysicalSize::new(
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ))
}

pub(super) fn show(owner: HWND, anchor: RECT) -> bool {
    if high_contrast() {
        return false;
    }
    let monitor = unsafe { MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST) };
    let mut effective_dpi = 0;
    let mut vertical_dpi = 0;
    let result = unsafe {
        GetDpiForMonitor(
            monitor,
            MDT_EFFECTIVE_DPI,
            &mut effective_dpi,
            &mut vertical_dpi,
        )
    };
    if result < 0 || effective_dpi == 0 {
        effective_dpi = dpi(owner);
    }
    let rect = quick_window_rect(anchor, work_area(monitor), POPUP_SIZE, effective_dpi);
    let minimum = scale(250, effective_dpi);
    if rect.right - rect.left < minimum || rect.bottom - rect.top < minimum {
        return false;
    }
    let placement = Placement { owner, rect };
    let popup = PENDING_PLACEMENT.with(|pending| {
        pending.set(Some(placement));
        let popup = QuickPanel::new();
        pending.set(None);
        popup
    });
    let (Ok(popup), Some(data)) = (popup, with_ui(|ui| snapshot(ui))) else {
        return false;
    };
    hook_controls(&popup);
    set_data(&popup, data);
    with_ui(|ui| ui.quick_panel = Some(popup.clone_strong()));
    if popup.show().is_err() {
        close();
        return false;
    }
    if !attach_window(&popup, rect) {
        wait_for_window(popup.as_weak(), placement, anchor, 20);
    }
    true
}

fn hook_controls(popup: &QuickPanel) {
    popup.on_select_range(|index| {
        if let Some(&range) = RANGES.get(index as usize) {
            dispatch(Action::Range(range));
        }
    });
    popup.on_select_cost(|cost| {
        dispatch(Action::Metric(if cost {
            Metric::Cost
        } else {
            Metric::Tokens
        }));
    });
    popup.on_open_main(|| dispatch(Action::MainFromQuick));
    popup.on_sync_now(|| dispatch(Action::Sync));
    popup.on_quit(|| dispatch(Action::Exit));

    let weak = popup.as_weak();
    popup.window().on_close_requested(move || {
        if let Some(popup) = weak.upgrade()
            && let Some(hwnd) = native_handle(popup.window())
            && let Some(owner) = with_ui(|ui| ui.owner)
        {
            unsafe { PostMessageW(owner, WM_CLOSE_QUICK, hwnd as usize, 0) };
        }
        CloseRequestResponse::HideWindow
    });

    let mut focused = false;
    popup.window().on_winit_window_event(move |window, event| {
        let Some(hwnd) = native_handle(window).filter(|&hwnd| {
            with_ui(|ui| ui.quick.surface.hwnd == hwnd && ui.quick_panel.is_some()).unwrap_or(false)
        }) else {
            return EventResult::Propagate;
        };
        match event {
            WindowEvent::Focused(true) => focused = true,
            WindowEvent::Focused(false) if focused => {
                focused = false;
                close_quick_on_blur(hwnd);
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                return EventResult::PreventDefault;
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

fn dispatch(action: Action) {
    let Some(target) = with_ui(|ui| ui.quick.surface.hwnd as usize).filter(|&target| target != 0)
    else {
        return;
    };
    // A button may close this window, so handle its action after Slint processes the input event.
    let _ = slint::invoke_from_event_loop(move || {
        if with_ui(|ui| ui.quick_panel.is_some() && ui.quick.surface.hwnd as usize == target)
            .unwrap_or(false)
        {
            handle_action(target as HWND, Kind::Quick, action);
        }
    });
}

fn wait_for_window(
    popup: slint::Weak<QuickPanel>,
    placement: Placement,
    anchor: RECT,
    attempts: u8,
) {
    slint::Timer::single_shot(Duration::from_millis(20), move || {
        let Some(view) = popup.upgrade() else {
            return;
        };
        if attach_window(&view, placement.rect) {
            return;
        }
        if attempts > 1 {
            wait_for_window(popup, placement, anchor, attempts - 1);
        } else if close()
            && let Some(instance) = with_ui(|ui| ui.instance)
        {
            show_classic_quick(placement.owner, instance, anchor);
        }
    });
}

fn attach_window(popup: &QuickPanel, rect: RECT) -> bool {
    let Some(hwnd) = native_handle(popup.window()) else {
        return false;
    };
    with_ui(|ui| ui.quick.surface.hwnd = hwnd);
    unsafe {
        let corner = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corner as *const i32).cast(),
            size_of_val(&corner) as u32,
        );
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOACTIVATE,
        );
        SetForegroundWindow(hwnd);
    }
    request(Kind::Quick, true);
    with_ui(|ui| ui.backend.sync(false));
    true
}

pub(super) fn close() -> bool {
    let popup = with_ui(|ui| {
        let popup = ui.quick_panel.take()?;
        ui.quick.surface = Surface::default();
        ui.quick.report = None;
        Some(popup)
    })
    .flatten();
    if let Some(popup) = popup {
        let _ = popup.hide();
        true
    } else {
        false
    }
}

pub(super) fn refresh(hwnd: HWND) -> bool {
    let Some((popup, data)) = with_ui(|ui| {
        if ui.quick.surface.hwnd != hwnd {
            return None;
        }
        let popup = ui.quick_panel.as_ref()?.clone_strong();
        Some((popup, snapshot(ui)))
    })
    .flatten() else {
        return false;
    };
    set_data(&popup, data);
    true
}

fn set_data(popup: &QuickPanel, data: QuickData) {
    let appearance = popup.global::<Appearance>();
    appearance.set_dark(super::dark());
    appearance.set_motion_enabled(animations_enabled());
    popup.set_data(data);
}

fn snapshot(ui: &Ui) -> QuickData {
    let quick = &ui.quick;
    let report = quick.displayed_report();
    let totals = report.map(|report| &report.totals);
    let activity = if ui.busy {
        "正在同步…"
    } else if quick.surface.pending {
        "正在读取…"
    } else if ui.error {
        "同步失败"
    } else {
        ""
    };
    let mut data = QuickData {
        period: RANGES
            .iter()
            .position(|&range| range == quick.range)
            .map_or(-1, |index| index as i32),
        cost: quick.metric == Metric::Cost,
        activity: activity.into(),
        busy: ui.busy,
        total: token_count(totals.and_then(|total| total.total)).into(),
        records: totals
            .map_or_else(String::new, |total| {
                format!("{} 条记录", format_count(Some(total.records)))
            })
            .into(),
        spent: usd(totals.and_then(|total| total.estimated_usd)).into(),
        price_note: price_note(totals).into(),
        input: token_count(totals.and_then(|total| total.fresh_input)).into(),
        output: token_count(totals.and_then(|total| total.output)).into(),
        cache_read: token_count(totals.and_then(|total| total.cache_read)).into(),
        cache_write: token_count(totals.and_then(|total| total.cache_write)).into(),
        ..QuickData::default()
    };
    let series = report.map_or(&[][..], |report| report.series.as_slice());
    if let Some(empty) = empty_trend(series, quick.metric) {
        data.empty = if quick.surface.pending && report.is_none() {
            "正在读取用量…"
        } else {
            empty
        }
        .into();
        return data;
    }

    let dates = quick.displayed_dates();
    let points = chart_columns(series, dates, quick.metric);
    let peak = points
        .iter()
        .flatten()
        .filter_map(|bar| bar.value)
        .max()
        .unwrap_or(0);
    data.peak = quick.metric.tick(peak).into();
    data.zero = quick.metric.tick(0).into();
    data.start = short_date(dates.0.unwrap_or(series[0].date)).into();
    data.end = short_date(dates.1.unwrap_or(series[series.len() - 1].date)).into();
    data.bars = list(
        points
            .into_iter()
            .map(|point| {
                point.map_or_else(QuickBar::default, |bar| {
                    let (date, value) = bar.tooltip(quick.metric);
                    QuickBar {
                        ratio: (bar.value.unwrap_or(0) as f64 / peak.max(1) as f64) as f32,
                        date: date.into(),
                        value: value.into(),
                        present: true,
                    }
                })
            })
            .collect(),
    );
    data
}

fn chart_columns(series: &[Period], dates: DateBounds, metric: Metric) -> Vec<Option<TrendBar>> {
    if let (Some(start), Some(end)) = dates {
        let days = (end - start).num_days() + 1;
        if (1..=MAX_BARS as i64).contains(&days) {
            let mut columns = vec![None; days as usize];
            for point in series {
                let index = (point.date - start).num_days() as usize;
                if let Some(column) = columns.get_mut(index) {
                    *column = Some(TrendBar {
                        start: point.date,
                        end: point.date,
                        value: metric.value(&point.totals),
                    });
                }
            }
            return columns;
        }
    }

    daily_buckets(series, MAX_BARS)
        .into_iter()
        .map(|bucket| {
            bucket.map(|bucket| TrendBar {
                start: bucket.start,
                end: bucket.end,
                value: metric.value(&bucket.totals),
            })
        })
        .collect()
}
