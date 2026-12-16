use chrono::{FixedOffset, Utc};

use super::migrations::SCHEMA;
use super::read::{coverage_in_timezone, read_report};
use super::*;
use crate::domain::{
    GroupBy, Period, Source, SourceCoverage, Tokens, Totals, UnpricedCounts, UsageOptions,
    UsagePosition, UsageSort,
};
use crate::pricing::CODEX_AUTO_REVIEW_MODEL;
use crate::pricing::PriceError;
use crate::reporting::merge_totals;
use chrono::{NaiveDate, TimeZone};
use rusqlite::params;
use std::collections::BTreeSet;

#[test]
fn upgrading_trial_replay_evidence_releases_independent_records() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("试版用量.sqlite3");
    let at = 1_767_225_600;
    let mut store = Store::open(&database).unwrap();
    let events = [
        event(Source::Codex, "offset:old", at, Some("gpt-5.4"), 10),
        event(Source::Codex, "recovered", at, Some("gpt-5.4"), 10),
        event(Source::Codex, "independent", at + 1, Some("gpt-5.4"), 20),
    ];
    store
        .apply_batch("legacy", &Cursor::default(), &events)
        .unwrap();
    store
        .connection
        .execute_batch(
            "INSERT INTO codex_replay_evidence
         SELECT 'offset:old', event_key, timestamp, model, input_tokens, output_tokens,
             total_tokens, cache_read_tokens, cache_write_tokens, cache_write_extended_tokens
         FROM usage_events WHERE event_key IN ('independent', 'recovered');
         DELETE FROM usage_events WHERE event_key IN ('independent', 'recovered');
         PRAGMA user_version = 1;",
        )
        .unwrap();
    drop(store);

    for _ in 0..2 {
        let store = Store::open(&database).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
        let pending: i64 = store
            .connection
            .query_row("SELECT count(*) FROM rollout_replay_evidence", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(pending, 0);
    }
}

#[test]
fn upgrading_repairs_proven_ordinal_aliases_without_the_source_files() {
    use crate::ingestion::scoped_key;

    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("usage.sqlite3");
    let mut store = Store::open(&database).unwrap();
    let at = 1_767_225_600;
    for (origin, ordinal, id, inferred, tokens) in [
        ("A", 4, None, false, 10),
        ("A", 4, Some("known"), true, 10),
        ("B", 8, None, true, 15),
        ("B", 8, Some("one"), true, 20),
        ("B", 8, Some("two"), true, 25),
    ] {
        let key = match id {
            Some(id) => scoped_key("response", origin, id),
            None => scoped_key("ordinal", origin, &ordinal.to_string()),
        };
        store
            .apply_batch(
                "trial",
                &Cursor::default(),
                &[event(Source::Codex, &key, at, Some("gpt-5.4"), tokens)],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO codex_response_origins VALUES (?1, ?2, ?3, ?4, ?5)",
                params![key, origin, ordinal, id, inferred],
            )
            .unwrap();
    }
    store
        .connection
        .pragma_update(None, "user_version", 2)
        .unwrap();
    drop(store);

    for _ in 0..2 {
        let store = Store::open(&database).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (4, Some(70)));
        let explicit: bool = store
            .connection
            .query_row(
                "SELECT max(explicit_thread) FROM codex_response_observations
             WHERE origin = 'A' AND event_key = 'response:1:A:known'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(explicit);
    }
}

#[test]
fn sorted_page_yields_after_scanning_and_can_be_retried() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("usage.sqlite3");
    let mut store = Store::open(&database).unwrap();
    let records: Vec<_> = (1..=260)
        .map(|value| {
            let mut row = event(
                Source::Codex,
                &value.to_string(),
                1_767_225_600,
                Some("gpt-5.4"),
                value,
            );
            row.tokens.cache_read = Some(0);
            row
        })
        .collect();
    store
        .apply_batch("fixture", &Cursor::default(), &records)
        .unwrap();
    let reader = ReportReader::open(&database).unwrap();
    let options = UsageOptions {
        sort: UsageSort::Cost,
        ..UsageOptions::default()
    };
    let mut calls = 0;
    let yielded = reader
        .usage_page_interruptible(
            &Query::default(),
            options,
            &UsagePosition::First,
            false,
            || {
                calls += 1;
                calls > 1
            },
        )
        .unwrap();
    assert!(yielded.is_none());
    assert_eq!(calls, 2);
    let page = reader
        .usage_page(&Query::default(), options, &UsagePosition::First, false)
        .unwrap();
    assert_eq!(page.rows.len(), details::PAGE_SIZE);
    assert_eq!(page.rows[0].totals.total, Some(260));
    assert!(page.has_next);
}
fn date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

fn time(date: NaiveDate, hour: u32, minute: u32, second: u32) -> i64 {
    date.and_hms_opt(hour, minute, second)
        .unwrap()
        .and_utc()
        .timestamp()
}

