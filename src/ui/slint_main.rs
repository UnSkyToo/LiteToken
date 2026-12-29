use litetoken::i18n::{Language, t};
use std::time::Duration;

use chrono::{Datelike, Days, Months, Timelike};
use litetoken::reporting::period_buckets;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::{
    event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows,
};
use slint::{CloseRequestResponse, Color, ComponentHandle, ModelRc, SharedString, VecModel};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{
        COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
        MONITOR_DEFAULTTONEAREST, MonitorFromWindow, SYS_COLOR_INDEX,
    },
    UI::WindowsAndMessaging::{
        PostMessageW, SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos,
    },
};

use crate::app::SyncStatus;
use crate::domain::{Source, Totals, app_label};
use crate::pricing::{model_rates, rate_label, usd};

use super::view::{
    FULL_RATE, TrendAxis, TrendBar, cache_hit_rate, date_text, empty_trend, format_count,
    hour_label, join_parts, label_value, model_name, period_label, sample_count, token_count,
    usage_summary,
};
use super::win32::{
    WM_CLOSE_OVERVIEW, animations_enabled, dark, dpi, high_contrast, scale, set_title_theme,
    set_window_icons, work_area,
};
use super::{
    Action, Chart, GroupBy, Kind, Main, NaiveDate, Query, Range, Rank, Surface, Ui, handle_action,
    slint_dialogs, sync_details, sync_status, today, usage_details, with_ui,
};

slint::include_modules!();

pub(super) struct Dashboard {
    window: Overview,
    sources: Vec<Option<String>>,
    models: Vec<Option<String>>,
    shown_query: Option<Query>,
    sync_timer: slint::Timer,
}

pub(super) fn configure() -> Result<(), String> {
    let mut builder = EventLoop::with_user_event();
    builder.with_dpi_aware(false);
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_event_loop_builder(builder)
        .with_winit_window_attributes_hook(super::slint_quick::window_attributes)
        .select()
        .map_err(t::init_window)
}

fn dispatch(action: Action) {
    handle_action(Kind::Main, action);
}

pub(super) fn main_window() -> Option<Overview> {
    with_ui(|ui| {
        ui.dashboard
            .as_ref()
            .map(|dashboard| dashboard.window.clone_strong())
    })
    .flatten()
}

pub(super) fn apply_appearance(appearance: Appearance<'_>) {
    appearance.set_english(Language::current() == Language::English);
    let contrast = high_contrast();
    let theme = with_ui(|ui| ui.appearance_theme()).unwrap_or_default();
    let dark = if contrast {
        let canvas = system_color(COLOR_WINDOW);
        let luminance = 299 * u32::from(canvas.red())
            + 587 * u32::from(canvas.green())
            + 114 * u32::from(canvas.blue());
        appearance.set_system_palette(SystemPalette {
            canvas,
            ink: system_color(COLOR_WINDOWTEXT),
            selection: system_color(COLOR_HIGHLIGHT),
            selected_ink: system_color(COLOR_HIGHLIGHTTEXT),
        });
        luminance < 128_000
    } else {
        dark()
    };
    appearance.set_dark(dark);
    appearance.set_palette_index(theme.index());
    appearance.set_high_contrast(contrast);
    appearance.set_motion_enabled(!contrast && animations_enabled());
}

pub(super) fn refresh_palette() {
    let Some((palette, main, quick)) = with_ui(|ui| {
        (
            ui.appearance_theme().index(),
            ui.dashboard
                .as_ref()
                .map(|dashboard| dashboard.window.clone_strong()),
            ui.quick_panel.as_ref().map(ComponentHandle::clone_strong),
        )
    }) else {
        return;
    };
    if let Some(main) = main {
        main.global::<Appearance>().set_palette_index(palette);
        if let Some(hwnd) = native_handle(main.window()) {
            sync_caption_theme(hwnd, &main);
        }
    }
    if let Some(quick) = quick {
        quick.global::<Appearance>().set_palette_index(palette);
    }
}

fn system_color(index: SYS_COLOR_INDEX) -> Color {
    let color = unsafe { GetSysColor(index) };
    Color::from_rgb_u8(color as u8, (color >> 8) as u8, (color >> 16) as u8)
}

pub(super) fn show_startup_error(message: &str) {
    let Ok(window) = StartupError::new() else {
        return;
    };
    apply_appearance(window.global::<Appearance>());
    window.set_message(message.into());
    let weak = window.as_weak();
    window.on_dismiss(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
    });
    let _ = window.run();
}

