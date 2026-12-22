use std::collections::BTreeSet;
use std::fs;

use rusqlite::{Connection, params};
use serde_json::json;

use super::super::{ANTIGRAVITY_STATE, SourceStats, Store, file_id, jsonl_key, sync};
use super::*;
use crate::domain::fingerprint;

const ID: &str = "12345678-9abc-4def-8123-456789abcdef";
const CHILD: &str = "87654321-9abc-4def-8123-456789abcdef";
const SOURCE: Source = Source::Antigravity;
const PROJECT: &str = r"D:\中文 项目\test+1";
const URI: &str = "file:///D%3A/%E4%B8%AD%E6%96%87%20项目/test+1";

fn session(id: &str) -> String {
    fingerprint(SOURCE, "session", id)
}

fn directory(path: &str) -> String {
    fingerprint(SOURCE, "directory", path)
}

fn index(product: &Path) -> Connection {
    fs::create_dir_all(product.join("brain")).unwrap();
    let db = Connection::open(product.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE conversation_summaries(
           conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT,
           parent_conversation_id TEXT, preview TEXT DEFAULT 'do not use');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO conversation_summaries(conversation_id,title,workspace_uris)
         VALUES(?1,'标题',?2)",
        params![ID, json!([URI]).to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO conversation_summaries(conversation_id,parent_conversation_id)
         VALUES(?1,?2)",
        params![CHILD, ID],
    )
    .unwrap();
    db
}

fn visible(path: &Path) -> (Vec<String>, Vec<String>) {
    let mut names = Vec::new();
    let mut dirs = Vec::new();
    labels(
        path.to_str().unwrap(),
        &BTreeSet::from([session(ID).as_str(), session(CHILD).as_str()]),
        &BTreeSet::from([directory(PROJECT).as_str()]),
        |id, title| names.push(format!("{id}:{title}")),
        |path| dirs.push(path.to_owned()),
        || false,
    );
    (names, dirs)
}

#[test]
fn summary_uses_only_visible_metadata_and_picks_up_wal_renames() {
    let root = tempfile::tempdir().unwrap();
    let product = root.path().join("路径 含空格/antigravity-ide");
    let brain = product.join("brain");
    let db = index(&product);
    db.execute_batch(
        "INSERT INTO conversation_summaries VALUES ('other','hidden','[\"file:///private\"]','','');",
    )
    .unwrap();
    assert_eq!(
        visible(&brain),
        (vec![format!("{ID}:标题")], vec![PROJECT.into()])
    );
    let maps = workspaces(brain.to_str().unwrap());
    assert_eq!(maps.len(), 2);
    assert_eq!(maps[&session(ID)], directory(PROJECT));
    assert_eq!(maps[&session("other")], directory("/private"));
    db.execute(
        "UPDATE conversation_summaries SET title='改名' WHERE conversation_id=?1",
        [ID],
    )
    .unwrap();
    let file = brain
        .join(ID)
        .join(".system_generated/logs/transcript_full.jsonl");
    assert_eq!(visible(&file).0, [format!("{ID}:改名")]);
    labels(
        product.to_str().unwrap(),
        &BTreeSet::from([session(ID).as_str()]),
        &BTreeSet::new(),
        |_, _| panic!("query cancelled"),
        |_| panic!("unexpected directory"),
        || true,
    );
    drop(db);
    assert_eq!(visible(&brain).0, [format!("{ID}:改名")]);
    assert!(!product.join("conversation_summaries.db-wal").exists());
    assert!(!product.join("conversation_summaries.db-shm").exists());
    fs::remove_file(product.join("conversation_summaries.db")).unwrap();
    assert_eq!(visible(&brain), Default::default());
    assert!(!product.join("conversation_summaries.db").exists());
    fs::write(product.join("conversation_summaries.db"), "bad data").unwrap();
    assert_eq!(visible(&brain), Default::default());
}

#[test]
fn mirrored_rows_must_agree_and_children_never_inherit() {
    let root = tempfile::tempdir().unwrap();
    let _cli = index(&root.path().join("antigravity-cli"));
    let app = index(&root.path().join("antigravity"));
    let current = || workspaces(root.path().to_str().unwrap());
    assert_eq!(
        current(),
        BTreeMap::from([(session(ID), directory(PROJECT))])
    );
    assert_eq!(visible(root.path()).0, [format!("{ID}:标题")]);
    app.execute(
        "UPDATE conversation_summaries SET title='different',workspace_uris=?1 WHERE conversation_id=?2",
        params![json!(["file:///D:/test"]).to_string(), ID],
    )
    .unwrap();
    assert!(current().is_empty());
    assert!(visible(root.path()).0.is_empty());
    for value in [
        json!([URI, "file:///other"]).to_string(),
        json!(["file://server/share"]).to_string(),
        json!(["file:///D:/%2e%2e"]).to_string(),
        json!(["file:///D:/foo?bar"]).to_string(),
        json!(["file:///D:/%00"]).to_string(),
        json!(["file:///D:/%xz"]).to_string(),
        json!(["file:///D:/%ff"]).to_string(),
        json!(["file:///D:/%2F"]).to_string(),
        json!(["file:///D:relative"]).to_string(),
        "bad json".to_owned(),
    ] {
        app.execute(
            "UPDATE conversation_summaries SET workspace_uris=?1 WHERE conversation_id=?2",
            params![value, ID],
        )
        .unwrap();
        assert!(current().is_empty(), "{value}");
    }
}

fn collect(path: &Path, store: &mut Store) -> SourceStats {
    let mut stats = SourceStats::default();
    sync(
        SOURCE,
        path.to_str().unwrap(),
        store,
        &mut stats,
        &mut |_| {},
    )
    .unwrap();
    stats
}

fn downgrade_cursor(file: &Path, store: &mut Store) {
    let physical = file_id(&File::open(file).unwrap());
    let key = jsonl_key(SOURCE, file, physical.as_deref());
    let mut cursor = store.cursor(&key).unwrap().unwrap();
    let mut prior: serde_json::Value =
        serde_json::from_str(cursor.state.strip_prefix(ANTIGRAVITY_STATE).unwrap()).unwrap();
    prior["antigravity"]
        .as_object_mut()
        .unwrap()
        .remove("layout_checked");
    cursor.state = format!("{ANTIGRAVITY_STATE}{prior}");
    store.apply_batch(&key, &cursor, &[]).unwrap();
}

#[test]
fn layout_upgrade_never_revises_a_step_from_a_newer_mirror() {
    for append_during_upgrade in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = |product: &str| {
            let folder = root
                .path()
                .join(product)
                .join("brain")
                .join(ID)
                .join(".system_generated/logs");
            fs::create_dir_all(&folder).unwrap();
            folder.join("transcript_full.jsonl")
        };
        let cli = path("antigravity-cli");
        let app = path("antigravity");
        let db = root.path().join("usage.db");
        let mut store = Store::open(&db).unwrap();
        let write = |path: &Path, text: &str, seconds: u64| {
            fs::write(path, text).unwrap();
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_781_000_000 + seconds),
                )
                .unwrap();
        };
        let step = |n, input| {
            format!(
                "{}\n",
                json!({
                    "type":"PLANNER_RESPONSE", "status":"DONE","step_index":n,
                    "created_at":"2026-07-01T11:00:00Z","input_tokens":input,"output_tokens":0,
                    "model":"gemini-2.5-flash-lite"
                })
            )
        };
        write(&cli, &step(1, 10), 1);
        collect(&cli, &mut store);
        write(&app, &step(1, 20), 2);
        collect(&app, &mut store);
        write(&cli, &format!("{}{}", step(1, 10), step(2, 1)), 3);
        if !append_during_upgrade {
            collect(&cli, &mut store);
        }
        let reader = Connection::open(&db).unwrap();
        let revision = || {
            reader
                .query_row(
                    "SELECT source_revision FROM usage_events WHERE source='agy' AND event_key=?1",
                    [scoped_key("step", ID, "1")],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        let before = revision();
        let prior = store.report(&Default::default()).unwrap().totals;
        downgrade_cursor(&cli, &mut store);
        reader.execute("DELETE FROM event_attribution", []).unwrap();
        let stats = collect(&cli, &mut store);
        let totals = store.report(&Default::default()).unwrap().totals;
        assert_eq!(totals.total, Some(21));
        if !append_during_upgrade {
            assert_eq!(totals, prior);
        }
        assert_eq!(revision(), before);
        assert_eq!(stats.changes, usize::from(append_during_upgrade));
        let attributed = reader
            .query_row(
                "SELECT count(*) FROM event_attribution WHERE session_key=?1",
                [session(ID)],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(attributed, 2);
        assert_eq!(collect(&cli, &mut store).changes, 0);
    }
}

#[test]
fn standard_uuid_backfills_an_old_cursor_without_rekeying_usage() {
    let root = tempfile::tempdir().unwrap();
    let brain = root.path().join("中文 合成/antigravity-cli/brain");
    let file = brain
        .join(ID)
        .join(".system_generated/logs/transcript_full.jsonl");
    assert_eq!(conversation_id(&file, Some(CHILD)), None);
    assert_eq!(conversation_id(&file, None), None);
    assert_eq!(
        conversation_id(
            &brain.join("export/.system_generated/logs/transcript_full.jsonl"),
            Some("export")
        ),
        None
    );
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let step = |n: u64, id: Option<&str>| {
        let mut row = json!({
           "type":"PLANNER_RESPONSE", "status":"DONE","step_index":n,
           "created_at":"2026-07-01T11:00:00Z","input_tokens":8,"output_tokens":2,
           "model":"synthetic","conversation_title":"ignored","workspace":{"current_dir":"ignored"}
        });
        if let Some(id) = id {
            row["session_id"] = json!(id);
        }
        format!("{row}\n")
    };
    let first = format!("{}broken\n{}", step(1, None), step(2, Some(CHILD)));
    fs::write(&file, &first).unwrap();
    let db = root.path().join("usage.db");
    let mut store = Store::open(&db).unwrap();
    assert_eq!(collect(&file, &mut store).skipped, 1);
    let reader = Connection::open(&db).unwrap();
    let check = |store: &Store, count: i64| {
        let totals = store.report(&Default::default()).unwrap().totals;
        assert_eq!(totals.total, Some(count as u64 * 10));
        let result = reader
            .query_row(
                "SELECT count(*),count(*) FILTER(WHERE session_key=?1),
             count(*) FILTER(WHERE session_key=?2),count(directory_key)
             FROM usage_events LEFT JOIN event_attribution USING(source,event_key)",
                params![session(ID), session(CHILD)],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(result, (count, 1, 1, 0));
    };
    check(&store, 2);
    let physical = file_id(&File::open(&file).unwrap());
    downgrade_cursor(&file, &mut store);
    reader
        .execute(
            "DELETE FROM event_attribution WHERE session_key=?1",
            [session(ID)],
        )
        .unwrap();
    assert_eq!(collect(&file, &mut store).changes, 0);
    check(&store, 2);
    assert_eq!(collect(&file, &mut store).skipped, 0);
    // Indexes can be published after the last complete line and changed
    // without touching the transcript. These are never direct directories.
    let external = index(brain.parent().unwrap());
    let projected = || {
        reader
            .query_row(
                "SELECT count(*),max(session_key),max(directory_key) FROM antigravity_workspaces",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(collect(&file, &mut store).changes, 0);
    assert_eq!(
        projected(),
        (1, Some(session(ID)), Some(directory(PROJECT)))
    );
    external
        .execute("UPDATE conversation_summaries SET workspace_uris='[]'", [])
        .unwrap();
    assert_eq!(collect(&file, &mut store).changes, 0);
    assert_eq!(projected(), (0, None, None));
    check(&store, 2);
    if physical.is_some() {
        let other = brain
            .join(CHILD)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::rename(&file, &other).unwrap();
        fs::write(&other, format!("{first}{}", step(3, None))).unwrap();
        collect(&other, &mut store);
        check(&store, 3);
    }
}
