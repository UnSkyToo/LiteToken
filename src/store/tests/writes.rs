use super::*;

#[test]
fn read_cursors_reject_foreign_changes_without_blocking_other_keys_or_rewinds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("游标 竞争.db");
    let mut a = Store::open(&path).unwrap();
    let mut b = Store::open(&path).unwrap();
    let cursor = |offset, state: &str, guard: &str| Cursor {
        offset,
        state: state.into(),
        guard: guard.into(),
    };
    let initial = cursor(17, "initial", "guard");
    let advanced = cursor(55, "updated", "guard");
    for (key, other) in [
        ("state", Some(cursor(17, "updated", "guard"))),
        ("guard", Some(cursor(17, "initial", "other"))),
        ("offset", Some(advanced.clone())),
        ("insert", Some(advanced.clone())),
        ("delete", None),
    ] {
        if key != "insert" {
            b.apply_batch(key, &initial, &[]).unwrap();
        }
        let prior = a.cursor(key).unwrap();
        assert_eq!(prior.is_none(), key == "insert");
        if let Some(other) = &other {
            b.apply_batch(key, other, &[]).unwrap();
        } else {
            b.connection
                .execute("DELETE FROM sync_cursors WHERE cursor_key=?1", [key])
                .unwrap();
        }
        let stale = event(Source::Codex, key, 1, None, 4);
        for _ in 0..2 {
            assert!(
                a.apply_batch(key, &initial, std::slice::from_ref(&stale))
                    .is_err(),
                "{key}"
            );
            assert_eq!(b.cursor(key).unwrap(), other, "{key}");
            assert_eq!(
                b.report(&Query::default()).unwrap().totals.records,
                0,
                "{key}"
            );
        }
        assert_eq!(a.cursor(key).unwrap(), other);
        b.apply_batch("unrelated", &advanced, &[]).unwrap();
        a.apply_batch(key, &initial, &[]).unwrap();
        a.apply_batch(key, &initial, &[]).unwrap();
    }
    b.apply_batch("blind", &advanced, &[]).unwrap();
    a.apply_batch("blind", &initial, &[]).unwrap();
    assert_eq!(a.cursor("blind").unwrap(), Some(initial));
}

#[test]
fn codex_response_matching_requires_a_corroborated_legacy_model() {
    use crate::ingestion::CodexResponse;
    use rusqlite::{Error, params, types::Type};
    let response = CodexResponse {
        thread: "t".into(),
        ordinal: 7,
        id: Some("r".into()),
        explicit_thread: true,
        inferred_model: false,
    };
    let usage = event(Source::Codex, "e", 1, Some("m"), 1);
    for (blob, name, revision, legacy) in [
        (b"\x01m".as_slice(), "m", -1, true),
        (b"\x02m", "m", -2, true),
        (b"\x03m", "m", -3, true),
        ("\x04模型".as_bytes(), "模型", -4, true),
        (b"\x00m", "m", 0, false),
        (b"\x05m", "m", -5, false),
        (b"\x01", "", -1, false),
        (b"", "", -1, false),
        (b"\x01\xff", "m", -1, false),
        (b"\x01m", "M", -1, false),
        (b"\x01m", "m", -2, false),
        (b"\x01m", "m", 1, false),
        (b"\x01m\0", "m\0", -1, false),
        (b"\x01 ", " ", -1, false),
    ] {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let tx = store.begin_batch().unwrap();
        tx.0.execute(
            "INSERT INTO usage_events(source,event_key,timestamp,model,source_revision)
             VALUES('codex','e',1,?1,?2)",
            params![name, revision],
        )
        .unwrap();
        tx.0.execute(
            "INSERT INTO codex_response_observations
             (observation_key,origin,ordinal,response_id,explicit_thread,event_key,timestamp,model)
             VALUES(?1,'t',7,'r',1,'e',1,?2)",
            params![response.observation_key(), blob],
        )
        .unwrap();
        tx.0.execute_batch("PRAGMA query_only=ON").unwrap();
        let error = tx.matches_codex_response(&response, &usage).unwrap_err();
        let recognized = match &error {
            Error::FromSqlConversionFailure(2, Type::Blob, cause)
                if cause.is::<LegacyCodexModel>() =>
            {
                true
            }
            Error::InvalidColumnType(2, _, Type::Blob) => false,
            _ => panic!("unexpected failure {error:?}"),
        };
        assert_eq!(
            recognized, legacy,
            "{blob:?}, {name:?}, {revision}, {error:?}"
        );
        if legacy {
            // Matching bytes in a non-text projection are not evidence.
            tx.0.execute_batch(
                "PRAGMA query_only=OFF;
                 UPDATE usage_events SET model=CAST(model AS BLOB);
                 PRAGMA query_only=ON;",
            )
            .unwrap();
            assert!(
                matches!(
                    tx.matches_codex_response(&response, &usage),
                    Err(Error::InvalidColumnType(2, _, Type::Blob))
                ),
                "{blob:?}"
            );
        }
    }
}

