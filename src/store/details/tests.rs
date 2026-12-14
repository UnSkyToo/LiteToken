use std::path::Path;

use chrono::{FixedOffset, NaiveDate, Utc};
use rusqlite::{StatementStatus, params};

use super::*;
use crate::store::{ReportReader, Store, migrations::SCHEMA};

const TOKENS: UsageOptions = UsageOptions {
    sort: UsageSort::Tokens,
    unpriced_only: false,
};

#[test]
fn upgrading_a_live_reader_preserves_history_and_filtered_token_totals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("明细 旧版.sqlite3");
    let legacy = Connection::open(&path).unwrap();
    legacy.execute_batch(SCHEMA).unwrap();
    legacy
        .execute_batch(
            "PRAGMA user_version = 5;
         CREATE TABLE imported_daily_usage (
             date, app, model, records, input_tokens, fresh_input_tokens, output_tokens,
             total_tokens, cache_read_tokens, cache_write_tokens, cost_units, incomplete, preferred
         );
         INSERT INTO imported_daily_usage (date, app, model, incomplete, preferred)
         VALUES ('1970-01-01', 'codex', 'other', 0, 1);",
        )
        .unwrap();
    legacy
        .execute(
            "INSERT INTO usage_events
         (source, event_key, timestamp, model, input_tokens, output_tokens) VALUES
         ('codex', 'preferred-history', 0, 'test', ?1, ?1),
         ('codex', 'before-start', -28801, 'test', ?1, ?1),
         ('codex', 'after-end', 144000, 'test', ?1, ?1),
         ('codex', 'other-model', 57600, 'other', ?1, ?1),
         ('claude', 'other-source', 57600, 'test', ?1, ?1),
         ('codex', 'selected', 57600, 'test', ?1, ?2)",
            params![encode_count(Some(10)), encode_count(Some(3))],
        )
        .unwrap();
    drop(legacy);
    let reader = ReportReader::open(&path).unwrap();
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let query = Query {
        source: Some("codex".into()),
        model: Some("test".into()),
        start: NaiveDate::from_ymd_opt(1970, 1, 1),
        end: NaiveDate::from_ymd_opt(1970, 1, 2),
        ..Query::default()
    };
    let check = || {
        let result = page(
            &reader.connection,
            &query,
            &zone,
            TOKENS,
            &UsagePosition::First,
            false,
        )
        .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].cursor.event_key, "selected");
        assert_eq!(result.rows[0].cursor.value, Some(13));
    };
    check();
    let _writer = Store::open(&path).unwrap();
    check();
}

#[test]
fn token_pages_match_checked_unsigned_totals_across_nulls_in_both_directions() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    let counts = [
        None,
        Some(0),
        Some(1),
        Some((1_u64 << 63) - 1),
        Some(1 << 63),
        Some((1 << 63) + 1),
        Some(u64::MAX - 1),
        Some(u64::MAX),
    ];
    let mut expected = Vec::new();
    for input in counts {
        for output in counts {
            for reported in [None, Some(0), Some(u64::MAX)] {
                let key = format!("事件-{:03}", expected.len());
                let timestamp = (expected.len() % 5) as i64;
                let source = if timestamp % 2 == 0 {
                    "claude"
                } else {
                    "codex"
                };
                db.execute(
                    "INSERT INTO usage_events
                     (source, event_key, timestamp, input_tokens, output_tokens, total_tokens)
                     VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        source,
                        key,
                        timestamp,
                        encode_count(input),
                        encode_count(output),
                        encode_count(reported)
                    ],
                )
                .unwrap();
                let total = reported.or_else(|| input?.checked_add(output?));
                expected.push(UsageCursor {
                    value: total.map(u128::from),
                    timestamp,
                    source: source.to_owned(),
                    event_key: key,
                });
            }
        }
    }
    expected.sort_unstable_by(|a, b| b.cmp(a));
    let read = |position| page(db, &Query::default(), &Utc, TOKENS, &position, false).unwrap();
    let mut current = read(UsagePosition::First);
    for (i, chunk) in expected.chunks(PAGE_SIZE).enumerate() {
        assert!(current.rows.iter().map(|row| &row.cursor).eq(chunk));
        assert_eq!(current.has_previous, i > 0);
        assert_eq!(current.has_next, (i + 1) * PAGE_SIZE < expected.len());
        if current.has_next {
            let next = read(UsagePosition::Next(chunk.last().unwrap().clone()));
            let prev = read(UsagePosition::Previous(next.rows[0].cursor.clone()));
            assert!(prev.rows.iter().map(|row| &row.cursor).eq(chunk));
            assert_eq!(prev.has_previous, current.has_previous);
            assert!(prev.has_next);
            current = next;
        }
    }
}

