use chrono::{Local, NaiveDate, TimeZone};
use litetoken::i18n::t;

use crate::domain::{
    Query, Totals, UsageDetail, UsageOptions, UsagePage, UsagePosition, UsageSort, app_label,
};
use crate::pricing::{PriceBasis, UNITS_PER_USD, rate_label};

use super::slint_main::{
    self, FilterSummaryView, RecordCounts, RecordFeePart, RecordFeeView, UsageDetailView,
    UsageDetailsView, list,
};
use super::view::{cache_hit_rate, date_text, format_count, label_value, model_name, token_count};
use super::{Kind, Main, ReportLoad, with_ui};

#[derive(Default)]
pub(super) struct Details {
    open: bool,
    period: Option<(NaiveDate, NaiveDate)>,
    // A drill-down restricts this list and its CSV only, not the parent report.
    group: Option<(bool, String)>,
    options: UsageOptions,
    page: UsagePage,
    // Full selection on the same snapshot as the current page.
    summary_result: Option<Box<Totals>>,
    summary_failed: bool,
    summary_request: Option<u64>,
    pub(super) page_labels: super::PageLabels,
    number: usize,
    pending: Option<(u64, usize)>,
    failed: bool,
    waiting_for_sync: bool,
    restarted: bool,
}

impl Details {
    pub(super) fn export_failed(&self) -> bool {
        self.open && self.failed
    }

    pub(super) fn selected_query(&self, report: &Query) -> Option<Query> {
        if self.open && (self.pending.is_some() || self.waiting_for_sync || self.failed) {
            return None;
        }
        Some(self.query(report))
    }

    fn open_at(&mut self, period: Option<(NaiveDate, NaiveDate)>) {
        self.leave();
        self.open = true;
        self.period = period;
    }

    pub(super) fn leave(&mut self) {
        *self = Self {
            options: UsageOptions {
                local_hour: None,
                ..self.options
            },
            ..Self::default()
        };
    }

    pub(super) fn cancel(&mut self) {
        // Page cursors are only meaningful for the report that supplied them.
        self.pending = None;
        self.close_summary();
        self.page_labels = Default::default();
        if self.number != 0 {
            self.restarted = self.number > 1;
        }
        self.waiting_for_sync = false;
        self.page = UsagePage::default();
        self.number = 0;
        self.failed = false;
    }

    pub(super) fn invalidate(&mut self, id: u64, busy: bool) -> bool {
        if !self.open
            || (self.pending.is_none_or(|(pending, _)| pending != id)
                && self.summary_request != Some(id))
        {
            return false;
        }
        self.cancel();
        self.waiting_for_sync = busy;
        true
    }

    pub(super) fn clear_period(&mut self) {
        self.period = None;
        self.group = None;
        self.options.local_hour = None;
    }

    pub(super) fn grouped(&self) -> bool {
        self.open && self.group.is_some()
    }

    // A new scope/sort starts at page one. Paging back to page one uses
    // a cursor and must keep the old page and summary until the reply.
    fn begin_first(&mut self, id: u64) {
        self.cancel();
        self.begin(id, 1);
    }

    fn begin(&mut self, id: u64, number: usize) {
        if self.summary_request.is_some() || self.summary_failed {
            self.close_summary();
        }
        self.page_labels = Default::default();
        self.pending = Some((id, number));
        self.failed = false;
    }

    fn close_summary(&mut self) {
        self.summary_request = None;
        self.summary_result = None;
        self.summary_failed = false;
    }

    // Keep the totals rather than formatted labels across language previews.
    fn summary(&self) -> FilterSummaryView {
        FilterSummaryView {
            failed: self.summary_failed,
            pending: self.summary_request.is_some(),
            ..self
                .summary_result
                .as_deref()
                .map(summary_view)
                .unwrap_or_default()
        }
    }

    fn begin_summary(&mut self, id: u64) -> bool {
        if self.summary_result.is_some() || self.summary_request.is_some() {
            return false;
        }
        self.summary_failed = false;
        self.summary_request = Some(id);
        true
    }

    pub(super) fn apply_summary(&mut self, id: u64, totals: Option<&Totals>) -> bool {
        if self.summary_request != Some(id) || !self.open {
            return false;
        }
        self.summary_request = None;
        self.summary_failed = totals.is_none();
        self.summary_result = totals.cloned().map(Box::new);
        true
    }

    fn query(&self, report: &Query) -> Query {
        let mut query = report.clone();
        if let Some((model, key)) = &self.group {
            if *model {
                query.model = Some(key.clone());
            } else {
                query.source = Some(key.clone());
            }
        }
        if let Some((start, end)) = self.period {
            query.start = Some(start);
            query.end = Some(end);
        }
        query
    }

