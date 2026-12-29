use super::*;

#[test]
fn periodic_sync_imports_complete_appends_without_a_window() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let log = root.join("后台 用量.jsonl");
    let initial = concat!(
        r#"{"type":"assistant","timestamp":"2026-12-08T03:00:00Z","message":{"id":"first","model":"synthetic","usage":{"input_tokens":40,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        "\n",
    );
    let appended = concat!(
        r#"{"type":"assistant","timestamp":"2026-12-09T03:00:00Z","message":{"id":"second","model":"synthetic","usage":{"input_tokens":5,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        "\n",
    );
    fs::write(&log, initial).unwrap();
    save_claude_log(root, &log);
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
    assert_no_update(&backend);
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
    assert_no_update(&backend);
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