fn event(source: Source, key: &str, timestamp: i64, model: Option<&str>, count: u64) -> UsageEvent {
    UsageEvent {
        source,
        key: key.to_owned(),
        timestamp,
        model: model.map(str::to_owned),
        tokens: Tokens {
            input: Some(count),
            output: Some(0),
            total: Some(count),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: None,
    }
}

#[test]
fn explicit_zero_only_wins_native_ties_with_unchanged_counts() {
    for source in [Source::OpenCode, Source::Antigravity] {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let mut row = event(source, "a", 1, None, 20);
        row.revision = Some(5);
        row.tokens.cache_read = Some(0);
        row.tokens.cache_write = Some(0);
        let mut save = |row: &UsageEvent, expected_changes, expected_records| {
            let changes = store
                .apply_batch("file", &Cursor::default(), std::slice::from_ref(row))
                .unwrap();
            assert_eq!(changes, expected_changes);
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(totals.cache_sample.records, expected_records);
            assert_eq!(totals.total, row.tokens.total);
            store.refresh_rollups().unwrap();
            assert_eq!(store.report(&Query::default()).unwrap().totals, totals);
        };
        save(&row, 1, 1);
        row.tokens.cache_read = None;
        save(&row, 0, 1);
        row.model = Some("gpt-5.4".into());
        save(&row, 1, 1);
        row.revision = Some(6);
        save(&row, 1, 0);
        row.tokens.cache_read = Some(0);
        save(&row, 1, 1);
        row.tokens.input = Some(7);
        row.tokens.total = Some(7);
        row.tokens.cache_read = None;
        save(&row, 1, 0);
    }
}

#[test]
fn usage_pages_keep_their_order_across_timestamp_ties_and_reject_stale_cursors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("用量 明细.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let timestamp = time(date(2026, 12, 4), 3, 0, 0);
    let mut events = Vec::new();
    for index in 0..details::PAGE_SIZE + 2 {
        let key = format!("entry-{index:02}");
        events.push(event(
            Source::Codex,
            &key,
            timestamp,
            Some("gpt-6.2-sol"),
            10,
        ));
        events.push(event(
            Source::Claude,
            &key,
            timestamp,
            Some("claude-sonnet-4-6"),
            20,
        ));
    }
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let query = Query::default();
    let page = |position: &UsagePosition| {
        details::page(
            &reader.connection,
            &query,
            &Utc,
            UsageOptions::default(),
            position,
            false,
        )
        .unwrap()
    };
    let first = page(&UsagePosition::First);
    assert!(!first.has_previous && first.has_next);
    assert_eq!(first.rows[0].cursor.source, Source::Codex.id());
    let boundary = UsagePosition::Next(first.rows.last().unwrap().cursor.clone());
    let second = page(&boundary);
    assert!(second.has_previous && second.has_next);
    let third = page(&UsagePosition::Next(
        second.rows.last().unwrap().cursor.clone(),
    ));
    assert!(third.has_previous && !third.has_next);
    let all_keys: BTreeSet<_> = [&first, &second, &third]
        .into_iter()
        .flat_map(|page| &page.rows)
        .map(|row| (&row.cursor.source, &row.cursor.event_key))
        .collect();
    assert_eq!(all_keys.len(), events.len());
    let previous = page(&UsagePosition::Previous(third.rows[0].cursor.clone()));
    assert!(
        previous
            .rows
            .iter()
            .map(|row| &row.cursor)
            .eq(second.rows.iter().map(|row| &row.cursor))
    );

    store
        .apply_batch(
            "append",
            &Cursor::default(),
            &[event(
                Source::Codex,
                "new",
                timestamp + 1,
                Some("gpt-6.2-sol"),
                1,
            )],
        )
        .unwrap();
    let next_after_append = page(&boundary);
    assert!(next_after_append.stale && next_after_append.rows.is_empty());
    let refreshed = page(&UsagePosition::First);
    assert_eq!(refreshed.rows[0].cursor.event_key, "new");
    assert_ne!(
        refreshed.rows[0].cursor.version,
        first.rows[0].cursor.version
    );
    let from_codex = details::page(
        &reader.connection,
        &Query {
            source: Some("codex".into()),
            model: Some("gpt-6.2-sol".into()),
            ..query.clone()
        },
        &Utc,
        UsageOptions::default(),
        &UsagePosition::First,
        false,
    )
    .unwrap();
    assert_eq!(from_codex.rows[0].cursor.event_key, "new");
    assert!(
        from_codex
            .rows
            .iter()
            .all(|row| row.cursor.source == "codex" && row.model == "gpt-6.2-sol")
    );
}

#[test]
fn usage_ranking_pages_keep_exact_values_ties_and_unpriced_rows() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let timestamp = time(date(2026, 12, 1), 16, 0, 0);
    let mut events = Vec::new();
    let mut expected = Vec::new();
    for index in 0..38 {
        let source = if index % 2 == 0 {
            Source::OpenCode
        } else {
            Source::Codex
        };
        let key = format!("event-{index:02}");
        let (model, log_cost, cost) = match index % 5 {
            0 => ("unknown", None, None),
            1 => ("unknown", Some(0), Some(0)),
            2 => (
                "gpt-6.2-sol",
                None,
                Some(2_000_000 * (index % 3 + 1) as u128),
            ),
            3 => ("unknown", Some(1 << 75), Some(1 << 75)),
            _ => ("gpt-6.2-sol", None, None),
        };
        let count = (index % 3 + 1) as u64;
        let mut row = event(source, &key, timestamp, Some(model), count);
        row.tokens.cache_read = (index % 5 != 4).then_some(0);
        row.recorded_cost = log_cost;
        row.revision = Some(timestamp);
        events.push(row);
        expected.push((source.id(), key, cost, u128::from(count)));
    }
    events.push(event(
        Source::OpenCode,
        "outside-day",
        timestamp - 1,
        None,
        u64::MAX,
    ));
    let mut missing = event(Source::OpenCode, "missing-total", timestamp, None, 1);
    missing.tokens = Tokens::default();
    events.push(missing);
    expected.push((Source::OpenCode.id(), "missing-total".to_owned(), None, 0));
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();

    let date = date(2026, 12, 2);
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let query = Query {
        start: Some(date),
        end: Some(date),
        ..Query::default()
    };
    for sort in [UsageSort::Cost, UsageSort::Tokens] {
        for unpriced_only in [false, true] {
            let options = UsageOptions {
                sort,
                unpriced_only,
            };
            let read = |position: &UsagePosition| {
                details::page(&store.connection, &query, &zone, options, position, false).unwrap()
            };
            let mut want: Vec<_> = expected
                .iter()
                .filter(|(_, _, cost, _)| !unpriced_only || cost.is_none())
                .map(|(source, key, cost, count)| {
                    let value = if sort == UsageSort::Cost {
                        *cost
                    } else {
                        (*count != 0).then_some(*count)
                    };
                    (value, *source, key.as_str())
                })
                .collect();
            want.sort_unstable_by(|a, b| b.cmp(a));
            let mut page = read(&UsagePosition::First);
            assert!(!page.has_previous);
            let mut seen = 0;
            loop {
                let got: Vec<_> = page
                    .rows
                    .iter()
                    .map(|row| {
                        (
                            row.cursor.value,
                            row.cursor.source.as_str(),
                            row.cursor.event_key.as_str(),
                        )
                    })
                    .collect();
                assert_eq!(got, want[seen..seen + got.len()]);
                seen += got.len();
                if !page.has_next {
                    break;
                }
                let next = read(&UsagePosition::Next(
                    page.rows.last().unwrap().cursor.clone(),
                ));
                assert!(next.has_previous);
                let previous = read(&UsagePosition::Previous(next.rows[0].cursor.clone()));
                assert!(
                    previous
                        .rows
                        .iter()
                        .map(|row| &row.cursor)
                        .eq(page.rows.iter().map(|row| &row.cursor))
                );
                page = next;
            }
            assert_eq!(seen, want.len());
        }
    }

    let only_open_code = details::page(
        &store.connection,
        &Query {
            source: Some(Source::OpenCode.id().into()),
            model: Some("unknown".into()),
            ..query
        },
        &zone,
        UsageOptions {
            sort: UsageSort::Time,
            unpriced_only: true,
        },
        &UsagePosition::First,
        false,
    )
    .unwrap();
    assert!(!only_open_code.has_next);
    assert_eq!(only_open_code.rows.len(), 4);
    assert!(only_open_code.rows.iter().all(|row| {
        row.cursor.source == Source::OpenCode.id()
            && row.model == "unknown"
            && row.price.amount == Err(PriceError::UnknownModel)
    }));
}

