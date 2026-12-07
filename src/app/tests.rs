use super::*;

#[test]
fn theme_settings_keep_legacy_paths_and_apply_without_syncing_them() {
    let directory = tempfile::tempdir().unwrap();
    let paths = SourcePaths {
        claude: "日志 样本".into(),
        ..SourcePaths::default()
    };
    let settings = directory.path().join("settings.json");
    let mut previous = serde_json::json!({ "paths": &paths, "codex_review_luna": true });
    fs::write(&settings, previous.to_string()).unwrap();
    let (loaded, error) = load_preferences(directory.path());
    assert!(!error);
    assert_eq!(loaded.theme, Theme::NeutralBlue);

    previous["theme"] = "future-theme".into();
    fs::write(&settings, previous.to_string()).unwrap();
    let backend = Backend::open_in(directory.path().to_owned()).unwrap();
    assert_eq!(backend.settings(), (paths.clone(), Theme::NeutralBlue));
    for (index, theme) in [Theme::WarmIndigo, Theme::ClassicTeal, Theme::NeutralBlue, Theme::NeutralBlue]
        .into_iter()
        .enumerate()
    {
        let id = index as u64 + 1;
        backend.set_settings(paths.clone(), theme, id);
        assert!(matches!(
            backend.updates.recv_timeout(Duration::from_secs(3)),
            Ok(Update::SettingsFinished { request_id, saved: true }) if request_id == id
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

fn event(source: Source, key: &str, total: u64) -> UsageEvent {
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
            } => {
                assert_eq!(request_id, expected_id);
                assert_eq!(&query, expected_query);
                return report;
            }
            Update::ReportError { message, .. } => panic!("{message}"),
            Update::Sync { busy: false, .. } => panic!("sync finished before the report"),
            _ => {}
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
    let backend = Backend::open_in(directory).unwrap();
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
        Ok(Update::Sync { busy: true, .. })
    ));
    let claude = Query {
        source: Some(Source::Claude.id().into()),
        ..Query::default()
    };
    backend.request_report(ReportTarget::Main, 2, claude.clone());
    backend.request_report(ReportTarget::Quick, 3, all.clone());
    assert_eq!(await_report(&backend, 2, &claude).totals.total, Some(20));
    assert_eq!(await_report(&backend, 3, &all).totals.total, Some(20));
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
            Update::Coverage { .. } | Update::Sync { busy: false, .. } => {
                panic!("coverage should arrive from committed data during sync");
            }
            _ => {}
        }
    }

    batch.commit("pending", &Cursor::default()).unwrap();
    drop(writer);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Update::Sync {
            status,
            busy: false,
        } = backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("sync should finish after the writer releases its transaction")
        {
            assert!(status.contains("Claude Code 1 个文件"), "{status}");
            break;
        }
    }

    backend.request_report(ReportTarget::Main, 4, claude.clone());
    backend.request_report(ReportTarget::Quick, 5, all.clone());
    assert_eq!(await_report(&backend, 4, &claude).totals.total, Some(62));
    assert_eq!(await_report(&backend, 5, &all).totals.total, Some(92));

    let Backend {
        requests,
        report_ready,
        updates,
        ..
    } = backend;
    drop(requests);
    drop(report_ready);
    assert!(matches!(
        updates.recv_timeout(Duration::from_secs(3)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn source_sync_keeps_the_last_success_across_a_read_error_and_resets_on_path_change() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("settings.json"),
        r#"{"paths":{"codex":"合成 归档"},"status":null}"#,
    )
    .unwrap();
    let (mut preferences, error) = load_preferences(directory.path());
    assert!(!error);
    assert!(preferences.source_sync.is_empty());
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
        stats
    };
    preferences.record_sync(100, run(0));
    preferences.record_sync(200, run(1));
    save_preferences(directory.path(), &preferences).unwrap();
    let (mut refreshed, error) = load_preferences(directory.path());
    assert!(!error);
    let codex = &refreshed.source_sync["codex"];
    assert_eq!(codex.checked_at, 200);
    assert_eq!(codex.last_success_at, Some(100));
    assert_eq!(codex.io_errors, 1);
    refreshed.apply_paths(SourcePaths {
        codex: "另一目录".into(),
        ..SourcePaths::default()
    });
    assert!(!refreshed.source_sync.contains_key("codex"));
    assert!(refreshed.source_sync.contains_key("claude"));
}
