use super::settings::{
    PREFERENCES_NAME, Preferences, SYNC_STATE_NAME, save_json, save_preferences,
};
use super::*;
use crate::collect::{SourceStats, SyncStats};
use crate::store::{ReportReader, Store};
use std::io::Write;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Instant;

#[test]
fn language_defaults_and_persists_without_changing_sources_or_syncing() {
    for document in [r#"{}"#, r#"{"language":"unsupported"}"#] {
        let prefs: Preferences = serde_json::from_str(document).unwrap();
        assert_eq!(prefs.language, Language::SimplifiedChinese);
    }
    let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let paths = backend.paths();
    backend.save_desktop_settings(paths.clone(), backend.theme(), Language::English, false, 1);
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 1,
            saved: true,
            pricing_changed: false
        }
    ));
    backend.flush_preferences().unwrap();
    assert_eq!(backend.language(), Language::English);
    assert_eq!(backend.paths(), paths);
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    drop(backend);

    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join(PREFERENCES_NAME)).unwrap()).unwrap();
    assert_eq!(saved["language"], "en");
    let backend = Backend::open_in(dir.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    assert_eq!(Language::current(), Language::English);
    assert_eq!(t::all_tools(), "All tools");
    backend.save_desktop_settings(
        paths,
        backend.theme(),
        Language::SimplifiedChinese,
        false,
        2,
    );
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 2,
            saved: true,
            pricing_changed: false
        }
    ));
    let (saved, error) = load_preferences(dir.path());
    assert!(!error);
    assert_eq!(saved.language, Language::SimplifiedChinese);
    assert_eq!(serde_json::to_value(saved).unwrap()["language"], "zh-CN");
    Language::SimplifiedChinese.activate();
}

#[test]
fn theme_settings_keep_paths_and_apply_without_syncing_them() {
    let directory = tempfile::tempdir().unwrap();
    let paths = SourcePaths {
        claude: "日志 样本".into(),
        ..SourcePaths::default()
    };
    let settings = directory.path().join("settings.json");
    let mut prefs = serde_json::json!({ "paths": &paths, "codex_review_luna": true });
    fs::write(&settings, prefs.to_string()).unwrap();
    let (loaded, error) = load_preferences(directory.path());
    assert!(!error);
    assert_eq!(loaded.theme, Theme::NeutralBlue);

    prefs["theme"] = "invalid-theme".into();
    fs::write(&settings, prefs.to_string()).unwrap();
    let backend = Backend::open_in(directory.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    assert_eq!(backend.settings(), (paths.clone(), Theme::NeutralBlue));
    for (index, theme) in [
        Theme::WarmIndigo,
        Theme::ClassicTeal,
        Theme::NeutralBlue,
        Theme::NeutralBlue,
    ]
    .into_iter()
    .enumerate()
    {
        let id = index as u64 + 1;
        backend.save_desktop_settings(paths.clone(), theme, backend.language(), true, id);
        assert!(matches!(
            backend.updates.recv_timeout(Duration::from_secs(3)),
            Ok(Update::SettingsFinished { request_id, saved: true, pricing_changed: false }) if request_id == id
        ));
        assert_eq!(backend.settings(), (paths.clone(), theme));
        let (saved, error) = load_preferences(directory.path());
        assert!(!error);
        assert_eq!(saved.theme, theme);
        assert_eq!(saved.paths, paths);
        assert!(saved.codex_review_luna);
    }
}
use crate::domain::{Cursor, Tokens, UsageEvent};

pub(super) fn event(source: Source, key: &str, total: u64) -> UsageEvent {
    UsageEvent {
        source,
        key: key.into(),
        timestamp: 1_767_225_600,
        model: Some("synthetic".into()),
        tokens: Tokens {
            total: Some(total),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: None,
    }
}

#[test]
fn automatic_sync_preserves_unreadable_settings_until_explicit_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let settings = directory.path().join(PREFERENCES_NAME);
    let malformed = br#"{"paths":{"codex":"unterminated"#;
    fs::write(&settings, malformed).unwrap();
    let interval = Duration::from_millis(80);
    let backend = Backend::open_in(directory.path().to_owned(), interval).unwrap();
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_secs(3)),
        Ok(Update::Sync(SyncStatus::ConfigError))
    ));
    backend.sync(false);
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_secs(3)),
        Ok(Update::Sync(SyncStatus::ConfigError))
    ));
    assert!(matches!(
        backend.updates.recv_timeout(interval * 3),
        Err(RecvTimeoutError::Timeout)
    ));
    assert_eq!(fs::read(&settings).unwrap(), malformed);

    let absent = directory
        .path()
        .join("absent")
        .to_string_lossy()
        .into_owned();
    let paths = SourcePaths {
        claude: absent.clone(),
        codex: absent.clone(),
        opencode: absent.clone(),
        gemini: absent.clone(),
        antigravity: absent,
    };
    backend.save_desktop_settings(
        paths.clone(),
        Theme::ClassicTeal,
        backend.language(),
        false,
        42,
    );
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_secs(3)),
        Ok(Update::SettingsFinished {
            request_id: 42,
            saved: true,
            pricing_changed: false
        })
    ));
    assert_eq!(load_preferences(directory.path()).0.paths, paths);
    let backup = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("settings.unreadable-")
        })
        .unwrap();
    assert_eq!(fs::read(backup).unwrap(), malformed);
}

#[test]
fn broken_diagnostics_do_not_reset_preferences_on_sync() {
    let directory = tempfile::tempdir().unwrap();
    let absent = directory
        .path()
        .join("absent")
        .to_string_lossy()
        .into_owned();
    let paths = SourcePaths {
        claude: absent.clone(),
        codex: absent.clone(),
        opencode: absent.clone(),
        gemini: absent.clone(),
        antigravity: absent,
    };
    let contents = serde_json::json!({
        "paths": &paths, "theme": "classic-teal", "codex_review_luna": true
    })
    .to_string();
    let settings = directory.path().join(PREFERENCES_NAME);
    fs::write(&settings, &contents).unwrap();
    drop(Store::open(&directory.path().join(DATABASE_NAME)).unwrap());
    save_json(
        directory.path(),
        SYNC_STATE_NAME,
        &serde_json::json!({
            "configured_paths": &paths,
            "source_sync": { "codex": { "checked_at": "invalid" } }
        }),
    )
    .unwrap();
    let backend = Backend::open_in(directory.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    assert_eq!(backend.settings(), (paths, Theme::ClassicTeal));
    assert!(backend.codex_review_luna());
    backend.sync(true);
    loop {
        match backend
            .updates
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
        {
            Update::Sync(SyncStatus::Finished(_)) => break,
            Update::SettingsFinished { saved: false, .. } => panic!("settings save failed"),
            Update::Sync(SyncStatus::Failed) => panic!("sync failed"),
            _ => {}
        }
    }
    assert_eq!(fs::read_to_string(settings).unwrap(), contents);
    assert!(directory.path().join(SYNC_STATE_NAME).is_file());
}

fn await_report(backend: &Backend, expected_id: u64, expected_query: &Query) -> Box<Report> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("report should arrive while the writer is blocked")
        {
            Update::Report {
                request_id,
                query,
                report,
                ..
            } => {
                assert_eq!(request_id, expected_id);
                assert_eq!(&query, expected_query);
                return report;
            }
            Update::ReportError { .. } => panic!("report failed"),
            Update::Sync(SyncStatus::Finished(_)) => panic!("sync finished before the report"),
            _ => {}
        }
    }
}

