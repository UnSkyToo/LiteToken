use super::*;
use crate::store::{BEFORE_BATCH, BEFORE_CHECKPOINT};

#[test]
fn checkpoint_rejects_cursor_edits_between_parsing_and_begin_immediate() {
    for field in ["state", "guard", "offset"] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("并发 写入.jsonl");
        let paths = codex_paths(dir.path(), &log);
        let db = dir.path().join("usage.db");
        let mut store = Store::open(&db).unwrap();
        fs::write(&log, format!("{}\n", codex_input(1, 11))).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let key = file_key(Source::Codex, &log);
        let mut foreign = store.cursor(&key).unwrap().unwrap();
        match field {
            "state" => foreign.state.push(' '),
            "guard" => foreign.guard.push(' '),
            _ => foreign.offset += 1,
        }
        let mut writer = Store::open(&db).unwrap();
        let changed = foreign.clone();
        let other_key = key.clone();
        BEFORE_BATCH.set(Some(Box::new(move || {
            writer.apply_batch(&other_key, &changed, &[]).unwrap();
        })));
        writeln!(
            fs::OpenOptions::new().append(true).open(&log).unwrap(),
            "{}",
            codex_input(2, 21)
        )
        .unwrap();
        let error = synchronize(&mut store, &paths, |_, _| {})
            .err()
            .expect(field);
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy),
            "{field}"
        );
        assert_eq!(store.cursor(&key).unwrap(), Some(foreign), "{field}");
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(11),
            "{field}"
        );
    }
}

#[test]
fn checkpoint_reopens_the_log_and_keeps_only_committed_history_on_replacement() {
    for source in [Source::Codex, Source::Claude] {
        for action in ["replace", "rewrite", "same_size", "append"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("轮换 合成.jsonl");
            let (paths, line) = if source == Source::Codex {
                (
                    codex_paths(dir.path(), &path),
                    codex_input as fn(u64, u64) -> String,
                )
            } else {
                (
                    claude_paths(dir.path(), &path),
                    (|id: u64, n| claude(&id.to_string(), n)) as fn(u64, u64) -> String,
                )
            };
            let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
            let scan = |store: &mut Store| {
                let stats = synchronize_with_verification(store, &paths, true, |_, _| {}).unwrap();
                assert!(stats.iter().all(SourceStats::clean), "{source:?} {action}");
                store.report(&Query::default()).unwrap().totals.records
            };
            fs::write(&path, format!("{}\n", line(1, 10))).unwrap();
            assert_eq!(scan(&mut store), 1);
            writeln!(
                fs::OpenOptions::new().append(true).open(&path).unwrap(),
                "{}",
                line(2, 20)
            )
            .unwrap();
            let log = path.clone();
            BEFORE_CHECKPOINT.set(Some(Box::new(move || {
                if action == "replace" {
                    fs::rename(&log, log.with_extension("old")).unwrap();
                }
                if action == "append" {
                    writeln!(
                        fs::OpenOptions::new().append(true).open(&log).unwrap(),
                        "{}",
                        line(3, 30)
                    )
                    .unwrap();
                } else if action == "same_size" {
                    let original = fs::metadata(&log).unwrap();
                    fs::write(&log, format!("{}\n{}\n", line(1, 10), line(3, 30))).unwrap();
                    assert_eq!(fs::metadata(&log).unwrap().len(), original.len());
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&log)
                        .unwrap()
                        .set_modified(original.modified().unwrap())
                        .unwrap();
                } else {
                    fs::write(&log, format!("{}\n", line(3, 30))).unwrap();
                }
            })));
            assert_eq!(scan(&mut store), 2, "{source:?} {action}");
            assert!(BEFORE_CHECKPOINT.take().is_none());
            let expected = if action == "append" { 3 } else { 2 };
            assert_eq!(scan(&mut store), expected, "{source:?} {action}");
            let extra = if source == Source::Claude {
                17 * expected
            } else {
                0
            };
            let total = if action == "append" { 60 } else { 40 };
            assert_eq!(
                store.report(&Query::default()).unwrap().totals.total,
                Some(total + extra),
                "{source:?} {action}"
            );
        }
    }
}

#[test]
fn checkpoint_retries_a_moving_log_only_once_and_leaves_no_partial_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("moving.jsonl");
    let paths = codex_paths(dir.path(), &path);
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    fs::write(&path, format!("{}\n", codex_input(1, 11))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let key = file_key(Source::Codex, &path);
    let prior = store.cursor(&key).unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&path).unwrap(),
        "{}",
        codex_input(2, 21)
    )
    .unwrap();
    let log = path.clone();
    BEFORE_CHECKPOINT.set(Some(Box::new(move || {
        fs::rename(&log, log.with_extension("old")).unwrap();
        fs::write(&log, format!("{}\n", codex_input(3, 31))).unwrap();
        BEFORE_CHECKPOINT.set(Some(Box::new(move || {
            fs::rename(&log, log.with_extension("other")).unwrap();
            fs::write(&log, format!("{}\n", codex_input(4, 41))).unwrap();
        })));
    })));
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!((stats[1].io_errors, stats[1].changes), (1, 0));
    assert!(BEFORE_CHECKPOINT.take().is_none());
    assert_eq!(store.cursor(&key).unwrap(), prior);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(11)
    );
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(52)
    );
}

#[test]
fn checkpoint_rechecks_opencode_after_writing_staged_and_single_batches() {
    for (count, wal, replace) in [
        (1, false, false),
        (1, true, false),
        (1, false, true),
        (BATCH_EVENTS + 2, true, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("预读 合成.db");
        let mut paths = absent_sources(dir.path());
        paths.opencode = source.display().to_string();
        let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
        let db = std::rc::Rc::new(rusqlite::Connection::open(&source).unwrap());
        if wal {
            db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                .unwrap();
        }
        db.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
            INSERT INTO message SELECT printf('id%04d',i),'s',1000,2000,'{}' FROM n",
            [count as i64],
        )
        .unwrap();
        let update = |db: &rusqlite::Connection, n: i64| {
            let body=serde_json::json!({"role":"assistant","time":{"completed":n*1000},"tokens":{"input":n,"output":1}}).to_string();
            db.execute(
                "UPDATE message SET time_updated=?1,data=?2",
                rusqlite::params![n * 1000, body],
            )
            .unwrap();
        };
        let scan = |store: &mut Store| {
            let stats = synchronize_with_verification(store, &paths, true, |_, _| {}).unwrap();
            assert!(stats[2].clean());
            store.report(&Query::default()).unwrap().totals.total
        };
        update(&db, 10);
        assert_eq!(scan(&mut store), Some(count as u64 * 11));
        update(&db, 20);
        if replace {
            drop(db);
            let replacement = dir.path().join("replacement.db");
            fs::copy(&source, &replacement).unwrap();
            update(&rusqlite::Connection::open(&replacement).unwrap(), 30);
            BEFORE_CHECKPOINT.set(Some(Box::new(move || {
                fs::rename(&source, source.with_extension("old")).unwrap();
                fs::rename(replacement, source).unwrap();
            })));
        } else {
            let writer = db.clone();
            BEFORE_CHECKPOINT.set(Some(Box::new(move || update(&writer, 30))));
        }
        assert_eq!(
            scan(&mut store),
            Some(count as u64 * 31),
            "count={count} wal={wal} replace={replace}"
        );
        assert!(BEFORE_CHECKPOINT.take().is_none());
    }
}