    pub(super) fn apply(&mut self, id: u64, page: Option<UsagePage>) -> bool {
        let Some((pending_id, number)) = self.pending else {
            return false;
        };
        if pending_id != id {
            return false;
        }
        self.pending = None;
        self.failed = true;
        let first = number == 1 && self.number == 0;
        if let Some(page) = page.filter(|page| first || !page.rows.is_empty()) {
            self.page_labels.request = Some(id);
            self.page = page;
            self.number = number;
            self.restarted &= number == 1;
            self.failed = false;
        } else if first {
            self.page = UsagePage::default();
            self.number = 1;
        }
        true
    }

    pub(super) fn labels(&mut self, id: u64, labels: &litetoken::app::Labels) -> bool {
        if !self.page_labels.accept(id, labels) {
            return false;
        }
        labels.apply_usage(&mut self.page);
        true
    }

    pub(super) fn refresh_labels(
        &mut self,
        backend: &litetoken::app::Backend,
        id: u64,
        version: crate::domain::ReportVersion,
        keep: bool,
    ) {
        if self.page_labels.request.is_some() {
            let receipt = self.page_labels.refresh(id, keep);
            if !keep {
                litetoken::app::Labels::default().apply_usage(&mut self.page);
            }
            backend.refresh_usage_labels(id, version, &self.page, receipt);
        }
    }

    fn step(&self, direction: i32) -> Option<(UsagePosition, usize)> {
        if self.pending.is_some() || self.failed {
            return None;
        }
        if direction < 0 && self.page.has_previous {
            let cursor = self.page.rows.first()?.cursor.clone();
            return Some((
                UsagePosition::Previous(cursor),
                self.number.saturating_sub(1).max(1),
            ));
        }
        if direction > 0 && self.page.has_next {
            let cursor = self.page.rows.last()?.cursor.clone();
            return Some((UsagePosition::Next(cursor), self.number.saturating_add(1)));
        }
        None
    }
}

pub(super) fn first_page() {
    request(UsagePosition::First, 1);
}

pub(super) fn open() {
    with_ui(|ui| ui.main.usage_details.open_at(None));
    first_page();
}

pub(super) fn drill_rank(model: bool, key: String) {
    let selected = with_ui(|ui| {
        let main = &mut ui.main;
        let Some(pin) = main.pinned.as_ref() else {
            return false;
        };
        if main.surface.load != ReportLoad::Idle
            || !main.ranking_rows().iter().any(|r| r.name == key)
        {
            return false;
        }
        let period = pin.period;
        main.usage_details.open_at(Some((period.start, period.end)));
        main.usage_details.options.local_hour = period.hour;
        main.usage_details.group = Some((model, key));
        true
    }) == Some(true);
    if selected {
        first_page();
    }
}

pub(super) fn close() {
    with_ui(|ui| {
        ui.main.usage_details.leave();
        ui.backend.cancel_usage_page();
    });
    slint_main::refresh_usage_details();
}

fn needs_report(main: &Main) -> bool {
    main.report.is_none() || main.surface.failed()
}

pub(super) fn reload() {
    if with_ui(|ui| needs_report(&ui.main)) == Some(true) {
        super::request(Kind::Main);
    } else {
        first_page();
    }
}

pub(super) fn drill(start: i32, end: i32) {
    let selected = with_ui(|ui| {
        let report = ui.main.report.as_ref()?;
        if ui.main.surface.load != ReportLoad::Idle {
            return None;
        }
        let mut start = NaiveDate::from_num_days_from_ce_opt(start)?;
        let mut end = NaiveDate::from_num_days_from_ce_opt(end)?;
        if let Some(lower) = report.query.start {
            start = start.max(lower);
        }
        if let Some(upper) = report.query.end {
            end = end.min(upper);
        }
        if start > end {
            return None;
        }
        ui.main.usage_details.open_at(Some((start, end)));
        Some(())
    })
    .flatten()
    .is_some();
    if selected {
        first_page();
    }
}

pub(super) fn drill_hour(hour: i32) {
    let selected = with_ui(|ui| {
        let main = &mut ui.main;
        let shown = main.report.as_ref()?;
        let day = shown.query.start?;
        if main.surface.load != ReportLoad::Idle
            || shown.query.end != Some(day)
            || !main.prefer_hours
            || !(0..24).contains(&hour)
            || shown.data.hourly.get(hour as usize)?.records == 0
        {
            return None;
        }
        main.usage_details.open_at(Some((day, day)));
        main.usage_details.options.local_hour = Some(hour as u32);
        Some(())
    })
    .flatten();
    if selected.is_some() {
        first_page();
    }
}

pub(super) fn period_text(dates: super::DateBounds, hour: Option<u32>) -> String {
    let date = date_text(dates);
    match hour {
        Some(h) => format!("{date}  {}", super::view::hour_label(h)),
        None => date,
    }
}

