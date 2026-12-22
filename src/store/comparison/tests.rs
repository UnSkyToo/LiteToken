use super::*;
use crate::domain::{Cursor, Report, Source, Tokens, UsageEvent};
use crate::pricing::{CODEX_AUTO_REVIEW_MODEL, UNITS_PER_USD};
use crate::store::{
    ReportReader, Store,
    read::{ReportMode, report_snapshot},
};
use chrono::{FixedOffset, LocalResult, Utc};
use std::path::Path;

fn event(key: &str, timestamp: i64, count: u64, usd: Option<u128>) -> UsageEvent {
    UsageEvent {
        source: Source::Codex,
        key: key.into(),
        timestamp,
        model: Some("sample".into()),
        tokens: Tokens {
            input: Some(count),
            output: Some(0),
            cache_read: Some(0),
            ..Tokens::default()
        },
        recorded_cost: usd.map(|d| d * UNITS_PER_USD),
        revision: None,
    }
}

fn query(now: NaiveDateTime, days: u64) -> Query {
    Query {
        start: Some(now.date() - Days::new(days - 1)),
        end: Some(now.date()),
        ..Query::default()
    }
}

fn report(store: &Store, query: &Query, now: NaiveDateTime, luna: bool) -> Report {
    report_snapshot(
        &store.connection,
        query,
        &Utc,
        luna,
        ReportMode::Compare(now),
        || false,
    )
    .unwrap()
    .unwrap()
    .1
}

#[test]
fn cutoffs_split_both_hours_and_leave_the_overview_intact() {
    let now = "2024-03-01T14:27:33".parse::<NaiveDateTime>().unwrap();
    let t = now.and_utc().timestamp();
    let last = t - 86400;
    let q = query(now, 1);
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut events = [
        event("baseline", last - 1, 800_000, Some(8)),
        event("excluded", last, 10, Some(70)),
        event("start", t - (14 * 3600 + 27 * 60 + 33), 970_000, Some(10)),
        event("a", t - 1, 10_000, None),
        event("b", t - 2, 10_000, None),
        event("c", t - 3, 10_000, None),
        event("at-end", t, 999, Some(90)),
        event("future", t + 3600, 1, Some(3)),
    ];
    events[3].source = Source::Claude;
    events[4].model = None;
    store
        .apply_batch("file", &Cursor::default(), &events)
        .unwrap();
    let raw = report(&store, &q, now, false);
    store.refresh_rollups().unwrap();
    let mut rolled = report(&store, &q, now, false);
    assert_eq!(raw, rolled);
    let pair = rolled.comparison.take().unwrap();
    assert_eq!(rolled, store.report_in_timezone(&q, &Utc).unwrap());
    assert_eq!(rolled.totals.total, Some(1_001_000));
    assert_eq!(pair.status, Ready);
    assert_eq!(pair.previous.end, now - Days::new(1));
    assert_eq!(pair.current.end, now);
    assert_eq!(pair.current.totals.total, Some(1_000_000));
    assert_eq!(pair.previous.totals.total, Some(800_000));
    assert_eq!(pair.previous.totals.estimated_usd, Some(8 * UNITS_PER_USD));
    assert_eq!(pair.current.totals.estimated_usd, Some(10 * UNITS_PER_USD));
    assert_eq!(pair.current.totals.unpriced.count(), 3);
    assert_eq!(pair.current.models.len(), 2);
    assert_eq!(pair.current.sources.len(), 2);
    let filtered = Query {
        source: Some("codex".into()),
        model: Some("sample".into()),
        ..q
    };
    let cmp = report(&store, &filtered, now, false).comparison.unwrap();
    assert_eq!(cmp.current.totals.total, Some(980_000));
    assert_eq!(cmp.previous.totals.total, Some(800_000));
}