#[test]
fn long_trends_match_overview_totals_and_each_buckets_detail_range() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(&directory.path().join("usage.sqlite3")).unwrap();
    let lower = date(2020, 1, 15);
    let upper = date(2025, 1, 20);
    let fixture = [
        (lower.pred_opt().unwrap(), 500, None),
        (lower, 7, Some(125)),
        (lower.succ_opt().unwrap(), 13, None),
        (date(2020, 2, 29), 11, Some(75)),
        (date(2021, 1, 1), 5, Some(50)),
        (date(2024, 12, 31), 17, None),
        (upper, 19, Some(25)),
        (upper.succ_opt().unwrap(), 200, None),
    ];
    let events = fixture
        .into_iter()
        .enumerate()
        .map(|(index, (day, count, cost))| UsageEvent {
            recorded_cost: cost,
            ..event(
                Source::OpenCode,
                &index.to_string(),
                time(day, 0, 0, 0),
                None,
                count,
            )
        })
        .collect::<Vec<_>>();
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();

    for ((start, end), expected_tokens, first_month_tokens) in [
        ((Some(lower), Some(upper)), 72, 31),
        ((None, None), 772, 531),
    ] {
        for group in [GroupBy::Day, GroupBy::Week, GroupBy::Month] {
            let query = Query {
                start,
                end,
                group,
                source: Some(Source::OpenCode.id().into()),
                ..Query::default()
            };
            let report = store.report_in_timezone(&query, &Utc).unwrap();
            assert_eq!(
                (report.totals.total, report.totals.estimated_usd),
                (Some(expected_tokens), Some(275))
            );
            let buckets = period_buckets(&report.series, group, (start, end), 58);
            assert_eq!(buckets.len(), 58);
            let mut total = Totals::default();
            let mut previous = None;
            for bucket in buckets.iter().flatten() {
                assert!(previous.is_none_or(|date| date < bucket.start));
                previous = Some(bucket.end);
                let drill = Query {
                    start: Some(bucket.start),
                    end: Some(bucket.end),
                    ..query.clone()
                };
                let detail = store.report_in_timezone(&drill, &Utc).unwrap();
                assert_eq!(bucket.totals, detail.totals, "{group:?}, {drill:?}");
                merge_totals(&mut total, &bucket.totals);
            }
            assert_eq!(total, report.totals, "{group:?}");
            if let (Some(start), Some(end)) = (start, end) {
                assert_eq!(buckets[0].as_ref().unwrap().start, start);
                assert_eq!(buckets[57].as_ref().unwrap().end, end);
            }
            if group == GroupBy::Month {
                let first = buckets[0].as_ref().unwrap();
                assert_eq!(first.end, date(2020, 2, 29));
                assert_eq!(first.totals.total, Some(first_month_tokens));
            }
        }
    }
}

