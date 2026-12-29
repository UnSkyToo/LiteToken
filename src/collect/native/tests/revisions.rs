use super::*;
use std::fs;

#[test]
fn antigravity_late_switch_cannot_override_a_final_explicit_model_on_a_repeated_step() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let source = Source::Antigravity;
    let path = dir.path().join("追加 切换.jsonl");
    let step = |index| {
        json!({
            "type":"PLANNER_RESPONSE","status":"DONE","step_index":index,"session_id":"s",
            "created_at":"2026-12-02T03:00:00Z","input_tokens":10,"output_tokens":1
        })
    };
    let switch = |model: &str| {
        json!({"type":"USER_INPUT","session_id":"s","step_index":1,
        "content":format!("</USER_REQUEST><USER_SETTINGS_CHANGE>changed setting `Model Selection` from old to {model}</USER_SETTINGS_CHANGE>")})
    };
    let mut explicit = step(2);
    explicit["model"] = json!("gpt-5");
    let duplicates = format!("{}\n", step(2)).repeat(BATCH_EVENTS);
    let prefix = format!("{}\n{duplicates}{}\n{explicit}\n", switch("gpt-5"), step(3));
    write_at(&path, &prefix, 1);
    collect(source, &path, &mut Store::open(&db).unwrap());
    write_at(&path, &format!("{prefix}{}\n", switch("gpt-5-mini")), 2);
    let mut store = Store::open(&db).unwrap();
    let connection = Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER stop_models BEFORE UPDATE ON sync_cursors
        BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;",
        )
        .unwrap();
    assert!(
        sync(
            source,
            path.to_str().unwrap(),
            &mut store,
            &mut SourceStats::default(),
            &mut |_| {}
        )
        .is_err()
    );
    assert_eq!(report(&store, source).models.len(), 1);
    connection
        .execute_batch("DROP TRIGGER stop_models")
        .unwrap();
    let stats = collect(source, &path, &mut store);
    let mut fresh = Store::open(":memory:".as_ref()).unwrap();
    collect(source, &path, &mut fresh);
    let expected = report(&fresh, source);
    assert_eq!(
        (expected.models.len(), expected.totals.total),
        (2, Some(22))
    );
    assert_eq!(expected.totals.estimated_usd, Some(27_000_000));
    assert_eq!(report(&store, source), expected);
    assert_eq!(stats.changes, 1);
    assert_eq!(collect(source, &path, &mut store).changes, 0);
}

#[test]
fn opencode_invalid_completed_usage_does_not_get_a_clean_block_or_file_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("异常 记录.db");
    let json = dir.path().join("异常 消息.json");
    let source = Source::OpenCode;
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);").unwrap();
    let message = |input| {
        json!({"role":"assistant","time":{"created":1000,"completed":2000},
        "tokens":{"input":input,"output":2}})
        .to_string()
    };
    for (id, input) in [("bad", u64::MAX), ("good", 10)] {
        db.execute(
            "INSERT INTO message VALUES(?1,'s',1000,2000,?2)",
            params![id, message(input)],
        )
        .unwrap();
    }
    fs::write(&json, message(u64::MAX)).unwrap();
    let mut store = Store::open(":memory:".as_ref()).unwrap();
    for _ in 0..2 {
        for file in [&path, &json] {
            let stats = collect(source, file, &mut store);
            assert_eq!((stats.skipped, stats.io_errors), (1, 0));
        }
        let saved = store.cursor(&file_key(source, &path)).unwrap().unwrap();
        let proof = MessageProof::read(&saved).unwrap();
        assert!(proof.change.is_none() && proof.blocks == [""]);
        assert!(store.cursor(&file_key(source, &json)).unwrap().is_none());
        assert_eq!(report(&store, source).totals.total, Some(12));
    }
    db.execute("UPDATE message SET data=?1 WHERE id='bad'", [message(20)])
        .unwrap();
    fs::write(&json, message(30)).unwrap();
    for file in [&path, &json] {
        let stats = collect(source, file, &mut store);
        assert_eq!((stats.skipped, stats.changes), (0, 1));
    }
    assert_eq!(report(&store, source).totals.total, Some(66));
}

