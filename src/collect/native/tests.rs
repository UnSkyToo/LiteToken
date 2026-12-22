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
fn antigravity_switches_are_scoped_to_their_session_across_appends() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("多会话 增量.jsonl");
    let database = work.path().join("usage.db");
    let switch = |session, model| {
        json!({"type":"USER_INPUT","step_index":1,
            "session_id":session,"content":format!(
            "</USER_REQUEST><USER_SETTINGS_CHANGE>System changed setting \u{60}Model Selection\u{60} from None to {model}.</USER_SETTINGS_CHANGE>"
        )})
    };
    let step = |session| {
        json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":2,
        "session_id":session,"created_at":"2026-07-04T11:00:00Z","input_tokens":10,"output_tokens":2})
    };
    let prefix = format!("{}\n{}\n", switch("a", "gpt-5.4"), step("a"));
    write_at(&path, &prefix, 1);
    collect(
        Source::Antigravity,
        &path,
        &mut Store::open(&database).unwrap(),
    );
    let input = format!(
        "{prefix}{}\n{}\n{}\n",
        step("b"),
        step("c"),
        switch("b", "gemini-2.5-flash-lite")
    );
    write_at(&path, &input, 2);
    for db in [database, work.path().join("fresh.db")] {
        let mut store = Store::open(&db).unwrap();
        collect(Source::Antigravity, &path, &mut store);
        let summary = report(&store, Source::Antigravity);
        assert_eq!(summary.models.len(), 3);
        assert_eq!(summary.totals.total, Some(36));
        assert_eq!(summary.totals.estimated_usd, Some(56_800_000));
        assert_eq!(summary.totals.unpriced.unknown_model, 1);
        assert_eq!(collect(Source::Antigravity, &path, &mut store).changes, 0);
        // Simulate the previous checkpoint, which applied B's switch to
        // every response, including C's otherwise unidentified model.
        let db = Connection::open(db).unwrap();
        db.execute_batch(
            "UPDATE sync_cursors SET state='jsonl-v2:' || json_set(substr(state,10),
                '$.antigravity',json('{\"switches\":{\"1\":\"gemini-2.5-flash-lite\"},\"last_response\":2}'));
             UPDATE usage_events SET model='gemini-2.5-flash-lite';"
        ).unwrap();
        collect(Source::Antigravity, &path, &mut store);
        assert_eq!(report(&store, Source::Antigravity).totals, summary.totals);
    }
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

fn gemini_message(id: &str, input: u64) -> serde_json::Value {
    json!({
        "id":id, "type":"gemini", "timestamp":"2026-07-04T11:00:00Z",
        "model":"gemini-2.5-flash", "tokens":{"input":input,"output":10}
    })
}

#[test]
fn cache_sample_requires_an_explicit_read_in_each_native_format() {
    use crate::domain::CacheSample;
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("缓存 样例.db");
    let mut store = Store::open(&db).unwrap();
    let path = root.path().join("session-test.jsonl");
    let gemini = |id: &str, input| {
        json!({
            "id":id, "type":"gemini", "timestamp":"2026-07-04T11:00:00Z",
            "model":"gemini-3.8-flash", "tokens":{"input":input,"output":1}
        })
    };
    let mut hit = gemini("hit", 100);
    hit["tokens"]["cached"] = json!(50);
    let unknown = gemini("unknown", 900);
    write_at(&path, &format!("{hit}\n{unknown}\n"), 1);
    collect(Source::Gemini, &path, &mut store);
    let raw = store.report(&Query::default()).unwrap();
    let totals = &raw.totals;
    assert_eq!(
        totals.cache_sample,
        CacheSample {
            input: 100,
            read: 50,
            records: 1
        }
    );
    assert_eq!(
        (totals.total, totals.fresh_input, totals.estimated_usd),
        (Some(1002), Some(950), Some(723_750_000))
    );
    store.refresh_rollups().unwrap();
    assert_eq!(store.report(&Query::default()).unwrap(), raw);
    let mut miss = gemini("miss", 100);
    miss["tokens"]["cached"] = json!(0);
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(append, "{miss}").unwrap();
    assert_eq!(collect(Source::Gemini, &path, &mut store).changes, 1);
    assert_eq!(
        report(&store, Source::Gemini).totals.cache_sample,
        CacheSample {
            input: 200,
            read: 50,
            records: 2
        }
    );

    let mut steps = String::new();
    for i in 1..=2 {
        let mut step = json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":i,
            "created_at":"2026-07-04T11:00:00Z","input_tokens":100*i,"output_tokens":1});
        let mut message = json!({"role":"assistant","id":i.to_string(),"sessionID":"s",
            "time":{"created":1000,"completed":2000},"tokens":{"input":100*i,"output":1}});
        if i == 1 {
            step["cache_read_tokens"] = json!(0);
            message["tokens"]["cache"] = json!({"read":0});
        }
        steps.push_str(&format!("{step}\n"));
        let json = root.path().join(format!("{i}.json"));
        write_at(&json, &message.to_string(), 1);
        collect(Source::OpenCode, &json, &mut store);
    }
    let log = root.path().join("transcript_full.jsonl");
    write_at(&log, &steps, 1);
    collect(Source::Antigravity, &log, &mut store);
    for source in [Source::OpenCode, Source::Antigravity] {
        let t = report(&store, source).totals;
        assert_eq!(
            t.cache_sample,
            CacheSample {
                input: 100,
                read: 0,
                records: 1
            }
        );
        assert_eq!(
            (t.records, t.total, t.fresh_input),
            (2, Some(302), Some(300))
        );
    }
    let dirty = store.report(&Query::default()).unwrap();
    store.refresh_rollups().unwrap();
    assert_eq!(store.report(&Query::default()).unwrap(), dirty);
    let reader = crate::store::ReportReader::open(&db).unwrap();
    for source in [Source::Gemini, Source::OpenCode, Source::Antigravity] {
        let page = reader
            .usage_page(
                &Query {
                    source: Some(source.id().into()),
                    ..Query::default()
                },
                Default::default(),
                &Default::default(),
                false,
            )
            .unwrap();
        let mut reads: Vec<_> = page.rows.iter().map(|row| row.totals.cache_read).collect();
        reads.sort();
        assert_eq!(&reads[..2], &[None, Some(0)]);
    }
}

