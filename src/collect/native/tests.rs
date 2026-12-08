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
    let legacy = chats.join("session-old.json");
    std::fs::write(
        &legacy,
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

    // A copied legacy snapshot can look newer on disk without changing its messages.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&legacy)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)),
        )
        .unwrap();
    assert_eq!(collect(Source::Gemini, &chats, &mut store).changes, 0);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(116));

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
fn gemini_touching_a_stale_jsonl_copy_keeps_the_newer_message() {
    use std::fs::{self, FileTimes, OpenOptions};
    use std::time::{Duration, SystemTime};

    for upgrade in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let old = work.path().join("session-stale.jsonl");
        let new = work.path().join("session-current.jsonl");
        let database = work.path().join("usage.sqlite3");
        let stale = json!({
            "id":"shared","type":"gemini","timestamp":"2026-07-04T11:00:00Z",
            "model":"gemini-2.5-flash","tokens":{"input":100,"output":10}
        });
        let mut current = stale.clone();
        current["tokens"]["input"] = json!(10);
        let base = SystemTime::now() - Duration::from_secs(60);
        let set_modified = |path: &Path, seconds| {
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(base + Duration::from_secs(seconds)))
                .unwrap();
        };
        fs::write(&old, format!("{stale}\n")).unwrap();
        fs::write(&new, format!("{current}\n")).unwrap();
        set_modified(&old, 1);
        set_modified(&new, 2);
        {
            let mut store = Store::open(&database).unwrap();
            collect(Source::Gemini, &old, &mut store);
            collect(Source::Gemini, &new, &mut store);
            assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
        }
        if upgrade {
            let previous = Connection::open(&database).unwrap();
            previous
                .execute_batch(
                    "DELETE FROM gemini_observations;
                 UPDATE sync_cursors SET state = '';
                 PRAGMA user_version = 1;",
                )
                .unwrap();
        }
        set_modified(&old, 120);
        let mut store = Store::open(&database).unwrap();
        assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 0);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));

        // A changed file can still contain the same outdated message.
        let mut distinct = current.clone();
        distinct["id"] = json!("new-message");
        fs::write(&old, format!("\n{stale}\n{distinct}\n")).unwrap();
        set_modified(&old, 130);
        assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 1);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(40));
    }
}

#[test]
fn gemini_append_reuses_the_committed_prefix() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("追加 usage.jsonl");
    let database = work.path().join("usage.sqlite3");
    let row = |id| {
        json!({
            "id":format!("sample-{id}"),"type":"gemini","timestamp":"2026-07-04T11:00:00Z",
            "model":"gemini-2.5-flash","tokens":{"input":10,"output":2}
        })
    };
    let mut data = String::from("invalid\n");
    for id in 0..1024 {
        data.push_str(&format!("{}\n", row(id)));
    }
    std::fs::write(&path, data).unwrap();
    {
        let mut store = Store::open(&database).unwrap();
        let stats = collect(Source::Gemini, &path, &mut store);
        assert_eq!((stats.changes, stats.skipped), (1024, 1));
    }
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    write!(log, "{}", row(1024)).unwrap();
    log.flush().unwrap();
    let mut store = Store::open(&database).unwrap();
    let partial = collect(Source::Gemini, &path, &mut store);
    assert_eq!((partial.changes, partial.skipped), (0, 0));
    writeln!(log).unwrap();
    drop(log);
    let appended = collect(Source::Gemini, &path, &mut store);
    assert_eq!((appended.changes, appended.skipped), (1, 0));
    assert_eq!(report(&store, Source::Gemini).totals.records, 1025);
}