#[test]
fn periodic_sync_imports_complete_appends_without_a_window() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let log = root.join("后台 用量.jsonl");
    let missing = root.join("missing").to_string_lossy().into_owned();
    let initial = concat!(
        r#"{"type":"assistant","timestamp":"2026-12-08T03:00:00Z","message":{"id":"first","model":"synthetic","usage":{"input_tokens":40,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        "\n",
    );
    let appended = concat!(
        r#"{"type":"assistant","timestamp":"2026-12-09T03:00:00Z","message":{"id":"second","model":"synthetic","usage":{"input_tokens":5,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        "\n",
    );
    fs::write(&log, initial).unwrap();
    save_preferences(
        root,
        &Preferences {
            paths: SourcePaths {
                claude: log.to_string_lossy().into_owned(),
                codex: missing.clone(),
                opencode: missing.clone(),
                gemini: missing.clone(),
                antigravity: missing,
            },
            ..Preferences::default()
        },
    )
    .unwrap();
    let backend = Backend::open_in(root.to_owned(), Duration::from_millis(120)).unwrap();
    let wait_for_sync = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match backend
                .updates
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("periodic sync should complete with no UI request")
            {
                Update::Sync(SyncStatus::Finished(summary)) => {
                    assert_eq!(summary.files, 1);
                    assert_eq!(backend.source_sync(Source::Claude).1.unwrap().files, 1);
                    return summary.completion.unwrap().run;
                }
                Update::SettingsFinished { saved: false, .. } => panic!("settings save failed"),
                Update::Sync(SyncStatus::Failed) => panic!("sync failed"),
                _ => {}
            }
        }
    };

    assert!(wait_for_sync().full);
    let first = backend.sync_history().full.unwrap();
    let reader = ReportReader::open(&root.join(DATABASE_NAME)).unwrap();
    let totals = || reader.report(&Query::default(), false).unwrap().totals;
    let initial = totals();
    assert_eq!((initial.records, initial.total), (1, Some(42)));

    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    let line = appended.as_bytes();
    file.write_all(&line[..line.len() - 1]).unwrap();
    assert!(!wait_for_sync().full);
    assert!(backend.sync_history().incremental.is_some());
    assert_eq!(
        backend.sync_history().full.unwrap().completed_at,
        first.completed_at
    );
    let partial = totals();
    assert_eq!((partial.records, partial.total), (1, Some(42)));
    file.write_all(b"\n").unwrap();
    drop(file);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        wait_for_sync();
        let imported = totals();
        if imported.records == 2 {
            assert_eq!(imported.total, Some(50));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the appended line should be imported"
        );
    }

    let Backend {
        preferences,
        requests,
        report_ready,
        updates,
        ..
    } = backend;
    drop(preferences);
    drop(requests);
    drop(report_ready);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match updates.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("background threads should exit"),
            Ok(_) => {}
        }
    }
}

fn assert_both_reports(backend: &Backend, expected: [(u64, &Query, u64); 2]) {
    // A tiny main report can complete before the tray request is submitted.
    let mut remaining = Vec::from(expected);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !remaining.is_empty() {
        match backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            Update::Report {
                request_id,
                query,
                report,
                ..
            } => {
                let index = remaining
                    .iter()
                    .position(|(id, _, _)| *id == request_id)
                    .unwrap();
                let (_, expected_query, total) = remaining.remove(index);
                assert_eq!(&query, expected_query);
                assert_eq!(report.totals.total, Some(total));
            }
            Update::Sync(SyncStatus::Progress { .. }) => {}
            _ => panic!("report expected"),
        }
    }
}

#[test]
fn both_surfaces_read_committed_usage_while_sync_waits_to_write() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("测试 用量");
    fs::create_dir(&directory).unwrap();
    let log = directory.join("synthetic.jsonl");
    let missing = directory.join("missing").to_string_lossy().into_owned();
    fs::write(
        &log,
        concat!(
            r#"{"type":"assistant","timestamp":"2026-01-01T04:00:00Z","message":{"id":"sync","model":"synthetic","usage":{"input_tokens":40,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
            "\n",
        ),
    )
    .unwrap();
    save_preferences(
        &directory,
        &Preferences {
            paths: SourcePaths {
                claude: log.to_string_lossy().into_owned(),
                codex: missing.clone(),
                opencode: missing.clone(),
                gemini: missing.clone(),
                antigravity: missing,
            },
            ..Preferences::default()
        },
    )
    .unwrap();

    let database = directory.join(DATABASE_NAME);
    let backend = Backend::open_in(directory, BACKGROUND_SYNC_INTERVAL).unwrap();
    let all = Query::default();
    backend.request_report(ReportTarget::Quick, 1, all.clone());
    assert_eq!(await_report(&backend, 1, &all).totals.records, 0);

    let mut writer = Store::open(&database).unwrap();
    writer
        .apply_batch(
            "committed",
            &Cursor::default(),
            &[event(Source::Claude, "committed", 20)],
        )
        .unwrap();
    let batch = writer.begin_batch().unwrap();
    batch.write(&[event(Source::Codex, "pending", 30)]).unwrap();

    backend.sync(true);
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_secs(3)),
        Ok(Update::Sync(SyncStatus::Searching(_)))
    ));
    let claude = Query {
        source: Some(Source::Claude.id().into()),
        ..Query::default()
    };
    backend.request_report(ReportTarget::Main, 2, claude.clone());
    backend.request_report(ReportTarget::Quick, 3, all.clone());
    assert_both_reports(&backend, [(2, &claude, 20), (3, &all, 20)]);
    backend.request_coverage(6, None, None);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            Update::Coverage {
                request_id: 6,
                coverage: Some(coverage),
            } => {
                assert!(coverage[0].in_range);
                assert_eq!(coverage[1], crate::domain::SourceCoverage::default());
                break;
            }
            Update::Coverage { .. } | Update::Sync(SyncStatus::Finished(_)) => {
                panic!("coverage should arrive from committed data during sync");
            }
            _ => {}
        }
    }

    // A real SQLite write lock must not hold up a settings save.
    backend.save_desktop_settings(
        backend.paths(),
        Theme::ClassicTeal,
        backend.language(),
        true,
        7,
    );
    backend.flush_preferences().unwrap();
    let (saved, error) = load_preferences(database.parent().unwrap());
    assert!(!error);
    assert_eq!(saved.theme, Theme::ClassicTeal);
    assert!(saved.codex_review_luna);

    batch.commit("pending", &Cursor::default()).unwrap();
    drop(writer);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Update::Sync(SyncStatus::Finished(summary)) = backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("sync should finish after the writer releases its transaction")
        {
            assert_eq!(summary.files, 1);
            assert_eq!(backend.source_sync(Source::Claude).1.unwrap().files, 1);
            break;
        }
    }

    backend.request_report(ReportTarget::Main, 4, claude.clone());
    backend.request_report(ReportTarget::Quick, 5, all.clone());
    assert_both_reports(&backend, [(4, &claude, 62), (5, &all, 92)]);

    let Backend {
        preferences,
        requests,
        report_ready,
        updates,
        ..
    } = backend;
    drop(preferences);
    drop(requests);
    drop(report_ready);
    assert!(matches!(
        updates.recv_timeout(Duration::from_secs(3)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn sync_status_uses_valid_sources_when_another_diagnostic_is_broken() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let paths = SourcePaths::default();
    let mut saved = serde_json::json!({"configured_paths": &paths});
    saved["source_sync"] = serde_json::json!({
        "claude": {"checked_at": "bad"},
        "codex": {
            "paths": ["合成 归档"], "checked_at": 200, "last_success_at": 100,
            "found": true, "files": 3, "compressed_files": 1, "skipped": 4, "io_errors": 2, "conflicts": 0
        }
    });
    save_json(root, SYNC_STATE_NAME, &saved).unwrap();
    let state = load_sync_state(root, &paths);
    assert!(!state.source_sync.contains_key("claude"));
    assert_eq!(state.source_sync["codex"].last_success_at, Some(100));
    assert_eq!(
        state.restored_status(),
        Some(SyncStatus::Finished(SyncSummary {
            checked_at: 200,
            completion: None,
            found: true,
            files: 3,
            skipped: 4,
            io_errors: 2,
            conflicts: 0,
        }))
    );
}

#[test]
fn failed_database_open_can_be_retried_immediately() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let absent = root.join("missing").to_string_lossy().into_owned();
    save_preferences(
        root,
        &Preferences {
            paths: SourcePaths {
                claude: absent.clone(),
                codex: absent.clone(),
                opencode: absent.clone(),
                gemini: absent.clone(),
                antigravity: absent,
            },
            ..Preferences::default()
        },
    )
    .unwrap();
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
fn source_sync_keeps_the_last_success_across_a_read_error_and_resets_on_path_change() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("settings.json"),
        r#"{"paths":{"codex":"合成 归档"}}"#,
    )
    .unwrap();
    let (preferences, error) = load_preferences(directory.path());
    assert!(!error);
    let mut state = load_sync_state(directory.path(), &preferences.paths);
    assert!(state.source_sync.is_empty());
    let run = |io_errors| {
        let mut stats: SyncStats = std::array::from_fn(|_| SourceStats::default());
        stats[1] = SourceStats {
            paths: vec!["合成 归档".into()],
            found: true,
            files: 1,
            compressed_files: 1,
            io_errors,
            ..SourceStats::default()
        };
        stats[3].conflicts = 2;
        stats
    };
    state.record_sync(100, run(0));
    assert_eq!(state.record_sync(200, run(1)).conflicts, 2);
    save_json(directory.path(), SYNC_STATE_NAME, &state).unwrap();
    let mut refreshed = load_sync_state(directory.path(), &preferences.paths);
    assert_eq!(refreshed.source_sync["gemini"].conflicts, 2);
    let codex = &refreshed.source_sync["codex"];
    assert_eq!(codex.checked_at, 200);
    assert_eq!(codex.last_success_at, Some(100));
    assert_eq!(codex.io_errors, 1);
    refreshed.apply_paths(&SourcePaths {
        codex: "另一目录".into(),
        ..SourcePaths::default()
    });
    assert!(!refreshed.source_sync.contains_key("codex"));
    assert!(refreshed.source_sync.contains_key("claude"));
}

