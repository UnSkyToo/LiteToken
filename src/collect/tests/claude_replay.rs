use super::*;

#[test]
fn claude_merges_interleaved_fragments_across_sync_and_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("Claude 合成.jsonl");
    let database = temp.path().join("litetoken.sqlite3");
    let first = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","model":"claude-sonnet-4-6","usage":{"input_tokens":12,"cache_read_input_tokens":30,"output_tokens":1}}}"#;
    let other = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:01Z","message":{"id":"B","model":"claude-sonnet-4-6","usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}}"#;
    let last = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"cache_creation_input_tokens":8,"output_tokens":5}}}"#;
    fs::write(&log, format!("{first}\n{other}\n")).unwrap();
    let paths = claude_paths(temp.path(), &log);
    {
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(2)
        );
    }
    {
        let mut append = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(append, "{last}").unwrap();
    }
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!(totals.records, 2);
    assert_eq!(totals.total, Some(57));
    assert!(!totals.incomplete);
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[0].changes,
        0
    );
}

#[test]
fn claude_zero_only_fragments_complete_counts_without_empty_events() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("usage.jsonl");
    let partial = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","usage":{"input_tokens":12,"cache_read_input_tokens":30,"output_tokens":1}}}"#;
    let other_zero = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:01Z","message":{"id":"B","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#;
    let completes_a = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"cache_creation_input_tokens":0}}}"#;
    fs::write(&log, format!("{partial}\n{other_zero}\n{completes_a}\n")).unwrap();
    let paths = claude_paths(temp.path(), &log);
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (1, Some(43)));
    assert!(!totals.incomplete);
}

#[test]
fn claude_zero_fragment_keeps_its_model_across_interleaving_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("usage.jsonl");
    let database = temp.path().join("litetoken.sqlite3");
    let first = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#;
    let last = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"output_tokens":5}}}"#;
    fs::write(&log, format!("{first}\n{}\n", claude("B", 1))).unwrap();
    let paths = claude_paths(temp.path(), &log);
    {
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(store.report(&Query::default()).unwrap().totals.records, 1);
    }
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{last}"
    )
    .unwrap();
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store
        .report(&Query {
            model: Some("claude-sonnet-4-6".into()),
            ..Query::default()
        })
        .unwrap()
        .totals;
    assert_eq!((totals.records, totals.total), (1, Some(5)));
    assert_eq!(totals.estimated_usd, Some(75_000_000));
}

#[test]
fn claude_same_named_anonymous_logs_keep_separate_records() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("litetoken.sqlite3");
    let mut store = Store::open(&database).unwrap();
    for (folder, input) in [("甲", 10), ("乙", 20)] {
        let path = temp.path().join(folder).join("usage.jsonl");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let line = format!(
            r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"usage":{{"input_tokens":{input},"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
        );
        fs::write(&path, format!("{line}\n")).unwrap();
    }
    let paths = claude_paths(temp.path(), temp.path());
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[0].changes,
        0
    );
}

