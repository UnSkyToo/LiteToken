use super::*;
use crate::domain::{Cursor, GroupBy, Query, Source, Tokens, UsageEvent};
use crate::pricing::CODEX_AUTO_REVIEW_MODEL;
use crate::store::{
    ReportReader,
    read::{coverage_in_timezone, report_in_timezone, snapshot_version},
};
use chrono::{FixedOffset, NaiveDate, TimeZone, Utc};
use std::path::Path;

#[test]
fn dirty_hour_budget_is_inclusive_and_scoped_to_the_query() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store.refresh_rollups().unwrap();
    let db = &store.connection;
    db.execute_batch(
        "WITH RECURSIVE hours(h) AS (VALUES(-1) UNION ALL SELECT h+1 FROM hours WHERE h<255)
         INSERT INTO report_dirty SELECT h FROM hours",
    )
    .unwrap();
    let range = hour_bounds((-1, 255 * 3600 - 1));
    let hours = dirty_hours(db, range).unwrap().unwrap();
    assert_eq!(hours.len(), 256);
    assert!(hours.contains(&-1) && hours.contains(&254));
    assert!(dirty_hours(db, [-1, 255]).unwrap().is_none());
    db.execute("DELETE FROM report_policy", []).unwrap();
    assert!(dirty_hours(db, range).unwrap().is_none());
}

fn event(key: &str, timestamp: i64, model: &str) -> UsageEvent {
    UsageEvent {
        source: Source::Codex,
        key: key.into(),
        timestamp,
        model: (!model.is_empty()).then(|| model.to_owned()),
        tokens: Tokens {
            input: Some(10),
            output: Some(2),
            cache_read: Some(1),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: Some(1),
    }
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn surplus_projection_columns_are_discarded_without_touching_usage_or_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("汇总 缓存.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let cursor = Cursor {
        offset: 517,
        ..Default::default()
    };
    store
        .apply_batch(
            "fixture",
            &cursor,
            &[event("a", 0, "gpt-5.4"), event("b", 3600, "")],
        )
        .unwrap();
    let query = Query::default();
    let expected = store.report(&query).unwrap();
    let version = snapshot_version(&store.connection, false).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 2);
    store
        .connection
        .execute_batch(
            "ALTER TABLE report_overview ADD COLUMN unused INTEGER;
         ALTER TABLE report_hourly ADD COLUMN unused INTEGER;
         UPDATE report_overview SET records=900;",
        )
        .unwrap();
    drop(store);
    assert!(ReportReader::open(&path).is_err());
    assert!(crate::store::backup::stage_restore(&dir.path().join("copy.db"), &path).is_err());
    let mut reopened = Store::open(&path).unwrap();
    assert!(!current(&reopened.connection).unwrap());
    let reader = ReportReader::open(&path).unwrap();
    for refreshed in [false, true] {
        if refreshed {
            assert_eq!(reopened.refresh_rollups().unwrap(), 2);
        }
        assert_eq!(
            snapshot_version(&reopened.connection, false).unwrap(),
            version
        );
        assert_eq!(reopened.cursor("fixture").unwrap(), Some(cursor.clone()));
        assert_eq!(reader.report(&query, false).unwrap(), expected);
    }
    drop(reopened);
    assert_eq!(Store::open(&path).unwrap().refresh_rollups().unwrap(), 0);
}

#[test]
fn previous_policy_cannot_reuse_stale_totals_for_an_unnamed_model() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut entry = event("unnamed", 3600, "");
    entry.tokens = Tokens {
        input: Some(1000),
        output: Some(100),
        cache_read: Some(100),
        ..Default::default()
    };
    store
        .apply_batch("test", &Cursor::default(), &[entry])
        .unwrap();
    store.refresh_rollups().unwrap();
    store
        .connection
        .execute_batch(
            "UPDATE report_policy SET policy='1:2026-12-27:2';
         UPDATE report_hourly SET cost_units='1234567';
         UPDATE report_overview SET cost_units='1234567';",
        )
        .unwrap();
    assert!(!current(&store.connection).unwrap());
    for rebuilt in [false, true] {
        if rebuilt {
            assert_eq!(store.refresh_rollups().unwrap(), 1);
        }
        for luna in [false, true] {
            let report =
                report_in_timezone(&store.connection, &Query::default(), &Utc, luna).unwrap();
            assert_eq!(report.models[0].name, "");
            assert_eq!(report.totals.total, Some(1100));
            assert_eq!(report.totals.unestimated_records, 1);
            assert_eq!(report.totals.estimated_usd, Some(0));
            assert_eq!(report.totals.records, 1);
            assert_eq!(report.fees.reference_usd, Some(0));
        }
    }
}