fn hook_controls(window: &Overview) {
    window.on_data_action(super::data::action);
    window.on_analysis_action(super::analysis::action);
    window.on_browse_change(super::analysis::open_change);
    window.on_name_group(super::analysis::label);
    window.on_verify_directory(super::analysis::verify);
    window.on_load_data(refresh_data);
    slint_dialogs::hook_controls(window);
    window.on_settings(slint_dialogs::show_settings);
    window.on_sync_now(|| dispatch(Action::Sync));
    window.on_retry_report(|| super::request(Kind::Main));
    window.on_sync_details(|| dispatch(Action::SyncDetails));
    window.on_close_sync_details(|| {
        with_ui(|ui| {
            ui.sync_details = None;
            ui.backend.cancel_coverage();
        });
        refresh_sync_details();
    });
    window.on_select_sync_tool(|index| {
        let index = index as usize;
        if index < Source::ALL.len() {
            with_ui(|ui| {
                if let Some(details) = ui.sync_details.as_mut() {
                    details.tool_index = index;
                }
            });
            refresh_sync_details();
        }
    });
    window.on_custom_range(|| dispatch(Action::CustomRange));
    window.on_select_range(|index| {
        if let Some(&range) = Range::PRESETS.get(index as usize) {
            dispatch(Action::Range(range));
        }
    });
    window.on_select_source(|index| {
        if let Some(Some(source)) =
            with_ui(|ui| ui.dashboard.as_ref()?.sources.get(index as usize).cloned())
        {
            dispatch(Action::Source(source));
        }
    });
    window.on_select_model(|index| {
        if let Some(Some(model)) =
            with_ui(|ui| ui.dashboard.as_ref()?.models.get(index as usize).cloned())
        {
            dispatch(Action::Model(model));
        }
    });
    window.on_select_metric(|metric| dispatch(Action::Metric(metric)));
    window.on_select_calendar(|calendar| {
        dispatch(Action::Chart(if calendar {
            Chart::Calendar
        } else {
            Chart::Trend
        }))
    });
    window.on_select_group(|index| {
        if index == -1 {
            dispatch(Action::Group(None));
        } else if let Some(&group) =
            [GroupBy::Day, GroupBy::Week, GroupBy::Month].get(index as usize)
        {
            dispatch(Action::Group(Some(group)));
        }
    });
    window.on_calendar_step(|delta| {
        if let Some(Some(month)) = with_ui(|ui| {
            let month = calendar_month(&ui.main);
            if delta < 0 {
                month.checked_sub_months(Months::new(1))
            } else {
                month.checked_add_months(Months::new(1))
            }
        }) {
            dispatch(Action::CalendarMonth(month));
        }
    });
    window.on_show_usage(usage_details::open);
    window.on_pin_rank(super::pin_rank);

    window.on_drill_usage(usage_details::drill);
    window.on_drill_hour(usage_details::drill_hour);
    window.on_close_usage(usage_details::close);
    window.on_select_ranking(|models| {
        dispatch(Action::Rank(if models {
            Rank::Models
        } else {
            Rank::Sources
        }))
    });
    window.on_select_rank_row(|by_model, key| {
        if with_ui(|ui| ui.main.pinned.is_some()) == Some(true) {
            usage_details::drill_rank(by_model, key.to_string());
            return;
        }
        dispatch(if by_model {
            Action::ToggleRankModel(key.to_string())
        } else {
            Action::Source(Some(key.to_string()))
        });
    });
    let pager = window.as_weak();
    window.on_page_step(move |delta| {
        let Some(window) = pager.upgrade() else {
            return;
        };
        let capacity = window.get_rank_capacity();
        if let Some(page) = with_ui(|ui| {
            let (page, pages, _) = ranking_page(&ui.main, &capacity);
            page.saturating_add_signed(delta as isize)
                .min(pages.saturating_sub(1))
        }) {
            dispatch(Action::RankPage(page));
        }
    });
    window.on_rank_capacity_changed(|| {
        let _ = slint::invoke_from_event_loop(refresh);
    });
    window.on_usage_page_step(usage_details::step);
    window.on_reload_usage_details(usage_details::reload);
    window.on_clear_usage_period(usage_details::clear_period);
    window.on_sort_usage(usage_details::set_sort);
    window.on_retry_usage_summary(usage_details::retry_summary);
    window.on_open_record_fee(usage_details::show_record_fee);
    let weak = window.as_weak();
    window.window().on_close_requested(move || {
        if weak
            .upgrade()
            .is_some_and(|window| window.invoke_dismiss_dialog())
        {
            return CloseRequestResponse::KeepWindowShown;
        }
        if let Some(owner) = with_ui(|ui| ui.owner) {
            unsafe { PostMessageW(owner, WM_CLOSE_OVERVIEW, 0, 0) };
        }
        CloseRequestResponse::HideWindow
    });
}

