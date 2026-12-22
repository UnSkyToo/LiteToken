// Synthetic recording tests.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use super::super::{SourceStats, sync};
use super::{Source, labels};
use crate::domain::fingerprint;
use crate::store::{ReportReader, Store};

const SOURCE: Source = Source::Gemini;
const ID: &str = "synthetic conversation";
const SUMMARY: &str = "合成摘要";

fn message(id: &str) -> Value {
    json!({"id":id, "type":"gemini", "model":"gemini-2.5-flash",
        "timestamp":"2026-07-04T11:00:00Z", "tokens":{"input":10,"output":2},
        "content":"private response", "sessionId":"untrusted", "summary":"message text"})
}

fn append(path: &Path, value: Value) {
    writeln!(
        OpenOptions::new().append(true).open(path).unwrap(),
        "{value}"
    )
    .unwrap();
}

fn collect(store: &mut Store, path: &Path) -> SourceStats {
    let mut stats = SourceStats::default();
    sync(
        SOURCE,
        path.to_str().unwrap(),
        store,
        &mut stats,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(stats.io_errors, 0);
    stats
}

fn session(conn: &Connection, id: &str) -> Option<String> {
    conn.query_row(
        "SELECT session_key FROM event_attribution WHERE source='gemini' AND event_key=?1
         AND directory_key IS NULL",
        [format!("message:{id}")],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}

fn labels_for(db: &Path, path: &Path, directory: &str) -> (String, String) {
    let (mut title, mut raw) = (String::new(), String::new());
    labels(
        &ReportReader::open(db).unwrap(),
        path.to_str().unwrap(),
        &BTreeSet::from([fingerprint(SOURCE, "session", ID).as_str()]),
        &BTreeSet::from([fingerprint(SOURCE, "directory", directory).as_str()]),
        |id, name| {
            assert_eq!(id, ID);
            title = name.to_owned();
        },
        |dir| raw = dir.to_owned(),
        || false,
    );
    (title, raw)
}

#[test]
fn late_header_bad_checkpoint_and_resume_apply_to_the_verified_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let path = dir.path().join("追加 session.jsonl");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let key = fingerprint(SOURCE, "session", ID);
    fs::write(&path, format!("{}\n", message("a"))).unwrap();
    assert_eq!(collect(&mut store, &path).changes, 1);
    assert_eq!(session(&conn, "a"), None);
    append(&path, json!({"$set":{"sessionId":ID, "summary":SUMMARY}}));
    assert_eq!(collect(&mut store, &path).changes, 0);
    assert_eq!(session(&conn, "a").as_deref(), Some(key.as_str()));
    assert_eq!(labels_for(&db, &path, "").0, SUMMARY);

    drop(store);
    let mut store = Store::open(&db).unwrap();
    append(
        &path,
        json!({"$set":{"sessionId":"wrong", "summary":"wrong",
        "messages":[message("broken"), {"type":"gemini","tokens":{"input":1}}]}}),
    );
    append(&path, json!({"$set":{"messages":[message("b")]}}));
    append(
        &path,
        json!({"type":"user","content":"private prompt","summary":"never a title"}),
    );
    append(&path, message("c"));
    append(&path, json!({"summary":"unscoped text"}));
    append(
        &path,
        json!({"type":"user","id":"prompt","$set":{"summary":"private prompt","sessionId":"unsafe"}}),
    );
    write!(
        OpenOptions::new().append(true).open(&path).unwrap(),
        "{}",
        json!({"$set":{"summary":"new"}})
    )
    .unwrap();
    let stats = collect(&mut store, &path);
    assert_eq!((stats.changes, stats.skipped), (2, 1));
    for id in ["a", "b", "c"] {
        assert_eq!(session(&conn, id).as_deref(), Some(key.as_str()));
    }
    assert_eq!(session(&conn, "broken"), None);
    assert_eq!(labels_for(&db, &path, "").0, SUMMARY);
    writeln!(OpenOptions::new().append(true).open(&path).unwrap()).unwrap();
    assert_eq!(labels_for(&db, &path, "").0, "new");
    assert_eq!(collect(&mut store, &path).changes, 0);
    let state: String = conn
        .query_row("SELECT state FROM sync_cursors", [], |r| r.get(0))
        .unwrap();
    for secret in [ID, SUMMARY, "private", "new"] {
        assert!(!state.contains(secret));
    }
    append(&path, json!({"$set":{"summary":null}}));
    assert!(labels_for(&db, &path, "").0.is_empty());
    append(&path, json!({"$set":{"sessionId":"different"}}));
    assert_eq!(collect(&mut store, &path).changes, 0);
    assert_eq!(session(&conn, "c").as_deref(), Some(""));
    append(&path, json!({"$set":{"sessionId":null}}));
    assert_eq!(collect(&mut store, &path).changes, 0);
    assert_eq!(session(&conn, "a"), None);
    assert_eq!(
        store.report(&Default::default()).unwrap().totals.total,
        Some(36)
    );
}

#[test]
fn copies_conflict_even_when_revisions_differ_and_replay_withdraws_only_one_vote() {
    for reverse in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let old = dir.path().join("session-a.json");
        let new = dir.path().join("session-b.jsonl");
        let mut store = Store::open(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        let key = fingerprint(SOURCE, "session", ID);
        let mut revised = message("a");
        revised["tokens"]["input"] = json!(30);
        fs::write(
            &old,
            json!({"messages":[message("a")],"sessionId":ID, "summary":SUMMARY}).to_string(),
        )
        .unwrap();
        fs::write(
            &new,
            format!(
                "{}\n",
                json!({"$set":{"sessionId":"copy", "messages":[revised]}})
            ),
        )
        .unwrap();
        let order = if reverse { [&new, &old] } else { [&old, &new] };
        for path in order {
            collect(&mut store, path);
        }
        let original = store.report(&Default::default()).unwrap().totals;
        assert_eq!(original.total, Some(32));
        assert_eq!(session(&conn, "a").as_deref(), Some(""));
        fs::write(
            &new,
            format!(
                "{}\n{revised}\n",
                json!({"sessionId":ID, "summary":"current"})
            ),
        )
        .unwrap();
        assert_eq!(collect(&mut store, &new).changes, 0);
        assert_eq!(session(&conn, "a").as_deref(), Some(key.as_str()));
        assert_eq!(labels_for(&db, dir.path(), "").0, "current");
        fs::remove_file(&new).unwrap();
        assert_eq!(labels_for(&db, dir.path(), "").0, SUMMARY);
        fs::write(
            &old,
            json!({"messages":[message("a")],"sessionId":"other"}).to_string(),
        )
        .unwrap();
        collect(&mut store, &old);
        assert_eq!(session(&conn, "a").as_deref(), Some(""));
        fs::write(&old, r#"{"messages":[]}"#).unwrap();
        collect(&mut store, &old);
        assert_eq!(session(&conn, "a").as_deref(), Some(key.as_str()));
        assert_eq!(store.report(&Default::default()).unwrap().totals, original);
        assert!(labels_for(&db, dir.path(), "").0.is_empty());
    }
}

#[test]
fn replacement_does_not_inherit_scope_and_the_returning_original_can_disagree() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let live = dir.path().join("session-copy.jsonl");
    let moved = dir.path().join("session-old.jsonl");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let write = |path: &Path, id: &str| {
        fs::write(
            path,
            format!(
                "{}\n",
                json!({"$set":{"sessionId":id, "messages":[message("a")]}})
            ),
        )
        .unwrap();
    };
    write(&live, "old");
    collect(&mut store, &live);
    fs::rename(&live, &moved).unwrap();
    write(&live, "new");
    assert_eq!(collect(&mut store, &live).changes, 0);
    assert_eq!(
        session(&conn, "a"),
        Some(fingerprint(SOURCE, "session", "new"))
    );
    assert_eq!(collect(&mut store, &moved).changes, 0);
    assert_eq!(session(&conn, "a").as_deref(), Some(""));
    fs::write(&moved, format!("{}\n", message("a"))).unwrap();
    assert_eq!(collect(&mut store, &moved).changes, 0);
    assert_eq!(
        session(&conn, "a"),
        Some(fingerprint(SOURCE, "session", "new"))
    );
    assert_eq!(
        store.report(&Default::default()).unwrap().totals.total,
        Some(12)
    );
}

#[cfg(windows)]
const PROJECT: &str = r"C:\中文 示例\demo";
#[cfg(windows)]
const HASH: &str = "e134087958dd4ccc0c00d61b2c014e9a30369564b8ca8447f5ae63d140ad745e";

#[cfg(windows)]
#[test]
fn marker_evidence_survives_alias_order_but_not_removal_or_replacement() {
    for ext in ["json", "jsonl"] {
        for reverse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("usage.db");
            let mut store = Store::open(&db).unwrap();
            let conn = Connection::open(&db).unwrap();
            let recording = |folder: &str| {
                dir.path()
                    .join(folder)
                    .join("chats")
                    .join(format!("session-a.{ext}"))
            };
            let named = recording("project");
            let alias = recording("copy");
            let marker = dir.path().join("project/.project_root");
            fs::create_dir_all(named.parent().unwrap()).unwrap();
            fs::create_dir_all(alias.parent().unwrap()).unwrap();
            fs::write(&marker, PROJECT).unwrap();
            let header = json!({"sessionId":ID,"projectHash":HASH});
            let data = if ext == "json" {
                json!({"sessionId":ID,"projectHash":HASH,"messages":[message("a")]}).to_string()
            } else {
                format!("{header}\n{}\n", message("a"))
            };
            fs::write(&named, data).unwrap();
            fs::hard_link(&named, &alias).unwrap();
            let status = || {
                conn.query_row(
                    "SELECT generation,(SELECT count(directory_key) FROM gemini_attribution),
                    (SELECT count(*) FROM gemini_project_markers) FROM report_version",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
                .unwrap()
            };
            let order = if reverse {
                [&alias, &named]
            } else {
                [&named, &alias]
            };
            for path in order {
                collect(&mut store, path);
            }
            let stable = status();
            assert_eq!((stable.1, stable.2), (1, 1));
            drop(store);
            let mut store = Store::open(&db).unwrap();
            for path in [&named, &alias, &alias, &named] {
                assert_eq!(collect(&mut store, path).changes, 0);
                assert_eq!(status(), stable);
            }
            assert_eq!(labels_for(&db, dir.path(), PROJECT).1, PROJECT);
            fs::remove_file(&marker).unwrap();
            collect(&mut store, &named);
            assert_eq!((status().1, status().2), (0, 0));
            fs::write(&marker, PROJECT).unwrap();
            collect(&mut store, &named);
            assert_eq!((status().1, status().2), (1, 1));
            if ext == "jsonl" {
                append(&alias, message("b"));
                collect(&mut store, &alias);
                assert_eq!((status().1, status().2), (2, 1));
            }
            fs::remove_file(&named).unwrap();
            collect(&mut store, &alias);
            assert_eq!(status().2, 1); // Offline, no evidence of a replacement yet.
            let replacement = dir.path().join("new.tmp");
            fs::write(&replacement, "{}\n").unwrap();
            fs::rename(replacement, &named).unwrap();
            collect(&mut store, &named);
            assert_eq!((status().1, status().2), (0, 0));
            assert_eq!(
                session(&conn, "a"),
                Some(fingerprint(SOURCE, "session", ID))
            );
        }
    }
}

#[cfg(windows)]
#[test]
fn session_directory_survives_marker_displacement_and_a_conflict_clears_both() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let project = dir.path().join("project");
    let named = project.join("chats").join("session-a.jsonl");
    let alias = dir.path().join("session-b.jsonl");
    fs::create_dir_all(named.parent().unwrap()).unwrap();
    fs::write(project.join(".project_root"), PROJECT).unwrap();
    let header = json!({"sessionId":ID,"projectHash":HASH});
    fs::write(&named, format!("{header}\n{}\n", message("a"))).unwrap();
    fs::hard_link(&named, &alias).unwrap();
    collect(&mut store, &named);
    collect(&mut store, &alias);
    let status = || {
        conn.query_row(
            "SELECT session_key,directory_key,(SELECT count(*) FROM gemini_project_markers)
         FROM gemini_attribution WHERE event_key='message:a'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap()
    };
    let expected = Some(fingerprint(SOURCE, "directory", PROJECT));
    assert_eq!(status().2, 1);
    append(&alias, json!({"$set":{"directories":[PROJECT]}}));
    collect(&mut store, &alias);
    assert_eq!(status().2, 0);
    fs::remove_file(&named).unwrap();
    fs::write(&named, "{}\n").unwrap();
    collect(&mut store, &named);
    assert_eq!(status().1, expected);
    append(&alias, json!({"$set":{"sessionId":"different"}}));
    collect(&mut store, &alias);
    assert_eq!(status(), (String::new(), None, 0));
}

#[cfg(windows)]
#[test]
fn project_markers_are_checked_against_the_exact_hash_even_with_a_warm_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let folder = dir.path().join("示例 chats").join("chats").join("parent");
    fs::create_dir_all(&folder).unwrap();
    let marker = folder
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".project_root");
    let path = folder.join("agent.jsonl");
    let header = json!({"sessionId":ID,"projectHash":HASH,"directories":["C:\\incorrect"]});
    fs::write(&path, format!("{header}\n{}\n", message("a"))).unwrap();
    let query = || {
        conn.query_row("SELECT directory_key FROM gemini_attribution", [], |r| {
            r.get::<_, Option<String>>(0)
        })
        .unwrap()
    };
    let key = fingerprint(SOURCE, "directory", PROJECT);
    collect(&mut store, &path);
    assert_eq!(query(), None);
    fs::write(&marker, PROJECT).unwrap();
    assert_eq!(collect(&mut store, &path).changes, 0);
    assert_eq!(query().as_deref(), Some(key.as_str()));
    assert_eq!(labels_for(&db, &path, PROJECT).1, PROJECT);
    fs::write(&marker, PROJECT.to_lowercase()).unwrap();
    collect(&mut store, &path);
    assert_eq!(query(), None);
    append(&path, json!({"$set":{"directories":["relative",PROJECT]}}));
    collect(&mut store, &path);
    assert_eq!(query().as_deref(), Some(key.as_str()));
    assert_eq!(labels_for(&db, &path, PROJECT).1, PROJECT);
    let state: String = conn
        .query_row("SELECT state FROM sync_cursors", [], |r| r.get(0))
        .unwrap();
    assert!(!state.contains("中文") && !state.contains(HASH));
    assert!(session(&conn, "a").is_some());
}