#[test]
fn v8_native_cache_zero_upgrade_preserves_prices_revisions_conflicts_and_cursors() {
    use crate::domain::{UsageOptions, UsagePosition};
    use crate::store::ReportReader;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("usage.db");
    let mut store = Store::open(&path).unwrap();
    let file = root.path().join("session-old.jsonl");
    let mut row = gemini_message("shared", 100);
    row["tokens"]["cached"] = json!(0);
    write_at(&file, &format!("{row}\n"), 1);
    collect(Source::Gemini, &file, &mut store);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision)
         SELECT 'opencode',event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision FROM usage_events WHERE source='gemini';
         INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision)
         SELECT 'agy',event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision FROM usage_events WHERE source='gemini';
         INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units) VALUES('opencode','cost',1,'7');"
    ).unwrap();
    let details = || {
        ReportReader::open(&path)
            .unwrap()
            .usage_page(
                &Query::default(),
                UsageOptions::default(),
                &UsagePosition::First,
                false,
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.tokens, r.price))
            .collect::<Vec<_>>()
    };
    let evidence = || {
        let cursor = db
            .query_row(
                "SELECT byte_offset,state,guard FROM sync_cursors",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        let revision = db
            .query_row(
                "SELECT projection,revision,model_revision FROM gemini_observations",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .unwrap();
        (cursor, revision)
    };
    let original = evidence();
    let prices = details();
    assert_eq!(prices.last().unwrap().0, Tokens::default());
    let mut expected = store.report(&Query::default()).unwrap().totals;
    assert_eq!(expected.cache_sample.records, 3);
    expected.cache_sample = Default::default();
    // The pre-v9 zeroes are unverified. Keep pricing and fresh input,
    // but don't turn this absence into a measured zero in the overview.
    expected.cache_read = None;
    store.refresh_rollups().unwrap();
    drop(store);
    db.execute_batch("PRAGMA user_version=8").unwrap();
    let mut store = Store::open(&path).unwrap();
    assert_eq!(evidence(), original);
    assert_eq!(details(), prices);
    assert_eq!(store.report(&Query::default()).unwrap().totals, expected);
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    assert_eq!(store.report(&Query::default()).unwrap().totals, expected);
    assert_eq!(collect(Source::Gemini, &file, &mut store).changes, 0);
    // A normal append supplies the missing evidence without upgrading
    // the mtime-based priority or changing the legacy digest.
    write_at(&file, &format!("{row}\n{row}\n"), 2);
    collect(Source::Gemini, &file, &mut store);
    assert_eq!(evidence().1, original.1);
    assert_eq!(
        report(&store, Source::Gemini).totals.cache_sample.records,
        1
    );
    let duplicate = root.path().join("session-copy.jsonl");
    write_at(
        &duplicate,
        &format!("{}\n", gemini_message("shared", 100)),
        1,
    );
    collect(Source::Gemini, &duplicate, &mut store);
    assert_eq!(store.gemini_conflicts().unwrap(), 0);
    assert_eq!(
        report(&store, Source::Gemini).totals.cache_sample.records,
        1
    );
    assert_eq!(details(), prices);
}

#[test]
fn gemini_replay_compares_only_the_final_message_across_batches_and_checkpoints() {
    use std::fs::{self, FileTimes, OpenOptions};
    use std::time::{Duration, SystemTime};

    let work = tempfile::tempdir().unwrap();
    let old = work.path().join("session-old.jsonl");
    let current = work.path().join("session-new.jsonl");
    let database = work.path().join("usage.sqlite3");
    let write = |path: &Path, data: &str, seconds: u64| {
        fs::write(path, data).unwrap();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_781_000_000 + seconds),
            ))
            .unwrap();
    };
    let initial = gemini_message("shared", 70);
    let final_value = gemini_message("shared", 100);
    let history = format!("{initial}\n").repeat(BATCH_EVENTS)
        + &format!("{}\n", json!({"$set":{"messages":[final_value]}}));
    write(&old, &history, 1);
    write(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
    {
        let mut store = Store::open(&database).unwrap();
        assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 1);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(110));
        collect(Source::Gemini, &current, &mut store);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    }

    let mut store = Store::open(&database).unwrap();
    write(&old, &format!("\n{history}"), 3);
    assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 0);
    assert_eq!(collect(Source::Gemini, &current, &mut store).changes, 0);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    write(
        &old,
        &format!("\n{history}{}\n", gemini_message("shared", 5)),
        4,
    );
    assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 1);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(15));
}

