use super::*;

#[test]
fn both_surfaces_read_committed_usage_while_sync_waits_to_write() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("测试 用量");
    fs::create_dir(&directory).unwrap();
    let log = directory.join("synthetic.jsonl");
    fs::write(
        &log,
        concat!(
            r#"{"type":"assistant","timestamp":"2026-01-01T04:00:00Z","message":{"id":"sync","model":"synthetic","usage":{"input_tokens":40,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
            "\n",
        ),
    )
    .unwrap();
    save_claude_log(&directory, &log);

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
fn reused_bad_prefix_blocks_receipts_until_corrected() {
    for source in [
        Source::Claude,
        Source::Codex,
        Source::Gemini,
        Source::Antigravity,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let log = root.join("合成 日志.jsonl");
        let mut paths = offline_paths(root.join("missing"));
        let field = match source {
            Source::Claude => &mut paths.claude,
            Source::Codex => &mut paths.codex,
            Source::Gemini => &mut paths.gemini,
            Source::Antigravity => &mut paths.antigravity,
            _ => unreachable!(),
        };
        *field = log.display().to_string();
        save_paths(root, paths);
        let open = || Backend::open_in(root.to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
        let assert_partial = |backend: &Backend, skipped| {
            let summary = finish_sync(backend, None);
            assert_eq!(
                (summary.skipped, summary.io_errors),
                (skipped, 0),
                "{source:?}"
            );
            let row = backend.source_sync(source).1.unwrap();
            assert_eq!(row.last_success_at, None, "{source:?}");
            assert!(backend.sync_history().full.is_none(), "{source:?}");
            assert!(backend.sync_history().incremental.is_none(), "{source:?}");
            #[cfg(feature = "diagnostics")]
            assert_eq!(
                summary.diagnostic_outcome(&backend.settings.lock().unwrap().sync),
                "partial"
            );
            let run = summary.completion.unwrap().run;
            if skipped == 0 {
                let (_, reused, affected) =
                    backend.desktop_sync_snapshot(&SyncStatus::Finished(summary));
                assert_eq!(reused, Source::ALL.map(|s| s == source));
                assert!(affected, "{source:?}");
            }
            run
        };
        fs::write(&log, "{bad}\n").unwrap();
        let backend = open();
        backend.sync(true);
        assert!(assert_partial(&backend, 1).full);
        drop(backend);

        let backend = open();
        assert!(finish_sync(&backend, None).completion.is_none());
        backend.sync(true);
        let repeat = assert_partial(&backend, 0);
        assert!(repeat.full && repeat.previous.is_some());
        let persisted = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(root.join(SYNC_STATE_NAME)).unwrap()).unwrap()
        };
        assert_eq!(
            persisted()["reused_skips"],
            serde_json::json!([source.id()]),
            "{source:?}"
        );
        drop(backend);
        let backend = open();
        let restored = finish_sync(&backend, None);
        assert!(restored.completion.is_none());
        assert_eq!(restored.skipped, 0);
        let restored = SyncStatus::Finished(restored);
        assert!(backend.desktop_sync_snapshot(&restored).2);
        backend.sync(false);
        assert!(assert_partial(&backend, 0).full);
        assert!(!backend.desktop_sync_snapshot(&restored).2);
        let clean = "{\"type\":\"user\"}\n";
        let mut append = fs::OpenOptions::new().append(true).open(&log).unwrap();
        append.write_all(clean.as_bytes()).unwrap();
        backend.refresh_tray();
        assert!(!assert_partial(&backend, 0).full);
        drop(append);

        fs::write(&log, format!("{clean}{{partial")).unwrap();
        backend.sync(true);
        let fixed = finish_sync(&backend, None);
        assert_eq!((fixed.skipped, fixed.io_errors), (0, 0), "{source:?}");
        assert_eq!(
            backend.source_sync(source).1.unwrap().last_success_at,
            Some(fixed.checked_at)
        );
        assert!(backend.sync_history().full.is_some());
        assert!(backend.sync_history().incremental.is_some());
        assert!(persisted().get("reused_skips").is_none(), "{source:?}");
        #[cfg(feature = "diagnostics")]
        assert_eq!(
            fixed.diagnostic_outcome(&backend.settings.lock().unwrap().sync),
            "ok"
        );
        let (_, reused, affected) = backend.desktop_sync_snapshot(&SyncStatus::Finished(fixed));
        assert!(!affected && !reused.contains(&true));
    }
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

    let log = dir.path().join("合成 对话.jsonl");
    let upstream = dir.path().join("合成 消息.db");
    save_paths(
        dir.path(),
        SourcePaths {
            codex: log.display().to_string(),
            opencode: upstream.display().to_string(),
            ..offline_paths(dir.path().join("missing"))
        },
    );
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
