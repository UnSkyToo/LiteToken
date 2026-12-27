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

use crate::app::{SettingsError, SyncStatus};
use crate::domain::{Source, Totals, app_label};
use crate::pricing::{model_rates, rate_label, usd};

use super::view::{
    FULL_RATE, TrendAxis, TrendBar, cache_hit_rate, date_text, empty_trend, format_count,
    hour_label, join_parts, label_value, model_name, period_label, review_price_note, sample_count,
    token_count, usage_summary,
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
        if let Some(&range) =
            [Range::Today, Range::Week, Range::Month, Range::All].get(index as usize)
        {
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
    window.on_filter_unpriced(usage_details::set_unpriced_only);
    window.on_show_usage_summary(usage_details::show_summary);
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
        slint_dialogs::show_settings(SettingsPage::Storage);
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
                let text = sync_details::view(ui, details.tool_index)?;
                let history = ui.backend.sync_history();
                Some(SyncDetailsView {
                    open: true,
                    tool_index: details.tool_index as i32,
                    tool_status: list(
                        Source::ALL
                            .into_iter()
                            .map(|source| {
                                ui.backend
                                    .source_sync(source)
                                    .1
                                    .as_ref()
                                    .map_or(t::never_checked(), sync_details::check_status)
                                    .into()
                            })
                            .collect(),
                    ),
                    tool_warning: list(
                        Source::ALL
                            .into_iter()
                            .map(|source| {
                                ui.backend
                                    .source_sync(source)
                                    .1
                                    .as_ref()
                                    .is_some_and(sync_details::has_warning)
                            })
                            .collect(),
                    ),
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
    if window.get_storage_open() {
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
    if window.get_storage_open() {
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
        settings_failed: ui.settings_error.is_some(),
        config_error: matches!(ui.sync, SyncStatus::ConfigError),
        analysis: super::analysis::view(ui),
        comparison: super::comparison::view(ui),
        period: match main.range {
            Range::Today => 0,
            Range::Week => 1,
            Range::Month => 2,
            Range::All => 3,
            Range::Dates(..) => -1,
        },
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
        status: sync_status::footer(&ui.sync, ui.settings_error, &main.surface, report).into(),
        hint: sync_status::empty_report(
            &main.surface,
            report,
            &ui.sync,
            source_index != 0 || model_index != 0,
            main.range == Range::All,
        ),
        activity: sync_status::check_caption(&ui.sync).into(),
        sync_warning: sync_status::warning(ui).into(),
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
    state.fees = fee_view(
        main,
        &ui.sync,
        ui.settings_error,
        ui.backend.codex_review_luna(),
    );
    (state, sources, models)
}

// Use the same raw counts as the overview. A partial or inconsistent
// breakdown must not be drawn as a complete 100% bar.
fn token_parts_view(totals: &Totals) -> (ModelRc<TokenPart>, SharedString, bool) {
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
    let mut rounded_sum = 0;
    let mut tiny_share = false;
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
                rounded_sum += tenths;
                part.share = if n > 0 && tenths == 0 {
                    tiny_share = true;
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
    let show_rounding = note.is_empty() && (tiny_share || rounded_sum != 1000);
    (list(parts), note.into(), show_rounding)
}

fn fee_view(
    main: &Main,
    sync: &SyncStatus,
    settings_error: Option<SettingsError>,
    saved_luna: bool,
) -> FeeView {
    let Some(shown) = main.report.as_ref() else {
        return FeeView::default();
    };
    let report = &shown.data;
    let totals = &report.totals;
    let cache = totals.cache_sample;
    let count = totals.records;
    let priced = totals.priced_records;
    let unpriced = count.saturating_sub(priced);
    let review_dates = report.fees.review_dates;
    let config_error = matches!(sync, SyncStatus::ConfigError);
    let stale = main.surface.failed();
    let error = if config_error {
        sync_status::settings_problem()
    } else if stale {
        t::pricing_stale().to_owned()
    } else if settings_error.is_some() {
        t::save_error().to_owned()
    } else {
        String::new()
    };
    let review_range = |range: Option<(NaiveDate, NaiveDate)>| {
        range.map_or_else(String::new, |(start, end)| {
            date_text((Some(start), Some(end)))
        })
    };
    let gaps: Vec<_> = report
        .fees
        .gaps
        .iter()
        .map(|gap| {
            let unknown = if gap.model.is_empty() {
                t::model_missing()
            } else {
                t::model_no_rate()
            };
            let reasons = [
                (unknown, gap.reasons.unknown_model),
                (t::tokens_missing(), gap.reasons.missing_counts),
                (t::tokens_conflict(), gap.reasons.invalid_counts),
                (t::rate_missing(), gap.reasons.missing_rate),
            ];
            let mut descriptions = vec![app_label(&gap.source).to_owned()];
            for (label, count) in reasons {
                if count != 0 {
                    descriptions.push(t::reason_count(label, format_count(Some(count))));
                }
            }
            FeeGapRow {
                title: model_name(&gap.model).into(),
                reason: descriptions.join(" · ").into(),
                count: super::view::row_count(gap.reasons.count()).into(),
            }
        })
        .collect();
    let (parts, composition_note, show_rounding) = token_parts_view(totals);
    FeeView {
        parts,
        composition_note,
        show_rounding,
        token_value: super::view::analysis_tokens(totals.total).into(),
        available: true,
        data_range: report
            .daily
            .first()
            .zip(report.daily.last())
            .map_or_else(String::new, |(start, end)| {
                t::data_range(date_text((Some(start.date), Some(end.date))))
            })
            .into(),
        coverage: if count == 0 {
            "—".into()
        } else {
            format!("{:.1}%", priced as f64 * 100.0 / count as f64).into()
        },
        priced_fraction: if count == 0 {
            0.0
        } else {
            (priced as f64 / count as f64).min(1.0) as f32
        },
        priced_note: t::priced_of(format_count(Some(priced)), format_count(Some(count))).into(),
        cache_coverage: if totals.records > 0 && cache.records == totals.records {
            super::view::row_count(cache.records)
        } else {
            t::valid_of(
                format_count(Some(cache.records)),
                format_count(Some(totals.records)),
            )
        }
        .into(),
        unpriced: format_count(Some(unpriced)).into(),
        has_unpriced_details: unpriced > 0,
        recorded: usd(report.fees.recorded_usd).into(),
        reference: usd(report.fees.reference_usd).into(),
        review_amount: report
            .fees
            .review_usd
            .map_or_else(String::new, |amount| {
                format!(
                    "{} · {}",
                    usd(Some(amount)),
                    super::view::row_count(report.fees.review_priced_records)
                )
            })
            .into(),
        gaps: list(gaps),
        review_range: review_range(review_dates).into(),
        review_luna: if stale || config_error {
            report.fees.review_luna
        } else {
            saved_luna
        },
        review_enabled: !config_error && !stale,
        review_updating: main.surface.pending() && report.fees.review_luna != saved_luna,
        error: error.into(),
    }
}

fn fill_plot(state: &mut OverviewData, main: &Main) {
    let report = main.displayed_report();
    let points = report.map_or(&[][..], |report| &report.series[..]);
    let hours = report.map_or(&[][..], |report| &report.hourly[..]);
    state.has_hours = hours.len() == 24;
    state.hourly = state.has_hours && main.prefer_hours;
    if let Some(reason) = empty_trend(points, main.metric) {
        state.plot_empty = if main.surface.failed() {
            t::report_failure()
        } else if main.surface.pending() && main.displayed_report().is_none() {
            t::loading_usage()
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
    let mut day = month;
    let weekday = month.weekday().num_days_from_monday();
    let mut cells = Vec::with_capacity(31);
    while day.month() == month.month() {
        let index = (weekday + day.day() - 1) as i32;
        let totals = points
            .binary_search_by_key(&day, |point| point.date)
            .ok()
            .map(|index| &points[index].totals)
            .filter(|totals| totals.records != 0);
        let usage = totals
            .and_then(|totals| main.metric.value(totals))
            .unwrap_or(0);
        cells.push(CalendarCell {
            column: index % 7,
            row: index / 7,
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
        let Some(next) = day.succ_opt() else {
            break;
        };
        day = next;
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
    let mut rows: Vec<_> = main.ranking_rows().iter().collect();
    rows.sort_unstable_by(|a, b| {
        main.metric
            .value(&b.totals)
            .cmp(&main.metric.value(&a.totals))
            .then_with(|| a.name.cmp(&b.name))
    });
    let (page, pages, page_size) = ranking_page(main, &capacity);
    let review_luna = main
        .displayed_report()
        .is_some_and(|report| report.fees.review_luna);
    if pages > 1 {
        state.page = t::page_of(page + 1, pages).into();
        state.can_back = page > 0;
        state.can_forward = page + 1 < pages;
    }
    let peak = rows
        .first()
        .and_then(|row| main.metric.value(&row.totals))
        .unwrap_or(0)
        .max(1);
    let peak = if main.metric == Metric::Cache {
        FULL_RATE
    } else {
        peak
    };
    state.ranks = list(
        rows.into_iter()
            .skip(page * page_size)
            .take(page_size)
            .map(|row| {
                let title = if main.rank == Rank::Models {
                    model_name(&row.name)
                } else {
                    app_label(&row.name)
                };
                let missing = row.totals.records.saturating_sub(row.totals.priced_records);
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
                } else if missing > 0 && row.totals.priced_records > 0 {
                    t::unpriced_count(format_count(Some(missing)))
                } else if main.metric == Metric::Records {
                    format!("{usage} {}", t::tokens())
                } else if main.rank == Rank::Sources || row.totals.estimated_usd.is_none() {
                    super::view::record_count(Some(row.totals.records))
                } else if row.totals.recorded_cost_records > 0 {
                    t::includes_logged().into()
                } else if let Some(note) = review_price_note(row, review_luna) {
                    note.into()
                } else {
                    model_rates(&row.name).map_or_else(
                        || super::view::record_count(Some(row.totals.records)),
                        |rates| {
                            join_parts(
                                &label_value(t::input_short(), rate_label(rates.input)),
                                &label_value(t::output_short(), rate_label(rates.output)),
                            )
                        },
                    )
                };
                let cost = row
                    .totals
                    .estimated_usd
                    .map_or_else(|| t::unpriced().into(), |value| Metric::Cost.tick(value));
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
                    Metric::Records => (super::view::row_count(row.totals.records), cost),
                };
                let value = main.metric.value(&row.totals).unwrap_or(0);
                RankingRow {
                    key: row.name.as_str().into(),
                    selected: main.rank == Rank::Models && main.model.as_ref() == Some(&row.name),
                    title: title.into(),
                    note: note.into(),
                    primary: primary.into(),
                    secondary: secondary.into(),
                    partial: missing > 0,
                    ratio: (value as f64 / peak as f64) as f32,
                }
            })
            .collect(),
    );
}

#[cfg(test)]
#[path = "slint_surface_tests.rs"]
mod surface_tests;

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{
        Key, Platform, PointerEventButton, WindowAdapter, WindowEvent, set_platform,
    };
    use slint::{LogicalPosition, PhysicalSize, PlatformError};

    use crate::app::Theme;

    use super::*;

    pub(super) struct OffscreenPlatform;

    thread_local! {
        pub(super) static COPIED: Cell<String> = const { Cell::new(String::new()) };
    }

    impl Platform for OffscreenPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }

        fn set_clipboard_text(&self, text: &str, clipboard: slint::platform::Clipboard) {
            if matches!(clipboard, slint::platform::Clipboard::DefaultClipboard) {
                COPIED.set(text.to_owned());
            }
        }
    }

    fn ranked(name: &str, tokens: u64, amount: Option<u128>) -> crate::domain::Breakdown {
        crate::domain::Breakdown {
            name: name.into(),
            totals: crate::domain::Totals {
                total: Some(tokens),
                estimated_usd: amount,
                records: 1,
                priced_records: u64::from(amount.is_some()),
                ..Default::default()
            },
        }
    }

    fn ranking(main: &Main, size: i32) -> OverviewData {
        let mut state = OverviewData {
            by_model: main.rank == Rank::Models,
            metric: main.metric,
            ..OverviewData::default()
        };
        fill_ranking(
            &mut state,
            main,
            RankingCapacity {
                with_pager: size,
                without_pager: size,
            },
        );
        state
    }

    #[test]
    fn ranking_switches_metric_without_changing_filters_or_rescaling_later_pages() {
        use crate::pricing::UNITS_PER_USD;
        use slint::Model;

        let mut main = Main::new();
        main.range = Range::Month;
        main.source = Some("codex".into());
        main.model = Some("A".into());
        let query = main.query();
        let mut b = ranked("B", 100_000, Some(8 * UNITS_PER_USD));
        b.totals.records = 4;
        let report = crate::domain::Report {
            models: vec![ranked("A", 1_000_000, Some(2 * UNITS_PER_USD)), b],
            ..Default::default()
        };
        main.apply_report(query.clone(), Box::new(report), Default::default());
        let first = |main: &Main| ranking(main, 1).ranks.row_data(0).unwrap();
        let a = first(&main);
        assert_eq!(a.key, "A");
        assert_eq!(a.primary, "100.0万");
        assert_eq!(a.secondary, "$2.00");
        main.rank_page = 1;
        assert_eq!(first(&main).ratio, 0.1);
        assert!(main.set_metric(Metric::Cost));
        assert_eq!(main.query(), query);
        let b = first(&main);
        assert_eq!(b.key, "B");
        assert_eq!(b.primary, "$8.00");
        assert_eq!(b.secondary, "10.0万");
        assert_eq!(b.note, "3 条未计价");
        assert_eq!(b.ratio, 1.0);
        main.rank_page = 1;
        assert!(!main.set_metric(Metric::Cost));
        assert_eq!(first(&main).key, "A");
        assert_eq!(first(&main).ratio, 0.25);
        assert!(main.set_metric(Metric::Records));
        let b = first(&main);
        assert_eq!(b.key, "B");
        assert_eq!(b.primary, "4 条");
        assert_eq!(b.secondary, "$8.00");
        assert_eq!(b.note, "3 条未计价");
        main.rank_page = 1;
        assert_eq!(first(&main).ratio, 0.25);
        assert!(main.set_metric(Metric::Tokens));
        assert_eq!(first(&main).key, "A");
        assert_eq!(main.query(), query);
    }

    #[test]
    fn ranking_orders_exact_amounts_then_names_and_keeps_zero_ahead_of_unknown() {
        use slint::Model;

        let mut main = Main::new();
        let report = crate::domain::Report {
            models: vec![
                ranked("A", 15, None),
                ranked("C", 14, Some(1)),
                ranked("B", 13, Some(1)),
                ranked("D", 12, Some(2)),
                ranked("E", 11, Some(0)),
            ],
            ..Default::default()
        };
        main.apply_report(Query::default(), Box::new(report), Default::default());
        main.set_metric(Metric::Cost);
        let rows: Vec<_> = ranking(&main, 5).ranks.iter().collect();
        let keys: Vec<_> = rows.iter().map(|row| row.key.as_str()).collect();
        assert_eq!(keys, ["D", "B", "C", "E", "A"]);
        assert_eq!(rows[0].primary, rows[1].primary);
        assert_eq!(rows[1].ratio, 0.5);
        assert_eq!(rows[3].primary, "$0.00");
        assert_eq!(rows[4].primary, "未计价");
        assert_eq!((rows[3].ratio, rows[4].ratio), (0.0, 0.0));
    }

    #[test]
    fn clicking_a_later_cost_page_uses_the_rendered_tool_key() {
        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let overview = Overview::new().unwrap();
        let window = overview.window();
        window.set_size(PhysicalSize::new(950, 610));
        let mut main = Main::new();
        main.rank = Rank::Sources;
        let report = crate::domain::Report {
            sources: vec![ranked("codex", 20, Some(1)), ranked("claude", 10, Some(2))],
            ..Default::default()
        };
        main.apply_report(Query::default(), Box::new(report), Default::default());
        main.set_metric(Metric::Cost);
        main.rank_page = 1;
        overview.set_data(ranking(&main, 1));
        let clicked = Rc::new(Cell::new(false));
        let result = clicked.clone();
        overview.on_select_rank_row(move |by_model, key| result.set(!by_model && key == "codex"));
        window.take_snapshot().unwrap();
        let position = LogicalPosition::new(775., 265.);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(clicked.get());
    }

    #[test]
    fn cache_ratio_uses_paired_counts_and_shows_coverage_of_all_records() {
        use crate::domain::{CacheSample, Report, Totals};

        let mut main = Main::new();
        let sync = SyncStatus::Finished(crate::app::SyncSummary::default());
        let report = Report {
            totals: Totals {
                records: 5,
                input: Some(1_000),
                cache_read: Some(300),
                cache_sample: CacheSample {
                    input: 400,
                    read: 250,
                    records: 2,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        main.apply_report(Query::default(), Box::new(report), Default::default());
        let view = fee_view(&main, &sync, None, false);
        let summary = usage_summary(main.displayed_report().map(|report| &report.totals));
        assert_eq!(summary.cache_rate, "62.5%");
        assert_eq!(summary.cache_records, "2");
        assert_eq!(view.cache_coverage, "有效 2 / 5 条");
        main.apply_report(Query::default(), Box::default(), Default::default());
        let empty = fee_view(&main, &sync, None, false);
        let summary = usage_summary(main.displayed_report().map(|report| &report.totals));
        assert_eq!(summary.cache_rate, "—");
        assert_eq!(empty.cache_coverage, "有效 0 / 0 条");
    }

    #[test]
    fn token_composition_reconciles_without_double_counting_or_filling_missing_data() {
        use slint::Model;
        let mut totals = Totals {
            records: 1,
            input: Some(90),
            fresh_input: Some(30),
            cache_read: Some(50),
            cache_write: Some(10),
            output: Some(10),
            total: Some(100),
            ..Default::default()
        };
        let (parts, note, rounding) = token_parts_view(&totals);
        assert!(note.is_empty() && !rounding);
        let thirds = Totals {
            records: 1,
            total: Some(3),
            input: Some(2),
            fresh_input: Some(1),
            output: Some(1),
            cache_read: Some(1),
            cache_write: Some(0),
            ..Default::default()
        };
        assert!(token_parts_view(&thirds).2);
        let shares: Vec<_> = parts.iter().map(|p| p.share.to_string()).collect();
        assert_eq!(shares, ["30.0%", "50.0%", "10.0%", "10.0%"]);
        assert_eq!(parts.row_data(1).unwrap().value, "50");
        totals.total = Some(101);
        let (parts, note, _) = token_parts_view(&totals);
        assert!(!note.is_empty() && parts.iter().all(|p| p.share == "—"));
        totals.total = Some(100);
        totals.cache_read = None;
        let (parts, note, _) = token_parts_view(&totals);
        assert!(!note.is_empty());
        assert_eq!(parts.row_data(1).unwrap().value, "—");
        totals.cache_read = Some(0);
        totals.fresh_input = Some(80);
        assert_eq!(
            token_parts_view(&totals).0.row_data(1).unwrap().share,
            "0.0%"
        );
        totals.input = Some(u64::MAX);
        totals.fresh_input = Some(u64::MAX);
        assert!(!token_parts_view(&totals).1.is_empty());
    }

    #[test]
    fn fee_coverage_reconciles_with_individual_gaps() {
        use crate::domain::{FeeDetails, FeeGap, Report, Totals, UnpricedCounts};
        use slint::Model;

        let mut main = Main::new();
        let reasons = UnpricedCounts {
            missing_counts: 1,
            ..Default::default()
        };
        let report = Report {
            totals: Totals {
                records: 3,
                priced_records: 2,
                estimated_usd: Some(0),
                unpriced: reasons.clone(),
                ..Default::default()
            },
            fees: FeeDetails {
                gaps: vec![FeeGap {
                    source: "codex".into(),
                    model: "gpt-5".into(),
                    reasons,
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        main.apply_report(Query::default(), Box::new(report), Default::default());
        let sync = SyncStatus::Finished(crate::app::SyncSummary::default());
        let view = fee_view(&main, &sync, None, false);
        assert_eq!(view.coverage, "66.7%");
        assert_eq!(view.priced_note, "已计价 2 / 3 条");
        assert_eq!(view.priced_fraction, 2. / 3.);
        assert_eq!(view.unpriced, "1");
        assert!(view.has_unpriced_details);
        assert_eq!(view.gaps.row_count(), 1);
        assert_eq!(view.gaps.row_data(0).unwrap().count, "1 条");
    }

    #[test]
    fn composition_rejects_stale_pricing_and_explains_unreadable_settings() {
        let mut main = Main::new();
        let mut previous = crate::domain::Report::default();
        previous.totals.estimated_usd = Some(crate::pricing::UNITS_PER_USD);
        previous.fees.reference_usd = previous.totals.estimated_usd;
        main.apply_report(Query::default(), Box::new(previous), Default::default());
        let broken = fee_view(&main, &SyncStatus::ConfigError, None, true);
        assert!(broken.available && !broken.review_enabled && !broken.review_luna);
        assert_eq!(broken.error.as_str(), sync_status::settings_problem());
        let sync = SyncStatus::Finished(crate::app::SyncSummary::default());
        main.surface.load = crate::ui::ReportLoad::Pending(1);
        let updating = fee_view(&main, &sync, None, true);
        assert!(updating.review_updating && updating.review_luna);
        main.surface.load = crate::ui::ReportLoad::Failed;
        let failed = fee_view(&main, &sync, None, true);
        assert!(!failed.review_luna && !failed.review_enabled && !failed.review_updating);
        assert_eq!(failed.reference, broken.reference);
        assert!(failed.error.as_str().contains("上次结果"));
    }

    #[test]
    fn calendar_skips_blank_days_but_pins_free_and_unpriced_usage() {
        use crate::domain::{Period, Report, Totals};
        use slint::Model;
        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let app = Overview::new().unwrap();
        let window = app.window();
        window.set_size(PhysicalSize::new(680, 620));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let drilled = Rc::new(Cell::new(None));
        let out = drilled.clone();
        app.on_pin_rank(move |a, b, _| out.set(Some((a, b))));
        let start = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap(); // Monday
        let mut main = Main::new();
        main.apply_report(
            Query {
                start: Some(start),
                end: Some(start + Days::new(8)),
                ..Default::default()
            },
            Box::new(Report {
                daily: [(0, Some(0)), (2, None)]
                    .into_iter()
                    .map(|(n, cost)| Period {
                        date: start + Days::new(n),
                        totals: Totals {
                            records: 1,
                            estimated_usd: cost,
                            priced_records: u64::from(cost.is_some()),
                            ..Default::default()
                        },
                    })
                    .collect(),
                ..Default::default()
            }),
            Default::default(),
        );
        main.set_metric(Metric::Cost);
        let mut data = OverviewData {
            calendar: true,
            metric: Metric::Cost,
            ..Default::default()
        };
        fill_calendar(&mut data, &main);
        let blank = data.days.row_data(1).unwrap();
        assert!(blank.inside && !blank.has_records && blank.detail.contains("无记录"));
        for pending in [false, true] {
            data.pending = pending;
            app.set_data(data.clone());
            window.take_snapshot().unwrap();
            for (n, x) in [78., 163., 248.].into_iter().enumerate() {
                press(window, x, 455.);
                let day = start.num_days_from_ce() + n as i32;
                assert_eq!(drilled.take(), (!pending && n != 1).then_some((day, day)));
            }
        }
    }

    #[test]
    fn long_trend_bar_uses_the_summed_value_and_full_drill_down_range() {
        use slint::Model;

        use crate::domain::{Period, Report, Totals};
        use crate::pricing::UNITS_PER_USD;

        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let app = Overview::new().unwrap();
        let window = app.window();
        window.set_size(PhysicalSize::new(680, 520));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let drilled = Rc::new(Cell::new(None));
        let out = drilled.clone();
        app.on_pin_rank(move |a, b, _| out.set(Some((a, b))));

        let start = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
        let next = start.succ_opt().unwrap();
        let end = start + Days::new(59);
        let mut main = Main::new();
        main.apply_report(
            Query {
                start: Some(start),
                end: Some(end),
                ..Query::default()
            },
            Box::new(Report {
                series: [
                    (start, 3),
                    (next, 5),
                    (start + Days::new(20), 1),
                    (start + Days::new(40), 2),
                    (end, 7),
                ]
                .into_iter()
                .map(|(date, count)| Period {
                    date,
                    totals: Totals {
                        records: count,
                        total: Some(count),
                        estimated_usd: Some(u128::from(count) * UNITS_PER_USD),
                        ..Totals::default()
                    },
                })
                .collect(),
                ..Report::default()
            }),
            Default::default(),
        );

        for (metric, value, peak) in [
            (Metric::Tokens, "8 Token", "8"),
            (Metric::Records, "8 条记录", "8"),
            (Metric::Cost, "$8.00", "$8.00"),
        ] {
            main.metric = metric;
            let mut state = OverviewData::default();
            fill_plot(&mut state, &main);
            assert_eq!(state.bars.row_count(), 58);
            assert_eq!(state.peak_label.as_str(), peak);
            let first = state.bars.row_data(0).unwrap();
            assert_eq!(
                (first.start_day, first.end_day),
                (start.num_days_from_ce(), next.num_days_from_ce())
            );
            assert_eq!(
                first.detail.as_str(),
                format!("2026-10-10 至 2026-10-11 · {value}")
            );
            assert_eq!(first.ratio, 1.0);
            assert!(first.selected);
            assert!(!state.bars.row_data(57).unwrap().selected);
            // Edge tooltips must stay within the plot and leave drilling intact.
            state.metric = metric;
            state.unit = metric.unit().into();
            app.set_data(state);
            window.take_snapshot().unwrap();
            if metric == Metric::Tokens {
                window.dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(320., 362.),
                    delta_x: 0.,
                    delta_y: -160.,
                });
                window.take_snapshot().unwrap();
            }
            for (x, range, edge) in [
                (108., Some((start, next)), "first"),
                (374., None, "empty"),
                (639., Some((end, end)), "last"),
            ] {
                window.dispatch_event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, 320.),
                });
                capture_window(window, &format!("dense-{}-{edge}", metric.unit()));
                if range.is_none() {
                    // Scan the date strip independently of the font's exact glyph widths.
                    let frame = window.take_snapshot().unwrap();
                    for left in [104, 248, 426, 570] {
                        let visible = frame
                            .as_slice()
                            .chunks_exact(frame.width() as usize)
                            .skip(388)
                            .take(19)
                            .any(|row| row[left..left + 74].iter().any(|p| p.r < 175));
                        assert!(visible, "missing date tick near x={left}");
                    }
                }
                press(window, x, 320.);
                assert_eq!(
                    drilled.take(),
                    range.map(|(a, b)| (a.num_days_from_ce(), b.num_days_from_ce()))
                );
            }
        }
    }

    pub(super) fn capture_window(window: &slint::Window, name: &str) {
        let rgb = window.take_snapshot().unwrap();
        assert_eq!(rgb.width(), window.size().width);
        if let Some(path) = std::env::var_os("LITETOKEN_UI_FIXTURES") {
            let mut ppm = format!("P6\n{} {}\n255\n", rgb.width(), rgb.height()).into_bytes();
            for c in rgb.as_slice() {
                ppm.extend([c.r, c.g, c.b]);
            }
            std::fs::write(
                std::path::PathBuf::from(path).join(format!("{name}.ppm")),
                ppm,
            )
            .unwrap();
        }
    }

    pub(super) fn press(window: &slint::Window, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
    }

    #[test]
    fn hourly_scale_and_sync_marker_preserve_all_slots_and_navigation() {
        use crate::domain::{CacheSample, Period, Report};
        use slint::Model;

        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let app = Overview::new().unwrap();
        let window = app.window();
        window.set_size(PhysicalSize::new(1120, 664));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let date = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let mut hours = vec![Totals::default(); 24];
        for (h, value) in [
            (1, 2375),
            (9, 7682),
            (10, 89862),
            (11, 104640),
            (12, 99420),
            (13, 1860),
            (14, 3674),
        ] {
            hours[h].total = Some(value * 1000);
            hours[h].records = 1;
        }
        let totals = Totals {
            total: Some(309_513_000),
            records: 1377,
            priced_records: 1377,
            fresh_input: Some(7_412_000),
            output: Some(466_000),
            input: Some(309_047_000),
            cache_read: Some(301_635_000),
            cache_write: Some(0),
            cache_sample: CacheSample {
                records: 1377,
                input: 309_047_000,
                read: 301_635_000,
            },
            estimated_usd: Some(174_148_000_000_000),
            ..Default::default()
        };
        assert_eq!(
            hours.iter().filter_map(|h| h.total).sum::<u64>(),
            totals.total.unwrap()
        );
        let report = Report {
            series: vec![Period {
                date,
                totals: totals.clone(),
            }],
            totals: totals.clone(),
            hourly: hours,
            models: vec![
                ranked("gpt-6.3-astra", 296_000_000, Some(173_864_000_000_000)),
                ranked("gpt-5.6-luna", 10_703_000, Some(284_000_000_000)),
                ranked("codex-auto-review", 2_810_000, Some(0)),
            ],
            ..Default::default()
        };
        let mut main = Main::new();
        main.apply_report(
            Query {
                start: Some(date),
                end: Some(date),
                ..Default::default()
            },
            Box::new(report),
            Default::default(),
        );
        let mut data = OverviewData {
            by_model: true,
            summary: usage_summary(Some(&totals)),
            range_caption: date.to_string().into(),
            sources: list(vec!["全部工具".into()]),
            models: list(vec!["全部模型".into()]),
            check_label: "14:35".into(),
            check_minute: 14 * 60 + 35,
            status: "最近检查 12-23 14:35 · 跳过 53 条".into(),
            comparison: ChangeView {
                sync_issue: true,
                sync_tool: 2,
                tokens: ChangeMetric {
                    summary: "暂无法比较".into(),
                    reason: "OpenCode · 同步跳过 53 条记录".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        fill_plot(&mut data, &main);
        fill_ranking(&mut data, &main, app.get_rank_capacity());
        assert_eq!(data.bars.row_count(), 24);
        assert!(data.bars.row_data(11).unwrap().selected);
        assert_eq!(data.bars.row_data(11).unwrap().ratio, 0.872);
        assert_eq!(data.initial_index, 11);
        assert_eq!(data.bars.row_data(11).unwrap().amount, "104,640,000");
        assert_eq!(data.summary.cache_rate, "97.6%");
        assert_eq!(data.summary.spent, "$174.15");
        assert_eq!(data.summary.total, "3.1");
        app.set_data(data);
        let clicked = Rc::new(Cell::new(-1));
        let output = clicked.clone();
        app.on_drill_hour(move |h| output.set(h));
        let output = clicked.clone();
        app.on_pin_rank(move |_, _, hour| output.set(hour));
        capture_window(window, "today");
        window.set_size(PhysicalSize::new(
            app.get_initial_width() as u32,
            app.get_initial_height() as u32,
        ));
        capture_window(window, "today-default");
        window.set_size(PhysicalSize::new(1120, 664));
        window.take_snapshot().unwrap();
        press(window, 618., 591.);
        assert_eq!(clicked.replace(-1), 11);
        press(window, 375., 395.);
        assert_eq!(clicked.replace(-1), 11);
        window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(447., 398.),
        });
        window.take_snapshot().unwrap();
        window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(618., 591.),
        });
        capture_window(window, "today-reading");
        press(window, 618., 591.);
        assert_eq!(clicked.replace(-1), 14);
        press(window, 447., 403.);
        assert_eq!(clicked.replace(-1), 14);
        window.dispatch_event(WindowEvent::PointerExited);
        window.set_size(PhysicalSize::new(760, 520));
        capture_window(window, "today-split-small");
        assert_eq!(app.get_rank_capacity().without_pager, 4);
        window.set_size(PhysicalSize::new(680, 520));
        capture_window(window, "today-compact");
    }

    #[test]
    fn dashboard_and_tray_share_metrics_and_keep_navigation_actions() {
        use crate::domain::{CacheSample, Period, Report, Totals};
        use crate::pricing::UNITS_PER_USD;
        use crate::ui::{Quick, slint_quick};
        use slint::Model;

        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let app = Overview::new().unwrap();
        let tray = QuickPanel::new().unwrap();
        let window = app.window();
        window.set_size(PhysicalSize::new(1120, 664));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let volumes = [148, 205, 127, 316, 174, 96, 182];
        let start = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let mut main = Main::new();
        let daily: Vec<_> = volumes
            .iter()
            .enumerate()
            .map(|(i, n)| Period {
                date: start + Days::new(i as u64),
                totals: Totals {
                    records: [4, 5, 2, 7, 4, 2, 4][i],
                    total: Some(n * 1_000),
                    ..Default::default()
                },
            })
            .collect();
        let report = Report {
            totals: Totals {
                total: Some(1_248_000),
                records: 28,
                priced_records: 28,
                estimated_usd: Some(1280 * UNITS_PER_USD / 100),
                input: Some(1_060_600),
                fresh_input: Some(362_300),
                output: Some(187_400),
                cache_read: Some(636_300),
                cache_write: Some(62_000),
                cache_sample: CacheSample {
                    records: 28,
                    input: 1_060_600,
                    read: 636_300,
                },
                ..Default::default()
            },
            series: daily.clone(),
            daily,
            fees: crate::domain::FeeDetails {
                reference_usd: Some(1_280 * UNITS_PER_USD / 100),
                ..Default::default()
            },
            models: [
                ("gpt-5.4", 532, 420, 8),
                ("claude-sonnet-4-6", 382, 660, 10),
                ("gemini-3-pro", 226, 170, 6),
                ("deepseek-v3.2", 108, 30, 4),
            ]
            .map(|(model, tokens, cents, count)| {
                let mut row = ranked(model, tokens * 1000, Some(cents * UNITS_PER_USD / 100));
                row.totals.records = count;
                row.totals.priced_records = count;
                row
            })
            .to_vec(),
            ..Default::default()
        };
        main.apply_report(
            Query {
                start: Some(start),
                end: Some(start + Days::new(6)),
                ..Default::default()
            },
            Box::new(report),
            Default::default(),
        );
        let mut data = OverviewData {
            by_model: true,
            period: 1,
            range_caption: "2026-12-15  —  2026-12-21".into(),
            unit: "Token".into(),
            status: "最近检查 12-21 14:32 · 数据覆盖 2026-12-15  —  2026-12-21".into(),
            summary: usage_summary(main.displayed_report().map(|report| &report.totals)),
            sources: list(vec!["全部工具".into()]),
            models: list(vec!["全部模型".into()]),
            comparison: ChangeView {
                tokens: ChangeMetric {
                    summary: "+20.8万  ·  +20.0%".into(),
                    models: list(vec![ChangeItem {
                        title: "gpt-5.4".into(),
                        brief: "+16.4万".into(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                records: ChangeMetric {
                    summary: "+8  ·  +40.0%".into(),
                    models: list(vec![ChangeItem {
                        title: "claude-sonnet-4-6".into(),
                        brief: "+6".into(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                cost: ChangeMetric {
                    summary: "+$2.40  ·  +23.1%".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        data.fees = fee_view(
            &main,
            &SyncStatus::Finished(Default::default()),
            None,
            false,
        );
        fill_plot(&mut data, &main);
        fill_ranking(&mut data, &main, app.get_rank_capacity());
        app.set_data(data.clone());
        let metric = Rc::new(Cell::new(None));
        let target = metric.clone();
        app.on_select_metric(move |value| target.set(Some(value)));
        let target = metric.clone();
        tray.on_select_metric(move |value| target.set(Some(value)));
        capture_window(window, "dashboard");
        window.set_size(PhysicalSize::new(
            app.get_initial_width() as u32,
            app.get_initial_height() as u32,
        ));
        capture_window(window, "dashboard-default");
        if std::env::var_os("LITETOKEN_UI_FIXTURES").is_some() {
            use crate::app::{SyncCompletion, SyncMode, SyncRun, SyncStep, SyncSummary};
            let started = std::time::Instant::now();
            let run = SyncRun {
                mode: SyncMode::Manual,
                full: true,
                started,
                previous: Some(Duration::from_secs(10)),
            };
            let progress = |step, changes, run| SyncStatus::Progress { run, step, changes };
            let files = SyncStep::Reading {
                source: Source::Codex,
                files: 324,
                total: Some(512),
            };
            let mut scan = data.clone();
            scan.busy = true;
            scan.status = "".into();
            app.set_data(scan);
            for (name, stage, seconds) in [
                ("sync-manual", progress(files, 18, run), 4),
                (
                    "sync-auto",
                    progress(
                        SyncStep::Reading {
                            source: Source::OpenCode,
                            files: 0,
                            total: None,
                        },
                        24,
                        SyncRun {
                            mode: SyncMode::Automatic,
                            full: false,
                            ..run
                        },
                    ),
                    6,
                ),
                ("sync-rollup", progress(SyncStep::Rollups, 36, run), 9),
            ] {
                app.set_sync_feedback(
                    sync_status::feedback(&stage, started + Duration::from_secs(seconds)).0,
                );
                capture_window(window, name);
            }
            app.set_data(data.clone());
            let ended = started + Duration::from_secs(11);
            let result = SyncStatus::Finished(SyncSummary {
                completion: Some(SyncCompletion {
                    run,
                    ended,
                    changes: 36,
                }),
                found: true,
                files: 512,
                ..Default::default()
            });
            app.set_sync_feedback(sync_status::feedback(&result, ended).0);
            capture_window(window, "sync-receipt");
            app.set_sync_feedback(SyncFeedback::default());
        }
        window.set_size(PhysicalSize::new(1120, 664));
        window.take_snapshot().unwrap();
        for (x, y, expected) in [
            (425., 130., Some(Metric::Cost)),
            (729., 130., Some(Metric::Records)),
            (110., 130., Some(Metric::Tokens)),
            (966., 130., Some(Metric::Cache)),
        ] {
            press(window, x, y);
            assert_eq!(metric.take(), expected);
        }
        press(window, 100., 643.);
        assert!(app.get_comparison_open());
        app.invoke_reset_analysis();
        let navigated = Rc::new(Cell::new(-1));
        let target = navigated.clone();
        app.on_analysis_action(move |action| target.set(action));
        let target = navigated.clone();
        app.on_show_usage(move |only| target.set(if only { 2 } else { 1 }));
        press(window, 117., 24.);
        assert_eq!(navigated.get(), 0);
        press(window, 184., 24.);
        assert_eq!(navigated.get(), 1);
        window.dispatch_event(WindowEvent::PointerExited);
        main.set_metric(Metric::Records);
        let mut records = OverviewData {
            metric: main.metric,
            unit: main.metric.unit().into(),
            ..data.clone()
        };
        fill_plot(&mut records, &main);
        fill_ranking(&mut records, &main, app.get_rank_capacity());
        assert_eq!(records.peak_label, "7");
        assert_eq!(records.ranks.row_data(0).unwrap().primary, "10 条");
        main.calendar_month = Some(start);
        fill_calendar(&mut records, &main);
        assert_eq!(
            records.days.row_data(17).unwrap().detail,
            "2026-12-18 · 7 条记录"
        );
        app.set_data(records);
        capture_window(window, "dashboard-records");
        app.set_data(data.clone());
        app.global::<Appearance>().set_dark(true);
        capture_window(window, "dashboard-dark");
        window.set_size(PhysicalSize::new(680, 520));
        capture_window(window, "dashboard-narrow");
        data.comparison.tokens.reason = "部分日期没有记录，无法确认数据覆盖".into();
        data.comparison.tokens.summary = "暂无法比较".into();
        data.metric = Metric::Cost;
        data.comparison.cost.reason = "部分记录未计价，仅列已计价小计".into();
        data.comparison.cost.summary = "暂无法比较".into();
        data.calendar = true;
        data.unit = "USD".into();
        main.set_metric(Metric::Cost);
        main.calendar_month = Some(start);
        fill_calendar(&mut data, &main);
        app.set_data(data.clone());
        capture_window(window, "calendar-narrow");

        let quick = tray.window();
        quick.set_size(PhysicalSize::new(344, 436));
        quick.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let mut panel = slint_quick::report_view(&Quick {
            surface: Surface::default(),
            range: Range::Week,
            metric: Metric::Tokens,
            report: main.report.take(),
        });
        assert_eq!(panel.summary, data.summary);
        assert_eq!(panel.summary.cache_rate, "60.0%");
        panel.activity = "14:32 已检查".into();
        tray.set_data(panel);
        capture_window(quick, "tray");
        for (x, y, expected) in [
            (251., 121., Metric::Cost),
            (70., 181., Metric::Records),
            (80., 121., Metric::Tokens),
        ] {
            press(quick, x, y);
            assert_eq!(metric.take(), Some(expected));
        }
        quick.dispatch_event(WindowEvent::PointerExited);
        tray.global::<Appearance>().set_dark(true);
        capture_window(quick, "tray-dark");
        quick.set_size(PhysicalSize::new(250, 250));
        capture_window(quick, "tray-small");
    }

    #[test]
    fn comparison_and_analysis_pages_support_drill_down_and_keyboard_exit() {
        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let app = Overview::new().unwrap();
        let window = app.window();
        window.set_size(PhysicalSize::new(950, 610));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let escape = || {
            let text: SharedString = Key::Escape.into();
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        };
        let capture = |name: &str| capture_window(window, name);
        let entry = ChangeItem {
            title: "Claude Sonnet".into(),
            key: "claude-sonnet-4-6".into(),
            can_browse: true,
            brief: "+$8.00".into(),
            previous: "$4.00".into(),
            current: "$12.00".into(),
            change: "+$8.00".into(),
            increase: true,
            magnitude: 1.,
        };
        let metric = ChangeMetric {
            summary: "+$6.00  ·  +100.0%".into(),
            relative: "+100.0%".into(),
            net: "+$6.00".into(),
            value: "$12.00".into(),
            baseline: "$6.00".into(),
            coverage: "计价覆盖  本期 120/120 条  ·  上期 100/100 条".into(),
            models: list(vec![
                entry,
                ChangeItem {
                    title: "GPT".into(),
                    previous: "$2.00".into(),
                    current: "$0.00".into(),
                    change: "−$2.00".into(),
                    magnitude: 0.25,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let mut data = OverviewData {
            metric: Metric::Cost,
            summary: UsageSummary {
                total: "100.0".into(),
                total_unit: "万".into(),
                spent: "$12.00".into(),
                records: "120".into(),
                price_note: "按 API 参考价估算".into(),
                cache_records: "110".into(),
                cache_rate: "75.0%".into(),
                input: "23.0万".into(),
                output: "4.0万".into(),
                cache_read: "69.0万".into(),
                cache_write: "4.0万".into(),
                ..Default::default()
            },
            range_caption: "2026-12-09  —  2026-12-15".into(),
            by_model: true,
            comparison: ChangeView {
                scope: "全部工具  ·  全部模型".into(),
                current: "2026-12-09 00:00  –  2026-12-15 14:00".into(),
                previous: "2026-12-02 00:00  –  2026-12-08 14:00".into(),
                tokens: ChangeMetric {
                    summary: "+20.0万 Token  ·  +25.0%".into(),
                    ..Default::default()
                },
                cost: metric,
                ..Default::default()
            },
            ..Default::default()
        };
        app.set_data(data.clone());
        capture("overview");
        click(390., 590.);
        capture("comparison");
        assert!(app.get_comparison_open());
        let browsed = Rc::new(Cell::new(false));
        let target = browsed.clone();
        app.on_browse_change(move |model, key, cost| {
            target.set(model && key == "claude-sonnet-4-6" && cost);
        });
        click(210., 253.);
        capture("change-expanded");
        click(420., 354.);
        assert!(browsed.get());
        escape();
        assert!(!app.get_comparison_open());
        app.set_file_data(DataView {
            size: "12.45 MiB".into(),
            summary: "近 7 天 · 全部工具 · 全部模型".into(),
            details: "近 7 天 · 全部工具 · 全部模型".into(),
            shared_scope: true,
            ..Default::default()
        });
        app.set_settings_page(SettingsPage::Storage);
        app.invoke_open_editor(EditorKind::Settings);
        let export = Rc::new(Cell::new(None));
        let pressed = export.clone();
        app.on_data_action(move |kind| pressed.set(Some(kind)));
        capture("files");
        click(840., 425.);
        assert_eq!(export.get(), Some(DataAction::ExportSummary));
        escape();
        assert!(!app.get_editor_open());
        let action = Rc::new(Cell::new(-1));
        let pressed = action.clone();
        app.on_analysis_action(move |index| pressed.set(index));
        data.analysis = AnalysisView {
            open: true,
            scope: "2026-12-09 — 2026-12-15 · 全部工具 · 全部模型".into(),
            summary: UsageSummary {
                total: "100.0万".into(), spent: "$12.00".into(), records: "70".into(),
                price_note: "按 API 参考价估算".into(), cache_rate: "85.7%".into(), cache_records: "70".into(), ..Default::default()
            },
            group_note: "7 个会话分组".into(),
            share: "72.0%".into(),
            share_note: "72.0万 / 100.0万".into(),
            rows: list(
                (1..=7)
                    .map(|i| AnalysisLine {
                        title: match i {
                            1 => "优化 Token 统计性能和 Windows 含中文路径下的会话导入与历史用量归属核对".into(),
                            2 | 3 => "按周对比费用".into(),
                            _ => format!("会话 · 12ab34c{i}").into(),
                        },
                        short_id: if i <= 3 { format!("12ab34c{i}").into() } else { Default::default() },
                        description: "Claude Code · 10 条 · 首次 2026-12-10 11:35".into(),
                        last_date: "2026-12-15".into(),
                        last_time: format!("14:35:0{}", 7 - i).into(),
                        tokens: "10.0万".into(),
                        cost: "$1.00".into(),
                        enabled: true,
                        ..Default::default()
                    })
                    .collect(),
            ),
            page: "7 项".into(),
            ..Default::default()
        };
        app.set_data(data.clone());
        capture("analysis");
        click(220., 280.);
        assert_eq!(action.get(), 10);
        escape();
        assert_eq!(action.get(), 2);
        window.set_size(PhysicalSize::new(680, 520));
        capture("analysis-narrow");
        click(422., 205.);
        assert_eq!(action.get(), -6);
        let long = r"C:\开发工作区\桌面应用\内部工具\统计与计费\带有空格的 Windows 路径\历史数据\导入测试\示例项目\客户端";
        let mut dirs = data.clone();
        dirs.analysis.directory = true;
        dirs.analysis.group_note = "6 个目录分组".into();
        dirs.analysis.summary.records = "60".into();
        dirs.analysis.summary.cache_records = "60".into();
        dirs.analysis.can_infer = true;
        dirs.analysis.include_inferred = true;
        dirs.analysis.include_agents = true;
        dirs.analysis.review_button = "人工确认 (2)".into();
        dirs.analysis.share = "90.0%".into();
        dirs.analysis.share_note = "90.0万 / 100.0万".into();
        dirs.analysis.coverage =
            "直接确认 55.0万  ·  按会话推断 10.0万  ·  按轮次推断 15.0万  ·  子代理启动目录推断 10.0万 Token".into();
        dirs.analysis.rows = list(
            [
                r"C:\开发工作区\工具箱",
                r"D:\项目归档\工具箱",
                long,
                r"\\storage\开发\服务端",
                "工作目录 · 81735c41",
                "未归属",
            ]
            .into_iter()
            .enumerate()
            .map(|(i, name)| AnalysisLine {
                title: name.into(),
                inferred: matches!(i, 0 | 2 | 3),
                evidence: match i {
                    0 => "推断 · 会话 3",
                    2 => "按轮次推断",
                    3 => "子代理启动目录推断",
                    5 => "",
                    _ => "直接确认",
                }
                .into(),
                description: "Codex CLI · 10 条 · 首次 2026-12-10 11:35".into(),
                last_date: "2026-12-15".into(),
                last_time: "14:35:00".into(),
                tokens: ["40.0万", "20.0万", "15.0万", "10.0万", "5.0万", "10.0万"][i].into(),
                cost: ["$4.80", "$2.40", "$1.80", "$1.20", "$0.60", "$1.20"][i].into(),
                enabled: true,
                ..Default::default()
            })
            .collect(),
        );
        dirs.analysis.page = "6 项".into();
        app.set_data(dirs.clone());
        capture("directories");
        action.set(0);
        click(422., 205.);
        assert_eq!(action.get(), -6);
        click(114., 492.);
        assert_eq!(action.get(), -2);
        action.set(0);
        click(28., 492.);
        assert_eq!(action.get(), -1);
        click(180., 252.);
        assert_eq!(action.get(), 10);
        dirs.analysis.extra_coverage =
            "历史继承推断 6.0万  ·  父子目录一致推断 2.0万  ·  人工确认 2.0万 Token".into();
        dirs.analysis.coverage = "直接确认 45.0万  ·  按会话推断 10.0万  ·  按轮次推断 15.0万  ·  子代理启动目录推断 10.0万 Token".into();
        app.set_data(dirs.clone());
        capture("lineage");
        click(210., 205.);
        assert_eq!(action.get(), -3);
        dirs.analysis = AnalysisView {
            open: true,
            reviewing: true,
            directory: true,
            can_back: true,
            parent_title: "人工确认工作目录".into(),
            scope: "Codex · 全部历史和模型 · 按父会话核对，不受主窗口筛选影响".into(),
            review_title: "2 个会话待确认 · 共 3 个会话".into(),
            coverage: "原始日志缺失。子代理启动目录仅供参考，请确认父会话全程使用了此目录。".into(),
            rows: list(
                [long, r"C:\开发 目录\客户端", r"D:\项目归档\工具箱"]
                    .iter()
                    .enumerate()
                    .map(|(i, path)| AnalysisLine {
                        title: (*path).into(),
                        description: format!(
                            "会话 · abcdef0{i}  ·  2026-12-02 15:00 至 2026-12-03 12:00"
                        )
                        .into(),
                        tokens: "12 条".into(),
                        cost: "2 个子代理".into(),
                        enabled: true,
                        evidence: if i == 2 { "已确认" } else { "待核对" }.into(),
                        inferred: i != 2,
                        ..Default::default()
                    })
                    .collect(),
            ),
            page: "3 项".into(),
            ..Default::default()
        };
        app.set_data(dirs.clone());
        capture("review-list");
        click(180., 272.);
        assert_eq!(action.get(), 10);
        dirs.analysis.deciding = true;
        dirs.analysis.decision = "确认此目录".into();
        dirs.analysis.directory_path = long.into();
        dirs.analysis.review_title = "12 条历史用量  ·  2 个子代理提供线索".into();
        dirs.analysis.page = Default::default();
        dirs.analysis.rows = list(vec![AnalysisLine {
            title: long.into(),
            description: "会话 · abcdef00  ·  2026-12-02 15:00 至 2026-12-03 12:00".into(),
            tokens: "12 条".into(),
            cost: "2 个子代理".into(),
            evidence: "待核对".into(),
            inferred: true,
            ..Default::default()
        }]);
        app.set_data(dirs);
        capture("review-detail");
        click(605., 476.);
        assert_eq!(action.get(), -4);
        click(510., 476.);
        assert_eq!(action.get(), -5);
        data.analysis.sort = GroupSort::Recent;
        data.analysis.can_back = true;
        data.analysis.can_name = true;
        data.analysis.parent_title = "客户端".into();
        data.analysis.directory_path = long.into();
        data.analysis.summary.total = "15.0万".into();
        data.analysis.summary.spent = "$1.80".into();
        data.analysis.summary.records = "10".into();
        data.analysis.summary.cache_records = "10".into();
        data.analysis.group_note = "1 个会话分组".into();
        data.analysis.share = "".into();
        data.analysis.share_note = "".into();
        data.analysis.coverage = "直接确认 0  ·  按轮次推断 15.0万 Token".into();
        data.analysis.rows = list(vec![AnalysisLine {
            title: "核对导入结果".into(),
            share: 1.,
            description: "Codex CLI · 10 条 · 首次 2026-12-10 11:35".into(),
            last_date: "2026-12-15".into(),
            last_time: "14:35:00".into(),
            tokens: "15.0万".into(),
            cost: "$1.80".into(),
            evidence: "按轮次推断".into(),
            inferred: true,
            enabled: true,
            short_id: "12ab34c1".into(),
        }]);
        data.analysis.page = "1 项".into();
        app.set_data(data);
        capture("directory-sessions");
        click(422., 275.);
        assert_eq!(action.get(), -6);
        click(614., 232.);
        assert_eq!(COPIED.take(), long);
        click(59., 76.);
        assert_eq!(action.get(), 1);
    }

    #[test]
    fn sync_details_only_restore_toolbar_focus_for_keyboard_navigation() {
        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let overview = Overview::new().unwrap();
        let window = overview.window();
        window.set_size(PhysicalSize::new(950, 610));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let weak = overview.as_weak();
        overview.on_sync_details(move || {
            weak.upgrade()
                .unwrap()
                .set_sync_details_view(SyncDetailsView {
                    open: true,
                    ..SyncDetailsView::default()
                });
        });
        let weak = overview.as_weak();
        overview.on_close_sync_details(move || {
            weak.upgrade()
                .unwrap()
                .set_sync_details_view(SyncDetailsView::default());
        });

        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let press = |key: Key| {
            let text: SharedString = key.into();
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        };
        let has_focus_ring = || {
            let pixels = window.take_snapshot().unwrap();
            // Sample the straight section of the sync button's focus ring.
            let pixel = pixels.as_slice()[(8 * pixels.width() + 785) as usize];
            let accent = overview.global::<Appearance>().get_accent();
            (pixel.r, pixel.g, pixel.b) == (accent.red(), accent.green(), accent.blue())
        };
        let assert_closed = |focused| {
            assert!(!overview.get_sync_details_view().open);
            assert_eq!(has_focus_ring(), focused);
        };

        for (x, y) in [(898., 81.), (12., 80.)] {
            click(785., 26.);
            assert!(overview.get_sync_details_view().open);
            window.take_snapshot().unwrap();
            click(x, y);
            assert_closed(false);
        }
        click(785., 26.);
        window.take_snapshot().unwrap();
        press(Key::Escape);
        assert_closed(false);

        for _ in 0..64 {
            if has_focus_ring() {
                break;
            }
            press(Key::Tab);
        }
        assert!(has_focus_ring());
        press(Key::Return);
        assert!(overview.get_sync_details_view().open);
        window.take_snapshot().unwrap();
        press(Key::Escape);
        assert_closed(true);

        press(Key::Return);
        window.take_snapshot().unwrap();
        click(898., 81.);
        assert_closed(false);
    }

    #[test]
    fn overview_and_tray_use_the_same_palette_in_light_dark_and_high_contrast() {
        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let overview = Overview::new().unwrap();
        overview.window().set_size(PhysicalSize::new(950, 610));
        overview.set_data(OverviewData {
            bars: list(vec![PlotBar {
                ratio: 0.7,
                present: true,
                selected: true,
                ..PlotBar::default()
            }]),
            ..OverviewData::default()
        });
        let tray = QuickPanel::new().unwrap();
        tray.window().set_size(PhysicalSize::new(344, 436));
        tray.set_data(QuickData {
            bars: list(vec![QuickBar {
                ratio: 0.7,
                present: true,
                ..QuickBar::default()
            }]),
            ..QuickData::default()
        });
        for (dark, theme, canvas, bar) in [
            (false, Theme::NeutralBlue, (245, 247, 251), (55, 104, 220)),
            (true, Theme::NeutralBlue, (23, 27, 34), (147, 176, 255)),
            (false, Theme::WarmIndigo, (246, 244, 241), (110, 92, 184)),
            (true, Theme::WarmIndigo, (28, 26, 30), (170, 149, 227)),
            (false, Theme::ClassicTeal, (241, 245, 246), (20, 129, 139)),
            (true, Theme::ClassicTeal, (21, 31, 34), (77, 184, 195)),
        ] {
            for appearance in [overview.global::<Appearance>(), tray.global::<Appearance>()] {
                appearance.set_dark(dark);
                appearance.set_palette_index(theme.index());
                assert_eq!(
                    appearance.get_bar(),
                    Color::from_rgb_u8(bar.0, bar.1, bar.2)
                );
            }
            // Sample the selected overview bar and the unselected tray bar directly.
            // The neutral theme uses a separate shade for unselected bars.
            let tray_bar = match (theme, dark) {
                (Theme::NeutralBlue, false) => (91, 146, 237),
                (Theme::NeutralBlue, true) => (135, 176, 252),
                _ => bar,
            };
            for (window, x, y, expected) in [
                (overview.window(), 324, 370, bar),
                (tray.window(), 197, 332, tray_bar),
            ] {
                let pixels = window.take_snapshot().unwrap();
                for (index, (r, g, b)) in [(0, canvas), (y * pixels.width() as usize + x, expected)]
                {
                    let pixel = pixels.as_slice()[index];
                    assert_eq!((pixel.r, pixel.g, pixel.b, pixel.a), (r, g, b, 255));
                }
            }
        }
        for appearance in [overview.global::<Appearance>(), tray.global::<Appearance>()] {
            let canvas = Color::from_rgb_u8(0, 0, 0);
            let ink = Color::from_rgb_u8(255, 255, 255);
            let selection = Color::from_rgb_u8(255, 255, 0);
            appearance.set_system_palette(SystemPalette {
                canvas,
                ink,
                selection,
                selected_ink: canvas,
            });
            appearance.set_high_contrast(true);
            assert_eq!(appearance.get_canvas(), canvas);
            assert_eq!(appearance.get_bar(), selection);
        }
    }

    #[test]
    fn theme_choice_previews_before_save_and_dismiss_ends_preview() {
        set_platform(Box::new(OffscreenPlatform)).unwrap();
        let overview = Overview::new().unwrap();
        let window = overview.window();
        window.set_size(PhysicalSize::new(950, 610));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let weak = overview.as_weak();
        overview.on_preview_theme(move |index| {
            weak.upgrade()
                .unwrap()
                .global::<Appearance>()
                .set_palette_index(index);
        });
        let weak = overview.as_weak();
        overview.on_end_theme_preview(move || {
            weak.upgrade()
                .unwrap()
                .global::<Appearance>()
                .set_palette_index(Theme::NeutralBlue.index());
        });
        let saved = Rc::new(Cell::new(false));
        let saved_on_submit = Rc::clone(&saved);
        overview.on_save_settings(move |_, _, _, _| saved_on_submit.set(true));

        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        overview.invoke_open_editor(EditorKind::Settings);
        window.take_snapshot().unwrap();
        capture_window(window, "settings");
        click(796., 190.);
        assert!(overview.get_editor_open());
        assert_eq!(
            overview.global::<Appearance>().get_canvas(),
            Color::from_rgb_u8(241, 245, 246)
        );
        assert!(!saved.get());

        capture_window(window, "settings-edited");
        click(74., 36.);
        assert!(overview.get_confirming_settings() && overview.get_editor_open());
        capture_window(window, "settings-discard");
        click(509., 342.);
        assert!(!overview.get_editor_open());
        assert_eq!(
            overview.global::<Appearance>().get_canvas(),
            Color::from_rgb_u8(245, 247, 251)
        );
        assert!(!saved.get());
    }
}
