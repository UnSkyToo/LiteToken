use chrono::{Local, TimeZone};

use crate::domain::{UsagePage, UsagePosition, app_label};
use crate::pricing::UNITS_PER_USD;

use super::slint_main::{self, UsageDetailView, UsageDetailsView, list};
use super::view::{format_count, model_name};
use super::{Kind, Ui, with_ui};

#[derive(Default)]
pub(super) struct Details {
    page: UsagePage,
    number: usize,
    pending: Option<(u64, usize)>,
    failed: bool,
}

impl Details {
    pub(super) fn cancel(&mut self) {
        self.pending = None;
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
        if let Some(page) = page.filter(|page| number == 1 || !page.rows.is_empty()) {
            self.page = page;
            self.number = number;
            self.failed = false;
        }
        true
    }

    fn step(&self, direction: i32) -> Option<(UsagePosition, usize)> {
        if self.pending.is_some() || self.failed {
            return None;
        }
        if direction < 0 && self.page.has_newer {
            let cursor = self.page.rows.first()?.cursor.clone();
            return Some((
                UsagePosition::Newer(cursor),
                self.number.saturating_sub(1).max(1),
            ));
        }
        if direction > 0 && self.page.has_older {
            let cursor = self.page.rows.last()?.cursor.clone();
            return Some((UsagePosition::Older(cursor), self.number.saturating_add(1)));
        }
        None
    }
}

pub(super) fn first_page() {
    request(UsagePosition::Newest, 1);
}

pub(super) fn step(direction: i32) {
    if let Some((position, number)) = with_ui(|ui| ui.main.usage_details.step(direction)).flatten()
    {
        request(position, number);
    }
}

fn request(position: UsagePosition, number: usize) {
    let requested = with_ui(|ui| {
        if !ui.is_open(Kind::Main) || ui.main.surface.pending {
            return false;
        }
        let Some(report) = ui.main.report.as_ref() else {
            return false;
        };
        ui.next_request = ui.next_request.wrapping_add(1);
        let id = ui.next_request;
        ui.main.usage_details.pending = Some((id, number));
        ui.main.usage_details.failed = false;
        ui.backend
            .request_usage_page(id, report.query.clone(), position);
        true
    });
    if requested == Some(true) {
        slint_main::refresh_usage_details();
    }
}

pub(super) fn view(ui: &Ui) -> UsageDetailsView {
    let details = &ui.main.usage_details;
    UsageDetailsView {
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
                        input: format_count(totals.fresh_input).into(),
                        output: format_count(totals.output).into(),
                        cache_read: format_count(totals.cache_read).into(),
                        cache_write: format_count(totals.cache_write).into(),
                        cost: detail_cost(totals.estimated_usd).into(),
                        cost_source: match totals.estimated_usd {
                            Some(_) if totals.recorded_cost_records > 0 => "日志金额",
                            Some(_) => "估算",
                            None => "",
                        }
                        .into(),
                    }
                })
                .collect(),
        ),
        page: format!("第 {} 页", details.number.max(1)).into(),
        pending: details.pending.is_some(),
        failed: details.failed,
        has_history: ui
            .main
            .displayed_report()
            .is_some_and(|report| report.totals.historical_records > 0),
        can_newer: details.page.has_newer,
        can_older: details.page.has_older,
    }
}

fn detail_cost(amount: Option<u128>) -> String {
    const PRECISION: u128 = 10_000;
    const UNITS: u128 = UNITS_PER_USD / PRECISION;
    let Some(amount) = amount else {
        return "未计价".to_owned();
    };
    if amount > 0 && amount < UNITS {
        return "<$0.0001".to_owned();
    }
    let scaled = amount / UNITS + u128::from(amount % UNITS >= UNITS / 2);
    format!("${}.{:04}", scaled / PRECISION, scaled % PRECISION)
}