#[test]
fn desktop_report_projections_keep_the_same_numbers_and_time_buckets() {
    use crate::reporting::Projection;
    use crate::store::read::{ReportMode, report_snapshot};
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let start = NaiveDate::from_ymd_opt(2025, 12, 27).unwrap();
    let end = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
    let now = end.and_hms_opt(15, 42, 0).unwrap();
    let rows: Vec<_> = (-10..10)
        .map(|offset| {
            let at = start.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp() + offset * 86_400;
            let model = if offset % 2 == 0 {
                CODEX_AUTO_REVIEW_MODEL
            } else {
                "unknown-test-model"
            };
            let mut row = event(&offset.to_string(), at, model);
            if offset % 3 == 0 {
                row.tokens.cache_read = None;
            }
            if offset % 5 == 0 {
                row.recorded_cost = Some(0);
            }
            row
        })
        .collect();
    store
        .apply_batch("fixture", &Cursor::default(), &rows)
        .unwrap();
    for maintained in [false, true] {
        if maintained {
            store.refresh_rollups().unwrap();
        }
        for group in [GroupBy::Day, GroupBy::Week, GroupBy::Month] {
            let query = Query {
                start: Some(start),
                end: Some(end),
                group,
                ..Default::default()
            };
            for luna in [false, true] {
                let read = |mode, projection| {
                    report_snapshot(
                        &store.connection,
                        &query,
                        &Utc,
                        luna,
                        mode,
                        projection,
                        || false,
                    )
                    .unwrap()
                    .unwrap()
                };
                let (version, full) = read(ReportMode::Compare(now), Projection::Full);
                let (overview_version, mut main) =
                    read(ReportMode::Compare(now), Projection::Overview);
                let (tray_version, tray) = read(ReportMode::Tray, Projection::Tray);
                assert_eq!(version, overview_version);
                assert_eq!(version, tray_version);
                assert_eq!(tray.totals, full.totals);
                assert_eq!(tray.sources, full.sources);
                assert_eq!(tray.daily, full.daily);
                assert_eq!(tray.trend(), full.series);
                assert_eq!(main.trend(), full.series);
                if group == GroupBy::Day {
                    assert!(main.series.is_empty() && tray.series.is_empty());
                    main.series.clone_from(&main.daily);
                }
                assert_eq!(main, full);
                assert!(
                    tray.models.is_empty()
                        && tray.model_names.is_empty()
                        && tray.source_names.is_empty()
                );
                assert!(tray.comparison.is_none() && tray.hourly.is_empty());
            }
        }
    }
}

