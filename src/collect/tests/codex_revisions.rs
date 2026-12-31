use super::*;
use crate::domain::Totals;
use crate::store::backup;
use rusqlite::Connection;
use serde_json::{Value, json};

mod pricing;
mod snapshots;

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
    let paths = codex_paths(dir, dir);
    let mut store = Store::open(db).unwrap();
    let stats = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    assert_eq!(stats[1].io_errors, 0);
    (
        store.report(&Query::default()).unwrap().totals,
        stats[1].conflicts,
    )
}

#[test]
fn archived_middle_correction_with_unchanged_edges_and_mtime_is_counted_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("验收.db");
    let log = dir.path().join("跨日 归档.jsonl.zst");
    let filler = (0..3500)
        .map(|n| format!("{:x}", hash_bytes(n.to_string().as_bytes())))
        .collect::<String>();
    let padding = json!({"type":"response_item","payload":{"text":filler}});
    let start = archive(format!("{}\n{padding}\n", header("archive")).as_bytes());
    let end = archive(format!("{padding}\n").as_bytes());
    assert!(start.len() > 1024 && end.len() > 1024);
    let middle = |n| archive(format!("{}\n", snapshot("archive", "same", n)).as_bytes());
    let old = middle(99);
    let n = (10..99).find(|n| middle(*n).len() == old.len()).unwrap();
    let write_archive =
        |v: Vec<u8>| fs::write(&log, [start.as_slice(), &v, &end].concat()).unwrap();
    write_archive(old);
    let mtime = fs::metadata(&log).unwrap().modified().unwrap();
    assert_eq!(scan(&db, &log).0.total, Some(99));
    let guard = || archive_stamp(&File::open(&log).unwrap()).unwrap();
    let original = guard();
    write_archive(middle(n));
    File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(guard(), original);
    let changed = scan(&db, &log).0;
    assert_eq!((changed.records, changed.total), (1, Some(n)));
    assert_eq!(scan(&db, &log).0, changed);
    assert_eq!(scan(&dir.path().join("fresh.db"), &log).0, changed);
}

#[test]
fn interrupted_replay_still_corrects_the_remaining_responses_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("改写 重试.jsonl");
    let paths = codex_paths(dir.path(), &log);
    let prefix = |input| {
        let mut rows = format!("{}\n", header("root"));
        for n in 0..BATCH_EVENTS {
            rows.push_str(&format!("{}\n", snapshot("root", &n.to_string(), input)));
        }
        rows
    };
    let old = format!("{}{}\n", prefix(90), snapshot("root", "tail", 80));
    fs::write(&log, old).unwrap();
    assert_eq!(scan(&db, &log).0.total, Some(BATCH_EVENTS as u64 * 90 + 80));
    let prefix = prefix(10);
    fs::write(&log, format!("{prefix}{}\n", snapshot("root", "tail", 20))).unwrap();

    let mut store = Store::open(&db).unwrap();
    let connection = Connection::open(&db).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER interrupt_tail BEFORE UPDATE ON sync_cursors
         WHEN NEW.byte_offset > {} BEGIN SELECT RAISE(ABORT,'synthetic interruption'); END;",
            prefix.len()
        ))
        .unwrap();
    assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
    let cursor = store
        .cursor(&file_key(Source::Codex, &log))
        .unwrap()
        .unwrap();
    assert_eq!(cursor.offset, prefix.len() as u64);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(BATCH_EVENTS as u64 * 10 + 80)
    );
    drop(store);
    connection
        .execute_batch("DROP TRIGGER interrupt_tail")
        .unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{}",
        snapshot("root", "new", 3)
    )
    .unwrap();
    let totals = scan(&db, &log).0;
    assert_eq!(totals.total, Some(BATCH_EVENTS as u64 * 10 + 20 + 3));
    assert_eq!(totals, scan(&dir.path().join("clean.db"), &log).0);
    assert_eq!(totals, scan(&db, &log).0);
}

