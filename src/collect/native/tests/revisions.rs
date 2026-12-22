use super::*;
use std::fs;

#[test]
fn opencode_disagreeing_replicas_ignore_title_changes_and_offline_order() {
    let dir = tempfile::tempdir().unwrap();
    let replicas = dir.path().join("副本 数据库");
    fs::create_dir(&replicas).unwrap();
    let a = replicas.join("opencode-a.db");
    let b = replicas.join("opencode-b.db");
    let message = |n, cost| {
        json!({"role":"assistant","modelID":"test","cost":cost,
        "time":{"created":1000,"completed":3000},"tokens":{"input":n,"output":2}})
    };
    for (file, n, cost) in [(&a, 10, 0.01), (&b, 20, 0.02)] {
        let db = Connection::open(file).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
            CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT); INSERT INTO session VALUES('s','old');").unwrap();
        db.execute(
            "INSERT INTO message VALUES('m','s',1000,3000,?1)",
            [message(n, cost).to_string()],
        )
        .unwrap();
    }
    let source = Source::OpenCode;
    for (name, order) in [("one.db", [&a, &b]), ("two.db", [&b, &a])] {
        let db = dir.path().join(name);
        let scan = |file: &Path| {
            let mut store = Store::open(&db).unwrap();
            let stats = collect(source, file, &mut store);
            assert_eq!(stats.io_errors, 0);
            (report(&store, source).totals, stats.conflicts)
        };
        scan(order[0]);
        let (totals, conflicts) = scan(order[1]);
        assert_eq!(
            (
                totals.records,
                totals.total,
                totals.estimated_usd,
                conflicts
            ),
            (1, Some(22), Some(20_000_000_000), 1)
        );
        assert_eq!(fs::read_dir(&replicas).unwrap().count(), 2);
        Connection::open(&a)
            .unwrap()
            .execute("UPDATE session SET title=?1", [name])
            .unwrap();
        assert_eq!(scan(&a), (totals.clone(), 1));
        assert_eq!(scan(&replicas), (totals.clone(), 1));
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE opencode_observations; DROP TABLE opencode_conflicts;
            UPDATE sync_cursors SET state=''; PRAGMA user_version=14;",
        )
        .unwrap();
        assert_eq!(scan(&a).0, totals);
        assert_eq!(scan(&replicas).0, totals);
    }
    let db = Connection::open(&a).unwrap();
    db.execute(
        "UPDATE message SET time_updated=4000,data=?1",
        [message(4, 0.005).to_string()],
    )
    .unwrap();
    let mut store = Store::open(&dir.path().join("one.db")).unwrap();
    assert_eq!(collect(source, &replicas, &mut store).conflicts, 0);
    let totals = report(&store, source).totals;
    assert_eq!(
        (totals.total, totals.estimated_usd),
        (Some(6), Some(5_000_000_000))
    );
}

#[test]
fn old_opencode_json_uses_full_digest_for_same_mtime_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("消息 旧版.json");
    let db = dir.path().join("usage.db");
    for (input, completed) in [(10, 3000), (90, 4000)] {
        let row = json!({"aaa":"a".repeat(1800),"role":"assistant","sessionID":"s","id":"m",
            "time":{"created":1000,"completed":completed},"tokens":{"input":input,"output":2},"zzz":"z".repeat(1800)});
        write_at(&file, &row.to_string(), 1);
        let mut store = Store::open(&db).unwrap();
        let mut stats = SourceStats {
            verify_contents: true,
            ..Default::default()
        };
        sync(
            Source::OpenCode,
            file.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(stats.changes, 1);
        assert_eq!(
            report(&store, Source::OpenCode).totals.total,
            Some(input + 2)
        );
        assert_eq!(collect(Source::OpenCode, &file, &mut store).changes, 0);
    }
}