#[test]
fn calendar_windows_ignore_bucketing_and_use_local_dates() {
    for (now, days, previous) in [
        ("2024-03-07T14:00:00", 7, "2024-02-29T14:00:00"),
        ("2025-01-15T14:00:00", 30, "2024-12-16T14:00:00"),
    ] {
        let now = now.parse().unwrap();
        let q = query(now, days);
        let tz = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let t = tz.from_local_datetime(&now).unwrap().timestamp();
        let mut events = (0..days * 2)
            .map(|i| event(&i.to_string(), t - i as i64 * 86400 - 1, 10, Some(0)))
            .collect::<Vec<_>>();
        events.push(event("only-in-utc", t + 1, 11, Some(1)));
        store
            .apply_batch("file", &Cursor::default(), &events)
            .unwrap();
        store.refresh_rollups().unwrap();
        for group in [GroupBy::Day, GroupBy::Week, GroupBy::Month] {
            let q = Query { group, ..q.clone() };
            let cmp = report_snapshot(
                &store.connection,
                &q,
                &tz,
                false,
                ReportMode::Compare(now),
                || false,
            )
            .unwrap()
            .unwrap()
            .1
            .comparison
            .unwrap();
            assert_eq!(cmp.status, Ready);
            assert_eq!(cmp.previous.end, previous.parse::<NaiveDateTime>().unwrap());
            assert_eq!(
                cmp.previous.start,
                (now.date() - Days::new(days * 2 - 1)).and_time(NaiveTime::MIN)
            );
            assert_eq!(cmp.current.totals.records, days);
            assert_eq!(cmp.previous.totals.records, days);
            let utc = report(&store, &q, now, false).comparison.unwrap();
            assert_eq!(utc.current.totals.records, days + 1);
            assert_eq!(utc.status, Ready);
        }
        let past = Windows::new(&q, &tz, now + Days::new(1)).unwrap();
        assert_eq!(past.previous.end, past.current.start);
        assert_eq!(
            past.current.end,
            (now.date() + Days::new(1)).and_time(NaiveTime::MIN)
        );
    }
}

#[test]
fn historical_precedence_is_resolved_before_testing_for_partial_days() {
    let now = "2024-04-02T13:00:00".parse::<NaiveDateTime>().unwrap();
    let t = now.and_utc().timestamp();
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store
        .apply_batch(
            "file",
            &Cursor::default(),
            &[
                event("today", t - 1, 100, Some(1)),
                event("prior", t - 86401, 80, Some(2)),
            ],
        )
        .unwrap();
    store.connection.execute_batch(
        "CREATE TABLE imported_daily_usage(
            date, app, model, records, input_tokens, fresh_input_tokens, output_tokens, total_tokens,
            cache_read_tokens, cache_write_tokens, cost_units, incomplete, preferred);
         INSERT INTO imported_daily_usage (date,app,model,records,total_tokens,cost_units,incomplete,preferred)
         VALUES ('2024-04-01','codex','saved',-9223372036854775807,-9223372036854775798,'101',0,1);"
    ).unwrap();
    let q = query(now, 1);
    let partial = report(&store, &q, now, false);
    let cmp = partial.comparison.unwrap();
    assert_eq!(cmp.status, DailyHistory);
    assert_eq!(partial.totals.total, Some(100));
    assert_eq!(cmp.previous.totals.records, 0);
    let complete = report(&store, &q, now + Days::new(1), false)
        .comparison
        .unwrap();
    assert_eq!(complete.status, Ready);
    assert_eq!(complete.previous.totals.estimated_usd, Some(101));
    assert_eq!(complete.previous.totals.total, Some(10));
    store
        .connection
        .execute("UPDATE imported_daily_usage SET preferred=0", [])
        .unwrap();
    store.refresh_rollups().unwrap();
    let local = report(&store, &q, now, false).comparison.unwrap();
    assert_eq!(local.status, Ready);
    assert_eq!(local.previous.totals.total, Some(80));
    let saved = Query {
        model: Some("saved".into()),
        ..q
    };
    assert_eq!(
        report(&store, &saved, now, false)
            .comparison
            .unwrap()
            .status,
        NoPrevious
    );
}