pub(super) fn clear_period() {
    with_ui(|ui| ui.main.usage_details.clear_period());
    first_page();
}

pub(super) fn set_sort(index: i32) {
    let Some(&sort) = [UsageSort::Time, UsageSort::Cost, UsageSort::Tokens].get(index as usize)
    else {
        return;
    };
    if with_ui(|ui| std::mem::replace(&mut ui.main.usage_details.options.sort, sort) != sort)
        == Some(true)
    {
        first_page();
    }
}

pub(super) fn step(direction: i32) {
    if let Some((position, number)) = with_ui(|ui| ui.main.usage_details.step(direction)).flatten()
    {
        request(position, number);
    }
}

fn request(position: UsagePosition, number: usize) {
    let open = with_ui(|ui| {
        if !ui.is_open(Kind::Main) || !ui.main.usage_details.open {
            return false;
        }
        if let Some(report) = ui.main.report.as_ref()
            && ui.main.surface.load == ReportLoad::Idle
            && !ui.main.usage_details.waiting_for_sync
        {
            let position = match position {
                UsagePosition::First => UsagePosition::FirstAt(report.version),
                other => other,
            };
            ui.next_request = ui.next_request.wrapping_add(1);
            let id = ui.next_request;
            let details = &mut ui.main.usage_details;
            if details.grouped() && ui.main.pinned.as_ref().is_some_and(|p| p.request.is_some()) {
                return true;
            }
            if matches!(position, UsagePosition::FirstAt(_)) {
                details.begin_first(id);
                details.summary_result = if let Some((model, key)) = &details.group {
                    if let Some(rank) = ui.main.pinned.as_ref().and_then(|p| p.report.as_ref()) {
                        let list = if *model { &rank.models } else { &rank.sources };
                        Some(Box::new(
                            list.iter()
                                .find(|item| item.name == *key)
                                .map(|item| item.totals.clone())
                                .unwrap_or_default(),
                        ))
                    } else {
                        None
                    }
                } else {
                    report
                        .data
                        .detail_totals(details.period, details.options.local_hour)
                        .map(Box::new)
                };
            } else {
                details.begin(id, number);
            }
            ui.backend.request_usage_page(
                id,
                details.query(&report.query),
                details.options,
                position,
            );
            // The strip always refers to the entire matching scope, never to
            // the visible page. Only uncached scopes need SQL.
            let summary_id = ui.next_request.wrapping_add(1);
            if details.begin_summary(summary_id) {
                ui.next_request = summary_id;
                ui.backend.request_usage_summary(
                    summary_id,
                    details.query(&report.query),
                    details.options,
                    report.version,
                );
            }
        }
        true
    });
    if open == Some(true) {
        slint_main::refresh_usage_details();
    }
}

pub(super) fn retry_summary() {
    with_ui(|ui| {
        let details = &mut ui.main.usage_details;
        if !details.summary_failed {
            return;
        }
        let Some(shown) = &ui.main.report else { return };
        if !details.open || details.number == 0 || ui.main.surface.load != ReportLoad::Idle {
            return;
        }
        let Some(query) = details.selected_query(&shown.query) else {
            return;
        };
        let id = ui.next_request.wrapping_add(1);
        if details.begin_summary(id) {
            ui.next_request = id;
            ui.backend
                .request_usage_summary(id, query, details.options, shown.version);
        }
    });
    slint_main::refresh_usage_details();
}

pub(super) fn unestimated_note(totals: &Totals) -> String {
    match totals.unestimated_records {
        0 => String::new(),
        n => t::unestimated_count(&format_count(Some(n))),
    }
}

pub(super) fn summary_view(totals: &Totals) -> FilterSummaryView {
    let count = format_count(Some(totals.records));
    let sample = totals.cache_sample;
    FilterSummaryView {
        cost: totals
            .estimated_usd
            .map_or_else(|| "—".to_owned(), exact_cost)
            .into(),
        records: count.into(),
        tokens: format_count(if totals.records == 0 {
            Some(0)
        } else {
            totals.total
        })
        .into(),
        incomplete: totals.incomplete,
        unestimated: unestimated_note(totals).into(),
        rate: cache_hit_rate(sample)
            .unwrap_or_else(|| "—".to_owned())
            .into(),
        sample_note: label_value(t::cache_samples(), format_count(Some(sample.records))).into(),
        ..Default::default()
    }
}

// Use exact figures for ordinary events. Keep exceptionally large values
// readable even in the stacked columns of the narrow window.
fn detail_count(value: Option<u64>) -> String {
    match value {
        Some(n) if n >= 10_000_000 => token_count(value),
        _ => format_count(value),
    }
}

fn record_counts(totals: &Totals) -> RecordCounts {
    RecordCounts {
        input: detail_count(totals.fresh_input).into(),
        output: detail_count(totals.output).into(),
        cache_read: detail_count(totals.cache_read).into(),
        cache_write: detail_count(totals.cache_write).into(),
    }
}