#[test]
fn replays_refine_a_stable_event_and_the_cursor_survives_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("用量 数据库.sqlite");
    let initial = Cursor {
        offset: 100,
        state: "first".into(),
        guard: "guard-1".into(),
    };
    let final_cursor = Cursor {
        offset: 600,
        state: "last".into(),
        guard: "guard-2".into(),
    };
    let first_day = date(2025, 8, 31);
    let second_day = date(2025, 9, 1);
    let mut fragment = event(
        Source::Claude,
        "shared-id",
        time(second_day, 0, 0, 1),
        None,
        3,
    );
    fragment.tokens.output = None;
    fragment.tokens.total = None;
    let mut full = event(
        Source::Claude,
        "shared-id",
        time(first_day, 23, 59, 59),
        Some("claude-test"),
        8,
    );
    full.tokens.output = Some(5);
    full.tokens.total = Some(13);
    full.tokens.cache_read = Some(2);
    let other_source = event(
        Source::Codex,
        "shared-id",
        time(second_day, 1, 0, 0),
        Some("codex-test"),
        5,
    );

    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.cursor("文件 A").unwrap(), None);
    assert_eq!(
        store
            .apply_batch("文件 A", &initial, std::slice::from_ref(&fragment))
            .unwrap(),
        1
    );
    let persisted_events = [full, other_source];
    assert_eq!(
        store
            .apply_batch("文件 A", &final_cursor, &persisted_events)
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .apply_batch("文件 A", &final_cursor, &persisted_events)
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .apply_batch("文件 B", &final_cursor, &[fragment])
            .unwrap(),
        0
    );
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.cursor("文件 A").unwrap(), Some(final_cursor.clone()));
    assert_eq!(store.cursor("文件 B").unwrap(), Some(final_cursor));
    let report = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(
        report.totals,
        Totals {
            cache_sample: crate::domain::CacheSample {
                input: 8,
                read: 2,
                records: 1
            },
            input: Some(13),
            fresh_input: Some(6),
            output: Some(5),
            total: Some(18),
            cache_read: Some(2),
            cache_write: None,
            records: 2,
            unpriced: UnpricedCounts {
                unknown_model: 2,
                ..UnpricedCounts::default()
            },
            incomplete: false,
            ..Totals::default()
        }
    );
    assert_eq!(report.daily[0].date, first_day);
    assert_eq!(report.daily[0].totals.total, Some(13));
    assert_eq!(report.daily[1].date, second_day);
    assert_eq!(report.models[0].name, "claude-test");
    assert_eq!(report.sources[0].name, Source::Claude.id());
}

#[test]
fn a_failed_batch_keeps_the_committed_events_and_cursor() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let initial = Cursor {
        offset: 10,
        ..Cursor::default()
    };
    let next = Cursor {
        offset: 20,
        ..Cursor::default()
    };
    let events = [
        event(Source::Claude, "accepted", 1, None, 3),
        event(Source::Codex, "rejected", 2, None, 5),
    ];
    store.apply_batch("file", &initial, &[]).unwrap();
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER fail_sync BEFORE UPDATE ON sync_cursors
         BEGIN SELECT RAISE(ABORT, 'synthetic cursor write failure'); END;",
        )
        .unwrap();

    assert!(store.apply_batch("file", &next, &events).is_err());
    assert_eq!(store.cursor("file").unwrap(), Some(initial));
    assert_eq!(
        store
            .report_in_timezone(&Query::default(), &Utc)
            .unwrap()
            .totals
            .records,
        0
    );

    store
        .connection
        .execute_batch("DROP TRIGGER fail_sync")
        .unwrap();
    assert_eq!(store.apply_batch("file", &next, &events).unwrap(), 2);
    assert_eq!(store.cursor("file").unwrap(), Some(next));
    assert_eq!(
        store
            .report_in_timezone(&Query::default(), &Utc)
            .unwrap()
            .totals
            .total,
        Some(8)
    );
}