#[test]
fn missing_core_token_counts_stay_unknown_and_logged_amounts_are_kept() {
    let work = tempfile::tempdir().unwrap();
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
    let created = 1_781_000_000_000_i64;
    let fixtures = [
        (
            Source::OpenCode,
            "message.json",
            json!({
                "id":"sample", "sessionID":"sample", "role":"assistant", "modelID":"gpt-5.4",
                "time":{"created":created,"completed":created + 1},
                "tokens":{"output":10}, "cost":0.025
            }),
            Some(25_000_000_000),
        ),
        (
            Source::Gemini,
            "session-sample.jsonl",
            json!({
                "id":"sample", "type":"gemini", "timestamp":"2026-07-04T11:00:00Z",
                "model":"gemini-3.8-flash", "tokens":{"output":10}
            }),
            None,
        ),
        (
            Source::Antigravity,
            "transcript_full.jsonl",
            json!({
                "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":1, "session_id":"sample",
                "created_at":"2026-07-04T11:00:00Z", "model":"gpt-5.4", "output_tokens":10
            }),
            None,
        ),
    ];
    for (source, name, json, cost) in fixtures {
        let path = work.path().join(name);
        std::fs::write(&path, format!("{json}\n")).unwrap();
        assert_eq!(collect(source, &path, &mut store).changes, 1);
        let totals = report(&store, source).totals;
        assert_eq!(totals.records, 1);
        assert_eq!(
            (totals.input, totals.output, totals.total),
            (None, Some(10), None)
        );
        assert!(totals.incomplete);
        assert_eq!(totals.estimated_usd, cost);
    }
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
fn replaying_native_logs_repairs_old_counts_and_preserves_missing_jsonl_history() {
    let work = tempfile::tempdir().unwrap();
    let database = work.path().join("旧用量.sqlite3");
    let gemini = work.path().join("session-old.json");
    let transcript = work.path().join("transcript_full.jsonl");
    std::fs::write(
        &gemini,
        json!({"messages":[
            {"id":"sample","type":"gemini","timestamp":"2026-07-04T11:00:00Z",
             "model":"gemini-3.8-flash","tokens":{"input":100,"output":10}}
        ]})
        .to_string(),
    )
    .unwrap();
    let step = json!({
        "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":1, "session_id":"sample",
        "created_at":"2026-07-04T11:00:00Z", "model":"gpt-5.4", "output_tokens":10
    });
    std::fs::write(&transcript, format!("{step}\n")).unwrap();

    // Seed the prior projection and an already-committed cursor, as v0.9.1 did.
    {
        let mut store = Store::open(&database).unwrap();
        for (source, path, key, input, revision) in [
            (Source::Gemini, &gemini, "message:sample", 10, 21),
            (
                Source::Antigravity,
                &transcript,
                "step:6:sample:1",
                0,
                revision_for_file(&File::open(&transcript).unwrap()).unwrap(),
            ),
        ] {
            store
                .apply_batch(
                    &file_key(source, path),
                    &Cursor {
                        offset: std::fs::metadata(path).unwrap().len(),
                        guard: format!(
                            "snapshot:{}",
                            archive_stamp(&File::open(path).unwrap()).unwrap()
                        ),
                        ..Cursor::default()
                    },
                    &[UsageEvent {
                        source,
                        key: key.into(),
                        timestamp: date_time("2026-07-04T11:00:00Z").unwrap(),
                        model: Some(
                            if source == Source::Gemini {
                                "gemini-3.8-flash"
                            } else {
                                "gpt-5.4"
                            }
                            .into(),
                        ),
                        tokens: Tokens {
                            input: Some(input),
                            output: Some(10),
                            total: Some(input + 10),
                            cache_read: Some(0),
                            cache_write: Some(0),
                            ..Tokens::default()
                        },
                        recorded_cost: None,
                        revision: Some(revision),
                    }],
                )
                .unwrap();
        }
    }
    Connection::open(&database)
        .unwrap()
        .pragma_update(None, "user_version", 0)
        .unwrap();
    let mut store = Store::open(&database).unwrap();
    collect(Source::Gemini, &gemini, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    collect(Source::Antigravity, &transcript, &mut store);
    let usage = report(&store, Source::Antigravity).totals;
    assert_eq!((usage.records, usage.input, usage.total), (1, None, None));
    assert!(usage.incomplete);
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

#[test]
fn antigravity_appends_one_row_and_reevaluates_a_late_model_switch() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("transcript_full.jsonl");
    let database = work.path().join("usage.sqlite3");
    let row = |step| {
        json!({
            "type":"PLANNER_RESPONSE","status":"DONE","step_index":step,"session_id":"sample",
            "created_at":"2026-07-04T11:00:00Z","input_tokens":10,"output_tokens":2
        })
    };
    let switch = |step, model| {
        json!({
            "type":"USER_INPUT","step_index":step,"content":format!(
                "<USER_REQUEST>synthetic</USER_REQUEST><USER_SETTINGS_CHANGE>System changed setting \u{60}Model Selection\u{60} from None to {model}.</USER_SETTINGS_CHANGE>"
            )
        })
    };
    let mut data = format!("{}\ninvalid\n", switch(1, "Gemini 3.8 Flash (High)"));
    for step in 2..=1025 {
        data.push_str(&format!("{}\n", row(step)));
    }
    std::fs::write(&path, data).unwrap();
    {
        let mut store = Store::open(&database).unwrap();
        let stats = collect(Source::Antigravity, &path, &mut store);
        assert_eq!((stats.changes, stats.skipped), (1024, 1));
    }
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(append, "{}", row(1026)).unwrap();
    append.flush().unwrap();
    let mut store = Store::open(&database).unwrap();
    let stats = collect(Source::Antigravity, &path, &mut store);
    assert_eq!((stats.changes, stats.skipped), (1, 0));
    let usage = report(&store, Source::Antigravity);
    assert_eq!(usage.models[0].name, "gemini-3.8-flash-high");
    writeln!(append, "{}", switch(1024, "Gemini 3.8 Pro (High)")).unwrap();
    drop(append);
    collect(Source::Antigravity, &path, &mut store);
    let usage = report(&store, Source::Antigravity);
    assert_eq!(
        (usage.totals.records, usage.totals.total),
        (1025, Some(12_300))
    );
    assert_eq!(
        usage
            .models
            .iter()
            .find(|model| model.name == "gemini-3.8-pro-high")
            .unwrap()
            .totals
            .records,
        3
    );
}
