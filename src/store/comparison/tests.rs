use super::*;
use crate::domain::{Cursor, GroupBy, Report, Source, Tokens, UsageEvent};
use crate::pricing::{CODEX_AUTO_REVIEW_MODEL, UNITS_PER_USD};
use crate::reporting::Projection;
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
        Projection::Full,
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
    let slots = std::mem::take(&mut rolled.hourly);
    assert_eq!(slots.len(), 24);
    assert_eq!(slots[0].total, Some(970_000));
    assert_eq!(slots[14].total, Some(30_999));
    assert_eq!(slots[15].total, Some(1));
    assert_eq!(rolled, store.report_in_timezone(&q, &Utc).unwrap());
    assert_eq!(rolled.totals.total, Some(1_001_000));
    assert_eq!(pair.status, Ready);
    assert_eq!(pair.previous.end, now - Days::new(1));
    assert_eq!(pair.current.end, now);
    assert_eq!(pair.current.totals.total, Some(1_000_000));
    assert_eq!(pair.previous.totals.total, Some(800_000));
    assert_eq!(pair.previous.totals.estimated_usd, Some(8 * UNITS_PER_USD));
    assert_eq!(pair.current.totals.estimated_usd, Some(10 * UNITS_PER_USD));
    assert_eq!(pair.current.totals.records, 4);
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
                Projection::Full,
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
        .comparison_report_interruptible(&q, false, false, || {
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
            .comparison_report_interruptible(&q, true, false, || {
                checks += 1;
                checks == 2
            })
            .unwrap()
            .is_none()
    );
    let (second, mut report) = reader
        .comparison_report_interruptible(&q, true, false, || false)
        .unwrap()
        .unwrap();
    let cmp = report.comparison.take().unwrap();
    assert_eq!(report.hourly.len(), 24);
    assert_eq!(report.hourly[0], report.totals);
    report.hourly.clear();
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

#[test]
fn exclusive_seconds_match_raw_and_hourly_membership_for_both_periods() {
    let base = "2026-12-22T14:27:33".parse::<NaiveDateTime>().unwrap();
    let t = base.and_utc().timestamp();
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut events = [
        event("previous-before", t - 86401, 100, Some(0)),
        event("previous-same", t - 86400, 100, Some(0)),
        event("current-before", t - 1, 100, Some(0)),
        event("current-same", t, 100, None),
        event("current-next", t + 1, 100, Some(0)),
    ];
    events[3].tokens.cache_read = Some(100);
    store
        .apply_batch("seconds", &Cursor::default(), &events)
        .unwrap();
    for rolled in [false, true] {
        if rolled {
            store.refresh_rollups().unwrap();
        }
        for (millis, extra) in [(0, 0), (1, 1), (500, 1), (999, 1)] {
            let now = base + chrono::Duration::milliseconds(millis);
            let pair = report(&store, &query(now, 1), now, false)
                .comparison
                .unwrap();
            assert_eq!(pair.status, Ready);
            for (p, days) in [(&pair.current, 0), (&pair.previous, 1)] {
                assert_eq!(p.end, now - Days::new(days));
                assert_eq!(
                    p.exclusive_end,
                    Some(base - Days::new(days) + chrono::Duration::seconds(extra))
                );
                assert_eq!(p.totals.records, 1 + extra as u64);
                assert_eq!(p.totals.cache_sample.input, 100 * (1 + extra as u128));
                assert_eq!(p.totals.estimated_usd, Some(0));
            }
            assert_eq!(pair.current.totals.cache_sample.read, 100 * extra as u128);
            assert_eq!(pair.current.totals.unestimated_records, extra as u64);
            assert_eq!(pair.previous.totals.unestimated_records, 0);
        }
    }
}

#[test]
fn exclusive_seconds_use_the_query_zone_at_year_end_and_for_a_full_day() {
    let tz = FixedOffset::east_opt(5 * 3600 + 45 * 60).unwrap();
    let now = "2026-12-31T23:59:59.500".parse::<NaiveDateTime>().unwrap();
    let q = query(now, 1);
    for at in [now, now + Days::new(1)] {
        let pair = Windows::finish(Windows::new(&q, &tz, at), &tz);
        let midnight = "2027-01-01T00:00:00".parse::<NaiveDateTime>().unwrap();
        assert_eq!(pair.current.exclusive_end, Some(midnight));
        assert_eq!(pair.previous.exclusive_end, Some(midnight - Days::new(1)));
    }
}

#[test]
fn fractional_second_crossing_the_spring_gap_uses_the_actual_next_second() {
    // At 01:00 UTC the local clock advances from 01:59:59 to 03:00:00.
    #[derive(Clone)]
    struct Spring(NaiveDateTime);
    impl TimeZone for Spring {
        type Offset = FixedOffset;
        fn from_offset(_: &FixedOffset) -> Self {
            unreachable!()
        }
        fn offset_from_local_date(&self, _: &NaiveDate) -> LocalResult<FixedOffset> {
            unreachable!()
        }
        fn offset_from_utc_date(&self, _: &NaiveDate) -> FixedOffset {
            unreachable!()
        }
        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            FixedOffset::east_opt(if *utc < self.0 { 3600 } else { 7200 }).unwrap()
        }
        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
            let hour = chrono::Duration::hours(1);
            if *local < self.0 + hour {
                LocalResult::Single(FixedOffset::east_opt(3600).unwrap())
            } else if *local < self.0 + hour * 2 {
                LocalResult::None
            } else {
                LocalResult::Single(FixedOffset::east_opt(7200).unwrap())
            }
        }
    }
    let tz = Spring("2026-03-29T01:00:00".parse().unwrap());
    let now = "2026-03-29T01:59:59.500".parse().unwrap();
    let pair = Windows::finish(Windows::new(&query(now, 1), &tz, now), &tz);
    assert_eq!(
        pair.current.exclusive_end,
        Some("2026-03-29T03:00:00".parse().unwrap())
    );
    assert_eq!(
        pair.previous.exclusive_end,
        Some("2026-03-28T02:00:00".parse().unwrap())
    );
}