#[test]
fn upgrading_an_existing_database_replays_only_claude_without_dropping_usage() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("旧库.sqlite3");
    let old = Connection::open(&path).unwrap();
    old.execute_batch(
        &SCHEMA
            .replace("\r\n", "\n")
            .replace("    cache_write_extended_tokens INTEGER,\n", ""),
    )
    .unwrap();
    old.execute(
        "INSERT INTO usage_events (source,event_key,timestamp,model,input_tokens,output_tokens,
            total_tokens,cache_read_tokens,cache_write_tokens)
         VALUES ('claude','original',1,'claude-sonnet-4-6',?1,?2,?3,?4,?5)",
        params![
            encode_count(Some(30)),
            encode_count(Some(2)),
            encode_count(Some(32)),
            encode_count(Some(5)),
            encode_count(Some(10))
        ],
    )
    .unwrap();
    old.execute_batch(
        "INSERT INTO sync_cursors VALUES ('claude:fixture',123,'old','old');
         INSERT INTO sync_cursors VALUES ('codex:fixture',456,'old','old');",
    )
    .unwrap();
    drop(old);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.cursor("claude:fixture").unwrap().unwrap().offset, 0);
    assert_eq!(store.cursor("codex:fixture").unwrap().unwrap().offset, 456);
    let earlier = store.report(&Query::default()).unwrap().totals;
    assert_eq!(earlier.records, 1);
    assert_eq!(earlier.total, Some(32));
    let mut replay = event(Source::Claude, "original", 1, Some("claude-sonnet-4-6"), 30);
    replay.tokens.output = Some(2);
    replay.tokens.total = Some(32);
    replay.tokens.cache_read = Some(5);
    replay.tokens.cache_write = Some(10);
    replay.tokens.cache_write_extended = Some(10);
    let cursor = Cursor {
        offset: 123,
        ..Cursor::default()
    };
    assert_eq!(
        store
            .apply_batch("claude:fixture", &cursor, &[replay])
            .unwrap(),
        1
    );
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.cursor("claude:fixture").unwrap().unwrap().offset, 123);
    let updated = store.report(&Query::default()).unwrap().totals;
    assert_eq!(updated.records, 1);
    assert_eq!(updated.total, Some(32));
    assert!(updated.estimated_usd > earlier.estimated_usd);
}