#[test]
fn tray_local_hours_match_the_day_before_and_after_maintenance() {
    use crate::reporting::Projection;
    use crate::store::read::{ReportMode, report_snapshot};

    let day = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let q = Query {
        start: Some(day),
        end: Some(day),
        ..Default::default()
    };
    for offset in [0, 8 * 3600, 19_800, -12_600] {
        let tz = FixedOffset::east_opt(offset).unwrap();
        let midnight = tz
            .from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
            .unwrap()
            .timestamp();
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let records = [
            event("prior", midnight - 1, "gpt-5.4"),
            event("first", midnight, "gpt-5.4"),
            event("before", midnight + 3599, "gpt-5.4"),
            event("next", midnight + 3600, CODEX_AUTO_REVIEW_MODEL),
            event("last", midnight + 86_399, "missing"),
            event("tomorrow", midnight + 86_400, "gpt-5.4"),
        ];
        store
            .apply_batch("file", &Cursor::default(), &records)
            .unwrap();
        for maintained in [false, true] {
            if maintained {
                store.refresh_rollups().unwrap();
            }
            for luna in [false, true] {
                let (_, tray) = report_snapshot(
                    &store.connection,
                    &q,
                    &tz,
                    luna,
                    ReportMode::Tray,
                    Projection::Tray,
                    || false,
                )
                .unwrap()
                .unwrap();
                let (_, main) = report_snapshot(
                    &store.connection,
                    &q,
                    &tz,
                    luna,
                    ReportMode::Compare(day.and_hms_opt(14, 20, 0).unwrap()),
                    Projection::Overview,
                    || false,
                )
                .unwrap()
                .unwrap();
                assert_eq!(main.hourly, tray.hourly);
                assert_eq!(main.totals, tray.totals);
                assert_eq!(main.comparison.as_ref().unwrap().current.totals.records, 3);
                let plain = report_in_timezone(&store.connection, &q, &tz, luna).unwrap();
                assert!(plain.hourly.is_empty());
                assert_eq!(tray.totals, plain.totals);
                assert_eq!(tray.daily, plain.daily);
                assert_eq!(tray.sources, plain.sources);
                assert_eq!(tray.trend(), plain.series);
                assert_eq!(main.trend(), plain.series);
                assert_eq!(main.models, plain.models);
                assert_eq!(main.model_names, plain.model_names);
                assert!(main.series.is_empty() && tray.series.is_empty());
                assert!(
                    tray.model_names.is_empty()
                        && tray.source_names.is_empty()
                        && tray.models.is_empty()
                );
                assert_eq!(tray.hourly.len(), 24);
                assert_eq!(tray.hourly[0].total, Some(24));
                assert_eq!(
                    tray.hourly[1].estimated_usd,
                    Some(if luna { 4_220_000 } else { 0 })
                );
                assert_eq!(tray.hourly[23].total, Some(12));
                assert_eq!(tray.hourly[23].estimated_usd, Some(0));
                assert_eq!(tray.hourly[12].records, 0);
                assert_eq!(tray.totals.total, Some(48));
                let mut sum = Totals::default();
                for hour in &tray.hourly {
                    merge_totals(&mut sum, hour);
                }
                assert_eq!(sum, plain.totals);
            }
        }
    }
}

#[test]
#[ignore = "release comparison of 432 queries before and after hourly maintenance"]
fn live_edits_agree_for_every_report_filter_combination() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let events = (0..4000)
        .map(|i| {
            let mut row = event(
                &format!("test-{i}"),
                i * 477 - 99000,
                [
                    "gpt-5.4",
                    CODEX_AUTO_REVIEW_MODEL,
                    "",
                    "unknown",
                    "claude-sonnet-4-6",
                ][i as usize % 5],
            );
            if i % 3 == 0 {
                row.source = Source::Claude;
            }
            if i % 7 != 0 {
                row.tokens.total = Some((i % 1000) as u64);
            }
            if i % 8 == 0 {
                row.recorded_cost = Some(5);
            }
            row
        })
        .collect::<Vec<_>>();
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();
    store.refresh_rollups().unwrap();
    store
        .connection
        .execute_batch(
            "UPDATE usage_events SET timestamp=timestamp-100000 WHERE event_key LIKE '%53';
         DELETE FROM usage_events WHERE event_key LIKE '%23';",
        )
        .unwrap();
    let mut queries = Vec::new();
    for group in [GroupBy::Day, GroupBy::Week, GroupBy::Month] {
        for source in [None, Some("codex"), Some("other")] {
            for model in [
                None,
                Some(""),
                Some("gpt-5.4"),
                Some(CODEX_AUTO_REVIEW_MODEL),
            ] {
                for bounded in [true, false] {
                    queries.push(Query {
                        source: source.map(String::from),
                        model: model.map(String::from),
                        group,
                        start: bounded.then(|| NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()),
                        end: bounded.then(|| NaiveDate::from_ymd_opt(1970, 1, 8).unwrap()),
                    });
                }
            }
        }
    }
    let read = |db: &Connection| {
        let mut results = vec![];
        for query in &queries {
            for offset in [-19800, 0, 19800] {
                let zone = FixedOffset::east_opt(offset).unwrap();
                let coverage = coverage_in_timezone(db, query, &zone, || false)
                    .unwrap()
                    .unwrap();
                for luna in [true, false] {
                    results.push((
                        report_in_timezone(db, query, &zone, luna).unwrap(),
                        coverage,
                    ));
                }
            }
        }
        results
    };
    let pending = read(&store.connection);
    assert_eq!(pending.len(), 432);
    store
        .connection
        .execute_batch("DELETE FROM report_policy")
        .unwrap();
    let reference = read(&store.connection);
    store.refresh_rollups().unwrap();
    let rebuilt = read(&store.connection);
    for (index, expected) in reference.iter().enumerate() {
        assert_eq!(
            &pending[index], expected,
            "before maintenance, case {index}"
        );
        assert_eq!(&rebuilt[index], expected, "after maintenance, case {index}");
    }
}

