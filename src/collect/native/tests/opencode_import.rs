use super::*;

#[test]
fn opencode_streams_only_confirmed_large_user_messages_out_of_skip_counts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("超长 消息.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
    ).unwrap();
    let text = "x".repeat(crate::collect::MAX_LINE);
    let large = format!(r#"{{"role":"user","parts":["{text}"]}}"#);
    let reply =
        r#"{"role":"assistant","time":{"completed":1001},"tokens":{"input":12,"output":3}}"#;
    let add = |id: &str, body: &str| {
        db.execute(
            "INSERT INTO message VALUES (?1,'s',1000,1001,?2)",
            params![id, body],
        )
        .unwrap();
    };
    add("a", &large);
    add("b", &format!(r#"{{"message":{large}}}"#));
    add("c", reply);
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    let first = collect(Source::OpenCode, &path, &mut store);
    assert_eq!((first.skipped, first.io_errors, first.changes), (0, 0, 1));
    // Usage metadata after a very long unrelated string must still be seen.
    add(
        "d",
        &format!(r#"{{"role":"user","text":"{text}","cost":1}}"#),
    );
    add(
        "e",
        &format!(r#"{{"role":"user","text":"{text}","message":{reply}}}"#),
    );
    add("f", &format!(r#"{{"role":"assistant","text":"{text}"}}"#));
    add("g", &large[..large.len() - 1]);
    db.execute(
        "INSERT INTO session_message VALUES ('h','s','assistant',1000,1001,?1)",
        [&large],
    )
    .unwrap();
    db.execute(
        "INSERT INTO session_message VALUES ('z','s','assistant',1000,1001,?1)",
        [reply],
    )
    .unwrap();
    let second = collect(Source::OpenCode, &path, &mut store);
    assert_eq!(
        (second.skipped, second.io_errors, second.changes),
        (5, 0, 1)
    );
    let totals = report(&store, Source::OpenCode).totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    let again = collect(Source::OpenCode, &path, &mut store);
    assert_eq!((again.skipped, again.changes), (5, 0));
    db.execute("UPDATE message SET data=?1 WHERE id='a'", [reply])
        .unwrap();
    assert_eq!(collect(Source::OpenCode, &path, &mut store).changes, 1);
    assert_eq!(report(&store, Source::OpenCode).totals.total, Some(45));
}

#[test]
fn opencode_large_json_user_and_unverified_messages_stay_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("超长 消息.json");
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    let text = "x".repeat(crate::collect::MAX_LINE);
    for (tail, expected) in [
        (r#""role":"user""#, 0),
        (r#""role":"user","tokens":{"input":7}"#, 1),
        (r#""role":"user","role":"assistant""#, 1),
        (r#""note":"user""#, 1),
    ] {
        std::fs::write(&path, format!(r#"{{"body":"{text}",{tail}}}"#)).unwrap();
        let stats = collect(Source::OpenCode, &path, &mut store);
        assert_eq!((stats.skipped, stats.changes), (expected, 0), "{tail}");
    }
    assert_eq!(report(&store, Source::OpenCode).totals.records, 0);
}

#[test]
fn opencode_mixed_layout_uses_completed_revision_and_corroborates_zero_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("合成 双表.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
    ).unwrap();
    let created = 1_781_000_000_000_i64;
    for (id, newer) in [("completed", true), ("same", false)] {
        let mut message = json!({"role":"assistant","modelID":"gpt-5.4",
            "time":{"completed":created+5},"tokens":{"input":10,"output":2,"cache":{"read":0}}});
        db.execute(
            "INSERT INTO message VALUES (?1,'s',?2,?3,?4)",
            params![id, created, created + 1, message.to_string()],
        )
        .unwrap();
        message["tokens"].as_object_mut().unwrap().remove("cache");
        if newer {
            message["tokens"]["input"] = json!(100);
            message["time"]["completed"] = json!(created + 3);
        }
        db.execute(
            "INSERT INTO session_message VALUES (?1,'s','assistant',?2,?3,?4)",
            params![id, created, created + 2, message.to_string()],
        )
        .unwrap();
    }
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    let stats = collect(Source::OpenCode, &path, &mut store);
    assert_eq!((stats.changes, stats.io_errors), (2, 0));
    let totals = report(&store, Source::OpenCode).totals;
    assert_eq!(totals.total, Some(24));
    assert_eq!(totals.cache_sample.records, 2);
    assert_eq!(totals.estimated_usd, Some(110_000_000));
    assert_eq!(collect(Source::OpenCode, &path, &mut store).changes, 0);
}

#[test]
fn opencode_keeps_valid_rows_after_bad_metadata_and_reads_nested_free_provider() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("消息.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        INSERT INTO session_message VALUES ('a',NULL,'assistant',1000,2000,'{}');").unwrap();
    let row = json!({"model":{"providerID":"opencode","id":"big-pickle"},"cost":0,
        "time":{"completed":2000},"tokens":{"input":10,"output":2}});
    db.execute(
        "INSERT INTO session_message VALUES ('b','s','assistant',1000,2000,?1)",
        [row.to_string()],
    )
    .unwrap();
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    let stats = collect(Source::OpenCode, &path, &mut store);
    assert_eq!((stats.changes, stats.io_errors, stats.skipped), (1, 0, 1));
    let totals = report(&store, Source::OpenCode).totals;
    assert_eq!(totals.total, Some(12));
    assert_eq!(totals.estimated_usd, Some(0));
    assert_eq!(totals.recorded_cost_records, 1);
}

#[test]
fn opencode_reads_mixed_database_and_committed_wal_without_double_counting() {
    let work = tempfile::tempdir().unwrap();
    let db_path = work.path().join("合成 OpenCode.sqlite3");
    let input = Connection::open(&db_path).unwrap();
    input.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
    ).unwrap();
    let created = 1_781_000_000_000_i64;
    let v1 = json!({
        "role":"assistant","modelID":"test-model",
        "time":{"created":created,"completed":created+1},
        "tokens":{"input":400,"output":20,"reasoning":10,"cache":{"read":60,"write":5}},
        "cost":0.09
    });
    let v2 = json!({
        "model":{"id":"test-model","providerID":"mock"},
        "time":{"created":created,"completed":created+2},
        "tokens":{"input":80,"output":20,"reasoning":6,"cache":{"read":60,"write":4}},
        "cost":0.025
    });
    input
        .execute(
            "INSERT INTO message VALUES ('same-id','session',?1,?2,?3)",
            params![created, created + 1, v1.to_string()],
        )
        .unwrap();
    input
        .execute(
            "INSERT INTO session_message VALUES ('same-id','session','assistant',?1,?2,?3)",
            params![created, created + 2, v2.to_string()],
        )
        .unwrap();
    // Incomplete responses are picked up after a committed update.
    let mut pending = v2.clone();
    pending["time"]["completed"] = serde_json::Value::Null;
    input
        .execute(
            "INSERT INTO session_message VALUES ('later','session','assistant',?1,?2,?3)",
            params![created, created + 3, pending.to_string()],
        )
        .unwrap();
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let first = collect(Source::OpenCode, &db_path, &mut store);
    assert_eq!(
        (first.files, first.io_errors, first.skipped, first.changes),
        (1, 0, 0, 1)
    );
    let total = report(&store, Source::OpenCode).totals;
    assert_eq!(
        (total.records, total.total, total.fresh_input, total.output),
        (1, Some(170), Some(80), Some(26))
    );
    assert_eq!(total.recorded_cost_records, 1);
    assert_eq!(total.estimated_usd, Some(25_000_000_000));
    assert_eq!(collect(Source::OpenCode, &db_path, &mut store).changes, 0);

    input
        .execute(
            "UPDATE session_message SET data=?1, time_updated=?2 WHERE id='later'",
            params![v2.to_string(), created + 4],
        )
        .unwrap();
    assert_eq!(collect(Source::OpenCode, &db_path, &mut store).changes, 1);
    assert_eq!(report(&store, Source::OpenCode).totals.total, Some(340));
    assert_eq!(
        input
            .query_row("SELECT count(*) FROM message", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn opencode_keeps_positive_logged_cost_with_empty_or_absent_token_objects() {
    let work = tempfile::tempdir().unwrap();
    let json = work.path().join("message.json");
    let created = 1_781_000_000_000_i64;
    let mut message = json!({
        "id":"sample","sessionID":"sample","role":"assistant","modelID":"gpt-5.4",
        "time":{"created":created,"completed":created + 1},"cost":0.25
    });
    for empty in [false, true] {
        if empty {
            message["tokens"] = json!({});
        }
        std::fs::write(&json, message.to_string()).unwrap();
        let mut store = Store::open(&work.path().join(format!("usage-{empty}.sqlite3"))).unwrap();
        assert_eq!(collect(Source::OpenCode, &json, &mut store).changes, 1);
        let totals = report(&store, Source::OpenCode).totals;
        assert_eq!(
            (totals.records, totals.total, totals.estimated_usd),
            (1, None, Some(250_000_000_000))
        );
        assert!(totals.incomplete);
    }
}

#[test]
fn opencode_equal_revision_preserves_explicit_misses() {
    check_cache_order(Source::OpenCode);
}
