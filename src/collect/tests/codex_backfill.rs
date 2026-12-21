use super::*;
use crate::domain::fingerprint;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const A: &str = r"C:\中文 工作区\api";
const B: &str = r"D:\另一份\api";
const TIME: &str = "2026-12-02T03:00:00Z";

fn meta(thread: &str) -> Value {
    json!({"type":"session_meta","payload":{"id":thread}})
}

fn context(path: &str) -> Value {
    json!({"type":"turn_context","payload":{"cwd":path,"turn_id":"turn","model":"gpt-5.4"}})
}

fn response(id: &str, ordinal: u64) -> Value {
    json!({"type":"token_usage_record","timestamp":TIME,"ordinal":ordinal,
        "payload":{"turn_id":"turn","thread_id":"t","response_id":id,
        "usage":{"input_tokens":10,"output_tokens":2,"cached_input_tokens":0}}})
}

fn lines(records: &[Value]) -> String {
    records.iter().map(|row| format!("{row}\n")).collect()
}

fn downgrade(db: &Connection) {
    db.execute_batch(
        "UPDATE sync_cursors SET state=replace(state,'rollout-v7:','rollout-v5:')
            WHERE cursor_key GLOB 'codex:*';
         UPDATE event_attribution SET directory_key=NULL WHERE source='codex';
         UPDATE codex_attribution SET directory_key=NULL;",
    )
    .unwrap();
}