#[test]
fn idle_release_acknowledges_the_reader_and_allows_a_fresh_request() {
    let directory = tempfile::tempdir().unwrap();
    let backend =
        Backend::open_in(directory.path().to_path_buf(), BACKGROUND_SYNC_INTERVAL).unwrap();
    let query = Query::default();
    backend.request_report(ReportTarget::Main, 1, query.clone());
    assert_eq!(await_report(&backend, 1, &query).totals.records, 0);
    backend.release_report_cache();
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_secs(3)),
        Ok(Update::ReportCacheReleased)
    ));
    backend.request_report(ReportTarget::Quick, 2, query.clone());
    assert_eq!(await_report(&backend, 2, &query).totals.records, 0);
}

fn synthetic_backend(interval: Duration) -> (tempfile::TempDir, Backend) {
    let directory = tempfile::tempdir().unwrap();
    let absent = directory.path().join("missing").display().to_string();
    let paths = SourcePaths {
        claude: directory
            .path()
            .join("合成 日志.jsonl")
            .display()
            .to_string(),
        codex: absent.clone(),
        opencode: absent.clone(),
        gemini: absent.clone(),
        antigravity: absent,
    };
    save_preferences(
        directory.path(),
        &Preferences {
            paths,
            ..Preferences::default()
        },
    )
    .unwrap();
    let backend = Backend::open_in(directory.path().to_owned(), interval).unwrap();
    (directory, backend)
}

