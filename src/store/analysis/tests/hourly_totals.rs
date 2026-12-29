use super::*;

#[test]
fn hourly_partitions_match_live_sums_ranks_and_first_last_over_all_filters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("跨周 跨月.sqlite3");
    let mut writer = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let at = chrono::DateTime::parse_from_rfc3339("2027-01-31T12:00:00Z")
        .unwrap()
        .timestamp();
    writer
        .connection
        .execute(
            "WITH RECURSIVE ids(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM ids WHERE i<719)
         INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,
            cache_read_tokens,total_tokens,recorded_cost_units)
         SELECT CASE WHEN i%6=1 THEN 'claude' ELSE 'codex' END,printf('%04d',i),
            ?1+i*200, CASE i%5 WHEN 0 THEN 'codex-auto-review' WHEN 1 THEN NULL ELSE 'gpt-5.4' END,
            ?2,?3+i%29,CASE WHEN i%7<>1 THEN ?3+i%10 END,?2+i%29,
            CASE i%41 WHEN 0 THEN '18446744073709551621' WHEN 1 THEN '0' END FROM ids",
            params![at, encode_count(Some(100)), encode_count(Some(0))],
        )
        .unwrap();
    writer
        .connection
        .execute_batch(
            "INSERT INTO event_attribution
         SELECT source,event_key,printf('s-%02d',event_key%17),
            CASE WHEN event_key%17=0 AND event_key%2=1 THEN ''
                 WHEN event_key%4<>0 THEN printf('d-%02d',event_key%17) END
         FROM usage_events WHERE event_key%19<>0;
         INSERT INTO codex_directory_context VALUES ('s-01','veto');",
        )
        .unwrap();
    let day = read::local_date(&Local, at + 86400).unwrap();
    let mut cases = Vec::new();
    for q in [
        Query::default(),
        Query {
            start: Some(day),
            end: Some(day),
            source: Some("codex".into()),
            ..Default::default()
        },
        Query {
            model: Some(String::new()),
            ..Default::default()
        },
        Query {
            model: Some("codex-auto-review".into()),
            ..Default::default()
        },
        Query {
            source: Some("claude".into()),
            model: Some("gpt-5.4".into()),
            ..Default::default()
        },
    ] {
        for review in [false, true] {
            for (dimension, directory, confirmed_only) in [
                (Dimension::Session, None, false),
                (Dimension::Directory, None, false),
                (Dimension::Directory, None, true),
                (
                    Dimension::Session,
                    Some(Bucket::Known("d-02:codex".into())),
                    false,
                ),
                (Dimension::Session, Some(Bucket::Unknown), false),
            ] {
                for (sort, page) in [
                    (Sort::Tokens, 0),
                    (Sort::Cost, 1),
                    (Sort::Cost, 0),
                    (Sort::Recent, 0),
                    (Sort::Recent, 1),
                ] {
                    let s = Selection {
                        dimension,
                        directory: directory.clone(),
                        confirmed_only,
                        sort,
                        page,
                        ..Default::default()
                    };
                    let reference = load(&reader, &q, &s, review);
                    cases.push((q.clone(), s, review, reference));
                }
            }
        }
    }
    assert!(writer.refresh_rollups().unwrap() > 1);
    reader.release_cache();
    assert!(reader.analysis_cache.borrow().is_none());
    for (q, s, review, reference) in cases {
        same_list(&load(&reader, &q, &s, review), &reference);
    }
    assert!(reader.analysis_cache.borrow().is_some());
    let query = Query::default();
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    let version = read::snapshot_version(&reader.connection, false).unwrap();
    reader.release_cache();
    let mut polls = 0;
    assert!(
        reader
            .analysis(&query, version, &dirs, || {
                polls += 1;
                polls == 2
            })
            .unwrap()
            .is_none()
    );
    assert!(reader.analysis_cache.borrow().is_none());
    let listed = load(&reader, &query, &dirs, false);
    assert!(listed.inferred.records > 0);
    assert_eq!(
        listed.inferred,
        listed.inference_totals[Inference::Session as usize]
    );
    assert_eq!(listed.matched.records, 720);
    let cached = reader
        .analysis(&query, version, &dirs, || false)
        .unwrap()
        .unwrap();
    same_list(&cached, &listed);
}

