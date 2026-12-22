use super::*;
use std::fs;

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
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE opencode_observations; DROP TABLE opencode_conflicts;
            UPDATE sync_cursors SET state=''; PRAGMA user_version=14;",
        )
        .unwrap();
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
fn old_opencode_json_uses_full_digest_for_same_mtime_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("消息 旧版.json");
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
            assert_eq!(after.priced_records, 2);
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
        assert_eq!((t.records, t.priced_records), (1, 1));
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
        .execute_batch("UPDATE sync_cursors SET state='copies-v2:{\"blocks\":[\"broken\"]}'")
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