#[test]
fn gemini_malformed_documents_and_checkpoints_never_publish_partial_messages() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-old.json");
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
    let token = gemini_message("partial", 100);
    let key = file_key(Source::Gemini, &path);
    let many = vec![token.clone(); BATCH_EVENTS + 1];
    let document = json!({"messages":many});
    for broken in [
        format!("{{\"messages\":[{token},"),
        format!("{document} trailing"),
    ] {
        std::fs::write(&path, broken).unwrap();
        let stats = collect(Source::Gemini, &path, &mut store);
        assert_eq!((stats.changes, stats.skipped), (0, 1));
        assert_eq!(store.cursor(&key).unwrap(), None);
        assert_eq!(report(&store, Source::Gemini).totals.records, 0);
    }
    std::fs::write(&path, r#"{"messages":[]}"#).unwrap();
    collect(Source::Gemini, &path, &mut store);
    let saved = store.cursor(&key).unwrap().unwrap();
    assert_eq!(report(&store, Source::Gemini).totals.records, 0);

    let checkpoint = json!({"$set":{"messages":[token,{"tokens":false}]}});
    let stream = work.path().join("session-live.jsonl");
    std::fs::write(
        &stream,
        format!("{checkpoint}\n{}\n", gemini_message("valid", 1)),
    )
    .unwrap();
    let stats = collect(Source::Gemini, &stream, &mut store);
    assert_eq!((stats.changes, stats.skipped), (1, 1));
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(11));

    std::fs::write(&path, format!("{document} trailing")).unwrap();
    collect(Source::Gemini, &path, &mut store);
    assert_eq!(store.cursor(&key).unwrap(), Some(saved));
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(11));
    std::fs::write(&path, document.to_string()).unwrap();
    collect(Source::Gemini, &path, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(121));
}

#[test]
fn gemini_snapshot_changed_during_import_rolls_back_every_batch() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-修改 测试.json");
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
    let many = (0..=BATCH_EVENTS)
        .map(|n| gemini_message(&n.to_string(), 1))
        .collect::<Vec<_>>();
    let original = json!({"messages":many}).to_string();
    std::fs::write(&path, &original).unwrap();
    let timestamp = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut rewritten = false;
    let mut stats = SourceStats::default();
    sync(
        Source::Gemini,
        path.to_str().unwrap(),
        &mut store,
        &mut stats,
        &mut |_| {
            if !rewritten {
                // A same-size edit after the message was parsed, outside the head/tail guards.
                let updated = original.replace("\"id\":\"123\"", "\"id\":\"abc\"");
                assert_ne!(original, updated);
                std::fs::write(&path, updated).unwrap();
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(timestamp)
                    .unwrap();
                rewritten = true;
            }
        },
    )
    .unwrap();
    assert!(rewritten);
    assert_eq!((stats.changes, stats.io_errors), (0, 1));
    assert_eq!(
        store.cursor(&file_key(Source::Gemini, &path)).unwrap(),
        None
    );
    assert_eq!(report(&store, Source::Gemini).totals.records, 0);
    assert_eq!(
        collect(Source::Gemini, &path, &mut store).changes,
        BATCH_EVENTS + 1
    );
}

#[test]
fn antigravity_anonymous_steps_follow_the_file_and_reconcile_only_matching_history() {
    use std::fs;

    for upgrade in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let database = work.path().join("usage.sqlite3");
        let root = work.path().join("合成 报表");
        let mut store = Store::open(&database).unwrap();
        let mut files = Vec::new();
        for i in 1..=2 {
            let folder = root.join(format!("session-{i}"));
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join("transcript_full.jsonl");
            let step = json!({
                "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":5,
                "created_at": format!("2026-07-0{i}T11:00:00Z"),
                "input_tokens": i * 10 - 2, "output_tokens": 2, "model":format!("test-{i}")
            });
            fs::write(&path, format!("{step}\n")).unwrap();
            if upgrade {
                // Simulate the previous importer: two valid cursors and a single
                // stem-based row overwritten by the second file.
                let mut file = File::open(&path).unwrap();
                let size = file.metadata().unwrap().len();
                let state = LogState {
                    prefix: Fingerprint::default().through(&mut file, size).unwrap(),
                    ..LogState::default()
                };
                store
                    .apply_batch(
                        &file_key(Source::Antigravity, &path),
                        &Cursor {
                            offset: size,
                            state: format!("jsonl-v1:{}", serde_json::to_string(&state).unwrap()),
                            guard: format!("snapshot:{}", archive_stamp(&file).unwrap()),
                        },
                        &[UsageEvent {
                            source: Source::Antigravity,
                            key: "step:15:transcript_full:5".into(),
                            timestamp: date_time(step["created_at"].as_str().unwrap()).unwrap(),
                            model: Some(format!("test-{i}")),
                            tokens: disjoint_tokens(Some(i * 10 - 2), Some(2), Some(0), 0).unwrap(),
                            recorded_cost: None,
                            revision: Some(revision_for_file(&file).unwrap()),
                        }],
                    )
                    .unwrap();
            }
            if upgrade && i == 2 {
                writeln!(fs::OpenOptions::new().append(true).open(&path).unwrap()).unwrap();
            }
            files.push(path);
        }
        if upgrade {
            collect(Source::Antigravity, &files[0], &mut store);
            let totals = report(&store, Source::Antigravity).totals;
            assert_eq!((totals.records, totals.total), (2, Some(30)));
            drop(store);
            store = Store::open(&database).unwrap();
        }
        collect(Source::Antigravity, &root, &mut store);
        assert_eq!(collect(Source::Antigravity, &root, &mut store).changes, 0);
        let totals = report(&store, Source::Antigravity).totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));

        if file_id(&File::open(&files[0]).unwrap()).is_some() {
            fs::rename(&files[0], root.join("transcript_full.jsonl")).unwrap();
            collect(Source::Antigravity, &root, &mut store);
            assert_eq!(report(&store, Source::Antigravity).totals.total, Some(30));
            fs::copy(&files[1], &files[0]).unwrap();
            collect(Source::Antigravity, &root, &mut store);
            let totals = report(&store, Source::Antigravity).totals;
            assert_eq!((totals.records, totals.total), (3, Some(50)));
        }
    }
}