#[test]
fn interleaved_threads_keep_their_models_and_count_replayed_snapshots_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("父 会话.jsonl");
    let mut child = snapshot("child", "c1", 10);
    child["payload"]["info"]["model"] = json!("gpt-5-mini");
    let local = snapshot("parent", "p1", 20);
    let head = header("parent");
    fs::write(&log, format!("{head}\n{child}\n{local}\n")).unwrap();
    let totals = scan(&db, dir.path()).0;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{child}"
    )
    .unwrap();
    assert_eq!(scan(&db, dir.path()).0, totals);
    let db = Connection::open(&db).unwrap();
    let model: String = db
        .query_row(
            "SELECT model FROM usage_events WHERE event_key='response:6:parent:p1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(model, "gpt-5");
}

#[test]
fn numbered_and_unnumbered_copies_keep_one_complete_response_in_either_order() {
    let header = header("root");
    let mut partial = json!({"type":"token_usage_record", "timestamp":TIME,
        "payload":{"response_id":"one","usage":{"input_tokens":10,"output_tokens":0}}});
    let mut complete = partial.clone();
    complete["payload"]["usage"]["input_tokens"] = json!(20);
    partial["ordinal"] = json!(1);
    for pair in [[&complete, &partial], [&partial, &complete]] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let log = dir.path().join("合成 会话.jsonl");
        fs::write(&log, format!("{header}\n{}\n", pair[0])).unwrap();
        scan(&db, &log);
        for item in [pair[1], &partial] {
            writeln!(
                fs::OpenOptions::new().append(true).open(&log).unwrap(),
                "{item}"
            )
            .unwrap();
            let totals = scan(&db, &log).0;
            assert_eq!((totals.records, totals.total), (1, Some(20)));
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
        "state='codex-v1:invalid'",
        "state='codex-v1:{}'",
        "byte_offset=byte_offset+1",
        "state=replace(state,'codex-v1:', 'claude-v1:')",
        "state='codex-v1:'||json_remove(substr(state,10),'$.verified')",
        "state=replace(state,'codex-v1:', 'other:')",
        "state='codex-v1:'||json_set(substr(state,10),'$.verified.responses.foreign',json('[\"invalid\"]'))",
        "state='codex-v1:'||json_set(substr(state,10),'$.verified.responses.origin','')",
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
    conn.execute_batch("UPDATE sync_cursors SET state='codex-v1:invalid'")
        .unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{}",
        snapshot("verified", "m", 10)
    )
    .unwrap();
    let paths = codex_paths(dir.path(), &log);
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

fn response(thread: &str, ordinal: Option<u64>) -> Value {
    json!({"type":"token_usage_record","timestamp":TIME,"ordinal":ordinal,
        "payload":{"thread_id":thread,"response_id":"r","model":"gpt-5.4",
            "usage":{"input_tokens":10,"output_tokens":1,"cached_input_tokens":0}}})
}

fn hint(id: &str, input: u64) -> Value {
    let mut row = snapshot("root", id, input);
    row["payload"]["thread_id"] = Value::Null;
    row["payload"]["info"]["model"] = json!("gpt-5.4");
    row["payload"]["info"]["last_token_usage"]["output_tokens"] = json!(1);
    row
}

fn append(log: &Path, rows: &[Value]) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
}

#[test]
fn cached_response_lookup_rechecks_new_and_offline_peers() {
    for ordinal in [None, Some(7)] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let a = dir.path().join("a.jsonl");
        let b = dir.path().join("b.jsonl");
        let paths = codex_paths(dir.path(), dir.path());
        let mut store = Store::open(&db).unwrap();
        let mut cache = SyncCache::default();
        let mut check = |total| {
            let stats =
                synchronize_cached(&mut store, &paths, false, &mut cache, |_, _| {}).unwrap();
            assert_eq!((stats[1].io_errors, stats[1].conflicts), (0, 0));
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (2, Some(total)),
                "{ordinal:?}"
            );
        };
        let mut other = response("root", None);
        other["payload"]["response_id"] = json!("warm");
        append(&a, &[header("root"), other, hint("r", 1000)]);
        check(1012);
        check(1012);
        fs::rename(&a, a.with_extension("offline")).unwrap();
        append(&b, &[header("root"), response("root", ordinal)]);
        check(22);
        fs::rename(a.with_extension("offline"), &a).unwrap();
        append(&a, &[hint("r", 5000)]);
        check(22);
        assert_eq!(scan(&db, dir.path()).0.total, Some(22));
    }
}

