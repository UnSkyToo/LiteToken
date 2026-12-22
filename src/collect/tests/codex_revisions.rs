use super::*;
use crate::domain::Totals;
use crate::store::backup;
use rusqlite::Connection;
use serde_json::{Value, json};

const TIME: &str = "2026-12-02T03:00:00Z";

fn header(thread: &str) -> Value {
    json!({"type":"session_meta","payload":{"id":thread,"model":"gpt-5"}})
}
fn snapshot(thread: &str, id: &str, input: u64) -> Value {
    json!({"type":"event_msg","timestamp":TIME,"payload":{"type":"token_count",
        "thread_id":thread,"response_id":id,"info":{"last_token_usage":{"input_tokens":input,
            "output_tokens":0,"cached_input_tokens":0}}}})
}
fn scan(db: &Path, dir: &Path) -> (Totals, u64) {
    let paths = SourcePaths {
        codex: dir.display().to_string(),
        ..absent_sources(dir)
    };
    let mut store = Store::open(db).unwrap();
    let stats = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    assert_eq!(stats[1].io_errors, 0);
    (
        store.report(&Query::default()).unwrap().totals,
        stats[1].conflicts,
    )
}

#[test]
fn pre_digest_v7_reconciles_alias_and_parent_model_atomically_with_or_without_child_copy() {
    for (copy, ambiguous) in [(false, false), (true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let log = dir.path().join("父 会话.jsonl");
        let mut child = snapshot("child", "c1", 10);
        child["payload"]["info"]["model"] = json!("gpt-5-mini");
        let local = snapshot("parent", "p1", 20);
        let head = header("parent");
        let pad = format!(
            "{{\"type\":\"other\",\"text\":\"{}\"}}\n",
            "x".repeat(1024 * 1024)
        )
        .repeat(4);
        let body = format!("{head}\n{child}\n{pad}{local}\n");
        fs::write(&log, &body).unwrap();
        // The old parser interpreted the child snapshot exactly as if
        // thread_id were absent and carried its model into the next row.
        let mut old = Parser::new(Source::Codex, "unused", None);
        old.parse_line(0, head.to_string().as_bytes()).unwrap();
        let mut alias = child.clone();
        alias["payload"]["thread_id"] = Value::Null;
        let mut first = old
            .parse_line(1, alias.to_string().as_bytes())
            .unwrap()
            .unwrap();
        if ambiguous {
            first.tokens.total = Some(11);
        }
        let second = old
            .parse_line(2, local.to_string().as_bytes())
            .unwrap()
            .unwrap();
        let mut events = vec![first, second];
        if copy {
            fs::write(
                dir.path().join("child.jsonl"),
                format!("{}\n{child}\n", header("child")),
            )
            .unwrap();
            events.push(
                Parser::new(Source::Codex, "child", None)
                    .parse_line(0, child.to_string().as_bytes())
                    .unwrap()
                    .unwrap(),
            );
        }
        let key = file_key(Source::Codex, &log);
        let mut cursor = versioned_checkpoint(Source::Codex, &old, body.len() as u64);
        cursor.guard = guard(
            &mut File::open(&log).unwrap(),
            cursor.offset,
            log.metadata().unwrap().created().ok(),
        )
        .unwrap();
        Store::open(&db)
            .unwrap()
            .apply_batch(&key, &cursor, &events)
            .unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE codex_event_origins; DROP TABLE codex_replay_conflicts;
            PRAGMA user_version=14;
            CREATE TRIGGER reject_upgrade BEFORE UPDATE ON sync_cursors
            BEGIN SELECT RAISE(ABORT,'synthetic'); END;",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        let paths = SourcePaths {
            codex: log.display().to_string(),
            ..absent_sources(dir.path())
        };
        assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
        assert_eq!(store.cursor(&key).unwrap().unwrap(), cursor);
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.records,
            events.len() as u64
        );
        conn.execute_batch("DROP TRIGGER reject_upgrade").unwrap();
        drop(store);
        for round in 0..2 {
            if round == 1 {
                writeln!(
                    fs::OpenOptions::new().append(true).open(&log).unwrap(),
                    "{child}"
                )
                .unwrap();
            }
            let (totals, conflicts) = scan(&db, dir.path());
            assert_eq!(conflicts, u64::from(ambiguous));
            assert_eq!(
                (totals.records, totals.total),
                (2, Some(if ambiguous { 31 } else { 30 }))
            );
            let model: String = conn
                .query_row(
                    "SELECT model FROM usage_events WHERE event_key='response:6:parent:p1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(model, "gpt-5");
            let moved:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM usage_events WHERE event_key='response:5:child:c1')",[],|r|r.get(0)).unwrap();
            assert_eq!(moved, !ambiguous);
            if !ambiguous {
                assert_eq!(totals, scan(&dir.path().join("fresh.db"), dir.path()).0);
            }
        }
    }
}