#[test]
fn gemini_inflight_append_requires_the_previously_read_bytes_to_match() {
    use std::fs;

    for rewrite in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("追加 usage.jsonl");
        let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
        let initial = format!("{}\n", gemini_message("first", 1)).repeat(BATCH_EVENTS);
        fs::write(&path, &initial).unwrap();
        let mut changed = false;
        let mut stats = SourceStats::default();
        sync(
            Source::Gemini,
            path.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {
                if !changed {
                    if rewrite {
                        fs::write(&path, initial.replace("first", "other")).unwrap();
                    }
                    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
                    writeln!(log, "{}", gemini_message("second", 2)).unwrap();
                    changed = true;
                }
            },
        )
        .unwrap();
        assert!(changed);
        let cursor = store
            .cursor(&jsonl_key(
                Source::Gemini,
                &path,
                file_id(&File::open(&path).unwrap()).as_deref(),
            ))
            .unwrap();
        if rewrite {
            assert_eq!((stats.changes, stats.io_errors), (0, 1));
            assert!(cursor.is_none());
            assert_eq!(report(&store, Source::Gemini).totals.records, 0);
        } else {
            assert_eq!((stats.changes, stats.io_errors), (1, 0));
            assert_eq!(cursor.unwrap().offset, initial.len() as u64);
            assert_eq!(report(&store, Source::Gemini).totals.total, Some(11));
        }
        collect(Source::Gemini, &path, &mut store);
        let totals = report(&store, Source::Gemini).totals;
        assert_eq!((totals.records, totals.total), (2, Some(23)));
    }
}

#[test]
fn antigravity_preserves_a_matching_explicit_session_from_another_revision() {
    let work = tempfile::tempdir().unwrap();
    let mut store = Store::open(&work.path().join("usage.sqlite3")).unwrap();
    let source = Source::Antigravity;
    let path = work.path().join("transcript_full.jsonl");
    let explicit = work.path().join("explicit.jsonl");
    let mut step = json!({
        "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":5,
        "created_at":"2026-07-04T11:00:00Z", "input_tokens":8, "output_tokens":2
    });
    std::fs::write(&path, format!("{step}\n")).unwrap();
    let file = File::open(&path).unwrap();
    store
        .apply_batch(
            &file_key(source, &path),
            &Cursor {
                offset: file.metadata().unwrap().len(),
                state: String::new(),
                guard: format!("snapshot:{}", archive_stamp(&file).unwrap()),
            },
            &[],
        )
        .unwrap();
    step["session_id"] = json!("transcript_full");
    std::fs::write(&explicit, format!("{step}\n")).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&explicit)
        .unwrap()
        .set_modified(
            file.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(5),
        )
        .unwrap();
    collect(source, &explicit, &mut store);
    collect(source, &path, &mut store);
    let totals = report(&store, source).totals;
    assert_eq!((totals.records, totals.total), (2, Some(20)));
}

fn write_at(path: &Path, text: &str, seconds: u64) {
    std::fs::write(path, text).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(
            std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_781_000_000 + seconds),
        )
        .unwrap();
}

#[test]
fn gemini_missing_model_has_the_same_price_in_full_incremental_and_checkpoint_imports() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("session-合成 消息.jsonl");
    let mut first = gemini_message("shared", 1);
    first["model"] = json!("gemini-2.5-flash-lite");
    let mut last = gemini_message("shared", 10);
    last.as_object_mut().unwrap().remove("model");
    let full = format!("{first}\n{last}\n");
    let checkpoint = json!({"$set":{"messages":[first,last]}});
    let mut expected = None;
    for (index, text) in [full.clone(), full, format!("{checkpoint}\n")]
        .into_iter()
        .enumerate()
    {
        let mut store = Store::open(&root.path().join(format!("usage-{index}.db"))).unwrap();
        if index == 0 {
            write_at(&file, &format!("{first}\n"), 1);
            collect(Source::Gemini, &file, &mut store);
        }
        write_at(&file, &text, 2);
        collect(Source::Gemini, &file, &mut store);
        let result = report(&store, Source::Gemini);
        assert_eq!(result.totals.total, Some(20));
        assert_eq!(result.models[0].name, "gemini-2.5-flash-lite");
        assert_eq!(result.totals.priced_records, 1);
        assert_eq!(expected.get_or_insert_with(|| result.clone()), &result);
        let current = root.path().join("session-current.jsonl");
        write_at(&current, &format!("{}\n", gemini_message("shared", 40)), 3);
        collect(Source::Gemini, &current, &mut store);
        write_at(&file, &format!("\n{text}"), 4);
        assert_eq!(collect(Source::Gemini, &file, &mut store).changes, 0);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(50));
    }
}