#[test]
fn response_snapshots_cannot_raise_counts_across_restarts_or_files() {
    for ordinal in [None, Some(7)] {
        for separate in [false, true] {
            for reverse in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let db = dir.path().join("usage.db");
                let a = dir.path().join("主 日志.jsonl");
                let b = dir.path().join("快照.jsonl");
                let target = if separate { &b } else { &a };
                let main = [response("root", ordinal), hint("r", 10)];
                let mut duplicate = [hint("r", 1000)];
                duplicate[0]["payload"]["info"]["model"] = json!("gpt-5.5");
                append(&a, &[header("root")]);
                if separate {
                    append(&b, &[header("root")]);
                }
                if reverse {
                    append(target, &duplicate);
                    assert_eq!(scan(&db, dir.path()).0.total, Some(1001));
                    append(&a, &main);
                } else {
                    append(&a, &main);
                    assert_eq!(scan(&db, dir.path()).0.total, Some(11));
                    append(target, &duplicate);
                }
                for _ in 0..2 {
                    let (totals, conflicts) = scan(&db, dir.path());
                    assert_eq!(
                        (totals.records, totals.total, conflicts),
                        (1, Some(11), 0),
                        "ordinal={ordinal:?} separate={separate} reverse={reverse}"
                    );
                }
                let model: String = Connection::open(&db)
                    .unwrap()
                    .query_row(
                        "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(model, "gpt-5.4");
                append(target, &[hint("other", 4), hint("r", 2000)]);
                let totals = scan(&db, dir.path()).0;
                assert_eq!((totals.records, totals.total), (2, Some(16)));
                assert_eq!(scan(&dir.path().join("cold.db"), dir.path()).0, totals);
            }
        }
    }
}

#[test]
fn response_snapshots_do_not_consume_foreign_candidates() {
    for local in [false, true] {
        for split in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("usage.db");
            let log = dir.path().join("会话.jsonl");
            append(
                &log,
                &[
                    header("root"),
                    response(if local { "root" } else { "b" }, None),
                    response("c", None),
                ],
            );
            let initial = scan(&db, &log).0;
            assert_eq!((initial.records, initial.total), (2, Some(22)));
            for _ in 0..3 {
                append(&log, &[hint("r", 10)]);
                if split {
                    assert_eq!(scan(&db, &log).0, initial);
                }
            }
            assert_eq!(scan(&db, &log).0, initial, "local={local} split={split}");
        }
    }
}

#[test]
fn response_snapshots_at_batch_edges() {
    for padding in [0, 508, 509, 510, 511, 512] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let log = dir.path().join("批次.jsonl");
        let mut rows = vec![header("root")];
        for n in 0..padding {
            let mut pad = response("root", None);
            pad["payload"]["response_id"] = json!(format!("pad{n}"));
            pad["payload"]["usage"]["input_tokens"] = json!(1);
            rows.push(pad);
        }
        rows.extend([response("root", None), hint("r", 10), hint("r", 1000)]);
        append(&log, &rows);
        let totals = scan(&db, &log).0;
        assert_eq!(
            (totals.records, totals.total),
            (padding + 1, Some(padding * 2 + 11)),
            "padding={padding}"
        );
        assert_eq!(scan(&db, &log).0, totals);
    }
}

#[test]
fn response_snapshots_without_a_main_still_update() {
    for rewrite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let log = dir.path().join("独立 快照.jsonl");
        append(&log, &[header("root"), hint("r", 10)]);
        assert_eq!(scan(&db, &log).0.total, Some(11));
        if rewrite {
            fs::write(&log, format!("{}\n", header("root"))).unwrap();
        }
        append(&log, &[hint("r", 1000)]);
        assert_eq!(scan(&db, &log).0.total, Some(1001));
    }
}

#[test]
fn response_snapshots_with_a_shared_origin_do_not_authorize_a_reduction() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("共享.jsonl");
    append(&log, &[header("root"), hint("r", 10), hint("r", 20)]);
    assert_eq!(scan(&db, &log).0.total, Some(21));
    append(&log, &[hint("r", 30)]);
    assert_eq!(scan(&db, &log).0.total, Some(31));
    // Older shared slots recorded the role but could not account for the
    // complete projection. Restore that shape without altering usage.
    Connection::open(&db).unwrap().execute(
        "UPDATE sync_cursors SET state='codex-v1:'||json_remove(substr(state,10),'$.verified.responses.provisional')",
        [],
    ).unwrap();
    append(&log, &[response("root", None)]);
    assert_eq!(scan(&db, &log).0.total, Some(31));
    append(&log, &[hint("r", 1000)]);
    assert_eq!(scan(&db, &log).0.total, Some(31));
}

