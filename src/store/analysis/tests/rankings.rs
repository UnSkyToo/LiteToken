use super::*;

#[test]
fn recent_ranks_only_matching_usage_in_each_directory_and_session() {
    let reader = reader();
    reader
        .connection
        .execute_batch(
            "INSERT INTO usage_events(source,event_key,timestamp,model,recorded_cost_units) VALUES
         ('codex','a',10,'A','100'),('codex','b',20,'A','20'),
         ('codex','c',30,'A','1'),('codex','d',40,'A',NULL),
         ('codex','e',50,'B','5'),('codex','f',60,'A','2');
         INSERT INTO event_attribution VALUES
         ('codex','a','shared','one'),('codex','b','other','one'),
         ('codex','c','shared','one'),('codex','d','short','one'),
         ('codex','e','other','one'),('codex','f','shared','two');",
        )
        .unwrap();
    let query = Query {
        model: Some("A".into()),
        ..Default::default()
    };
    let recent = Selection {
        sort: Sort::Recent,
        ..Default::default()
    };
    let order = |selection: &Selection| {
        load(&reader, &query, selection, false)
            .rows
            .into_iter()
            .map(|row| (row.key, row.last))
            .collect::<Vec<_>>()
    };
    let at = |name: &str, stamp| (Bucket::Known(format!("{name}:codex")), Some(stamp));
    assert_eq!(
        order(&recent),
        [at("shared", 60), at("short", 40), at("other", 20)]
    );
    assert_eq!(
        order(&Selection {
            dimension: Dimension::Directory,
            ..recent.clone()
        }),
        [at("two", 60), at("one", 40)]
    );
    let within = Selection {
        directory: Some(Bucket::Known("one:codex".into())),
        ..recent
    };
    let by_cost = load(
        &reader,
        &query,
        &Selection {
            sort: Sort::Cost,
            ..within.clone()
        },
        false,
    );
    assert_eq!(by_cost.rows[0].key, Bucket::Known("shared:codex".into()));
    let latest = load(&reader, &query, &within, false);
    assert_eq!(latest.matched, by_cost.matched);
    assert_eq!(latest.matched.records, 4);
    assert_eq!(
        order(&within),
        [at("short", 40), at("shared", 30), at("other", 20)]
    );
}

#[test]
fn review_policy_exact_cost_and_time_ties_across_pages() {
    let reader = reader();
    let db = &reader.connection;
    db.execute(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<10)
         INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,cache_read_tokens)
         SELECT 'codex',printf('%02d',i),0,'codex-auto-review',?1,?1,?2 FROM ids",
        [encode_count(Some(100)), encode_count(Some(0))],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units) VALUES
         ('codex','a',1,'18446744073709551616'),('codex','b',1,'18446744073709551617'),
         ('codex','z',1,NULL);
         UPDATE usage_events SET model='unlisted' WHERE event_key='z';
         INSERT INTO event_attribution(source,event_key,session_key)
         SELECT source,event_key,CASE WHEN model='codex-auto-review' THEN 'review' ELSE event_key END
         FROM usage_events;",
    )
    .unwrap();
    let query = Query::default();
    for review in [false, true] {
        let list = load(
            &reader,
            &query,
            &Selection {
                sort: Sort::Cost,
                ..Selection::default()
            },
            review,
        );
        assert_eq!(
            list.rows[0].totals.estimated_usd,
            Some(18446744073709551617)
        );
        assert_eq!(
            list.rows[1].totals.estimated_usd,
            Some(18446744073709551616)
        );
        let session = &list.rows[2];
        assert_eq!(session.totals.estimated_usd.unwrap() > 0, review);
        assert_eq!(list.rows[3].totals.estimated_usd, Some(0));
        let mut expected: Vec<_> = (1..=10).map(|n| format!("{n:02}")).collect();
        for page in [0, 1] {
            let selection = Selection {
                session: Some(session.key.clone()),
                page,
                ..Selection::default()
            };
            let details = load(&reader, &query, &selection, review);
            assert_eq!(details.has_next, page == 0);
            assert_eq!(details.matched, session.totals);
            assert_eq!(details.events.len(), if page == 0 { 7 } else { 3 });
            for event in details.events {
                assert_eq!(event.cursor.event_key, expected.pop().unwrap());
                assert_eq!(event.price.amount > 0, review);
                assert_eq!(event.cursor.version.review_luna, review);
            }
        }
    }
}