#[test]
fn a_missed_renewal_keeps_the_competing_cursor_and_renews_its_peers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("renew.db");
    let mut store = Store::open(&path).unwrap();
    let mut writer = Store::open(&path).unwrap();
    let original = Cursor {
        offset: 17,
        state: "initial".into(),
        guard: "guard".into(),
    };
    for key in ["changed", "peer"] {
        store.apply_batch(key, &original, &[]).unwrap();
        assert_eq!(store.cursor(key).unwrap().as_ref(), Some(&original));
    }
    let changed = Cursor {
        state: "changed".into(),
        ..original.clone()
    };
    writer.apply_batch("changed", &changed, &[]).unwrap();
    store
        .renew_codex_cursors(&[
            ("changed".into(), original.clone(), "renew".into()),
            ("peer".into(), original.clone(), "renew".into()),
        ])
        .unwrap();
    assert_eq!(writer.cursor("changed").unwrap(), Some(changed));
    assert_eq!(writer.cursor("peer").unwrap().unwrap().state, "renew");
    assert!(store.apply_batch("changed", &original, &[]).is_err());
    writer.apply_batch("other", &original, &[]).unwrap();
    store.apply_batch("peer", &original, &[]).unwrap();
}

#[test]
fn superseded_scans_cannot_renew_cursors_or_publish_directory_evidence() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let current = Cursor {
        offset: 42,
        state: "current".into(),
        guard: "same".into(),
    };
    store.apply_batch("file", &current, &[]).unwrap();
    let renew = |store: &mut Store, prior| {
        store.renew_codex_cursors(&[("file".into(), prior, "renewed".into())])
    };
    // A stale renewal is a harmless miss, even at the same byte offset.
    renew(
        &mut store,
        Cursor {
            state: "old".into(),
            ..current.clone()
        },
    )
    .unwrap();
    assert_eq!(store.cursor("file").unwrap().as_ref(), Some(&current));
    store
        .connection
        .execute("INSERT INTO antigravity_workspaces VALUES('s','d')", [])
        .unwrap();
    let version = store.recovery_version().unwrap();
    store.set_sync_cancellation(Some(Arc::new(Mutex::new(true))));
    let interrupted = |result: rusqlite::Result<()>| {
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
    };
    interrupted(renew(&mut store, current.clone()));
    interrupted(
        store
            .begin_batch()
            .unwrap()
            .commit_inference(Some(("file", "stamp")), true),
    );
    interrupted(store.refresh_antigravity_workspaces(Default::default()));
    assert_eq!(store.cursor("file").unwrap(), Some(current));
    assert!(store.codex_inference_files().unwrap().is_empty());
    assert!(
        store
            .connection
            .prepare(
                "SELECT 1 FROM antigravity_workspaces WHERE session_key='s' AND directory_key='d'"
            )
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert_eq!(store.recovery_version().unwrap(), version);
}

#[test]
fn batched_gap_matching_preserves_session_and_event_checks_past_the_budget() {
    use crate::ingestion::lineage::Hint;
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store
        .connection
        .execute_batch(
            "CREATE TEMP TABLE lineage_keys(sid TEXT,k TEXT,PRIMARY KEY(sid,k)) WITHOUT ROWID;",
        )
        .unwrap();
    let mut first = 0;
    for end in [3, 8200] {
        let events = (first..end)
            .map(|n| event(Source::Codex, &format!("{n:05}"), 123, Some("gpt-5.4"), n))
            .collect::<Vec<_>>();
        store
            .apply_batch("fixture", &Cursor::default(), &events)
            .unwrap();
        store
            .connection
            .execute_batch(
                "INSERT OR IGNORE INTO lineage_keys SELECT 's',event_key FROM usage_events",
            )
            .unwrap();
        let matches = store.gap_matcher().unwrap();
        for item in [&events[0], events.last().unwrap()] {
            let mut hint = Hint {
                event: item.clone(),
                session: "s".into(),
                directory: "d".into(),
                kind: 4,
                response: None,
            };
            assert!(matches(&hint).unwrap());
            hint.session = "other".into();
            assert!(!matches(&hint).unwrap());
            hint.session = "s".into();
            hint.event.tokens.total = Some(100_000);
            assert!(!matches(&hint).unwrap());
        }
        first = end;
    }
}

