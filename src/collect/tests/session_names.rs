use super::*;
use crate::domain::fingerprint;
use crate::store::ReportReader;
use crate::store::analysis::{Analysis, Bucket, Dimension, Selection};
use rusqlite::Connection;
use serde_json::json;

fn message(id: &str, session: &str, input: u64) -> String {
    let mut line: serde_json::Value = serde_json::from_str(&claude(id, input)).unwrap();
    line["sessionId"] = json!(session);
    line["message"]["model"] = json!("claude-sonnet-4-6");
    format!("{line}\n")
}

fn page(db: &Path, paths: &SourcePaths, selection: Selection) -> Analysis {
    let reader = ReportReader::open(db).unwrap();
    let query = Query::default();
    let (version, _) = reader
        .report_interruptible(&query, false, || false)
        .unwrap()
        .unwrap();
    let mut result = reader
        .analysis(&query, version, &selection, || false)
        .unwrap()
        .unwrap();
    titles::load(&reader, paths, &selection, &mut result, || false);
    result
}

fn bucket(source: Source, id: &str) -> Bucket {
    Bucket::Known(format!(
        "{}:{}",
        fingerprint(source, "session", id),
        source.id()
    ))
}

fn directories() -> Selection {
    Selection {
        dimension: Dimension::Directory,
        ..Selection::default()
    }
}

fn directory(source: Source, path: &str) -> Bucket {
    Bucket::Known(format!(
        "{}:{}",
        fingerprint(source, "directory", path),
        source.id()
    ))
}