#[test]
fn opening_v03_preserves_saved_days_and_their_precedence() {
    let first = date(2026, 10, 29);
    let second = first.succ_opt().unwrap();
    let at = |day: NaiveDate| {
        Local
            .from_local_datetime(&day.and_hms_opt(12, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp()
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("已保存的 历史.sqlite3");
    assert!(ReportReader::open(&path).is_err());
    assert!(!path.exists());
    let mut store = Store::open(&path).unwrap();
    assert!(!history::has_saved_history(&store.connection).unwrap());
    store
        .apply_batch(
            "local",
            &Cursor::default(),
            &[
                event(Source::Codex, "c", at(second), Some("local-only"), 60),
                event(Source::Claude, "a", at(second), Some("other"), 60),
            ],
        )
        .unwrap();

    // Re-create the persisted schema and selections from an earlier version.
    store
        .connection
        .execute_batch(
            "CREATE TABLE imported_daily_usage (
            date TEXT NOT NULL, app TEXT NOT NULL, model TEXT NOT NULL,
            records INTEGER NOT NULL, input_tokens INTEGER, fresh_input_tokens INTEGER,
            output_tokens INTEGER, total_tokens INTEGER, cache_read_tokens INTEGER,
            cache_write_tokens INTEGER, cost_units TEXT, incomplete INTEGER NOT NULL,
            preferred INTEGER NOT NULL, PRIMARY KEY(date, app, model)
        ) WITHOUT ROWID;",
        )
        .unwrap();
    for (day, app, model, tokens, records, amount, preferred) in [
        (first, "codex", "history-only", 100, 3, "10000", false),
        (second, "codex", "overlap", 200, 4, "20000", true),
        (second, "openclaw", "imported", 300, 5, "30000", false),
    ] {
        store
            .connection
            .execute(
                "INSERT INTO imported_daily_usage
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?5, ?6, ?6, ?7, 0, ?8)",
                params![
                    day.to_string(),
                    app,
                    model,
                    encode_count(Some(records)),
                    encode_count(Some(tokens)),
                    encode_count(Some(0)),
                    amount,
                    preferred
                ],
            )
            .unwrap();
    }
    drop(store);

    let mut store = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    assert!(reader.connection.is_readonly("main").unwrap());
    let all = Query::default();
    let report = reader.report(&all, false).unwrap();
    store.refresh_rollups().unwrap();
    assert_eq!(reader.report(&all, false).unwrap(), report);
    assert_eq!(report.totals.total, Some(660));
    assert_eq!(report.totals.historical_records, 12);
    assert_eq!(report.totals.estimated_usd, Some(60_000));
    assert!(report.source_names.contains(&"openclaw".into()));
    let details = reader
        .usage_page(&all, UsageOptions::default(), &UsagePosition::First, false)
        .unwrap();
    assert_eq!(details.rows.len(), 1);
    assert_eq!(details.rows[0].cursor.source, Source::Claude.id());
    let coverage = reader
        .coverage(&Query {
            start: Some(first),
            end: Some(first),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(
        coverage[1],
        SourceCoverage {
            dates: Some((first, second)),
            in_range: true
        },
    );
    assert_eq!(
        coverage[0],
        SourceCoverage {
            dates: Some((second, second)),
            in_range: false
        },
    );

    let batch = store.begin_batch().unwrap();
    batch
        .write(&[event(
            Source::Codex,
            "d",
            at(first),
            Some("late-discovery"),
            40,
        )])
        .unwrap();
    assert_eq!(reader.report(&all, false).unwrap(), report);

    let snapshot = reader.connection.unchecked_transaction().unwrap();
    // Begin reading the saved history before the writer commits the overlapping event.
    assert_eq!(history::saved_history(&snapshot, &all).unwrap().len(), 3);
    batch.commit("archive", &Cursor::default()).unwrap();
    assert_eq!(
        read_report(&snapshot, &all, &Local, false, || false).unwrap(),
        Some(report.clone())
    );
    snapshot.commit().unwrap();

    let filter = |model: &str| Query {
        source: Some("codex".into()),
        model: Some(model.into()),
        ..Query::default()
    };
    let filtered = reader.report(&filter("history-only"), false).unwrap();
    store.refresh_rollups().unwrap();
    assert_eq!(
        reader.report(&filter("history-only"), false).unwrap(),
        filtered
    );
    assert_eq!(filtered.totals.records, 0);
    assert_eq!(
        filtered.model_names,
        ["history-only", "late-discovery", "local-only", "overlap"]
    );
    assert_eq!(filtered.source_names, report.source_names);
    let report = reader.report(&all, false).unwrap();
    assert_eq!(report.totals.total, Some(600));
    assert_eq!(report.totals.historical_records, 9);
    assert_eq!(
        reader
            .report(&filter("local-only"), false)
            .unwrap()
            .totals
            .records,
        0
    );
    for table in ["usage_events", "imported_daily_usage"] {
        let count: i64 = store
            .connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 3);
    }
}

#[test]
fn source_coverage_checks_for_actual_records_between_its_first_and_last_dates() {
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let first = date(2026, 1, 31);
    let last = date(2026, 2, 2);
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store
        .apply_batch(
            "coverage",
            &Cursor::default(),
            &[
                event(
                    Source::Claude,
                    "first",
                    time(first.pred_opt().unwrap(), 20, 0, 0),
                    None,
                    1,
                ),
                event(Source::Claude, "last", time(last, 5, 0, 0), None, 1),
            ],
        )
        .unwrap();
    let for_day = |day| {
        coverage_in_timezone(
            &store.connection,
            &Query {
                start: Some(day),
                end: Some(day),
                ..Query::default()
            },
            &zone,
            || false,
        )
        .unwrap()
        .unwrap()
    };
    let empty_day = for_day(first.succ_opt().unwrap());
    assert_eq!(empty_day[0].dates, Some((first, last)));
    assert!(!empty_day[0].in_range);
    assert_eq!(empty_day[1], SourceCoverage::default());
    assert!(for_day(first)[0].in_range);
    assert!(for_day(last)[0].in_range);
}

#[test]
fn unknown_counts_and_models_remain_queryable_with_observed_zeroes() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut unknown = event(Source::Claude, "a", 1, Some(""), 0);
    unknown.tokens.output = None;
    unknown.tokens.total = None;
    unknown.tokens.cache_read = Some(0);
    let events = [
        unknown,
        event(Source::Claude, "b", 2, Some("other-claude"), 50),
        event(Source::Claude, "c", 3, None, 20),
        event(Source::Codex, "d", 4, Some("only-codex"), 100),
    ];
    store
        .apply_batch("file", &Cursor::default(), &events)
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE usage_events SET model = '' WHERE event_key = 'a'",
            [],
        )
        .unwrap();

    let query = Query {
        source: Some(Source::Claude.id().into()),
        model: Some(String::new()),
        ..Query::default()
    };
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(
        report.totals,
        Totals {
            input: Some(20),
            fresh_input: Some(0),
            output: Some(0),
            total: Some(20),
            cache_read: Some(0),
            cache_write: None,
            records: 2,
            unpriced: UnpricedCounts {
                unknown_model: 2,
                ..UnpricedCounts::default()
            },
            incomplete: true,
            ..Totals::default()
        }
    );
    assert_eq!(report.model_names, ["", "other-claude"]);
    assert_eq!(report.models[0].name, "");
    assert_eq!(report.models[0].totals, report.totals);
    assert_eq!(report.sources[0].name, Source::Claude.id());

    let report = store
        .report_in_timezone(
            &Query {
                start: Some(date(1970, 1, 2)),
                ..query
            },
            &Utc,
        )
        .unwrap();
    assert_eq!(report.totals, Totals::default());
    assert!(report.daily.is_empty());
    assert_eq!(report.model_names, ["", "other-claude"]);
}