#[test]
fn late_main_replaces_only_proven_snapshot_updates() {
    // Same input and checkpoints as the legacy test above, now with the proof.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("共享.jsonl");
    append(&log, &[header("root"), hint("r", 10), hint("r", 20)]);
    assert_eq!(scan(&db, &log).0.total, Some(21));
    append(&log, &[hint("r", 30)]);
    assert_eq!(scan(&db, &log).0.total, Some(31));
    append(&log, &[response("root", None)]);
    assert_eq!(scan(&db, &log).0.total, Some(11));
    append(&log, &[hint("r", 1000)]);
    assert_eq!(scan(&db, &log).0.total, Some(11));
}

#[test]
fn response_snapshots_use_verified_legacy_slots_and_survive_restore() {
    for main in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let log = dir.path().join("旧 游标.jsonl");
        append(
            &log,
            &[
                header("root"),
                if main {
                    response("root", None)
                } else {
                    hint("r", 10)
                },
            ],
        );
        assert_eq!(scan(&db, &log).0.total, Some(11));
        Connection::open(&db).unwrap().execute(
            "UPDATE sync_cursors SET state='codex-v1:'||json_remove(substr(state,10),'$.verified.responses')", []
        ).unwrap();
        let file = dir.path().join("backup.db");
        backup::create(&db, &file).unwrap();
        append(&log, &[hint("r", 1000)]);
        let expected = if main { 11 } else { 1001 };
        assert_eq!(scan(&file, &log).0.total, Some(expected), "main={main}");
        let restored = dir.path().join("restore.db");
        backup::stage_restore(&restored, &file).unwrap();
        backup::apply_pending(&restored).unwrap();
        assert_eq!(scan(&restored, &log).0.total, Some(expected));
    }
}

#[test]
fn response_snapshots_only_follow_foreign_references_in_the_enclosing_session() {
    for reverse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let a = dir.path().join("一.jsonl");
        let b = dir.path().join("二.jsonl");
        let main = [header("root"), response("b", Some(7)), response("c", None)];
        let shadow = [header("root"), hint("r", 10)];
        if reverse {
            append(&a, &shadow);
            assert_eq!(scan(&db, dir.path()).0.total, Some(11));
            append(&b, &main);
        } else {
            append(&b, &main);
            assert_eq!(scan(&db, dir.path()).0.total, Some(22));
            append(&a, &shadow);
        }
        assert_eq!(scan(&db, dir.path()).0.total, Some(22));
        append(
            &a,
            &[snapshot("root", "r", 5), header("unrelated"), hint("r", 10)],
        );
        assert_eq!(scan(&db, dir.path()).0.total, Some(38));
    }
}

#[test]
fn response_snapshots_keep_early_and_late_slots_across_many_batches() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("万条 快照.jsonl");
    let mut file = std::io::BufWriter::new(File::create(&log).unwrap());
    writeln!(file, "{}", header("root")).unwrap();
    let count = 10_001;
    for i in 0..count {
        writeln!(file, "{}", hint(&format!("r{i}"), 20)).unwrap();
    }
    drop(file);
    let totals = scan(&db, dir.path()).0;
    assert_eq!((totals.records, totals.total), (count, Some(count * 21)));
    let primary = dir.path().join("晚到主行.jsonl");
    append(&primary, &[header("root")]);
    for id in ["r0", "r511", "r512", "r10000"] {
        let mut row = response("root", None);
        row["payload"]["response_id"] = json!(id);
        append(&primary, &[row]);
    }
    let expected = count * 21 - 4 * 10;
    assert_eq!(scan(&db, dir.path()).0.total, Some(expected));
    append(&log, &[hint("r0", 1000), hint("r1", 30)]);
    assert_eq!(scan(&db, dir.path()).0.total, Some(expected + 10));
}
