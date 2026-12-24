use std::path::Path;

use chrono::{FixedOffset, NaiveDate, Utc};
use rusqlite::{StatementStatus, params};

use super::*;
use crate::store::{ReportReader, Store, read::event_usage};

const TOKENS: UsageOptions = UsageOptions {
    local_hour: None,
    sort: UsageSort::Tokens,
    unpriced_only: false,
};

const COST: UsageOptions = UsageOptions {
    local_hour: None,
    sort: UsageSort::Cost,
    unpriced_only: false,
};

#[test]
fn detail_summary_matches_every_page_for_mixed_hours_and_pricing_filters() {
    use crate::domain::Totals;
    use crate::store::read::detail_summary_in_timezone;
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    for i in 0..30 {
        // One hourly group contains both priced usage and usage with a
        // reported total but missing output. Both have valid cache samples.
        store.connection.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,
             cache_read_tokens,total_tokens) VALUES('codex',?,?,'gpt-5.4',?,?,?,?)",
            params![format!("row-{i}"), 1650+i*10, encode_count(Some(100)),
                encode_count((i%2==0).then_some(10)),encode_count(Some(40)),encode_count(Some(110))],
        ).unwrap();
    }
    store.connection.execute(
        "INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,cache_read_tokens,recorded_cost_units) VALUES
         ('codex','zero-hit',3600,NULL,?1,?2,?3,NULL),
         ('codex','missing-read',3650,'',?4,?5,NULL,NULL),
         ('opencode','free',3700,'unknown',?1,?2,?3,'0'),
         ('codex','review',86400,'codex-auto-review',?1,?2,?3,NULL)",
        params![encode_count(Some(400)),encode_count(Some(10)),encode_count(Some(0)),encode_count(Some(500)),encode_count(Some(11))]
    ).unwrap();
    let verify = |db: &Connection| {
        let q = Query::default();
        let unpriced = UsageOptions {
            unpriced_only: true,
            ..COST
        };
        let (_, total) = detail_summary_in_timezone(db, &q, unpriced, &Utc, false, || false)
            .unwrap()
            .unwrap();
        assert_eq!(
            (total.records, total.total, total.estimated_usd),
            (17, Some(2571), None)
        );
        assert_eq!(
            (
                total.cache_sample.records,
                total.cache_sample.read,
                total.cache_sample.input
            ),
            (16, 600, 1900)
        );
        assert!(total.incomplete);
        let (_, hour) = detail_summary_in_timezone(
            db,
            &q,
            UsageOptions {
                local_hour: Some(0),
                ..unpriced
            },
            &Utc,
            false,
            || false,
        )
        .unwrap()
        .unwrap();
        assert_eq!((hour.records, hour.total), (15, Some(1650)));
        let first = NaiveDate::from_ymd_opt(1970, 1, 1);
        for query in [
            Query::default(),
            Query {
                start: first,
                end: first,
                ..Default::default()
            },
            Query {
                source: Some("codex".into()),
                model: Some("gpt-5.4".into()),
                ..Default::default()
            },
            Query {
                model: Some(String::new()),
                ..Default::default()
            },
            Query {
                source: Some("missing".into()),
                ..Default::default()
            },
        ] {
            for (offset, local_hour) in [
                (0, None),
                (0, Some(1)),
                (19_800, Some(5)),
                (19_800, Some(6)),
            ] {
                let zone = FixedOffset::east_opt(offset).unwrap();
                for luna in [false, true] {
                    for sort in [UsageSort::Time, UsageSort::Tokens, UsageSort::Cost] {
                        for unpriced_only in [false, true] {
                            let options = UsageOptions {
                                sort,
                                local_hour,
                                unpriced_only,
                            };
                            let (version, summary) = detail_summary_in_timezone(
                                db,
                                &query,
                                options,
                                &zone,
                                luna,
                                || false,
                            )
                            .unwrap()
                            .unwrap();
                            let mut pos = UsagePosition::FirstAt(version);
                            let mut all = Totals::default();
                            loop {
                                let part = page(db, &query, &zone, options, &pos, luna).unwrap();
                                assert!(!part.stale);
                                for row in &part.rows {
                                    crate::reporting::merge_totals(&mut all, &row.totals);
                                }
                                if !part.has_next {
                                    break;
                                }
                                pos = UsagePosition::Next(part.rows.last().unwrap().cursor.clone());
                            }
                            assert_eq!(summary, all, "{query:?} {options:?} {luna} {offset}");
                        }
                    }
                }
            }
        }
        assert!(
            detail_summary_in_timezone(db, &q, unpriced, &Utc, false, || true)
                .unwrap()
                .is_none()
        );
    };
    verify(&store.connection);
    store.refresh_rollups().unwrap();
    assert!(
        store
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM report_overview WHERE priced>0 AND priced<records)",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    verify(&store.connection);
    store
        .connection
        .execute(
            "UPDATE usage_events SET timestamp=3610 WHERE event_key='missing-read'",
            [],
        )
        .unwrap();
    verify(&store.connection);
}