fn session_name(record: &UsageDetail, alias: impl Fn(&str) -> Option<String>) -> String {
    let Some(session) = &record.session else {
        return String::new();
    };
    let selector = format!("{}:{}", session.fingerprint, record.cursor.source);
    let label = alias(&selector);
    super::view::session_title(&selector, label.as_deref(), session.title.as_deref()).0
}

pub(super) fn view(ui: &super::Ui) -> UsageDetailsView {
    details_view(&ui.main, |key| ui.backend.analysis_label(key))
}

fn details_view(main: &Main, alias: impl Fn(&str) -> Option<String>) -> UsageDetailsView {
    let details = &main.usage_details;
    if !details.open {
        return UsageDetailsView::default();
    }
    let (source, model) = main.report.as_ref().map_or_else(
        || (main.source.as_deref(), main.model.as_deref()),
        |shown| (shown.query.source.as_deref(), shown.query.model.as_deref()),
    );
    let (source, model) = match &details.group {
        Some((true, key)) => (source, Some(key.as_str())),
        Some((false, key)) => (Some(key.as_str()), model),
        None => (source, model),
    };
    let dates = details.period.map_or_else(
        || main.displayed_dates(),
        |(start, end)| (Some(start), Some(end)),
    );
    UsageDetailsView {
        open: true,
        has_sessions: details.page.rows.iter().any(|row| row.session.is_some()),
        rows: list(
            details
                .page
                .rows
                .iter()
                .map(|record| {
                    let date_time = Local.timestamp_opt(record.cursor.timestamp, 0).single();
                    let totals = &record.totals;
                    UsageDetailView {
                        date: date_time
                            .as_ref()
                            .map_or_else(String::new, |time| time.format("%Y-%m-%d").to_string())
                            .into(),
                        time: date_time
                            .as_ref()
                            .map_or_else(String::new, |time| time.format("%H:%M:%S").to_string())
                            .into(),
                        tool: app_label(&record.cursor.source).into(),
                        model: model_name(&record.model).into(),
                        session: session_name(record, &alias).into(),
                        total: detail_count(totals.total).into(),
                        cost: detail_cost(record.price.amount).into(),
                        counts: record_counts(totals),
                        cost_source: match record.price.basis {
                            PriceBasis::Recorded => t::logged_cost(),
                            _ => t::estimate(),
                        }
                        .into(),
                    }
                })
                .collect(),
        ),
        scope: period_text(dates, details.options.local_hour).into(),
        summary_covers_page: details
            .summary_result
            .as_ref()
            .is_some_and(|totals| totals.records == details.page.rows.len() as u64),
        summary: if main.surface.load == ReportLoad::Idle {
            details.summary()
        } else {
            Default::default()
        },
        filters: super::view::filter_caption(source, model).into(),
        has_period: details.period.is_some(),
        grouped: details.grouped(),
        sort: match details.options.sort {
            UsageSort::Time => 0,
            UsageSort::Cost => 1,
            UsageSort::Tokens => 2,
        },
        page: t::page_number(details.number.max(1)).into(),
        pending: details.pending.is_some()
            || details.waiting_for_sync
            || main.surface.pending()
            || details.grouped() && main.pinned.as_ref().is_some_and(|p| p.request.is_some()),
        notice: if details.waiting_for_sync {
            t::changing_usage()
        } else if details.restarted && details.number == 1 && !details.failed {
            t::scope_reset()
        } else {
            ""
        }
        .into(),
        failed: details.failed || main.surface.failed(),
        can_previous: !main.surface.failed() && details.page.has_previous,
        can_next: !main.surface.failed() && details.page.has_next,
    }
}

pub(super) fn show_record_fee(index: i32) {
    let view = with_ui(|ui| {
        let details = &ui.main.usage_details;
        if details.pending.is_some() || details.failed || ui.main.surface.load != ReportLoad::Idle {
            return None;
        }
        details
            .page
            .rows
            .get(index as usize)
            .map(|record| record_fee(record, |key| ui.backend.analysis_label(key)))
    })
    .flatten();
    if let Some(view) = view
        && let Some(window) = slint_main::main_window()
    {
        window.invoke_show_record_fee(index, view);
    }
}