pub(super) fn show() -> Result<(), String> {
    let window =
        Overview::new().map_err(|error| format!("{}\nOverview::new: {error}", t::load_window()))?;
    let (data, sources, models) = with_ui(|ui| snapshot(ui, window.get_rank_capacity()))
        .ok_or_else(|| t::load_window().to_owned())?;
    hook_controls(&window);
    #[cfg(feature = "diagnostics")]
    super::measurements::hook(&window);
    apply_appearance(window.global::<Appearance>());
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_data(data);
    window.set_sync_tools(list(
        Source::ALL.iter().map(|tool| tool.label().into()).collect(),
    ));
    window
        .show()
        .map_err(|error| format!("{}\nOverview::show: {error}", t::load_window()))?;
    #[cfg(feature = "diagnostics")]
    litetoken::diagnostics::window(Kind::Main, true);
    with_ui(|ui| {
        ui.dashboard = Some(Dashboard {
            window: window.clone_strong(),
            sources,
            models,
            shown_query: None,
            sync_timer: slint::Timer::default(),
        });
    });
    refresh_sync_feedback();
    if with_ui(|ui| std::mem::take(&mut ui.show_restore_once)) == Some(true) {
        slint_dialogs::show_settings(SettingsPage::Data);
    }
    if !attach_native_window(&window) {
        wait_for_native_window(window.as_weak(), 50);
    }
    Ok(())
}

fn wait_for_native_window(window: slint::Weak<Overview>, attempts: u8) {
    slint::Timer::single_shot(Duration::from_millis(20), move || {
        let Some(view) = window.upgrade() else {
            return;
        };
        if !attach_native_window(&view) && attempts > 1 {
            wait_for_native_window(window, attempts - 1);
        }
    });
}

pub(super) fn native_handle(window: &slint::Window) -> Option<HWND> {
    let handle = window.window_handle();
    let native = handle.window_handle().ok()?;
    let RawWindowHandle::Win32(native) = native.as_raw() else {
        return None;
    };
    Some(native.hwnd.get() as HWND)
}

fn sync_caption_theme(hwnd: HWND, window: &Overview) {
    let appearance = window.global::<Appearance>();
    let rgb = |c: Color| u32::from_le_bytes([c.red(), c.green(), c.blue(), 0]);
    let colors = (!appearance.get_high_contrast())
        .then(|| (rgb(appearance.get_canvas()), rgb(appearance.get_ink())));
    set_title_theme(hwnd, appearance.get_dark(), colors);
}

fn attach_native_window(window: &Overview) -> bool {
    let Some(hwnd) = native_handle(window.window()) else {
        return false;
    };
    with_ui(|ui| ui.main.surface.hwnd = hwnd);
    sync_caption_theme(hwnd, window);
    set_window_icons(hwnd);
    unsafe {
        let bounds = work_area(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST));
        let dpi = dpi(hwnd);
        // Allow for the native Windows frame around the preferred Slint content.
        let width =
            scale(window.get_initial_width() + 28, dpi).min(bounds.right - bounds.left - 24);
        let height =
            scale(window.get_initial_height() + 44, dpi).min(bounds.bottom - bounds.top - 24);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            bounds.left + (bounds.right - bounds.left - width) / 2,
            bounds.top + (bounds.bottom - bounds.top - height) / 2,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        SetForegroundWindow(hwnd);
    }
    true
}

pub(super) fn close() {
    let previous = with_ui(|ui| {
        let dashboard = ui.dashboard.take()?;
        ui.main.surface = Surface::default();
        ui.main.report = None;
        ui.main.clear_pin();
        ui.main.usage_details = usage_details::Details::default();
        ui.backend.cancel_report(Kind::Main);
        ui.analysis = None;
        ui.sync_details = None;
        let saved_language = ui.preview_theme.take().map(|_| ui.backend.language());
        Some((dashboard, saved_language))
    })
    .flatten();
    if let Some((previous, saved_language)) = previous {
        #[cfg(feature = "diagnostics")]
        super::measurements::close(Kind::Main);
        let _ = previous.window.hide();
        if let Some(language) = saved_language {
            // A forced window close may bypass the editor's discard action.
            super::display_language(language);
            refresh_palette();
        }
    }
}

// The timer belongs to the open dashboard. It stops on close and is never
// scheduled for the idle tray or a restored result from an earlier session.
pub(super) fn refresh_sync_feedback() {
    let Some((window, view)) = with_ui(|ui| {
        let dashboard = ui.dashboard.as_ref()?;
        let (view, next) = sync_status::feedback(&ui.sync, std::time::Instant::now());
        if let Some(delay) = next {
            dashboard
                .sync_timer
                .start(slint::TimerMode::SingleShot, delay, refresh_sync_feedback);
        } else {
            dashboard.sync_timer.stop();
        }
        Some((dashboard.window.clone_strong(), view))
    })
    .flatten() else {
        return;
    };
    window.set_sync_feedback(view);
}