#[test]
fn model_only_probes_seek_across_tools_for_named_empty_and_missing_models() {
    let db = Store::open(Path::new(":memory:")).unwrap().connection;
    db.execute_batch(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<20000)
         INSERT INTO usage_events(source,event_key,timestamp,model)
         SELECT CASE i%2 WHEN 0 THEN 'codex' ELSE 'custom' END,i,10,'common' FROM ids;
         INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
         VALUES ('custom','a',1,'rare',1,'2'),('codex','b',2,'rare',2,'1'),
                ('custom','c',1,NULL,1,NULL),('codex','d',2,'',2,NULL);",
    )
    .unwrap();
    for (model, keys) in [("rare", "ba"), ("", "dc"), ("absent", "")] {
        let q = Query {
            model: Some(model.to_owned()),
            ..Query::default()
        };
        let bounds = timestamp_bounds(&q);
        for options in [UsageOptions::default(), TOKENS, COST] {
            let scans = page_scans(&db, &q, &bounds, options, &UsagePosition::First).unwrap();
            assert!(matches!(scans, [Scan::SmallSourceModel]));
            let (sql, args, _) = scans[0].sql(&q, &bounds, None, &None, false);
            let mut stmt = db.prepare(&sql).unwrap();
            assert_eq!(
                stmt.query_map(args.as_slice(), |_| Ok(())).unwrap().count(),
                keys.len()
            );
            assert!(stmt.get_status(StatementStatus::VmStep) < 1024, "{sql}");
            let result = page(&db, &q, &Utc, options, &UsagePosition::First, false).unwrap();
            let actual: String = result
                .rows
                .iter()
                .map(|r| r.cursor.event_key.as_str())
                .collect();
            assert_eq!(
                actual,
                if options == COST && model == "rare" {
                    "ab"
                } else {
                    keys
                }
            );
        }
    }
}