#[test]
fn old_cursors_backfill_without_repricing_and_a_failed_commit_is_retryable() {
    for jsonl in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let path = dir.path().join(if jsonl {
            "session-x.jsonl"
        } else {
            "session-x.json"
        });
        let mut store = Store::open(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        let write = |id: &str| {
            let meta = json!({"sessionId":id,"messages":[message("a")]});
            let raw = if jsonl {
                format!("{}\n", json!({"$set":meta}))
            } else {
                meta.to_string()
            };
            fs::write(&path, raw).unwrap();
        };
        let version = || {
            conn.query_row("SELECT generation FROM report_version", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        write(ID);
        assert_eq!(collect(&mut store, &path).changes, 1);
        let original = store.report(&Default::default()).unwrap().totals;
        conn.execute_batch(
            "DELETE FROM event_attribution; DELETE FROM gemini_attribution;
             UPDATE sync_cursors SET state=CASE WHEN state LIKE 'jsonl-v1:%'
             THEN 'jsonl-v1:'||json_remove(substr(state,10),'$.gemini')
             ELSE json_remove(state,'$.gemini') END;",
        )
        .unwrap();
        assert_eq!(collect(&mut store, &path).changes, 0);
        let key = fingerprint(SOURCE, "session", ID);
        assert_eq!(session(&conn, "a").as_deref(), Some(key.as_str()));
        let generation = version();
        assert_eq!(collect(&mut store, &path).changes, 0);
        assert_eq!(generation, version());
        conn.execute_batch(
            "CREATE TRIGGER reject_cursor BEFORE INSERT ON sync_cursors
             BEGIN SELECT raise(ABORT,'reject cursor'); END;",
        )
        .unwrap();
        write("corrected");
        assert!(
            sync(
                SOURCE,
                path.to_str().unwrap(),
                &mut store,
                &mut SourceStats::default(),
                &mut |_| {}
            )
            .is_err()
        );
        assert_eq!(generation, version());
        assert_eq!(session(&conn, "a").as_deref(), Some(key.as_str()));
        conn.execute_batch("DROP TRIGGER reject_cursor").unwrap();
        assert_eq!(collect(&mut store, &path).changes, 0);
        assert_eq!(
            session(&conn, "a"),
            Some(fingerprint(SOURCE, "session", "corrected"))
        );
        assert_eq!(store.report(&Default::default()).unwrap().totals, original);
    }
}
