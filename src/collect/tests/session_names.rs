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

fn legacy(db: &Connection) {
    db.execute_batch(
        "DELETE FROM event_attribution WHERE source='claude';
         DELETE FROM claude_attribution;",
    )
    .unwrap();
    db.execute(
        "UPDATE sync_cursors SET state=replace(state, ?1, 'rollout-v4:') WHERE cursor_key GLOB 'claude:*'",
        [rollout_cursor_prefix(Source::Claude)],
    ).unwrap();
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
fn opencode_titles_follow_committed_renames_without_syncing_or_storing_them() {
    let root = tempfile::tempdir().unwrap();
    let usage = root.path().join("usage.sqlite3");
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
    let source = temp.path().join("opencode-legacy.db");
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
    let usage = temp.path().join("usage.sqlite3");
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
fn both_claude_cursor_versions_backfill_only_verified_directories() {
    for old in ["rollout-v4:", "claude-v5:"] {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("usage.sqlite3");
        let logs = root.path().join("旧版 Claude");
        fs::create_dir(&logs).unwrap();
        let paths = SourcePaths {
            claude: logs.display().to_string(),
            ..absent_sources(root.path())
        };
        let mut store = Store::open(&db).unwrap();
        let a = r"C:\样本 甲\工作区";
        let b = r"D:\样本 乙\工作区";
        let usage = |id: &str, cwd: &str| {
            let mut line: serde_json::Value =
                serde_json::from_str(&message(id, "same", 10)).unwrap();
            line["cwd"] = json!(cwd);
            format!("{line}\n")
        };
        let log = logs.join("一.jsonl");
        fs::write(
            &log,
            usage("one", a)
                + &usage("one", a)
                + &usage("two", b)
                + &usage("shared", a)
                + &usage("changed", a)
                + &usage("relative", "./工作区")
                + "{bad}\n",
        )
        .unwrap();
        fs::write(logs.join("二.jsonl"), usage("shared", b)).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let before = store.report(&Query::default()).unwrap().totals;
        assert_eq!(before.total, Some(135));
        let conn = Connection::open(&db).unwrap();
        if old == "rollout-v4:" {
            legacy(&conn);
        } else {
            conn.execute_batch(
                "UPDATE claude_attribution SET directory_key=NULL;
                UPDATE event_attribution SET directory_key=NULL;",
            )
            .unwrap();
            conn.execute(
                "UPDATE sync_cursors SET state=replace(state, ?1, ?2)",
                [rollout_cursor_prefix(Source::Claude), old],
            )
            .unwrap();
        }
        conn.execute_batch(
            "UPDATE claude_observations SET fragments=7 WHERE event_key='message:changed';
             CREATE TRIGGER no_changes BEFORE UPDATE ON usage_events BEGIN SELECT RAISE(ABORT,'rewrite'); END;"
        ).unwrap();
        let mut writer = fs::OpenOptions::new().append(true).open(&log).unwrap();
        let tail = usage("new", a);
        writer.write_all(&tail.as_bytes()[..12]).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(stats[0].changes, 0);
        let result = page(&db, &paths, directories());
        assert_eq!(result.matched, before);
        assert_eq!(result.identified.total, Some(54));
        assert_eq!(result.directory_paths.len(), 2);
        for path in [a, b] {
            assert_eq!(
                result.directory_paths[&directory(Source::Claude, path)],
                path
            );
        }
        assert_eq!(
            result
                .rows
                .iter()
                .find(|e| e.key == Bucket::Conflict)
                .unwrap()
                .totals
                .total,
            Some(27)
        );
        assert_eq!(
            result
                .rows
                .iter()
                .find(|e| e.key == Bucket::Unknown)
                .unwrap()
                .totals
                .total,
            Some(54)
        );
        let sessions = page(&db, &paths, Selection::default());
        assert_eq!(
            sessions.group_count,
            if old == "rollout-v4:" { 2 } else { 1 }
        );
        assert!(sessions.directory_paths.is_empty());
        let unknown = page(&db, &absent_sources(root.path()), directories());
        assert!(unknown.directory_paths.is_empty());
        assert_eq!(unknown.matched, before);
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(stats[0].claude_parsed_bytes, 0);
        writer.write_all(&tail.as_bytes()[12..]).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(stats[0].claude_parsed_bytes, tail.len() as u64);
        let result = page(&db, &paths, directories());
        assert_eq!(result.identified.total, Some(81));
        assert_eq!(result.matched.total, Some(162));
        drop(store);
        drop(conn);
        let data = fs::read(db).unwrap();
        assert!(memchr::memmem::find(&data, "样本 甲".as_bytes()).is_none());
    }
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
fn backfill_is_atomic_preserves_usage_and_resumes_at_the_old_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("旧 会话.jsonl");
    let path = temp.path().join("history.sqlite3");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&path).unwrap();
    let body = message("a", "s", 1)
        + &message("a", "s", 20)
        + &message("b", "s", 10)
        + "{bad}\n"
        + &claude("unknown", 2)
        + "\n";
    fs::write(&log, &body).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let key = file_key(Source::Claude, &log);
    let before = store.report(&Query::default()).unwrap().totals;
    assert_eq!((before.records, before.total), (3, Some(83)));
    assert!(before.estimated_usd.is_some());
    let db = Connection::open(&path).unwrap();
    legacy(&db);
    let old = store.cursor(&key).unwrap().unwrap();
    let generation = || {
        db.query_row("SELECT generation FROM report_version", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let start = generation();
    db.execute_batch(
        "CREATE TRIGGER no_rewrite BEFORE UPDATE ON usage_events BEGIN SELECT RAISE(ABORT,'rewrite'); END;
         CREATE TRIGGER no_insert BEFORE INSERT ON usage_events BEGIN SELECT RAISE(ABORT,'insert'); END;
         CREATE TRIGGER no_delete BEFORE DELETE ON usage_events BEGIN SELECT RAISE(ABORT,'delete'); END;
         CREATE TRIGGER fail BEFORE UPDATE ON sync_cursors BEGIN SELECT RAISE(ABORT,'stop'); END;"
    ).unwrap();
    assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
    assert_eq!(generation(), start);
    assert_eq!(store.cursor(&key).unwrap().unwrap().state, old.state);
    assert_eq!(
        db.query_row("SELECT count(*) FROM claude_attribution", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail;").unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&log).unwrap();
    let tail = message("c", "s", 3);
    writer.write_all(&tail.as_bytes()[..32]).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        (stats[0].changes, stats[0].claude_parsed_bytes),
        (0, old.offset)
    );
    let cursor = store.cursor(&key).unwrap().unwrap();
    assert_eq!(cursor.offset, old.offset);
    assert_eq!(
        parser_state(Source::Claude, &cursor),
        parser_state(Source::Claude, &old)
    );
    assert_eq!(store.report(&Query::default()).unwrap().totals, before);
    let after = generation();
    assert!(after > start);
    let result = page(&path, &paths, Selection::default());
    assert_eq!(
        (result.identified.records, result.identified.total),
        (2, Some(64))
    );
    assert_eq!(result.rows[0].key, bucket(Source::Claude, "s"));
    let stats = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    assert_eq!(stats[0].claude_parsed_bytes, 0);
    assert_eq!(generation(), after);
    db.execute_batch("DROP TRIGGER no_rewrite; DROP TRIGGER no_delete; DROP TRIGGER no_insert;")
        .unwrap();
    writer.write_all(&tail.as_bytes()[32..]).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[0].claude_parsed_bytes, tail.len() as u64);
    let result = page(&path, &paths, Selection::default());
    assert_eq!(
        (result.identified.records, result.matched.total),
        (3, Some(103))
    );
}

#[test]
fn old_claude_files_need_matching_evidence_and_conflicting_copies_stay_separate() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("history.sqlite3");
    let logs = temp.path().join("历史 目录");
    fs::create_dir(&logs).unwrap();
    let paths = SourcePaths {
        claude: logs.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&path).unwrap();
    let one = logs.join("one.jsonl");
    let two = logs.join("two.jsonl");
    fs::write(
        &one,
        message("shared", "aa", 100) + &message("solo", "aa", 25) + &message("stale", "aa", 3),
    )
    .unwrap();
    fs::write(&two, message("shared", "bb", 100)).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let before = store.report(&Query::default()).unwrap().totals;
    let db = Connection::open(&path).unwrap();
    legacy(&db);
    db.execute_batch("UPDATE claude_observations SET fragments=2 WHERE event_key='message:stale'")
        .unwrap();
    let offline = temp.path().join("offline");
    fs::rename(&two, &offline).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let partial = page(&path, &paths, Selection::default());
    assert_eq!(partial.identified.records, 2);
    fs::rename(&offline, &two).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let result = page(&path, &paths, Selection::default());
    assert_eq!(result.matched, before);
    assert_eq!(result.identified.total, Some(42));
    assert_eq!(result.rows[0].key, Bucket::Conflict);
    assert_eq!(result.rows[2].key, Bucket::Unknown);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM claude_observations WHERE origin=''",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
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