#[test]
fn opencode_disagreeing_replicas_ignore_title_changes_and_offline_order() {
    let dir = tempfile::tempdir().unwrap();
    let replicas = dir.path().join("副本 数据库");
    fs::create_dir(&replicas).unwrap();
    let a = replicas.join("opencode-a.db");
    let b = replicas.join("opencode-b.db");
    let message = |n, cost| {
        json!({"role":"assistant","modelID":"test","cost":cost,
        "time":{"created":1000,"completed":3000},"tokens":{"input":n,"output":2}})
    };
    for (file, n, cost) in [(&a, 10, 0.01), (&b, 20, 0.02)] {
        let db = Connection::open(file).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
            CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT); INSERT INTO session VALUES('s','old');").unwrap();
        db.execute(
            "INSERT INTO message VALUES('m','s',1000,3000,?1)",
            [message(n, cost).to_string()],
        )
        .unwrap();
    }
    let source = Source::OpenCode;
    for (name, order) in [("one.db", [&a, &b]), ("two.db", [&b, &a])] {
        let db = dir.path().join(name);
        let scan = |file: &Path| {
            let mut store = Store::open(&db).unwrap();
            let stats = collect(source, file, &mut store);
            assert_eq!(stats.io_errors, 0);
            (report(&store, source).totals, stats.conflicts)
        };
        scan(order[0]);
        let (totals, conflicts) = scan(order[1]);
        assert_eq!(
            (
                totals.records,
                totals.total,
                totals.estimated_usd,
                conflicts
            ),
            (1, Some(22), Some(20_000_000_000), 1)
        );
        assert_eq!(fs::read_dir(&replicas).unwrap().count(), 2);
        Connection::open(&a)
            .unwrap()
            .execute("UPDATE session SET title=?1", [name])
            .unwrap();
        assert_eq!(scan(&a), (totals.clone(), 1));
        assert_eq!(scan(&replicas), (totals.clone(), 1));
        assert_eq!(scan(&a).0, totals);
        assert_eq!(scan(&replicas).0, totals);
    }
    let db = Connection::open(&a).unwrap();
    db.execute(
        "UPDATE message SET time_updated=4000,data=?1",
        [message(4, 0.005).to_string()],
    )
    .unwrap();
    let mut store = Store::open(&dir.path().join("one.db")).unwrap();
    assert_eq!(collect(source, &replicas, &mut store).conflicts, 0);
    let totals = report(&store, source).totals;
    assert_eq!(
        (totals.total, totals.estimated_usd),
        (Some(6), Some(5_000_000_000))
    );
}

#[test]
fn opencode_json_uses_full_digest_for_same_mtime_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("消息 修订.json");
    let db = dir.path().join("usage.db");
    for (input, completed) in [(10, 3000), (90, 4000)] {
        let row = json!({"aaa":"a".repeat(1800),"role":"assistant","sessionID":"s","id":"m",
            "time":{"created":1000,"completed":completed},"tokens":{"input":input,"output":2},"zzz":"z".repeat(1800)});
        write_at(&file, &row.to_string(), 1);
        let mut store = Store::open(&db).unwrap();
        let mut stats = SourceStats {
            verify_contents: true,
            ..Default::default()
        };
        sync(
            Source::OpenCode,
            file.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(stats.changes, 1);
        assert_eq!(
            report(&store, Source::OpenCode).totals.total,
            Some(input + 2)
        );
        assert_eq!(collect(Source::OpenCode, &file, &mut store).changes, 0);
    }
}