// Pause one worker after each publication. Dropping the sender lets it run
// freely again. Other workers keep their own wakeups.
fn step_worker(backend: &Backend, name: &'static str) -> Sender<()> {
    let (step, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    backend.set_waker(move || {
        if thread::current().name() == Some(name) {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
        }
    });
    step
}

fn receive(backend: &Backend) -> Update {
    backend
        .updates
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
}

fn receive_labels(backend: &Backend, id: u64, expected: crate::domain::ReportVersion) -> Labels {
    let Update::Labels {
        request_id,
        version,
        labels,
        ..
    } = receive(backend)
    else {
        panic!("missing second-stage labels")
    };
    assert_eq!((request_id, version), (id, expected));
    labels
}

#[test]
fn opencode_labels_follow_the_visible_page_and_stay_out_of_exports() {
    use crate::domain::{UsageOptions, UsagePosition};
    use crate::store::analysis::Selection;
    let (root, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let folder = PathBuf::from(backend.paths().opencode);
    fs::create_dir(&folder).unwrap();
    let path = folder.join("opencode-local.db");
    let source = rusqlite::Connection::open(&path).unwrap();
    source.execute_batch(
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY, title TEXT);
         CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         INSERT INTO session_v2 VALUES ('a','甲的名称'), ('b','乙的名称');",
    ).unwrap();
    for i in 0..13 {
        let session = if i == 0 { "b" } else { "a" };
        let ms = 1_781_000_000_000_i64 + i * 1000;
        let usage = serde_json::json!({"modelID":"gpt-5.4","time":{"completed":ms + 10},
            "tokens":{"input":10,"output":1}});
        source
            .execute(
                "INSERT INTO session_message VALUES (?1,?2,'assistant',?3,?3,?4)",
                rusqlite::params![i.to_string(), session, ms, usage.to_string()],
            )
            .unwrap();
    }
    backend.sync(true);
    finish_sync(&backend, None);
    let query = Query::default();
    backend.request_report(ReportTarget::Main, 1, query.clone());
    let Update::Report {
        version, report, ..
    } = receive(&backend)
    else {
        panic!()
    };
    assert_eq!(report.totals.records, 13);
    let get = |position| {
        backend.request_usage_page(2, query.clone(), UsageOptions::default(), position);
        let Update::UsagePage {
            page: Some(mut page),
            ..
        } = receive(&backend)
        else {
            panic!()
        };
        assert!(
            page.rows
                .iter()
                .all(|r| r.session.as_ref().unwrap().title.is_none())
        );
        receive_labels(&backend, 2, version).apply_usage(&mut page);
        page
    };
    let first = get(UsagePosition::FirstAt(version));
    assert_eq!(first.rows.len(), 12);
    assert!(
        first
            .rows
            .iter()
            .all(|row| { row.session.as_ref().unwrap().title.as_deref() == Some("甲的名称") })
    );
    let last = get(UsagePosition::Next(
        first.rows.last().unwrap().cursor.clone(),
    ));
    assert_eq!(last.rows.len(), 1);
    assert_eq!(
        last.rows[0].session.as_ref().unwrap().title.as_deref(),
        Some("乙的名称")
    );
    source
        .execute("UPDATE session_v2 SET title='修改名称' WHERE id='a'", [])
        .unwrap();
    let back = get(UsagePosition::Previous(last.rows[0].cursor.clone()));
    assert_eq!(
        back.rows[0].session.as_ref().unwrap().title.as_deref(),
        Some("修改名称")
    );
    backend.request_analysis(3, query.clone(), version, Selection::default());
    let Update::Analysis {
        result: Some(mut grouped),
        ..
    } = receive(&backend)
    else {
        panic!()
    };
    assert!(grouped.session_names.is_empty() && grouped.directory_paths.is_empty());
    receive_labels(&backend, 3, version).apply_analysis(&mut grouped);
    assert_eq!(grouped.session_names[&grouped.rows[0].key], "修改名称");
    assert_eq!(grouped.matched, report.totals);
    let selector = format!(
        "{}:opencode",
        first.rows[0].session.as_ref().unwrap().fingerprint
    );
    backend
        .set_analysis_label(selector.clone(), "本机别名")
        .unwrap();
    backend.flush_preferences().unwrap();
    assert!(matches!(receive(&backend), Update::LabelSaved(true)));
    let alias = get(UsagePosition::FirstAt(version));
    assert!(
        alias
            .rows
            .iter()
            .all(|row| row.session.as_ref().unwrap().title.is_none())
    );
    backend.set_analysis_label(selector, "").unwrap();
    backend.flush_preferences().unwrap();
    assert!(matches!(receive(&backend), Update::LabelSaved(true)));
    source.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let locked = get(UsagePosition::FirstAt(version));
    assert_eq!(locked.rows[0].totals, first.rows[0].totals);
    assert!(locked.rows[0].session.as_ref().unwrap().title.is_none());
    source.execute_batch("ROLLBACK;").unwrap();
    let csv = root.path().join("合成明细.csv");
    crate::store::export::csv(
        &root.path().join(DATABASE_NAME),
        &csv,
        &query,
        version,
        crate::domain::ExportKind::Details,
    )
    .unwrap();
    assert!(!fs::read_to_string(csv).unwrap().contains("名称"));
    assert!(
        !fs::read_to_string(root.path().join(PREFERENCES_NAME))
            .unwrap()
            .contains("名称")
    );
}

#[test]
fn dashboard_drilldown_and_export_use_one_committed_version() {
    use crate::store::analysis::{Bucket, Dimension, Selection};
    let (directory, mut backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let log = backend.paths().claude;
    let line = |id: &str, n: u64| {
        serde_json::json!({
        "type":"assistant","timestamp":"2026-12-13T04:00:00Z","sessionId":id,
        "cwd":r"C:\dev\测试 路径","message":{"id":id,"model":"claude-sonnet-4-6",
        "usage":{"input_tokens":n,"output_tokens":10,"cache_read_input_tokens":15,"cache_creation_input_tokens":0}}
    }).to_string()+"\n"
    };
    let title = serde_json::json!({"type":"ai-title","sessionId":"s2","aiTitle":"归属测试标题"});
    fs::write(
        &log,
        line("s1", 75) + &line("s2", 175) + &format!("{title}\n"),
    )
    .unwrap();
    backend.sync(true);
    finish_sync(&backend, None);
    let q = Query::default();
    backend.request_report(ReportTarget::Main, 1, q.clone());
    let Update::Report {
        version, report, ..
    } = receive(&backend)
    else {
        panic!("missing report")
    };
    assert_eq!(report.totals.total, Some(300));
    let selection = Selection {
        dimension: Dimension::Directory,
        ..Selection::default()
    };
    backend.request_analysis(2, q.clone(), version, selection.clone());
    let Update::Analysis {
        result: Some(mut dirs),
        ..
    } = receive(&backend)
    else {
        panic!("missing directories")
    };
    assert!(dirs.session_names.is_empty() && dirs.directory_paths.is_empty());
    receive_labels(&backend, 2, version).apply_analysis(&mut dirs);
    assert_eq!(dirs.matched, report.totals);
    assert_eq!(dirs.rows.len(), 1);
    let dir = &dirs.rows[0].key;
    assert_eq!(dirs.directory_paths[dir], r"C:\dev\测试 路径");
    assert!(dir.matches_directory(r"C:\dev\测试 路径"));
    assert!(!dir.matches_directory(r"D:\dev\测试 路径"));
    let Bucket::Known(key) = dir else {
        panic!("missing directory fingerprint")
    };
    backend.set_analysis_label(key.clone(), "本机项目").unwrap();
    backend.flush_preferences().unwrap();
    assert!(matches!(receive(&backend), Update::LabelSaved(true)));
    assert_eq!(backend.analysis_label(key).as_deref(), Some("本机项目"));
    let settings = fs::read_to_string(directory.path().join(PREFERENCES_NAME)).unwrap();
    assert!(!settings.contains("测试 路径"));
    backend.request_analysis(
        3,
        q.clone(),
        version,
        Selection {
            directory: Some(dir.clone()),
            ..Selection::default()
        },
    );
    let Update::Analysis {
        result: Some(mut sessions),
        ..
    } = receive(&backend)
    else {
        panic!("missing sessions")
    };
    assert!(sessions.session_names.is_empty() && sessions.directory_paths.is_empty());
    receive_labels(&backend, 3, version).apply_analysis(&mut sessions);
    assert_eq!(sessions.rows.len(), 2);
    assert_eq!(sessions.directory_paths, dirs.directory_paths);
    assert_eq!(sessions.rows[0].totals.total, Some(200));
    assert_eq!(
        sessions.session_names[&sessions.rows[0].key],
        "归属测试标题"
    );
    backend.request_analysis(
        4,
        q.clone(),
        version,
        Selection {
            directory: Some(dir.clone()),
            session: Some(sessions.rows[0].key.clone()),
            ..Selection::default()
        },
    );
    let Update::Analysis {
        result: Some(mut details),
        ..
    } = receive(&backend)
    else {
        panic!("missing events")
    };
    assert!(details.session_names.is_empty() && details.directory_paths.is_empty());
    receive_labels(&backend, 4, version).apply_analysis(&mut details);
    assert_eq!(details.events.len(), 1);
    assert_eq!(details.events[0].totals.total, Some(200));
    assert_eq!(details.session_names, sessions.session_names);
    assert_eq!(details.directory_paths, dirs.directory_paths);
    let csv = directory.path().join("全量 明细.csv");
    backend
        .run_data_job(DataJob::Export {
            destination: csv.clone(),
            query: q.clone(),
            version,
            kind: crate::domain::ExportKind::Details,
        })
        .unwrap();
    let Update::DataFinished(result) = receive(&backend) else {
        panic!("missing export")
    };
    result.unwrap();
    let text = fs::read_to_string(csv).unwrap();
    assert_eq!(text.lines().count(), 3);
    assert!(!text.contains("测试 路径"));
    assert!(!text.contains("归属测试标题"));
    assert!(!settings.contains("归属测试标题"));
    backend.save_desktop_settings(
        backend.paths(),
        backend.theme(),
        backend.language(),
        true,
        4,
    );
    backend.flush_preferences().unwrap();
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 4,
            saved: true,
            pricing_changed: true
        }
    ));
    backend.request_analysis(5, q, version, selection);
    let Update::Analysis {
        result: Some(changed),
        ..
    } = receive(&backend)
    else {
        panic!("missing version check")
    };
    assert!(changed.stale);
}

