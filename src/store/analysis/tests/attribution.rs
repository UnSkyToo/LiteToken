use super::*;

#[test]
fn single_directory_inference_is_global_reversible_and_uses_the_same_drilldown() {
    let reader = reader();
    let db = &reader.connection;
    let add = |id: &str, at: i64, model: &str, tokens: u64, directory: Option<&str>| {
        db.execute("INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
                    VALUES ('codex',?1,?2,?3,?4,?5)",params![id,at,model,encode_count(Some(tokens)),tokens.to_string()]).unwrap();
        db.execute(
            "INSERT INTO event_attribution VALUES('codex',?1,'s',?2)",
            params![id, directory],
        )
        .unwrap();
    };
    add("confirmed", 1, "A", 10, Some("first"));
    for i in 1..=8 {
        add(&format!("unknown-{i}"), i + 1, "A", 5, None);
    }
    let query = Query {
        model: Some("A".into()),
        end: read::local_date(&Local, 1),
        ..Default::default()
    };
    let dirs = Selection {
        dimension: Dimension::Directory,
        sort: Sort::Cost,
        ..Default::default()
    };
    let initial = load(&reader, &query, &dirs, false);
    assert_eq!(initial.group_count, 1);
    assert_eq!(initial.direct.total, Some(10));
    assert_eq!(initial.inferred.total, Some(40));
    assert_eq!(initial.inferred.estimated_usd, Some(40));
    assert_eq!(initial.identified, initial.matched);
    assert_eq!(initial.rows[0].inferred_records, 8);
    let directory = Some(initial.rows[0].key.clone());
    let sessions = load(
        &reader,
        &query,
        &Selection {
            directory: directory.clone(),
            ..Default::default()
        },
        false,
    );
    assert_eq!(sessions.inferred, initial.inferred);
    assert_eq!(sessions.rows[0].totals, initial.matched);
    let details = Selection {
        directory: directory.clone(),
        session: Some(sessions.rows[0].key.clone()),
        ..Default::default()
    };
    let first = load(&reader, &query, &details, false);
    assert_eq!(first.inferred_events.len(), PAGE_SIZE);
    let second = load(
        &reader,
        &query,
        &Selection {
            page: 1,
            ..details.clone()
        },
        false,
    );
    assert_eq!(
        second.inferred_events,
        BTreeMap::from([(0, Inference::Session)])
    );
    assert_eq!(second.events[1].cursor.event_key, "confirmed");
    assert_eq!(second.inferred, initial.inferred);
    let strict = load(
        &reader,
        &query,
        &Selection {
            confirmed_only: true,
            ..dirs.clone()
        },
        false,
    );
    assert_eq!(strict.matched, initial.matched);
    assert_eq!(strict.identified, initial.direct);
    assert_eq!(strict.inferred.records, 0);
    let unknown = Selection {
        directory: Some(Bucket::Unknown),
        ..Default::default()
    };
    assert_eq!(load(&reader, &query, &unknown, false).matched.records, 0);
    assert_eq!(
        load(
            &reader,
            &query,
            &Selection {
                confirmed_only: true,
                ..unknown.clone()
            },
            false
        )
        .matched
        .total,
        Some(40)
    );
    let version = read::snapshot_version(db, false).unwrap();
    // Changing model *and* date must still revoke every older inference.
    add("next day", 86401, "B", 77, Some("second"));
    assert!(
        reader
            .analysis(&query, version, &dirs, || false)
            .unwrap()
            .unwrap()
            .stale
    );
    let after = load(&reader, &query, &dirs, false);
    assert_eq!(after.matched, initial.matched);
    assert_eq!(after.identified, initial.direct);
    assert_eq!(after.inferred.records, 0);
    assert_eq!(load(&reader, &query, &details, false).matched.records, 1);
    assert_eq!(
        load(&reader, &query, &unknown, false).matched.total,
        Some(40)
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM event_attribution WHERE directory_key IS NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        8
    );
}

#[test]
fn inference_needs_confirmed_event_evidence_and_never_crosses_tools_or_conflicts() {
    let reader = reader();
    reader
        .connection
        .execute_batch(
            "INSERT INTO event_attribution VALUES
         ('codex','a','same','a'),('codex','b','same',NULL),('claude','c','same','b'),
         ('claude','d','same',NULL),('codex','e','conflict','c'),('codex','f','conflict',''),
         ('codex','g','conflict',NULL),('codex','h','context',NULL),('codex','i','',NULL),
         ('codex','j',NULL,NULL),('codex','k','none',NULL),('codex','l','same','a');
         INSERT INTO usage_events(source,event_key,timestamp,total_tokens)
            SELECT source,event_key,1,-9223372036854775807 FROM event_attribution;
         INSERT INTO codex_directory_context VALUES ('context','z');",
        )
        .unwrap();
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    let all = load(&reader, &Query::default(), &dirs, false);
    assert_eq!(
        (
            all.matched.records,
            all.direct.records,
            all.inferred.records
        ),
        (12, 4, 1)
    );
    assert_eq!(
        all.rows
            .iter()
            .find(|r| r.key == Bucket::Conflict)
            .unwrap()
            .totals
            .records,
        1
    );
    assert_eq!(
        all.rows
            .iter()
            .find(|r| r.key == Bucket::Unknown)
            .unwrap()
            .totals
            .records,
        6
    );
    let scoped = load(
        &reader,
        &Query {
            source: Some("claude".into()),
            ..Default::default()
        },
        &dirs,
        false,
    );
    assert_eq!((scoped.matched.records, scoped.inferred.records), (2, 0));
    let session = load(&reader, &Query::default(), &Selection::default(), false);
    assert_eq!(session.inferred.records, 0);
    assert_eq!(session.matched, all.matched);
}

#[test]
fn directory_coverage_and_split_session_reconcile_to_global_totals() {
    let reader = reader();
    let db = &reader.connection;
    for (key, ts, model, count, cost) in [
        ("a", 1, "A", 500, Some("1")),
        ("b", 2, "B", 250, Some("8")),
        ("c", 86401, "B", 100, None),
        ("d", 86402, "B", 100, Some("0")),
    ] {
        db.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
             VALUES ('codex',?1,?2,?3,?4,?5)",
            params![key, ts, model, encode_count(Some(count)), cost],
        ).unwrap();
    }
    db.execute_batch(
        "INSERT INTO event_attribution VALUES
         ('codex','a','common','dir-a'), ('codex','b','common','dir-b'),
         ('codex','c','common','dir-a'), ('codex','d','',NULL);",
    )
    .unwrap();
    let query = Query::default();
    let directories = Selection {
        dimension: Dimension::Directory,
        ..Selection::default()
    };
    let result = load(&reader, &query, &directories, false);
    assert_eq!(result.matched.total, Some(950));
    assert_eq!(result.identified.total, Some(850));
    assert_eq!(result.matched.estimated_usd, Some(9));
    assert_eq!(result.matched.records, 4);
    assert_eq!(
        result
            .rows
            .iter()
            .map(|r| r.totals.total.unwrap())
            .collect::<Vec<_>>(),
        [600, 250, 100]
    );
    assert_eq!(result.rows[2].key, Bucket::Unknown);
    assert!(
        result
            .rows
            .iter()
            .all(|row| row.source.as_deref() == Some("codex"))
    );
    let cost = load(
        &reader,
        &query,
        &Selection {
            sort: Sort::Cost,
            ..directories
        },
        false,
    );
    assert_eq!(cost.rows[0].key, result.rows[1].key);
    assert_eq!(cost.rows[1].key, result.rows[0].key);
    let sessions = load(&reader, &query, &Selection::default(), false);
    assert_eq!(sessions.group_count, 2);
    let common = &sessions.rows[0];
    assert_eq!(common.totals.total, Some(850));
    assert_eq!((common.first, common.last), (Some(1), Some(86401)));
    assert_eq!(sessions.rows[1].key, Bucket::Conflict);
    for dir in &result.rows {
        let filter = Selection {
            directory: Some(dir.key.clone()),
            ..Selection::default()
        };
        let subset = load(&reader, &query, &filter, false);
        assert_eq!(subset.matched, dir.totals);
        assert_eq!(subset.group_count, 1);
        let details = load(
            &reader,
            &query,
            &Selection {
                session: Some(subset.rows[0].key.clone()),
                ..filter
            },
            false,
        );
        assert_eq!(details.matched, dir.totals);
        assert_eq!(details.group_count as u64, dir.totals.records);
        if dir == &result.rows[0] {
            assert_eq!(details.events[0].cursor.event_key, "c");
            assert_eq!(details.events[1].cursor.event_key, "a");
        }
    }
}

