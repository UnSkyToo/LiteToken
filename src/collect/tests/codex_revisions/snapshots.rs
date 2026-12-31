use super::*;
use crate::domain::fingerprint;

fn parts(foreign: bool, ordinal: Option<u64>) -> [Vec<Value>; 3] {
    let mut main = response(if foreign { "b" } else { "root" }, ordinal);
    main["payload"]["model"] = Value::Null;
    let mut mains = vec![main];
    if foreign {
        let mut other = response("c", None);
        other["payload"]["model"] = Value::Null;
        mains.push(other);
    }
    [
        mains,
        vec![hint("r", if foreign { 10 } else { 1000 })],
        vec![hint("r", 10)],
    ]
}

fn start() -> Value {
    json!({"type":"session_meta","payload":{"id":"root","model_provider":"openai"}})
}

fn check(dir: &Path, foreign: bool, case: &str) {
    let db = dir.join("usage.db");
    let expected = if foreign {
        (2, Some(22), Some(0), 0)
    } else {
        (1, Some(11), Some(40_000_000), 0)
    };
    for _ in 0..2 {
        let (totals, conflicts) = scan(&db, dir);
        assert_eq!(
            (
                totals.records,
                totals.total,
                totals.estimated_usd,
                conflicts
            ),
            expected,
            "{case}"
        );
    }
    let conn = Connection::open(db).unwrap();
    let rows: Vec<(String, Option<String>, String)> = conn
        .prepare(
            "SELECT event_key,model,session_key FROM usage_events LEFT JOIN event_attribution
           USING(source,event_key) WHERE source='codex' ORDER BY event_key",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let sessions: &[&str] = if foreign { &["b", "c"] } else { &["root"] };
    for (thread, row) in sessions.iter().zip(rows) {
        assert_eq!(
            row,
            (
                format!("response:{}:{thread}:r", thread.len()),
                (!foreign).then(|| "gpt-5.4".to_owned()),
                fingerprint(Source::Codex, "session", thread)
            ),
            "{case}"
        );
    }
}

#[test]
fn late_main_after_multiple_snapshots_in_one_rollout() {
    for foreign in [false, true] {
        for ordinal in [None, Some(7)] {
            for padding in [0, 509, 510, 511, 512] {
                let dir = tempfile::tempdir().unwrap();
                let log = dir.path().join("后到 主行.jsonl");
                let [main, large, small] = parts(foreign, ordinal);
                let mut rows = vec![start()];
                // Each turn emits a directory observation, without adding usage.
                rows.extend((0..padding).map(
                    |_| json!({"type":"turn_context","ordinal":1,"payload":{"cwd":"C:/synthetic"}}),
                ));
                rows.extend(small);
                rows.extend(large);
                rows.extend(main);
                append(&log, &rows);
                check(
                    dir.path(),
                    foreign,
                    &format!("foreign={foreign} ordinal={ordinal:?} padding={padding}"),
                );
            }
        }
    }
}

#[test]
fn late_main_across_files_and_restarts() {
    for foreign in [true, false] {
        for order in [
            [1, 2, 0],
            [2, 1, 0],
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [2, 0, 1],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let files = parts(foreign, Some(7));
            for n in order {
                let path = dir.path().join(format!("副本 {n}.jsonl"));
                append(&path, &[start()]);
                append(&path, &files[n]);
                scan(&dir.path().join("usage.db"), dir.path());
            }
            check(
                dir.path(),
                foreign,
                &format!("foreign={foreign} order={order:?}"),
            );
        }
    }
}

#[test]
fn real_shared_high_counts_survive_snapshots_and_an_offline_writer() {
    for ordinal in [None, Some(7)] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let a = dir.path().join("A.jsonl");
        let b = dir.path().join("B.jsonl");
        let mut high = response("root", ordinal);
        high["payload"]["usage"]["input_tokens"] = json!(80);
        append(&a, &[start(), high]);
        append(&b, &[start(), response("root", None)]);
        assert_eq!(scan(&db, dir.path()).0.total, Some(81));
        fs::rename(&a, dir.path().join("A.offline")).unwrap();
        append(
            &b,
            &[hint("r", 10), hint("r", 1000), response("root", None)],
        );
        assert_eq!(scan(&db, dir.path()).0.total, Some(81));
    }
}

#[test]
fn foreign_main_does_not_retire_explicit_local_snapshots() {
    for explicit in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        for n in 0..3 {
            let mut snap = hint("r", 10);
            if n == explicit {
                snap["payload"]["thread_id"] = json!("root");
            }
            append(&dir.path().join(format!("{n}.jsonl")), &[start(), snap]);
            assert_eq!(scan(&db, dir.path()).0.total, Some(11));
        }
        append(
            &dir.path().join("main.jsonl"),
            &[start(), response("b", None), response("c", Some(7))],
        );
        let totals = scan(&db, dir.path()).0;
        assert_eq!(
            (totals.records, totals.total),
            (3, Some(33)),
            "explicit={explicit}"
        );
    }
}

#[test]
fn late_main_rollback_keeps_the_provisional_counts_and_proof() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("rollback.jsonl");
    let [main, large, small] = parts(false, Some(7));
    append(&log, &[start()]);
    append(&log, &small);
    append(&log, &large);
    assert_eq!(scan(&db, &log).0.total, Some(1001));
    let mut store = Store::open(&db).unwrap();
    let key = file_key(Source::Codex, &log);
    let prior = store.cursor(&key).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TRIGGER interrupt_main BEFORE UPDATE ON sync_cursors
        WHEN NEW.byte_offset>OLD.byte_offset BEGIN SELECT RAISE(ABORT,'synthetic interruption'); END;").unwrap();
    append(&log, &main);
    assert!(synchronize(&mut store, &codex_paths(dir.path(), &log), |_, _| {}).is_err());
    assert_eq!(store.cursor(&key).unwrap(), prior);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(1001)
    );
    drop(store);
    conn.execute_batch("DROP TRIGGER interrupt_main").unwrap();
    drop(conn);
    check(dir.path(), false, "retry");
}

#[test]
fn late_main_requires_every_counter_to_match_across_writers() {
    for unexplained_cache in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        for input in [10, 1000, 2000] {
            append(
                &dir.path().join(format!("{input}.jsonl")),
                &[start(), hint("r", input)],
            );
            assert_eq!(scan(&db, dir.path()).0.total, Some(input + 1));
        }
        if unexplained_cache {
            // Simulate a historical cache component absent from the proofs
            // while keeping the same timestamp, input, output and total.
            Connection::open(&db)
                .unwrap()
                .execute(
                    "UPDATE usage_events SET cache_read_tokens=cache_read_tokens+1
                 WHERE source='codex' AND event_key='response:4:root:r'",
                    [],
                )
                .unwrap();
        }
        append(
            &dir.path().join("main.jsonl"),
            &[start(), response("root", None)],
        );
        let totals = scan(&db, dir.path()).0;
        let expected = if unexplained_cache {
            (Some(2001), Some(1))
        } else {
            (Some(11), Some(0))
        };
        assert_eq!(
            (totals.total, totals.cache_read),
            expected,
            "unexplained={unexplained_cache}"
        );
    }
}