#[test]
fn late_links_partial_coverage_and_retractions_never_change_usage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("后补 归属.sqlite3");
    let mut writer = Store::open(&path).unwrap();
    writer
        .connection
        .execute_batch(
            "INSERT INTO usage_events(source,event_key,timestamp,total_tokens,recorded_cost_units)
        VALUES ('codex','a',-1,-9223372036854775807,'0'),
               ('codex','b',-2,-9223372036854775806,'18446744073709551617'),
               ('codex','c',-3,-9223372036854775805,NULL);",
        )
        .unwrap();
    writer.refresh_rollups().unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let q = Query::default();
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    let check = |known, direct, inferred| {
        let p = load(&reader, &q, &dirs, false);
        assert_eq!(
            (p.matched.records, p.matched.total, p.matched.estimated_usd),
            (3, Some(6), Some(18446744073709551617))
        );
        assert_eq!(
            (p.identified.records, p.direct.records, p.inferred.records),
            (known, direct, inferred)
        );
    };
    check(0, 0, 0);
    let old = read::snapshot_version(&reader.connection, false).unwrap();
    writer
        .connection
        .execute_batch("INSERT INTO event_attribution VALUES('codex','a','s','d')")
        .unwrap();
    assert!(
        reader
            .analysis(&q, old, &dirs, || false)
            .unwrap()
            .unwrap()
            .stale
    );
    check(1, 1, 0);
    writer
        .connection
        .execute_batch(
            "INSERT INTO event_attribution VALUES('codex','b','s','d'),('codex','c','s',NULL)",
        )
        .unwrap();
    check(3, 2, 1);
    assert_eq!(writer.refresh_rollups().unwrap(), 1);
    check(3, 2, 1);
    writer
        .connection
        .execute_batch("UPDATE event_attribution SET directory_key='second' WHERE event_key='b'")
        .unwrap();
    check(2, 2, 0);
    writer.refresh_rollups().unwrap();
    reader.release_cache();
    check(2, 2, 0);
    writer
        .connection
        .execute_batch("DELETE FROM event_attribution WHERE event_key='b'")
        .unwrap();
    check(2, 1, 1);
    writer.refresh_rollups().unwrap();
    reader.release_cache();
    check(2, 1, 1);
    let list = load(&reader, &q, &dirs, false);
    assert_eq!(
        (list.rows[0].first, list.rows[0].last),
        (Some(-3), Some(-1))
    );
    writer
        .connection
        .execute_batch("UPDATE usage_events SET timestamp=4000,model='revised' WHERE event_key='a'")
        .unwrap();
    check(2, 1, 1);
    writer.refresh_rollups().unwrap();
    reader.release_cache();
    check(2, 1, 1);
    assert_eq!(load(&reader, &q, &dirs, false).rows[0].last, Some(4000));
}

