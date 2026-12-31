mod analysis;
mod comparison;
mod data;
mod icon;
#[cfg(feature = "diagnostics")]
mod measurements;
mod slint_dialogs;
mod slint_main;
mod slint_quick;
mod sync_details;
mod sync_status;
mod updates;
mod usage_details;
mod view;
mod win32;

use std::cell::RefCell;
use std::time::{Duration, Instant};

use chrono::{Days, Local, NaiveDate};
use slint::{Timer, TimerMode};
use windows_sys::Win32::Foundation::HWND;

use crate::app::{Backend, ReportTarget as Kind, SyncMode, SyncRun, SyncStatus, Theme, Update};
use crate::domain::{Breakdown, GroupBy, Query, Report, ReportVersion};
use litetoken::i18n::{Language, t};

use icon::AppIcons;
use slint_main::Metric;
use updates::drain_updates;
pub use win32::run;
use win32::{quit, tray_anchor};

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
    const PRESETS: [Self; 4] = [Self::Today, Self::Week, Self::Month, Self::All];

    fn preset_index(self) -> i32 {
        Self::PRESETS
            .iter()
            .position(|&range| range == self)
            .map_or(-1, |index| index as i32)
    }

    fn displayed(self, report: Option<&DisplayedReport>) -> DateBounds {
        report.map_or_else(
            || self.bounds(),
            |shown| (shown.query.start, shown.query.end),
        )
    }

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
enum Rank {
    Models,
    Sources,
}

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Settings,
    Sync,
    SyncDetails,
    Range(Range),
    CustomRange,
    Source(Option<String>),
    Model(Option<String>),
    ToggleRankModel(String),
    Group(Option<GroupBy>),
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
    load: ReportLoad,
}

#[derive(Default, PartialEq, Eq)]
enum ReportLoad {
    #[default]
    Idle,
    Pending(u64),
    Failed,
}

impl Surface {
    fn pending(&self) -> bool {
        matches!(self.load, ReportLoad::Pending(_))
    }

    fn failed(&self) -> bool {
        self.load == ReportLoad::Failed
    }
}

// A late response may only label the page that asked for it. A manual
// sync clears the evidence for reuse without cancelling that page.
#[derive(Default)]
struct PageLabels {
    request: Option<u64>,
    receipt: litetoken::app::LabelReceipt,
}

impl PageLabels {
    fn accept(&mut self, id: u64, labels: &litetoken::app::Labels) -> bool {
        if self.request != Some(id) {
            return false;
        }
        self.receipt = labels.receipt.clone();
        true
    }

    fn recheck(&mut self) {
        self.receipt = Default::default();
    }

    fn refresh(&mut self, id: u64, keep: bool) -> litetoken::app::LabelReceipt {
        self.request = Some(id);
        if !keep {
            self.recheck();
        }
        self.receipt.clone()
    }
}