#[test]
fn selectors_distinguish_tools_and_conflict_from_missing_even_with_matching_keys() {
    let reader = reader();
    reader
        .connection
        .execute_batch(
            "INSERT INTO usage_events(source,event_key,timestamp) VALUES
         ('codex','x',1), ('claude','x',1), ('codex','y',2), ('claude','z',3), ('agy','a',4);
         INSERT INTO event_attribution VALUES
         ('codex','x','same','same'), ('claude','x','same','same'),
         ('codex','y','',''), ('claude','z','','');",
        )
        .unwrap();
    let query = Query::default();
    for dimension in [Dimension::Session, Dimension::Directory] {
        let selection = Selection {
            dimension,
            ..Selection::default()
        };
        let list = load(&reader, &query, &selection, false);
        assert_eq!(list.identified.records, 2);
        assert_eq!(list.group_count, 4);
        assert_eq!(list.rows[3].key, Bucket::Conflict);
        assert_eq!(list.rows[3].source, None);
        assert_eq!(list.rows[3].totals.records, 2);
        assert_eq!(list.rows[2].key, Bucket::Unknown);
        assert_eq!(list.rows[2].source.as_deref(), Some("agy"));
        let single = load(
            &reader,
            &Query {
                source: Some("claude".into()),
                ..Query::default()
            },
            &selection,
            false,
        );
        assert_eq!(single.group_count, 2);
        assert!(
            single
                .rows
                .iter()
                .all(|row| row.source.as_deref() == Some("claude"))
        );
        for row in list.rows {
            let mut filter = Selection::default();
            match dimension {
                Dimension::Session => filter.session = Some(row.key),
                Dimension::Directory => filter.directory = Some(row.key),
            }
            let subset = load(&reader, &query, &filter, false);
            assert_eq!(subset.matched, row.totals);
            if let Some(source) = row.source {
                if dimension == Dimension::Session {
                    assert_eq!(subset.events[0].cursor.source, source);
                } else {
                    assert_eq!(subset.rows[0].source.as_ref(), Some(&source));
                }
            }
        }
    }
}