#[test]
fn main_reader_fixes_one_snapshot_and_review_policy_and_can_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("对比 样本.db");
    let mut writer = Store::open(&path).unwrap();
    let date = NaiveDate::from_ymd_opt(2020, 2, 1).unwrap();
    let midnight = chrono::Local
        .from_local_datetime(&date.and_time(NaiveTime::MIN))
        .unwrap()
        .timestamp();
    let mut rows = [
        event("before", midnight - 1, 0, None),
        event("at", midnight, 100, None),
        event("after", midnight + 86400, 777, None),
    ];
    for row in &mut rows {
        row.model = Some(CODEX_AUTO_REVIEW_MODEL.into());
    }
    writer
        .apply_batch("fixture", &Cursor::default(), &rows)
        .unwrap();
    writer.refresh_rollups().unwrap();
    let q = query(date.and_time(NaiveTime::MIN), 1);
    let reader = ReportReader::open(&path).unwrap();
    let mut append = Some([
        event("new", midnight - 2, 2, Some(1)),
        event("later", midnight + 1, 3, Some(2)),
    ]);
    let (first, mut report) = reader
        .comparison_report_interruptible(&q, false, || {
            if let Some(rows) = append.take() {
                writer
                    .apply_batch("append", &Cursor::default(), &rows)
                    .unwrap();
            }
            false
        })
        .unwrap()
        .unwrap();
    let cmp = report.comparison.take().unwrap();
    assert_eq!(cmp.status, Ready);
    assert_eq!(cmp.previous.totals.total, Some(0));
    assert_eq!(cmp.current.totals.total, Some(100));
    assert_eq!(cmp.current.totals.estimated_usd, Some(0));
    assert_eq!(cmp.current.totals.cache_sample.input, 100);
    assert_eq!(report.totals, cmp.current.totals);
    let mut checks = 0;
    assert!(
        reader
            .comparison_report_interruptible(&q, true, || {
                checks += 1;
                checks == 2
            })
            .unwrap()
            .is_none()
    );
    let (second, mut report) = reader
        .comparison_report_interruptible(&q, true, || false)
        .unwrap()
        .unwrap();
    let cmp = report.comparison.take().unwrap();
    assert_eq!(report, reader.report(&q, true).unwrap());
    assert!(second.generation > first.generation);
    assert_eq!(cmp.previous.totals.total, Some(2));
    assert_eq!(cmp.current.totals.total, Some(103));
    assert_eq!(
        cmp.current.totals.estimated_usd,
        Some(2 * UNITS_PER_USD + 20_000_000)
    );
}

#[test]
fn distinguishes_missing_days_absent_records_and_ineligible_ranges() {
    let now = "2024-01-01T14:00:00".parse::<NaiveDateTime>().unwrap();
    let t = now.and_utc().timestamp();
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store
        .apply_batch(
            "data",
            &Cursor::default(),
            &[
                event("yesterday", t - 86401, 10, Some(1)),
                event("older", t - 3 * 86400, 10, Some(1)),
            ],
        )
        .unwrap();
    let status = |q: Query| report(&store, &q, now, false).comparison.unwrap().status;
    assert_eq!(status(query(now, 1)), NoCurrent);
    assert_eq!(status(query(now, 2)), MissingDays);
    assert_eq!(status(query(now, 7)), NoPrevious);
    assert_eq!(status(query(now + Days::new(1), 3)), NotApplicable);
    assert_eq!(status(Query::default()), NotApplicable);
}

#[test]
fn ambiguous_or_skipped_cutoffs_hide_both_windows() {
    #[derive(Clone)]
    struct Transition(NaiveDateTime, LocalResult<FixedOffset>);
    impl TimeZone for Transition {
        type Offset = FixedOffset;
        fn from_offset(_: &FixedOffset) -> Self {
            unreachable!()
        }
        fn offset_from_local_date(&self, _: &NaiveDate) -> LocalResult<FixedOffset> {
            unreachable!()
        }
        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
            if *local == self.0 {
                self.1
            } else {
                LocalResult::Single(FixedOffset::east_opt(0).unwrap())
            }
        }
        fn offset_from_utc_date(&self, _: &NaiveDate) -> FixedOffset {
            unreachable!()
        }
        fn offset_from_utc_datetime(&self, _: &NaiveDateTime) -> FixedOffset {
            unreachable!()
        }
    }
    let now = "2024-03-11T02:30:00".parse::<NaiveDateTime>().unwrap();
    for date in [now, now - Days::new(1)] {
        for result in [
            LocalResult::None,
            LocalResult::Ambiguous(
                FixedOffset::east_opt(0).unwrap(),
                FixedOffset::east_opt(3600).unwrap(),
            ),
        ] {
            let tz = Transition(date, result);
            let plan = Windows::new(&query(now, 1), &tz, now);
            assert_eq!(Windows::finish(plan, &tz).status, AmbiguousTime);
        }
    }
}