#[test]
fn gemini_moved_stale_file_keeps_prior_observations_after_append_and_rewrite() {
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("session-old.jsonl");
    let current = root.path().join("session-current.jsonl");
    let moved = root.path().join("session-已移动 文件.jsonl");
    let database = root.path().join("usage.sqlite3");
    let stale = format!(
        "{}\n{}\n",
        gemini_message("shared", 70),
        gemini_message("shared", 100)
    );
    write_at(&old, &stale, 1);
    if file_id(&File::open(&old).unwrap()).is_none() {
        return;
    }
    write_at(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
    {
        let mut store = Store::open(&database).unwrap();
        collect(Source::Gemini, &old, &mut store);
        collect(Source::Gemini, &current, &mut store);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    }
    fs::rename(&old, &moved).unwrap();
    let appended = format!("{stale}{}\n", gemini_message("distinct", 5));
    for (n, text) in [appended.clone(), format!("\n{appended}")]
        .into_iter()
        .enumerate()
    {
        write_at(&moved, &text, 3 + n as u64);
        let mut store = Store::open(&database).unwrap();
        collect(Source::Gemini, &moved, &mut store);
        collect(Source::Gemini, &current, &mut store);
        let totals = report(&store, Source::Gemini).totals;
        assert_eq!((totals.records, totals.total), (2, Some(35)));
    }
}

fn anonymous_step(n: u64) -> String {
    format!(
        "{}\n",
        json!({
            "type":"PLANNER_RESPONSE","status":"DONE","step_index":n,
            "created_at":format!("2026-07-0{n}T11:00:00Z"),"input_tokens":10*n-2,"output_tokens":2,"model":"synthetic"
        })
    )
}

#[test]
fn native_attribution_uses_database_sessions_and_explicit_steps_only_after_moves() {
    use crate::domain::fingerprint;
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("same/.system_generated/logs");
    std::fs::create_dir_all(&folder).unwrap();
    let transcript = folder.join("transcript_full.jsonl");
    let explicit = anonymous_step(2).replacen('{', "{\"session_id\":\"same\",", 1);
    write_at(&transcript, &format!("{}{explicit}", anonymous_step(1)), 1);
    let db = root.path().join("上游 数据.db");
    let input = Connection::open(&db).unwrap();
    input.execute_batch(
        "CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
    ).unwrap();
    let body =
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":20,"output":10}})
            .to_string();
    input
        .execute(
            "INSERT INTO message VALUES('v1','same',1000,2000,?1)",
            [&body],
        )
        .unwrap();
    input
        .execute(
            "INSERT INTO session_message VALUES('v2','same','assistant',1000,2000,?1)",
            [&body],
        )
        .unwrap();
    drop(input);
    let old_json = root.path().join("old.json");
    let old = json!({"role":"assistant","id":"old","time":{"created":1000,"completed":2000},
        "tokens":{"input":10,"output":0}});
    std::fs::write(&old_json, old.to_string()).unwrap();
    let database = root.path().join("usage.sqlite3");
    {
        let mut store = Store::open(&database).unwrap();
        collect(Source::Antigravity, &transcript, &mut store);
        collect(Source::OpenCode, &db, &mut store);
        collect(Source::OpenCode, &old_json, &mut store);
    }
    let moved = root.path().join("transcript_full.jsonl");
    std::fs::rename(&transcript, &moved).unwrap();
    let mut store = Store::open(&database).unwrap();
    collect(Source::Antigravity, &moved, &mut store);
    collect(Source::OpenCode, &db, &mut store);
    let reader =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    for (source, expected, known) in [(Source::Antigravity, 2, 1), (Source::OpenCode, 3, 2)] {
        let totals = reader.query_row(
            "SELECT count(*),count(session_key),count(directory_key),count(*) FILTER(WHERE session_key=?2)
             FROM usage_events LEFT JOIN event_attribution USING(source,event_key) WHERE source=?1",
            params![source.id(),fingerprint(source,"session","same")], |row|
                Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?))
        ).unwrap();
        assert_eq!(totals, (expected, known, 0, known));
    }
}