#[test]
fn deep_pages_have_stable_ranks_and_cancelled_scans_discard_partial_totals() {
    let reader = reader();
    let db = &reader.connection;
    db.execute(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
         INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units)
         SELECT 'codex',printf('%05d',i),0,CAST(i AS TEXT) FROM ids",
        [MAX_PREFIX as i64 + 8],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO event_attribution(source,event_key,session_key)
         SELECT source,event_key,event_key FROM usage_events;",
    )
    .unwrap();
    let query = Query::default();
    let version = read::snapshot_version(db, false).unwrap();
    let mut selection = Selection {
        sort: Sort::Cost,
        ..Selection::default()
    };
    let mut polls = 0;
    assert!(
        reader
            .analysis(&query, version, &selection, || {
                polls += 1;
                polls == 6
            })
            .unwrap()
            .is_none()
    );
    for page in [
        0,
        MAX_PREFIX / PAGE_SIZE - 1,
        MAX_PREFIX / PAGE_SIZE,
        (MAX_PREFIX + 7) / PAGE_SIZE,
        usize::MAX,
    ] {
        selection.page = page;
        let list = load(&reader, &query, &selection, false);
        assert_eq!(list.page, page);
        assert_eq!(list.group_count, MAX_PREFIX + 8);
        let remaining = list
            .group_count
            .saturating_sub(page.saturating_mul(PAGE_SIZE));
        assert_eq!(list.has_next, remaining > PAGE_SIZE);
        assert_eq!(list.rows.len(), remaining.min(PAGE_SIZE));
        for (index, row) in list.rows.iter().enumerate() {
            assert_eq!(row.totals.estimated_usd, Some((remaining - index) as u128));
        }
    }
    // All groups last reported at the same second. The selector breaks
    // ties, independent of the previous (opposite) order by cost.
    selection.sort = Sort::Recent;
    for page in [0, 1, MAX_PREFIX / PAGE_SIZE] {
        selection.page = page;
        let list = load(&reader, &query, &selection, false);
        assert_eq!(list.rows.len(), PAGE_SIZE);
        for (index, row) in list.rows.iter().enumerate() {
            let id = page * PAGE_SIZE + index + 1;
            assert_eq!(row.key, Bucket::Known(format!("{id:05}:codex")));
        }
    }
}

#[test]
fn attribution_commit_during_scan_is_visible_only_to_a_new_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("提交 快照.sqlite3");
    let writer = Store::open(&path).unwrap();
    writer
        .connection
        .execute_batch(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<400)
         INSERT INTO usage_events(source,event_key,timestamp)
         SELECT 'codex',i,0 FROM ids;",
        )
        .unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let query = Query::default();
    let selection = Selection::default();
    let version = read::snapshot_version(&reader.connection, false).unwrap();
    let mut polls = 0;
    let result = reader
        .analysis(&query, version, &selection, || {
            polls += 1;
            if polls == 3 {
                writer
                    .connection
                    .execute_batch(
                        "INSERT INTO event_attribution(source,event_key,session_key)
                 SELECT source,event_key,'added' FROM usage_events;",
                    )
                    .unwrap();
            }
            false
        })
        .unwrap()
        .unwrap();
    assert_eq!(result.matched.records, 400);
    assert_eq!(result.identified.records, 0);
    assert_eq!(result.rows[0].key, Bucket::Unknown);
    assert!(
        reader
            .analysis(&query, version, &selection, || false)
            .unwrap()
            .unwrap()
            .stale
    );
    assert_eq!(
        load(&reader, &query, &selection, false).identified.records,
        400
    );
}

