use super::*;

#[track_caller]
fn release_and_check_cache(reader: &ReportReader) {
    reader.release_cache();
    assert!(
        !reader
            .connection
            .prepare("SELECT 1 FROM sqlite_temp_schema WHERE name GLOB 'list_*'")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn excessive_cardinality_restarts_in_order_and_retains_no_partial_cache() {
    let reader = reader();
    let count = (MAX_GROUPS + 9) as i64;
    reader
        .connection
        .execute(
            "WITH RECURSIVE ids(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
         INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units)
         SELECT 'claude',printf('%05d',i),0,CAST(i AS TEXT) FROM ids",
            [count],
        )
        .unwrap();
    reader.connection.execute_batch(
        "INSERT INTO event_attribution SELECT source,event_key,event_key,NULL FROM usage_events"
    ).unwrap();
    let s = Selection {
        page: MAX_PREFIX / PAGE_SIZE,
        sort: Sort::Cost,
        ..Default::default()
    };
    let page = load(&reader, &Query::default(), &s, false);
    assert_eq!(page.matched.records, count as u64);
    assert_eq!(
        page.matched.estimated_usd,
        Some((count * (count + 1) / 2) as u128)
    );
    assert_eq!(
        page.rows[0].totals.estimated_usd,
        Some(count as u128 - MAX_PREFIX as u128)
    );
    assert!(reader.analysis_cache.borrow().is_none());
}

#[test]
fn spilled_pages_reuse_exact_ranks_and_drop_cancelled_or_revised_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("临时 分页.db");
    let writer = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let db = &writer.connection;
    db.execute("WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
        INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
        SELECT 'codex',printf('%05d',i),i,'unlisted',CASE WHEN i%7<>0 THEN i%3 END,
          CASE WHEN i%2=1 THEN '340282366920938463463374607431768211455' WHEN i%4=0 THEN '0' END FROM ids",
        [(MAX_GROUPS+1) as i64]).unwrap();
    db.execute_batch("INSERT INTO event_attribution SELECT source,event_key,event_key,NULL FROM usage_events;
        INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units) VALUES('codex','overflow',15000,'0');
        INSERT INTO event_attribution VALUES('codex','overflow','12289',NULL);").unwrap();
    let q = Query::default();
    let version = read::snapshot_version(db, false).unwrap();
    let sel = Selection {
        sort: Sort::Cost,
        ..Default::default()
    };
    let mut polls = 0;
    assert!(
        reader
            .analysis(&q, version, &sel, || {
                polls += 1;
                polls > 102
            })
            .unwrap()
            .is_none()
    );
    assert!(reader.analysis_spill.borrow().is_none());
    assert!(reader.connection.is_autocommit());
    let top = load(&reader, &q, &sel, false);
    assert_eq!(top.group_count, MAX_GROUPS + 1);
    assert_eq!(top.rows[0].key, Bucket::Known("00001:codex".into()));
    assert_eq!(top.rows[0].totals.estimated_usd, Some(u128::MAX));
    assert!(reader.analysis_spill.borrow().is_some());
    for (page, key) in [
        (1, "00015"),
        (877, "12279"),
        (1024, "02048"),
        (1755, "12282"),
    ] {
        let mut polls = 0;
        let data = reader
            .analysis(
                &q,
                version,
                &Selection {
                    page,
                    ..sel.clone()
                },
                || {
                    polls += 1;
                    polls > 4
                },
            )
            .unwrap()
            .expect("ranking reused");
        assert_eq!(data.rows[0].key, Bucket::Known(format!("{key}:codex")));
        assert_eq!(data.matched, top.matched);
    }
    let split = load(
        &reader,
        &q,
        &Selection {
            page: 877,
            ..sel.clone()
        },
        false,
    );
    assert_eq!(split.rows[5].totals.records, 2);
    assert_eq!(split.rows[6].totals.estimated_usd, Some(0));
    let recent = Selection {
        sort: Sort::Recent,
        ..Default::default()
    };
    let latest = load(&reader, &q, &recent, false);
    assert_eq!(latest.matched, top.matched);
    assert_eq!(latest.rows[0].key, Bucket::Known("12289:codex".into()));
    assert_eq!(latest.rows[0].last, Some(15000));
    assert_eq!(latest.rows[1].last, Some(12288));
    let next = load(&reader, &q, &Selection { page: 1, ..recent }, false);
    assert_eq!(next.rows[0].last, Some(12282));
    let tokens = load(&reader, &q, &Selection::default(), false);
    assert_eq!(tokens.rows[0].key, Bucket::Known("00002:codex".into()));
    assert_eq!(tokens.matched, top.matched);
    db.execute("DELETE FROM usage_events WHERE event_key='00001'", [])
        .unwrap();
    assert!(
        reader
            .analysis(&q, version, &sel, || false)
            .unwrap()
            .unwrap()
            .stale
    );
    assert_eq!(load(&reader, &q, &sel, false).group_count, MAX_GROUPS);
    release_and_check_cache(&reader);
}