#[test]
fn only_unresolved_hint_hours_need_events_and_review_switches_are_reversible() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("小范围 证据.sqlite3");
    let mut writer = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let q = Query::default();
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    for (i, key) in [
        "direct",
        "covered",
        "unknown",
        "turn",
        "agent",
        "history",
        "agreement",
        "manual",
        "other",
    ]
    .iter()
    .enumerate()
    {
        writer.connection.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![if i==8 {"claude"} else {"codex"},key,[0,30,70,3601,7201,10801,14401,18001,3601][i],
                if i==0 {"base"} else {"extra"},encode_count(Some(i as u64+1)),(i+1).to_string()]
        ).unwrap();
    }
    writer
        .connection
        .execute_batch(
            "INSERT INTO event_attribution VALUES
            ('codex','direct','unique','dir'),('codex','covered','unique',NULL),
            ('codex','unknown','unrelated',NULL),('codex','turn','multi',NULL),
            ('codex','agent','agent',NULL),('codex','agreement','agree',NULL),
            ('codex','manual','review',NULL),('claude','other','unrelated','dir');
         INSERT INTO codex_turn_context VALUES ('unique','one','dir'),('multi','two','dir');
         INSERT INTO codex_directory_context VALUES ('agent','dir'),('parent','dir');
         INSERT INTO codex_inference_events VALUES ('file','covered','unique',2,'one','dir');
         INSERT INTO codex_review VALUES ('review','dir','proof',2,0);",
        )
        .unwrap();
    writer.refresh_rollups().unwrap();
    let check_hours = |selection: &Selection, expected: &[i64]| {
        let scan = Scan {
            query: &q,
            selection,
            version: read::snapshot_version(&reader.connection, false).unwrap(),
            infer: true,
            workspace: false,
        };
        let hourly::Outcome::Complete(raw) = scan
            .hourly(
                &reader.connection,
                &mut Analysis::default(),
                &mut Groups::default(),
                &mut || false,
            )
            .unwrap()
        else {
            panic!("unrelated hints forced an event scan")
        };
        assert!(raw.iter().eq(expected), "{raw:?}");
    };
    check_hours(&dirs, &[]);
    assert_eq!(load(&reader, &q, &dirs, false).inferred.total, Some(2));
    writer.connection.execute_batch(
        "INSERT INTO codex_inference_events VALUES
            ('file','turn','multi',2,'two','dir'),
            ('file','agent','agent',3,'parent','dir');
         INSERT INTO codex_recovery VALUES
            ('history','original','dir',4),('agreement','agree','dir',5),('manual','review','dir',6);
         UPDATE report_version SET generation=generation+1;"
    ).unwrap();
    check_hours(&dirs, &[1, 2, 3, 4]);
    let all = load(&reader, &q, &dirs, false);
    assert_eq!(all.matched.total, Some(45));
    assert_eq!(all.direct.total, Some(10));
    assert_eq!(all.inferred.total, Some(24));
    assert_eq!(all.pending_reviews, 1);
    let excluded = Selection {
        exclude_agents: true,
        ..dirs.clone()
    };
    check_hours(&excluded, &[1, 3]);
    assert_eq!(load(&reader, &q, &excluded, false).inferred.total, Some(12));
    let review = Selection {
        review: true,
        ..Default::default()
    };
    let toggle = |writer: &mut Store| {
        let version = read::snapshot_version(&reader.connection, false).unwrap();
        let item = reader
            .analysis(&q, version, &review, || false)
            .unwrap()
            .unwrap()
            .reviews
            .remove(0);
        assert!(writer.review_directory(version, &item).unwrap());
        assert!(
            reader
                .analysis(&q, version, &dirs, || false)
                .unwrap()
                .unwrap()
                .stale
        );
    };
    toggle(&mut writer);
    check_hours(&dirs, &[1, 2, 3, 4, 5]);
    let confirmed = load(&reader, &q, &dirs, false);
    assert_eq!(
        confirmed.inference_totals.each_ref().map(|t| t.total),
        [Some(2), Some(4), Some(5), Some(6), Some(7), Some(8), None]
    );
    assert_eq!(confirmed.identified.total, Some(42));
    let strict = load(
        &reader,
        &q,
        &Selection {
            confirmed_only: true,
            ..dirs.clone()
        },
        false,
    );
    assert_eq!(strict.identified, confirmed.direct);
    let directory = Bucket::from_key(Some("dir"), "codex");
    let sessions = Selection {
        directory: Some(directory),
        ..Default::default()
    };
    let within = load(&reader, &q, &sessions, false);
    assert_eq!(within.matched.total, Some(33));
    assert_eq!(within.matched.estimated_usd, Some(33));
    for row in within.rows {
        let detail = load(
            &reader,
            &q,
            &Selection {
                session: Some(row.key),
                ..sessions.clone()
            },
            false,
        );
        assert_eq!(detail.matched, row.totals);
    }
    let restricted = Query {
        source: Some("codex".into()),
        model: Some("extra".into()),
        ..Default::default()
    };
    let filtered = load(&reader, &restricted, &dirs, false);
    assert_eq!(filtered.identified.total, Some(32));
    writer
        .connection
        .execute_batch("DELETE FROM report_policy")
        .unwrap();
    same_list(&confirmed, &load(&reader, &q, &dirs, false));
    same_list(&filtered, &load(&reader, &restricted, &dirs, false));
    writer.refresh_rollups().unwrap();
    toggle(&mut writer);
    same_list(&all, &load(&reader, &q, &dirs, false));
    writer
        .connection
        .execute_batch(
            "UPDATE codex_turn_context SET directory_key='' WHERE session_key='multi';
         UPDATE codex_directory_context SET directory_key='' WHERE session_key='parent';
         UPDATE report_version SET generation=generation+1;",
        )
        .unwrap();
    assert_eq!(load(&reader, &q, &dirs, false).inferred.total, Some(15));
}