#[test]
fn codex_matches_full_paths_from_state_or_the_original_turn_in_plain_and_archived_logs() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("stats.sqlite3");
    let home = root.path().join("示例 Codex");
    let live = home.join("sessions");
    let archived = home.join("archived_sessions");
    fs::create_dir_all(&live).unwrap();
    fs::create_dir(&archived).unwrap();
    let paths = SourcePaths {
        codex: home.display().to_string(),
        ..absent_sources(root.path())
    };
    let a = r"C:\开发 项目\客户端";
    let b = r"\\server\share\客户端";
    let c = "/usr/local/Work Area";
    let turn = |cwd: &str, id: &str| {
        format!(
            "{}\n{}\n",
            json!({"type":"turn_context","payload":{"cwd":cwd,"turn_id":id}}),
            json!({"type":"token_usage_record","timestamp":"2026-12-02T03:00:00Z","payload":{
                "response_id":id,"turn_id":id,"model":"gpt-5.4","usage":{"input_tokens":50,"output_tokens":10}
            }})
        )
    };
    let meta = |id: &str| format!("{}\n", json!({"type":"session_meta","payload":{"id":id}}));
    let plain = live.join("普通 文件.jsonl");
    let compressed = archived.join("旧 档案.jsonl.zst");
    fs::write(
        &plain,
        meta("s") + &turn(a, "one") + "{bad}\n" + &turn(b, "two"),
    )
    .unwrap();
    fs::write(
        &compressed,
        archive((meta("t") + &turn(c, "three")).as_bytes()),
    )
    .unwrap();
    let mut store = Store::open(&db).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let from_logs = page(&db, &paths, directories());
    assert_eq!(from_logs.matched.total, Some(180));
    assert_eq!(from_logs.directory_paths.len(), 3);
    for path in [a, b, c] {
        assert_eq!(
            from_logs.directory_paths[&directory(Source::Codex, path)],
            path
        );
    }
    fs::rename(&plain, root.path().join("offline")).unwrap();
    let state = Connection::open(home.join("state_5.sqlite")).unwrap();
    state.execute_batch(r"PRAGMA journal_mode=WAL; CREATE TABLE threads(id TEXT, cwd TEXT);
        INSERT INTO threads VALUES ('s','C:\错误目录\客户端'),('else','C:\开发 项目\客户端\'),('bad',NULL);").unwrap();
    let only_archive = page(&db, &paths, directories());
    assert_eq!(only_archive.directory_paths.len(), 1);
    assert_eq!(only_archive.matched, from_logs.matched);
    state
        .execute(
            "INSERT INTO threads VALUES ('a',?1),('b',?2)",
            [r"\\?\C:\开发 项目\客户端", r"\\?\UNC\server\share\客户端"],
        )
        .unwrap();
    let from_state = page(&db, &paths, directories());
    assert_eq!(from_state.directory_paths, from_logs.directory_paths);
    assert_eq!(from_state.matched, from_logs.matched);
    let details = page(
        &db,
        &paths,
        Selection {
            directory: Some(directory(Source::Codex, b)),
            ..Default::default()
        },
    );
    assert_eq!(details.directory_paths.len(), 1);
    assert_eq!(details.directory_paths[&directory(Source::Codex, b)], b);
    assert_eq!(details.matched.total, Some(60));
}

#[test]
fn names_are_tool_scoped_read_only_and_refresh_without_usage_writes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("stats.sqlite3");
    let home = temp.path().join("合成 Codex");
    let codex_logs = home.join("sessions").join("2026");
    let claude_logs = temp.path().join("合成 Claude").join("projects");
    fs::create_dir_all(&codex_logs).unwrap();
    fs::create_dir_all(&claude_logs).unwrap();
    let codex_log = codex_logs.join("test.jsonl");
    let claude_log = claude_logs.join("移动后 改名.jsonl");
    let index = home.join("session_index.jsonl");
    let state = home.join("state_5.sqlite");
    let mut paths = SourcePaths {
        claude: claude_logs.display().to_string(),
        codex: codex_log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&path).unwrap();
    let mut log = File::create(&codex_log).unwrap();
    for thread in ["same", "db", "index", "unnamed"] {
        writeln!(log, "{}", json!({"type":"token_usage_record","timestamp":"2026-12-02T03:00:00Z",
            "payload":{"thread_id":thread,"response_id":thread,"model":"gpt-5.4","usage":{"input_tokens":10,"output_tokens":3}}})).unwrap();
    }
    fs::write(
        &index,
        concat!(
            "{\"id\":\"same\",\"thread_name\":\"older\"}\n",
            "not JSON\n{\"id\":\"index\",\"thread_name\":\"before\"}\n",
            "{\"id\":\"index\",\"thread_name\":\"New\\nname\"}\n",
            "{\"id\":\"index\",\"thread_name\":42}\n",
            "{\"id\":\"index\",\"thread_name\":\"   \"}\n",
            "{\"id\":\"index\",\"thread_name\":\"partial\"}"
        ),
    )
    .unwrap();
    let cx = Connection::open(&state).unwrap();
    cx.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE threads(id TEXT PRIMARY KEY, name TEXT, title TEXT);
         INSERT INTO threads VALUES ('same','手动命名','private prompt'),('db','DB only',''),
           ('index',NULL,''),('unnamed',NULL,'private prompt');",
    )
    .unwrap();
    let mut text = message("a", "same", 20) + &message("b", "other", 30);
    text.push_str(concat!(
        "{\"type\":\"ai-title\",\"sessionId\":\"same\",\"aiTitle\":\"generated\"}\n",
        "{\"type\":\"custom-title\",\"sessionId\":\"same\",\"customTitle\":\"custom\"}\n",
        "{\"type\":\"ai-title\",\"sessionId\":\"same\",\"aiTitle\":\"newer generated\"}\n",
        "{\"type\":\"ai-title\",\"sessionId\":\"other\",\"aiTitle\":\"generated\"}\n",
        "{\"type\":\"custom-title\",\"customTitle\":\"no ID\"}\n",
        "{\"type\":\"custom-title\",\"sessionId\":\"same\",\"customTitle\":7}\n",
        "{\"type\":\"user\",\"sessionId\":\"other\",\"customTitle\":\"private prompt\"}\n",
        "{\"type\":\"custom-title\",\"sessionId\":\"same\",\"customTitle\":\"更名\"}"
    ));
    fs::write(&claude_log, &text).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let first = page(&path, &paths, Selection::default());
    let same = bucket(Source::Claude, "same");
    assert_eq!(first.rows.len(), 6);
    assert_eq!(first.session_names.len(), 5);
    assert_eq!(
        first.session_names[&bucket(Source::Codex, "same")],
        "手动命名"
    );
    assert_eq!(first.session_names[&bucket(Source::Codex, "db")], "DB only");
    assert_eq!(
        first.session_names[&bucket(Source::Codex, "index")],
        "New name"
    );
    assert_eq!(first.session_names[&same], "custom");
    assert_eq!(
        first.session_names[&bucket(Source::Claude, "other")],
        "generated"
    );
    assert_eq!(fs::read_to_string(&claude_log).unwrap(), text);
    let directory = page(
        &path,
        &paths,
        Selection {
            dimension: Dimension::Directory,
            ..Default::default()
        },
    );
    assert!(directory.session_names.is_empty());
    let mut append = fs::OpenOptions::new()
        .append(true)
        .open(&claude_log)
        .unwrap();
    writeln!(append).unwrap();
    let details = page(
        &path,
        &paths,
        Selection {
            session: Some(same.clone()),
            ..Default::default()
        },
    );
    assert_eq!(details.session_names.len(), 1);
    assert_eq!(details.session_names[&same], "更名");
    assert_eq!(details.events.len(), 1);
    paths.codex = home.display().to_string();
    let mut append_index = fs::OpenOptions::new().append(true).open(&index).unwrap();
    writeln!(append_index).unwrap();
    cx.execute_batch("DROP TABLE threads; CREATE TABLE threads(id TEXT, title TEXT);")
        .unwrap();
    let second = page(&path, &paths, Selection::default());
    assert_eq!(
        second.session_names[&bucket(Source::Codex, "index")],
        "partial"
    );
    assert_eq!(
        second.session_names[&bucket(Source::Codex, "same")],
        "older"
    );
    assert!(
        !second
            .session_names
            .contains_key(&bucket(Source::Codex, "db"))
    );
    let offline = page(&path, &absent_sources(temp.path()), Selection::default());
    assert!(offline.session_names.is_empty());
    assert_eq!(first.matched, offline.matched);
    assert_eq!(second.matched, first.matched);
    drop(store);
    let bytes = fs::read(path).unwrap();
    for name in [
        "手动命名",
        "custom",
        "generated",
        "private prompt",
        "New name",
    ] {
        assert!(memchr::memmem::find(&bytes, name.as_bytes()).is_none());
    }
}

#[test]
fn a_claude_sidecar_can_name_only_its_own_known_session() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("usage.sqlite3");
    let log = temp.path().join("abc-123.jsonl");
    let dir = temp.path().join("abc-123");
    fs::create_dir(&dir).unwrap();
    let sidecar = dir.join("custom-title.json");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&db).unwrap();
    fs::write(
        &log,
        message("a", "abc-123", 21)
            + &format!(
                "{}\n",
                json!({"type":"ai-title","sessionId":"abc-123","aiTitle":"自动标题"})
            )
            + &message("b", "elsewhere", 1),
    )
    .unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let key = bucket(Source::Claude, "abc-123");
    for (body, expected) in [
        (r#"{"customTitle":"本机改名"}"#, "本机改名"),
        (
            r#"{"customTitle":"其他会话","sessionId":"elsewhere"}"#,
            "自动标题",
        ),
        ("{bad", "自动标题"),
    ] {
        fs::write(&sidecar, body).unwrap();
        let result = page(&db, &paths, Selection::default());
        assert_eq!(result.session_names.len(), 1);
        assert_eq!(result.session_names[&key], expected);
    }
}