#[test]
fn an_hour_that_revisits_the_previous_month_is_counted_by_event() {
    // Model a transition from UTC-02:30 to UTC-03:30 one minute after
    // midnight. Both ends of the hour fall on October 31.
    #[derive(Clone)]
    struct Rollback;
    impl TimeZone for Rollback {
        type Offset = FixedOffset;
        fn from_offset(_: &FixedOffset) -> Self {
            Self
        }
        fn offset_from_local_date(&self, _: &NaiveDate) -> chrono::LocalResult<FixedOffset> {
            unreachable!()
        }
        fn offset_from_local_datetime(
            &self,
            _: &chrono::NaiveDateTime,
        ) -> chrono::LocalResult<FixedOffset> {
            unreachable!()
        }
        fn offset_from_utc_date(&self, _: &NaiveDate) -> FixedOffset {
            unreachable!()
        }
        fn offset_from_utc_datetime(&self, dt: &chrono::NaiveDateTime) -> FixedOffset {
            let switch = Utc
                .with_ymd_and_hms(2009, 11, 1, 2, 31, 0)
                .unwrap()
                .naive_utc();
            FixedOffset::west_opt(if *dt < switch { 9000 } else { 12600 }).unwrap()
        }
    }
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let at = Utc
        .with_ymd_and_hms(2009, 11, 1, 2, 30, 0)
        .unwrap()
        .timestamp();
    store
        .apply_batch(
            "file",
            &Cursor::default(),
            &[
                event("before", at - 1, "gpt-5.4"),
                event("during", at, "gpt-5.4"),
                event("after", at + 60, "gpt-5.4"),
            ],
        )
        .unwrap();
    let q = Query {
        group: GroupBy::Month,
        ..Query::default()
    };
    let direct = store.report_in_timezone(&q, &Rollback).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    let grouped = store.report_in_timezone(&q, &Rollback).unwrap();
    assert_eq!(direct, grouped);
    assert_eq!(grouped.series.len(), 2);
    assert_eq!(grouped.series[1].totals.total, Some(12));
}

#[test]
fn reopen_preserves_generation_and_event_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("小时 汇总.db");
    let mut store = Store::open(&path).unwrap();
    store
        .apply_batch("file", &Cursor::default(), &[event("a", 0, "gpt-5.4")])
        .unwrap();
    let expected = store.report(&Query::default()).unwrap();
    drop(store);
    let reader = ReportReader::open(&path).unwrap();
    assert_eq!(reader.report(&Query::default(), false).unwrap(), expected);
    let v = snapshot_version(&reader.connection, false).unwrap();
    let mut reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.refresh_rollups().unwrap(), 1);
    assert_eq!(reader.report(&Query::default(), false).unwrap(), expected);
    assert_eq!(snapshot_version(&reader.connection, false).unwrap(), v);
    reopened
        .apply_batch("file", &Cursor::default(), &[event("b", 1, "gpt-5.4")])
        .unwrap();
    assert_eq!(count(&reopened.connection, "report_dirty"), 1);
    assert_eq!(
        reader
            .report(&Query::default(), false)
            .unwrap()
            .totals
            .total,
        Some(24)
    );
}