#[test]
fn token_queries_seek_into_deep_ties_without_sorting_or_scanning_the_prefix() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    db.execute_batch(
        "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id < 4096)
         INSERT INTO usage_events (source, event_key, timestamp, total_tokens)
         SELECT 'codex', printf('%04d',id), 1, CASE WHEN id <= 2048 THEN 0 END FROM ids;",
    )
    .unwrap();
    let query = Query {
        source: Some("codex".to_owned()),
        ..Query::default()
    };
    let bounds = timestamp_bounds(&query);
    for (scan, value, id) in [
        (Scan::KnownTokens, Some(1_u128 << 63), 1024),
        (Scan::UnknownTokens, None, 3072),
    ] {
        let cursor = UsageCursor {
            value,
            timestamp: 1,
            source: "codex".into(),
            event_key: id.to_string(),
        };
        let token = value.map(|_| 0);
        for reverse in [false, true] {
            let (sql, args, _) = scan.sql(&query, &bounds, Some(&cursor), &token, reverse);
            let mut stmt = db.prepare(&sql).unwrap();
            let key: String = stmt.query_row(args.as_slice(), |row| row.get(10)).unwrap();
            assert_eq!(key, (if reverse { id + 1 } else { id - 1 }).to_string());
            assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
            assert!(stmt.get_status(StatementStatus::VmStep) < 1024, "{sql}");
        }
    }
}

#[test]
fn indexed_token_scan_yields_while_skipping_priced_rows_or_absent_models() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    db.execute_batch(
        "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id < 260)
         INSERT INTO usage_events (source, event_key, timestamp, total_tokens, recorded_cost_units)
         SELECT 'opencode', id, 1, id, CASE WHEN id > 1 THEN '1' END FROM ids;",
    )
    .unwrap();
    let query = Query {
        source: Some("opencode".into()),
        model: Some(String::new()),
        ..Query::default()
    };
    let options = UsageOptions {
        unpriced_only: true,
        ..TOKENS
    };
    for model in ["", "absent"] {
        let filtered = Query {
            model: Some(model.into()),
            ..query.clone()
        };
        let mut checks = 0;
        let yielded = page_interruptible(
            db,
            &filtered,
            &Utc,
            options,
            &UsagePosition::First,
            false,
            || {
                checks += 1;
                checks > 1
            },
        )
        .unwrap();
        assert!(yielded.is_none());
    }
    let result = page(db, &query, &Utc, options, &UsagePosition::First, false).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].cursor.event_key, "1");
}

#[test]
fn sparse_filters_use_small_indexes_and_preserve_ranked_pagination() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    db.execute_batch(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i < 10000)
         INSERT INTO usage_events (source,event_key,timestamp,model,total_tokens)
         SELECT 'codex',printf('%05d',i),
            CASE WHEN i<=15 THEN 0 ELSE 864000 END,
            CASE WHEN i<=15 THEN 'rare' ELSE 'common' END,
            CASE WHEN i<=13 THEN i END FROM ids;",
    )
    .unwrap();
    let rare = Query {
        source: Some("codex".into()),
        model: Some("rare".into()),
        ..Query::default()
    };
    let day = |d| Query {
        start: NaiveDate::from_ymd_opt(1970, 1, d),
        end: NaiveDate::from_ymd_opt(1970, 1, d),
        ..Query::default()
    };
    let scans =
        |q: &Query| page_scans(db, q, &timestamp_bounds(q), TOKENS, &UsagePosition::First).unwrap();
    assert!(matches!(
        scans(&Query::default()),
        [Scan::KnownTokens, Scan::UnknownTokens]
    ));
    assert!(matches!(scans(&rare), [Scan::SmallSourceModel]));
    assert!(matches!(scans(&day(1)), [Scan::SmallTimeRange]));
    assert!(matches!(scans(&day(6)), [Scan::SmallTimeRange]));
    assert!(
        page(db, &day(6), &Utc, TOKENS, &UsagePosition::First, false)
            .unwrap()
            .rows
            .is_empty()
    );
    for query in [rare, day(1)] {
        let read = |pos| page(db, &query, &Utc, TOKENS, &pos, false).unwrap();
        let one = read(UsagePosition::First);
        let two = read(UsagePosition::Next(one.rows[11].cursor.clone()));
        let prev = read(UsagePosition::Previous(two.rows[0].cursor.clone()));
        assert_eq!((one.rows.len(), two.rows.len()), (12, 3));
        assert_eq!(two.rows.last().unwrap().cursor.value, None);
        assert!(
            one.rows
                .iter()
                .zip(prev.rows.iter())
                .all(|(a, b)| a.cursor == b.cursor)
        );
    }
}
