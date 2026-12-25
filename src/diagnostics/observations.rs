use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use super::{Event, active, send};
use crate::app::{SyncMode, Update};
use crate::collect::SourceStats;
use crate::domain::{Query, Report, Source, Totals, UsageOptions, UsageSort};
use crate::reporting::merge_totals;
use chrono::{Datelike, NaiveDate};
use serde::Serialize;

// One serial sync worker per desktop instance. Do not log upstream IDs.
static RUN: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Sync {
    id: u64,
    start: Instant,
    full: bool,
}

impl Sync {
    pub(crate) fn begin(mode: SyncMode, full: bool) -> Self {
        REBUILT.set(None);
        let id = RUN.fetch_add(1, Relaxed) + 1;
        let mode = match mode {
            SyncMode::Automatic => "automatic",
            SyncMode::Manual => "manual",
            SyncMode::Settings => "settings",
        };
        send(Event::SyncStart { sync: id, mode });
        Self {
            id,
            full,
            start: Instant::now(),
        }
    }

    pub(crate) fn usage_ready(&self) {
        send(Event::UsageReady {
            sync: self.id,
            elapsed_us: micros(self.start),
        });
    }

    pub(crate) fn maintenance(&self, since: Instant, hours: Option<usize>) {
        send(Event::Maintenance {
            sync: self.id,
            elapsed_us: micros(since),
            hours,
            rebuilt_utc_hours: REBUILT.take(),
        });
    }

    pub(crate) fn end(self, outcome: &'static str, changes: Option<usize>) {
        send(Event::SyncEnd {
            sync: self.id,
            full: self.full,
            elapsed_us: micros(self.start),
            outcome,
            changes,
        });
    }
}

fn micros(start: Instant) -> u64 {
    start.elapsed().as_micros() as u64
}

pub(crate) fn source(start: Instant, tool: Source, stats: &SourceStats) {
    send(Event::Source {
        sync: RUN.load(Relaxed),
        source: tool.id(),
        // The OpenCode reader may already be done when the writer reaches
        // its slot. Don't count the wait for that same read twice.
        elapsed_us: start.elapsed().max(stats.read_ahead).as_micros() as u64,
        found: stats.found,
        files: stats.files,
        compressed: stats.compressed_files,
        changes: stats.changes,
        skipped: stats.skipped,
        io_errors: stats.io_errors,
        conflicts: stats.conflicts,
    });
}

thread_local! {
    static REBUILT: Cell<Option<(i64, i64)>> = const { Cell::new(None) };
    // Confined to the existing report worker. Cleared for every attempt.
    static CACHE: Cell<Option<&'static str>> = const { Cell::new(None) };
}

// Existing committed dirty-hour batches are ordered. Only retain the
// outside bounds, never read the database to populate diagnostics.
pub(crate) fn maintained(hours: &[i64]) {
    if active()
        && let (Some(&first), Some(&last)) = (hours.first(), hours.last())
    {
        let (lo, hi) = REBUILT.get().unwrap_or((first, last));
        REBUILT.set(Some((lo.min(first), hi.max(last))));
    }
}

pub(crate) fn cache_hit(kind: &'static str) {
    CACHE.set(Some(kind));
}

#[derive(Serialize)]
pub(crate) struct Read {
    request: u64,
    kind: &'static str,
    source_filter: bool,
    model_filter: bool,
    days: Option<i64>,
    sort: Option<&'static str>,
    unpriced_only: bool,
    wait_us: u64,
    elapsed_us: u64,
    outcome: &'static str,
    rows: Option<u64>,
    cache: Option<&'static str>,
    #[serde(skip)]
    start: Instant,
}

impl Read {
    pub(crate) fn begin(
        request: u64,
        kind: &'static str,
        query: &Query,
        options: Option<UsageOptions>,
        queued: Instant,
    ) -> Self {
        CACHE.set(None);
        Self {
            request,
            kind,
            source_filter: query.source.is_some(),
            model_filter: query.model.is_some(),
            days: query
                .start
                .zip(query.end)
                .map(|(a, b)| (b - a).num_days() + 1),
            sort: options.map(|o| match o.sort {
                UsageSort::Cost => "cost",
                UsageSort::Time => "time",
                UsageSort::Tokens => "tokens",
            }),
            unpriced_only: options.is_some_and(|o| o.unpriced_only),
            wait_us: micros(queued),
            elapsed_us: 0,
            rows: None,
            cache: None,
            outcome: "ok",
            start: Instant::now(),
        }
    }

