use std::io::Write;

use super::*;
use crate::domain::Query;

mod checkpoints;
mod claude_pending;
mod claude_replay;
mod codex_archives;
mod codex_inference;
mod codex_long_lines;
mod codex_revisions;
mod session_names;

fn claude(id: &str, input: u64) -> String {
    format!(
        r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"id":"{id}","model":"claude-test","usage":{{"input_tokens":{input},"output_tokens":7,"cache_read_input_tokens":10,"cache_creation_input_tokens":0}}}}}}"#
    )
}

fn codex(at: u64, input: u64) -> String {
    format!(
        r#"{{"type":"token_usage_record","timestamp":"2026-12-02T03:00:{at:02}Z","payload":{{"model":"gpt-5.4","usage":{{"input_tokens":{input},"output_tokens":7}}}}}}"#
    )
}

fn codex_input(at: u64, input: u64) -> String {
    codex(at, input).replace(r#""output_tokens":7"#, r#""output_tokens":0"#)
}

fn archive(data: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn absent_sources(root: &Path) -> SourcePaths {
    let absent = root.join("absent").display().to_string();
    SourcePaths {
        claude: absent.clone(),
        codex: absent.clone(),
        opencode: absent.clone(),
        gemini: absent.clone(),
        antigravity: absent,
    }
}

fn claude_paths(root: &Path, input: &Path) -> SourcePaths {
    SourcePaths {
        claude: input.display().to_string(),
        ..absent_sources(root)
    }
}

fn codex_paths(root: &Path, input: &Path) -> SourcePaths {
    SourcePaths {
        codex: input.display().to_string(),
        ..absent_sources(root)
    }
}

fn replace_claude_log(path: &Path, body: &str, revision: u64) {
    fs::write(path, body).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_760_000_000 + revision))
        .unwrap();
}

