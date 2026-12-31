//! Translate desktop actions into detail requests and present their results.
mod presentation;
mod state;
#[cfg(test)]
mod tests;

use super::{Kind, Main, ReportLoad, slint_main, with_ui};
use crate::domain::{UsagePosition, UsageSort};
use chrono::NaiveDate;
pub(super) use presentation::{exact_cost, record_fee, unestimated_note, view};
#[cfg(test)]
pub(super) use presentation::{period_text, summary_view};
pub(super) use state::Details;

#[cfg(test)]
use {
    super::slint_main::UsageDetailsView,
    crate::domain::{Query, Totals, UsageDetail, UsagePage},
    crate::pricing::PriceBasis,
    litetoken::i18n::t,
    presentation::details_view,
};

impl Details {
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
    } else if let Some((position, number)) = with_ui(|ui| ui.main.usage_details.reload_target()) {
        request(position, number);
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

pub(super) fn show_record_fee(index: i32) {
    let view = with_ui(|ui| {
        let details = &ui.main.usage_details;
        if details.pending.is_some() || details.failed() || ui.main.surface.load != ReportLoad::Idle
        {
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
