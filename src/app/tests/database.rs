use super::*;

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
