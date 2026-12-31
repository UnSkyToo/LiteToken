use super::*;

fn failed_sync(backend: &Backend, manual: bool) -> SyncStatus {
    backend.sync(manual);
    loop {
        match receive(backend) {
            Update::Sync(status) if status.busy() => continue,
            Update::Sync(status @ SyncStatus::Failed) => return status,
            _ => panic!("expected sync failure"),
        }
    }
}

#[test]
fn sync_failure_identifies_the_source_without_exposing_database_errors() {
    for (manual, table, en, zh, changes) in [
        (
            true,
            "usage_events",
            "Checking Claude Code",
            "检查 Claude Code",
            1,
        ),
        (
            false,
            "usage_events",
            "Checking Claude Code",
            "检查 Claude Code",
            1,
        ),
        (true, "report_hourly", "Summarizing usage", "汇总用量", 0),
    ] {
        let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
        let log = &backend.paths().claude;
        fs::write(log, concat!(
            r#"{"type":"assistant","timestamp":"2026-01-01T04:00:00Z","message":{"id":"private-id","model":"private-model","usage":{"input_tokens":40,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
            "\n"
        )).unwrap();
        // Install the fault only after normal layout validation.
        backend.request_report(ReportTarget::Main, 1, Query::default());
        await_report(&backend, 1, &Query::default());
        let db = rusqlite::Connection::open(dir.path().join(DATABASE_NAME)).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER fail_write BEFORE INSERT ON {table}
             BEGIN SELECT RAISE(ABORT, 'private-path.jsonl private-model SELECT secret'); END;",
        ))
        .unwrap();
        let failed = failed_sync(&backend, manual);
        for (language, expected) in [
            (
                Language::English,
                format!("{en} · Database constraint violation"),
            ),
            (
                Language::SimplifiedChinese,
                format!("{zh} · 数据库约束冲突"),
            ),
        ] {
            language.activate();
            assert_eq!(
                t::sync_issue(&backend, &failed),
                expected,
                "manual={manual} table={table}"
            );
        }
        assert!(!dir.path().join(SYNC_STATE_NAME).exists());
        // An earlier path's issue cannot describe a replacement scan.
        backend.settings.lock().unwrap().paths_generation += 1;
        assert!(t::sync_issue(&backend, &failed).is_empty());
        db.execute_batch("DROP TRIGGER fail_write").unwrap();
        backend.sync(true);
        let done = finish_sync(&backend, None);
        assert_eq!(
            done.completion.unwrap().changes,
            changes,
            "manual={manual} table={table}"
        );
        assert!(backend.sync_issue_text(&failed).is_empty());
        backend.request_report(ReportTarget::Main, 2, Query::default());
        assert_eq!(
            await_report(&backend, 2, &Query::default()).totals.total,
            Some(42)
        );
    }
}