#[test]
fn legacy_rollout_cursors_recheck_skips_without_republishing_usage() {
    for (source, name, line) in [
        (Source::Claude, "合成 文件.jsonl", claude("one", 10)),
        (Source::Codex, "合成 文件.jsonl", codex(1, 10)),
        (Source::Codex, "合成 文件.jsonl.zst", codex(1, 10)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        let paths = if source == Source::Claude {
            claude_paths(dir.path(), &path)
        } else {
            codex_paths(dir.path(), &path)
        };
        let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
        let input = format!("{line}\n{{bad}}\n");
        fs::write(
            &path,
            if name.ends_with(".zst") {
                archive(input.as_bytes())
            } else {
                input.into_bytes()
            },
        )
        .unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let key = file_key(source, &path);
        let mut cursor = store.cursor(&key).unwrap().unwrap();
        let prefix = rollout_cursor_prefix(source);
        let mut legacy: serde_json::Value =
            serde_json::from_str(cursor.state.strip_prefix(prefix).unwrap()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("prefix_skipped")
            .unwrap();
        cursor.state = format!("{prefix}{legacy}");
        store.apply_batch(&key, &cursor, &[]).unwrap();
        for full in [false, true] {
            let stats = synchronize_with_verification(&mut store, &paths, full, |_, _| {}).unwrap();
            let row = stats.iter().find(|s| s.files == 1).unwrap();
            assert_eq!(
                (row.skipped, row.io_errors, row.changes),
                (0, 0, 0),
                "{source:?} {name}"
            );
            assert!(row.reused_skips, "{source:?} {name}");
            assert!(
                store
                    .cursor(&key)
                    .unwrap()
                    .unwrap()
                    .state
                    .contains("\"prefix_skipped\":true")
            );
        }
        if name.ends_with(".jsonl") {
            // The corrected record can cross the old checkpoint boundary.
            store.apply_batch(&key, &cursor, &[]).unwrap();
            fs::write(&path, format!("{line}\n{{\"type\":\"user\"}}\n")).unwrap();
            let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert!(stats.iter().all(SourceStats::clean), "{source:?} {name}");
        }
    }
}

#[test]
fn opencode_prefetch_rejects_stale_results_and_never_commits_a_partial_batch() {
    use crate::domain::Source;
    use rusqlite::{Connection, params};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("并发 上游.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
      CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
    let body = |input| {
        serde_json::json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":input,"output":1}}).to_string()
    };
    db.execute(
        "INSERT INTO message VALUES('first','s',1000,2000,?1)",
        [body(10)],
    )
    .unwrap();
    let mut paths = absent_sources(dir.path());
    paths.opencode = path.display().to_string();
    let usage = dir.path().join("用量.db");
    let mut store = Store::open(&usage).unwrap();
    let mut cache = SyncCache::default();
    let scan = |store: &mut Store, cache: &mut SyncCache| {
        let stats = synchronize_cached(store, &paths, false, cache, |_, _| {}).unwrap();
        assert_eq!((stats[2].skipped, stats[2].io_errors), (0, 0));
        stats[2].changes
    };
    assert_eq!(scan(&mut store, &mut cache), 1);
    let read = |store: &Store, cache: &mut SyncCache, full| {
        std::thread::scope(|scope| {
            native::opencode::prefetch(scope, &paths.opencode, store, &mut cache.opencode, full)
                .unwrap()
                .unwrap()
                .join()
                .unwrap()
        })
    };
    let key = file_key(Source::OpenCode, &path);
    let initial = store.cursor(&key).unwrap();
    db.execute("UPDATE message SET data=?1", [body(15)])
        .unwrap();
    let prepared = read(&store, &mut cache, false).unwrap();
    db.execute("UPDATE message SET data=?1", [body(23)])
        .unwrap();
    assert!(
        !prepared
            .apply(
                &paths.opencode,
                &mut store,
                &mut SourceStats::default(),
                &mut cache.opencode
            )
            .unwrap()
    );
    assert_eq!(store.cursor(&key).unwrap(), initial);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(11)
    );
    assert_eq!(scan(&mut store, &mut cache), 1);
    let prior = store.cursor(&key).unwrap();
    // A refreshed cursor can have exactly the same offset and guard.
    let prepared = read(&store, &mut cache, true).unwrap();
    let mut newer = prior.clone().unwrap();
    newer.state.push_str("-changed");
    store.apply_batch(&key, &newer, &[]).unwrap();
    assert!(
        !prepared
            .apply(
                &paths.opencode,
                &mut store,
                &mut SourceStats::default(),
                &mut cache.opencode,
            )
            .unwrap()
    );
    assert_eq!(store.cursor(&key).unwrap(), Some(newer));
    store
        .apply_batch(&key, prior.as_ref().unwrap(), &[])
        .unwrap();
    db.execute(
        "WITH RECURSIVE n(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
        INSERT INTO message SELECT printf('new%04d',i),'s',1000,2000,?2 FROM n",
        params![(BATCH_EVENTS + 1) as i64, body(3)],
    )
    .unwrap();
    assert!(read(&store, &mut cache, false).is_none());
    // Full checks can stage multiple chunks, but a failure on the last
    // cursor must leave the first chunk and the old receipt untouched.
    let staged = read(&store, &mut cache, true).unwrap();
    let inspect = Connection::open(&usage).unwrap();
    inspect
        .execute_batch(
            "CREATE TRIGGER fail_full BEFORE UPDATE ON sync_cursors
        BEGIN SELECT RAISE(ABORT,'synthetic interruption'); END;",
        )
        .unwrap();
    assert!(
        staged
            .apply(
                &paths.opencode,
                &mut store,
                &mut SourceStats::default(),
                &mut cache.opencode
            )
            .is_err()
    );
    inspect.execute_batch("DROP TRIGGER fail_full").unwrap();
    assert_eq!(store.cursor(&key).unwrap(), prior);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(24)
    );
    // Cancelling after prefetch must also roll back the spooled chunks.
    let staged = read(&store, &mut cache, true).unwrap();
    store.set_sync_cancellation(Some(std::sync::Arc::new(std::sync::Mutex::new(true))));
    let interrupted = staged
        .apply(
            &paths.opencode,
            &mut store,
            &mut SourceStats::default(),
            &mut cache.opencode,
        )
        .unwrap_err();
    assert_eq!(
        interrupted.sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    store.set_sync_cancellation(None);
    assert_eq!(store.cursor(&key).unwrap(), prior);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(24)
    );
    let checked = synchronize_cached(&mut store, &paths, true, &mut cache, |_, _| {}).unwrap();
    assert_eq!(checked[2].changes, BATCH_EVENTS + 1);
    assert_eq!(scan(&mut store, &mut cache), 0);
    let report = store.report(&Query::default()).unwrap();
    assert_eq!(
        report.totals.total,
        Some(24 + 4 * (BATCH_EVENTS + 1) as u64)
    );
    let mut clean = Store::open(Path::new(":memory:")).unwrap();
    synchronize_with_verification(&mut clean, &paths, true, |_, _| {}).unwrap();
    assert_eq!(report, clean.report(&Query::default()).unwrap());

    // Taking one replica offline must not hide an unresolved disagreement
    // during an unchanged incremental read or the staged full pass.
    let replica = dir.path().join("副本.db");
    let other = Connection::open(&replica).unwrap();
    other.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
    other
        .execute(
            "INSERT INTO message VALUES('first','s',1000,2000,?1)",
            [body(5)],
        )
        .unwrap();
    let side = SourcePaths {
        opencode: replica.display().to_string(),
        ..absent_sources(dir.path())
    };
    let conflict = synchronize_cached(&mut store, &side, false, &mut cache, |_, _| {}).unwrap();
    assert_eq!(conflict[2].conflicts, 1);
    for full in [false, true] {
        let recheck = synchronize_cached(&mut store, &paths, full, &mut cache, |_, _| {}).unwrap();
        assert_eq!(recheck[2].conflicts, 1);
        assert_eq!(store.report(&Query::default()).unwrap(), report);
    }
}

#[test]
fn codex_fork_origins_are_stable_across_orders_and_missing_response_ids() {
    use serde_json::json;

    let orders = [
        ["A", "B", "C", "D"],
        ["A", "C", "B", "D"],
        ["B", "A", "C", "D"],
        ["B", "C", "A", "D"],
        ["C", "A", "B", "D"],
        ["C", "B", "A", "D"],
    ];
    for (order, mask) in orders
        .into_iter()
        .flat_map(|order| (0..8).map(move |mask| (order, mask)))
    {
        let with_id = [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, true];
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("litetoken.sqlite3");
        for thread in order {
            let index = (thread.as_bytes()[0] - b'A') as usize;
            let mut meta = json!({"type":"session_meta","payload":{"id":thread}});
            if let Some((parent, cutoff)) = match thread {
                "B" => Some(("A", 5)),
                "C" => Some(("B", 8)),
                _ => None,
            } {
                meta["payload"]["history_base"] = json!({
                    "thread_id":parent,"end_ordinal_exclusive":cutoff
                });
                if with_id[index] || thread == "C" {
                    meta["payload"]["forked_from_id"] = json!(parent);
                    meta["payload"]["forked_from_ordinal_exclusive"] = json!(cutoff);
                }
            }
            let usage = |ordinal, input, id| {
                let mut row = json!({
                    "type":"token_usage_record","ordinal":ordinal,
                    "timestamp":"2026-12-02T03:00:01Z",
                    "payload":{"model":"gpt-5.4","usage":{"input_tokens":input,"output_tokens":0}}
                });
                if with_id[index] {
                    row["payload"]["response_id"] = json!(id);
                }
                row
            };
            let log = temp.path().join(format!("{thread}.jsonl"));
            let mut contents = format!("{meta}\n{}\n", usage(4, 10, "shared"));
            if thread == "B" || thread == "C" {
                contents.push_str(&format!("{}\n", usage(7, 15, "second")));
            }
            fs::write(&log, contents).unwrap();
            let paths = codex_paths(temp.path(), &log);
            synchronize(&mut Store::open(&database).unwrap(), &paths, |_, _| {}).unwrap();
        }
        let mut store = Store::open(&database).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (3, Some(35)),
            "{order:?} {with_id:?}"
        );
        let paths = codex_paths(temp.path(), temp.path());
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn codex_inherited_response_is_counted_once_without_the_parent_file() {
    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("child.jsonl");
    let response = r#"{"type":"token_usage_record","ordinal":4,"timestamp":"2026-12-02T03:00:00Z","payload":{"model":"gpt-5.4","response_id":"same","usage":{"input_tokens":7,"output_tokens":3,"cached_input_tokens":0}}}"#;
    let metadata = r#"{"type":"session_meta","ordinal":5,"payload":{"id":"child","forked_from_id":"parent","forked_from_ordinal_exclusive":5,"history_base":{"thread_id":"parent","end_ordinal_exclusive":5}}}"#;
    fs::write(&child, format!("{metadata}\n{response}\n")).unwrap();
    let paths = codex_paths(temp.path(), &child);
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (1, Some(10)));

    let mut fresh = Store::open(&temp.path().join("child-only.sqlite3")).unwrap();
    synchronize(&mut fresh, &paths, |_, _| {}).unwrap();
    assert_eq!(
        fresh.report(&Query::default()).unwrap().totals.total,
        Some(10)
    );
}

#[test]
fn incremental_sync_retries_tail_and_handles_truncation_in_unicode_path() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("合成 会话");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("会话 一.jsonl");
    let codex = temp.path().join("absent");
    let paths = SourcePaths {
        claude: dir.display().to_string(),
        codex: codex.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let first = claude("one", 11);
    let second = claude("two", 20);
    let split = second.len() / 2;
    fs::write(&path, format!("{first}\n{{broken}}\n{}", &second[..split])).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[0].changes, 1);
    assert_eq!(stats[0].skipped, 1);
    assert!(!stats[1].found);
    let retry = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(retry[0].changes, 0);
    assert_eq!(retry[0].skipped, 0);

    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(writer, "{}", &second[split..]).unwrap();
    drop(writer);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(65)
    );

    fs::write(&path, format!("{first}\n{}\n", claude("three", 30))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let total = store.report(&Query::default()).unwrap().totals;
    assert_eq!(total.records, 3);
    assert_eq!(total.total, Some(112));
}

#[test]
fn a_long_line_is_skipped_once_with_a_bounded_buffer() {
    let mut bytes = vec![b'x'; MAX_LINE + 10];
    bytes.extend_from_slice(b"\nnext\npartial");
    let mut input = BufReader::with_capacity(1024, bytes.as_slice());
    let mut line = Vec::new();
    let first = read_line(&mut input, &mut line, bytes.len() as u64)
        .unwrap()
        .unwrap();
    assert_eq!(first, (MAX_LINE as u64 + 11, true));
    assert!(line.len() <= MAX_LINE);
    let remaining = bytes.len() as u64 - first.0;
    assert_eq!(
        read_line(&mut input, &mut line, remaining).unwrap(),
        Some((5, false))
    );
    assert_eq!(line, b"next\n");
    assert_eq!(
        read_line(&mut input, &mut line, remaining - 5).unwrap(),
        None
    );
}
