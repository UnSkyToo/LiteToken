//! Both periods share the overview's filtered stream, including its choice of
//! historical or local data for each tool and calendar day.
use chrono::{Days, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

use crate::domain::{ComparisonPeriod, ComparisonStatus, GroupBy, PeriodComparison, Query, Totals};
use crate::reporting::ReportBuilder;

use ComparisonStatus::*;

pub(super) struct Windows {
    previous: Window,
    current: Window,
    unsplittable: bool,
}

struct Window {
    start: NaiveDateTime,
    end: NaiveDateTime,
    from: i64,
    until: i64,
    usage: ReportBuilder,
}

impl Window {
    fn bound(local: NaiveDateTime, tz: &impl TimeZone) -> Result<i64, ComparisonStatus> {
        // Event timestamps are integer seconds. With an exact fractional
        // cutoff the event at the start of the same second still qualifies.
        let t = tz
            .from_local_datetime(&local)
            .single()
            .ok_or(AmbiguousTime)?;
        Ok(t.timestamp() + i64::from(t.timestamp_subsec_nanos() != 0))
    }

    fn new(
        start: NaiveDateTime,
        end: NaiveDateTime,
        tz: &impl TimeZone,
    ) -> Result<Self, ComparisonStatus> {
        Ok(Self {
            start,
            end,
            from: Self::bound(start, tz)?,
            until: Self::bound(end, tz)?,
            usage: ReportBuilder::default(),
        })
    }

    fn finish(self) -> (ComparisonPeriod, bool) {
        let report = self.usage.finish(GroupBy::Day, Vec::new(), Vec::new());
        let days = (self.end.date() - self.start.date()).num_days()
            + i64::from(self.end.time() != NaiveTime::MIN);
        let missing = report.daily.len() as i64 != days;
        (
            ComparisonPeriod {
                start: self.start,
                end: self.end,
                totals: report.totals,
                models: report.models,
                sources: report.sources,
            },
            missing,
        )
    }
}

impl Windows {
    pub(super) fn new(
        query: &Query,
        tz: &impl TimeZone,
        now: NaiveDateTime,
    ) -> Result<Self, ComparisonStatus> {
        let (start, last) = query.start.zip(query.end).ok_or(NotApplicable)?;
        if last < start || last > now.date() {
            return Err(NotApplicable);
        }
        let span = Days::new((last - start).num_days() as u64 + 1);
        let start = start.and_time(NaiveTime::MIN);
        let end = if last == now.date() {
            now
        } else {
            last.succ_opt()
                .ok_or(NotApplicable)?
                .and_time(NaiveTime::MIN)
        };
        Ok(Self {
            previous: Window::new(
                start.checked_sub_days(span).ok_or(NotApplicable)?,
                end.checked_sub_days(span).ok_or(NotApplicable)?,
                tz,
            )?,
            current: Window::new(start, end, tz)?,
            unsplittable: false,
        })
    }

    pub(super) fn previous_start(&self) -> NaiveDate {
        self.previous.start.date()
    }

    pub(super) fn cutoffs(&self) -> [i64; 2] {
        [self.previous.until, self.current.until]
    }

    pub(super) fn add(
        &mut self,
        date: NaiveDate,
        timestamp: Option<i64>,
        app: &str,
        model: &str,
        totals: &Totals,
    ) {
        let period = if date < self.current.start.date() {
            &mut self.previous
        } else {
            &mut self.current
        };
        if let Some(timestamp) = timestamp {
            if !(period.from..period.until).contains(&timestamp) {
                return;
            }
        } else if date == period.end.date() {
            // No part of a day starting exactly at the cutoff is requested.
            self.unsplittable |= period.end.time() != NaiveTime::MIN;
            return;
        }
        period.usage.add(date, app, model, totals, false);
    }

    pub(super) fn finish(
        result: Result<Self, ComparisonStatus>,
        tz: &impl TimeZone,
    ) -> PeriodComparison {
        let pair = match result {
            Ok(pair) => pair,
            Err(status) => {
                return PeriodComparison {
                    status,
                    ..Default::default()
                };
            }
        };
        // Local can reflect a system timezone change while SQLite is reading.
        // Do not publish a comparison if any boundary changed in the meantime.
        for w in [&pair.current, &pair.previous] {
            if Window::bound(w.start, tz) != Ok(w.from) || Window::bound(w.end, tz) != Ok(w.until) {
                return PeriodComparison {
                    status: AmbiguousTime,
                    ..Default::default()
                };
            }
        }
        let (previous, missing_previous) = pair.previous.finish();
        let (current, missing_current) = pair.current.finish();
        let status = if pair.unsplittable {
            DailyHistory
        } else if previous.totals.records == 0 {
            NoPrevious
        } else if current.totals.records == 0 {
            NoCurrent
        } else if missing_previous || missing_current {
            MissingDays
        } else {
            Ready
        };
        PeriodComparison {
            previous,
            current,
            status,
        }
    }
}

#[cfg(test)]
mod tests;