#[test]
fn settings_and_imported_usage_survive_restart() {
    assert_eq!(DATABASE_NAME, "litetoken.sqlite3");
    assert_eq!(SYNC_STATE_NAME, "sync-state.json");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let log = root.join("中文 合成项目.jsonl");
    let offline = root.join("offline").display().to_string();
    let paths = SourcePaths {
        claude: log.display().to_string(),
        codex: offline.clone(),
        opencode: offline.clone(),
        gemini: offline.clone(),
        antigravity: offline,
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
    let none = dir.path().join("missing").to_string_lossy().into_owned();
    let paths = SourcePaths {
        claude: none.clone(),
        codex: none.clone(),
        opencode: none.clone(),
        gemini: none.clone(),
        antigravity: none,
    };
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

fn finish_sync(backend: &Backend, step: Option<&Sender<()>>) -> SyncSummary {
    loop {
        match receive(backend) {
            Update::Sync(SyncStatus::Finished(summary)) => return summary,
            Update::Sync(SyncStatus::Searching(_) | SyncStatus::Progress { .. }) => {
                if let Some(step) = step {
                    step.send(()).unwrap();
                }
            }
            _ => panic!("expected a successful sync"),
        }
    }
}

#[test]
fn daily_timer_wakes_before_the_next_regular_scan_without_an_open_window() {
    let (_dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    fs::write(backend.paths().claude, b"").unwrap();
    let step = step_worker(&backend, "litetoken-sync");
    backend.sync(true);
    let first = finish_sync(&backend, Some(&step));
    assert!(first.completion.unwrap().run.full);
    // Pause at the completion notification, then simulate 23:59:59
    // elapsed on the persisted wall clock before the worker waits again.
    backend
        .settings
        .lock()
        .unwrap()
        .sync
        .history
        .full
        .as_mut()
        .unwrap()
        .completed_at = chrono::Local::now().timestamp() - 86_399;
    drop(step);
    let daily = finish_sync(&backend, None).completion.unwrap();
    assert_eq!(daily.run.mode, SyncMode::Automatic);
    assert!(daily.run.full);
    assert_eq!(daily.changes, 0);
    assert!(backend.sync_history().next_full().unwrap() >= first.checked_at + 86400);
}

#[test]
fn daily_verification_survives_restart_and_checks_the_exact_utc_deadline() {
    let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let paths = backend.paths();
    let row = r#"{"type":"assistant","timestamp":"2026-12-09T03:00:00Z","message":{"id":"one","model":"synthetic","usage":{"input_tokens":5,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
    fs::write(&paths.claude, format!("{row}\n")).unwrap();
    backend.sync(false);
    let first = finish_sync(&backend, None);
    assert!(first.completion.unwrap().run.full);
    let saved = load_sync_state(dir.path(), &paths).history;
    let t = first.checked_at;
    assert_eq!(saved.full.unwrap().completed_at, t);
    assert_eq!(saved.next_full(), Some(t + 86400));
    assert_eq!(saved.until_full(t + 86399), Duration::from_secs(1));
    for now in [t - 1, t + 86400, t + 86401] {
        assert!(saved.until_full(now).is_zero());
    }
    let mut moved = paths.clone();
    moved.claude.push_str(".other");
    assert!(load_sync_state(dir.path(), &moved).history.full.is_none());

    // An expired deadline overrides the usual window-open throttle. A bad
    // source must not move that deadline or cause a tight retry loop.
    let expired = t - 90000;
    backend
        .settings
        .lock()
        .unwrap()
        .sync
        .history
        .full
        .as_mut()
        .unwrap()
        .completed_at = expired;
    fs::write(&paths.claude, format!("{row}\n{{bad}}\n")).unwrap();
    backend.sync(false);
    let failed = finish_sync(&backend, None);
    assert!(failed.completion.unwrap().run.full);
    assert_eq!(failed.skipped, 1);
    assert_eq!(
        load_sync_state(dir.path(), &paths)
            .history
            .full
            .unwrap()
            .completed_at,
        expired
    );
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(80)),
        Err(RecvTimeoutError::Timeout)
    ));
    fs::write(&paths.claude, format!("{row}\n{row}\n")).unwrap();
    backend.sync(true);
    let manual = finish_sync(&backend, None);
    assert!(manual.completion.unwrap().run.full);
    assert_eq!(manual.completion.unwrap().changes, 0);
    assert_eq!(
        load_sync_state(dir.path(), &paths).history.next_full(),
        Some(manual.checked_at + 86400)
    );
    drop(backend);
    let restarted = Backend::open_in(dir.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    // The previous completion is published first at startup.
    assert!(finish_sync(&restarted, None).completion.is_none());
    restarted.sync(false);
    let next = finish_sync(&restarted, None);
    assert!(!next.completion.unwrap().run.full);
    assert_eq!(next.completion.unwrap().changes, 0);
    assert_eq!(
        restarted.sync_history().next_full(),
        Some(manual.checked_at + 86400)
    );
}

#[test]
fn sync_feedback_counts_committed_changes_and_keeps_manual_and_auto_times_separate() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let paths = backend.paths();
    let line = r#"{"type":"assistant","timestamp":"2026-12-09T03:00:00Z","message":{"id":"one","model":"test","usage":{"input_tokens":5,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
    fs::write(&paths.claude, format!("{line}\n{line}\n")).unwrap();
    let sync = |mode, expected| {
        backend.sync(mode == SyncMode::Manual);
        let Update::Sync(SyncStatus::Searching(start)) = receive(&backend) else {
            panic!()
        };
        assert_eq!(start.mode, mode);
        let mut last = 0;
        let mut file = false;
        let mut rollup = false;
        loop {
            match receive(&backend) {
                Update::Sync(SyncStatus::Progress { run, step, changes }) => {
                    assert_eq!(run, start);
                    assert!(changes >= last);
                    last = changes;
                    match step {
                        SyncStep::Reading {
                            source: Source::Claude,
                            files: 1,
                            total: Some(1),
                        } => file = true,
                        SyncStep::Rollups => rollup = true,
                        _ => {}
                    }
                }
                Update::Sync(SyncStatus::Finished(summary)) => {
                    let done = summary.completion.unwrap();
                    assert!(file && rollup);
                    assert_eq!(done.run, start);
                    assert_eq!((done.changes, last), (expected, expected));
                    break done;
                }
                _ => panic!("unexpected synchronization state"),
            }
        }
    };
    let first = sync(SyncMode::Automatic, 1);
    let check = sync(SyncMode::Manual, 0);
    assert_eq!(check.run.previous, None);
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&paths.claude)
            .unwrap(),
        "{}",
        line.replace("one", "two")
    )
    .unwrap();
    let next = sync(SyncMode::Manual, 1);
    let duration = |d: SyncCompletion| {
        Duration::from_millis(d.ended.duration_since(d.run.started).as_millis() as u64)
    };
    assert_eq!(next.run.previous, Some(duration(check)));
    let mut state = load_sync_state(directory.path(), &paths);
    assert_eq!(
        state.previous_duration(SyncMode::Automatic),
        Some(duration(first))
    );
    assert_eq!(
        state.previous_duration(SyncMode::Manual),
        Some(duration(next))
    );
    assert!(matches!(
        state.restored_status(),
        Some(SyncStatus::Finished(SyncSummary {
            completion: None,
            ..
        }))
    ));
    state.apply_paths(&SourcePaths::default());
    assert_eq!(state.previous_duration(SyncMode::Automatic), None);
    assert_eq!(state.previous_duration(SyncMode::Manual), None);
    let q = Query::default();
    backend.request_report(ReportTarget::Main, 1, q.clone());
    let totals = await_report(&backend, 1, &q).totals;
    assert_eq!((totals.records, totals.total), (2, Some(16)));
}