#[test]
fn manual_verification_finds_equal_size_middle_edits_and_keeps_partial_appends_out() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("普通 日志.jsonl");
    let pad = json!({"type":"other","message":"x".repeat(1536)});
    let row = |id: &str, n| {
        json!({"type":"token_usage_record","ordinal":1,"timestamp":TIME,
        "payload":{"response_id":id,"usage":{"input_tokens":n,"output_tokens":0}}})
    };
    for (n, total) in [(10, None), (10, Some(10)), (90, Some(90)), (20, Some(20))] {
        let mut record = row("abc", n);
        if total.is_none() {
            record["type"] = json!("other_usage_record");
        }
        let text = format!("{}\n{pad}\n{record}\n{pad}\n", header("verified"));
        replace_claude_log(&log, &text, 1);
        assert_eq!(scan(&db, &log).0.total, total);
    }
    let mut writer = fs::OpenOptions::new().append(true).open(&log).unwrap();
    let tail = format!("{}\n", row("xyz", 33));
    writer.write_all(&tail.as_bytes()[..30]).unwrap();
    assert_eq!(scan(&db, &log).0.total, Some(20));
    writer.write_all(&tail.as_bytes()[30..]).unwrap();
    let totals = scan(&db, &log).0;
    assert_eq!(totals.total, Some(53));
    assert_eq!(totals, scan(&dir.path().join("clean.db"), &log).0);
}

#[test]
fn restore_rejects_broken_state_and_wrong_offset_but_accepts_a_thread_named_verified() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("log.jsonl");
    fs::write(
        &log,
        format!(
            "{}\n{}\n",
            header("verified"),
            snapshot("verified", "m", 10)
        ),
    )
    .unwrap();
    assert_eq!(scan(&db, &log).0.total, Some(10));
    let live = dir.path().join("restore.db");
    for (i, update) in [
        "state='rollout-v7:invalid'",
        "state='rollout-v7:{}'",
        "byte_offset=byte_offset+1",
        "state=replace(state,'rollout-v7:', 'claude-v6:')",
    ]
    .iter()
    .enumerate()
    {
        let file = dir.path().join(format!("test{i}.db"));
        backup::create(&db, &file).unwrap();
        Connection::open(&file)
            .unwrap()
            .execute(&format!("UPDATE sync_cursors SET {update}"), [])
            .unwrap();
        assert!(backup::stage_restore(&live, &file).is_err());
        assert!(!backup::pending(&live));
    }
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "UPDATE sync_cursors SET state='rollout-v7:'||json_remove(substr(state,12),'$.verified')",
    )
    .unwrap();
    assert_eq!(scan(&db, &log).0.total, Some(10));
    conn.execute_batch("UPDATE sync_cursors SET state='rollout-v7:invalid'")
        .unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{}",
        snapshot("verified", "m", 10)
    )
    .unwrap();
    let paths = SourcePaths {
        codex: log.display().to_string(),
        ..absent_sources(dir.path())
    };
    let mut store = Store::open(&db).unwrap();
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].io_errors,
        1
    );
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(10)
    );
}
