use chrono::Datelike;
use litetoken::i18n::t;
use std::cell::Cell;
use std::mem::size_of_val;
use std::time::Duration;

use litetoken::reporting::period_buckets;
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
use slint::{CloseRequestResponse, ComponentHandle, Model};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::{
        Dwm::*,
        Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromRect},
    },
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

use crate::domain::{GroupBy, Report};

#[cfg(test)]
use super::Metric;
use super::slint_main::{
    Appearance, QuickBar, QuickData, QuickPanel, apply_appearance, list, native_handle,
};
use super::view::{TrendBar, empty_trend, short_date, usage_summary};
use super::win32::{WM_CLOSE_QUICK, close_quick_on_blur, dpi, quick_window_rect, work_area};
use super::{
    Action, DateBounds, Kind, Quick, Range, Surface, Ui, handle_action, request, sync_status,
    with_ui,
};

pub(super) const POPUP_SIZE: (i32, i32) = (344, 436);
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
    let popup = popup.map_err(|error| format!("QuickPanel::new: {error}"))?;
    let data = with_ui(|ui| snapshot(ui)).ok_or_else(|| "QuickPanel::snapshot".to_owned())?;
    hook_controls(&popup);
    set_data(&popup, data);
    with_ui(|ui| ui.quick_panel = Some(popup.clone_strong()));
    if let Err(error) = popup.show() {
        close();
        return Err(format!("QuickPanel::show: {error}"));
    }
    if !attach_window(&popup, rect) {
        wait_for_window(popup.as_weak(), rect, 20);
    }
    #[cfg(feature = "diagnostics")]
    litetoken::diagnostics::window(Kind::Quick, true);
    request(Kind::Quick);
    with_ui(|ui| ui.backend.refresh_tray());
    Ok(())
}

fn hook_controls(popup: &QuickPanel) {
    popup.on_select_range(|index| {
        if let Some(&range) = RANGES.get(index as usize) {
            dispatch(Action::Range(range));
        }
    });
    popup.on_select_metric(|metric| dispatch(Action::Metric(metric)));
    popup.on_settings(|| dispatch(Action::Settings));
    popup.on_open_main(|| dispatch(Action::MainFromQuick));
    popup.on_sync_now(|| dispatch(Action::Sync));
    popup.on_sync_details(|| dispatch(Action::SyncDetails));
    popup.on_retry_report(|| request(Kind::Quick));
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
        #[cfg(feature = "diagnostics")]
        if matches!(event, WindowEvent::RedrawRequested) {
            super::measurements::redraw(Kind::Quick);
        }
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

// A compact tray bar can span several days. Transfer the actual boundaries,
// never its screen index, to the wider overview.
pub(super) fn selected_period(popup: &QuickPanel) -> Option<super::RankPeriod> {
    let index = usize::try_from(popup.get_pinned()).ok()?;
    let data = popup.get_data();
    let bar = data.bars.row_data(index)?;
    if !bar.present || data.stale {
        return None;
    }
    Some(super::RankPeriod {
        start: chrono::NaiveDate::from_num_days_from_ce_opt(bar.start_day)?,
        end: chrono::NaiveDate::from_num_days_from_ce_opt(bar.end_day)?,
        hour: data.hourly.then_some(index as u32),
    })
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
        #[cfg(feature = "diagnostics")]
        super::measurements::close(Kind::Quick);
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
    QuickData {
        activity: sync_status::check_caption(&ui.sync).into(),
        warning: sync_status::warning(ui).into(),
        stale: ui.quick.surface.failed() && ui.quick.report.is_some(),
        hint: sync_status::empty_report(
            &ui.quick.surface,
            ui.quick.displayed_report(),
            &ui.sync,
            false,
            ui.quick.range == Range::All,
        ),
        busy: ui.sync.busy(),
        ..report_view(&ui.quick)
    }
}

pub(super) fn report_view(quick: &Quick) -> QuickData {
    let report = quick.displayed_report();
    let mut data = QuickData {
        period: RANGES
            .iter()
            .position(|&range| range == quick.range)
            .map_or(-1, |index| index as i32),
        metric: quick.metric,
        summary: usage_summary(report.map(|report| &report.totals)),
        ..QuickData::default()
    };
    if let Some(report) = report {
        fill_chart(&mut data, report, quick.displayed_dates());
    } else {
        data.empty = if quick.surface.failed() {
            t::report_failure()
        } else {
            t::loading_usage()
        }
        .into();
    }
    data
}

fn fill_chart(data: &mut QuickData, report: &Report, dates: DateBounds) {
    let series = &report.series;
    let metric = data.metric;
    data.hourly = report.hourly.len() == 24;
    if let Some(empty) = empty_trend(series, metric) {
        data.empty = empty.into();
        return;
    }
    let first = dates.0.unwrap_or(series[0].date);
    let last = dates.1.unwrap_or(series[series.len() - 1].date);
    let points: Vec<_> = if data.hourly {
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
        period_buckets(series, GroupBy::Day, dates, MAX_BARS)
            .into_iter()
            .map(|bucket| {
                bucket.map(|bucket| TrendBar {
                    start: bucket.start,
                    end: bucket.end,
                    value: metric.value(&bucket.totals),
                })
            })
            .collect()
    };
    let best = points
        .iter()
        .enumerate()
        .filter_map(|(i, point)| Some((i, point.as_ref()?.value?)))
        .max_by_key(|&(_, value)| value);
    data.peak_index = best.map_or(-1, |(i, _)| i as i32);
    let peak = best.map_or(0, |(_, value)| value);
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
                let date = if data.hourly {
                    super::view::hour_label(index as u32)
                } else {
                    bar.date_label()
                };
                let interval = if data.hourly || bar.start.year() != bar.end.year() {
                    date.clone()
                } else if bar.start == bar.end {
                    short_date(bar.start)
                } else {
                    format!("{}–{}", short_date(bar.start), short_date(bar.end))
                };
                QuickBar {
                    interval: interval.into(),
                    ratio: (bar.value.unwrap_or(0) as f64 / peak.max(1) as f64) as f32,
                    start_day: bar.start.num_days_from_ce(),
                    end_day: bar.end.num_days_from_ce(),
                    date: date.into(),
                    value: bar.value_label(metric).into(),
                    present: true,
                }
            })
            .collect(),
    );
}