#[test]
fn claude_middle_corrections_match_a_fresh_import_and_resume_after_append() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("合成 追加.jsonl");
    let database = temp.path().join("existing.sqlite3");
    let paths = claude_paths(temp.path(), &log);
    let line = |id: &str, input: u64| {
        serde_json::json!({"type":"assistant","timestamp":"2026-12-01T11:12:13Z",
            "message":{"id":id,"model":"claude-sonnet-4-6","usage":{"input_tokens":input,
            "output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}})
        .to_string()
    };
    let pad = serde_json::json!({"type":"user","text":"x".repeat(1300)});
    let after = line("b", 5);
    for (version, input, suffix, total, count) in [
        (1, 10, "", 20, 1),
        (2, 99, "", 109, 1),
        (3, 11, "", 21, 1),
        (4, 23, &after[..20], 33, 1),
        (5, 23, after.as_str(), 48, 2),
    ] {
        let mut body = format!("{pad}\n{}\n{pad}\n{suffix}", line("a", input));
        if count == 2 {
            body.push('\n');
        }
        // Equal lengths and mtime, and the edits are beyond both edge guards.
        replace_claude_log(&log, &body, 1);
        for db in [&database, &temp.path().join(format!("fresh-{version}"))] {
            let mut store = Store::open(db).unwrap();
            let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(
                (stats[0].io_errors, stats[0].skipped, stats[0].conflicts),
                (0, 0, 0)
            );
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!((totals.records, totals.total), (count, Some(total)));
            let repeated = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(repeated[0].changes, 0);
        }
    }
}

#[test]
fn claude_replay_merges_across_batches_before_revising_one_copy() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("原始 记录.jsonl");
    let copy = temp.path().join("副本.jsonl");
    let db = temp.path().join("litetoken.sqlite3");
    let paths = claude_paths(temp.path(), temp.path());
    let body = |input| {
        format!(
            "{}\n{}{}\n",
            claude("shared", input),
            format!("{}\n", claude("other", 1)).repeat(BATCH_EVENTS),
            claude("shared", 22)
        )
    };
    let scan = |expected: u64| {
        let mut store = Store::open(&db).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!((stats[0].io_errors, stats[0].skipped), (0, 0));
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (2, Some(expected + 17 + 18))
        );
    };
    replace_claude_log(&log, &body(90), 1);
    replace_claude_log(&copy, &body(40), 2);
    scan(90);
    replace_claude_log(&log, &body(10), 3);
    scan(40);
    let moved = temp.path().join("移动 副本.jsonl");
    fs::rename(&copy, &moved).unwrap();
    replace_claude_log(&moved, &body(11), 4);
    scan(22);
    // A truncated replay with fewer fragments cannot withdraw previous evidence.
    replace_claude_log(&moved, &format!("{}\n", claude("shared", 7)), 5);
    scan(22);
    let connection = rusqlite::Connection::open(&db).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM claude_observations", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        4
    );
}

#[test]
fn claude_replay_rolls_back_observations_usage_and_cursor_together() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("活跃 会话.jsonl");
    let db = temp.path().join("litetoken.sqlite3");
    let paths = claude_paths(temp.path(), &log);
    let mut store = Store::open(&db).unwrap();
    replace_claude_log(&log, &format!("{}\n", claude("shared", 90)), 1);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let key = file_key(Source::Claude, &log);
    let original = store.cursor(&key).unwrap();
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_checkpoint BEFORE UPDATE ON sync_cursors
         BEGIN SELECT RAISE(ABORT,'synthetic checkpoint failure'); END;",
        )
        .unwrap();
    replace_claude_log(&log, &format!("{}\n", claude("shared", 10)), 2);
    assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
    assert_eq!(store.cursor(&key).unwrap(), original);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(107)
    );
    let raw = connection
        .query_row("SELECT input_tokens FROM claude_observations", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(raw, i64::MIN + 90);
    connection
        .execute_batch("DROP TRIGGER reject_checkpoint")
        .unwrap();
    drop(store);
    let mut reopened = Store::open(&db).unwrap();
    synchronize(&mut reopened, &paths, |_, _| {}).unwrap();
    assert_eq!(
        reopened.report(&Query::default()).unwrap().totals.total,
        Some(27)
    );
}