#[test]
fn exact_cost_ranks_match_full_sort_and_unpriced_pages_under_both_review_policies() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    for i in 0..96u64 {
        let model = match (i / 8) % 3 {
            0 => "openai/gpt-5.4-2026-03-05:high",
            1 => "codex-auto-review",
            _ => "unknown",
        };
        let recorded = match i % 8 {
            0 | 1 => Some(u128::MAX - u128::from(i % 2)),
            2 => Some(0),
            _ => None,
        };
        db.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,
             cache_read_tokens,recorded_cost_units) VALUES(?,?,?,?,?,?,?,?)",
            params![
                if i < 48 { "codex" } else { "opencode" },
                format!("事件-{i:03}"),
                (i % 3) as i64,
                model,
                encode_count(Some(100)),
                encode_count(Some(i)),
                encode_count((i % 4 != 0).then_some(if i % 8 == 5 { 101 } else { 5 })),
                recorded.map(|c| c.to_string()),
            ],
        )
        .unwrap();
    }
    // An invalid timestamp cannot displace a valid row from the page.
    db.execute(
        "INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units)
        VALUES('codex','bad',9223372036854775807,?)",
        [u128::MAX.to_string()],
    )
    .unwrap();
    for review in [false, true] {
        let version = snapshot_version(db, review).unwrap();
        let mut expected = db
            .prepare(&format!(
                "SELECT {EVENT_COLUMNS},event_key FROM usage_events WHERE event_key != 'bad'"
            ))
            .unwrap()
            .query_map([], |r| {
                let source: String = r.get(1)?;
                let (_, _, price) =
                    event_usage(r, &source, r.get_ref(2)?.as_str_or_null()?, review)?;
                Ok(UsageCursor {
                    value: price.amount.ok(),
                    timestamp: r.get(0)?,
                    source,
                    event_key: r.get(10)?,
                    version,
                })
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        expected.sort_unstable_by(|a, b| b.cmp(a));
        for unpriced_only in [false, true] {
            if unpriced_only {
                expected.retain(|r| r.value.is_none());
            }
            let options = UsageOptions {
                unpriced_only,
                ..COST
            };
            let read = |pos| page(db, &Query::default(), &Utc, options, &pos, review).unwrap();
            let mut result = read(UsagePosition::First);
            for (index, chunk) in expected.chunks(PAGE_SIZE).enumerate() {
                assert!(result.rows.iter().map(|r| &r.cursor).eq(chunk));
                assert!(
                    result
                        .rows
                        .iter()
                        .all(|r| r.price.amount.ok() == r.cursor.value)
                );
                assert_eq!(result.has_previous, index > 0);
                assert_eq!(result.has_next, (index + 1) * PAGE_SIZE < expected.len());
                if result.has_next {
                    result = read(UsagePosition::Next(chunk.last().unwrap().clone()));
                    let prev = read(UsagePosition::Previous(result.rows[0].cursor.clone()));
                    assert!(prev.rows.iter().map(|r| &r.cursor).eq(chunk));
                }
            }
        }
    }
}

#[test]
fn hourly_cost_bounds_match_exact_cursor_pages_through_moves_and_policy_switches() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    for i in 0..180i64 {
        let cost = match i % 9 {
            0 => Some(u128::MAX),
            1 | 2 => Some(u128::from(u64::MAX) + 1),
            3 => Some(0),
            _ => None,
        };
        db.execute(
            "INSERT INTO usage_events (source,event_key,timestamp,model,input_tokens,output_tokens,
            cache_read_tokens,recorded_cost_units,total_tokens) VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                if i % 4 == 0 { "opencode" } else { "codex" },
                format!("事件 {i:03}"),
                (i / 3 - 25) * 3600 - 1,
                ["unknown", "codex-auto-review", "gpt-5.4", ""][i as usize % 4],
                encode_count(Some(30)),
                encode_count(Some(i as u64 % 6)),
                encode_count(Some(1)),
                cost.map(|c| c.to_string()),
                encode_count((i % 5 != 0).then_some((i as u64 * 13) % 11))
            ],
        )
        .unwrap();
    }
    let collect = |db: &Connection| {
        let mut output = Vec::new();
        let tz = FixedOffset::east_opt(19800).unwrap();
        for q in [
            Query::default(),
            Query {
                start: NaiveDate::from_ymd_opt(1970, 1, 1),
                ..Default::default()
            },
        ] {
            for luna in [false, true] {
                for (sort, unpriced_only) in [
                    (UsageSort::Cost, false),
                    (UsageSort::Cost, true),
                    (UsageSort::Time, true),
                    (UsageSort::Tokens, true),
                ] {
                    let read = |pos| {
                        page(
                            db,
                            &q,
                            &tz,
                            UsageOptions {
                                unpriced_only,
                                local_hour: None,
                                sort,
                            },
                            &pos,
                            luna,
                        )
                        .unwrap()
                    };
                    let mut position = UsagePosition::First;
                    let mut previous = Vec::new();
                    loop {
                        let result = read(position);
                        let cursors = result
                            .rows
                            .into_iter()
                            .map(|r| r.cursor)
                            .collect::<Vec<_>>();
                        if result.has_previous {
                            let back = read(UsagePosition::Previous(cursors[0].clone()));
                            assert!(back.rows.iter().map(|r| &r.cursor).eq(&previous));
                        }
                        output.push(cursors.clone());
                        if !result.has_next {
                            break;
                        }
                        position = UsagePosition::Next(cursors.last().unwrap().clone());
                        previous = cursors;
                        assert!(output.len() < 512);
                    }
                }
            }
        }
        output
    };
    let raw = collect(db);
    store.refresh_rollups().unwrap();
    assert_eq!(collect(&store.connection), raw);
    let db = &store.connection;
    let old = raw[0][0].clone();
    db.execute_batch(
        "UPDATE usage_events SET timestamp=1000000,recorded_cost_units='340282366920938463463374607431768211455'
           WHERE event_key='事件 008';
         DELETE FROM usage_events WHERE event_key='事件 000';
         UPDATE usage_events SET recorded_cost_units=NULL WHERE event_key='事件 001';"
    ).unwrap();
    assert!(
        page(
            db,
            &Query::default(),
            &Utc,
            COST,
            &UsagePosition::Next(old),
            false
        )
        .unwrap()
        .stale
    );
    let dirty = collect(db);
    assert_eq!(dirty[0][0].event_key, "事件 008");
    db.execute_batch("DELETE FROM report_policy; DELETE FROM report_price_ranges")
        .unwrap();
    assert_eq!(collect(db), dirty);
    store.refresh_rollups().unwrap();
    assert_eq!(collect(&store.connection), dirty);
    let mut polls = 0;
    let page = page_interruptible(
        &store.connection,
        &Query::default(),
        &Utc,
        COST,
        &UsagePosition::First,
        false,
        || {
            polls += 1;
            polls == 3
        },
    )
    .unwrap();
    assert!(page.is_none());
}