pub(super) fn refresh_sync_details() {
    let Some((window, view)) = with_ui(|ui| {
        let window = ui.dashboard.as_ref()?.window.clone_strong();
        let view = ui
            .sync_details
            .as_ref()
            .and_then(|details| {
                let snapshot = ui.backend.sync_snapshot();
                let text = sync_details::view(ui, details, &snapshot)?;
                let history = snapshot.history;
                let recent = &snapshot.sources;
                Some(SyncDetailsView {
                    open: true,
                    tool_index: details.tool_index as i32,
                    tool_status: list(
                        recent
                            .iter()
                            .map(|row| {
                                row.as_ref()
                                    .map_or(t::source_unchecked(), sync_details::check_status)
                                    .into()
                            })
                            .collect(),
                    ),
                    tool_success: list(
                        recent
                            .iter()
                            .map(|row| {
                                row.as_ref()
                                    .map(sync_details::success_time)
                                    .unwrap_or_default()
                                    .into()
                            })
                            .collect(),
                    ),
                    tool_warning: list(
                        recent
                            .iter()
                            .map(|row| {
                                row.as_ref()
                                    .is_some_and(|s| sync_details::has_warning(s) || !s.found)
                            })
                            .collect(),
                    ),
                    recovery: text.recovery.into(),
                    scope: text.scope.into(),
                    status: text.status.into(),
                    warning: text.warning,
                    counts: text.counts.into(),
                    checked: text.checked.into(),
                    last_success: text.last_success.into(),
                    incremental: sync_details::receipt(history.incremental).into(),
                    full: sync_details::receipt(history.full).into(),
                    next_full: sync_details::next_full(history).into(),
                    coverage: text.coverage.into(),
                    date_hint: text.date_hint.into(),
                    paths: text.paths.into(),
                })
            })
            .unwrap_or_default();
        Some((window, view))
    })
    .flatten() else {
        return;
    };
    window.set_sync_details_view(view);
}

pub(super) fn refresh_usage_details() {
    let Some((window, view)) = with_ui(|ui| {
        let window = ui.dashboard.as_ref()?.window.clone_strong();
        Some((window, usage_details::view(ui)))
    })
    .flatten() else {
        return;
    };
    window.set_usage_details(view);
    if window.get_data_settings_open() {
        refresh_data();
    }
}

pub(super) fn refresh_data() {
    if let Some((window, data)) = with_ui(|ui| {
        Some((
            ui.dashboard.as_ref()?.window.clone_strong(),
            super::data::view(ui),
        ))
    })
    .flatten()
    {
        window.set_file_data(data);
    }
}

pub(super) fn refresh() {
    let Some((window, state, usage, report_changed)) = with_ui(|ui| {
        let capacity = ui.dashboard.as_ref()?.window.get_rank_capacity();
        let (state, sources, models) = snapshot(ui, capacity);
        let usage = usage_details::view(ui);
        let query = ui.main.report.as_ref().map(|report| &report.query);
        let dashboard = ui.dashboard.as_mut()?;
        dashboard.sources = sources;
        dashboard.models = models;
        let report_changed = dashboard
            .shown_query
            .as_ref()
            .zip(query)
            .is_some_and(|(old, current)| old != current);
        dashboard.shown_query = query.cloned();
        Some((
            dashboard.window.clone_strong(),
            state,
            usage,
            report_changed,
        ))
    })
    .flatten() else {
        return;
    };

    let appearance = window.global::<Appearance>();
    let previous_theme = (
        appearance.get_canvas(),
        appearance.get_ink(),
        appearance.get_high_contrast(),
    );
    apply_appearance(window.global::<Appearance>());
    if previous_theme
        != (
            appearance.get_canvas(),
            appearance.get_ink(),
            appearance.get_high_contrast(),
        )
        && let Some(hwnd) = native_handle(window.window())
    {
        sync_caption_theme(hwnd, &window);
    }
    let motion_enabled = appearance.get_motion_enabled();
    let old = window.get_data();
    let changed = report_changed || old.metric != state.metric || old.calendar != state.calendar;
    window.set_data(state);
    window.set_usage_details(usage);
    if window.get_data_settings_open() {
        refresh_data();
    }
    if changed && motion_enabled {
        let generation = window.get_plot_generation().wrapping_add(1);
        window.set_plot_generation(generation);
        window.set_animate_plot(false);
        window.set_plot_opacity(0.72);
        let weak = window.as_weak();
        slint::Timer::single_shot(Duration::from_millis(20), move || {
            if let Some(window) = weak.upgrade()
                && window.get_plot_generation() == generation
            {
                window.set_animate_plot(true);
                window.set_plot_opacity(1.0);
            }
        });
    }
}