#[test]
fn explicit_zero_only_wins_native_ties_with_unchanged_counts() {
    for source in [Source::OpenCode, Source::Antigravity] {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let mut row = event(source, "a", 1, None, 20);
        row.revision = Some(5);
        row.tokens.cache_read = Some(0);
        row.tokens.cache_write = Some(0);
        let mut save = |row: &UsageEvent, expected_changes, expected_records| {
            let changes = store
                .apply_batch("file", &Cursor::default(), std::slice::from_ref(row))
                .unwrap();
            assert_eq!(changes, expected_changes);
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(totals.cache_sample.records, expected_records);
            assert_eq!(totals.total, row.tokens.total);
            store.refresh_rollups().unwrap();
            assert_eq!(store.report(&Query::default()).unwrap().totals, totals);
        };
        save(&row, 1, 1);
        row.tokens.cache_read = None;
        save(&row, 0, 1);
        row.model = Some("gpt-5.4".into());
        save(&row, 1, 1);
        row.revision = Some(6);
        save(&row, 1, 0);
        row.tokens.cache_read = Some(0);
        save(&row, 1, 1);
        row.tokens.input = Some(7);
        row.tokens.total = Some(7);
        row.tokens.cache_read = None;
        save(&row, 1, 0);
    }
}

#[test]
fn replays_refine_a_stable_event_and_the_cursor_survives_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("用量 数据库.sqlite");
    let initial = Cursor {
        offset: 100,
        state: "first".into(),
        guard: "guard-1".into(),
    };
    let final_cursor = Cursor {
        offset: 600,
        state: "last".into(),
        guard: "guard-2".into(),
    };
    let first_day = date(2025, 8, 31);
    let second_day = date(2025, 9, 1);
    let mut fragment = event(
        Source::Claude,
        "shared-id",
        time(second_day, 0, 0, 1),
        None,
        3,
    );
    fragment.tokens.output = None;
    fragment.tokens.total = None;
    let mut full = event(
        Source::Claude,
        "shared-id",
        time(first_day, 23, 59, 59),
        Some("claude-test"),
        8,
    );
    full.tokens.output = Some(5);
    full.tokens.total = Some(13);
    full.tokens.cache_read = Some(2);
    let other_source = event(
        Source::Codex,
        "shared-id",
        time(second_day, 1, 0, 0),
        Some("codex-test"),
        5,
    );

    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.cursor("文件 A").unwrap(), None);
    assert_eq!(
        store
            .apply_batch("文件 A", &initial, std::slice::from_ref(&fragment))
            .unwrap(),
        1
    );
    let persisted_events = [full, other_source];
    assert_eq!(
        store
            .apply_batch("文件 A", &final_cursor, &persisted_events)
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .apply_batch("文件 A", &final_cursor, &persisted_events)
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .apply_batch("文件 B", &final_cursor, &[fragment])
            .unwrap(),
        0
    );
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.cursor("文件 A").unwrap(), Some(final_cursor.clone()));
    assert_eq!(store.cursor("文件 B").unwrap(), Some(final_cursor));
    let report = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(
        report.totals,
        Totals {
            cache_sample: crate::domain::CacheSample {
                input: 8,
                read: 2,
                records: 1
            },
            input: Some(13),
            fresh_input: Some(6),
            output: Some(5),
            total: Some(18),
            cache_read: Some(2),
            cache_write: None,
            records: 2,
            // Neither synthetic model has a published rate.
            unestimated_records: 2,
            estimated_usd: Some(0),
            incomplete: false,
            ..Totals::default()
        }
    );
    assert_eq!(report.daily[0].date, first_day);
    assert_eq!(report.daily[0].totals.total, Some(13));
    assert_eq!(report.daily[1].date, second_day);
    assert_eq!(report.models[0].name, "claude-test");
    assert_eq!(report.sources[0].name, Source::Claude.id());
}

#[test]
fn a_failed_batch_keeps_the_committed_events_and_cursor() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let initial = Cursor {
        offset: 10,
        ..Cursor::default()
    };
    let next = Cursor {
        offset: 20,
        ..Cursor::default()
    };
    let events = [
        event(Source::Claude, "accepted", 1, None, 3),
        event(Source::Codex, "rejected", 2, None, 5),
    ];
    store.apply_batch("file", &initial, &[]).unwrap();
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER fail_sync BEFORE UPDATE ON sync_cursors
         BEGIN SELECT RAISE(ABORT, 'synthetic cursor write failure'); END;",
        )
        .unwrap();

    assert!(store.apply_batch("file", &next, &events).is_err());
    assert_eq!(store.cursor("file").unwrap(), Some(initial));
    assert_eq!(
        store
            .report_in_timezone(&Query::default(), &Utc)
            .unwrap()
            .totals
            .records,
        0
    );

    store
        .connection
        .execute_batch("DROP TRIGGER fail_sync")
        .unwrap();
    assert_eq!(store.apply_batch("file", &next, &events).unwrap(), 2);
    assert_eq!(store.cursor("file").unwrap(), Some(next));
    assert_eq!(
        store
            .report_in_timezone(&Query::default(), &Utc)
            .unwrap()
            .totals
            .total,
        Some(8)
    );
}
