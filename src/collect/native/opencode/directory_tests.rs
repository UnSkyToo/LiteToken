use super::*;
use crate::domain::Query;
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const A: &str = r"C:\合成 样本\仓库\子项目";
const B: &str = r"\\server\工作树\目录 B";
const DB: &str = "
    CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
    CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
    CREATE TABLE session(id TEXT, directory TEXT);
    CREATE TABLE session_v2(id TEXT, directory TEXT);
    INSERT INTO session VALUES('s','/live');
    INSERT INTO session_v2 VALUES('s','/another');";

fn message(cwd: &str) -> Value {
    json!({
        "role":"assistant","time":{"created":1000,"completed":2000},
        "tokens":{"input":10,"output":2},"path":{"cwd":cwd, "root":"/repo"}
    })
}

fn scan(path: &Path, store: &mut Store) -> SourceStats {
    let mut stats = SourceStats::default();
    sync(
        path.to_str().unwrap(),
        store,
        &mut stats,
        &mut None,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(stats.io_errors, 0);
    stats
}

#[test]
fn kv_proof_requires_a_complete_verified_suffix_and_unchanged_page_owners() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.db");
    let upstream = Connection::open(&path).unwrap();
    upstream
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE kv(k TEXT PRIMARY KEY,v INTEGER);
        INSERT INTO kv VALUES ('heartbeat',0);
        CREATE TABLE message(id TEXT PRIMARY KEY, data TEXT);",
        )
        .unwrap();
    let reader = crate::external_db::open(&path).unwrap();
    let mut proof = wal::KvProof::capture(&reader, &path, wal::Boundary::read(&path)).unwrap();
    upstream
        .execute_batch("UPDATE kv SET v=1; UPDATE kv SET v=2")
        .unwrap();
    let current = version(&reader).unwrap();
    let copy = dir.path().join("copy.db");
    let mut header = [0u8; 96];
    File::open(dir.path().join("activity.db-shm"))
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    let mut frames = fs::read(dir.path().join("activity.db-wal")).unwrap();
    let wal = dir.path().join("copy.db-wal");
    let shm = dir.path().join("copy.db-shm");
    fs::write(&shm, header).unwrap();
    fs::write(&wal, &frames[..frames.len() - 1]).unwrap();
    assert!(proof.advance(&reader, &copy, current).is_none());
    *frames.last_mut().unwrap() ^= 1;
    fs::write(&wal, &frames).unwrap();
    assert!(proof.advance(&reader, &copy, current).is_none());
    header[48] ^= 1;
    fs::write(shm, header).unwrap();
    assert!(wal::Boundary::read(&copy).is_none());
    assert!(proof.advance(&reader, &path, current).is_some());
    upstream
        .execute_batch("INSERT INTO message VALUES('new','{}'); UPDATE kv SET v=3;")
        .unwrap();
    assert!(
        proof
            .advance(&reader, &path, version(&reader).unwrap())
            .is_none()
    );
}

fn observed(reader: &Connection, id: &str) -> Attribution {
    reader
        .query_row(
            "SELECT session_key,directory_key FROM usage_events LEFT JOIN event_attribution
         USING(source,event_key) WHERE source='opencode' AND event_key=?1",
            [scoped_key("message", "s", id)],
            |row| {
                Ok(Attribution {
                    session: row.get(0)?,
                    directory: row.get(1)?,
                })
            },
        )
        .unwrap()
}

fn expected(cwd: Option<&str>) -> Attribution {
    let mut attribution = Attribution::session(Source::OpenCode, "s");
    attribution.directory = cwd.map(|path| fingerprint(Source::OpenCode, "directory", path));
    attribution
}

fn labels(path: &Path, directories: &[&str]) -> BTreeSet<String> {
    let keys: Vec<_> = directories
        .iter()
        .map(|cwd| fingerprint(Source::OpenCode, "directory", cwd))
        .collect();
    let mut paths = BTreeSet::new();
    resolve_labels(
        path.to_str().unwrap(),
        &BTreeSet::new(),
        &keys.iter().map(String::as_str).collect(),
        |_, _, _, _| panic!("unexpected title"),
        |cwd| assert!(paths.insert(cwd.to_owned())),
        || false,
    );
    paths
}