pub(super) fn list<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn filter_keys(names: &[String], selected: Option<&str>) -> (Vec<Option<String>>, i32) {
    let mut keys = vec![None];
    keys.extend(names.iter().cloned().map(Some));
    let mut index = keys.iter().position(|name| name.as_deref() == selected);
    if index.is_none()
        && let Some(name) = selected
    {
        index = Some(keys.len());
        keys.push(Some(name.to_owned()));
    }
    (keys, index.unwrap_or(0) as i32)
}

fn snapshot(
    ui: &Ui,
    rank_capacity: RankingCapacity,
) -> (OverviewData, Vec<Option<String>>, Vec<Option<String>>) {
    let main = &ui.main;
    let report = main.displayed_report();
    let (sources, source_index) = filter_keys(
        report.map_or(&[], |report| report.source_names.as_slice()),
        main.source.as_deref(),
    );
    let (models, model_index) = filter_keys(
        report.map_or(&[], |report| report.model_names.as_slice()),
        main.model.as_deref(),
    );
    let mut state = OverviewData {
        config_error: matches!(ui.sync, SyncStatus::ConfigError),
        analysis: super::analysis::view(ui),
        comparison: super::comparison::view(ui),
        period: main.range.preset_index(),
        range_caption: date_text(main.picker_dates()).into(),
        source_index,
        model_index,
        sources: list(
            sources
                .iter()
                .map(|item| item.as_deref().map_or(t::all_tools(), app_label).into())
                .collect(),
        ),
        models: list(
            models
                .iter()
                .map(|item| item.as_deref().map_or(t::all_models(), model_name).into())
                .collect(),
        ),
        status: sync_status::footer(&ui.sync, &main.surface, report).into(),
        hint: sync_status::empty_report(
            &main.surface,
            report,
            &ui.sync,
            source_index != 0 || model_index != 0,
            main.range == Range::All,
        ),
        activity: sync_status::check_caption(&ui.sync).into(),
        sync_warning: sync_status::warning(ui, report).into(),
        sync_failed: matches!(ui.sync, SyncStatus::Failed),
        busy: ui.sync.busy(),
        stale: main.surface.failed() && report.is_some_and(|r| r.totals.records > 0),
        pending: main.surface.pending(),
        summary: usage_summary(report.map(|report| &report.totals)),
        metric: main.metric,
        calendar: main.chart == Chart::Calendar,
        group: match main.group {
            GroupBy::Day => 0,
            GroupBy::Week => 1,
            GroupBy::Month => 2,
        },
        unit: main.metric.unit().into(),
        by_model: main.rank == Rank::Models,
        ..OverviewData::default()
    };
    if main.surface.pending() && report.is_some() {
        state.range_caption = join_parts(&state.range_caption, t::updating()).into();
    } else if main.surface.failed() && report.is_some() {
        state.range_caption = t::stale_suffix(state.range_caption).into();
    }
    let current_day = today();
    if report
        .and_then(|r| r.daily.last())
        .is_some_and(|p| p.date == current_day)
    {
        let last_check = match &ui.sync {
            SyncStatus::Finished(summary) => {
                chrono::DateTime::from_timestamp(summary.checked_at, 0)
                    .map(|utc| utc.with_timezone(&chrono::Local))
                    .filter(|t| t.date_naive() == current_day)
            }
            _ => None,
        };
        if let Some(t) = last_check {
            let time = t.format("%H:%M").to_string();
            state.today_note = t::as_of(&time).into();
            if !main.surface.failed()
                && !main.surface.pending()
                && main.displayed_dates() == (Some(current_day), Some(current_day))
            {
                state.check_label = time.into();
                state.check_minute = (t.hour() * 60 + t.minute()) as i32;
            }
        } else {
            state.today_note = t::today_partial().into();
        }
    }
    if state.calendar {
        fill_calendar(&mut state, main);
    } else {
        fill_plot(&mut state, main);
    }
    if let Some(pin) = &main.pinned {
        let p = pin.period;
        state.rank_scope = if let Some(hour) = p.hour {
            hour_label(hour)
        } else if p.start == p.end {
            p.start.format("%m/%d").to_string()
        } else {
            format!("{} – {}", p.start.format("%m/%d"), p.end.format("%m/%d"))
        }
        .into();
        state.rank_day = p.start.num_days_from_ce();
        state.rank_pending = pin.request.is_some();
        state.rank_failed = !state.rank_pending && pin.report.is_none();
    }
    fill_ranking(&mut state, main, rank_capacity);
    state.fees = fee_view(main, &ui.sync);
    (state, sources, models)
}

