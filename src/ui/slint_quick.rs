use std::cell::Cell;
use std::mem::size_of_val;
use std::time::Duration;

use litetoken::reporting::daily_buckets;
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
    Graphics::{
        Dwm::*,
        Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromRect},
    },
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

use crate::{
    domain::{Period, Report},
    pricing::usd,
};

use super::slint_main::{
    Appearance, QuickBar, QuickData, QuickPanel, apply_appearance, list, native_handle,
};
use super::view::{
    TrendBar, empty_trend, format_count, price_note, short_date, token_count, token_parts,
};
use super::win32::{WM_CLOSE_QUICK, close_quick_on_blur, dpi, quick_window_rect, work_area};
use super::{
    Action, DateBounds, Kind, Metric, Range, Surface, Ui, handle_action, request, sync_status,
    with_ui,
};

pub(super) const POPUP_SIZE: (i32, i32) = (344, 460);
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

pub(super) fn show(owner: HWND, anchor: RECT) -> Result<(), String> {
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
    let placement = Placement { owner, rect };
    let popup = PENDING_PLACEMENT.with(|pending| {
        pending.set(Some(placement));
        let popup = QuickPanel::new();
        pending.set(None);
        popup
    });
    let popup = popup.map_err(|error| format!("无法打开 LiteToken 托盘浮窗（{error}）"))?;
    let data = with_ui(|ui| snapshot(ui)).ok_or_else(|| "无法获取托盘用量。".to_owned())?;
    hook_controls(&popup);
    set_data(&popup, data);
    with_ui(|ui| ui.quick_panel = Some(popup.clone_strong()));
    if let Err(error) = popup.show() {
        close();
        return Err(format!("无法显示 LiteToken 托盘浮窗（{error}）"));
    }
    if !attach_window(&popup, rect) {
        wait_for_window(popup.as_weak(), rect, 20);
    }
    request(Kind::Quick);
    with_ui(|ui| ui.backend.sync(false));
    Ok(())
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
            handle_action(Kind::Quick, action);
        }
    });
}

