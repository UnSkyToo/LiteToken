use litetoken::domain::{Cursor, Query, Source, Tokens, UsageEvent};
use litetoken::pricing::PRICE_TABLE_DATE;
use litetoken::store::Store;
use rusqlite::Connection;

#[test]
fn cost_summaries_match_events_and_survive_restart() -> rusqlite::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("费用汇总 样本.sqlite3");
    let cursor = Cursor {
        offset: 4242,
        ..Cursor::default()
    };
    let event = |model: &str, recorded_cost: Option<u128>| UsageEvent {
        key: model.into(),
        source: if recorded_cost.is_some() {
            Source::OpenCode
        } else {
            Source::Claude
        },
        timestamp: 1_798_000_000,
        model: Some(model.into()),
        tokens: Tokens {
            input: Some(1_000),
            output: Some(100),
            cache_read: Some(200),
            cache_write: Some(100),
            cache_write_extended: Some(40),
            ..Tokens::default()
        },
        recorded_cost,
        revision: Some(1),
    };
    let mut store = Store::open(&path)?;
    store.apply_batch(
        "fixture",
        &cursor,
        &[
            event("claude-opus-5-6", None),
            event("kimi-k3.2-flash", None),
            event("minimax-m4-highspeed", Some(1_234_000_000)),
            event("deepseek-v4.1-flash-free", Some(0)),
        ],
    )?;
    let expected = store.report(&Query::default())?.totals;
    // 700 fresh, 100 output, 200 reads, 60 ordinary and 40 extended writes.
    // Opus $0.00546 + Kimi $0.0003732 + recorded $0.001234 + recorded zero.
    assert_eq!(expected.total, Some(4_400));
    assert_eq!(expected.estimated_usd, Some(7_067_200_000));
    assert_eq!(expected.recorded_cost_records, 2);
    assert_eq!(store.refresh_rollups()?, 1);
    assert_eq!(store.report(&Query::default())?.totals, expected);

    let db = Connection::open(&path)?;
    let policy: String = db.query_row("SELECT policy FROM report_policy", [], |r| r.get(0))?;
    assert_eq!(policy, format!("1:{PRICE_TABLE_DATE}"));
    for table in ["report_hourly", "report_overview"] {
        let query = format!(
            "SELECT sum(records),sum(priced),sum(CAST(cost_units AS INTEGER)) FROM {table}"
        );
        let row: (i64, i64, i64) =
            db.query_row(&query, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        assert_eq!(row, (4, 4, 7_067_200_000), "{table}");
    }
    let high: Vec<u8> = db.query_row("SELECT high FROM report_price_ranges", [], |r| r.get(0))?;
    assert_eq!(high, 5_460_000_000u128.to_be_bytes());
    drop(db);
    drop(store);
    let mut reopened = Store::open(&path)?;
    assert_eq!(reopened.cursor("fixture")?.as_ref(), Some(&cursor));
    assert_eq!(reopened.refresh_rollups()?, 0);
    assert_eq!(reopened.report(&Query::default())?.totals, expected);
    Ok(())
}