#[test]
fn materialization_preserves_fallback_prices_extreme_values_and_local_boundaries() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    // Sunday, January 31 to Monday, February 1 in UTC+05:30.
    let boundary = Utc
        .with_ymd_and_hms(2027, 1, 31, 18, 30, 0)
        .unwrap()
        .timestamp();
    let mut events = vec![
        event("a", boundary - 1, "gpt-5.4"),
        event("b", boundary, "gpt-5.4"),
        event("c", boundary + 3600, CODEX_AUTO_REVIEW_MODEL),
        event("d", boundary + 3601, CODEX_AUTO_REVIEW_MODEL),
        event("e", boundary + 3602, CODEX_AUTO_REVIEW_MODEL),
        event("f", boundary + 3603, ""),
        event("g", boundary + 3604, "gpt-5.4"),
        event("h", boundary + 3605, "gpt-5.4"),
        event("i", boundary + 3606, "gpt-5.4"),
        event("j", -1, "unknown"),
        event("k", 0, "gpt-5.4"),
        event("l", i64::MIN, "too-old"),
        event("m", i64::MAX, "too-new"),
    ];
    events[3].tokens.input = None;
    events[4].recorded_cost = Some(17);
    events[6].recorded_cost = Some(u128::MAX);
    events[7].recorded_cost = Some(23);
    events[8].tokens.input = Some(u64::MAX);
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();
    let day = NaiveDate::from_ymd_opt(2027, 2, 1).unwrap();
    let read = |db: &Connection| {
        let mut results = Vec::new();
        for offset in [0, 8 * 3600, 19800, -12 * 3600] {
            let tz = FixedOffset::east_opt(offset).unwrap();
            for group in [GroupBy::Day, GroupBy::Week, GroupBy::Month] {
                for (start, end, source, model) in [
                    (None, None, None, None),
                    (None, Some(day.pred_opt().unwrap()), Some("codex"), None),
                    (Some(day), Some(day), None, Some("gpt-5.4")),
                    (Some(day), None, None, Some(CODEX_AUTO_REVIEW_MODEL)),
                    (None, None, Some("codex"), Some("")),
                    (None, None, Some("claude"), None),
                ] {
                    let query = Query {
                        start,
                        end,
                        source: source.map(str::to_owned),
                        model: model.map(str::to_owned),
                        group,
                    };
                    for luna in [false, true] {
                        results.push((
                            report_in_timezone(db, &query, &tz, luna).unwrap(),
                            coverage_in_timezone(db, &query, &tz, || false)
                                .unwrap()
                                .unwrap(),
                        ));
                    }
                }
            }
        }
        results
    };
    let expected = read(&store.connection);
    assert_eq!(store.refresh_rollups().unwrap(), 6);
    assert_eq!(store.refresh_rollups().unwrap(), 0);
    assert_eq!(count(&store.connection, "report_dirty"), 0);
    assert_eq!(read(&store.connection), expected);
    let tz = FixedOffset::east_opt(19800).unwrap();
    let first = report_in_timezone(
        &store.connection,
        &Query {
            start: day.pred_opt(),
            end: day.pred_opt(),
            ..Query::default()
        },
        &tz,
        false,
    )
    .unwrap();
    assert_eq!(first.totals.total, Some(12));
    // 9 fresh * 2.5 + 1 cached * 0.25 + 2 output * 15 microdollars.
    assert_eq!(first.totals.estimated_usd, Some(52_750_000));
    let report = report_in_timezone(&store.connection, &Query::default(), &Utc, true).unwrap();
    assert_eq!(report.fees.review_records, 2);
    assert_eq!(report.fees.review_usd, Some(4_220_000));
    assert_eq!(report.totals.estimated_usd, Some(u128::MAX));
    assert!(report.totals.incomplete);
    assert_eq!(report.totals.input, Some(u64::MAX));
}

