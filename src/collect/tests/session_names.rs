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

#[test]
fn five_tools_with_the_same_id_keep_titles_scoped_across_pages_and_backups() {
    use crate::domain::{UsageOptions, UsagePosition, UsageSort};
    use crate::store::{analysis::Inference, backup};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("五来源 测试");
    let db = tmp.path().join("litetoken.sqlite3");
    let logs = root.join("codex/sessions");
    let agy = root.join("antigravity-cli");
    let brain = agy.join("brain");
    let chats = root.join("gemini/chats");
    for dir in [&logs, &brain, &chats] {
        fs::create_dir_all(dir).unwrap();
    }
    let paths = SourcePaths {
        claude: root.join("session.jsonl").display().to_string(),
        codex: logs.display().to_string(),
        opencode: root.join("opencode.db").display().to_string(),
        gemini: chats.display().to_string(),
        antigravity: brain.display().to_string(),
    };
    let path = r"C:\中文 示例\demo";
    let when = "2026-12-01T10:00:00Z";
    let write = |file: &Path, rows: &[serde_json::Value]| {
        fs::write(
            file,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
    };
    write(
        Path::new(&paths.claude),
        &[
            json!({"type":"assistant","timestamp":when,"sessionId":"same","cwd":path,
               "message":{"id":"a","model":"claude-sonnet-4-6","usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}),
            json!({"type":"custom-title","sessionId":"same","customTitle":"Claude 合成标题"}),
        ],
    );
    write(
        &logs.join("test.jsonl"),
        &[
            json!({"type":"session_meta","payload":{"id":"same"}}),
            json!({"type":"turn_context","payload":{"cwd":path}}),
            json!({"type":"token_usage_record","timestamp":when,"payload":{"response_id":"a","model":"gpt-5.4","usage":{"input_tokens":10,"output_tokens":2}}}),
        ],
    );
    write(
        &root.join("codex/session_index.jsonl"),
        &[json!({"id":"same","thread_name":"Codex 合成标题"})],
    );
    let open = Connection::open(&paths.opencode).unwrap();
    open.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
        CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT);
        INSERT INTO session VALUES ('same','OpenCode 合成标题');").unwrap();
    open.execute(
        "INSERT INTO message VALUES('a','same',1781000000000,1781000000010,?1)",
        [
            json!({"role":"assistant","modelID":"gpt-5.4","time":{"completed":1781000000010_i64},
            "tokens":{"input":10,"output":2},"path":{"cwd":path}})
            .to_string(),
        ],
    )
    .unwrap();
    fs::write(chats.parent().unwrap().join(".project_root"), path).unwrap();
    write(
        &chats.join("session-one.jsonl"),
        &[
            json!({"sessionId":"same","projectHash":"e134087958dd4ccc0c00d61b2c014e9a30369564b8ca8447f5ae63d140ad745e"}),
            json!({"type":"gemini","id":"a","timestamp":when,"tokens":{"input":10,"output":2}}),
            json!({"$set":{"summary":"Gemini 合成标题"}}),
        ],
    );
    let index = Connection::open(agy.join("conversation_summaries.db")).unwrap();
    index.execute_batch(r#"CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT);
        INSERT INTO conversation_summaries VALUES ('same','AGY 合成标题','["file:///C:/中文%20示例/demo"]');"#).unwrap();
    write(
        &brain.join("transcript_full.jsonl"),
        &[
            json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":1,"session_id":"same",
                "created_at":when,"input_tokens":10,"output_tokens":2}),
        ],
    );
    let names = [
        (Source::Claude, "Claude 合成标题"),
        (Source::Codex, "Codex 合成标题"),
        (Source::OpenCode, "OpenCode 合成标题"),
        (Source::Gemini, "Gemini 合成标题"),
        (Source::Antigravity, "AGY 合成标题"),
    ];
    let mut writer = Store::open(&db).unwrap();
    synchronize(&mut writer, &paths, |_, _| {}).unwrap();
    let q = Query::default();
    let reference = writer.report(&q).unwrap();
    for entry in &reference.sources {
        assert_eq!(entry.totals.total, Some(12), "{entry:?}");
    }
    assert_eq!(
        (reference.totals.records, reference.totals.total),
        (5, Some(60))
    );
    let reader = ReportReader::open(&db).unwrap();
    let version = reader
        .report_interruptible(&q, false, || false)
        .unwrap()
        .unwrap()
        .0;
    for refreshed in [false, true] {
        if refreshed {
            writer.refresh_rollups().unwrap();
            synchronize(&mut writer, &paths, |_, _| {}).unwrap();
            assert_eq!(
                reader
                    .report_interruptible(&q, false, || false)
                    .unwrap()
                    .unwrap()
                    .0,
                version
            );
        }
        let list = page(&db, &paths, Selection::default());
        assert_eq!(list.identified, reference.totals);
        assert_eq!(list.session_names.len(), 5);
        let dirs = page(&db, &paths, directories());
        assert_eq!(dirs.direct.records, 3);
        let expected_workspaces = if cfg!(windows) { 2 } else { 1 };
        assert_eq!(
            dirs.inference_totals[Inference::Workspace as usize].records,
            expected_workspaces
        );
        assert_eq!(dirs.matched, reference.totals);
        let direct = page(
            &db,
            &paths,
            Selection {
                confirmed_only: true,
                ..directories()
            },
        );
        assert_eq!(direct.identified.records, 3);
        assert_eq!(direct.matched, dirs.matched);
        for (source, name) in names {
            let key = bucket(source, "same");
            assert_eq!(list.session_names[&key], name);
            let dir = directory(source, path);
            if cfg!(windows) || source != Source::Gemini {
                assert_eq!(dirs.directory_paths[&dir], path);
            }
            let selection = Selection {
                session: Some(key),
                ..Default::default()
            };
            let card = page(&db, &paths, selection);
            assert_eq!(card.events.len(), 1);
            assert_eq!(
                card.events[0].session.as_ref().unwrap().title.as_deref(),
                Some(name)
            );
        }
        for sort in [UsageSort::Time, UsageSort::Cost, UsageSort::Tokens] {
            let mut details = reader
                .usage_page(
                    &q,
                    UsageOptions {
                        sort,
                        ..Default::default()
                    },
                    &UsagePosition::FirstAt(version),
                    false,
                )
                .unwrap();
            titles::load_usage(&reader, &paths, &mut details, || false);
            assert_eq!(details.rows.len(), 5);
            for (source, name) in names {
                let row = details
                    .rows
                    .iter()
                    .find(|row| row.cursor.source == source.id())
                    .unwrap();
                assert_eq!(row.session.as_ref().unwrap().title.as_deref(), Some(name));
            }
            titles::load_usage(&reader, &absent_sources(tmp.path()), &mut details, || false);
            assert!(
                details
                    .rows
                    .iter()
                    .all(|row| row.session.as_ref().unwrap().title.is_none())
            );
        }
    }
    let snapshot = tmp.path().join("合成备份.sqlite3");
    backup::create(&db, &snapshot).unwrap();
    let bytes = fs::read(&snapshot).unwrap();
    for raw in ["合成标题", path] {
        assert!(!bytes.windows(raw.len()).any(|w| w == raw.as_bytes()));
    }
    let restored = tmp.path().join("恢复.sqlite3");
    backup::stage_restore(&restored, &snapshot).unwrap();
    backup::apply_pending(&restored).unwrap();
    assert_eq!(
        Store::open(&restored).unwrap().report(&q).unwrap(),
        reference
    );
    assert_eq!(
        page(&restored, &paths, Selection::default())
            .session_names
            .len(),
        5
    );
}

#[test]
fn opencode_titles_follow_committed_renames_without_syncing_or_storing_them() {
    let root = tempfile::tempdir().unwrap();
    let usage = root.path().join("litetoken.sqlite3");
    let logs = root.path().join("合成 数据");
    fs::create_dir(&logs).unwrap();
    let path = logs.join("opencode.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT,time_updated INTEGER);
         CREATE TABLE session_v2(id TEXT PRIMARY KEY,title TEXT,time_updated INTEGER);
         INSERT INTO session VALUES ('old','原始标题',1),('same','同版旧表',7),
            ('newer','新名称',9),('blank','完整标题',1),('irrelevant','不在页面',1);
         INSERT INTO session_v2 VALUES ('new','  中文'||char(10)||'标题  ',3),
            ('same','同版新表',7),('newer','过期名称',8),('blank','   ',9),
            ('bad',x'0041',4),('invalid',CAST(x'ff' AS TEXT),5);",
    ).unwrap();
    let data =
        json!({"role":"assistant","modelID":"gpt-5.4","time":{"completed":1_781_000_000_111_i64},
        "tokens":{"input":10,"output":2}})
        .to_string();
    for id in ["new", "same", "newer", "blank", "bad", "invalid"] {
        db.execute(
            "INSERT INTO session_message VALUES (?1,?1,'assistant',1781000000000,1781000000001,?2)",
            rusqlite::params![id, data],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO message VALUES ('v1','old',1781000000000,1781000000001,?1)",
        [&data],
    )
    .unwrap();
    let mut paths = SourcePaths {
        opencode: logs.display().to_string(),
        ..absent_sources(root.path())
    };
    let mut store = Store::open(&usage).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let first = page(&usage, &paths, Selection::default());
    assert_eq!(first.matched.total, Some(84));
    assert_eq!(first.session_names.len(), 5);
    let key = |id| bucket(Source::OpenCode, id);
    for (id, name) in [
        ("old", "原始标题"),
        ("same", "同版新表"),
        ("newer", "新名称"),
        ("new", "中文 标题"),
        ("blank", "完整标题"),
    ] {
        assert_eq!(first.session_names[&key(id)], name);
    }
    let selected = Selection {
        session: Some(key("new")),
        ..Default::default()
    };
    paths.opencode = path.display().to_string();
    db.execute_batch("BEGIN IMMEDIATE; UPDATE session_v2 SET title='提交后的名称' WHERE id='new';")
        .unwrap();
    let prior = page(&usage, &paths, selected.clone());
    assert_eq!(prior.session_names[&key("new")], "中文 标题");
    db.execute_batch("COMMIT;").unwrap();
    let after = page(&usage, &paths, selected.clone());
    assert_eq!(after.session_names.len(), 1);
    assert_eq!(after.session_names[&key("new")], "提交后的名称");
    assert_eq!(
        after.events[0].session.as_ref().unwrap().title.as_deref(),
        Some("提交后的名称")
    );
    assert_eq!(prior.matched, after.matched);
    paths.opencode = logs.join("离线.db").display().to_string();
    let offline = page(&usage, &paths, selected);
    assert!(offline.session_names.is_empty());
    assert_eq!(offline.matched, after.matched);
    assert!(!Path::new(&paths.opencode).exists());
    drop(store);
    let bytes = fs::read(&usage).unwrap();
    for title in ["提交后的名称", "同版新表", "原始标题"] {
        assert!(!bytes.windows(title.len()).any(|w| w == title.as_bytes()));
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
fn opencode_title_lookup_is_scoped_cancellable_and_tolerates_partial_copies() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("opencode-sessions.db");
    let newer = temp.path().join("opencode-next.db");
    let db = Connection::open(&source).unwrap();
    db.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY,title TEXT,time_updated INTEGER);
         INSERT INTO session VALUES ('same','源标题',1),('other','其他会话',1);
         CREATE TABLE session_v2(id TEXT PRIMARY KEY);",
    )
    .unwrap();
    let db2 = Connection::open(&newer).unwrap();
    db2.execute_batch(
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY,title TEXT,time_updated INTEGER);
         INSERT INTO session_v2 VALUES ('same','最新'||char(8238)||'标题',2);",
    )
    .unwrap();
    fs::write(temp.path().join("opencode-broken.db"), b"invalid").unwrap();
    let usage = temp.path().join("litetoken.sqlite3");
    drop(Store::open(&usage).unwrap());
    let reader = ReportReader::open(&usage).unwrap();
    let key = bucket(Source::OpenCode, "same");
    let mut page = Analysis::default();
    let mut paths = SourcePaths {
        opencode: temp.path().display().to_string(),
        ..absent_sources(temp.path())
    };
    let selected = Selection {
        session: Some(key.clone()),
        ..Default::default()
    };
    titles::load(&reader, &paths, &selected, &mut page, || false);
    assert_eq!(page.session_names.len(), 1);
    assert_eq!(page.session_names[&key], "最新标题");
    paths.opencode = source.display().to_string();
    titles::load(&reader, &paths, &selected, &mut page, || false);
    assert_eq!(page.session_names[&key], "源标题");
    titles::load(&reader, &paths, &selected, &mut page, || true);
    assert!(page.session_names.is_empty());
    let other = Selection {
        session: Some(bucket(Source::Codex, "same")),
        ..Default::default()
    };
    titles::load(&reader, &paths, &other, &mut page, || false);
    assert!(page.session_names.is_empty());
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
    let db = temp.path().join("litetoken.sqlite3");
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