#[test]
fn directory_check_requires_an_exact_tool_scoped_fingerprint() {
    let path = r"C:\中文 示例\api";
    let key = fingerprint(Source::Codex, "directory", path);
    let directory = Bucket::from_key(Some(&key), "codex");
    assert!(directory.matches_directory(path));
    assert!(!directory.matches_directory(r"D:\另一个\api"));
    assert!(!directory.matches_directory("C:/中文 示例/api"));
    for bucket in [
        Bucket::from_key(Some(&key), "claude"),
        Bucket::from_key(Some(&fingerprint(Source::Codex, "session", path)), "codex"),
        Bucket::Unknown,
        Bucket::Conflict,
    ] {
        assert!(!bucket.matches_directory(path));
    }
}

#[test]
fn workspaces_never_multiply_usage_and_are_reversible_after_hourly_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("用量 核验.db");
    let mut store = Store::open(&db).unwrap();
    let reader = ReportReader::open(&db).unwrap();
    let add = |source: &str, event: &str, session: &str, dir: Option<&str>, n: u64| {
        store.connection.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,total_tokens,recorded_cost_units)
             VALUES(?1,?2,?3,?4,?5)",params![source,event,1_780_000_000+n as i64*3600,encode_count(Some(n)),n.to_string()]
        ).unwrap();
        store
            .connection
            .execute(
                "INSERT INTO event_attribution VALUES(?1,?2,?3,?4)",
                params![source, event, session, dir],
            )
            .unwrap();
    };
    add("gemini", "g", "same", None, 10);
    add("agy", "a", "same", None, 20);
    add("codex", "c", "codex", Some("c-dir"), 30);
    add("codex", "d", "codex", None, 40);
    store.connection.execute_batch(
        "INSERT INTO gemini_heads VALUES('f1','f1'),('f2','f2');
         INSERT INTO gemini_attribution VALUES ('f1','g','same','g-dir'),('f2','g','same','g-dir');"
    ).unwrap();
    let update = |store: &mut Store| {
        store
            .refresh_antigravity_workspaces(BTreeMap::from([
                ("same".to_owned(), "a-dir".to_owned()),
                ("unrelated".to_owned(), "ignored".to_owned()),
            ]))
            .unwrap()
    };
    update(&mut store);
    let q = Query::default();
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    let base = load(&reader, &q, &dirs, false);
    assert_eq!(
        (base.matched.total, base.matched.estimated_usd),
        (Some(100), Some(100))
    );
    assert_eq!(
        base.inference_totals[Inference::Workspace as usize].total,
        Some(30)
    );
    assert_eq!(
        base.inference_totals[Inference::Session as usize].total,
        Some(40)
    );
    assert_eq!(base.direct.total, Some(30));
    assert_eq!(base.group_count, 3);
    let before = read::snapshot_version(&reader.connection, false).unwrap();
    update(&mut store);
    assert_eq!(
        before,
        read::snapshot_version(&reader.connection, false).unwrap()
    );
    store.refresh_rollups().unwrap();
    reader.release_cache();
    same_list(&base, &load(&reader, &q, &dirs, false));
    for (source, key, n) in [("gemini", "g-dir", 10), ("agy", "a-dir", 20)] {
        let query = Query {
            source: Some(source.into()),
            ..Default::default()
        };
        let scoped = load(&reader, &query, &dirs, false);
        let directory = Bucket::Known(format!("{key}:{source}"));
        assert_eq!(scoped.rows[0].key, directory);
        assert_eq!(scoped.inferred.total, Some(n));
        let s = Selection {
            directory: Some(directory),
            ..Default::default()
        };
        let group = load(&reader, &q, &s, false);
        assert_eq!(group.group_count, 1);
        let d = Selection {
            session: Some(group.rows[0].key.clone()),
            ..s
        };
        let page = load(&reader, &q, &d, false);
        assert_eq!(page.inferred_events.get(&0), Some(&Inference::Workspace));
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.matched.total, Some(n));
        let strict = load(
            &reader,
            &q,
            &Selection {
                confirmed_only: true,
                ..d
            },
            false,
        );
        assert_eq!(strict.matched.records, 0);
    }
    let direct = load(
        &reader,
        &q,
        &Selection {
            confirmed_only: true,
            ..dirs.clone()
        },
        false,
    );
    assert_eq!(direct.matched, base.matched);
    assert_eq!(direct.identified.total, Some(30));
    store
        .connection
        .execute(
            "UPDATE gemini_attribution SET directory_key='other' WHERE file_key='f2'",
            [],
        )
        .unwrap();
    assert!(
        reader
            .analysis(&q, before, &dirs, || false)
            .unwrap()
            .unwrap()
            .stale
    );
    assert_eq!(load(&reader, &q, &dirs, false).identified.total, Some(90));
    store
        .refresh_antigravity_workspaces(BTreeMap::new())
        .unwrap();
    let removed = load(&reader, &q, &dirs, false);
    assert_eq!(removed.identified.total, Some(70));
    assert_eq!(removed.matched, base.matched);
}
