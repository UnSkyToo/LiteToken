use super::*;

// Hold the temporary file name until the test allows the save to succeed.
fn block_settings_write(root: &Path) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("settings.json.tmp")
        .rand_bytes(0)
        .tempdir_in(root)
        .unwrap()
}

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
    assert_no_update(&backend);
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

    let paths = offline_paths(directory.path().join("absent"));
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
    let paths = offline_paths(directory.path().join("absent"));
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
fn reused_skips_survive_restart_only_for_the_affected_source_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let paths = offline_paths(dir.path().join("合成 目录"));
    let mut state = load_sync_state(dir.path(), &paths);
    let run = |bad| {
        let mut stats: SyncStats = Default::default();
        for (source, row) in Source::ALL.into_iter().zip(&mut stats) {
            row.files = 1;
            row.found = true;
            row.paths = vec![paths.get(source).to_owned()];
            row.reused_skips = bad && source == Source::Codex;
        }
        stats
    };
    // Timestamp equality cannot tell two checks in the same second apart.
    state.record_sync(42, run(false));
    assert_eq!(state.record_sync(42, run(true)).skipped, 0);
    save_json(dir.path(), SYNC_STATE_NAME, &state).unwrap();
    let mut moved = paths.clone();
    moved.claude.push_str(".other");
    let mut loaded = load_sync_state(dir.path(), &moved);
    assert_eq!(loaded.reused_skips.len(), 1);
    assert!(loaded.reused_skips.contains("codex"));
    assert_eq!(loaded.source_sync["codex"].last_success_at, Some(42));
    assert!(!loaded.source_sync.contains_key("claude"));
    moved.codex.push_str(".other");
    loaded.apply_paths(&moved);
    assert!(loaded.reused_skips.is_empty());
}

#[test]
fn source_conflicts_only_advance_the_check_time_until_resolved() {
    let mut state = super::super::settings::SyncState::default();
    for (checked, conflicts, expected) in [
        (100, 1, None),
        (200, 0, Some(200)),
        (300, 2, Some(200)),
        (400, 0, Some(400)),
    ] {
        let mut stats: SyncStats = Default::default();
        for (source, row) in Source::ALL.into_iter().zip(&mut stats) {
            row.files = 1;
            row.found = true;
            if source == Source::OpenCode {
                row.conflicts = conflicts;
            }
        }
        assert_eq!(state.record_sync(checked, stats).conflicts, conflicts);
        let row = &state.source_sync[Source::OpenCode.id()];
        assert_eq!(row.checked_at, checked);
        assert_eq!(row.last_success_at, expected, "check {checked}");
        assert_eq!(state.source_sync["claude"].last_success_at, Some(checked));
    }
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
    let blocker = block_settings_write(directory.path());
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
    assert_no_update(&backend);
}

#[test]
fn discarding_a_rejected_desktop_draft_only_acknowledges_that_save() {
    let (directory, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let blocker = block_settings_write(directory.path());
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
    let blocker = block_settings_write(directory.path());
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
    assert_no_update(&backend);
    let (saved, error) = load_preferences(directory.path());
    assert!(!error);
    assert!(saved.codex_review_luna);
    assert_eq!(saved.theme, Theme::NeutralBlue);
}