fn counts(db: &Connection) -> (i64, i64, i64) {
    db.query_row(
        "SELECT count(nullif(directory_key,'')), count(*) FILTER(WHERE directory_key=''),
            (SELECT count(*) FROM codex_attribution WHERE directory_key IS NOT NULL)
         FROM event_attribution WHERE source='codex'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn generation(db: &Connection) -> i64 {
    db.query_row("SELECT generation FROM report_version", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn v6_restores_session_only_and_a_later_context_retracts_inference_without_new_usage() {
    use crate::store::{
        ReportReader,
        analysis::{Dimension, Selection},
    };
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("旧版 Codex");
    fs::create_dir(&home).unwrap();
    let path = temp.path().join("usage.sqlite3");
    let log = home.join("session.jsonl");
    let archived = home.join("压缩 记录.jsonl.zst");
    let paths = SourcePaths {
        codex: home.display().to_string(),
        ..absent_sources(temp.path())
    };
    let snapshot = json!({"type":"event_msg","timestamp":TIME,"payload":{
        "type":"token_count","info":{"last_token_usage":{"input_tokens":25,"output_tokens":3}}}});
    fs::write(&log, lines(&[meta("t"), context(A), response("direct", 1)])).unwrap();
    fs::write(
        &archived,
        archive(lines(&[meta("t"), context(A), snapshot]).as_bytes()),
    )
    .unwrap();
    let mut store = Store::open(&path).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let before = store.report(&Query::default()).unwrap().totals;
    assert_eq!(before.total, Some(40));
    drop(store);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "DELETE FROM event_attribution WHERE event_key GLOB 'snapshot:*';
         UPDATE sync_cursors SET state=replace(state,'rollout-v7:','rollout-v6:');
         DROP TABLE codex_directory_context;
         PRAGMA user_version=9;",
    )
    .unwrap();
    let mut store = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let query = Query::default();
    let dirs = Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    };
    let version = || {
        reader
            .report_interruptible(&query, false, || false)
            .unwrap()
            .unwrap()
            .0
    };
    let groups = || {
        reader
            .analysis(&query, version(), &dirs, || false)
            .unwrap()
            .unwrap()
    };
    let old = store
        .cursor(&file_key(Source::Codex, &archived))
        .unwrap()
        .unwrap();
    assert_eq!(groups().inferred.records, 0);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let new = store
        .cursor(&file_key(Source::Codex, &archived))
        .unwrap()
        .unwrap();
    assert_eq!(
        new.state,
        old.state.replacen("rollout-v6:", "rollout-v7:", 1)
    );
    assert_eq!((new.guard, new.offset), (old.guard, old.offset));
    let result = groups();
    assert_eq!(result.matched, before);
    assert_eq!(result.direct.total, Some(12));
    assert_eq!(result.inferred.total, Some(28));
    let session = fingerprint(Source::Codex, "session", "t");
    let saved = || {
        db.query_row(
            "SELECT session_key,directory_key FROM event_attribution
        WHERE event_key GLOB 'snapshot:*'",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .unwrap()
    };
    assert_eq!(saved(), (session.clone(), None));
    let initial = version();
    let mut writer = fs::OpenOptions::new().append(true).open(&log).unwrap();
    let row = lines(&[context(B)]);
    writer.write_all(&row.as_bytes()[..30]).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(version(), initial);
    writer.write_all(&row.as_bytes()[30..]).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[1].changes, 0);
    assert!(
        reader
            .analysis(&query, initial, &dirs, || false)
            .unwrap()
            .unwrap()
            .stale
    );
    let revised = groups();
    assert_eq!(revised.matched, before);
    assert_eq!(revised.direct, result.direct);
    assert_eq!(revised.inferred.records, 0);
    assert_eq!(saved(), (session, None));
    let final_version = version();
    writer.write_all(lines(&[context(A)]).as_bytes()).unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(version(), final_version);
    assert_eq!(groups().inferred.records, 0);
    assert_eq!(groups().matched, before);
}

#[test]
fn codex_v5_backfill_is_atomic_preserves_counters_and_resumes_a_live_append() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("历史 Codex.jsonl");
    let path = temp.path().join("usage.sqlite3");
    let paths = SourcePaths {
        codex: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let snapshot = json!({"type":"event_msg","timestamp":TIME,"payload":{
        "type":"token_count","turn_id":"turn","info":{"last_token_usage":{"input_tokens":11,"output_tokens":1}}}});
    let mut body = lines(&[
        meta("t"),
        context(A),
        response("one", 1),
        response("one", 1),
    ]);
    body.push_str("{bad}\n");
    body.push_str(&lines(&[context(B), snapshot]));
    fs::write(&log, &body).unwrap();
    let mut store = Store::open(&path).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let before = store.report(&Query::default()).unwrap().totals;
    assert_eq!((before.records, before.total), (2, Some(24)));
    assert!(before.estimated_usd.is_some());
    let db = Connection::open(&path).unwrap();
    downgrade(&db);
    db.execute_batch(
        "DELETE FROM event_attribution WHERE event_key GLOB 'snapshot:*';
         CREATE TRIGGER no_insert BEFORE INSERT ON usage_events BEGIN SELECT RAISE(ABORT,'added'); END;
         CREATE TRIGGER no_update BEFORE UPDATE ON usage_events BEGIN SELECT RAISE(ABORT,'changed'); END;
         CREATE TRIGGER no_delete BEFORE DELETE ON usage_events BEGIN SELECT RAISE(ABORT,'removed'); END;
         CREATE TRIGGER no_obs BEFORE UPDATE ON codex_response_observations BEGIN SELECT RAISE(ABORT,'obs'); END;
         CREATE TRIGGER fail BEFORE UPDATE ON sync_cursors BEGIN SELECT RAISE(ABORT,'fail'); END;"
    ).unwrap();
    let key = file_key(Source::Codex, &log);
    let old = store.cursor(&key).unwrap().unwrap();
    let version = generation(&db);
    let tail = lines(&[response("two", 2)]);
    let mut writer = fs::OpenOptions::new().append(true).open(&log).unwrap();
    writer.write_all(&tail.as_bytes()[..28]).unwrap();
    assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
    assert_eq!(store.cursor(&key).unwrap().unwrap(), old);
    assert_eq!(counts(&db), (0, 0, 0));
    assert_eq!(generation(&db), version);
    db.execute_batch("DROP TRIGGER fail;").unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        (stats[1].changes, stats[1].io_errors, stats[1].skipped),
        (0, 0, 0)
    );
    assert_eq!(counts(&db), (2, 0, 1));
    for (prefix, cwd) in [("response:*", A), ("snapshot:*", B)] {
        let dir: String = db
            .query_row(
                "SELECT directory_key FROM event_attribution WHERE event_key GLOB ?1",
                [prefix],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dir, fingerprint(Source::Codex, "directory", cwd));
    }
    let saved = store.cursor(&key).unwrap().unwrap();
    assert_eq!(
        saved.state,
        old.state.replacen("rollout-v5:", "rollout-v7:", 1)
    );
    assert_eq!((saved.offset, saved.guard), (old.offset, old.guard));
    assert_eq!(store.report(&Query::default()).unwrap().totals, before);
    let upgraded = generation(&db);
    assert!(upgraded > version);
    synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    assert_eq!(generation(&db), upgraded);
    db.execute_batch("DROP TRIGGER no_insert; DROP TRIGGER no_update; DROP TRIGGER no_delete; DROP TRIGGER no_obs;").unwrap();
    writer.write_all(&tail.as_bytes()[28..]).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(36)
    );
    assert_eq!(counts(&db), (3, 0, 2));
}