#[test]
fn late_model_switch_never_advances_a_verified_antigravity_steps_revision() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.jsonl");
    let new = dir.path().join("new.jsonl");
    let db = dir.path().join("usage.db");
    let step = |n| {
        json!({"type":"PLANNER_RESPONSE","status":"DONE","session_id":"s","step_index":2,
        "created_at":"2026-12-02T03:00:00Z","input_tokens":n,"output_tokens":0})
    };
    let switch = |id: &str| {
        json!({"type":"USER_INPUT","session_id":id,"step_index":1,
        "content":"</USER_REQUEST><USER_SETTINGS_CHANGE>changed setting `Model Selection` from old to gpt-5</USER_SETTINGS_CHANGE>"})
    };
    let mut winner = step(20);
    winner["model"] = json!("gemini-2.5-flash-lite");
    let mut standalone = step(5);
    standalone["session_id"] = json!("other");
    let mut body = format!("{}\n{standalone}\n", step(10));
    write_at(&old, &body, 1);
    write_at(&new, &format!("{winner}\n"), 2);
    let scan = |path: &Path| {
        let mut store = Store::open(&db).unwrap();
        assert_eq!(collect(Source::Antigravity, path, &mut store).io_errors, 0);
        report(&store, Source::Antigravity).totals
    };
    scan(&old);
    let before = scan(&new);
    assert_eq!(before.total, Some(25));
    for (n, id) in ["unrelated", "s", "other"].into_iter().enumerate() {
        body.push_str(&format!("{}\n", switch(id)));
        write_at(&old, &body, 3 + n as u64);
        let after = scan(&old);
        assert_eq!(after.total, Some(25));
        if id != "other" {
            assert_eq!(after, before);
        } else {
            assert_eq!(after.records, 2);
        }
        let conn = Connection::open(&db).unwrap();
        for (key, revision) in [("step:1:s:2", 2), ("step:5:other:2", 1)] {
            let actual: i64 = conn
                .query_row(
                    "SELECT source_revision FROM usage_events WHERE event_key=?1",
                    [key],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(actual, (1_781_000_000_i64 + revision) * 1_000_000);
        }
    }
}

#[test]
fn gemini_mixed_envelopes_cannot_revise_usage_or_manufacture_cache_misses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session-one.jsonl");
    let db = dir.path().join("usage.db");
    let mut initial = gemini_message("m", 10);
    initial["model"] = json!("gemini-2.5-flash-lite");
    let mut body = format!("{}\n{initial}\n", json!({"sessionId":"s"}));
    let mut message = initial;
    message["tokens"]["input"] = json!(1000);
    message["tokens"]["cached"] = json!(0);
    for (index, outer) in [
        json!({"type":"user","id":"q"}),
        json!({"id":"q"}),
        json!({"type":"user"}),
        json!({}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut mix = outer;
        mix["$set"] = json!({"messages":[message]});
        body.push_str(&format!("{mix}\n"));
        write_at(&path, &body, index as u64);
        let mut store = Store::open(&db).unwrap();
        collect(Source::Gemini, &path, &mut store);
        let t = report(&store, Source::Gemini).totals;
        assert_eq!((t.records, t.estimated_usd.is_some()), (1, true));
        assert_eq!(
            (t.total, t.cache_read, t.cache_sample.records),
            if index == 3 {
                (Some(1010), Some(0), 1)
            } else {
                (Some(20), None, 0)
            }
        );
        store.refresh_rollups().unwrap();
        assert_eq!(report(&store, Source::Gemini).totals, t);
    }
}

#[test]
fn only_verified_kv_commits_may_skip_the_message_stream() {
    use super::opencode::metrics::STREAMS;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("活动 WAL.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE kv(k TEXT PRIMARY KEY,v INTEGER); INSERT INTO kv VALUES ('tick',0);").unwrap();
    // A missing dbstat would silently force full message scans even on
    // systems that can verify WAL boundaries.
    let leaves: i64 = db
        .query_row(
            "SELECT count(*) FROM dbstat('main') WHERE name='kv' AND pagetype='leaf'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaves, 1);
    let message = |n| {
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":n,"output":1}})
            .to_string()
    };
    db.execute(
        "INSERT INTO message VALUES ('1','s',1000,2000,?)",
        [message(10)],
    )
    .unwrap();
    let mut store = Store::open(&dir.path().join("用量.db")).unwrap();
    let mut watch = None;
    let mut check = |full, changes, expected| {
        STREAMS.set(0);
        let mut stats = SourceStats {
            verify_contents: full,
            ..Default::default()
        };
        sync_cached(
            Source::OpenCode,
            path.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut watch,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            (stats.changes, stats.io_errors, stats.skipped),
            (changes, 0, 0)
        );
        let sum = report(&store, Source::OpenCode).totals;
        assert_eq!((sum.records, sum.total), (1, Some(expected)));
        (watch.is_some(), STREAMS.get())
    };
    let supported = check(true, 1, 11).0;
    db.execute_batch("UPDATE kv SET v=1; UPDATE kv SET v=2;")
        .unwrap();
    let (_, streams) = check(false, 0, 11);
    if supported {
        assert_eq!(streams, 0);
    }
    db.execute_batch("BEGIN IMMEDIATE; UPDATE kv SET v=3;")
        .unwrap();
    db.execute("UPDATE message SET data=?", [message(20)])
        .unwrap();
    check(false, 0, 11);
    db.execute_batch("COMMIT; UPDATE kv SET v=4;").unwrap();
    assert_eq!(check(false, 1, 21).1, 1);
    db.execute_batch("UPDATE kv SET v=5;").unwrap();
    assert_eq!(check(true, 0, 21).1, 1);
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); UPDATE kv SET v=6;")
        .unwrap();
    assert_eq!(check(false, 0, 21).1, 1);
    db.execute("UPDATE message SET data=?", [message(7)])
        .unwrap();
    check(false, 1, 8);
    assert_eq!(check(true, 0, 8).1, 1);
}