#[test]
fn resolving_a_directory_keeps_titles_from_later_databases() {
    let root = tempfile::tempdir().unwrap();
    for (file, table, updated) in [
        ("opencode-a.db", "session", 1),
        ("opencode.db", "session_v2", 2),
    ] {
        let db = Connection::open(root.path().join(file)).unwrap();
        db.execute_batch(&format!(
            "CREATE TABLE {table}(id TEXT, title TEXT, time_updated INTEGER, directory TEXT)"
        ))
        .unwrap();
        db.execute(
            &format!("INSERT INTO {table} VALUES('s',?1,?2,?3)"),
            params![table, updated, A],
        )
        .unwrap();
    }
    let session = fingerprint(Source::OpenCode, "session", "s");
    let path = fingerprint(Source::OpenCode, "directory", A);
    let mut titles = Vec::new();
    let mut directories = Vec::new();
    resolve_labels(
        root.path().to_str().unwrap(),
        &BTreeSet::from([session.as_str()]),
        &BTreeSet::from([path.as_str()]),
        |key, title, updated, v2| {
            assert_eq!(key, session);
            titles.push((title.to_owned(), updated, v2));
        },
        |cwd| directories.push(cwd.to_owned()),
        || false,
    );
    assert_eq!(directories, [A]);
    assert_eq!(
        titles,
        [
            ("session".into(), Some(1), false),
            ("session_v2".into(), Some(2), true)
        ]
    );
}

#[test]
fn mixed_layout_uses_only_historical_message_cwd_and_preserves_v2_revision() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("合成 会话.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(DB).unwrap();
    for (id, cwd) in [("old", A), ("next", B)] {
        db.execute(
            "INSERT INTO message VALUES(?1,'s',1000,2000,?2)",
            params![id, message(cwd).to_string()],
        )
        .unwrap();
    }
    let mut v2 = message("/not-a-v2-field");
    v2["tokens"]["input"] = json!(20);
    v2["cost"] = json!(0.125);
    for id in ["old", "only-v2"] {
        db.execute(
            "INSERT INTO session_message VALUES(?1,'s','assistant',1000,3000,?2)",
            params![id, v2.to_string()],
        )
        .unwrap();
    }
    let usage = root.path().join("usage.sqlite");
    let mut store = Store::open(&usage).unwrap();
    let reader = Connection::open(&usage).unwrap();
    assert_eq!(scan(&path, &mut store).changes, 3);
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(56)));
    assert_eq!(amount(&reader, "old"), ("125000000000".into(), 3_000_001));
    db.execute_batch(
        "UPDATE session SET directory='/new'; UPDATE session_v2 SET directory='/moved';",
    )
    .unwrap();
    scan(&path, &mut store);
    assert_eq!(observed(&reader, "old"), expected(Some(A)));
    assert_eq!(observed(&reader, "next"), expected(Some(B)));
    assert_eq!(observed(&reader, "only-v2"), expected(None));
    assert_eq!(labels(&path, &[A, B]), BTreeSet::from([A.into(), B.into()]));
    assert_eq!(
        labels(&path, &["/moved"]),
        BTreeSet::from(["/moved".into()])
    );
    resolve_labels(
        path.to_str().unwrap(),
        &BTreeSet::new(),
        &BTreeSet::from([expected(Some(A)).directory.as_deref().unwrap()]),
        |_, _, _, _| panic!("unexpected title"),
        |_| panic!("cancelled"),
        || true,
    );
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(labels(&path, &[A]).is_empty());
    db.execute_batch("ROLLBACK").unwrap();
    let absent = root.path().join("offline.db");
    assert!(labels(&absent, &[A]).is_empty());
    assert!(!absent.exists());
}

#[test]
fn bad_locations_do_not_hide_counts_or_accept_the_project_root() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("opencode.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(DB).unwrap();
    let fields = [
        r#""path":{"root":"/repo"}"#,
        r#""path":{"cwd":"relative"}"#,
        r#""path":{"cwd":3}"#,
        r#""path":{"cwd":"/a","cwd":"/a"}"#,
        r#""path":{"cwd":"/a"},"path":{"cwd":"/b"}"#,
        r#""path":{"cwd":"/a\nb"}"#,
        r#""path":{"cwd":"/a"},"sessionID":"other""#,
        r#""path":{"cwd":"/a"},"id":"other""#,
        r#""cwd":"/a","path":"invalid""#,
    ];
    for (i, field) in fields.iter().enumerate() {
        let body = format!(
            r#"{{"role":"assistant","time":{{"completed":2000}},"tokens":{{"input":1,"output":2}},{field}}}"#
        );
        db.execute(
            "INSERT INTO message VALUES(?1,'s',1000,2000,?2)",
            params![i.to_string(), body],
        )
        .unwrap();
    }
    let usage = root.path().join("usage.sqlite");
    let mut store = Store::open(&usage).unwrap();
    let reader = Connection::open(&usage).unwrap();
    let stats = scan(&path, &mut store);
    assert_eq!(stats.skipped, 0);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(27)
    );
    for i in 0..fields.len() {
        assert_eq!(observed(&reader, &i.to_string()), expected(None));
    }
}