#[test]
fn incompatible_codex_observation_is_reported_without_rewriting_usage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("合成 记录.jsonl");
    let paths = SourcePaths {
        codex: path.display().to_string(),
        ..offline_paths(root.join("missing"))
    };
    save_paths(root, paths);
    let record = serde_json::json!({
        "type":"token_usage_record", "timestamp":"2026-01-01T04:00:00Z", "ordinal":7,
        "payload":{"thread_id":"t","response_id":"r","model":"private-model",
            "usage":{"input_tokens":10,"output_tokens":1}}
    });
    fs::write(&path, format!("{record}\n")).unwrap();
    let backend = Backend::open_in(root.to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    backend.sync(true);
    finish_sync(&backend, None);
    let db = rusqlite::Connection::open(root.join(DATABASE_NAME)).unwrap();
    let encoded = b"\x04private-model";
    assert_eq!(
        db.execute("UPDATE codex_response_observations SET model=?1", [encoded])
            .unwrap(),
        1
    );
    assert_eq!(
        db.execute("UPDATE usage_events SET source_revision=-4", [])
            .unwrap(),
        1
    );
    let snapshot = || {
        db.query_row(
            "SELECT o.model, u.model, u.source_revision, u.total_tokens, c.byte_offset
             FROM codex_response_observations o JOIN usage_events u USING(event_key)
             CROSS JOIN sync_cursors c WHERE u.source='codex'",
            [],
            |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .unwrap()
    };
    let initial = snapshot();
    writeln!(
        fs::OpenOptions::new().append(true).open(path).unwrap(),
        "{record}"
    )
    .unwrap();
    let failed = failed_sync(&backend, true);
    assert_eq!(snapshot(), initial);
    for (language, expected) in [
        (
            Language::SimplifiedChinese,
            "检查 Codex CLI · 用量库含旧版 Codex 二进制型号，当前版本无法读取",
        ),
        (
            Language::English,
            "Checking Codex CLI · Unsupported legacy Codex model encoding in the usage database",
        ),
    ] {
        language.activate();
        assert_eq!(t::sync_issue(&backend, &failed), expected);
    }
}

#[test]
fn sync_state_write_failure_keeps_the_finished_status() {
    let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let blocker = tempfile::Builder::new()
        .prefix(&format!("{SYNC_STATE_NAME}.tmp"))
        .rand_bytes(0)
        .tempdir_in(dir.path())
        .unwrap();
    backend.sync(true);
    let done = SyncStatus::Finished(finish_sync(&backend, None));
    assert_eq!(
        backend.sync_issue_text(&done),
        "同步已完成，但同步状态保存失败"
    );
    assert!(backend.sync_issue_text(&SyncStatus::Failed).is_empty());
    blocker.close().unwrap();
    backend.sync(true);
    finish_sync(&backend, None);
    assert!(backend.sync_issue_text(&done).is_empty());
}

// Closing the front end signals the two workers. Wait until their SQLite
// connections are gone before replacing a file or applying a backup.
fn close(backend: Backend) {
    drop(backend.preferences);
    drop(backend.requests);
    drop(backend.report_ready);
    while backend.updates.recv_timeout(Duration::from_secs(3)).is_ok() {}
    assert!(matches!(
        backend.updates.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn only_the_checked_database_can_reuse_a_full_receipt() {
    use crate::store::backup;
    for scenario in [
        "same",
        "other",
        "missing",
        "restore",
        "failed restore",
        "new path",
        "legacy",
        "legacy retry",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = root.join(DATABASE_NAME);
        let copy = root.join("旧 备份.sqlite3");
        drop(Store::open(&db).unwrap());
        backup::create(&db, &copy).unwrap();
        let claude = root.join("合成 文件夹");
        fs::create_dir(&claude).unwrap();
        fs::write(claude.join("用量.jsonl"), "{\"type\":\"user\"}\n").unwrap();
        let gemini = root.join("合成 Gemini.jsonl");
        fs::write(&gemini, "{\"type\":\"user\"}\n").unwrap();
        let mut paths = SourcePaths {
            claude: claude.display().to_string(),
            gemini: gemini.display().to_string(),
            ..offline_paths(root.join("missing"))
        };
        save_paths(root, paths.clone());
        let open = || Backend::open_in(root.to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
        let backend = open();
        backend.sync(true);
        let first = finish_sync(&backend, None);
        assert_eq!(first.files, 2);
        assert!(backend.sync_history().full.is_some());
        close(backend);

        match scenario {
            "same" => {}
            "other" | "missing" => {
                fs::rename(&db, root.join("original.db")).unwrap();
                if scenario == "other" {
                    drop(Store::open(&db).unwrap());
                }
            }
            "restore" => {
                backup::stage_restore(&db, &copy).unwrap();
                let restored = open();
                assert!(matches!(restored.restore_status(), Some(Ok(_))));
                close(restored);
            }
            "failed restore" => {
                fs::write(root.join(format!("{DATABASE_NAME}.restore-pending")), "bad").unwrap();
            }
            "new path" => {
                paths.claude = root.join("other").display().to_string();
                save_paths(root, paths.clone());
            }
            "legacy" | "legacy retry" => {
                let mut old: serde_json::Value =
                    serde_json::from_slice(&fs::read(root.join(SYNC_STATE_NAME)).unwrap()).unwrap();
                old.as_object_mut().unwrap().remove("database_id");
                save_json(root, SYNC_STATE_NAME, &old).unwrap();
                if scenario == "legacy retry" {
                    fs::write(&gemini, "{bad}\n").unwrap();
                    let partial = open();
                    assert!(finish_sync(&partial, None).completion.is_none());
                    partial.sync(false);
                    let failed = finish_sync(&partial, None);
                    assert!(failed.completion.unwrap().run.full);
                    assert_eq!(failed.skipped, 1);
                    close(partial);
                    fs::write(&gemini, "{\"type\":\"user\"}\n").unwrap();
                }
            }
            _ => unreachable!(),
        }
        let backend = open();
        if scenario == "failed restore" {
            assert!(matches!(backend.restore_status(), Some(Err(_))));
        }
        let reuse = matches!(scenario, "same" | "failed restore");
        let history = reuse || scenario.starts_with("legacy");
        let step = step_worker(&backend, "litetoken-sync");
        if history || scenario == "new path" {
            assert!(finish_sync(&backend, None).completion.is_none());
            assert_eq!(
                backend
                    .source_sync(Source::Gemini)
                    .1
                    .unwrap()
                    .last_success_at,
                Some(first.checked_at)
            );
        }
        backend.sync(false);
        if history || scenario == "new path" {
            // The initial status may already have been sent before we
            // installed the waker. Unblock it if it is still waiting.
            step.send(()).unwrap();
        }
        let Update::Sync(SyncStatus::Searching(run)) = receive(&backend) else {
            panic!("unexpected restored state for {scenario}");
        };
        assert_eq!(run.full, !reuse, "{scenario}");
        assert_eq!(run.previous.is_some(), history, "{scenario}");
        assert_eq!(backend.sync_history().full.is_some(), history, "{scenario}");
        assert_eq!(
            backend.source_sync(Source::Claude).1.is_some(),
            history,
            "{scenario}"
        );
        drop(step);
        let done = finish_sync(&backend, None);
        assert_eq!(done.io_errors, 0, "{scenario}");
        assert!(backend.sync_history().full.is_some(), "{scenario}");
        close(backend);
    }
}

#[test]
fn startup_retry_only_recovers_offline_history_for_the_same_database() {
    for replace in [false, true] {
        let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
        let root = dir.path();
        let paths = backend.paths();
        fs::write(&paths.claude, "{\"type\":\"user\"}\n").unwrap();
        backend.sync(true);
        let first = finish_sync(&backend, None);
        assert_eq!(first.files, 1);
        assert!(backend.sync_history().full.is_some());
        close(backend);
        fs::rename(&paths.claude, root.join("offline")).unwrap();

        // Keep the database and its ID intact but prevent SQLite opening its WAL.
        let blocker = tempfile::Builder::new()
            .prefix(&format!("{DATABASE_NAME}-wal"))
            .rand_bytes(0)
            .tempdir_in(root)
            .unwrap();
        let backend = Backend::open_in(root.to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
        backend.sync(true);
        assert!(matches!(
            receive(&backend),
            Update::Sync(SyncStatus::Searching(_))
        ));
        assert!(matches!(
            receive(&backend),
            Update::Sync(SyncStatus::Failed)
        ));
        assert!(backend.source_sync(Source::Claude).1.is_none());
        assert!(backend.sync_history().full.is_none());
        blocker.close().unwrap();
        if replace {
            let db = root.join(DATABASE_NAME);
            fs::rename(&db, root.join("original.db")).unwrap();
            drop(Store::open(&db).unwrap());
        }

        backend.refresh_tray();
        let retry = finish_sync(&backend, None);
        assert_eq!(retry.files, 0);
        let expected = (!replace).then_some(first.checked_at);
        let saved = load_sync_state(root, &paths);
        assert_eq!(saved.source_sync["claude"].last_success_at, expected);
        assert_eq!(saved.history.full.map(|r| r.completed_at), expected);
        assert_eq!(retry.completion.unwrap().run.full, replace);
        close(backend);
    }
}

#[test]
fn failed_database_open_can_be_retried_immediately() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_paths(root, offline_paths(root.join("missing")));
    // A directory at the database path blocks both reader and writer.
    let blocker = tempfile::Builder::new()
        .prefix(DATABASE_NAME)
        .rand_bytes(0)
        .tempdir_in(root)
        .unwrap();
    let backend = Backend::open_in(root.to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    let receive = || {
        backend
            .updates
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
    };
    backend.sync(true);
    assert!(matches!(receive(), Update::Sync(SyncStatus::Searching(_))));
    assert!(matches!(receive(), Update::Sync(SyncStatus::Failed)));
    assert_eq!(
        backend.sync_issue_text(&SyncStatus::Failed),
        "打开用量库 · 无法打开数据库"
    );
    backend.request_report(ReportTarget::Quick, 1, Query::default());
    assert!(matches!(receive(), Update::ReportError { request_id: 1 }));
    blocker.close().unwrap();
    backend.sync(true);
    assert!(matches!(receive(), Update::Sync(SyncStatus::Searching(_))));
    loop {
        match receive() {
            Update::Sync(SyncStatus::Progress { .. }) => {}
            Update::Sync(SyncStatus::Finished(summary)) if !summary.found => break,
            _ => panic!("expected a successful retry"),
        }
    }
    backend.request_report(ReportTarget::Quick, 2, Query::default());
    assert!(backend.sync_issue_text(&SyncStatus::Failed).is_empty());
    assert_eq!(
        await_report(&backend, 2, &Query::default()).totals.records,
        0
    );
}

#[test]
fn settings_and_imported_usage_survive_restart() {
    assert_eq!(DATABASE_NAME, "litetoken.sqlite3");
    assert_eq!(SYNC_STATE_NAME, "sync-state.json");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let log = root.join("中文 合成项目.jsonl");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..offline_paths(root.join("offline"))
    };
    save_preferences(
        root,
        &Preferences {
            paths: paths.clone(),
            theme: Theme::WarmIndigo,
            language: Language::SimplifiedChinese,
            codex_review_luna: true,
            analysis_names: [("id".to_owned(), "合成别名".to_owned())].into(),
        },
    )
    .unwrap();
    let settings = fs::read(root.join(PREFERENCES_NAME)).unwrap();
    let line = serde_json::json!({
        "type":"assistant","timestamp":"2026-12-13T04:00:00Z",
        "message":{"id":"one","model":"test","usage":{"input_tokens":17,"output_tokens":3,
        "cache_read_input_tokens":0,"cache_creation_input_tokens":0}}
    })
    .to_string();
    // Reopening with an empty log must still show the previously imported event.
    for contents in [format!("{line}\n{line}\n"), String::new()] {
        fs::write(&log, &contents).unwrap();
        let backend = Backend::open_in(root.to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
        assert!(!backend.restore_pending());
        assert!(backend.restore_status().is_none());
        assert_eq!(backend.settings(), (paths.clone(), Theme::WarmIndigo));
        assert!(backend.codex_review_luna());
        // The previous check is replayed on startup, before the new scan.
        // It must not satisfy the wait for this manual request.
        if contents.is_empty() {
            let Update::Sync(SyncStatus::Finished(restored)) = receive(&backend) else {
                panic!("missing restored check");
            };
            assert_eq!(restored.files, 1);
            assert!(restored.completion.is_none());
        }
        backend.sync(true);
        let summary = finish_sync(&backend, None);
        assert_eq!(summary.io_errors, 0);
        let run = summary.completion.unwrap().run;
        assert_eq!(run.mode, SyncMode::Manual);
        assert_eq!(run.previous.is_some(), contents.is_empty());
        let query = Query::default();
        backend.request_report(ReportTarget::Main, 1, query.clone());
        let totals = await_report(&backend, 1, &query).totals;
        assert_eq!((totals.total, totals.records), (Some(20), 1));
        assert!(backend.database_bytes() > 0);
        assert!(root.join(DATABASE_NAME).is_file());
        assert!(root.join(SYNC_STATE_NAME).is_file());
        assert_eq!(fs::read(root.join(PREFERENCES_NAME)).unwrap(), settings);
    }
}

#[test]
fn pending_restore_precedes_open_and_preserves_the_local_settings() {
    use crate::{domain::Cursor, store::backup};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join(DATABASE_NAME);
    let copy = dir.path().join("测试 备份.sqlite3");
    let mut store = Store::open(&db).unwrap();
    store
        .apply_batch("test", &Cursor::default(), &[event(Source::Codex, "a", 5)])
        .unwrap();
    backup::create(&db, &copy).unwrap();
    store
        .apply_batch("test", &Cursor::default(), &[event(Source::Codex, "b", 3)])
        .unwrap();
    drop(store);
    backup::stage_restore(&db, &copy).unwrap();
    let paths = offline_paths(dir.path().join("missing"));
    save_preferences(
        dir.path(),
        &Preferences {
            theme: Theme::ClassicTeal,
            paths,
            ..Preferences::default()
        },
    )
    .unwrap();
    let backend = Backend::open_in(dir.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    assert!(matches!(backend.restore_status(), Some(Ok(_))));
    assert!(!backend.restore_pending());
    assert_eq!(backend.theme(), Theme::ClassicTeal);
    let q = Query::default();
    backend.request_report(ReportTarget::Main, 1, q.clone());
    assert_eq!(await_report(&backend, 1, &q).totals.total, Some(5));
}

#[test]
fn unrelated_sqlite_file_is_rejected_at_initialization_and_manual_retry() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(DATABASE_NAME);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated(id INTEGER)")
        .unwrap();
    let original = fs::read(&path).unwrap();
    let backend = Backend::open_in(directory.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    assert!(matches!(
        receive(&backend),
        Update::Sync(SyncStatus::IncompatibleDatabase)
    ));
    backend.sync(true);
    assert!(matches!(
        receive(&backend),
        Update::Sync(SyncStatus::Searching(_))
    ));
    assert!(matches!(
        receive(&backend),
        Update::Sync(SyncStatus::IncompatibleDatabase)
    ));
    assert_eq!(fs::read(&path).unwrap(), original);
}