pub(super) fn record_fee(
    record: &UsageDetail,
    alias: impl Fn(&str) -> Option<String>,
) -> RecordFeeView {
    let date_time = Local
        .timestamp_opt(record.cursor.timestamp, 0)
        .single()
        .map_or_else(String::new, |time| {
            time.format("%Y-%m-%d %H:%M:%S").to_string()
        });
    let price = record.price;
    use crate::domain::ZeroReason;
    let source = match price.basis {
        PriceBasis::Recorded => t::logged_cost(),
        PriceBasis::Reference => t::api_estimate(),
        PriceBasis::ReviewZero => t::zero_policy(),
        PriceBasis::ReviewLuna => t::luna_estimate(),
    };
    let note = match price.zero_reason() {
        Some(ZeroReason::Logged) => t::zero_logged().to_owned(),
        Some(ZeroReason::Quoted) => super::view::join_parts(source, t::zero_quoted()),
        Some(ZeroReason::EstimateFailed) => super::view::join_parts(source, t::zero_failed()),
        _ => source.to_owned(),
    };
    let mut parts = Vec::new();
    if let Some(rates) = price.rates
        && let Some(components) = rates.components(record.tokens)
    {
        for (index, (label, (count, rate))) in [
            t::fresh_input(),
            t::output(),
            t::cache_read(),
            t::regular_write(),
            t::extended_write(),
        ]
        .into_iter()
        .zip(components)
        .enumerate()
        {
            if index == 4 && count == 0 {
                continue;
            }
            parts.push(RecordFeePart {
                label: label.into(),
                count: format_count(Some(count)).into(),
                rate: if rate == 0 {
                    "—".to_owned()
                } else {
                    rate_label(rate)
                }
                .into(),
                subtotal: exact_cost(u128::from(count) * u128::from(rate)).into(),
            });
        }
    }
    RecordFeeView {
        counts: RecordCounts {
            input: format_count(record.totals.fresh_input).into(),
            output: format_count(record.totals.output).into(),
            cache_read: format_count(record.totals.cache_read).into(),
            cache_write: format_count(record.totals.cache_write).into(),
        },
        model: model_name(&record.model).into(),
        session: session_name(record, alias).into(),
        context: format!("{} · {date_time}", app_label(&record.cursor.source)).into(),
        total: exact_cost(price.amount).into(),
        note: note.into(),
        parts: list(parts),
    }
}

pub(super) fn exact_cost(amount: u128) -> String {
    let whole = amount / UNITS_PER_USD;
    let fraction = format!("{:012}", amount % UNITS_PER_USD);
    let digits = fraction.trim_end_matches('0').len().max(2);
    format!("${whole}.{}", &fraction[..digits])
}