// Use the same raw counts as the overview. A partial or inconsistent
// breakdown must not be drawn as a complete 100% bar.
fn token_parts_view(totals: &Totals) -> (ModelRc<TokenPart>, SharedString) {
    let counts = [
        (t::fresh_input(), totals.fresh_input),
        (t::cache_read(), totals.cache_read),
        (t::cache_write(), totals.cache_write),
        (t::output(), totals.output),
    ];
    let sum = counts
        .iter()
        .try_fold(0_u64, |acc, (_, count)| acc.checked_add((*count)?));
    let total = totals.total.unwrap_or_default();
    let note = if totals.records == 0 {
        t::empty_range()
    } else if totals.incomplete
        || counts.iter().any(|(_, n)| n.is_none())
        || totals.total.is_none()
        || totals.input.is_none()
    {
        t::incomplete_counts()
    } else if sum != Some(total)
        || totals.input.and_then(|n| n.checked_add(totals.output?)) != Some(total)
    {
        t::parts_mismatch()
    } else if total == 0 {
        t::total_zero()
    } else {
        ""
    };
    let mut prefix = 0u64;
    let parts = counts
        .into_iter()
        .map(|(label, value)| {
            let mut part = TokenPart {
                label: label.into(),
                value: format_count(value).into(),
                share: "—".into(),
                ..Default::default()
            };
            if note.is_empty()
                && let Some(n) = value
            {
                let tenths = (u128::from(n) * 1000 + u128::from(total) / 2) / u128::from(total);
                part.share = if n > 0 && tenths == 0 {
                    "<0.1%".into()
                } else {
                    format!("{}.{:01}%", tenths / 10, tenths % 10).into()
                };
                part.start = (prefix as f64 / total as f64) as f32;
                part.fraction = (n as f64 / total as f64) as f32;
                prefix += n;
            }
            part
        })
        .collect();
    (list(parts), note.into())
}

fn fee_view(main: &Main, sync: &SyncStatus) -> FeeView {
    let Some(shown) = main.report.as_ref() else {
        return FeeView::default();
    };
    let report = &shown.data;
    let totals = &report.totals;
    let config_error = matches!(sync, SyncStatus::ConfigError);
    let stale = main.surface.failed();
    let error = if config_error {
        sync_status::settings_problem()
    } else if stale {
        t::read_stale().to_owned()
    } else {
        String::new()
    };
    let (parts, composition_note) = token_parts_view(totals);
    let covered = report
        .daily
        .first()
        .zip(report.daily.last())
        .map(|(first, last)| (first.date, last.date));
    let caption = |(start, end)| date_text((Some(start), Some(end)));
    FeeView {
        parts,
        composition_note,
        token_value: super::view::analysis_tokens(totals.total).into(),
        available: true,
        data_range: covered
            .filter(|&(start, end)| (Some(start), Some(end)) != main.picker_dates())
            .map_or_else(Default::default, |dates| {
                t::data_range(caption(dates)).into()
            }),
        recorded: report
            .fees
            .recorded_usd
            .map_or_else(Default::default, |v| usd(Some(v)).into()),
        reference: report
            .fees
            .reference_usd
            .map_or_else(Default::default, |v| usd(Some(v)).into()),
        review_amount: report
            .fees
            .review_usd
            .map_or_else(String::new, |amount| {
                format!(
                    "{} · {}",
                    usd(Some(amount)),
                    super::view::record_count(Some(report.fees.review_records))
                )
            })
            .into(),
        unestimated: usage_details::unestimated_note(totals).into(),
        review_enabled: !config_error && !stale,
        error: error.into(),
    }
}