#[test]
fn estimates_cached_logs_by_date_source_and_model_and_tracks_missing_prices() {
    use crate::pricing::usd;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("usage.sqlite3");
    let monday = date(2026, 1, 5);
    let tuesday = monday.succ_opt().unwrap();
    let mut codex = event(
        Source::Codex,
        "codex",
        time(monday, 12, 0, 0),
        Some("gpt-6.2-sol"),
        600_000,
    );
    codex.tokens.output = Some(50_000);
    codex.tokens.total = Some(650_000);
    codex.tokens.cache_read = Some(500_000);
    let mut claude = event(
        Source::Claude,
        "claude",
        time(tuesday, 12, 0, 0),
        Some("claude-sonnet-4-6"),
        1_000_000,
    );
    claude.tokens.output = Some(100_000);
    claude.tokens.total = Some(1_100_000);
    claude.tokens.cache_read = Some(200_000);
    claude.tokens.cache_write = Some(200_000);
    let unknown = event(
        Source::Claude,
        "unknown",
        time(tuesday, 13, 0, 0),
        Some("custom-model"),
        500,
    );
    let cursor = Cursor {
        offset: 128,
        ..Cursor::default()
    };
    Store::open(&path)
        .unwrap()
        .apply_batch("persisted", &cursor, &[codex, claude, unknown])
        .unwrap();

    let store = Store::open(&path).unwrap();
    let query = Query {
        group: GroupBy::Week,
        ..Query::default()
    };
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(store.cursor("persisted").unwrap(), Some(cursor));
    assert_eq!(report.totals.records, 3);
    assert_eq!(report.totals.priced_records, 2);
    assert_eq!(usd(report.totals.estimated_usd), "$4.86");
    assert_eq!(usd(report.daily[0].totals.estimated_usd), "$0.75");
    assert_eq!(usd(report.daily[1].totals.estimated_usd), "$4.11");
    assert_eq!(
        report.series[0].totals.estimated_usd,
        report.totals.estimated_usd
    );
    let unpriced = report
        .models
        .iter()
        .find(|model| model.name == "custom-model")
        .unwrap();
    assert_eq!(unpriced.totals.estimated_usd, None);
    assert_eq!(unpriced.totals.priced_records, 0);

    let codex = store
        .report_in_timezone(
            &Query {
                source: Some(Source::Codex.id().into()),
                ..query
            },
            &Utc,
        )
        .unwrap();
    assert_eq!(codex.totals.priced_records, 1);
    assert_eq!(usd(codex.totals.estimated_usd), "$0.75");
}

#[test]
fn fee_gaps_and_subtotals_follow_the_filter_and_codex_review_pricing() {
    use crate::pricing::UNITS_PER_USD;

    let first = date(2026, 12, 1);
    let next = date(2026, 12, 2);
    let model = Some(CODEX_AUTO_REVIEW_MODEL);
    let mut logged = event(Source::Codex, "logged", time(first, 3, 0, 0), model, 30);
    logged.recorded_cost = Some(2 * UNITS_PER_USD);
    let mut kimi = event(
        Source::OpenCode,
        "kimi",
        time(first, 3, 0, 0),
        Some("kimi-k3"),
        1_000_000,
    );
    kimi.tokens.cache_read = Some(0);
    let mut first_review = event(
        Source::Codex,
        "first",
        time(first, 2, 0, 0),
        model,
        1_000_000,
    );
    first_review.tokens.cache_read = Some(0);
    let mut next_review = event(Source::Codex, "next", time(next, 2, 0, 0), model, 1_000_000);
    next_review.tokens.cache_read = Some(200_000);
    next_review.tokens.output = Some(100_000);
    next_review.tokens.total = Some(1_100_000);
    let entries = [
        first_review,
        next_review,
        event(
            Source::OpenCode,
            "other-tool",
            time(first, 2, 0, 0),
            model,
            8,
        ),
        logged,
        kimi,
    ];

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("usage.sqlite3");
    let mut store = Store::open(&path).unwrap();
    store
        .apply_batch("fee-fixture", &Cursor::default(), &entries)
        .unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let report = |query: &Query, enabled| {
        report_in_timezone(&reader.connection, query, &Utc, enabled).unwrap()
    };
    let all = Query::default();
    let original = report(&all, false);
    assert_eq!(original.totals.priced_records, 4);
    assert_eq!(original.fees.review_usd, Some(0));
    assert_eq!(original.fees.review_priced_records, 2);
    assert!(!original.fees.review_luna);
    assert_eq!(original.fees.gaps[0].source, "opencode");
    assert_eq!(original.fees.gaps[0].reasons.count(), 1);
    assert_eq!(original.fees.review_dates, Some((first, next)));

    let updated = report(&all, true);
    assert_eq!(updated.totals.records, 5);
    assert_eq!(updated.totals.priced_records, 4);
    assert_eq!(updated.fees.review_priced_records, 2);
    assert!(updated.fees.review_luna);
    assert_eq!(updated.fees.review_usd, Some(484_000_000_000));
    assert_eq!(updated.fees.gaps.len(), 1);
    assert_eq!(
        updated
            .fees
            .gaps
            .iter()
            .map(|gap| gap.reasons.count())
            .sum::<u64>(),
        1
    );
    assert_eq!(updated.fees.recorded_usd, Some(2 * UNITS_PER_USD));
    assert_eq!(updated.fees.reference_usd, Some(3 * UNITS_PER_USD));
    assert_eq!(
        updated.totals.estimated_usd,
        Some(5 * UNITS_PER_USD + 484_000_000_000)
    );
    assert_eq!(original.totals.total, updated.totals.total);

    let query = Query {
        start: Some(next),
        end: Some(next),
        source: Some(Source::Codex.id().into()),
        model: Some(CODEX_AUTO_REVIEW_MODEL.into()),
        ..Query::default()
    };
    let page = details::page(
        &reader.connection,
        &query,
        &Utc,
        UsageOptions::default(),
        &UsagePosition::First,
        true,
    )
    .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].cursor.event_key, "next");
    assert_eq!(page.rows[0].totals.fresh_input, Some(800_000));
    assert_eq!(page.rows[0].totals, report(&query, true).totals);
    let page = details::page(
        &reader.connection,
        &all,
        &Utc,
        UsageOptions::default(),
        &UsagePosition::First,
        true,
    )
    .unwrap();
    let logged = page
        .rows
        .iter()
        .find(|row| row.cursor.event_key == "logged")
        .unwrap();
    assert_eq!(logged.totals.estimated_usd, Some(2 * UNITS_PER_USD));
    assert_eq!(logged.totals.recorded_cost_records, 1);
    let unpriced = page
        .rows
        .iter()
        .find(|row| row.cursor.event_key == "other-tool")
        .unwrap();
    assert_eq!(unpriced.totals.estimated_usd, None);

    let filtered = report(
        &Query {
            start: Some(first),
            end: Some(first),
            source: Some(Source::Codex.id().into()),
            ..all.clone()
        },
        true,
    );
    assert_eq!(filtered.totals.records, 2);
    assert!(filtered.fees.gaps.is_empty());
    assert_eq!(filtered.fees.review_priced_records, 1);
    assert_eq!(filtered.fees.review_usd, Some(200_000_000_000));
    assert_eq!(filtered.fees.recorded_usd, Some(2 * UNITS_PER_USD));
    assert_eq!(report(&all, false), original);
}

