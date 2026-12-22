use litetoken::domain::{Cursor, Query, Source, Tokens, UsageEvent};
use litetoken::pricing::PRICE_TABLE_DATE;
use litetoken::store::Store;
use rusqlite::Connection;

#[test]
fn price_changes_rebuild_all_cost_summaries() -> rusqlite::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("价格升级 样本.sqlite3");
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
    store.refresh_rollups()?;
    drop(store);

    let db = Connection::open(&path)?;
    let schema: u32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let (policy_version, tables): (_, &[&str]) = match schema {
        15 => (4, &["report_hourly"]),
        16 => (5, &["report_hourly", "report_overview"]),
        _ => panic!("check pricing policy for schema {schema}"),
    };
    for previous in 15..=schema {
        for table in tables {
            db.execute(&format!("UPDATE {table} SET cost_units='1'"), [])?;
        }
        if previous < schema {
            // Format 15 can already have the new price table, but no overview.
            db.execute_batch(
                "PRAGMA user_version=15; DROP TABLE report_overview;
                 UPDATE report_policy SET policy='4:' || substr(policy,3);",
            )?;
        } else {
            // A rate update alone must invalidate every summary on this schema.
            db.execute(
                "UPDATE report_policy SET policy=?1",
                [format!("{policy_version}:2026-12-12")],
            )?;
        }
        db.execute_batch(
            "UPDATE report_price_ranges SET low=x'', high=x'', luna_low=x'', luna_high=x'';",
        )?;
        let mut store = Store::open(&path)?;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))?,
            schema
        );
        assert_eq!(store.report(&Query::default())?.totals, expected);
        assert_eq!(store.refresh_rollups()?, 1);
        let policy: String = db.query_row("SELECT policy FROM report_policy", [], |r| r.get(0))?;
        assert_eq!(policy, format!("{policy_version}:{PRICE_TABLE_DATE}"));
        for table in tables {
            let query = format!(
                "SELECT sum(records),sum(priced),sum(CAST(cost_units AS INTEGER)) FROM {table}"
            );
            let row: (i64, i64, i64) =
                db.query_row(&query, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            assert_eq!(row, (4, 4, 7_067_200_000), "{table}");
        }
        let high: Vec<u8> =
            db.query_row("SELECT high FROM report_price_ranges", [], |r| r.get(0))?;
        assert_eq!(high, 5_460_000_000u128.to_be_bytes());
        assert_eq!(store.cursor("fixture")?.as_ref(), Some(&cursor));
        drop(store);
        let mut reopened = Store::open(&path)?;
        assert_eq!(reopened.refresh_rollups()?, 0);
        assert_eq!(reopened.report(&Query::default())?.totals, expected);
    }
    Ok(())
}