#[test]
fn reopening_a_writer_preserves_filtered_token_totals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("明细 历史.sqlite3");
    let db = Store::open(&path).unwrap().connection;
    db.execute(
        "INSERT INTO usage_events
         (source, event_key, timestamp, model, input_tokens, output_tokens) VALUES
         ('codex', 'before-start', -28801, 'test', ?1, ?1),
         ('codex', 'after-end', 144000, 'test', ?1, ?1),
         ('codex', 'other-model', 57600, 'other', ?1, ?1),
         ('claude', 'other-source', 57600, 'test', ?1, ?1),
         ('codex', 'selected', 57600, 'test', ?1, ?2)",
        params![encode_count(Some(10)), encode_count(Some(3))],
    )
    .unwrap();
    drop(db);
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
                    version: Default::default(),
                    value: total.map(u128::from),
                    timestamp,
                    source: source.to_owned(),
                    event_key: key,
                });
            }
        }
    }
    let version = snapshot_version(db, false).unwrap();
    for row in &mut expected {
        row.version = version;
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
            version: Default::default(),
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
fn sparse_unpriced_pages_keep_ties_nulls_and_both_cursors_after_a_long_gap() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    // Twelve unpriced rows on the high side, then a long priced gap,
    // followed by known zeros and unknown totals. The extra row needed
    // to decide whether there is another page is beyond the probe.
    db.execute(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
         INSERT INTO usage_events(source,event_key,timestamp,total_tokens,recorded_cost_units)
         SELECT 'opencode', printf('paid-%d',i), 2, ?2, '1' FROM ids",
        params![UNPRICED_PROBE as i64 + 10, encode_count(Some(50))],
    )
    .unwrap();
    let mut expected = Vec::new();
    for i in 0..31 {
        let key = format!("unknown-{i:02}");
        let total = match i {
            0..12 => Some(100),
            12..23 => Some(0),
            _ => None,
        };
        db.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,total_tokens) VALUES('opencode',?1,1,?2)",
            params![key, encode_count(total)],
        ).unwrap();
        expected.push((total.map(u128::from), key));
    }
    let query = Query::default();
    for sort in [UsageSort::Tokens, UsageSort::Time, UsageSort::Cost] {
        let mut expected = expected.clone();
        if sort != UsageSort::Tokens {
            // All unpriced costs tie, so cost and time both fall back to the event key.
            for (value, _) in &mut expected {
                *value = None;
            }
        }
        expected.sort_unstable_by(|a, b| b.cmp(a));
        let options = UsageOptions {
            unpriced_only: true,
            sort,
            ..TOKENS
        };
        let read = |pos| page(db, &query, &Utc, options, &pos, false).unwrap();
        let mut current = read(UsagePosition::First);
        for (n, chunk) in expected.chunks(PAGE_SIZE).enumerate() {
            assert!(
                current
                    .rows
                    .iter()
                    .map(|r| (r.cursor.value, r.cursor.event_key.clone()))
                    .eq(chunk.iter().cloned())
            );
            assert_eq!(current.has_previous, n != 0);
            assert_eq!(current.has_next, n < 2);
            if current.has_next {
                let next = read(UsagePosition::Next(
                    current.rows.last().unwrap().cursor.clone(),
                ));
                let back = read(UsagePosition::Previous(next.rows[0].cursor.clone()));
                assert!(
                    current
                        .rows
                        .iter()
                        .map(|r| &r.cursor)
                        .eq(back.rows.iter().map(|r| &r.cursor))
                );
                assert_eq!(current.has_previous, back.has_previous);
                current = next;
            }
        }
        let mut checkpoints = 0;
        assert!(
            page_interruptible(
                db,
                &query,
                &Utc,
                options,
                &UsagePosition::First,
                false,
                || {
                    checkpoints += 1;
                    checkpoints > UNPRICED_PROBE / 128 + 3
                }
            )
            .unwrap()
            .is_none()
        );
    }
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

