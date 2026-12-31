//! Detail navigation, cursor validity and late reply handling. No widget or I/O calls.
use crate::domain::{Query, Totals, UsageOptions, UsagePage, UsagePosition};
use chrono::NaiveDate;

#[derive(Default)]
pub(in crate::ui) struct Details {
    pub(super) open: bool,
    pub(super) period: Option<(NaiveDate, NaiveDate)>,
    // A drill-down restricts this list and its CSV only, not the parent report.
    pub(super) group: Option<(bool, String)>,
    pub(super) options: UsageOptions,
    pub(super) page: UsagePage,
    // Full selection on the same snapshot as the current page.
    pub(super) summary_result: Option<Box<Totals>>,
    pub(super) summary_failed: bool,
    pub(super) summary_request: Option<u64>,
    pub(in crate::ui) page_labels: crate::ui::PageLabels,
    pub(super) number: usize,
    pub(super) pending: Option<(u64, usize)>,
    failed_page: Option<usize>,
    pub(super) waiting_for_sync: bool,
    pub(super) restarted: bool,
}

impl Details {
    pub(super) fn failed(&self) -> bool {
        self.failed_page.is_some()
    }

    pub(in crate::ui) fn export_failed(&self) -> bool {
        self.open && self.failed()
    }

    pub(in crate::ui) fn selected_query(&self, report: &Query) -> Option<Query> {
        if self.open && (self.pending.is_some() || self.waiting_for_sync || self.failed()) {
            return None;
        }
        Some(self.query(report))
    }

    pub(super) fn open_at(&mut self, period: Option<(NaiveDate, NaiveDate)>) {
        self.leave();
        self.open = true;
        self.period = period;
    }

    pub(in crate::ui) fn leave(&mut self) {
        *self = Self {
            options: UsageOptions {
                local_hour: None,
                ..self.options
            },
            ..Self::default()
        };
    }

    pub(in crate::ui) fn cancel(&mut self) {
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
        self.failed_page = None;
    }

    pub(in crate::ui) fn invalidate(&mut self, id: u64, busy: bool) -> bool {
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

    pub(in crate::ui) fn clear_period(&mut self) {
        self.period = None;
        self.group = None;
        self.options.local_hour = None;
    }

    // Grouped details wait for the pin. Do not launch another stale read
    // when the pin has already exhausted its automatic refresh.
    pub(in crate::ui) fn fail_grouped(&mut self) {
        if self.grouped() {
            self.failed_page = Some(1);
        }
    }

    pub(in crate::ui) fn grouped(&self) -> bool {
        self.open && self.group.is_some()
    }

    // A new scope/sort starts at page one. Paging back to page one uses
    // a cursor and must keep the old page and summary until the reply.
    pub(super) fn begin_first(&mut self, id: u64) {
        self.cancel();
        self.begin(id, 1);
    }

    pub(super) fn begin(&mut self, id: u64, number: usize) {
        if self.summary_request.is_some() || self.summary_failed {
            self.close_summary();
        }
        self.page_labels = Default::default();
        self.pending = Some((id, number));
        self.failed_page = None;
    }

    pub(super) fn close_summary(&mut self) {
        self.summary_request = None;
        self.summary_result = None;
        self.summary_failed = false;
    }

    pub(super) fn begin_summary(&mut self, id: u64) -> bool {
        if self.summary_result.is_some() || self.summary_request.is_some() {
            return false;
        }
        self.summary_failed = false;
        self.summary_request = Some(id);
        true
    }

    pub(in crate::ui) fn apply_summary(&mut self, id: u64, totals: Option<&Totals>) -> bool {
        if self.summary_request != Some(id) || !self.open {
            return false;
        }
        self.summary_request = None;
        self.summary_failed = totals.is_none();
        self.summary_result = totals.cloned().map(Box::new);
        true
    }

    pub(super) fn query(&self, report: &Query) -> Query {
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

    pub(in crate::ui) fn apply(&mut self, id: u64, page: Option<UsagePage>) -> bool {
        let Some((pending_id, number)) = self.pending else {
            return false;
        };
        if pending_id != id {
            return false;
        }
        self.pending = None;
        self.failed_page = Some(number);
        let first = number == 1 && self.number == 0;
        if let Some(page) = page.filter(|page| first || !page.rows.is_empty()) {
            self.page_labels.request = Some(id);
            self.page = page;
            self.number = number;
            self.restarted &= number == 1;
            self.failed_page = None;
        } else if first {
            self.page = UsagePage::default();
            self.number = 1;
        }
        true
    }

    pub(in crate::ui) fn labels(&mut self, id: u64, labels: &litetoken::app::Labels) -> bool {
        if !self.page_labels.accept(id, labels) {
            return false;
        }
        labels.apply_usage(&mut self.page);
        true
    }

    pub(super) fn reload_target(&self) -> (UsagePosition, usize) {
        // Failed turns retain the exact boundary rows until cancel() resets
        // the snapshot or scope. Returning to page one still needs Previous.
        self.failed_page
            .and_then(|target| self.boundary(target.cmp(&self.number)))
            .unwrap_or((UsagePosition::First, 1))
    }

    pub(super) fn step(&self, direction: i32) -> Option<(UsagePosition, usize)> {
        if self.pending.is_some() || self.failed() {
            return None;
        }
        self.boundary(direction.cmp(&0))
    }

    fn boundary(&self, direction: std::cmp::Ordering) -> Option<(UsagePosition, usize)> {
        if direction.is_lt() && self.page.has_previous {
            let cursor = self.page.rows.first()?.cursor.clone();
            return Some((
                UsagePosition::Previous(cursor),
                self.number.saturating_sub(1).max(1),
            ));
        }
        if direction.is_gt() && self.page.has_next {
            let cursor = self.page.rows.last()?.cursor.clone();
            return Some((UsagePosition::Next(cursor), self.number.saturating_add(1)));
        }
        None
    }
}