#[test]
fn antigravity_step_scope_survives_moves_into_and_out_of_the_standard_layout() {
    for into_standard in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("usage.sqlite3");
        let folder = root.path().join("合成 会话/.system_generated/logs");
        std::fs::create_dir_all(&folder).unwrap();
        let standard = folder.join("transcript_full.jsonl");
        let flat = root.path().join("transcript_full.jsonl");
        let (first, second) = if into_standard {
            (flat, standard)
        } else {
            (standard, flat)
        };
        write_at(&first, &anonymous_step(1), 1);
        if file_id(&File::open(&first).unwrap()).is_none() {
            return;
        }
        {
            let mut store = Store::open(&database).unwrap();
            collect(Source::Antigravity, &first, &mut store);
        }
        std::fs::rename(&first, &second).unwrap();
        write_at(
            &second,
            &format!("{}{}", anonymous_step(1), anonymous_step(2)),
            2,
        );
        let mut store = Store::open(&database).unwrap();
        collect(Source::Antigravity, &second, &mut store);
        let totals = report(&store, Source::Antigravity).totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
        // A prefix rewrite must not cause a session vocabulary change either.
        write_at(
            &second,
            &format!("\n{}{}", anonymous_step(1), anonymous_step(2)),
            3,
        );
        collect(Source::Antigravity, &second, &mut store);
        assert_eq!(report(&store, Source::Antigravity).totals.total, Some(30));
    }
}

#[test]
fn antigravity_upgrade_matches_earlier_revisions_only_within_the_verified_prefix() {
    let work = tempfile::tempdir().unwrap();
    let database = work.path().join("usage.sqlite3");
    let path = work.path().join("transcript_full.jsonl");
    let source = Source::Antigravity;
    let mut store = Store::open(&database).unwrap();
    let key = file_key(source, &path);
    let mut log = String::new();
    for n in 1..=3 {
        log.push_str(&anonymous_step(n));
        write_at(&path, &log, n);
        let mut file = File::open(&path).unwrap();
        let offset = log.len() as u64;
        let state = LogState {
            prefix: Fingerprint::default().through(&mut file, offset).unwrap(),
            ..LogState::default()
        };
        let cursor = Cursor {
            offset,
            state: format!("jsonl-v1:{}", serde_json::to_string(&state).unwrap()),
            guard: format!("snapshot:{}", archive_stamp(&file).unwrap()),
        };
        let event = UsageEvent {
            source,
            key: format!("step:15:transcript_full:{n}"),
            timestamp: date_time(&format!("2026-07-0{n}T11:00:00Z")).unwrap(),
            tokens: disjoint_tokens(Some(10 * n - 2), Some(2), Some(0), 0).unwrap(),
            model: Some("synthetic".to_string()),
            recorded_cost: None,
            revision: Some(revision_for_file(&file).unwrap()),
        };
        // The third row belongs to an unrelated old source and has the same
        // fields as a step appended only after this file's last old cursor.
        if n == 3 {
            let mut other = event;
            other.revision = Some(1_781_000_002_000_000);
            store
                .apply_batch("other", &Cursor::default(), &[other])
                .unwrap();
        } else {
            store.apply_batch(&key, &cursor, &[event]).unwrap();
        }
    }
    drop(store);
    for _ in 0..2 {
        let mut store = Store::open(&database).unwrap();
        collect(source, &path, &mut store);
        let totals = report(&store, source).totals;
        assert_eq!((totals.records, totals.total), (4, Some(90)));
        let keys = Connection::open(&database)
            .unwrap()
            .prepare("SELECT event_key FROM usage_events WHERE event_key LIKE 'step:%'")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(keys, ["step:15:transcript_full:3"]);
    }
}

#[test]
fn gemini_same_stamp_interior_edits_invalidate_the_saved_projection() {
    let root = tempfile::tempdir().unwrap();
    for ext in ["jsonl", "json"] {
        let mut store = Store::open(&root.path().join(format!("usage-{ext}.db"))).unwrap();
        let path = root.path().join(format!("session-interior.{ext}"));
        let a = gemini_message("first", 10);
        let b = gemini_message("last", 10);
        let gap = " ".repeat(1400);
        for input in [10, 20] {
            let middle = gemini_message("middle", input);
            let text = if ext == "jsonl" {
                format!("{a}\n{gap}{middle}\n{gap}{b}\n")
            } else {
                format!("{{\"messages\":[{a},{gap}{middle},{gap}{b}]}}")
            };
            write_at(&path, &text, 1);
            collect(Source::Gemini, &path, &mut store);
            assert_eq!(
                report(&store, Source::Gemini).totals.total,
                Some(50 + input)
            );
        }
    }
}

#[test]
fn gemini_skips_the_whole_checkpoint_when_a_usage_record_is_invalid() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-broken.jsonl");
    for (field, value) in [
        ("id", json!("")),
        ("timestamp", json!("broken")),
        ("tokens", json!({"input":2,"cached":10})),
    ] {
        let mut store = Store::open(&work.path().join(format!("{field}.db"))).unwrap();
        let mut bad = gemini_message("broken", 1);
        bad[field] = value;
        let checkpoint = json!({"$set":{"messages":[gemini_message("partial",1), bad]}});
        let next = gemini_message("good", 5);
        write_at(&path, &format!("{checkpoint}\n{next}\n"), 1);
        let stats = collect(Source::Gemini, &path, &mut store);
        let totals = report(&store, Source::Gemini).totals;
        assert_eq!(
            (stats.skipped, totals.records, totals.total),
            (1, 1, Some(15))
        );
    }
}