#[test]
fn claude_inflight_replay_rejects_a_changed_prefix_but_allows_a_later_append() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("写入中 会话.jsonl");
    let db = temp.path().join("litetoken.sqlite3");
    let paths = claude_paths(temp.path(), &log);
    let mut store = Store::open(&db).unwrap();
    let body = |input| format!("{}\n", claude("a", input));
    replace_claude_log(&log, &body(50), 1);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let file = RolloutPath::new(Source::Claude, log.clone(), RolloutKind::Plain);
    let original = store.cursor(&file.key).unwrap();
    replace_claude_log(&log, &body(21), 2);
    let scan = |store: &mut Store, write: &dyn Fn()| {
        scan::plain(
            Source::Claude,
            &file,
            &RolloutCatalog::new(),
            store,
            &mut SourceStats::default(),
            &mut verification::Group::default(),
            &mut |_| write(),
        )
    };
    let result = scan(&mut store, &|| replace_claude_log(&log, &body(11), 2));
    assert!(matches!(result, Err(ScanError::File)));
    assert_eq!(store.cursor(&file.key).unwrap(), original);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(67)
    );
    let result = scan(&mut store, &|| {
        writeln!(
            fs::OpenOptions::new().append(true).open(&log).unwrap(),
            "{}",
            claude("b", 1)
        )
        .unwrap();
    });
    assert!(result.is_ok());
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(28)
    );
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(46)));
}

#[test]
fn claude_a_partial_zero_fragment_does_not_withdraw_a_published_message() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("残缺 会话.jsonl");
    let paths = claude_paths(temp.path(), &log);
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let row = |input| {
        claude("a", input)
            .replace(r#""output_tokens":7"#, r#""output_tokens":0"#)
            .replace(
                r#""cache_read_input_tokens":10"#,
                r#""cache_read_input_tokens":0"#,
            )
    };
    replace_claude_log(&log, &format!("{}\n", row(50)), 1);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let partial = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"a","usage":{"input_tokens":0}}}"#;
    replace_claude_log(&log, &format!("{partial}\n{{\"type\":"), 2);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(50)
    );
    replace_claude_log(&log, &format!("{}\n", row(0)), 3);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(store.report(&Query::default()).unwrap().totals.records, 0);

    // A placeholder can also be followed by the corrected value on a new
    // line, with the same fragment count as the old file at the first cut.
    replace_claude_log(&log, &format!("{}\n", row(50)), 4);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    replace_claude_log(&log, &format!("{partial}\n"), 5);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{}",
        row(11)
    )
    .unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(11)
    );
}

#[test]
fn claude_truncated_replay_resumes_without_counting_retained_fragments_again() {
    for cut in ["newline", "half", "absent"] {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("分段 重写.jsonl");
        let db = temp.path().join("litetoken.sqlite3");
        let paths = claude_paths(temp.path(), &log);
        let first = |input| format!("{}\n", claude("shared", input));
        let second = first(10);
        let head = "{broken}\n";
        let scan = |input: u64, skipped: u64| {
            let mut store = Store::open(&db).unwrap();
            let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(
                (stats[0].skipped, stats[0].io_errors),
                (skipped, 0),
                "{cut}"
            );
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (1, Some(input + 17)),
                "{cut}"
            );
            let count = rusqlite::Connection::open(&db)
                .unwrap()
                .query_row(
                    "SELECT fragments FROM claude_observations WHERE event_key='message:shared'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap();
            assert_eq!(count, 2, "{cut}");
        };
        replace_claude_log(&log, &format!("{head}{}{second}", first(99)), 1);
        scan(99, 1);
        let revised = format!("{head}{}{second}", first(11));
        let split = match cut {
            "newline" => revised.len() - second.len(),
            "half" => revised.len() - second.len() / 2,
            _ => head.len(),
        };
        replace_claude_log(&log, &revised[..split], 2);
        scan(99, 1);
        scan(99, 0);
        let mut append = fs::OpenOptions::new().append(true).open(&log).unwrap();
        append.write_all(&revised.as_bytes()[split..]).unwrap();
        drop(append);
        // The broken header was already diagnosed during the replay.
        scan(11, 0);
        scan(11, 0);
        writeln!(
            fs::OpenOptions::new().append(true).open(&log).unwrap(),
            "{{broken}}"
        )
        .unwrap();
        scan(11, 1);
        replace_claude_log(&log, &format!("{head}{}{second}", first(10)), 4);
        scan(10, 1);
    }
}
