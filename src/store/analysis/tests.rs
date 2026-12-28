use super::*;
use crate::store::{Store, encode_count};
use rusqlite::params;
use std::path::Path;

fn reader() -> ReportReader {
    let store = Store::open(Path::new(":memory:")).unwrap();
    ReportReader::from_connection(store.connection)
}

fn load(reader: &ReportReader, query: &Query, selection: &Selection, review: bool) -> Analysis {
    let version = read::snapshot_version(&reader.connection, review).unwrap();
    let result = reader
        .analysis(query, version, selection, || false)
        .unwrap()
        .unwrap();
    assert!(!result.stale);
    if selection.directory.is_none() && selection.session.is_none() {
        assert_eq!(result.matched, reader.report(query, review).unwrap().totals);
    }
    result
}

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

fn same_list(left: &Analysis, right: &Analysis) {
    assert_eq!(left.rows, right.rows);
    assert_eq!(left.matched, right.matched);
    assert_eq!(left.identified, right.identified);
    assert_eq!(left.direct, right.direct);
    assert_eq!(left.inferred, right.inferred);
    assert_eq!(left.inference_totals, right.inference_totals);
    assert_eq!(left.pending_reviews, right.pending_reviews);
    assert_eq!(left.group_count, right.group_count);
    assert_eq!((left.page, left.has_next), (right.page, right.has_next));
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