#[test]
fn cross_page_corrections_require_a_new_report_and_preserve_all_24_events() {
    use crate::domain::{Cursor, Source, Tokens, UsageEvent};
    use std::collections::BTreeSet;
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("跨页 修订.db");
    let mut store = Store::open(&db).unwrap();
    let reader = ReportReader::open(&db).unwrap();
    let record = |id: u64, amount: u64, revision: i64| UsageEvent {
        source: Source::Gemini,
        key: format!("id-{id}"),
        timestamp: id as i64,
        model: Some("synthetic".to_owned()),
        tokens: Tokens {
            total: Some(amount),
            ..Default::default()
        },
        recorded_cost: Some(amount.into()),
        revision: Some(revision),
    };
    let bulk = (1..=24).map(|n| record(n, 10 * n, 1)).collect::<Vec<_>>();
    store
        .apply_batch("fixture", &Cursor::default(), &bulk)
        .unwrap();
    let all = Query::default();
    let first_report = reader
        .report_interruptible(&all, false, || false)
        .unwrap()
        .unwrap();
    assert_eq!(first_report.1.totals.total, Some(3000));
    let page = |sort, position, pricing| {
        reader
            .usage_page(
                &all,
                UsageOptions {
                    local_hour: None,
                    sort,
                    unpriced_only: false,
                },
                &position,
                pricing,
            )
            .unwrap()
    };
    let options = [UsageSort::Time, UsageSort::Tokens, UsageSort::Cost];
    let boundaries = options.map(|sort| {
        let first = page(sort, UsagePosition::FirstAt(first_report.0), false);
        assert_eq!(first.rows.len(), 12);
        let next = UsagePosition::Next(first.rows.last().unwrap().cursor.clone());
        let second = page(sort, next.clone(), false);
        let previous = UsagePosition::Previous(second.rows[0].cursor.clone());
        (sort, next, previous)
    });
    // Move two records in opposite directions across the page boundary.
    store
        .apply_batch(
            "fixture",
            &Cursor::default(),
            &[record(24, 5, 2), record(1, 280, 2)],
        )
        .unwrap();
    let (version, report) = reader
        .report_interruptible(&all, false, || false)
        .unwrap()
        .unwrap();
    assert_ne!(version, first_report.0);
    assert_eq!(report.totals.total, Some(3035));
    for (sort, next, previous) in boundaries {
        for old in [UsagePosition::FirstAt(first_report.0), next, previous] {
            let stale = page(sort, old, false);
            assert!(stale.stale && stale.rows.is_empty() && !stale.has_next && !stale.has_previous);
        }
        let first = page(sort, UsagePosition::FirstAt(version), false);
        let boundary = UsagePosition::Next(first.rows.last().unwrap().cursor.clone());
        assert!(page(sort, boundary.clone(), true).stale);
        let second = page(sort, boundary, false);
        let keys: BTreeSet<_> = first
            .rows
            .iter()
            .chain(&second.rows)
            .map(|record| &record.cursor.event_key)
            .collect();
        assert_eq!(keys.len(), 24);
        assert!(!second.has_next);
    }
}

