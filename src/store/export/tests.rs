use std::fs;

use super::*;
use crate::{
    domain::{Cursor, Source, Tokens, UsageEvent},
    pricing::CODEX_AUTO_REVIEW_MODEL,
    store::{Store, encode_count},
};
use chrono::Utc;
use rusqlite::params;
use tempfile::tempdir;

fn event(index: i64) -> UsageEvent {
    UsageEvent {
        source: Source::Codex,
        key: format!("private-{index}"),
        timestamp: index,
        model: Some("样本".into()),
        tokens: Tokens {
            input: Some(10),
            output: Some(2),
            cache_read: Some(3),
            cache_write: Some(2),
            cache_write_extended: Some(1),
            ..Tokens::default()
        },
        recorded_cost: Some(UNITS_PER_USD + 1),
        revision: None,
    }
}

fn write(store: &mut Store, events: &[UsageEvent]) {
    store
        .apply_batch("private-path", &Cursor::default(), events)
        .unwrap();
}

#[test]
fn details_span_pages_and_preserve_text_and_precision_without_identifiers() {
    let work = tempdir().unwrap();
    let db = work.path().join("统计 库.db");
    let dest = work.path().join("使用 明细.CSV");
    let mut store = Store::open(&db).unwrap();
    let mut events: Vec<_> = (1..=28).map(event).collect();
    events[0].source = Source::Claude;
    events[1].model = Some(" \t=中文,\"引号\"\r\n下一行".into());
    events[2].recorded_cost = None;
    events[2].model = None;
    events[3].tokens = Tokens::default();
    events[3].recorded_cost = Some(u128::MAX);
    events[27].tokens.input = Some(99);
    write(&mut store, &events);
    let expected = read::snapshot_version(&store.connection, false).unwrap();
    let query = Query {
        source: Some("codex".into()),
        ..Query::default()
    };
    assert_eq!(csv(&db, &dest, &query, expected, Some(false)).unwrap(), 27);
    let result = fs::read_to_string(&dest).unwrap();
    assert!(result.starts_with("\u{feff}范围开始,范围结束"));
    assert!(
        result
            .lines()
            .nth(1)
            .unwrap()
            .contains(",1,99,94,2,101,3,2,1,1.000000000001,1.000000000001,")
    );
    assert!(!result.contains("private"));
    assert!(result.contains("\"' \t=中文,\"\"引号\"\"\r\n下一行\""));
    assert!(result.contains("340282366920938463463374607.431768211455"));
    assert!(csv(&db, &dest, &query, expected, None).is_err());
    assert_eq!(fs::read_to_string(dest).unwrap(), result);
    let dest = work.path().join("未计价.csv");
    assert_eq!(csv(&db, &dest, &query, expected, Some(true)).unwrap(), 1);
    let output = fs::read_to_string(dest).unwrap();
    let cols: Vec<_> = output.lines().nth(1).unwrap().split(',').collect();
    assert_eq!(
        cols.len(),
        output.lines().next().unwrap().split(',').count()
    );
    assert_eq!(cols[7], "\"\"");
    assert_eq!(&cols[16..22], &[""; 6]);
    assert_eq!(&cols[22..29], &["1", "1", "0", "0", "0", "0", "1"]);
    assert_eq!(&cols[29..], &["10", "3", "1"]);
}

#[test]
fn escape_formula_prefixes_even_after_whitespace_or_byte_order_mark() {
    for value in [
        "=x",
        "+x",
        "-x",
        "@x",
        "  \t＝1",
        "\rname",
        "\nt",
        "\t",
        "\u{feff}@x",
        "　＋1",
    ] {
        assert_eq!(text(value), format!("\"'{value}\""));
    }
    assert_eq!(text(" 中文, \"字\" "), "\" 中文, \"\"字\"\" \"");
}

#[test]
fn summary_uses_local_day_boundaries_and_expected_review_policy() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let zone = FixedOffset::east_opt(5 * 3600 + 45 * 60).unwrap();
    let start = zone.with_ymd_and_hms(2024, 3, 1, 0, 0, 0).unwrap();
    let t = start.timestamp();
    let mut batch = [event(t - 1), event(t), event(t + 86399), event(t + 86400)];
    for e in &mut batch {
        e.model = Some(CODEX_AUTO_REVIEW_MODEL.into());
    }
    batch[1].recorded_cost = None;
    write(&mut store, &batch);
    store.refresh_rollups().unwrap();
    let day = start.date_naive();
    let query = Query {
        start: Some(day),
        end: Some(day),
        ..Query::default()
    };
    for luna in [false, true] {
        let mut buf = Vec::new();
        assert_eq!(
            stream(&store.connection, &query, luna, None, &zone, &mut buf).unwrap(),
            1
        );
        let result = String::from_utf8(buf).unwrap();
        let line = result.lines().nth(1).unwrap();
        assert!(line.starts_with("2024-03-01,2024-03-01,本地汇总,2024-03-01,,UTC+05:45,"));
        let cols: Vec<_> = line.split(',').collect();
        assert_eq!(&cols[8..16], &["2", "20", "10", "4", "24", "6", "4", "2"]);
        // 5 fresh, 2 output, 3 cached, 1 standard and 1 extended write.
        let fee = if luna { 4_210_000 } else { 0 };
        let amount = read::report_in_timezone(&store.connection, &query, &zone, luna)
            .unwrap()
            .totals
            .estimated_usd;
        assert_eq!(amount, Some(UNITS_PER_USD + 1 + fee));
        assert_eq!(cols[16], format!("1.{:012}", fee + 1));
        assert_eq!(cols[17], "1.000000000001");
        assert_eq!(cols[if luna { 20 } else { 19 }], format!("0.{fee:012}"));
    }
    let mut buf = Vec::new();
    assert_eq!(
        stream(
            &store.connection,
            &Query::default(),
            false,
            None,
            &zone,
            &mut buf
        )
        .unwrap(),
        3
    );
}