fn wait_for_window(popup: slint::Weak<QuickPanel>, rect: RECT, attempts: u8) {
    slint::Timer::single_shot(Duration::from_millis(20), move || {
        let Some(view) = popup.upgrade() else {
            return;
        };
        if !attach_window(&view, rect) && attempts > 1 {
            wait_for_window(popup, rect, attempts - 1);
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
    true
}

pub(super) fn close() {
    let popup = with_ui(|ui| {
        let popup = ui.quick_panel.take()?;
        ui.backend.cancel_report(Kind::Quick);
        ui.quick.surface = Surface::default();
        ui.quick.report = None;
        Some(popup)
    })
    .flatten();
    if let Some(popup) = popup {
        let _ = popup.hide();
    }
}

pub(super) fn refresh() {
    let Some((popup, data)) = with_ui(|ui| {
        let popup = ui.quick_panel.as_ref()?.clone_strong();
        Some((popup, snapshot(ui)))
    })
    .flatten() else {
        return;
    };
    set_data(&popup, data);
}

fn set_data(popup: &QuickPanel, data: QuickData) {
    apply_appearance(popup.global::<Appearance>());
    popup.set_data(data);
}

fn snapshot(ui: &Ui) -> QuickData {
    let quick = &ui.quick;
    let report = quick.displayed_report();
    let totals = report.map(|report| &report.totals);
    let (number, unit) = token_parts(totals.and_then(|total| total.total));
    let mut data = QuickData {
        period: RANGES
            .iter()
            .position(|&range| range == quick.range)
            .map_or(-1, |index| index as i32),
        cost: quick.metric == Metric::Cost,
        activity: sync_status::activity(&ui.sync, ui.settings_error, &quick.surface).into(),
        busy: ui.sync.busy(),
        total: number.into(),
        total_unit: unit.into(),
        records: totals
            .map_or_else(String::new, |total| {
                format!("{} 条记录", format_count(Some(total.records)))
            })
            .into(),
        spent: usd(totals.and_then(|total| total.estimated_usd)).into(),
        price_note: price_note(totals).into(),
        unpriced: totals.is_some_and(|t| t.records > t.priced_records),
        input: token_count(totals.and_then(|total| total.fresh_input)).into(),
        output: token_count(totals.and_then(|total| total.output)).into(),
        cache_read: token_count(totals.and_then(|total| total.cache_read)).into(),
        cache_write: token_count(totals.and_then(|total| total.cache_write)).into(),
        ..QuickData::default()
    };
    if let Some(report) = report {
        fill_chart(&mut data, report, quick.displayed_dates(), quick.metric);
    } else {
        data.empty = if quick.surface.failed() {
            "报表读取失败"
        } else {
            "正在读取用量…"
        }
        .into();
    }
    data
}

fn fill_chart(data: &mut QuickData, report: &Report, dates: DateBounds, metric: Metric) {
    let series = &report.series;
    data.hourly = report.hourly.len() == 24;
    data.daily_only =
        report.totals.historical_records > 0 && dates.0.is_some() && dates.0 == dates.1;
    if let Some(empty) = empty_trend(series, metric) {
        data.empty = empty.into();
        return;
    }
    let first = dates.0.unwrap_or(series[0].date);
    let last = dates.1.unwrap_or(series[series.len() - 1].date);
    let points = if data.hourly {
        report
            .hourly
            .iter()
            .map(|hour| {
                (hour.records != 0).then(|| TrendBar {
                    start: first,
                    end: first,
                    value: metric.value(hour),
                })
            })
            .collect()
    } else {
        chart_columns(series, dates, metric)
    };
    let peak = points
        .iter()
        .flatten()
        .filter_map(|bar| bar.value)
        .max()
        .unwrap_or(0);
    data.peak = metric.tick(peak).into();
    data.zero = metric.tick(0).into();
    let middle = metric.tick(peak / 2);
    if middle != data.peak.as_str() && middle != data.zero.as_str() {
        data.middle = middle.into();
    }
    data.labels = if data.hourly {
        list((0..=4).map(|i| format!("{:02}:00", i * 6).into()).collect())
    } else {
        let span = (last - first).num_days().max(0);
        let ticks = if span < 7 { span + 1 } else { 4 };
        list(
            (0..ticks)
                .map(|i| {
                    let day = first + chrono::Days::new((span * i / (ticks - 1).max(1)) as u64);
                    short_date(day).into()
                })
                .collect(),
        )
    };
    data.bars = list(
        points
            .into_iter()
            .enumerate()
            .map(|(index, point)| {
                let Some(bar) = point else {
                    return QuickBar::default();
                };
                let (date, value) = if data.hourly {
                    let date = format!("{index:02}:00 – {:02}:00", index + 1);
                    let value = if metric == Metric::Cost && bar.value.is_none() {
                        "未计价".into()
                    } else {
                        metric.detail_value(bar.value)
                    };
                    (date, value)
                } else {
                    bar.tooltip(metric)
                };
                QuickBar {
                    ratio: (bar.value.unwrap_or(0) as f64 / peak.max(1) as f64) as f32,
                    date: date.into(),
                    value: value.into(),
                    present: true,
                }
            })
            .collect(),
    );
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

#[test]
fn tray_chart_keeps_clock_slots_and_distinguishes_unknown_and_free_hours() {
    use crate::domain::Totals;
    use crate::pricing::UNITS_PER_USD;
    use slint::Model;

    let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    let dates = (Some(date), Some(date));
    let mut hours = vec![Totals::default(); 24];
    for (i, amount) in [(0, None), (8, Some(0)), (23, Some(UNITS_PER_USD))] {
        hours[i].records = 1;
        hours[i].estimated_usd = amount;
        hours[i].priced_records = u64::from(amount.is_some());
    }
    let mut report = Report {
        totals: Totals {
            records: 3,
            priced_records: 2,
            estimated_usd: Some(UNITS_PER_USD),
            ..Default::default()
        },
        hourly: hours,
        ..Default::default()
    };
    report.series.push(Period {
        date,
        totals: report.totals.clone(),
    });

    let mut data = QuickData::default();
    fill_chart(&mut data, &report, dates, Metric::Cost);
    assert!(data.hourly && !data.daily_only);
    assert_eq!(data.labels.row_count(), 5);
    assert_eq!(data.bars.row_count(), 24);
    let bar = |i| data.bars.row_data(i).unwrap();
    assert_eq!(bar(0).date, "00:00 – 01:00");
    assert_eq!(bar(0).value, "未计价");
    assert!(!bar(7).present);
    assert_eq!(bar(8).value, "$0.00");
    assert_eq!(bar(23).date, "23:00 – 24:00");
    assert_eq!(bar(23).ratio, 1.0);

    report.hourly.clear();
    report.totals.historical_records = 1;
    let mut data = QuickData::default();
    fill_chart(&mut data, &report, dates, Metric::Cost);
    assert!(!data.hourly && data.daily_only);
    assert_eq!(data.bars.row_count(), 1);
    assert_eq!(data.bars.row_data(0).unwrap().value, "$1.00");
}