#[test]
fn manual_preview_with_a_bad_line_keeps_the_previous_full_deadline() {
    let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let paths = backend.paths();
    fs::write(&paths.claude, "").unwrap();
    backend.sync(false);
    let previous = finish_sync(&backend, None).checked_at - 3600;
    backend
        .settings
        .lock()
        .unwrap()
        .sync
        .history
        .full
        .as_mut()
        .unwrap()
        .completed_at = previous;

    // The full pass can verify the newly committed prefix without
    // reparsing this line. Its error still belongs to the manual run.
    fs::write(&paths.claude, "{bad}\n").unwrap();
    backend.sync(true);
    let partial = finish_sync(&backend, None);
    assert!(partial.completion.unwrap().run.full);
    assert_eq!(partial.skipped, 1);
    let history = load_sync_state(dir.path(), &paths).history;
    assert_eq!(history.next_full(), Some(previous + 86_400));
    assert!(history.incremental.is_none());

    let corrected = r#"{"type":"assistant","timestamp":"2026-12-09T03:00:00Z","message":{"id":"fixed","model":"synthetic","usage":{"input_tokens":5,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
    fs::write(&paths.claude, format!("{corrected}\n")).unwrap();
    backend.sync(true);
    let recovered = finish_sync(&backend, None);
    assert_eq!(recovered.skipped, 0);
    assert_eq!(recovered.completion.unwrap().changes, 1);
    assert_eq!(
        backend.sync_history().next_full(),
        Some(recovered.checked_at + 86_400)
    );
}

#[test]
fn manual_preview_publishes_both_reports_before_verification_and_catches_an_append() {
    let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let paths = backend.paths();
    fs::write(&paths.claude, "").unwrap();
    backend.sync(false);
    finish_sync(&backend, None);
    let row = |id, input| {
        serde_json::json!({
            "type":"assistant","timestamp":"2026-12-09T03:00:00Z",
            "message":{"id":id,"model":"claude-sonnet-4-6","usage":{
                "input_tokens":input,"output_tokens":3,"cache_read_input_tokens":0,
                "cache_creation_input_tokens":0
            }}
        })
    };
    let first = row("a", 5);
    let second = row("b", 7);
    fs::write(&paths.claude, format!("{first}\n{first}\n{second}")).unwrap();
    let step = step_worker(&backend, "litetoken-sync");
    backend.sync(true);
    let Update::Sync(SyncStatus::Searching(run)) = receive(&backend) else {
        panic!()
    };
    assert!(run.full && run.mode == SyncMode::Manual);
    for (expected, n) in [(SyncStep::Incremental, 0), (SyncStep::Verifying, 1)] {
        step.send(()).unwrap();
        let Update::Sync(status) = receive(&backend) else {
            panic!()
        };
        assert_eq!(
            status,
            SyncStatus::Progress {
                run,
                step: expected,
                changes: n
            }
        );
        assert!(status.busy());
    }
    let q = Query::default();
    backend.refresh_main(1, q.clone());
    let early = await_report(&backend, 1, &q);
    assert_eq!(
        (
            early.totals.records,
            early.totals.total,
            early.totals.estimated_usd
        ),
        (1, Some(8), Some(60_000_000))
    );
    backend.request_report(ReportTarget::Quick, 2, q.clone());
    assert_eq!(await_report(&backend, 2, &q).totals, early.totals);
    // The final newline arrives after the early result was consumed.
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&paths.claude)
            .unwrap()
    )
    .unwrap();
    drop(step);
    let end = finish_sync(&backend, None);
    assert_eq!(end.completion.unwrap().changes, 2);
    assert!(backend.sync_history().incremental.is_some());
    assert_eq!(
        backend.sync_history().next_full(),
        Some(end.checked_at + 86_400)
    );
    backend.request_report(ReportTarget::Main, 3, q.clone());
    let verified = await_report(&backend, 3, &q);
    assert_eq!(
        (
            verified.totals.records,
            verified.totals.total,
            verified.totals.estimated_usd
        ),
        (2, Some(18), Some(126_000_000))
    );
    backend.sync(true);
    assert_eq!(finish_sync(&backend, None).completion.unwrap().changes, 0);
    let mut fresh = Store::open(&dir.path().join("独立 对账.db")).unwrap();
    crate::collect::synchronize_with_verification(&mut fresh, &paths, true, |_, _| {}).unwrap();
    assert_eq!(fresh.report(&q).unwrap().totals, verified.totals);
}

#[test]
fn tray_reopens_inside_throttle_and_reads_all_committed_usage_before_links() {
    use chrono::TimeZone;
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing").display().to_string();
    let log = dir.path().join("合成 对话.jsonl");
    let upstream = dir.path().join("合成 消息.db");
    let paths = SourcePaths {
        claude: missing.clone(),
        codex: log.display().to_string(),
        opencode: upstream.display().to_string(),
        gemini: missing.clone(),
        antigravity: missing,
    };
    save_preferences(
        dir.path(),
        &Preferences {
            paths,
            ..Default::default()
        },
    )
    .unwrap();
    let at = chrono::Local
        .with_ymd_and_hms(2026, 12, 9, 12, 0, 0)
        .unwrap();
    let ts = at.timestamp_millis();
    let db = rusqlite::Connection::open(&upstream).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT)").unwrap();
    let message = |input, cost| {
        serde_json::json!({"role":"assistant","time":{"created":ts,"completed":ts},"tokens":{"input":input,"output":1},"cost":cost}).to_string()
    };
    db.execute(
        "INSERT INTO message VALUES('id','s',?1,?1,?2)",
        rusqlite::params![ts, message(10, 0.01)],
    )
    .unwrap();
    fs::write(&log, "").unwrap();
    let backend = Backend::open_in(dir.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    backend.sync(true);
    assert_eq!(finish_sync(&backend, None).completion.unwrap().changes, 1);

    // Both sources change after that scan. The same response appears twice.
    let row = serde_json::json!({"type":"token_usage_record","timestamp":at.to_rfc3339(),"payload":{"thread_id":"t","response_id":"r","model":"gpt-5.4","usage":{"input_tokens":100,"output_tokens":10,"cached_input_tokens":0}}});
    fs::write(&log, format!("{row}\n{row}\n")).unwrap();
    db.execute(
        "UPDATE message SET data=?1, time_updated=time_updated+1",
        [message(20, 0.02)],
    )
    .unwrap();
    let step = step_worker(&backend, "litetoken-sync");
    backend.refresh_tray();
    loop {
        match receive(&backend) {
            Update::Sync(SyncStatus::Progress {
                run,
                step: SyncStep::CodexLinks,
                changes,
            }) => {
                assert!(!run.full);
                assert_eq!(changes, 2);
                break;
            }
            Update::Sync(SyncStatus::Searching(_) | SyncStatus::Progress { .. }) => {
                step.send(()).unwrap()
            }
            _ => panic!("unexpected event before directory pass"),
        }
    }
    let day = Some(at.date_naive());
    let q = Query {
        start: day,
        end: day,
        ..Default::default()
    };
    backend.request_report(ReportTarget::Quick, 1, q.clone());
    let early = await_report(&backend, 1, &q);
    assert_eq!(
        (
            early.totals.records,
            early.totals.total,
            early.totals.estimated_usd
        ),
        (2, Some(131), Some(20_400_000_000))
    );
    drop(step);
    finish_sync(&backend, None);
    backend.sync(true);
    assert_eq!(finish_sync(&backend, None).completion.unwrap().changes, 0);
    backend.request_report(ReportTarget::Quick, 2, q.clone());
    assert_eq!(early, await_report(&backend, 2, &q));
}