fn fill_plot(state: &mut OverviewData, main: &Main) {
    let report = main.displayed_report();
    let points = report.map_or(&[][..], |report| report.trend());
    let hours = report.map_or(&[][..], |report| &report.hourly[..]);
    state.has_hours = hours.len() == 24;
    state.hourly = state.has_hours && main.prefer_hours;
    if let Some(reason) = empty_trend(points, main.metric) {
        state.plot_empty = if main.surface.failed() {
            t::report_failure()
        } else if main.surface.pending() && main.displayed_report().is_none() {
            t::reading()
        } else {
            reason
        }
        .into();
        return;
    }
    let group = main.displayed_group();
    let bounds = main.displayed_dates();
    let (start, end) = bounds;
    let start = group.period_start(start.unwrap_or(points[0].date));
    let end = group.period_start(end.unwrap_or(points[points.len() - 1].date));
    let columns = if state.hourly {
        let date = bounds.0.unwrap_or(points[0].date);
        hours
            .iter()
            .map(|totals| {
                (totals.records > 0).then(|| crate::domain::DateBucket {
                    start: date,
                    end: date,
                    totals: totals.clone(),
                })
            })
            .collect()
    } else {
        period_buckets(points, group, bounds, 58)
    };
    let label_each = columns.len() <= 7;
    // A tie uses the latest bucket. A measured zero is inspectable, but not a peak.
    let best = columns
        .iter()
        .enumerate()
        .filter_map(|(index, bucket)| Some((main.metric.value(&bucket.as_ref()?.totals)?, index)))
        .max();
    let peak = best.map_or(0, |(value, _)| value);
    state.initial_index = best.map_or(-1, |(_, index)| index as i32);
    let axis = TrendAxis::new(main.metric, peak);
    let scale = axis.ceiling;
    state.unit = axis.unit.into();
    state.peak_label = main.metric.tick(peak).into();
    state.axis_labels = list(axis.labels.into_iter().map(Into::into).collect());
    state.plot_start = period_label(start, group).into();
    state.plot_end = if start == end {
        SharedString::default()
    } else {
        period_label(end, group).into()
    };
    state.bars = list(
        columns
            .into_iter()
            .enumerate()
            .map(|(offset, slot)| {
                if let Some(bucket) = slot {
                    let value = main.metric.value(&bucket.totals);
                    let (date, detail) = TrendBar {
                        start: bucket.start,
                        end: bucket.end,
                        value,
                    }
                    .tooltip(main.metric);
                    let date = if state.hourly {
                        hour_label(offset as u32)
                    } else {
                        date
                    };
                    let amount = match main.metric {
                        Metric::Records | Metric::Tokens => format_count(value.map(|n| n as u64)),
                        Metric::Cost | Metric::Cache => detail.clone(),
                    };
                    let detail = if main.metric == Metric::Cache && value.is_some() {
                        t::detail_input(&detail, sample_count(bucket.totals.cache_sample.input))
                    } else {
                        detail
                    };
                    let pinned = main.pinned.as_ref().is_some_and(|p| {
                        if state.hourly {
                            p.period.hour == Some(offset as u32)
                        } else {
                            p.period.hour.is_none()
                                && p.period.start >= bucket.start
                                && p.period.end <= bucket.end
                        }
                    });
                    if pinned {
                        state.initial_index = offset as i32;
                    }
                    return PlotBar {
                        unavailable: value.is_none(),
                        ratio: (value.unwrap_or(0) as f64 / scale.max(1) as f64) as f32,
                        present: true,
                        label: period_label(bucket.start, group).into(),
                        detail: format!("{date} · {detail}").into(),
                        interval: date.into(),
                        amount: amount.into(),
                        selected: peak > 0
                            && main.pinned.is_none()
                            && state.initial_index == offset as i32,
                        start_day: bucket.start.num_days_from_ce(),
                        end_day: bucket.end.num_days_from_ce(),
                    };
                }
                if !label_each {
                    return PlotBar::default();
                }
                let date = match group {
                    GroupBy::Day => start.checked_add_days(Days::new(offset as u64)),
                    GroupBy::Week => start.checked_add_days(Days::new(offset as u64 * 7)),
                    GroupBy::Month => start.checked_add_months(Months::new(offset as u32)),
                };
                PlotBar {
                    label: date.map_or_else(SharedString::default, |date| {
                        period_label(date, group).into()
                    }),
                    ..PlotBar::default()
                }
            })
            .collect(),
    );
}

fn calendar_month(main: &Main) -> NaiveDate {
    let (_, end) = main.displayed_dates();
    let recent = main
        .displayed_report()
        .and_then(|report| report.daily.last())
        .map(|point| point.date);
    let date = main.calendar_month.or(end).or(recent).unwrap_or_else(today);
    date.with_day(1).unwrap_or(date)
}

fn fill_calendar(state: &mut OverviewData, main: &Main) {
    let month = calendar_month(main);
    let (start, end) = main.displayed_dates();
    let points = main
        .displayed_report()
        .map_or(&[][..], |report| &report.daily[..]);
    let next = month.checked_add_months(Months::new(1));
    state.calendar_title = t::year_month(month.year(), month.month()).into();
    state.can_prev = month
        > start
            .or_else(|| points.first().map(|point| point.date))
            .unwrap_or_else(today);
    state.can_next = next.is_some_and(|next| {
        next <= end
            .or_else(|| points.last().map(|point| point.date))
            .unwrap_or_else(today)
    });
    let peak = points
        .iter()
        .filter(|point| point.date >= month && next.is_none_or(|date| point.date < date))
        .filter_map(|point| main.metric.value(&point.totals))
        .max()
        .unwrap_or(0)
        .max(1);
    let peak = if main.metric == Metric::Cache {
        FULL_RATE
    } else {
        peak
    };
    let mut cells = Vec::with_capacity(31);
    for (day, row, column) in super::view::month_cells(month) {
        let totals = points
            .binary_search_by_key(&day, |point| point.date)
            .ok()
            .map(|index| &points[index].totals)
            .filter(|totals| totals.records != 0);
        let usage = totals
            .and_then(|totals| main.metric.value(totals))
            .unwrap_or(0);
        cells.push(CalendarCell {
            column,
            row,
            label: day.day().to_string().into(),
            detail: format!(
                "{} · {}",
                day,
                totals.map_or_else(
                    || t::no_records().to_owned(),
                    |totals| main.metric.detail(totals)
                )
            )
            .into(),
            intensity: (usage as f64 / peak as f64) as f32,
            inside: start.is_none_or(|start| day >= start) && end.is_none_or(|end| day <= end),
            has_records: totals.is_some(),
            day: day.num_days_from_ce(),
        });
    }
    state.days = list(cells);
}

