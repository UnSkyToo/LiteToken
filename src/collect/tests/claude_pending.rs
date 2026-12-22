use super::*;

fn scan(db: &Path, log: &Path, total: u64) -> SourceStats {
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(db.parent().unwrap())
    };
    let mut store = Store::open(db).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[0].io_errors, 0);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(total)
    );
    stats.into_iter().next().unwrap()
}

fn append(log: &Path, line: &str) -> u64 {
    let mut file = fs::OpenOptions::new().append(true).open(log).unwrap();
    writeln!(file, "{line}").unwrap();
    line.len() as u64 + 1
}

#[test]
fn nonzero_replay_waits_for_components_then_drops_the_prior_reported_total() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("记录 重放.jsonl");
    let db = temp.path().join("usage.sqlite3");
    let msg = |session: &str, usage: serde_json::Value| {
        serde_json::json!({
            "type":"assistant","sessionId":session,"timestamp":"2026-12-02T03:00:00Z",
            "message":{"id":"m","model":"claude-sonnet-4-6","usage":usage}
        })
        .to_string()
    };
    let first = msg(
        "old",
        serde_json::json!({"input_tokens":100,"output_tokens":10,
        "cache_read_input_tokens":0,"cache_creation_input_tokens":0,"total_tokens":110}),
    );
    replace_claude_log(&log, &format!("{first}\n"), 1);
    scan(&db, &log, 110);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let session = || {
        conn.query_row("SELECT session_key FROM event_attribution", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    let old = session();
    let part = msg("new", serde_json::json!({"input_tokens":5}));
    replace_claude_log(&log, &format!("{part}\n"), 2);
    scan(&db, &log, 110);
    assert_eq!(session(), old);
    append(
        &log,
        &msg(
            "new",
            serde_json::json!({"output_tokens":3,
        "cache_read_input_tokens":0,"cache_creation_input_tokens":0}),
        ),
    );
    scan(&db, &log, 8);
    assert_eq!(
        session(),
        crate::domain::fingerprint(Source::Claude, "session", "new")
    );
    // Recreate the stale v14 total with its still-complete pending evidence.
    conn.execute_batch("INSERT INTO claude_pending SELECT * FROM claude_observations;
        INSERT INTO claude_attribution SELECT event_key,origin,1,session_key,directory_key FROM claude_attribution WHERE pending=0;
        UPDATE claude_observations SET reported_total=-9223372036854775698;
        UPDATE usage_events SET total_tokens=-9223372036854775698;
        PRAGMA user_version=14;").unwrap();
    scan(&db, &log, 8);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM claude_pending", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn truncation_between_batches_aborts_before_checkpointing_an_incomplete_line() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("stats.db");
    let path = dir.path().join("截断 恢复.jsonl");
    let original = format!("{}\n{}\n", claude("a", 99), claude("a", 98));
    let first = format!("{}\n", claude("a", 10));
    replace_claude_log(&path, &original, 1);
    scan(&db, &path, 116);
    replace_claude_log(&path, &first, 2);
    scan(&db, &path, 116);
    let batch = format!("{}\n", claude("b", 5)).repeat(BATCH_EVENTS);
    let padding = " ".repeat(READ_BUFFER * 2);
    let complete = format!("{first}{batch}{padding}{}\n", claude("c", 6));
    let body = format!("{complete}{}\n", claude("a", 11));
    replace_claude_log(&path, &body, 3);
    let cut = complete.len() + 80;
    let mut store = Store::open(&db).unwrap();
    let file = RolloutPath::new(Source::Claude, path.clone(), RolloutKind::Plain);
    let mut changed = false;
    let result = scan_file(
        Source::Claude,
        &file,
        &RolloutCatalog::new(),
        &mut store,
        &mut SourceStats::default(),
        &mut |_| {
            if !changed {
                changed = true;
                File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(cut as u64)
                    .unwrap();
            }
        },
    );
    assert!(matches!(result, Err(ScanError::File)));
    let cursor = store.cursor(&file.key).unwrap().unwrap();
    assert_eq!(cursor.offset, (first.len() + batch.len()) as u64);
    drop(store);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&body.as_bytes()[cut..])
        .unwrap();
    scan(&db, &path, 28 + 22 + 23);
}

#[test]
fn a_missing_stamp_checks_the_whole_prefix_even_with_an_empty_saved_guard() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("无 标记.jsonl");
    let pad = "x".repeat(GUARD_BYTES as usize + 1);
    let cursor = Cursor {
        offset: (pad.len() * 2 + 1) as u64,
        ..Cursor::default()
    };
    let mut stats = SourceStats::default();
    let mut digest = |middle| {
        replace_claude_log(&log, &format!("{pad}{middle}{pad}"), 1);
        let mut reader = BufReader::new(File::open(&log).unwrap());
        claude::verify_prefix(&mut reader, &cursor, None, &mut stats)
            .unwrap()
            .unwrap()
    };
    assert!(digest('a') != digest('b'));
    assert_eq!(stats.claude_verified_bytes, 2 * cursor.offset);
}

