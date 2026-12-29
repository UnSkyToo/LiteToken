use super::*;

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
            unestimated_records: 1,
            estimated_usd: Some(3_120_000),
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