#[test]
fn committed_edits_use_live_hours_until_maintenance_and_never_mix_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("跨小时 汇总.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let a = event("a", 1, "gpt-5.4");
    let b = event("b", 3600, "gpt-5.4");
    store
        .apply_batch("file", &Cursor::default(), &[a.clone(), b])
        .unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 2);
    let reader = ReportReader::open(&path).unwrap();
    let read = || reader.report(&Query::default(), false).unwrap();
    let version = || snapshot_version(&reader.connection, false).unwrap();
    let initial = read();
    let v = version();
    let mut corrected = a;
    corrected.timestamp = 7200;
    corrected.revision = Some(2);
    corrected.tokens.input = Some(5);
    {
        let batch = store.begin_batch().unwrap();
        batch.write(std::slice::from_ref(&corrected)).unwrap();
        assert_eq!(count(&batch.0, "report_dirty"), 2);
        assert_eq!(read(), initial);
    }
    assert_eq!(count(&store.connection, "report_dirty"), 0);
    assert_eq!(version(), v);
    let old = reader.connection.unchecked_transaction().unwrap();
    assert_eq!(snapshot_version(&old, false).unwrap(), v);
    store
        .apply_batch("file", &Cursor::default(), &[corrected])
        .unwrap();
    assert_eq!(
        super::super::read::read_report(&old, &Query::default(), &Utc, false, || false)
            .unwrap()
            .unwrap()
            .totals
            .total,
        Some(24)
    );
    old.commit().unwrap();
    let next = version();
    assert_ne!(next, v);
    assert_eq!(count(&store.connection, "report_dirty"), 2);
    let pending = read();
    assert_eq!(pending.totals.total, Some(19));
    assert_eq!(store.refresh_rollups().unwrap(), 2);
    assert_eq!(read(), pending);
    assert_eq!(version(), next);
    store
        .connection
        .execute("DELETE FROM usage_events WHERE event_key='b'", [])
        .unwrap();
    assert_eq!(read().totals.total, Some(7));
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    assert_eq!(count(&store.connection, "report_hourly"), 1);
    store
        .connection
        .execute("UPDATE usage_events SET source_revision=9", [])
        .unwrap();
    store.apply_batch("file", &Cursor::default(), &[]).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 0);
    drop(store);
    assert_eq!(Store::open(&path).unwrap().refresh_rollups().unwrap(), 0);
}

#[test]
fn failed_maintenance_and_missing_policy_do_not_publish_incorrect_charges() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let query = Query::default();
    store
        .apply_batch("files", &Cursor::default(), &[event("a", 1, "gpt-5.4")])
        .unwrap();
    store.refresh_rollups().unwrap();
    store
        .apply_batch("files", &Cursor::default(), &[event("b", 1, "gpt-5.4")])
        .unwrap();
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER fail_refresh BEFORE DELETE ON report_dirty
         BEGIN SELECT RAISE(ABORT,'maintenance interrupted'); END;",
        )
        .unwrap();
    assert!(store.refresh_rollups().is_err());
    assert_eq!(count(&store.connection, "report_dirty"), 1);
    assert_eq!(store.report(&query).unwrap().totals.total, Some(24));
    store
        .connection
        .execute_batch("DROP TRIGGER fail_refresh;")
        .unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    let expected = store.report(&query).unwrap();
    store
        .connection
        .execute_batch(
            "DELETE FROM report_policy;
         UPDATE report_overview SET cost_units='123';
         UPDATE report_hourly SET cost_units='123';",
        )
        .unwrap();
    assert_eq!(store.report(&query).unwrap(), expected);
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    assert_eq!(store.report(&query).unwrap(), expected);
}

#[test]
fn sparse_or_high_cardinality_data_uses_bounded_fallback_and_can_yield() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut events = (0..2050)
        .map(|i| event(&format!("s{i}"), 5, &format!("model-{i}")))
        .collect::<Vec<_>>();
    events.extend((1..=300).map(|i| event(&format!("h{i}"), 3600 * i, "gpt-5.4")));
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();
    let query = Query::default();
    let expected = store.report(&query).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 301);
    assert_eq!(count(&store.connection, "report_hourly"), 301);
    assert_eq!(store.report(&query).unwrap(), expected);
    let mut calls = 0;
    assert!(
        super::super::read::read_report(&store.connection, &query, &Utc, false, || {
            calls += 1;
            calls == 2
        })
        .unwrap()
        .is_none()
    );
    assert!(
        coverage_in_timezone(&store.connection, &query, &Utc, || true)
            .unwrap()
            .is_none()
    );
    store
        .connection
        .execute_batch("DELETE FROM usage_events")
        .unwrap();
    assert_eq!(store.report(&query).unwrap().totals.records, 0);
    assert_eq!(store.refresh_rollups().unwrap(), 301);
    assert_eq!(count(&store.connection, "report_hourly"), 0);
}