    pub(crate) fn finish(mut self, update: Option<&Update>, cancelled: bool, failed: bool) {
        self.elapsed_us = micros(self.start);
        self.cache = CACHE.take();
        self.rows = match update {
            Some(Update::Report { report, .. }) => Some(report.totals.records),
            Some(Update::Analysis {
                result: Some(page), ..
            }) => Some(page.group_count as u64),
            Some(Update::UsagePage {
                page: Some(page), ..
            }) => Some(page.rows.len() as u64),
            Some(Update::UsageSummary {
                totals: Some(t), ..
            }) => Some(t.records),
            _ => None,
        };
        self.outcome = match update {
            _ if cancelled => "cancelled",
            _ if failed => "error",
            None => "retry",
            Some(Update::ReportStale { .. }) => "stale",
            Some(Update::Analysis {
                result: Some(page), ..
            }) if page.stale => "stale",
            _ => "ok",
        };
        send(Event::Query { read: self });
        if let Some(Update::Report {
            query,
            report: data,
            version,
            ..
        }) = update
        {
            report(query, data, version.review_luna);
        }
    }
}

// Only aggregates the app has already calculated, on unfiltered scopes.
// Keeping numeric dates and a small closed list of source IDs avoids
// persisting arbitrary model names, paths, request data or session keys.
#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
pub(super) struct Point {
    from: Option<i64>,
    through: Option<i64>,
    source: Option<&'static str>,
    review_luna: bool,
    records: u64,
    tokens: Option<u64>,
    priced: u64,
    cost_units: Option<u128>,
    incomplete: bool,
    sample_records: u64,
    sample_input: u128,
    sample_read: u128,
}

fn date(d: NaiveDate) -> i64 {
    i64::from(d.year()) * 10000 + i64::from(d.month() * 100 + d.day())
}

fn point(
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    source: Option<Source>,
    review_luna: bool,
    totals: &Totals,
) -> Point {
    Point {
        from: start.map(date),
        through: end.map(date),
        source: source.map(|s| s.id()),
        review_luna,
        records: totals.records,
        tokens: totals.total,
        priced: totals.priced_records,
        cost_units: totals.estimated_usd,
        incomplete: totals.incomplete,
        sample_records: totals.cache_sample.records,
        sample_input: totals.cache_sample.input,
        sample_read: totals.cache_sample.read,
    }
}

fn report(query: &Query, report: &Report, luna: bool) {
    if !active() || query.source.is_some() || query.model.is_some() {
        return;
    }
    let emit = |source, totals: &Totals| {
        send(Event::Totals {
            point: point(query.start, query.end, source, luna, totals),
        })
    };
    emit(None, &report.totals);
    let mut all = Totals::default();
    for row in &report.sources {
        merge_totals(&mut all, &row.totals);
        if let Some(source) = Source::ALL.into_iter().find(|s| s.id() == row.name) {
            emit(Some(source), &row.totals);
        }
    }
    if all != report.totals {
        super::fault("source_totals");
    }
    for day in report.daily.iter().rev().take(14) {
        send(Event::Totals {
            point: point(Some(day.date), Some(day.date), None, luna, &day.totals),
        });
    }
}

// Never suppress a correction back to an earlier value in the same scope.
#[derive(Default)]
pub(super) struct Recent(VecDeque<Point>);

impl Recent {
    pub(super) fn changed(&mut self, point: &Point) -> bool {
        let key = |p: &Point| (p.from, p.through, p.source, p.review_luna);
        if let Some(old) = self.0.iter_mut().find(|p| key(p) == key(point)) {
            if old == point {
                return false;
            }
            *old = *point;
        } else {
            if self.0.len() == 96 {
                self.0.pop_front();
            }
            self.0.push_back(*point);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::CacheSample;

    #[test]
    fn suppresses_only_repeated_identical_observations() {
        let mut recent = Recent::default();
        let d = NaiveDate::from_ymd_opt(2026, 12, 31);
        let empty = point(d, d, None, false, &Totals::default());
        let zero = point(
            d,
            d,
            None,
            false,
            &Totals {
                records: 1,
                total: Some(0),
                priced_records: 1,
                estimated_usd: Some(0),
                cache_sample: CacheSample {
                    input: 10,
                    read: 0,
                    records: 1,
                },
                ..Default::default()
            },
        );
        assert!(recent.changed(&empty));
        assert!(!recent.changed(&empty));
        assert!(recent.changed(&zero));
        assert!(recent.changed(&empty));
        assert!(recent.changed(&Point {
            review_luna: true,
            ..empty
        }));
        assert!(recent.changed(&Point {
            source: Some("codex"),
            ..empty
        }));
        assert_eq!(zero.cost_units, Some(0));
        assert_eq!(empty.cost_units, None);
        for day in 0..300 {
            recent.changed(&Point {
                from: Some(day),
                ..empty
            });
        }
        assert_eq!(recent.0.len(), 96);
    }

    #[test]
    fn filters_never_serialize_their_values() {
        let query = Query {
            source: Some("not-a-source-secret".into()),
            model: Some("private-model-name".into()),
            ..Default::default()
        };
        let read = Read::begin(7, "details", &query, None, Instant::now());
        let encoded = serde_json::to_string(&Event::Query { read }).unwrap();
        assert!(!encoded.contains("secret") && !encoded.contains("private-model-name"));
        assert!(
            encoded.contains("\"source_filter\":true") && encoded.contains("\"model_filter\":true")
        );
    }
}