#[test]
fn interrupted_scan_resumes_the_unread_batch_with_an_unchanged_file_stamp() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("未完成 批次.jsonl");
    let db = temp.path().join("usage.sqlite3");
    let prefix = format!("{}\n", claude("a", 11)).repeat(BATCH_EVENTS);
    let tail = format!("{}\n", claude("b", 12));
    replace_claude_log(&log, &format!("{prefix}{tail}"), 1);
    let key = file_key(Source::Claude, &log);
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&db).unwrap();
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER interrupt_batch BEFORE UPDATE ON sync_cursors
         BEGIN SELECT RAISE(ABORT,'synthetic second batch failure'); END;",
        )
        .unwrap();
    assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
    let cursor = store.cursor(&key).unwrap().unwrap();
    assert_eq!(cursor.offset, prefix.len() as u64);
    assert!(cursor.guard.is_empty());
    drop(store);
    connection
        .execute_batch("DROP TRIGGER interrupt_batch")
        .unwrap();
    let resumed = scan(&db, &log, 28 + 29);
    assert_eq!(resumed.claude_verified_bytes, cursor.offset);
    assert_eq!(resumed.claude_parsed_bytes, tail.len() as u64);
}

#[test]
fn v7_pending_rebuilds_once_then_only_parses_appends_even_with_an_absent_message() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("旧库 分片.jsonl");
    let db = temp.path().join("usage.sqlite3");
    let pad = serde_json::json!({"type":"user","text":"x".repeat(512 * 1024)});
    let previous = format!(
        "{pad}\n{}\n{}\n{}\n",
        claude("a", 99),
        claude("a", 98),
        claude("b", 88)
    );
    replace_claude_log(&log, &previous, 1);
    scan(&db, &log, 99 + 88 + 34);
    let revised = format!("{pad}\n{}\n", claude("a", 10));
    replace_claude_log(&log, &revised, 2);
    scan(&db, &log, 99 + 88 + 34);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "DROP TABLE claude_prefixes;
         DROP TABLE claude_pending;
         UPDATE sync_cursors SET guard='pending:old';
         PRAGMA user_version=7;",
        )
        .unwrap();
    let mut length = revised.len() as u64;
    let rebuilt = scan(&db, &log, 99 + 88 + 34);
    assert_eq!(rebuilt.claude_parsed_bytes, length);
    let idle = scan(&db, &log, 99 + 88 + 34);
    assert_eq!(idle.claude_parsed_bytes, 0);
    let trusted = change::stamp(&File::open(&log).unwrap()).is_some();
    assert_eq!(idle.claude_verified_bytes, if trusted { 0 } else { length });

    let mut verified = 0;
    let mut parsed = 0;
    let mut full_replays = 0;
    for (id, input, total) in [
        ("c", 1, 99 + 88 + 1 + 51),
        ("a", 11, 11 + 88 + 1 + 51),
        ("c", 2, 11 + 88 + 2 + 51),
        ("b", 20, 11 + 20 + 2 + 51),
    ] {
        let added = append(&log, &claude(id, input));
        let stats = scan(&db, &log, total);
        assert_eq!(stats.claude_verified_bytes, length);
        assert_eq!(stats.claude_parsed_bytes, added);
        length += added;
        verified += stats.claude_verified_bytes;
        parsed += stats.claude_parsed_bytes;
        full_replays += length;
    }
    eprintln!(
        "Claude idle verified {} bytes, appends verified {verified} bytes, parsed {parsed} bytes vs {full_replays} bytes for full replays",
        idle.claude_verified_bytes
    );
    let pending: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM claude_pending", [], |row| row.get(0))
        .unwrap();
    assert_eq!(pending, 0);
}