#[test]
fn manual_request_upgrades_a_queued_automatic_check_during_throttling() {
    let (_directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let step = step_worker(&backend, "litetoken-sync");
    backend.sync(true);
    assert_eq!(finish_sync(&backend, Some(&step)).files, 0);
    // Hold the first Finished callback until both requests are queued.
    let path = backend.paths().claude;
    fs::write(path, concat!(
        r#"{"type":"assistant","timestamp":"2026-12-09T03:00:00Z","message":{"id":"second","model":"synthetic","usage":{"input_tokens":5,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        "\n",
    )).unwrap();
    backend.sync(false);
    backend.sync(true);
    backend.sync(false);
    drop(step);
    let summary = finish_sync(&backend, None);
    assert!(summary.found);
    assert_eq!(summary.completion.unwrap().run.mode, SyncMode::Manual);
    assert_eq!(backend.source_sync(Source::Claude).1.unwrap().files, 1);
    backend.request_report(ReportTarget::Main, 4, Query::default());
    let report = await_report(&backend, 4, &Query::default());
    assert_eq!((report.totals.records, report.totals.total), (1, Some(8)));
    backend.sync(false);
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
}

#[test]
fn manual_requests_during_a_periodic_scan_reserve_one_follow_up() {
    let (_directory, backend) = synthetic_backend(Duration::from_millis(400));
    let step = step_worker(&backend, "litetoken-sync");
    assert!(matches!(
        receive(&backend),
        Update::Sync(SyncStatus::Searching(_))
    ));
    for _ in 0..32 {
        backend.sync(true);
        backend.sync(false);
    }
    drop(step);
    finish_sync(&backend, None);
    // A missing follow-up must not pass by waiting for the next periodic scan.
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(200)),
        Ok(Update::Sync(SyncStatus::Searching(_)))
    ));
    finish_sync(&backend, None);
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
}

#[test]
fn changed_paths_discard_in_flight_diagnostics_and_trigger_a_fresh_scan() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let step = step_worker(&backend, "litetoken-sync");
    backend.sync(true);
    assert!(matches!(
        receive(&backend),
        Update::Sync(SyncStatus::Searching(_))
    ));
    let mut paths = backend.paths();
    paths.claude = directory.path().join("新 日志.jsonl").display().to_string();
    fs::write(&paths.claude, "").unwrap();
    backend.save_desktop_settings(
        paths.clone(),
        Theme::WarmIndigo,
        backend.language(),
        false,
        20,
    );
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 20,
            saved: true,
            pricing_changed: false
        }
    ));
    assert!(backend.source_sync(Source::Claude).1.is_none());
    drop(step);
    let summary = finish_sync(&backend, None);
    assert_eq!(summary.files, 1);
    assert_eq!(summary.completion.unwrap().run.mode, SyncMode::Settings);
    let state = load_sync_state(directory.path(), &paths);
    assert_eq!(state.source_sync["claude"].paths, vec![paths.claude]);
}

#[test]
fn closing_during_a_blocked_scan_drains_preference_changes_in_order() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let step = step_worker(&backend, "litetoken-sync");
    backend.sync(true);
    assert!(matches!(
        receive(&backend),
        Update::Sync(SyncStatus::Searching(_))
    ));
    backend.save_desktop_settings(
        backend.paths(),
        Theme::WarmIndigo,
        backend.language(),
        false,
        7,
    );
    backend.save_desktop_settings(
        backend.paths(),
        Theme::ClassicTeal,
        backend.language(),
        true,
        8,
    );
    drop(backend);
    let (saved, error) = load_preferences(directory.path());
    assert!(!error);
    assert_eq!(saved.theme, Theme::ClassicTeal);
    assert!(saved.codex_review_luna);
    drop(step);
}

#[test]
fn explicit_flush_reports_a_timeout_and_drop_does_not_wait_twice() {
    let (_directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let step = step_worker(&backend, "litetoken-preferences");
    backend.save_desktop_settings(
        backend.paths(),
        Theme::WarmIndigo,
        backend.language(),
        false,
        7,
    );
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 7,
            saved: true,
            pricing_changed: false
        }
    ));
    backend.save_desktop_settings(
        backend.paths(),
        backend.theme(),
        backend.language(),
        true,
        8,
    );
    assert!(backend.flush_preferences().is_err());
    assert!(!backend.codex_review_luna());
    let start = Instant::now();
    drop(backend);
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(step);
}

#[test]
fn desktop_settings_change_pricing_and_appearance_in_one_write() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let before = backend.paths();
    let blocker = tempfile::Builder::new()
        .prefix("settings.json.tmp")
        .rand_bytes(0)
        .tempdir_in(directory.path())
        .unwrap();
    let mut changed = before.clone();
    changed.codex = "中文 日志".into();
    backend.save_desktop_settings(changed, Theme::ClassicTeal, Language::English, true, 31);
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 31,
            saved: false,
            pricing_changed: false
        }
    ));
    assert_eq!(backend.settings(), (before.clone(), Theme::NeutralBlue));
    assert_eq!(backend.language(), Language::SimplifiedChinese);
    assert!(!backend.codex_review_luna());
    assert!(backend.flush_preferences().is_err());
    blocker.close().unwrap();

    backend.save_desktop_settings(
        before.clone(),
        Theme::WarmIndigo,
        Language::English,
        true,
        32,
    );
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 32,
            saved: true,
            pricing_changed: true
        }
    ));
    backend.flush_preferences().unwrap();
    let (saved, error) = load_preferences(directory.path());
    assert!(!error && saved.codex_review_luna);
    assert_eq!(saved.theme, Theme::WarmIndigo);
    assert_eq!(saved.language, Language::English);
    assert_eq!(saved.paths, before);
    // No import or pricing refresh when the user saves the same values.
    backend.save_desktop_settings(before, Theme::WarmIndigo, Language::English, true, 33);
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 33,
            saved: true,
            pricing_changed: false
        }
    ));
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
}