#[test]
fn gemini_upgrades_path_observations_before_a_later_move() {
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("usage.sqlite3");
    let old = work.path().join("session-old.jsonl");
    let moved = work.path().join("session-moved.jsonl");
    let current = work.path().join("new.jsonl");
    let stale = format!("{}\n", gemini_message("shared", 100));
    write_at(&old, &stale, 1);
    let Some(id) = file_id(&File::open(&old).unwrap()) else {
        return;
    };
    let source = Source::Gemini;
    let old_key = file_key(source, &old);
    let key = jsonl_key(source, &old, Some(&id));
    let mut store = Store::open(&db).unwrap();
    collect(source, &old, &mut store);
    write_at(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
    collect(source, &current, &mut store);
    let conn = Connection::open(&db).unwrap();
    conn.execute("DELETE FROM gemini_locations", []).unwrap();
    conn.execute(
        "UPDATE gemini_observations SET cursor_key=?1 WHERE cursor_key=?2",
        params![old_key, key],
    )
    .unwrap();
    conn.execute("UPDATE sync_cursors SET cursor_key=?1,state='jsonl-v1:'||json_remove(substr(state,10),'$.file_identity') WHERE cursor_key=?2",params![old_key,key]).unwrap();
    drop(conn);
    assert_eq!(collect(source, &old, &mut store).changes, 0);
    assert!(store.cursor(&old_key).unwrap().is_none());
    assert!(store.cursor(&key).unwrap().is_some());
    std::fs::rename(&old, &moved).unwrap();
    write_at(&moved, &format!("\n{stale}"), 3);
    assert_eq!(collect(source, &moved, &mut store).changes, 0);
    assert_eq!(report(&store, source).totals.total, Some(20));
}

#[test]
fn gemini_path_evidence_survives_atomic_replacement_and_v1_rewrite() {
    for legacy in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let db = work.path().join("usage.sqlite3");
        let old = work.path().join("session-old.jsonl");
        let current = work.path().join("session-current.jsonl");
        let stale = gemini_message("shared", 100);
        write_at(&old, &format!("{stale}\n"), 1);
        write_at(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
        let source = Source::Gemini;
        {
            let mut store = Store::open(&db).unwrap();
            collect(source, &old, &mut store);
            collect(source, &current, &mut store);
        }
        if legacy {
            let id = file_id(&File::open(&old).unwrap());
            let key = jsonl_key(source, &old, id.as_deref());
            let conn = Connection::open(&db).unwrap();
            conn.execute("DELETE FROM gemini_locations", []).unwrap();
            conn.execute(
                "UPDATE gemini_observations SET cursor_key=?1 WHERE cursor_key=?2",
                params![file_key(source, &old), key],
            )
            .unwrap();
            conn.execute("UPDATE sync_cursors SET cursor_key=?1,state='jsonl-v1:'||json_remove(substr(state,10),'$.file_identity') WHERE cursor_key=?2",params![file_key(source,&old),key]).unwrap();
            write_at(
                &old,
                &format!("\n{stale}\n{}\n", gemini_message("added", 5)),
                3,
            );
        } else {
            let tmp = work.path().join("replace.tmp");
            write_at(
                &tmp,
                &format!("{stale}\n{}\n", gemini_message("added", 5)),
                3,
            );
            std::fs::rename(tmp, &old).unwrap();
        }
        let mut store = Store::open(&db).unwrap();
        collect(source, &old, &mut store);
        collect(source, &current, &mut store);
        let totals = report(&store, source).totals;
        assert_eq!((totals.records, totals.total), (2, Some(35)));
    }
}

#[test]
fn antigravity_keeps_legacy_folder_case_and_explicit_session_spelling() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("sample/.SYSTEM_GENERATED/logs");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("transcript_full.jsonl");
    assert_eq!(antigravity::folder_session(&file), None);
    assert_eq!(
        antigravity::folder_session(Path::new(
            "sample/.system_generated/logs/transcript_full.jsonl"
        )),
        Some("sample")
    );
    let explicit = anonymous_step(1).replacen('{', "{\"session_id\":\" \",", 1);
    write_at(&file, &explicit, 1);
    let db = root.path().join("usage.sqlite3");
    let mut store = Store::open(&db).unwrap();
    collect(Source::Antigravity, &file, &mut store);
    let conn = Connection::open(&db).unwrap();
    let key: String = conn
        .query_row("SELECT event_key FROM usage_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(key, "step:1: :1");
}

#[test]
fn gemini_moved_copy_does_not_inherit_the_replacement_files_revisions() {
    for replace_first in [true, false] {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("session-a.jsonl");
        let moved = work.path().join("session-b.jsonl");
        let db = work.path().join("usage.sqlite3");
        let stale = gemini_message("shared", 100);
        write_at(&path, &format!("{stale}\n"), 1);
        if file_id(&File::open(&path).unwrap()).is_none() {
            return;
        }
        let source = Source::Gemini;
        {
            let mut store = Store::open(&db).unwrap();
            collect(source, &path, &mut store);
        }
        std::fs::rename(&path, &moved).unwrap();
        write_at(&path, &format!("{}\n", gemini_message("shared", 10)), 2);
        write_at(&moved, &format!("\n{stale}\n"), 3);
        let order = if replace_first {
            [&path, &moved]
        } else {
            [&moved, &path]
        };
        for file in order {
            let mut store = Store::open(&db).unwrap();
            collect(source, file, &mut store);
        }
        let mut store = Store::open(&db).unwrap();
        collect(source, work.path(), &mut store);
        let totals = report(&store, source).totals;
        assert_eq!((totals.records, totals.total), (1, Some(20)));
    }
}

mod gemini_policy;
pub(super) mod incremental;
mod revisions;

#[test]
fn csv_preserves_cache_absence_and_reconciles_effective_samples() {
    let d = tempfile::tempdir().unwrap();
    let usage = d.path().join("usage.sqlite3");
    let path = d.path().join("log.jsonl");
    let mut store = Store::open(&usage).unwrap();
    let row = |id: &str, counts: serde_json::Value| {
        json!({"type":"gemini","id":id,"model":"gemini-3.8-flash","timestamp":"2026-12-08T20:00:01Z","tokens":counts}).to_string()
    };
    let text = format!(
        "{}\n{}\n{}\n",
        row("a", json!({"input":100,"output":1,"cached":50})),
        row("b", json!({"input":900,"output":1})),
        row("c", json!({"input":10,"output":1,"cached":0}))
    );
    write_at(&path, &text, 1);
    let stats = collect(Source::Gemini, &path, &mut store);
    assert_eq!(stats.skipped, 0);
    store.refresh_rollups().unwrap();
    let q = Query::default();
    let reader = crate::store::ReportReader::open(&usage).unwrap();
    let (version, report) = reader
        .report_interruptible(&q, false, || false)
        .unwrap()
        .unwrap();
    assert_eq!(report.totals.cache_sample.input, 110);
    let csv = d.path().join("out.csv");
    crate::store::export::csv(&usage, &csv, &q, version, Some(false)).unwrap();
    let body = std::fs::read_to_string(csv).unwrap();
    let mut cells = std::collections::BTreeMap::new();
    for line in body.lines().skip(1) {
        let fields = line.split(',').collect::<Vec<_>>();
        cells.insert(fields[9], fields[13]);
    }
    assert_eq!(cells["100"], "50");
    assert_eq!(cells["10"], "0");
    assert_eq!(
        cells["900"], "",
        "an unreported count must remain distinguishable from explicit zero"
    );
    let path = d.path().join("汇总 导出.csv");
    assert_eq!(
        crate::store::export::csv(&usage, &path, &q, version, None).unwrap(),
        1
    );
    let summary = std::fs::read_to_string(path).unwrap();
    let columns = summary
        .lines()
        .nth(1)
        .unwrap()
        .split(',')
        .collect::<Vec<_>>();
    // The raw aggregate contains 1,010 input tokens but only 110 have a
    // measured read count. Both known hits and explicit misses contribute.
    assert_eq!(columns[9], "1010");
    assert_eq!(&columns[29..], &["110", "50", "2"]);
    assert_eq!(report.totals.cache_sample.read, 50);
    assert_eq!(report.totals.cache_sample.records, 2);
}

#[test]
fn opencode_equal_revision_preserves_explicit_misses() {
    check_cache_order(Source::OpenCode);
}
#[test]
fn antigravity_equal_revision_preserves_explicit_misses() {
    check_cache_order(Source::Antigravity);
}
fn check_cache_order(source: Source) {
    let d = tempfile::tempdir().unwrap();
    let mut samples = vec![];
    let filename = if source == Source::OpenCode {
        "message.json"
    } else {
        "transcript_full.jsonl"
    };
    let make = |folder: &str, id: u64, read: Option<u64>, input: u64| {
        let dir = d.path().join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(filename);
        let mut msg = if source == Source::OpenCode {
            json!({"id":format!("message-{id}"),"sessionID":"s","role":"assistant","modelID":"gpt-5.4","time":{"created":1000,"completed":2000},"tokens":{"input":input,"output":1}})
        } else {
            json!({"type":"PLANNER_RESPONSE","status":"DONE","session_id":"s","step_index":id,"created_at":"2026-07-01T11:00:00Z","input_tokens":input,"output_tokens":1,"model":"gpt-5.4"})
        };
        if let Some(read) = read {
            if source == Source::OpenCode {
                msg["tokens"]["cache"] = json!({"read":read});
            } else {
                msg["cache_read_tokens"] = json!(read);
            }
        }
        write_at(&path, &format!("{msg}\n"), 1);
        path
    };
    let hit = make("hit", 1, Some(50), 50);
    let missing = make("omitted", 2, None, 900);
    let explicit = make("zero", 2, Some(0), 900);
    for paths in [[&hit, &missing, &explicit], [&hit, &explicit, &missing]] {
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        for p in paths {
            let st = collect(source, p, &mut store);
            assert_eq!((st.skipped, st.io_errors), (0, 0));
        }
        let total = report(&store, source).totals;
        store.refresh_rollups().unwrap();
        assert_eq!(total, report(&store, source).totals);
        samples.push(total.cache_sample);
        assert_eq!(total.records, 2);
        assert_eq!(total.total, Some(1002));
        assert_eq!(total.estimated_usd, Some(2_417_500_000));
        assert_eq!(
            total.cache_sample,
            crate::domain::CacheSample {
                input: 1000,
                read: 50,
                records: 2
            }
        );
        let another = make("weaker", 2, None, 900);
        assert_eq!(collect(source, &another, &mut store).changes, 0);
        assert_eq!(store.refresh_rollups().unwrap(), 0);
    }
    assert_eq!(samples[0], samples[1]);
}
