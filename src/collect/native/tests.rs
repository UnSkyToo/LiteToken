use super::*;
use crate::domain::Query;
use rusqlite::{Connection, params};
use serde_json::json;
use std::io::Write;

fn collect(source: Source, path: &Path, store: &mut Store) -> SourceStats {
    let mut stats = SourceStats::default();
    sync(
        source,
        path.to_str().unwrap(),
        store,
        &mut stats,
        &mut |_| {},
    )
    .unwrap();
    stats
}

fn report(store: &Store, source: Source) -> crate::domain::Report {
    store
        .report(&Query {
            source: Some(source.id().into()),
            ..Query::default()
        })
        .unwrap()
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
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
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
fn gemini_unifies_legacy_json_checkpoints_and_updated_jsonl_messages() {
    let work = tempfile::tempdir().unwrap();
    let chats = work.path().join("合成 Gemini/chats");
    std::fs::create_dir_all(&chats).unwrap();
    let mut message = json!({
        "id":"shared-message","type":"gemini","timestamp":"2026-07-04T11:00:00Z",
        "model":"models/gemini-2.5-flash",
        "content":"synthetic text",
        "tokens":{"input":100,"cached":70,"output":11,"thoughts":9,"tool":6}
    });
    std::fs::write(
        chats.join("session-old.json"),
        json!({"sessionId":"sample","messages":[message.clone()]}).to_string(),
    )
    .unwrap();
    let stream = chats.join("session-live.jsonl");
    let mut updated = message.clone();
    updated["tokens"]["input"] = 90.into();
    let checkpoint = json!({"$set":{"messages":[message.clone()]}});
    std::fs::write(&stream, format!("{checkpoint}\n{updated}\n")).unwrap();
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
    let first = collect(Source::Gemini, &chats, &mut store);
    assert_eq!((first.files, first.skipped, first.io_errors), (2, 0, 0));
    let summary = report(&store, Source::Gemini);
    // Input contains the 70 cached and 6 tool tokens. Thoughts are output.
    assert_eq!(
        (
            summary.totals.records,
            summary.totals.fresh_input,
            summary.totals.output,
            summary.totals.total
        ),
        (1, Some(26), Some(20), Some(116))
    );
    assert_eq!(summary.models[0].name, "gemini-2.5-flash");
    assert_eq!(collect(Source::Gemini, &chats, &mut store).changes, 0);

    message["id"] = "another-call".into();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&stream)
        .unwrap();
    write!(file, "{message}").unwrap();
    file.flush().unwrap();
    collect(Source::Gemini, &chats, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.records, 1);
    writeln!(file).unwrap();
    drop(file);
    collect(Source::Gemini, &chats, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(242));
}

#[test]
fn antigravity_keeps_finished_steps_and_uses_explicit_model_switches() {
    let work = tempfile::tempdir().unwrap();
    let folder = work
        .path()
        .join("Antigravity 合成/session-id/.system_generated/logs");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("transcript_full.jsonl");
    let stale = json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":5,
        "created_at":"2026-07-04T11:00:00Z","input_tokens":100,"output_tokens":18,"cache_read_tokens":20});
    let switch = json!({"type":"USER_INPUT","step_index":1,
        "content":"<USER_REQUEST>synthetic</USER_REQUEST><USER_SETTINGS_CHANGE>System changed setting \u{60}Model Selection\u{60} from None to Gemini 3.8 Flash (High).</USER_SETTINGS_CHANGE>"});
    let mut final_row = stale.clone();
    final_row["input_tokens"] = 80.into();
    final_row["cache_write_tokens"] = 12.into();
    let mut pending = final_row.clone();
    pending["status"] = "RUNNING".into();
    pending["step_index"] = 6.into();
    std::fs::write(
        &path,
        format!("{stale}\n{switch}\n{final_row}\n{pending}\n"),
    )
    .unwrap();
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
    let result = collect(Source::Antigravity, &path, &mut store);
    assert_eq!((result.files, result.io_errors, result.skipped), (1, 0, 0));
    let usage = report(&store, Source::Antigravity);
    assert_eq!(
        (
            usage.totals.records,
            usage.totals.fresh_input,
            usage.totals.total
        ),
        (1, Some(80), Some(130))
    );
    assert_eq!(usage.models[0].name, "gemini-3.8-flash-high");
    assert_eq!(collect(Source::Antigravity, &path, &mut store).changes, 0);
}