#[test]
fn tray_cache_rate_uses_only_matched_inputs_and_distinguishes_zero_from_unknown() {
    use crate::domain::{CacheSample, Totals};

    let mut totals = Totals {
        records: 5,
        input: Some(1_000),
        cache_read: Some(300),
        cache_write: Some(25),
        // Only two of the five rows have valid, paired counts.
        cache_sample: CacheSample {
            input: 400,
            read: 250,
            records: 2,
        },
        ..Default::default()
    };
    let data = usage_summary(Some(&totals));
    assert_eq!(data.records, "5");
    assert_eq!(data.cache_records, "2");
    assert_eq!(data.cache_rate, "62.5%");
    assert_eq!(data.cache_read, "300");
    assert_eq!(data.cache_write, "25");

    totals.cache_sample.read = 0;
    totals.cache_read = Some(0);
    let zero = usage_summary(Some(&totals));
    assert_eq!(zero.cache_rate, "0.0%");
    assert_eq!(zero.cache_read, "0");
    totals.cache_sample = CacheSample::default();
    totals.cache_read = None;
    let missing = usage_summary(Some(&totals));
    assert_eq!(missing.cache_rate, "—");
    assert_eq!(missing.cache_read, "—");
    assert_eq!(missing.cache_records, "0");
    assert_eq!(usage_summary(None).records, "—");
}

#[test]
fn tray_record_trend_counts_unpriced_rows_and_preserves_empty_days() {
    use crate::domain::{Period, Totals};
    use slint::Model;

    let start = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
    let end = start + chrono::Days::new(6);
    let period = |date, records| Period {
        date,
        totals: Totals {
            records,
            ..Default::default()
        },
    };
    let mut report = Report {
        series: vec![period(start, 1_234), period(end, 617)],
        ..Default::default()
    };
    let mut data = QuickData {
        metric: Metric::Records,
        ..Default::default()
    };
    fill_chart(&mut data, &report, (Some(start), Some(end)));
    assert_eq!(data.peak, "1,234");
    assert_eq!(data.peak_index, 0);
    assert_eq!(data.bars.row_data(0).unwrap().interval, "12/28");
    assert_eq!(data.bars.row_count(), 7);
    assert_eq!(data.bars.row_data(0).unwrap().value, "1,234 条记录");
    assert!(!data.bars.row_data(1).unwrap().present);
    assert_eq!(data.bars.row_data(6).unwrap().ratio, 0.5);

    report
        .series
        .push(period(start + chrono::Days::new(223), 10));
    let mut all = QuickData {
        metric: Metric::Records,
        ..Default::default()
    };
    fill_chart(&mut all, &report, (None, None));
    assert_eq!(all.bars.row_count(), MAX_BARS);
    assert_eq!(all.bars.row_data(0).unwrap().value, "1,851 条记录");
    assert_eq!(all.bars.row_data(31).unwrap().value, "10 条记录");
}

#[test]
fn tray_chart_keeps_clock_slots_and_distinguishes_unknown_and_free_hours() {
    use crate::domain::{Period, Totals};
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

    let mut data = QuickData {
        metric: Metric::Cost,
        ..Default::default()
    };
    fill_chart(&mut data, &report, dates);
    assert!(data.hourly);
    assert_eq!(data.peak_index, 23);
    assert_eq!(data.labels.row_count(), 5);
    assert_eq!(data.bars.row_count(), 24);
    let bar = |i| data.bars.row_data(i).unwrap();
    assert_eq!(bar(0).date, "00:00 – 01:00");
    assert_eq!(bar(0).value, "未计价");
    assert!(!bar(7).present);
    assert_eq!(bar(8).value, "$0.00");
    assert_eq!(bar(23).date, "23:00 – 24:00");
    assert_eq!(bar(23).ratio, 1.0);

    let mut records = QuickData {
        metric: Metric::Records,
        ..Default::default()
    };
    fill_chart(&mut records, &report, dates);
    assert_eq!(records.bars.row_count(), 24);
    assert_eq!(records.peak_index, 23, "last tied hour is the peak");
    assert_eq!(records.bars.row_data(0).unwrap().value, "1 条记录");
    assert!(!records.bars.row_data(7).unwrap().present);
    assert_eq!(records.bars.row_data(8).unwrap().ratio, 1.0);

    report.hourly.clear();
    let mut data = QuickData {
        metric: Metric::Cost,
        ..Default::default()
    };
    fill_chart(&mut data, &report, dates);
    assert!(!data.hourly);
    assert_eq!(data.bars.row_count(), 1);
    assert_eq!(data.bars.row_data(0).unwrap().value, "$1.00");
}