#[test]
fn mixed_prices_keep_missing_values_distinct_from_free_usage() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut events = [event(1), event(2), event(3)];
    for event in &mut events {
        event.model = Some("gpt-5.6".into());
        event.timestamp = 0;
    }
    events[0].recorded_cost = Some(0);
    events[1].recorded_cost = None;
    events[2].recorded_cost = None;
    events[2].tokens = Tokens::default();
    write(&mut store, &events);
    let query = Query {
        model: Some("gpt-5.6".into()),
        ..Query::default()
    };
    let mut buf = Vec::new();
    assert_eq!(
        stream(&store.connection, &query, false, None, &Utc, &mut buf).unwrap(),
        1
    );
    let output = String::from_utf8(buf).unwrap();
    let cols: Vec<_> = output.lines().nth(1).unwrap().split(',').collect();
    // 5 * 5 + 2 * 30 + 3 * 0.5 + 6.25 + 12.5 = 105.25 microdollars.
    assert_eq!(
        &cols[16..19],
        &["0.000105250000", "0.000000000000", "0.000105250000"]
    );
    assert_eq!(&cols[22..29], &["1", "0", "1", "0", "0", "1", "1"]);
    assert_eq!(&cols[29..], &["20", "6", "2"]);
    let mut buf = Vec::new();
    assert_eq!(
        stream(
            &store.connection,
            &query,
            false,
            Some(false),
            &Utc,
            &mut buf
        )
        .unwrap(),
        3
    );
    let output = String::from_utf8(buf).unwrap();
    let amounts = output
        .lines()
        .skip(1)
        .map(|line| line.split(',').nth(16).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(amounts, ["", "0.000105250000", "0.000000000000"]);
}

#[test]
fn preferred_and_superseded_history_are_decided_before_filtering_models() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    write(&mut store, &[event(0), event(86400), event(86400 * 36500)]);
    let db = &store.connection;
    db.execute_batch(
        "CREATE TABLE imported_daily_usage (
         date TEXT, app TEXT, model TEXT, records INTEGER, input_tokens INTEGER,
         fresh_input_tokens INTEGER, output_tokens INTEGER, total_tokens INTEGER,
         cache_read_tokens INTEGER, cache_write_tokens INTEGER, cost_units TEXT,
         incomplete INTEGER, preferred INTEGER, PRIMARY KEY(date,app,model)
         ) WITHOUT ROWID",
    )
    .unwrap();
    for (day, preferred) in [("1970-01-01", true), ("1970-01-02", false)] {
        db.execute(
            "INSERT INTO imported_daily_usage VALUES (
            ?1,'codex','历史',?2,NULL,NULL,NULL,?3,NULL,NULL,'3000000000000',1,?4)",
            params![
                day,
                encode_count(Some(3)),
                encode_count(Some(99)),
                preferred
            ],
        )
        .unwrap();
    }
    let export = |query: &Query, mode| {
        let mut buf = Vec::new();
        let count = stream(db, query, false, mode, &Utc, &mut buf).unwrap();
        (count, String::from_utf8(buf).unwrap())
    };
    let query = Query {
        model: Some("历史".into()),
        ..Query::default()
    };
    let (n, result) = export(&query, None);
    assert_eq!(n, 1);
    assert!(result.contains("历史汇总,1970-01-01,,历史日期（偏移未知）"));
    assert!(result.contains(",3,,,,99,,,,3.000000000000,,,,,3.000000000000,"));
    assert_eq!(export(&query, Some(false)).0, 0);
    let (n, details) = export(&Query::default(), Some(false));
    assert_eq!(n, 2);
    assert!(!details.contains("1970-01-01"));
    assert_eq!(export(&Query::default(), None).0, 3);
}

#[test]
fn concurrent_commit_never_changes_pinned_data_or_publishes_a_partial_file() {
    let work = tempdir().unwrap();
    let db = work.path().join("live.db");
    let dest = work.path().join("report.csv");
    let mut store = Store::open(&db).unwrap();
    write(&mut store, &[event(0)]);
    let expected = read::snapshot_version(&store.connection, false).unwrap();
    let reader = ReportReader::open(&db).unwrap();
    let tx = reader.connection.unchecked_transaction().unwrap();
    check_version(&tx, expected).unwrap();
    write(&mut store, &[event(1)]);
    let mut file = NamedTempFile::new_in(work.path()).unwrap();
    let path = file.path().to_owned();
    let query = Query::default();
    assert_eq!(
        stream(&tx, &query, false, Some(false), &Utc, &mut file).unwrap(),
        1
    );
    tx.commit().unwrap();
    assert_eq!(publish(file, &db, &dest, expected).unwrap_err(), STALE);
    assert!(!path.exists());
    assert_eq!(csv(&db, &dest, &query, expected, None).unwrap_err(), STALE);
    let current = read::snapshot_version(&store.connection, false).unwrap();
    let other = ReportVersion {
        database: !current.database,
        ..current
    };
    assert_eq!(csv(&db, &dest, &query, other, None).unwrap_err(), STALE);
    assert!(!dest.exists());
    for file in ["backup.db", "live.db", "live.db:extra.csv", "live.db-wal"] {
        assert!(csv(&db, &work.path().join(file), &query, current, None).is_err());
    }
    assert_eq!(csv(&db, &dest, &query, current, Some(false)).unwrap(), 2);
}