#[test]
fn the_report_and_its_version_share_a_snapshot_across_a_concurrent_commit() {
    use crate::domain::{Cursor, Source, Tokens, UsageEvent};
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("version.db");
    let mut writer = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let row = UsageEvent {
        source: Source::Codex,
        key: "single".into(),
        model: None,
        timestamp: 100,
        tokens: Tokens {
            total: Some(10),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: None,
    };
    let mut wrote = false;
    let query = Query::default();
    let (before, report) = reader
        .report_interruptible(&query, false, || {
            if !wrote {
                writer
                    .apply_batch("file", &Cursor::default(), std::slice::from_ref(&row))
                    .unwrap();
                wrote = true;
            }
            false
        })
        .unwrap()
        .unwrap();
    assert!(wrote);
    assert_eq!(report.totals.records, 0);
    let current = || {
        reader
            .report_interruptible(&query, false, || false)
            .unwrap()
            .unwrap()
            .0
    };
    let after = current();
    assert_ne!(after, before);
    assert!(
        reader
            .usage_page(&query, TOKENS, &UsagePosition::FirstAt(before), false)
            .unwrap()
            .stale
    );
    // Replaying the same event, moving just a cursor, or rolling back a delete
    // does not invalidate the committed page.
    writer
        .apply_batch(
            "file",
            &Cursor {
                offset: 20,
                ..Default::default()
            },
            &[row],
        )
        .unwrap();
    assert_eq!(current(), after);
    {
        let tx = writer.begin_batch().unwrap();
        tx.0.execute("DELETE FROM usage_events", []).unwrap();
        assert_eq!(current(), after);
    }
    assert_eq!(current(), after);
    writer
        .connection
        .execute("DELETE FROM usage_events", [])
        .unwrap();
    assert_ne!(current(), after);
    assert!(reader.connection.is_autocommit());
}

#[test]
fn the_sparse_probe_switches_at_the_documented_candidate_limit() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = &store.connection;
    db.execute_batch(
        "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<4096)
        INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens)
        SELECT 'codex',printf('%04d',id),1,'stable',id FROM ids;",
    )
    .unwrap();
    let filtered = Query {
        source: Some("codex".into()),
        model: Some("stable".into()),
        ..Query::default()
    };
    let scans = || {
        page_scans(
            db,
            &filtered,
            &timestamp_bounds(&filtered),
            TOKENS,
            &UsagePosition::First,
        )
        .unwrap()
    };
    assert!(matches!(scans(), [Scan::SmallSourceModel]));
    let first = || page(db, &filtered, &Utc, TOKENS, &UsagePosition::First, false).unwrap();
    let keys = |page: UsagePage| {
        page.rows
            .into_iter()
            .map(|r| r.cursor.event_key)
            .collect::<Vec<_>>()
    };
    let before = keys(first());
    db.execute("INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens) VALUES('codex','low',1,'stable',0)",[]).unwrap();
    assert!(matches!(scans(), [Scan::KnownTokens, Scan::UnknownTokens]));
    assert_eq!(before, keys(first()));
}