#[test]
fn only_the_oversized_owner_hour_is_rescanned_for_session_ranking() {
    let mut writer = Store::open(Path::new(":memory:")).unwrap();
    writer.connection.execute_batch(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<2500)
         INSERT INTO usage_events(source,event_key,timestamp,model,recorded_cost_units)
         SELECT 'claude',i,1,'synthetic','5' FROM ids;
         INSERT INTO event_attribution SELECT source,event_key,event_key,NULL FROM usage_events;
         INSERT INTO usage_events(source,event_key,timestamp,model,recorded_cost_units)
         VALUES('claude','before',-1,'synthetic','3'),('claude','after',3600,'synthetic','7');
         INSERT INTO event_attribution VALUES ('claude','before','1234',NULL), ('claude','after','1234',NULL);"
    ).unwrap();
    writer.refresh_rollups().unwrap();
    let reader = ReportReader::from_connection(writer.connection);
    let query = Query {
        source: Some("claude".into()),
        ..Default::default()
    };
    let selection = Selection {
        sort: Sort::Cost,
        ..Default::default()
    };
    let scan = Scan {
        query: &query,
        version: read::snapshot_version(&reader.connection, false).unwrap(),
        selection: &selection,
        infer: false,
        workspace: false,
    };
    assert!(matches!(
        scan.hourly(&reader.connection, &mut Analysis::default(), &mut Groups::default(), &mut || false).unwrap(),
        hourly::Outcome::Complete(hours) if hours == BTreeSet::from([0])
    ));
    let list = load(&reader, &query, &selection, false);
    assert_eq!(
        (
            list.group_count,
            list.matched.records,
            list.matched.estimated_usd
        ),
        (2500, 2502, Some(12510))
    );
    assert_eq!(
        (
            list.rows[0].totals.records,
            list.rows[0].totals.estimated_usd
        ),
        (3, Some(15))
    );
    reader
        .connection
        .execute_batch("DELETE FROM report_policy")
        .unwrap();
    same_list(&list, &load(&reader, &query, &selection, false));
}

#[test]
fn one_dirty_hour_supplies_live_global_evidence_outside_the_requested_dates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("脏小时.db");
    let mut writer = Store::open(&path).unwrap();
    let r = ReportReader::open(&path).unwrap();
    writer.connection.execute_batch("INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units) VALUES
         ('codex','known',0,'3'),('codex','gap',1,'5'),('codex','later',400000,'9');
         INSERT INTO event_attribution VALUES('codex','known','s','dir'),('codex','gap','s',NULL),('codex','later','s','dir')").unwrap();
    writer.refresh_rollups().unwrap();
    let q = Query {
        end: read::local_date(&Local, 1),
        ..Default::default()
    };
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    for (sql, expected) in [
        (
            "UPDATE usage_events SET recorded_cost_units='7' WHERE event_key='gap'",
            1,
        ),
        (
            "UPDATE event_attribution SET directory_key='conflict' WHERE event_key='later'",
            0,
        ),
        ("DELETE FROM usage_events WHERE event_key='later'", 1),
    ] {
        writer.connection.execute_batch(sql).unwrap();
        let scan = Scan {
            query: &q,
            version: read::snapshot_version(&r.connection, false).unwrap(),
            selection: &dirs,
            infer: true,
            workspace: false,
        };
        assert!(matches!(
            scan.hourly(
                &r.connection,
                &mut Analysis::default(),
                &mut Groups::default(),
                &mut || false
            )
            .unwrap(),
            hourly::Outcome::Complete(_)
        ));
        let live = load(&r, &q, &dirs, false);
        assert_eq!(live.inferred.records, expected);
        assert_eq!(live.matched.estimated_usd, Some(10));
        writer.refresh_rollups().unwrap();
        same_list(&live, &load(&r, &q, &dirs, false));
    }
}
