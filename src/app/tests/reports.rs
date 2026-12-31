use super::*;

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

#[test]
fn public_stale_callbacks_are_independent_of_report_projection() {
    use crate::store::analysis::Selection;
    for compact in [false, true] {
        let (_dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
        let backend = if compact {
            backend.with_desktop_reports()
        } else {
            backend
        };
        backend.request_report(ReportTarget::Main, 1, Query::default());
        let Update::Report { mut version, .. } = receive(&backend) else {
            panic!("missing overview, compact={compact}")
        };
        version.review_luna = !version.review_luna;
        backend.request_analysis(2, Query::default(), version, Selection::default());
        assert!(
            matches!(
                receive(&backend),
                Update::Analysis { request_id: 2, result: Some(page) } if page.stale
            ),
            "compact={compact}"
        );
        backend.request_ranking(3, Query::default(), None, version);
        assert!(
            matches!(
                receive(&backend),
                Update::Ranking {
                    request_id: 3,
                    report: None
                }
            ),
            "compact={compact}"
        );
    }
}

#[test]
fn desktop_pin_can_retry_with_the_refreshed_overview_version() {
    let (_dir, backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let backend = backend.with_desktop_reports();
    let overview = |id| {
        backend.request_report(ReportTarget::Main, id, Query::default());
        let Update::Report {
            request_id,
            version,
            ..
        } = receive(&backend)
        else {
            panic!("missing overview {id}")
        };
        assert_eq!(request_id, id);
        version
    };
    let old = overview(1);
    fs::write(backend.paths().claude, concat!(
        r#"{"type":"assistant","timestamp":"2026-12-13T04:00:00Z","sessionId":"id","message":{"id":"one","model":"synthetic","usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        "\n"
    )).unwrap();
    backend.sync(true);
    finish_sync(&backend, None);
    backend.request_pinned_ranking(2, Query::default(), None, old);
    assert!(matches!(
        receive(&backend),
        Update::ReportStale { request_id: 2 }
    ));
    let current = overview(3);
    assert_ne!(current, old);
    backend.request_pinned_ranking(4, Query::default(), None, current);
    let Update::Ranking {
        request_id: 4,
        report: Some(report),
    } = receive(&backend)
    else {
        panic!("missing ranking after refreshing the pin")
    };
    assert_eq!(report.totals.total, Some(12));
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
fn export_rejects_usage_committed_while_waiting_for_pricing() {
    use crate::domain::ExportKind;

    let (root, mut backend) = synthetic_backend(BACKGROUND_SYNC_INTERVAL);
    let db = root.path().join(DATABASE_NAME);
    let report = |backend: &Backend| {
        backend.request_report(ReportTarget::Main, 1, Query::default());
        let Update::Report { version, .. } = receive(backend) else {
            panic!("missing report")
        };
        version
    };
    let mut version = report(&backend);
    for kind in [ExportKind::Details, ExportKind::Daily] {
        let output = root.path().join(format!("并发 导出 {kind:?}"));
        fs::create_dir(&output).unwrap();
        let destination = output.join("用量.csv");
        let export = |backend: &mut Backend, version| {
            backend
                .run_data_job(DataJob::Export {
                    destination: destination.clone(),
                    query: Query::default(),
                    version,
                    kind,
                })
                .unwrap();
            backend.data.wait_for_job();
            let Update::DataFinished(result) = receive(backend) else {
                panic!("missing {kind:?} completion")
            };
            assert!(backend.updates.try_recv().is_err());
            result
        };
        // The staged file already passed the read-only version check.
        let mut writer = Store::open(&db).unwrap();
        backend.data.before_export_publish = Some(Box::new(move || {
            let event = event(Source::Codex, &format!("{kind:?}"), 11);
            writer
                .apply_batch("synthetic", &Cursor::default(), &[event])
                .unwrap();
        }));
        assert_eq!(
            export(&mut backend, version).unwrap_err(),
            t::export_stale(),
            "{kind:?}"
        );
        assert_eq!(fs::read_dir(&output).unwrap().count(), 0);
        version = report(&backend);
        export(&mut backend, version).unwrap();
        let fixed = output.join("fixed.csv");
        crate::store::export::csv(&db, &fixed, &Query::default(), version, kind).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), fs::read(fixed).unwrap());
    }
}

#[test]
fn export_rechecks_review_pricing_at_submission_and_publication() {
    use crate::domain::ExportKind;
    use crate::pricing::CODEX_AUTO_REVIEW_MODEL;

    let root = tempfile::tempdir().unwrap();
    save_paths(root.path(), offline_paths(root.path().join("offline")));
    let db = root.path().join(DATABASE_NAME);
    let mut review = event(Source::Codex, "review", 1_000_001);
    review.model = Some(CODEX_AUTO_REVIEW_MODEL.into());
    review.tokens.input = Some(1_000_000);
    review.tokens.cache_read = Some(0);
    review.tokens.output = Some(1);
    let mut store = Store::open(&db).unwrap();
    store
        .apply_batch("review", &Cursor::default(), &[review])
        .unwrap();
    store.refresh_rollups().unwrap();
    drop(store);
    let mut backend = Backend::open_in(root.path().to_owned(), BACKGROUND_SYNC_INTERVAL).unwrap();
    let (woke, file_wakeups) = mpsc::channel();
    backend.set_waker(move || {
        if thread::current().name() == Some("litetoken-files") {
            let _ = woke.send(());
        }
    });
    let report = |backend: &Backend, luna, amount| {
        backend.save_desktop_settings(
            backend.paths(),
            backend.theme(),
            backend.language(),
            luna,
            1,
        );
        backend.flush_preferences().unwrap();
        assert!(matches!(
            receive(backend),
            Update::SettingsFinished {
                saved: true,
                pricing_changed: true,
                ..
            }
        ));
        backend.request_report(ReportTarget::Main, 2, Query::default());
        let Update::Report {
            report, version, ..
        } = receive(backend)
        else {
            panic!("missing report")
        };
        assert_eq!(report.totals.estimated_usd, Some(amount));
        version
    };
    for kind in [ExportKind::Details, ExportKind::Daily] {
        let old = report(&backend, true, 200_001_200_000);
        let output = root.path().join(format!("自动审查 {kind:?}"));
        fs::create_dir(&output).unwrap();
        let destination = output.join("用量.csv");
        let job = |version| DataJob::Export {
            destination: destination.clone(),
            query: Query::default(),
            version,
            kind,
        };
        let finish = |backend: &mut Backend| {
            backend.data.wait_for_job();
            assert_eq!(file_wakeups.try_iter().count(), 1, "{kind:?}");
            let Update::DataFinished(result) = receive(backend) else {
                panic!("missing {kind:?} export")
            };
            result
        };
        // Pause the file worker after staging. A preference save and report
        // refresh must both complete while publication is pending.
        let (ready, staged) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        backend.data.before_export_publish = Some(Box::new(move || {
            ready.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        backend.run_data_job(job(old)).unwrap();
        staged.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
        let current = report(&backend, false, 0);
        resume.send(()).unwrap();
        assert_eq!(
            finish(&mut backend).unwrap_err(),
            t::export_stale(),
            "{kind:?}"
        );
        assert_eq!(fs::read_dir(&output).unwrap().count(), 0);

        // Stale submissions must finish via the file worker without even
        // probing the destination for collisions.
        for exists in [false, true] {
            if exists {
                fs::write(&destination, b"keep").unwrap();
            }
            backend.run_data_job(job(old)).unwrap();
            assert_eq!(
                finish(&mut backend).unwrap_err(),
                t::export_stale(),
                "{kind:?}, exists={exists}"
            );
            assert!(backend.updates.try_recv().is_err());
            assert_eq!(destination.exists(), exists);
        }
        assert_eq!(fs::read(&destination).unwrap(), b"keep");
        fs::rename(&destination, output.join("existing.csv")).unwrap();
        backend.run_data_job(job(current)).unwrap();
        finish(&mut backend).unwrap();
        let csv = fs::read_to_string(&destination).unwrap();
        let row: Vec<_> = csv.lines().nth(1).unwrap().split(',').collect();
        assert_eq!(row.len(), 25);
        assert_eq!(
            &row[16..21],
            &["0.000000000000", "", "", "0.000000000000", ""]
        );
        let fixed = output.join("fixed.csv");
        crate::store::export::csv(&db, &fixed, &Query::default(), current, kind).unwrap();
        assert_eq!(fs::read_to_string(fixed).unwrap(), csv);
        let original = output.join("luna.csv");
        crate::store::export::csv(&db, &original, &Query::default(), old, kind).unwrap();
        assert!(
            fs::read_to_string(original)
                .unwrap()
                .contains(",0.200001200000,,,,0.200001200000,")
        );
    }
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