struct DisplayedReport {
    version: ReportVersion,
    query: Query,
    data: Box<Report>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RankPeriod {
    start: NaiveDate,
    end: NaiveDate,
    hour: Option<u32>,
}

struct PinnedRank {
    period: RankPeriod,
    retrying: bool,
    request: Option<u64>,
    report: Option<Box<Report>>,
}

struct Main {
    surface: Surface,
    range: Range,
    source: Option<String>,
    model: Option<String>,
    group: GroupBy,
    prefer_hours: bool,
    chart: Chart,
    metric: Metric,
    rank: Rank,
    rank_page: usize,
    pinned: Option<PinnedRank>,
    calendar_month: Option<NaiveDate>,
    report: Option<DisplayedReport>,
    refreshing: Option<u64>,
    usage_details: usage_details::Details,
}

impl Main {
    fn new() -> Self {
        Self {
            surface: Surface::default(),
            range: Range::Today,
            source: None,
            model: None,
            group: GroupBy::Day,
            prefer_hours: true,
            chart: Chart::Trend,
            metric: Metric::Tokens,
            rank: Rank::Models,
            rank_page: 0,
            pinned: None,
            calendar_month: None,
            report: None,
            refreshing: None,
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

    fn set_metric(&mut self, metric: Metric) -> bool {
        if self.metric == metric {
            return false;
        }
        self.metric = metric;
        self.rank_page = 0;
        true
    }

    fn ranking_rows(&self) -> &[Breakdown] {
        let report = match &self.pinned {
            Some(pin) => pin.report.as_deref(),
            None => self.displayed_report(),
        };
        report.map_or(&[], |report| match self.rank {
            Rank::Models => &report.models,
            Rank::Sources => &report.sources,
        })
    }

    fn clear_pin(&mut self) {
        if self.pinned.take().is_some() {
            self.rank_page = 0;
        }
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
        self.range.displayed(self.report.as_ref())
    }

    // Give the picker concrete endpoints without narrowing an All query.
    // The displayed report can differ from the requested range during a reload.
    fn picker_dates(&self) -> DateBounds {
        let shown = self.displayed_dates();
        if shown == (None, None)
            && let Some(report) = self.displayed_report()
            && let (Some(first), Some(last)) = (report.daily.first(), report.daily.last())
        {
            return (Some(first.date), Some(last.date));
        }
        shown
    }

    fn displayed_group(&self) -> GroupBy {
        self.report
            .as_ref()
            .map_or(self.group, |shown| shown.query.group)
    }

    fn retains_page(&self, query: &Query, version: ReportVersion) -> bool {
        self.surface.load == ReportLoad::Idle
            && self
                .report
                .as_ref()
                .is_some_and(|old| old.query == *query && old.version == version)
    }

    fn apply_report(&mut self, query: Query, data: Box<Report>, version: ReportVersion) {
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
            self.clear_pin();
            self.calendar_month = None;
            self.usage_details.clear_period();
        }
        self.report = Some(DisplayedReport {
            version,
            query,
            data,
        });
        self.surface.load = ReportLoad::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_starts_on_today_with_a_single_day_query() {
        let main = Main::new();
        assert_eq!(main.range, Range::Today);
        let query = main.query();
        assert!(query.start.is_some());
        assert_eq!(query.start, query.end);
    }

    #[test]
    fn all_dates_show_the_covered_days_without_binding_the_query() {
        use crate::domain::Period;
        let first = NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
        let last = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        let mut main = Main::new();
        main.range = Range::All;
        main.model = Some("synthetic".into());
        let query = main.query();
        for (days, expected) in [
            (vec![], (None, None)),
            (vec![first], (Some(first), Some(first))),
            (vec![first, last], (Some(first), Some(last))),
        ] {
            let daily = days
                .into_iter()
                .map(|date| Period {
                    date,
                    totals: Default::default(),
                })
                .collect();
            let report = Report {
                daily,
                ..Default::default()
            };
            main.apply_report(query.clone(), Box::new(report), Default::default());
            assert_eq!(main.picker_dates(), expected);
            assert_eq!(main.displayed_dates(), (None, None));
            assert_eq!(main.query(), query);
        }
        // Explicit ranges include days without records at either end.
        main.range = Range::Dates(first, last);
        main.apply_report(main.query(), Box::default(), Default::default());
        assert_eq!(main.picker_dates(), (Some(first), Some(last)));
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
        main.apply_report(week.clone(), Box::default(), ReportVersion::default());

        main.range = Range::Month;
        main.surface.load = ReportLoad::Pending(1);
        assert_eq!(main.displayed_dates(), (week.start, week.end));
        assert_eq!(main.picker_dates(), (week.start, week.end));
        assert!(main.displayed_report().is_some());

        main.apply_report(month.clone(), Box::default(), ReportVersion::default());
        assert_eq!(main.displayed_dates(), (month.start, month.end));
        assert!(!main.surface.pending());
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
        self.range.displayed(self.report.as_ref())
    }
}

#[derive(PartialEq, Eq)]
enum SettingsWrite {
    Idle,
    Saving(u64),
    Failed(u64),
}

struct Ui {
    analysis: Option<analysis::State>,
    data: data::State,
    show_restore_once: bool,
    backend: Backend,
    preview_theme: Option<Theme>,
    settings_write: SettingsWrite,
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
    sync: SyncStatus,
    next_request: u64,
    main: Main,
    quick: Quick,
    dashboard: Option<slint_main::Dashboard>,
    quick_panel: Option<slint_main::QuickPanel>,
}

impl Ui {
    fn new(backend: Backend, icons: AppIcons, taskbar_created: u32) -> Self {
        Self {
            analysis: None,
            data: data::State {
                active: false,
                notice: backend.restore_status().cloned(),
                export_range: Range::Week,
            },
            show_restore_once: backend.restore_status().is_some(),
            backend,
            preview_theme: None,
            settings_write: SettingsWrite::Idle,
            owner: std::ptr::null_mut(),
            icons,
            taskbar_created,
            tray_ready: false,
            tray_v4: false,
            tray_click_pending: false,
            skip_tray_selection: false,
            quick_blurred_at_tray: None,
            report_cache_timer: Timer::default(),
            sync_details: None,
            sync: SyncStatus::Searching(SyncRun {
                mode: SyncMode::Automatic,
                full: false,
                started: Instant::now(),
                previous: None,
            }),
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
        }
    }

    fn appearance_theme(&self) -> Theme {
        self.preview_theme.unwrap_or_else(|| self.backend.theme())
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

pub fn report_error(error: &str) {
    eprintln!("{error}");
    slint_main::show_startup_error(error);
}

fn activate_main(selection: Option<(Range, Metric)>) {
    if let Err(error) = show_main(selection) {
        eprintln!("{error}");
    }
}

fn show_main(selection: Option<(Range, Metric)>) -> Result<(), String> {
    let period = with_ui(|ui| {
        ui.report_cache_timer.stop();
        selection?;
        if ui.quick.displayed_dates() != ui.quick.range.bounds() {
            return None;
        }
        slint_quick::selected_period(ui.quick_panel.as_ref()?)
    })
    .flatten();
    slint_quick::close();
    if slint_dialogs::focus_open() {
        return Ok(());
    }
    if selection.is_some()
        && let Some(window) = slint_main::main_window()
    {
        window.invoke_reset_analysis();
        window.invoke_close_record_fee();
    }
    let (open, hwnd) = with_ui(|ui| {
        if let Some((range, metric)) = selection {
            ui.main.clear_pin();
            ui.main.report = None;
            ui.main.rank = Rank::Models;
            ui.main.pinned = period.map(|period| PinnedRank {
                period,
                retrying: false,
                request: None,
                report: None,
            });
            ui.main.range = range;
            ui.main.source = None;
            ui.main.model = None;
            ui.main.chart = Chart::Trend;
            ui.main.set_metric(metric);
            ui.main.group = GroupBy::Day;
            ui.main.prefer_hours = true;
            ui.main.calendar_month = None;
            ui.main.usage_details.leave();
            if ui.analysis.take().is_some() {
                ui.backend.cancel_analysis();
            }
        }
        (ui.is_open(Kind::Main), ui.main.surface.hwnd)
    })
    .ok_or_else(|| t::load_window().to_owned())?;
    if !open {
        #[cfg(feature = "diagnostics")]
        measurements::opening(Kind::Main);
        if let Err(error) = slint_main::show() {
            with_ui(|ui| ui.schedule_report_cache_release());
            return Err(error);
        }
    } else if !hwnd.is_null() {
        win32::restore_main(hwnd);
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
    #[cfg(feature = "diagnostics")]
    measurements::opening(Kind::Quick);
    if let Err(error) = slint_quick::show(owner, tray_anchor(owner)) {
        with_ui(|ui| ui.schedule_report_cache_release());
        eprintln!("{error}");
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

fn request(kind: Kind) {
    request_view(kind, false)
}

fn request_view(kind: Kind, background: bool) {
    let requested = with_ui(|ui| {
        if !ui.is_open(kind) {
            return false;
        }
        ui.next_request = ui.next_request.wrapping_add(1);
        let id = ui.next_request;
        let query = match kind {
            Kind::Main => {
                ui.main.refreshing = None;
                let query = ui.main.query();
                if background
                    && ui.main.surface.load == ReportLoad::Idle
                    && ui.main.report.is_some()
                {
                    ui.main.refreshing = Some(id);
                    #[cfg(feature = "diagnostics")]
                    measurements::query(kind, id);
                    ui.backend.refresh_main(id, query.clone());
                    if ui.sync_details.is_some() {
                        sync_details::request(ui, (query.start, query.end));
                    }
                    return true;
                }
                if ui
                    .main
                    .report
                    .as_ref()
                    .is_some_and(|shown| shown.query != query)
                {
                    ui.main.clear_pin();
                    ui.main.usage_details.clear_period();
                }
                ui.main.usage_details.cancel();
                query
            }
            Kind::Quick => {
                let (start, end) = ui.quick.range.bounds();
                Query {
                    start,
                    end,
                    ..Query::default()
                }
            }
        };
        ui.surface(kind).load = ReportLoad::Pending(id);
        let dates = (query.start, query.end);
        #[cfg(feature = "diagnostics")]
        measurements::query(kind, id);
        ui.backend.request_report(kind, id, query);
        if kind == Kind::Main && ui.sync_details.is_some() {
            sync_details::request(ui, dates);
        }
        true
    });
    if requested == Some(true) {
        refresh(kind);
        if kind == Kind::Main {
            slint_main::refresh_sync_details();
        }
    }
}

fn request_rank(ui: &mut Ui, period: RankPeriod, retrying: bool) {
    let Some(shown) = &ui.main.report else { return };
    let mut query = shown.query.clone();
    query.start = Some(period.start);
    query.end = Some(period.end);
    ui.next_request = ui.next_request.wrapping_add(1);
    let id = ui.next_request;
    ui.backend
        .request_pinned_ranking(id, query, period.hour, shown.version);
    ui.main.rank_page = 0;
    ui.main.pinned = Some(PinnedRank {
        period,
        retrying,
        request: Some(id),
        report: None,
    });
}

fn pin_rank(first: i32, last: i32, clock_hour: i32) {
    with_ui(|ui| {
        let main = &mut ui.main;
        if first == 0 && last == 0 && clock_hour < 0 {
            ui.backend.cancel_ranking();
            main.clear_pin();
            return;
        }
        if main.surface.load != ReportLoad::Idle {
            return;
        }
        let Some(shown) = &main.report else { return };
        let (Some(mut start), Some(mut end)) = (
            NaiveDate::from_num_days_from_ce_opt(first),
            NaiveDate::from_num_days_from_ce_opt(last),
        ) else {
            return;
        };
        start = start.max(shown.query.start.unwrap_or(start));
        end = end.min(shown.query.end.unwrap_or(end));
        let hour = u32::try_from(clock_hour).ok();
        if start > end
            || hour.is_some_and(|h| h >= 24 || start != end || shown.data.hourly.len() != 24)
        {
            return;
        }
        let period = RankPeriod { start, end, hour };
        if main.pinned.as_ref().is_some_and(|pin| {
            pin.period == period && (pin.request.is_some() || pin.report.is_some())
        }) {
            ui.backend.cancel_ranking();
            main.clear_pin();
        } else {
            request_rank(ui, period, false);
        }
    });
    refresh(Kind::Main);
}

// Only the UI thread previews the draft. File jobs retain the saved language.
fn display_language(language: Language) {
    if language == Language::current() {
        return;
    }
    language.activate();
    win32::register_tray();
    slint_main::refresh();
    slint_main::refresh_sync_feedback();
    slint_main::refresh_sync_details();
    slint_quick::refresh();
}

fn refresh(kind: Kind) {
    match kind {
        Kind::Main => slint_main::refresh(),
        Kind::Quick => slint_quick::refresh(),
    }
}

fn handle_action(kind: Kind, action: Action) {
    match action {
        Action::Settings => {
            if kind == Kind::Quick {
                activate_main(None);
            }
            slint_dialogs::show_settings(slint_main::SettingsPage::General);
        }
        Action::Sync => {
            with_ui(|ui| {
                if ui.sync.busy() {
                    return;
                }
                ui.main.usage_details.page_labels.recheck();
                if let Some(state) = ui.analysis.as_mut() {
                    state.page_labels.recheck();
                }
                ui.backend.sync(true);
            });
        }
        Action::SyncDetails => {
            if kind == Kind::Quick {
                // Inspecting sync must not replace the report or restart its page.
                if let Some(hwnd) =
                    with_ui(|ui| ui.is_open(Kind::Main).then_some(ui.main.surface.hwnd)).flatten()
                {
                    slint_quick::close();
                    if !hwnd.is_null() {
                        win32::restore_main(hwnd);
                    }
                } else {
                    activate_main(None);
                }
            }
            sync_details::open();
            slint_main::refresh_sync_details();
        }
        Action::MainFromQuick => activate_main(with_ui(|ui| (ui.quick.range, ui.quick.metric))),
        Action::Exit => quit(),
        Action::Range(range) => {
            with_ui(|ui| match kind {
                Kind::Main => {
                    ui.main.prefer_hours = true;
                    ui.main.range = range;
                }
                Kind::Quick => {
                    if ui.quick.range != range {
                        ui.quick.report = None;
                    }
                    ui.quick.range = range;
                }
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
            let reload = with_ui(|ui| {
                ui.main.clear_pin();
                ui.main.prefer_hours = group.is_none();
                group.is_some_and(|group| std::mem::replace(&mut ui.main.group, group) != group)
            });
            if reload == Some(true) {
                request(kind);
            } else {
                refresh(kind);
            }
        }
        Action::Chart(chart) => {
            change_main_chart(|main| {
                if main.chart == chart {
                    return false;
                }
                main.clear_pin();
                main.chart = chart;
                true
            });
        }
        Action::Metric(metric) => match kind {
            Kind::Main => change_main_chart(|main| main.set_metric(metric)),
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
                ui.main.clear_pin();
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