#[test]
fn total_can_be_derived_from_response_fragments_without_replacing_a_reported_total() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut first = event(Source::Claude, "fragments", 1, None, 12);
    first.tokens.output = None;
    first.tokens.total = None;
    store
        .apply_batch("file", &Cursor::default(), &[first])
        .unwrap();
    let initial = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(initial.totals.total, None);
    assert!(initial.totals.incomplete);

    let mut second = event(Source::Claude, "fragments", 2, None, 0);
    second.tokens.input = None;
    second.tokens.output = Some(7);
    second.tokens.total = None;
    store
        .apply_batch("file", &Cursor::default(), std::slice::from_ref(&second))
        .unwrap();
    let combined = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(combined.totals.total, Some(19));
    assert!(!combined.totals.incomplete);

    second.tokens.total = Some(20);
    store
        .apply_batch("file", &Cursor::default(), &[second])
        .unwrap();
    let reported = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(reported.totals.total, Some(20));
    assert!(!reported.totals.incomplete);
}

#[test]
fn local_midnight_monday_and_month_boundaries_share_the_same_daily_totals() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let sunday = date(2025, 8, 31);
    let monday = date(2025, 9, 1);
    let tuesday = date(2025, 9, 2);
    let timezone = FixedOffset::east_opt(8 * 3600).unwrap();
    let events = [
        event(Source::Codex, "a", time(sunday, 15, 59, 59), None, 2),
        event(Source::Codex, "b", time(sunday, 16, 0, 0), None, 3),
        event(Source::Codex, "c", time(monday, 15, 59, 59), None, 5),
        event(Source::Codex, "d", time(monday, 16, 0, 0), None, 7),
    ];
    store
        .apply_batch("file", &Cursor::default(), &events)
        .unwrap();

    let mut query = Query {
        start: Some(sunday),
        end: Some(tuesday),
        group: GroupBy::Week,
        ..Query::default()
    };
    let weekly = store.report_in_timezone(&query, &timezone).unwrap();
    let values = |periods: &[Period]| {
        periods
            .iter()
            .map(|p| (p.date, p.totals.total))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values(&weekly.daily),
        [(sunday, Some(2)), (monday, Some(8)), (tuesday, Some(7))]
    );
    assert_eq!(
        values(&weekly.series),
        [(date(2025, 8, 25), Some(2)), (monday, Some(15))]
    );

    query.group = GroupBy::Month;
    let monthly = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(monthly.daily, weekly.daily);
    assert_eq!(
        values(&monthly.series),
        [(date(2025, 8, 1), Some(2)), (monday, Some(15))]
    );

    query.group = GroupBy::Day;
    query.start = Some(monday);
    query.end = Some(monday);
    let daily = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(daily.daily, daily.series);
    assert_eq!(values(&daily.series), [(monday, Some(8))]);

    query.end = None;
    let since_monday = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(
        values(&since_monday.series),
        [(monday, Some(8)), (tuesday, Some(7))]
    );
    query.start = None;
    query.end = Some(monday);
    let through_monday = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(
        values(&through_monday.series),
        [(sunday, Some(2)), (monday, Some(8))]
    );
}

#[test]
fn token_counts_support_the_unsigned_range_and_flag_overflow() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let cursor = Cursor::default();
    let mut huge = event(Source::Claude, "a", 1, None, i64::MAX as u64);
    store
        .apply_batch("file", &cursor, std::slice::from_ref(&huge))
        .unwrap();
    let huge_count = u64::MAX - 3;
    huge.tokens.input = Some(huge_count);
    huge.tokens.total = Some(huge_count);
    assert_eq!(store.apply_batch("file", &cursor, &[huge]).unwrap(), 1);

    let query = Query::default();
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(report.totals.total, Some(huge_count));
    assert!(!report.totals.incomplete);

    let extra = event(Source::Claude, "b", 2, None, 3);
    store.apply_batch("file", &cursor, &[extra]).unwrap();
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(report.totals.total, Some(u64::MAX));
    assert!(!report.totals.incomplete);

    let overflow = event(Source::Claude, "c", 3, None, 1);
    store.apply_batch("file", &cursor, &[overflow]).unwrap();
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(report.totals.total, Some(u64::MAX));
    assert!(report.totals.incomplete);
}