#[test]
fn missing_fields_can_decrease_on_append_and_rollback_with_the_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("缺失 分项.jsonl");
    let db = temp.path().join("usage.sqlite3");
    replace_claude_log(&log, &format!("{}\n", claude("a", 99)), 1);
    scan(&db, &log, 116);
    let partial = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"a","usage":{"input_tokens":10}}}"#;
    replace_claude_log(&log, &format!("{partial}\n"), 2);
    scan(&db, &log, 116);
    let extra = claude("a", 11).replace(r#""output_tokens":7"#, r#""output_tokens":1"#);
    let added = append(&log, &extra);
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_pending BEFORE UPDATE ON sync_cursors
         BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;",
        )
        .unwrap();
    {
        let mut store = Store::open(&db).unwrap();
        let paths = SourcePaths {
            claude: log.display().to_string(),
            ..absent_sources(temp.path())
        };
        assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(116)
        );
        let fragments: i64 = connection
            .query_row(
                "SELECT fragments FROM claude_pending WHERE event_key='message:a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fragments, 1);
    }
    connection
        .execute_batch("DROP TRIGGER reject_pending")
        .unwrap();
    assert_eq!(scan(&db, &log, 22).claude_parsed_bytes, added);
}

#[test]
fn returning_to_an_old_path_cannot_apply_the_same_fragments_twice() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("原 文件.jsonl");
    let moved = temp.path().join("移动 后.jsonl");
    let db = temp.path().join("usage.sqlite3");
    replace_claude_log(&log, &format!("{}\n", claude("a", 99)), 1);
    scan(&db, &log, 116);
    fs::rename(&log, &moved).unwrap();
    append(&moved, &claude("a", 50));
    scan(&db, &moved, 116);
    fs::rename(&moved, &log).unwrap();
    append(&log, &claude("a", 40));
    scan(&db, &log, 116);
    let fragments: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT fragments FROM claude_observations WHERE event_key='message:a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fragments, 3);
    replace_claude_log(&log, &format!("{}\n", claude("a", 10)).repeat(3), 2);
    scan(&db, &log, 27);
}

#[test]
fn returning_over_an_identical_copy_rebuilds_the_original_pending_fragment() {
    for upgrade in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("原 路径.jsonl");
        let moved = temp.path().join("移出 记录.jsonl");
        let db = temp.path().join("usage.sqlite3");
        let previous = format!("{}\n{}\n", claude("a", 99), claude("a", 98));
        let partial = format!("{}\n", claude("a", 10));
        replace_claude_log(&log, &previous, 1);
        scan(&db, &log, 116);
        replace_claude_log(&log, &partial, 2);
        scan(&db, &log, 116);

        // The path's newest checkpoint belongs to another file with exactly
        // the same bytes. The original's first line is still just one fragment.
        fs::rename(&log, &moved).unwrap();
        replace_claude_log(&log, &partial, 3);
        scan(&db, &log, 116);
        if upgrade {
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute_batch(
                    "DROP TABLE claude_prefixes;
                     DROP TABLE claude_pending;
                     PRAGMA user_version=7;",
                )
                .unwrap();
        }
        fs::rename(&moved, &log).unwrap();
        scan(&db, &log, 116);
        let fragments: i64 = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT fragments FROM claude_pending WHERE event_key='message:a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fragments, 1);
        let added = append(&log, &claude("a", 11));
        assert_eq!(scan(&db, &log, 28).claude_parsed_bytes, added);
    }
}