#[test]
fn unchanged_sources_and_conflicting_copies_do_not_reassign_usage() {
    let root = tempfile::tempdir().unwrap();
    let messages = root.path().join("storage/message/s");
    fs::create_dir_all(&messages).unwrap();
    let path = root.path().join("opencode.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(DB).unwrap();
    db.execute(
        "INSERT INTO message VALUES('db','s',1000,3000,?1)",
        [message(A).to_string()],
    )
    .unwrap();
    let mut old = message(B);
    old["sessionID"] = json!("s");
    old["id"] = json!("m");
    old["cost"] = json!(0.03);
    let file = messages.join("移动 后.json");
    fs::write(&file, json!({"message":old}).to_string()).unwrap();
    old["id"] = Value::Null;
    fs::write(messages.join("no-id.json"), old.to_string()).unwrap();
    old["id"] = json!("no-session");
    old["sessionID"] = Value::Null;
    fs::write(messages.join("other.json"), old.to_string()).unwrap();
    let usage = root.path().join("usage.sqlite");
    let reader = Connection::open(&usage).unwrap();
    {
        let mut store = Store::open(&usage).unwrap();
        assert_eq!(scan(root.path(), &mut store).changes, 4);
    }
    let mut store = Store::open(&usage).unwrap();
    scan(root.path(), &mut store);
    assert_eq!(observed(&reader, "db"), expected(Some(A)));
    assert_eq!(observed(&reader, "m"), expected(Some(B)));
    assert_eq!(amount(&reader, "m"), ("30000000000".into(), 2_000_000));
    for id in ["no-id", "no-session"] {
        assert_eq!(observed(&reader, id), Attribution::default());
    }
    assert_eq!(labels(&file, &[B]), BTreeSet::from([B.into()]));
    assert_eq!(
        labels(root.path(), &[A, B]),
        BTreeSet::from([A.into(), B.into()])
    );
    old["sessionID"] = json!("s");
    old["id"] = json!("db");
    fs::write(messages.join("copy.json"), old.to_string()).unwrap();
    scan(root.path(), &mut store);
    assert_eq!(observed(&reader, "db").directory, Some(String::new()));
    assert_eq!(observed(&reader, "db").session, expected(None).session);
    assert_eq!(scan(root.path(), &mut store).changes, 0);
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (4, Some(48)));
}