#[test]
fn codex_history_rejects_mismatched_events_observations_and_unproven_turns() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("history.jsonl.example.jsonl");
    let path = temp.path().join("stats.sqlite3");
    let paths = SourcePaths {
        codex: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut other = response("other", 6);
    other["payload"]["turn_id"] = json!("new");
    let mut missing = response("missing", 7);
    missing["payload"]
        .as_object_mut()
        .unwrap()
        .remove("turn_id");
    let mut direct = response("direct", 8);
    direct.as_object_mut().unwrap().remove("ordinal");
    let fork = json!({"type":"session_meta","payload":{"id":"t","forked_from_id":"parent","forked_from_ordinal_exclusive":2}});
    fs::write(
        &log,
        lines(&[
            meta("t"),
            context(A),
            response("valid", 1),
            response("count", 2),
            response("clock", 3),
            response("origin", 4),
            response("legacy", 5),
            other,
            missing,
            direct,
            fork,
            context(B),
            response("fork", 9),
        ]),
    )
    .unwrap();
    let mut store = Store::open(&path).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let db = Connection::open(&path).unwrap();
    downgrade(&db);
    db.execute_batch(
        "UPDATE usage_events SET input_tokens=input_tokens+1 WHERE event_key GLOB '*:count';
         UPDATE codex_response_observations SET timestamp=timestamp+1 WHERE response_id='clock';
         UPDATE codex_response_observations SET origin='other' WHERE response_id='origin';
         UPDATE codex_response_observations SET legacy=1 WHERE response_id='legacy';",
    )
    .unwrap();
    let before = store.report(&Query::default()).unwrap().totals;
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(counts(&db), (2, 0, 2));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM event_attribution WHERE directory_key=?1 AND
           (event_key GLOB '*:valid' OR event_key GLOB '*:direct')",
            [fingerprint(Source::Codex, "directory", A)],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    assert_eq!(store.report(&Query::default()).unwrap().totals, before);
}

#[test]
fn codex_archive_backfill_requires_final_checksum_and_merges_conflicting_copies() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("stats.sqlite3");
    let home = temp.path().join("中文 归档");
    fs::create_dir(&home).unwrap();
    let log = home.join("one.jsonl.zst");
    let copy = home.join("two.jsonl");
    let paths = SourcePaths {
        codex: home.display().to_string(),
        ..absent_sources(temp.path())
    };
    let data =
        lines(&[meta("t"), context(A)]) + &lines(&[response("one", 1)]).repeat(BATCH_EVENTS + 1);
    let good = archive(data.as_bytes());
    fs::write(&log, &good).unwrap();
    let mut store = Store::open(&path).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let db = Connection::open(&path).unwrap();
    let key = file_key(Source::Codex, &log);
    let before = store.report(&Query::default()).unwrap().totals;
    downgrade(&db);
    let stamp = |bytes: &[u8]| {
        fs::write(&log, bytes).unwrap();
        let guard = format!(
            "zstd:complete:{}",
            archive_stamp(&File::open(&log).unwrap()).unwrap()
        );
        db.execute(
            "UPDATE sync_cursors SET guard=?1 WHERE cursor_key=?2",
            params![guard, key],
        )
        .unwrap();
    };
    stamp(&good[..good.len() - 1]);
    let failed = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(failed[1].io_errors, 1);
    assert_eq!(counts(&db), (0, 0, 0));
    assert!(
        store
            .cursor(&key)
            .unwrap()
            .unwrap()
            .state
            .starts_with("rollout-v5:")
    );
    stamp(&good);
    let retry = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(retry[1].io_errors, 0);
    assert_eq!(counts(&db), (1, 0, 1));
    fs::write(&copy, lines(&[meta("t"), context(B), response("one", 1)])).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(counts(&db), (0, 1, 1));
    downgrade(&db);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(counts(&db), (0, 1, 1));
    assert_eq!(store.report(&Query::default()).unwrap().totals, before);
}
