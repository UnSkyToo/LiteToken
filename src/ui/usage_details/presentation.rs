//! Project the displayed page and its independent summary into Slint values.
use super::Details;
use crate::domain::{Totals, UsageDetail, UsageSort, app_label};
use crate::pricing::{PriceBasis, UNITS_PER_USD, rate_label};
use crate::ui::slint_main::{
    FilterSummaryView, RecordCounts, RecordFeePart, RecordFeeView, UsageDetailView,
    UsageDetailsView, list,
};
use crate::ui::view::{
    cache_hit_rate, date_text, format_count, label_value, model_name, token_count,
};
use crate::ui::{Main, ReportLoad};
use chrono::{Local, TimeZone};
use litetoken::i18n::t;

impl Details {
    // Keep the totals rather than formatted labels across language previews.
    pub(super) fn summary(&self) -> FilterSummaryView {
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
}

pub(in crate::ui) fn period_text(dates: crate::ui::DateBounds, hour: Option<u32>) -> String {
    let date = date_text(dates);
    match hour {
        Some(h) => format!("{date}  {}", crate::ui::view::hour_label(h)),
        None => date,
    }
}

pub(in crate::ui) fn unestimated_note(totals: &Totals) -> String {
    match totals.unestimated_records {
        0 => String::new(),
        n => t::unestimated_count(&format_count(Some(n))),
    }
}

pub(in crate::ui) fn summary_view(totals: &Totals) -> FilterSummaryView {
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
    crate::ui::view::session_title(&selector, label.as_deref(), session.title.as_deref()).0
}

pub(in crate::ui) fn view(ui: &crate::ui::Ui) -> UsageDetailsView {
    details_view(&ui.main, |key| ui.backend.analysis_label(key))
}

pub(super) fn details_view(
    main: &Main,
    alias: impl Fn(&str) -> Option<String>,
) -> UsageDetailsView {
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
        filters: crate::ui::view::filter_caption(source, model).into(),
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
        } else if details.restarted && details.number == 1 && !details.failed() {
            t::scope_reset()
        } else {
            ""
        }
        .into(),
        failed: details.failed() || main.surface.failed(),
        can_previous: !main.surface.failed() && details.page.has_previous,
        can_next: !main.surface.failed() && details.page.has_next,
    }
}

pub(in crate::ui) fn record_fee(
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
        Some(ZeroReason::Quoted) => crate::ui::view::join_parts(source, t::zero_quoted()),
        Some(ZeroReason::EstimateFailed) => crate::ui::view::join_parts(source, t::zero_failed()),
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

pub(in crate::ui) fn exact_cost(amount: u128) -> String {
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
