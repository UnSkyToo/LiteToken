use litetoken::i18n::{Language, t};
use std::time::Duration;

#[cfg(test)]
use chrono::Datelike;
use chrono::{Days, Months};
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
    FULL_RATE, TrendAxis, cache_hit_rate, date_text, empty_trend, format_count, hour_label,
    join_parts, label_value, model_name, period_label, sample_count, token_count, trend,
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

mod presentation;
use presentation::{calendar_month, ranking_page, snapshot};
#[cfg(test)]
use presentation::{fee_view, fill_calendar, fill_plot, fill_ranking, token_parts_view};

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
        retry_attach(window.as_weak(), 50, attach_native_window);
    }
    Ok(())
}

pub(super) fn retry_attach<T: ComponentHandle + 'static>(
    window: slint::Weak<T>,
    attempts: u8,
    attach: impl Fn(&T) -> bool + 'static,
) {
    slint::Timer::single_shot(Duration::from_millis(20), move || {
        let Some(view) = window.upgrade() else {
            return;
        };
        if !attach(&view) && attempts > 1 {
            retry_attach(window, attempts - 1, attach);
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
        let reused = matches!(ui.sync, SyncStatus::Finished(_))
            && sync_details::Snapshot::read(ui).reused_in_summary;
        let (view, next) = sync_status::feedback(&ui.sync, std::time::Instant::now(), reused);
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
                let snapshot = sync_details::Snapshot::read(ui);
                let text = sync_details::view(ui, details, &snapshot)?;
                let history = snapshot.check.history;
                let recent = &snapshot.check.sources;
                Some(SyncDetailsView {
                    open: true,
                    issue: t::sync_issue(&ui.backend, &ui.sync).into(),
                    tool_index: details.tool_index as i32,
                    tool_status: list(
                        recent
                            .iter()
                            .enumerate()
                            .map(|(index, row)| {
                                row.as_ref()
                                    .map_or(t::source_unchecked(), |s| {
                                        sync_details::check_status(s, snapshot.reused[index])
                                    })
                                    .into()
                            })
                            .collect(),
                    ),
                    tool_success: list(
                        recent
                            .iter()
                            .enumerate()
                            .map(|(index, row)| {
                                row.as_ref()
                                    .map(|s| sync_details::success_time(s, snapshot.reused[index]))
                                    .unwrap_or_default()
                                    .into()
                            })
                            .collect(),
                    ),
                    tool_warning: list(
                        recent
                            .iter()
                            .enumerate()
                            .map(|(index, row)| {
                                row.as_ref()
                                    .is_some_and(|s| snapshot.has_warning(index) || !s.found)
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

#[cfg(test)]
mod surface_tests;

#[cfg(test)]
mod tests;