fn detail_cost(amount: u128) -> String {
    const PRECISION: u128 = 10_000;
    const UNITS: u128 = UNITS_PER_USD / PRECISION;
    if amount > 0 && amount < UNITS {
        return "<$0.0001".to_owned();
    }
    let scaled = amount / UNITS + u128::from(amount % UNITS >= UNITS / 2);
    format!("${}.{:04}", scaled / PRECISION, scaled % PRECISION)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(main: &Main) -> UsageDetailsView {
        details_view(main, |_| None)
    }

    #[test]
    fn summary_uses_all_matching_totals_and_keeps_unknown_distinct_from_zero() {
        use crate::domain::CacheSample;
        let mut d = Details::default();
        d.open_at(None);
        d.number = 2;
        d.summary_result = Some(Box::new(Totals {
            records: 18,
            estimated_usd: Some(456_600_000_000),
            total: Some(682_139),
            cache_sample: CacheSample {
                input: 400,
                read: 250,
                records: 16,
            },
            ..Default::default()
        }));
        assert!(!d.begin_summary(1));
        assert_eq!(d.number, 2);
        assert_eq!(d.summary().records, "18");
        assert_eq!(d.summary().tokens, "682,139");
        assert_eq!(d.summary().cost, "$0.4566");
        assert_eq!(d.summary().rate, "62.5%");
        d.summary_result = None;
        assert!(d.begin_summary(2));
        assert!(d.apply_summary(
            2,
            Some(&Totals {
                records: 3,
                total: Some(24_334),
                estimated_usd: Some(0),
                incomplete: true,
                ..Default::default()
            })
        ));
        assert_eq!(d.summary().records, "3");
        assert_eq!(d.summary().cost, "$0.00");
        assert_eq!(d.summary().rate, "—");
        assert!(d.summary().incomplete);
        d.summary_result = Some(Box::default());
        assert!(!d.begin_summary(3));
        assert_eq!(d.summary().records, "0");
        assert_eq!(d.summary().cost, "—");
        d.summary_result = Some(Box::new(Totals {
            records: 1,
            estimated_usd: Some(0),
            cache_sample: CacheSample {
                input: 50,
                read: 0,
                records: 1,
            },
            ..Default::default()
        }));
        assert!(!d.begin_summary(4));
        assert_eq!(d.summary().records, "1");
        assert_eq!(d.summary().cost, "$0.00");
        assert_eq!(d.summary().rate, "0.0%");
    }

    #[test]
    fn delayed_summary_never_overwrites_a_closed_or_replaced_filter() {
        let mut d = Details::default();
        d.open_at(None);
        assert!(d.begin_summary(2));
        assert!(!d.begin_summary(3));
        d.close_summary();
        assert!(!d.apply_summary(2, Some(&Totals::default())));
        assert!(d.begin_summary(3));
        d.begin_first(4);
        assert!(d.summary().records.is_empty() && !d.apply_summary(3, None));
        d.apply(4, Some(UsagePage::default()));
        assert!(d.begin_summary(5));
        assert!(d.apply_summary(5, None) && d.summary().failed && !d.failed);
        assert!(d.begin_summary(6));
        assert!(!d.invalidate(5, true));
        assert!(d.invalidate(6, true));
        assert!(d.summary().records.is_empty() && d.waiting_for_sync);
        assert!(!d.apply_summary(6, Some(&Totals::default())));
    }

    #[test]
    fn day_and_hour_summaries_use_the_report_buckets_before_formatting() {
        use crate::domain::{CacheSample, Period, Report};
        let a = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let b = a.succ_opt().unwrap();
        let c = b.succ_opt().unwrap();
        let day = |date, input, read| Period {
            date,
            totals: Totals {
                records: 1,
                total: Some(input),
                cache_sample: CacheSample {
                    records: 1,
                    input: input.into(),
                    read,
                },
                ..Default::default()
            },
        };
        let mut r = Report {
            daily: vec![day(a, 100, 100), day(b, 300, 90), day(c, 500, 10)],
            hourly: vec![Totals::default(); 24],
            ..Default::default()
        };
        r.hourly[14] = day(a, 100, 100).totals;
        let period = r.detail_totals(Some((a, b)), None).unwrap();
        assert_eq!((period.total, period.records), (Some(400), 2));
        assert_eq!(summary_view(&period).rate, "47.5%");
        assert_eq!(
            r.detail_totals(Some((a, a)), Some(14)).unwrap().total,
            Some(100)
        );
        assert!(r.detail_totals(Some((a, a)), Some(24)).is_none());
    }

    #[test]
    fn review_charges_explain_the_rule_and_distinguish_failed_quotes() {
        use crate::domain::{Tokens, UsageCursor, UsagePrice};
        use crate::pricing::{CODEX_AUTO_REVIEW_LUNA_MODEL, CODEX_AUTO_REVIEW_MODEL, model_rates};
        use slint::Model;
        let tokens = Tokens {
            input: Some(1_000_000),
            cache_read: Some(0),
            output: Some(0),
            total: Some(1_000_000),
            ..Default::default()
        };
        let rates = model_rates(CODEX_AUTO_REVIEW_LUNA_MODEL).unwrap();
        for (basis, amount, rates, short, exact) in [
            (PriceBasis::ReviewZero, 0, None, "$0.0000", "$0.00"),
            (
                PriceBasis::ReviewLuna,
                200_000_000_000,
                Some(rates),
                "$0.2000",
                "$0.20",
            ),
            (PriceBasis::Reference, 0, None, "$0.0000", "$0.00"),
        ] {
            let mut main = Main::new();
            main.usage_details.open_at(None);
            main.usage_details.page.rows.push(UsageDetail {
                cursor: UsageCursor {
                    source: "codex".into(),
                    event_key: "review".into(),
                    timestamp: 1_781_000_000,
                    version: Default::default(),
                    value: None,
                },
                session: None,
                model: CODEX_AUTO_REVIEW_MODEL.into(),
                totals: Totals {
                    estimated_usd: Some(amount),
                    total: tokens.total,
                    ..Default::default()
                },
                tokens,
                price: UsagePrice {
                    basis,
                    amount,
                    rates,
                },
            });
            let row = view(&main).rows.row_data(0).unwrap();
            let fee = record_fee(&main.usage_details.page.rows[0], |_| None);
            assert_eq!(row.cost, short);
            assert_eq!(fee.total, exact);
            assert_eq!(row.cost_source, t::estimate());
            match basis {
                PriceBasis::ReviewZero => assert_eq!(fee.note, t::zero_policy()),
                PriceBasis::ReviewLuna => assert_eq!(fee.note, t::luna_estimate()),
                _ => assert!(fee.note.contains(t::zero_failed())),
            }
            assert_eq!(fee.parts.row_count() > 0, rates.is_some());
        }
    }

    fn opencode_record() -> UsageDetail {
        use crate::domain::{UsageCursor, UsagePrice, UsageSession};
        UsageDetail {
            cursor: UsageCursor {
                source: "opencode".into(),
                event_key: "message:1:s:m".into(),
                timestamp: 1_781_000_000,
                version: Default::default(),
                value: None,
            },
            session: Some(UsageSession {
                fingerprint: "abcd1234ef".into(),
                title: Some("上游名称".into()),
            }),
            model: "model".into(),
            totals: Totals {
                total: Some(18_000),
                fresh_input: Some(13_464),
                output: Some(2_700),
                cache_read: None,
                cache_write: Some(1_836),
                ..Default::default()
            },
            tokens: Default::default(),
            price: UsagePrice {
                basis: PriceBasis::Recorded,
                amount: 0,
                rates: None,
            },
        }
    }

    #[test]
    fn previous_cursor_to_page_one_keeps_the_summary_and_has_no_scope_reset() {
        let mut main = Main::new();
        let d = &mut main.usage_details;
        d.open_at(None);
        d.number = 2;
        d.page.has_previous = true;
        d.page.rows.push(opencode_record());
        d.summary_result = Some(Box::new(Totals {
            records: 13,
            ..Default::default()
        }));
        let (cursor, target) = d.step(-1).unwrap();
        assert!(matches!(cursor, UsagePosition::Previous(_)));
        assert_eq!(target, 1);
        d.begin(1, target);
        assert_eq!(d.number, 2);
        assert_eq!(d.summary().records, "13");
        assert!(d.step(-1).is_none());
        assert!(d.apply(1, None));
        assert!(d.failed && d.number == 2 && d.page.rows.len() == 1);
        d.begin(2, target);
        assert!(d.apply(
            2,
            Some(UsagePage {
                rows: (0..12).map(|_| opencode_record()).collect(),
                has_next: true,
                ..Default::default()
            })
        ));
        assert_eq!(d.number, 1);
        assert_eq!(d.summary().records, "13");
        assert!(view(&main).notice.is_empty());
    }

    #[test]
    fn opencode_row_and_fee_share_alias_title_and_short_id_fallback() {
        use slint::Model;
        let mut main = Main::new();
        main.usage_details.open_at(None);
        main.usage_details.page.rows.push(opencode_record());
        let check = |main: &Main, alias: Option<&str>, expected: &str| {
            let lookup = |key: &str| {
                assert_eq!(key, "abcd1234ef:opencode");
                alias.map(String::from)
            };
            let details = details_view(main, lookup);
            assert_eq!(details.has_sessions, !expected.is_empty());
            let row = details.rows.row_data(0).unwrap();
            let fee = record_fee(&main.usage_details.page.rows[0], lookup);
            assert_eq!(row.session.as_str(), expected);
            assert_eq!(fee.session, row.session);
            assert_eq!(fee.note, t::zero_logged());
            assert_eq!(row.counts, fee.counts);
            assert_eq!(row.counts.input, "13,464");
            assert_eq!(row.counts.output, "2,700");
            assert_eq!(row.counts.cache_read, "—");
            assert_eq!(row.counts.cache_write, "1,836");
            assert_eq!(row.total, "18,000");
        };
        check(&main, Some("本机别名"), "本机别名");
        check(&main, None, "上游名称");
        main.usage_details.page.rows[0]
            .session
            .as_mut()
            .unwrap()
            .title = None;
        check(&main, None, "会话 · abcd1234");
        main.usage_details.page.rows[0].session = None;
        check(&main, None, "");
    }

    #[test]
    fn unchanged_refresh_keeps_page_and_rejects_obsolete_labels() {
        let mut main = Main::new();
        let query = main.query();
        main.apply_report(query.clone(), Box::default(), Default::default());
        main.usage_details.open_at(None);
        main.usage_details.number = 3;
        main.usage_details.page_labels.request = Some(7);
        assert!(main.retains_page(&query, Default::default()));
        main.apply_report(query.clone(), Box::default(), Default::default());
        assert_eq!(main.usage_details.number, 3);
        assert!(!main.retains_page(&Query { end: None, ..query }, Default::default()));
        let labels = litetoken::app::Labels::default();
        assert!(main.usage_details.labels(7, &labels));
        main.usage_details.begin(8, 4);
        assert!(!main.usage_details.labels(7, &labels));
    }

    #[test]
    fn switching_filter_discards_old_rows_and_rejects_late_pages() {
        let mut details = Details::default();
        details.open_at(None);
        details.number = 2;
        details.page.has_previous = true;
        details.begin(11, 3);
        details.begin_first(12);
        assert!(!details.page.has_previous);
        assert!(!details.apply(11, None));
        assert!(details.selected_query(&Query::default()).is_none());
        assert!(details.apply(12, Some(UsagePage::default())));
        assert_eq!(
            details.selected_query(&Query::default()),
            Some(Query::default())
        );
    }

    #[test]
    fn csv_overrides_a_pinned_hour_without_changing_the_live_detail_summary() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let mut main = Main::new();
        main.apply_report(Query::default(), Box::default(), Default::default());
        main.usage_details.open_at(Some((day, day)));
        main.usage_details.options.local_hour = Some(10);
        main.usage_details.group = Some((true, "synthetic".into()));
        let (query, _) =
            crate::ui::data::file_query(&main, crate::domain::ExportKind::Details, (None, None))
                .unwrap();
        assert_eq!((query.start, query.end), (None, None));
        assert_eq!(query.model.as_deref(), Some("synthetic"));
        assert_eq!(main.usage_details.options.local_hour, Some(10));
        assert_eq!(main.usage_details.period, Some((day, day)));
    }

    #[test]
    fn rank_drill_restricts_the_live_detail_summary_without_overwriting_the_parent_filters() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let parent = Query {
            source: Some("codex".into()),
            ..Default::default()
        };
        let mut details = Details::default();
        details.open_at(Some((day, day)));
        details.options.local_hour = Some(10);
        details.group = Some((true, "synthetic".into()));
        let scope = details.selected_query(&parent).unwrap();
        assert_eq!(scope.source, parent.source);
        assert_eq!(scope.model.as_deref(), Some("synthetic"));
        assert_eq!(details.options.local_hour, Some(10));
        assert_eq!((scope.start, scope.end), (Some(day), Some(day)));
        details.clear_period();
        assert_eq!(details.selected_query(&parent), Some(parent.clone()));
        details.group = Some((false, "claude".into()));
        assert_eq!(
            details.query(&Query::default()).source.as_deref(),
            Some("claude")
        );
        details.leave();
        assert_eq!(details.query(&parent), parent);
    }

    #[test]
    fn hour_survives_refresh_and_sort_but_is_cleared_on_leave() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let q = Query::default();
        let mut details = Details::default();
        details.open_at(Some((day, day)));
        details.options.local_hour = Some(23);
        details.options.sort = UsageSort::Cost;
        details.cancel();
        let selected = details.selected_query(&q).unwrap();
        assert_eq!(details.options.local_hour, Some(23));
        assert_eq!(
            period_text((selected.start, selected.end), details.options.local_hour),
            "2026-12-23  23:00 – 24:00"
        );
        details.clear_period();
        assert_eq!(details.options.local_hour, None);
        details.options.local_hour = Some(1);
        details.leave();
        assert_eq!(details.options.sort, UsageSort::Cost);
        assert_eq!(details.options.local_hour, None);
    }

    #[test]
    fn obsolete_page_waits_at_most_one_sync_and_keeps_the_period() {
        let mut main = Main::new();
        let day = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        main.usage_details.open_at(Some((day, day)));
        main.usage_details.pending = Some((7, 2));
        main.usage_details.number = 1;
        main.usage_details.page.has_next = true;
        assert!(!main.usage_details.invalidate(6, true));
        assert!(main.usage_details.invalidate(7, true));
        let waiting = view(&main);
        assert!(waiting.pending && !waiting.can_next && !waiting.failed);
        assert!(waiting.notice.as_str().contains("同步完成"));
        assert!(!main.usage_details.apply(7, Some(UsagePage::default())));
        main.usage_details.cancel();
        main.usage_details.pending = Some((8, 1));
        assert!(main.usage_details.apply(8, Some(UsagePage::default())));
        let refreshed = view(&main);
        assert!(refreshed.has_period && !refreshed.pending);
        assert!(refreshed.notice.is_empty(), "page two never arrived");
        main.usage_details.number = 2;
        main.usage_details.pending = Some((9, 3));
        assert!(main.usage_details.invalidate(9, false));
        main.usage_details.begin_first(10);
        main.usage_details.apply(10, Some(UsagePage::default()));
        assert_eq!(view(&main).notice, t::scope_reset());
        main.usage_details.begin_first(11);
        main.usage_details.apply(11, Some(UsagePage::default()));
        assert!(view(&main).notice.is_empty());
        main.usage_details.leave();
        assert!(!main.usage_details.invalidate(8, false));
    }

    #[test]
    fn failed_filter_change_keeps_details_on_the_shown_scope_until_retry() {
        let mut main = Main::new();
        let old = Query {
            source: Some("claude".into()),
            model: Some("model-a".into()),
            ..Query::default()
        };
        main.apply_report(old, Box::default(), Default::default());
        main.usage_details.open_at(None);
        main.usage_details.page.has_next = true;
        main.source = Some("codex".into());
        main.model = Some("model-b".into());
        main.usage_details.cancel();
        main.surface.load = ReportLoad::Pending(42);
        assert_eq!(view(&main).filters.as_str(), "Claude Code · model-a");
        main.surface.load = ReportLoad::Failed;
        let failed = view(&main);
        assert!(failed.failed && !failed.can_next && !failed.can_previous);
        assert!(needs_report(&main));
        assert_eq!(failed.filters.as_str(), "Claude Code · model-a");
        main.apply_report(main.query(), Box::default(), Default::default());
        assert!(!needs_report(&main));
        assert_eq!(view(&main).filters.as_str(), "Codex CLI · model-b");
    }
}