#[test]
fn switch_sort_cancel_then_retry_spill() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized.db");
    let writer = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let db = &writer.connection;
    db.execute_batch(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<13000)
        INSERT INTO usage_events(source,event_key,timestamp,total_tokens,recorded_cost_units)
        SELECT 'codex',printf('%05d',i),i,i,'30' FROM seq;
        INSERT INTO event_attribution SELECT source,event_key,event_key,NULL FROM usage_events;",
    )
    .unwrap();
    let q = Query::default();
    let version = read::snapshot_version(db, false).unwrap();
    let by_cost = Selection {
        sort: Sort::Cost,
        ..Selection::default()
    };
    let tokens = Selection::default();
    let first = reader
        .analysis(&q, version, &tokens, || false)
        .unwrap()
        .unwrap();
    assert_eq!(first.group_count, 13000);
    let mut n = 0;
    let cancelled = reader
        .analysis(&q, version, &by_cost, || {
            n += 1;
            n >= 6
        })
        .unwrap();
    assert!(cancelled.is_none());
    let retry = reader
        .analysis(&q, version, &by_cost, || false)
        .unwrap()
        .unwrap();
    assert_eq!(retry.matched, first.matched);
    assert_eq!(retry.group_count, first.group_count);
    // Exercise SQLite interruption while streaming rows from the private
    // rank rather than interrupting only between statements.
    let handle = reader.interrupt_handle();
    n = 0;
    let interrupted = reader
        .analysis(&q, version, &tokens, || {
            n += 1;
            if n == 3 {
                handle.interrupt();
            }
            false
        })
        .unwrap_err();
    assert_eq!(
        interrupted.sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    assert!(reader.connection.is_autocommit());
    let resumed = reader
        .analysis(&q, version, &tokens, || false)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.rows, first.rows);
    reader.connection.execute_batch("CREATE TEMP TRIGGER rank_fault BEFORE INSERT ON list_rank BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;").unwrap();
    assert!(reader.analysis(&q, version, &by_cost, || false).is_err());
    assert!(reader.connection.is_autocommit());
    reader
        .connection
        .execute_batch("DROP TRIGGER IF EXISTS temp.rank_fault")
        .unwrap();
    assert_eq!(
        reader
            .analysis(&q, version, &by_cost, || false)
            .unwrap()
            .unwrap()
            .rows,
        retry.rows
    );
    // Cancellation on a cache miss also rolls back DROP TABLE. The next
    // attempt must start from a consistent descriptor and table set.
    let filtered = Query {
        source: Some("codex".into()),
        ..Default::default()
    };
    n = 0;
    assert!(
        reader
            .analysis(&filtered, version, &by_cost, || {
                n += 1;
                n >= 6
            })
            .unwrap()
            .is_none()
    );
    let page = reader
        .analysis(&filtered, version, &by_cost, || false)
        .unwrap()
        .unwrap();
    assert_eq!(page.rows, retry.rows);
    n = 0;
    assert!(
        reader
            .analysis(&q, version, &tokens, || {
                n += 1;
                n >= 6
            })
            .unwrap()
            .is_none()
    );
    release_and_check_cache(&reader);
}