fn ranking_page(main: &Main, capacity: &RankingCapacity) -> (usize, usize, usize) {
    main.ranking_page(
        capacity.with_pager.max(1) as usize,
        capacity.without_pager.max(1) as usize,
    )
}

fn fill_ranking(state: &mut OverviewData, main: &Main, capacity: RankingCapacity) {
    // The report already orders both dimensions by descending Token count
    // and then by name. Other metrics need an index, never cloned rows.
    let rows = main.ranking_rows();
    let order = if main.metric == Metric::Tokens {
        None
    } else {
        let mut order: Vec<_> = (0..rows.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            main.metric
                .value(&rows[b].totals)
                .cmp(&main.metric.value(&rows[a].totals))
                .then_with(|| rows[a].name.cmp(&rows[b].name))
        });
        Some(order)
    };
    let ordered = |index: usize| &rows[order.as_ref().map_or(index, |v| v[index])];
    let (page, pages, page_size) = ranking_page(main, &capacity);
    if pages > 1 {
        state.page = t::page_of(page + 1, pages).into();
        state.can_back = page > 0;
        state.can_forward = page + 1 < pages;
    }
    let peak = if main.metric == Metric::Cache {
        FULL_RATE
    } else if rows.is_empty() {
        1
    } else {
        main.metric.value(&ordered(0).totals).unwrap_or(0).max(1)
    };
    state.ranks = list(
        (0..rows.len())
            .skip(page * page_size)
            .take(page_size)
            .map(|index| {
                let row = ordered(index);
                let title = if main.rank == Rank::Models {
                    model_name(&row.name)
                } else {
                    app_label(&row.name)
                };
                let usage = token_count(row.totals.total);
                let sample = row.totals.cache_sample;
                let note = if main.metric == Metric::Cache {
                    if sample.input == 0 {
                        t::no_valid_samples().to_owned()
                    } else {
                        t::valid_input(
                            sample_count(sample.input),
                            format_count(Some(sample.records)),
                        )
                    }
                } else if main.metric == Metric::Records {
                    format!("{usage} {}", t::tokens())
                } else if main.rank == Rank::Sources {
                    super::view::record_count(Some(row.totals.records))
                } else if row.totals.recorded_cost_records > 0 {
                    t::includes_logged().into()
                } else {
                    model_rates(&row.name).map_or_else(
                        || super::view::record_count(Some(row.totals.records)),
                        |rates| {
                            join_parts(
                                &label_value(t::input_short(), rate_label(rates.input)),
                                &label_value(t::output(), rate_label(rates.output)),
                            )
                        },
                    )
                };
                let cost = row
                    .totals
                    .estimated_usd
                    .map_or_else(|| "—".into(), |value| Metric::Cost.tick(value));
                let (primary, secondary) = match main.metric {
                    Metric::Tokens => (usage, cost),
                    Metric::Cost => (cost, usage),
                    Metric::Cache => (
                        cache_hit_rate(sample).unwrap_or_else(|| "—".into()),
                        if sample.input > 0 {
                            label_value(t::read_short(), sample_count(sample.read))
                        } else {
                            String::new()
                        },
                    ),
                    Metric::Records => (super::view::record_count(Some(row.totals.records)), cost),
                };
                let value = main.metric.value(&row.totals).unwrap_or(0);
                RankingRow {
                    key: row.name.as_str().into(),
                    selected: main.rank == Rank::Models && main.model.as_ref() == Some(&row.name),
                    title: title.into(),
                    note: note.into(),
                    primary: primary.into(),
                    secondary: secondary.into(),
                    ratio: (value as f64 / peak as f64) as f32,
                }
            })
            .collect(),
    );
}

#[cfg(test)]
mod surface_tests;

#[cfg(test)]
mod tests;