#[test]
fn ordered_session_scan_aligns_split_prices_late_links_and_dirty_hours() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("交错 归属.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let query = Query::default();
    let selection = Selection::default();
    let db = &store.connection;
    // The same owner has both sampled and unsampled rows, two review
    // policies and an explicit zero. Several part-0 rows share an hour.
    db.execute_batch(
        "INSERT INTO usage_events(source,event_key,timestamp,model,recorded_cost_units)
        VALUES ('codex','a',0,'codex-auto-review',NULL),
               ('codex','b',1,'codex-auto-review',NULL),
               ('codex','c',2,'codex-auto-review','0'),
               ('claude','d',3,'same','100'),
               ('codex','e',4,'same','200'),
               ('codex','f',5,'other','300'),
               ('codex','g',3601,'same','400'),
               ('codex','h',7201,'same','500'),
               ('codex','i',7202,'same','600');
        INSERT INTO event_attribution SELECT source,event_key,'one',NULL FROM usage_events
            WHERE event_key IN ('a','b','c','g','h');",
    )
    .unwrap();
    db.execute("UPDATE usage_events SET input_tokens=?1,output_tokens=?2,cache_read_tokens=?2 WHERE event_key='a'",params![encode_count(Some(10)),encode_count(Some(0))]).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 3);
    let db = &store.connection;
    db.execute_batch(
        "INSERT INTO event_attribution VALUES ('claude','d','one',NULL),
                   ('codex','e','two',NULL), ('codex','f','',NULL);
        UPDATE usage_events SET recorded_cost_units='950' WHERE event_key='g';",
    )
    .unwrap();
    let scan = Scan {
        query: &query,
        selection: &selection,
        version: read::snapshot_version(db, false).unwrap(),
        infer: false,
        workspace: false,
    };
    let mut partial = Analysis::default();
    let result = scan
        .hourly(db, &mut partial, &mut Groups::default(), &mut || false)
        .unwrap();
    assert!(matches!(result, hourly::Outcome::Complete(hours) if hours == BTreeSet::from([1])));
    let cases = [false, true].map(|review| {
        let page = load(&reader, &query, &selection, review);
        assert_eq!(page.group_count, 5);
        assert_eq!(page.matched.records, 9);
        assert_eq!(page.identified.records, 7);
        let one = page
            .rows
            .iter()
            .find(|r| r.key == Bucket::Known("one:codex".into()))
            .unwrap();
        assert_eq!(
            (one.first, one.last, one.totals.records),
            (Some(0), Some(7201), 5)
        );
        assert_eq!(one.totals.cache_sample.input, 10);
        assert_eq!(
            one.totals.estimated_usd,
            Some(if review { 2_001_450 } else { 1450 })
        );
        assert_eq!(one.totals.unestimated_records, u64::from(review));
        page
    });
    // Losing an owner after earlier rows were counted must restart from
    // events, without publishing a partial list or double-counting the prefix.
    db.execute_batch("DELETE FROM report_owners WHERE hour=2 AND part>0")
        .unwrap();
    assert!(matches!(
        scan.hourly(
            db,
            &mut Analysis::default(),
            &mut Groups::default(),
            &mut || false
        )
        .unwrap(),
        hourly::Outcome::Events
    ));
    for (review, expected) in [false, true].into_iter().zip(&cases) {
        same_list(&load(&reader, &query, &selection, review), expected);
    }
    db.execute_batch("DELETE FROM report_policy").unwrap();
    for (review, expected) in [false, true].into_iter().zip(&cases) {
        same_list(&load(&reader, &query, &selection, review), expected);
    }
}

#[test]
fn cancelling_an_ordered_session_scan_releases_both_cursors() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store.connection.execute_batch("WITH RECURSIVE ids(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM ids WHERE i<511)
        INSERT INTO usage_events(source,event_key,timestamp,model,recorded_cost_units)
        SELECT 'codex',printf('%d',i),i*60,'model','1' FROM ids;
        INSERT INTO event_attribution SELECT source,event_key,printf('%05d',event_key%80),NULL FROM usage_events;").unwrap();
    store.refresh_rollups().unwrap();
    let r = ReportReader::from_connection(store.connection);
    let version = read::snapshot_version(&r.connection, false).unwrap();
    let query = Query::default();
    let selection = Selection::default();
    let mut polls = 0;
    assert!(
        r.analysis(&query, version, &selection, || {
            polls += 1;
            polls == 4
        })
        .unwrap()
        .is_none()
    );
    assert!(r.connection.is_autocommit());
    assert!(r.analysis_cache.borrow().is_none() && r.analysis_spill.borrow().is_none());
    let page = load(&r, &query, &selection, false);
    assert_eq!(
        (
            page.group_count,
            page.matched.records,
            page.matched.estimated_usd
        ),
        (80, 512, Some(512))
    );
}