#[test]
fn live_watch_releases_read_snapshots_and_rechecks_commits_and_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("在线 日志.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
    let message = |n| {
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":n,"output":1}})
            .to_string()
    };
    db.execute(
        "INSERT INTO message VALUES ('1','s',1000,2000,?)",
        [message(10)],
    )
    .unwrap();
    let mut store = Store::open(&dir.path().join("用量.db")).unwrap();
    let mut watch = None;
    let mut read = |watch: &mut Option<opencode::WalWatch>, verify_contents| {
        let mut stats = SourceStats {
            verify_contents,
            ..Default::default()
        };
        sync_cached(
            Source::OpenCode,
            path.to_str().unwrap(),
            &mut store,
            &mut stats,
            watch,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((stats.skipped, stats.io_errors), (0, 0));
        (stats.changes, report(&store, Source::OpenCode).totals.total)
    };
    assert_eq!(read(&mut watch, true), (1, Some(11)));
    assert_eq!(read(&mut watch, false), (0, Some(11)));
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    db.execute("UPDATE message SET data=?", [message(20)])
        .unwrap();
    assert_eq!(read(&mut watch, false), (0, Some(11)));
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(read(&mut watch, false), (1, Some(21)));
    assert_eq!(
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute("UPDATE message SET data=?", [message(8)])
        .unwrap();
    assert_eq!(read(&mut watch, false), (1, Some(9)));
    assert_eq!(read(&mut watch, true), (0, Some(9)));
    drop(watch);
    drop(db);
    fs::rename(&path, dir.path().join("迁移.db")).unwrap();
}

#[test]
fn dual_layout_boundary_and_uncommitted_wal_match_clean_full_verification() {
    use super::opencode::metrics::PARSED;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("双表 对账.db");
    let upstream = Connection::open(&path).unwrap();
    upstream.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
    let body = |n| {
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":n,"output":1}})
            .to_string()
    };
    upstream
        .execute(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<258)
        INSERT INTO message SELECT printf('%04d',i),'s',1000,2000,? FROM ids",
            [body(10)],
        )
        .unwrap();
    // The two physical rows for one message straddle a 256-row boundary.
    upstream
        .execute(
            "INSERT INTO session_message VALUES('0256','s','assistant',1000,2000,?)",
            [body(10)],
        )
        .unwrap();
    let source = Source::OpenCode;
    let mut store = Store::open(&dir.path().join("用量.db")).unwrap();
    let scan = |store: &mut Store, full| {
        PARSED.set(0);
        let mut stats = SourceStats {
            verify_contents: full,
            ..Default::default()
        };
        sync(
            source,
            path.to_str().unwrap(),
            store,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((stats.skipped, stats.io_errors), (0, 0));
        let sum = report(store, source).totals;
        (PARSED.get(), sum.records, sum.total)
    };
    assert_eq!(scan(&mut store, true), (259, 258, Some(2838)));
    assert_eq!(scan(&mut store, false), (0, 258, Some(2838)));
    upstream.execute_batch("BEGIN IMMEDIATE").unwrap();
    upstream
        .execute(
            "UPDATE session_message SET data=? WHERE id='0256'",
            [body(20)],
        )
        .unwrap();
    assert_eq!(scan(&mut store, false), (0, 258, Some(2838)));
    upstream.execute_batch("COMMIT").unwrap();
    assert_eq!(scan(&mut store, false), (257, 258, Some(2848)));
    assert_eq!(scan(&mut store, false), (0, 258, Some(2848)));
    upstream
        .execute(
            "UPDATE message SET data=?,time_updated=3000 WHERE id='0256'",
            [body(5)],
        )
        .unwrap();
    assert_eq!(scan(&mut store, false), (257, 258, Some(2833)));
    assert_eq!(scan(&mut store, true), (259, 258, Some(2833)));
    let mut fresh = Store::open(":memory:".as_ref()).unwrap();
    scan(&mut fresh, true);
    assert_eq!(report(&store, source), report(&fresh, source));
}

#[test]
fn opencode_titles_skip_decoding_but_an_equal_revision_inside_a_live_wal_does_not() {
    use super::opencode::metrics::PARSED;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("上游 标题.db");
    let upstream = Connection::open(&path).unwrap();
    upstream.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT);
        INSERT INTO session VALUES('s','旧标题');").unwrap();
    let body = |n| {
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":n,"output":1}})
            .to_string()
    };
    upstream
        .execute(
            "WITH RECURSIVE ids(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<1024)
        INSERT INTO message SELECT printf('%04d',i),'s',1000,2000,? FROM ids",
            [body(10)],
        )
        .unwrap();
    let usage = dir.path().join("usage.db");
    let scan = || {
        let mut store = Store::open(&usage).unwrap();
        PARSED.set(0);
        let stats = collect(Source::OpenCode, &path, &mut store);
        assert_eq!(stats.io_errors, 0);
        (
            PARSED.get(),
            stats.changes,
            report(&store, Source::OpenCode).totals.total,
        )
    };
    assert_eq!(scan(), (1024, 1024, Some(11264)));
    upstream
        .execute_batch("UPDATE session SET title='新标题'; BEGIN IMMEDIATE")
        .unwrap();
    upstream
        .execute("UPDATE message SET data=? WHERE id='0340'", [body(20)])
        .unwrap();
    assert_eq!(scan(), (0, 0, Some(11264)));
    upstream.execute_batch("COMMIT").unwrap();
    assert_eq!(scan(), (256, 1, Some(11274)));
    upstream
        .execute(
            "INSERT INTO message VALUES('1025','s',1000,2000,?)",
            [body(11)],
        )
        .unwrap();
    assert_eq!(scan(), (1, 1, Some(11286)));
    upstream
        .execute(
            "UPDATE message SET data=?,time_updated=500 WHERE id='0340'",
            [body(15)],
        )
        .unwrap();
    assert_eq!(scan(), (256, 1, Some(11281)));
    let cursor = Store::open(&usage)
        .unwrap()
        .cursor(&file_key(Source::OpenCode, &path))
        .unwrap()
        .unwrap();
    assert!(!cursor.state.contains("标题") && !cursor.state.contains("tokens"));
    let backup = dir.path().join("副本.db");
    crate::store::backup::create(&usage, &backup).unwrap();
    Connection::open(&usage)
        .unwrap()
        .execute_batch("UPDATE sync_cursors SET state='copies-v1:{\"blocks\":[\"broken\"]}'")
        .unwrap();
    assert!(crate::store::backup::create(&usage, &dir.path().join("错误.db")).is_err());
}

#[test]
#[ignore = "large OpenCode message scan benchmark"]
fn opencode_fifty_thousand_title_and_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("五万消息.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT);
        INSERT INTO session VALUES('s','title')").unwrap();
    let body =
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":9,"output":1}})
            .to_string();
    db.execute(
        "WITH RECURSIVE ids(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<50000)
        INSERT INTO message SELECT printf('%05d',i),'s',1000,2000,?1 FROM ids",
        [&body],
    )
    .unwrap();
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    for (action, expected) in [("import", 50000), ("rename", 0), ("new", 1)] {
        if action == "rename" {
            db.execute("UPDATE session SET title='other'", []).unwrap();
        }
        if action == "new" {
            db.execute(
                "INSERT INTO message VALUES('50001','s',1000,2000,?)",
                [&body],
            )
            .unwrap();
        }
        let start = std::time::Instant::now();
        let stats = collect(Source::OpenCode, &path, &mut store);
        eprintln!(
            "opencode rows=50000 {action}(us)={}",
            start.elapsed().as_micros()
        );
        assert_eq!(stats.changes, expected);
    }
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(500010)
    );
}