#[test]
fn discarding_a_rejected_desktop_draft_only_acknowledges_that_save() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let blocker = tempfile::Builder::new()
        .prefix("settings.json.tmp")
        .rand_bytes(0)
        .tempdir_in(directory.path())
        .unwrap();
    let settings = directory.path().join(PREFERENCES_NAME);
    let initial = fs::read(&settings).unwrap();
    let fail_save = |id| {
        backend.save_desktop_settings(
            backend.paths(),
            Theme::WarmIndigo,
            Language::English,
            true,
            id,
        );
        assert!(matches!(
            receive(&backend),
            Update::SettingsFinished {request_id,saved:false,pricing_changed:false} if request_id == id
        ));
    };
    fail_save(41);
    fail_save(42);
    backend.discard_failed_draft(41);
    assert!(backend.flush_preferences().is_err());
    backend.discard_failed_draft(42);
    backend.flush_preferences().unwrap();
    fail_save(43);
    backend
        .set_analysis_label("session:codex".into(), "sample")
        .unwrap();
    assert!(matches!(receive(&backend), Update::LabelSaved(false)));
    backend.discard_failed_draft(43);
    assert!(backend.flush_preferences().is_err());
    assert_eq!(fs::read(&settings).unwrap(), initial);
    assert_eq!(backend.theme(), Theme::NeutralBlue);
    assert!(!backend.codex_review_luna());
    blocker.close().unwrap();
}

#[test]
fn price_only_save_retries_the_draft_and_refreshes_without_importing() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let blocker = tempfile::Builder::new()
        .prefix("settings.json.tmp")
        .rand_bytes(0)
        .tempdir_in(directory.path())
        .unwrap();
    let save = |id| {
        backend.save_desktop_settings(
            backend.paths(),
            backend.theme(),
            backend.language(),
            true,
            id,
        )
    };
    save(5);
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 5,
            saved: false,
            pricing_changed: false
        }
    ));
    assert!(backend.flush_preferences().is_err());
    assert_eq!(backend.theme(), Theme::NeutralBlue);
    assert!(!backend.codex_review_luna());
    blocker.close().unwrap();
    save(6);
    assert!(matches!(
        receive(&backend),
        Update::SettingsFinished {
            request_id: 6,
            saved: true,
            pricing_changed: true
        }
    ));
    backend.flush_preferences().unwrap();
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    let (saved, error) = load_preferences(directory.path());
    assert!(!error);
    assert!(saved.codex_review_luna);
    assert_eq!(saved.theme, Theme::NeutralBlue);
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

#[test]
fn review_runs_on_the_existing_writer_and_rechecks_version_and_policy() {
    use crate::store::analysis::Selection;
    let (dir, mut backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    // publish sends the update before calling wake. Pair them from the first
    // report so a late labels notification can't be mistaken for a write.
    let (sent, received) = mpsc::channel();
    backend.set_waker(move || {
        let _ = sent.send(thread::current().name().map(str::to_owned));
    });
    received.recv().unwrap(); // set_waker immediately notifies the caller.
    let expect_wake = |worker: &str| {
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .as_deref(),
            Some(worker)
        );
    };
    let report = |backend: &Backend| {
        backend.request_report(ReportTarget::Main, 1, Query::default());
        let Update::Report { version, .. } = receive(backend) else {
            panic!()
        };
        expect_wake("litetoken-report");
        version
    };
    report(&backend);
    let db = rusqlite::Connection::open(dir.path().join(DATABASE_NAME)).unwrap();
    db.execute_batch(
        "INSERT INTO usage_events(source,event_key,timestamp) VALUES('codex','one',1);
        INSERT INTO codex_recovery VALUES('one','session','directory',6);
        INSERT INTO codex_review VALUES('session','directory','proof',1,0)",
    )
    .unwrap();
    let version = report(&backend);
    backend.request_analysis(
        2,
        Query::default(),
        version,
        Selection {
            review: true,
            ..Default::default()
        },
    );
    let Update::Analysis {
        result: Some(mut data),
        ..
    } = receive(&backend)
    else {
        panic!()
    };
    expect_wake("litetoken-report");
    receive_labels(&backend, 2, version);
    expect_wake("litetoken-report");
    let review = data.reviews.remove(0);
    let submit = |backend: &mut Backend, expected| {
        backend
            .run_data_job(DataJob::ReviewDirectory {
                version,
                review: review.clone(),
            })
            .unwrap();
        assert!(
            matches!(receive(backend),Update::DirectoryReviewed(Ok(accepted)) if accepted==expected)
        );
        expect_wake("litetoken-sync");
    };
    backend
        .settings
        .lock()
        .unwrap()
        .preferences
        .codex_review_luna = true;
    submit(&mut backend, false);
    backend
        .settings
        .lock()
        .unwrap()
        .preferences
        .codex_review_luna = false;
    submit(&mut backend, true);
    submit(&mut backend, false);
    assert!(
        db.query_row("SELECT confirmed FROM codex_review", [], |r| r
            .get::<_, bool>(0))
            .unwrap()
    );
}

#[test]
fn late_labels_never_cross_pages_versions_or_path_configurations() {
    use crate::domain::UsagePosition;
    let (dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let log = backend.paths().claude;
    fs::write(&log,concat!(
        "{\"type\":\"assistant\",\"timestamp\":\"2026-12-13T04:00:00Z\",\"sessionId\":\"id\",\"message\":{\"id\":\"one\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n",
        "{\"type\":\"custom-title\",\"sessionId\":\"id\",\"customTitle\":\"old name\"}\n"
    )).unwrap();
    backend.sync(true);
    finish_sync(&backend, None);
    // The sender publishes before waking. Install the gate before the
    // first report so its wake always consumes exactly one permit.
    let step = step_worker(&backend, "litetoken-report");
    backend.request_report(ReportTarget::Main, 1, Query::default());
    let Update::Report {
        request_id: 1,
        version,
        ..
    } = receive(&backend)
    else {
        panic!()
    };
    step.send(()).unwrap();
    let page = |id| {
        backend.request_usage_page(
            id,
            Query::default(),
            Default::default(),
            UsagePosition::FirstAt(version),
        );
        let Update::UsagePage {
            request_id,
            page: Some(page),
        } = receive(&backend)
        else {
            panic!()
        };
        assert_eq!(request_id, id);
        assert!(page.rows[0].session.as_ref().unwrap().title.is_none());
    };
    page(2);
    backend.cancel_usage_page();
    step.send(()).unwrap();
    page(3);
    let db = rusqlite::Connection::open(dir.path().join(DATABASE_NAME)).unwrap();
    db.execute("UPDATE usage_events SET timestamp=timestamp+1", [])
        .unwrap();
    step.send(()).unwrap();
    backend.request_report(ReportTarget::Main, 4, Query::default());
    let Update::Report {
        version: current, ..
    } = receive(&backend)
    else {
        panic!()
    };
    assert_ne!(version, current);
    step.send(()).unwrap();
    backend.request_usage_page(
        5,
        Query::default(),
        Default::default(),
        UsagePosition::FirstAt(current),
    );
    assert!(matches!(
        receive(&backend),
        Update::UsagePage { request_id: 5, .. }
    ));
    step.send(()).unwrap();
    // A response may already be in the UI mailbox at a settings commit.
    let labels = receive(&backend);
    assert!(matches!(labels, Update::Labels { request_id: 5, .. }));
    drop(step);
    backend.settings.lock().unwrap().paths_generation += 1;
    backend.preferences.updates.publish(labels);
    assert!(backend.try_recv().is_none());
}