#[test]
fn many_owners_share_one_overview_even_when_the_owner_hour_is_raw() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store
        .connection
        .execute_batch(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<2500)
        INSERT INTO usage_events(source,event_key,timestamp,model,recorded_cost_units)
        SELECT 'codex',i,1,'synthetic','5' FROM ids;
        INSERT INTO event_attribution SELECT source,event_key,event_key,NULL FROM usage_events;",
        )
        .unwrap();
    let raw = store.report(&Query::default()).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    assert_eq!(count(&store.connection, "report_overview"), 1);
    assert!(
        store
            .connection
            .prepare("SELECT 1 FROM report_hourly WHERE basis=-1")
            .unwrap()
            .exists([])
            .unwrap()
    );
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!(totals.estimated_usd, Some(12500));
    assert_eq!(totals, raw.totals);
}

#[test]
fn failed_quotes_follow_the_filtered_snapshot_and_review_rule_across_cache_and_restore() {
    use crate::domain::UsageOptions;
    use crate::store::{backup, read::detail_summary_in_timezone};
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("估价 对账.db");
    let mut store = Store::open(&live).unwrap();
    let mut records = [
        event("logged", 0, "gpt-5.4"),
        event("quoted-zero", 1, "gpt-5.4"),
        event("tiny", 2, "gpt-5.4"),
        event("invalid", 3, "gpt-5.4"),
        event("vendor", 4, "openai/future"),
        event("policy", 5, CODEX_AUTO_REVIEW_MODEL),
        event("unavailable", 3600, "custom"),
        event("no-input", 3601, CODEX_AUTO_REVIEW_MODEL),
    ];
    for row in &mut records {
        row.tokens = Tokens {
            input: Some(1),
            output: Some(0),
            cache_read: Some(0),
            ..Default::default()
        };
    }
    records[0].recorded_cost = Some(0);
    records[1].tokens.input = Some(0);
    records[2].recorded_cost = Some(1);
    records[3].tokens.output = None;
    records[7].tokens.input = None;
    store
        .apply_batch("test", &Cursor::default(), &records)
        .unwrap();
    let snapshot = |store: &Store| {
        let mut result = vec![];
        for luna in [false, true] {
            let query = Query::default();
            let report = report_in_timezone(&store.connection, &query, &Utc, luna).unwrap();
            let totals = &report.totals;
            // One logged trillionth plus one input token each at the vendor
            // default and (only when selected) the Luna review rate.
            assert_eq!(
                totals.estimated_usd,
                Some(if luna { 400_001 } else { 200_001 })
            );
            assert_eq!(totals.unestimated_records, if luna { 3 } else { 2 });
            assert_eq!(totals.recorded_cost_records, 2);
            assert_eq!(report.fees.reference_usd, Some(200_000));
            assert_eq!(report.fees.review_usd, Some(if luna { 200_000 } else { 0 }));
            for (hour, model, missing, amount) in [
                (0, None, 1, if luna { 400_001 } else { 200_001 }),
                (0, Some("gpt-5.4"), 1, 1),
                (0, Some("openai/future"), 0, 200_000),
                (1, None, if luna { 2 } else { 1 }, 0),
                (1, Some(CODEX_AUTO_REVIEW_MODEL), u64::from(luna), 0),
            ] {
                let query = Query {
                    model: model.map(str::to_string),
                    ..Default::default()
                };
                let options = UsageOptions {
                    local_hour: Some(hour),
                    ..Default::default()
                };
                let (_, sum) = detail_summary_in_timezone(
                    &store.connection,
                    &query,
                    options,
                    &Utc,
                    luna,
                    || false,
                )
                .unwrap()
                .unwrap();
                assert_eq!(
                    (sum.unestimated_records, sum.estimated_usd),
                    (missing, Some(amount))
                );
                result.push(sum);
            }
            result.push(report.totals);
        }
        result
    };
    let expected = snapshot(&store);
    assert_eq!(store.refresh_rollups().unwrap(), 2);
    assert_eq!(snapshot(&store), expected);
    store.connection.execute_batch("UPDATE report_policy SET policy='1:2026-12-27:2'; UPDATE report_overview SET records=55;").unwrap();
    assert_eq!(snapshot(&store), expected);
    drop(store);
    let restored = dir.path().join("恢复.db");
    backup::stage_restore(&restored, &live).unwrap();
    backup::apply_pending(&restored).unwrap();
    let mut reopened = Store::open(&restored).unwrap();
    assert_eq!(snapshot(&reopened), expected);
    assert_eq!(reopened.refresh_rollups().unwrap(), 2);
    assert_eq!(snapshot(&reopened), expected);
}