fn amount(reader: &Connection, id: &str) -> (String, i64) {
    reader
        .query_row(
            "SELECT recorded_cost_units,source_revision FROM usage_events
         WHERE source='opencode' AND event_key=?1",
            [scoped_key("message", "s", id)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

#[test]
fn console_fees_keep_explicit_zero_and_provider_prices_without_duplicates() {
    let root = tempfile::tempdir().unwrap();
    let messages = root.path().join("合成 用量/storage/message/s");
    fs::create_dir_all(&messages).unwrap();
    let path = root.path().join("合成 用量");
    let db = Connection::open(path.join("opencode.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);",
    ).unwrap();
    let mut free = message(A);
    free["providerID"] = json!("opencode");
    free["modelID"] = json!("deepseek-v4.1-flash-free");
    free["cost"] = json!(0);
    db.execute(
        "INSERT INTO message VALUES('free','s',1000,3000,?1)",
        [free.to_string()],
    )
    .unwrap();
    let mut fast = message(A);
    fast["id"] = json!("fast");
    fast["sessionID"] = json!("s");
    fast["model"] = json!({"id":"kimi-k3.1-pro-fast", "providerID":"opencode"});
    fs::write(messages.join("加速 版.json"), fast.to_string()).unwrap();

    let usage = root.path().join("usage.sqlite");
    let mut store = Store::open(&usage).unwrap();
    let reader = Connection::open(&usage).unwrap();
    assert_eq!(scan(&path, &mut store).changes, 2);
    assert_eq!(amount(&reader, "free").0, "0");
    let report = store.report(&Query::default()).unwrap();
    assert_eq!(report.totals.records, 2);
    assert_eq!(report.totals.total, Some(24));
    assert_eq!(report.totals.records, 2);
    assert_eq!(report.totals.recorded_cost_records, 1);
    // 10 uncached inputs at $4/M and 2 outputs at $20/M.
    assert_eq!(report.totals.estimated_usd, Some(80_000_000));
    store.refresh_rollups().unwrap();
    assert_eq!(scan(&path, &mut store).changes, 0);
    assert_eq!(store.report(&Query::default()).unwrap(), report);
}

#[test]
fn an_unchanged_copy_keeps_its_offline_peers_price() {
    for sqlite in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let usage = root.path().join("usage.sqlite");
        let mut store = Store::open(&usage).unwrap();
        let reader = Connection::open(&usage).unwrap();
        let mut sources = Vec::new();
        for (name, input, cost) in [("a", 10, 0.01), ("b", 20, 0.02)] {
            let path = root
                .path()
                .join(name)
                .with_extension(if sqlite { "db" } else { "json" });
            let mut row = message(A);
            row["id"] = json!("m");
            row["sessionID"] = json!("s");
            row["tokens"]["input"] = json!(input);
            row["cost"] = json!(cost);
            if sqlite {
                let db = Connection::open(&path).unwrap();
                db.execute_batch(DB).unwrap();
                db.execute(
                    "INSERT INTO message VALUES('m','s',1000,3000,?1)",
                    [row.to_string()],
                )
                .unwrap();
            } else {
                fs::write(&path, row.to_string()).unwrap();
            }
            scan(&path, &mut store);
            sources.push(path);
        }
        let before = store.report(&Query::default()).unwrap();
        assert_eq!(before.totals.total, Some(22));
        let cost = amount(&reader, "m");
        reader.execute("DELETE FROM sync_cursors", []).unwrap();
        assert_eq!(scan(&sources[0], &mut store).changes, 0);
        assert_eq!(store.report(&Query::default()).unwrap(), before);
        assert_eq!(amount(&reader, "m"), cost);
        assert_eq!(observed(&reader, "m"), expected(Some(A)));
        assert_eq!(scan(&sources[0], &mut store).changes, 0);
    }
}

#[test]
fn conflicting_envelopes_cannot_supply_identity_and_replays_keep_the_database_fee() {
    for json_first in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("opencode.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(DB).unwrap();
        let mut current = message(A);
        current["cost"] = json!(0.125);
        db.execute(
            "INSERT INTO message VALUES('m','s',1000,3000,?1)",
            [current.to_string()],
        )
        .unwrap();
        let file = root.path().join("独立 消息.json");
        let mut old = message(B);
        old["id"] = json!("m");
        old["sessionID"] = json!("s");
        old["cost"] = json!(0.01);
        old["tokens"]["input"] = json!(99);
        fs::write(&file, old.to_string()).unwrap();
        let usage = root.path().join("usage.sqlite");
        let mut store = Store::open(&usage).unwrap();
        let reader = Connection::open(&usage).unwrap();
        let order = if json_first {
            [&file, &path]
        } else {
            [&path, &file]
        };
        for source in order {
            scan(source, &mut store);
        }
        let moved = root.path().join("改名.json");
        fs::rename(&file, &moved).unwrap();
        scan(&moved, &mut store);
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (1, Some(12)));
        assert_eq!(amount(&reader, "m"), ("125000000000".into(), 3_000_001));
        let mut conflict = expected(None);
        conflict.directory = Some(String::new());
        assert_eq!(observed(&reader, "m"), conflict);

        for (id, field) in [("nested-1", "id"), ("nested-2", "sessionID")] {
            old["id"] = json!(id);
            let wrapper = json!({field: "other", "message":old});
            fs::write(&file, wrapper.to_string()).unwrap();
            scan(&file, &mut store);
            assert_eq!(observed(&reader, id), Attribution::default());
            assert_eq!(amount(&reader, id), ("10000000000".into(), 2_000_000));
        }
    }
}
