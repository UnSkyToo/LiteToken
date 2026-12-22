use super::*;
use crate::{
    domain::{Cursor, Query, Source, Tokens, UsageEvent},
    store::Store,
};

fn event(total: u64) -> UsageEvent {
    UsageEvent {
        source: Source::Codex,
        key: format!("test-{total}"),
        timestamp: 1_780_000_000,
        model: Some("synthetic".into()),
        tokens: Tokens {
            total: Some(total),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: None,
    }
}

fn fixture(path: &Path, total: u64) -> Store {
    let mut store = Store::open(path).unwrap();
    store
        .apply_batch(
            "input",
            &Cursor {
                offset: total,
                state: "position".into(),
                guard: "test".into(),
            },
            &[event(total)],
        )
        .unwrap();
    store
        .connection
        .execute_batch("INSERT INTO rollout_audits VALUES ('history')")
        .unwrap();
    store
}

fn check(path: &Path, total: u64) {
    let mut store = Store::open(path).unwrap();
    let cursor = store.cursor("input").unwrap().unwrap();
    assert_eq!(cursor.offset, total);
    assert_eq!(
        store
            .apply_batch("input", &cursor, &[event(total)])
            .unwrap(),
        0
    );
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (1, Some(total)));
    assert!(
        store
            .connection
            .prepare("SELECT 1 FROM rollout_audits WHERE namespace='history'")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn live_wal_snapshot_excludes_inflight_import_and_travels_alone() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("用量 数据库.sqlite3");
    let save = dir.path().join("上次 备份.sqlite3");
    let store = fixture(&live, 31);
    store
        .connection
        .execute_batch(
            "BEGIN IMMEDIATE; DELETE FROM usage_events; DELETE FROM sync_cursors;
        DELETE FROM rollout_audits;",
        )
        .unwrap();
    assert!(sibling(&live, "-wal").metadata().unwrap().len() > 0);
    create(&live, &save).unwrap();
    assert!(standalone(&save).is_ok());
    let moved = tempfile::tempdir().unwrap();
    let path = moved.path().join("新 环境.sqlite3");
    fs::copy(&save, &path).unwrap();
    check(&path, 31);
    store.connection.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn restart_consumes_private_copy_once_and_preserves_a_recoverable_original() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("本机.sqlite3");
    let save = dir.path().join("外部.sqlite3");
    let store = fixture(&live, 12);
    drop(fixture(&save, 71));
    let original = fs::read(&save).unwrap();
    assert!(standalone(&save).is_ok());
    stage_restore(&live, &save).unwrap();
    assert!(pending(&live));
    assert!(stage_restore(&live, &save).is_err());
    assert_eq!(fs::read(&save).unwrap(), original);
    #[cfg(windows)]
    assert!(standalone(&save).is_ok());
    assert_eq!(store.cursor("input").unwrap().unwrap().offset, 12);
    fs::remove_file(&save).unwrap();
    drop(store);
    let previous = apply_pending(&live).unwrap().unwrap();
    assert!(!pending(&live));
    check(&live, 71);
    check(&previous, 12);
    assert!(apply_pending(&live).unwrap().is_none());
    stage_restore(&live, &previous).unwrap();
    apply_pending(&live).unwrap();
    check(&live, 12);
}

#[test]
fn cancellation_and_empty_destination_do_not_create_orphan_databases() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("new.sqlite3");
    let save = dir.path().join("external.sqlite3");
    drop(fixture(&save, 29));
    stage_restore(&live, &save).unwrap();
    cancel(&live).unwrap();
    cancel(&live).unwrap();
    apply_pending(&live).unwrap();
    assert!(!live.exists());
    stage_restore(&live, &save).unwrap();
    fs::write(sibling(&live, "-wal"), b"orphan").unwrap();
    assert!(apply_pending(&live).is_err());
    assert!(!live.exists());
    fs::remove_file(sibling(&live, "-wal")).unwrap();
    stage_restore(&live, &save).unwrap();
    assert!(apply_pending(&live).unwrap().is_none());
    check(&live, 29);
}

#[test]
fn never_overwrites_destination_sidecars_or_source_alias() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("usage.sqlite3");
    let save = dir.path().join("alias.sqlite3");
    drop(fixture(&live, 45));
    fs::hard_link(&live, &save).unwrap();
    for path in [&save, &live] {
        assert!(create(&live, path).is_err());
        assert!(stage_restore(&live, path).is_err());
    }
    let path = dir.path().join("backup.sqlite3");
    fs::write(sibling(&path, "-shm"), b"keep").unwrap();
    assert!(create(&live, &path).is_err());
    assert!(!path.exists());
    assert!(create(&live, &sibling(&live, "-journal")).is_err());
    assert!(create(&live, &marker(&live)).is_err());
    assert!(!pending(&live));
    check(&live, 45);
}

#[test]
fn invalid_or_newer_databases_never_replace_live_usage() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("usage.sqlite3");
    drop(fixture(&live, 35));
    let bad = dir.path().join("bad.db");
    fs::write(&bad, b"non-sqlite").unwrap();
    assert!(stage_restore(&live, &bad).is_err());
    for (index, sql) in [
        "DROP TABLE sync_cursors",
        "DROP TABLE rollout_audits",
        "CREATE TRIGGER unwanted AFTER DELETE ON sync_cursors BEGIN DELETE FROM usage_events; END;",
        "UPDATE usage_events SET input_tokens='invalid'",
        "UPDATE usage_events SET timestamp=9223372036854775807",
        "INSERT INTO gemini_parents VALUES ('a','b'),('b','a')",
        "UPDATE usage_events SET recorded_cost_units=x'44'",
        "UPDATE usage_events SET recorded_cost_units='12.3'",
        "UPDATE usage_events SET recorded_cost_units='340282366920938463463374607431768211456'",
        "DROP INDEX gemini_by_layer",
        "DROP INDEX usage_by_timestamp; CREATE INDEX usage_by_timestamp ON usage_events(model)",
        "DROP TABLE gemini_heads; PRAGMA user_version=8",
        "DROP TABLE claude_prefixes; PRAGMA user_version=8",
        "DROP INDEX gemini_location_file; PRAGMA user_version=8",
        "ALTER TABLE usage_events DROP COLUMN source_revision; PRAGMA user_version=7",
        "DROP TABLE gemini_locations; PRAGMA user_version=7",
        "DROP INDEX codex_observation_slot; PRAGMA user_version=7",
        "PRAGMA user_version=9999",
    ]
    .iter()
    .enumerate()
    {
        let save = dir.path().join(format!("bad-{index}.db"));
        fixture(&save, 77).connection.execute_batch(sql).unwrap();
        assert!(stage_restore(&live, &save).is_err(), "{sql}");
        assert!(!pending(&live));
    }
    check(&live, 35);
}

#[test]
fn restored_projection_is_rebuilt_from_events_without_touching_the_source() {
    let dir = tempfile::tempdir().unwrap();
    for (i, sql) in [
        "DELETE FROM report_overview",
        "UPDATE report_overview SET records=88",
        "DELETE FROM report_hourly",
        "UPDATE report_hourly SET records=88",
        "DELETE FROM report_price_ranges",
        "UPDATE report_owners SET session_key='untrusted',directory_key='invented'",
    ]
    .into_iter()
    .enumerate()
    {
        let live = dir.path().join(format!("live-{i}.sqlite3"));
        let save = dir.path().join(format!("saved-{i}.sqlite3"));
        let mut store = fixture(&save, 21);
        store
            .connection
            .execute(
                "UPDATE usage_events SET recorded_cost_units=?1",
                [u128::MAX.to_string()],
            )
            .unwrap();
        assert_eq!(store.refresh_rollups().unwrap(), 1);
        store.connection.execute_batch(sql).unwrap();
        drop(store);
        let bytes = fs::read(&save).unwrap();
        stage_restore(&live, &save).unwrap();
        apply_pending(&live).unwrap();
        assert_eq!(fs::read(&save).unwrap(), bytes);
        let mut restored = Store::open(&live).unwrap();
        assert!(
            !restored
                .connection
                .prepare("SELECT 1 FROM report_owners UNION ALL SELECT 1 FROM report_price_ranges")
                .unwrap()
                .exists([])
                .unwrap()
        );
        let check_totals = |store: &Store| {
            let t = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (t.records, t.total, t.estimated_usd),
                (1, Some(21), Some(u128::MAX))
            );
        };
        check_totals(&restored);
        assert_eq!(restored.refresh_rollups().unwrap(), 1);
        check_totals(&restored);
    }
}

#[test]
fn v12_snapshot_can_be_explicitly_restored_without_migrating_the_original() {
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("格式 12.sqlite3");
    let live = root.path().join("格式 13.sqlite3");
    fixture(&old, 31)
        .connection
        .execute_batch(
            "DROP TRIGGER link_owner;
         DROP TRIGGER unlink_owner;
         DROP TRIGGER revise_owner;
         DROP TABLE report_owners;
         DROP TABLE report_price_ranges;
         DROP INDEX codex_directory_gaps;
         PRAGMA user_version=12;",
        )
        .unwrap();
    let original = fs::read(&old).unwrap();
    stage_restore(&live, &old).unwrap();
    apply_pending(&live).unwrap();
    check(&live, 31);
    assert_eq!(fs::read(&old).unwrap(), original);
    let mut store = Store::open(&live).unwrap();
    assert_eq!(store.refresh_rollups().unwrap(), 1);
    assert_eq!(version(&store.connection).unwrap(), migrations::VERSION);
}

#[test]
fn rollback_preserves_invalid_cost_in_the_original_without_importing_it() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.sqlite3");
    let good = dir.path().join("good.sqlite3");
    drop(fixture(&good, 12));
    fixture(&live, 18)
        .connection
        .execute_batch("UPDATE usage_events SET recorded_cost_units=x'44'; PRAGMA user_version=8")
        .unwrap();
    stage_restore(&live, &good).unwrap();
    let original = apply_pending(&live).unwrap().unwrap();
    check(&live, 12);
    let old = Connection::open(&original).unwrap();
    assert_eq!(version(&old).unwrap(), 8);
    assert_eq!(
        old.query_row("SELECT recorded_cost_units FROM usage_events", [], |r| r
            .get::<_, Vec<u8>>(0))
            .unwrap(),
        [0x44]
    );
    drop(old);
    assert!(stage_restore(&live, &original).is_err());
    check(&live, 12);
}

#[test]
fn legacy_copy_is_upgraded_in_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("usage.sqlite3");
    let legacy = dir.path().join("legacy.sqlite3");
    fixture(&legacy, 26)
        .connection
        .execute_batch(
            "DROP TABLE report_policy; DROP TABLE report_dirty; DROP TABLE report_hourly;
         DROP TABLE claude_pending; DROP TABLE claude_prefixes; DROP INDEX gemini_location_file;
         DROP TABLE IF EXISTS event_attribution; DROP TABLE IF EXISTS codex_attribution;
         DROP TABLE IF EXISTS claude_attribution; PRAGMA user_version=7;",
        )
        .unwrap();
    let bytes = fs::read(&legacy).unwrap();
    stage_restore(&live, &legacy).unwrap();
    apply_pending(&live).unwrap();
    assert_eq!(fs::read(&legacy).unwrap(), bytes);
    check(&live, 26);
}

#[test]
fn substituted_staging_and_inert_files_are_never_applied() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("usage.sqlite3");
    let save = dir.path().join("external.sqlite3");
    drop(fixture(&live, 44));
    drop(fixture(&save, 88));
    stage_restore(&live, &save).unwrap();
    let request = fs::read_to_string(marker(&live)).unwrap();
    let path = staged(
        &live,
        u64::from_str_radix(&request[MARKER.len()..], 16).unwrap(),
    );
    fs::copy(&live, &path).unwrap();
    assert!(apply_pending(&live).is_err());
    assert!(!pending(&live));
    fs::copy(&save, &path).unwrap();
    assert!(apply_pending(&live).unwrap().is_none());
    check(&live, 44);
}

#[test]
fn v9_backup_upgrades_in_isolation_and_context_conflicts_survive_restore() {
    let dir = tempfile::tempdir().unwrap();
    let v9 = dir.path().join("旧版 9.sqlite3");
    let live = dir.path().join("active.sqlite3");
    let v10 = dir.path().join("新版 10.sqlite3");
    fixture(&v9, 30)
        .connection
        .execute_batch("DROP TABLE codex_directory_context; PRAGMA user_version=9")
        .unwrap();
    stage_restore(&live, &v9).unwrap();
    apply_pending(&live).unwrap();
    assert_eq!(version(&Connection::open(&v9).unwrap()).unwrap(), 9);
    let store = Store::open(&live).unwrap();
    assert_eq!(version(&store.connection).unwrap(), migrations::VERSION);
    store
        .connection
        .execute_batch(
            "INSERT INTO codex_directory_context VALUES('1234567890abcdef1234567890abcdef','')",
        )
        .unwrap();
    create(&live, &v10).unwrap();
    drop(store);
    stage_restore(&live, &v10).unwrap();
    apply_pending(&live).unwrap();
    let db = Connection::open(&live).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT directory_key FROM codex_directory_context",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        ""
    );
    drop(db);
    Connection::open(&v10)
        .unwrap()
        .execute_batch("UPDATE codex_directory_context SET directory_key='untrusted'")
        .unwrap();
    assert!(stage_restore(&live, &v10).is_err());
    assert!(!pending(&live));
}

#[test]
fn v8_without_attribution_retains_saved_daily_history() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("usage.sqlite3");
    let legacy = dir.path().join("旧汇总.sqlite3");
    let store = fixture(&legacy, 35);
    store.connection.execute_batch(
        "DROP TRIGGER retire_attribution;
         DROP TRIGGER retire_claude_observation;
         DROP TRIGGER retire_claude_pending;
         DROP TRIGGER retire_codex_observation;
         DROP TABLE event_attribution;
         DROP TABLE claude_attribution;
         DROP TABLE codex_attribution;
         CREATE TABLE imported_daily_usage (
            date TEXT NOT NULL, app TEXT NOT NULL, model TEXT NOT NULL,
            records INTEGER NOT NULL, input_tokens INTEGER, fresh_input_tokens INTEGER,
            output_tokens INTEGER, total_tokens INTEGER, cache_read_tokens INTEGER,
            cache_write_tokens INTEGER, cost_units TEXT, incomplete INTEGER NOT NULL,
            preferred INTEGER NOT NULL, PRIMARY KEY(date,app,model)
         ) WITHOUT ROWID;
         INSERT INTO imported_daily_usage(date,app,model,records,total_tokens,cost_units,incomplete,preferred)
           VALUES ('2021-07-01','synthetic','history',-9223372036854775807,-9223372036854775801,'597',0,1);
         PRAGMA user_version=8;").unwrap();
    drop(store);
    stage_restore(&live, &legacy).unwrap();
    apply_pending(&live).unwrap();
    let store = Store::open(&live).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(42)));
    assert_eq!(totals.historical_records, 1);
    assert_eq!(version(&store.connection).unwrap(), migrations::VERSION);
    assert_eq!(version(&Connection::open(&legacy).unwrap()).unwrap(), 8);
}

#[test]
fn incomplete_write_rolls_back_the_destination_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.sqlite3");
    let mut dest = fixture(&live, 49);
    let source = fixture(&dir.path().join("source.sqlite3"), 52);
    source
        .connection
        .execute_batch("UPDATE sync_cursors SET state = hex(zeroblob(256000));")
        .unwrap();
    let pages: u32 = dest
        .connection
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    dest.connection
        .pragma_update(None, "max_page_count", pages)
        .unwrap();
    assert!(copy(&source.connection, &mut dest.connection).is_err());
    drop(dest);
    check(&live, 49);
}

#[test]
fn malformed_request_is_disarmed_and_does_not_block_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("usage.sqlite3");
    let save = dir.path().join("backup.sqlite3");
    drop(fixture(&live, 52));
    drop(fixture(&save, 83));
    fs::write(marker(&live), b"truncated").unwrap();
    assert!(apply_pending(&live).is_err());
    assert!(!pending(&live));
    assert!(apply_pending(&live).unwrap().is_none());
    check(&live, 52);
    stage_restore(&live, &save).unwrap();
    cancel(&live).unwrap();
}

#[test]
fn v13_backups_upgrade_in_isolation_and_missing_v14_evidence_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("格式 13.sqlite3");
    let live = dir.path().join("现有用量.sqlite3");
    fixture(&source, 73)
        .connection
        .execute_batch(
            "DROP TRIGGER retire_gemini_attribution;
         DROP TRIGGER retire_antigravity_workspace;
         DROP INDEX antigravity_sessions;
         DROP TABLE antigravity_workspaces;
         DROP TABLE gemini_attribution;
         DROP TABLE gemini_project_markers;
         PRAGMA user_version=13;",
        )
        .unwrap();
    let bytes = fs::read(&source).unwrap();
    stage_restore(&live, &source).unwrap();
    apply_pending(&live).unwrap();
    check(&live, 73);
    assert_eq!(fs::read(&source).unwrap(), bytes);
    for (i, damage) in [
        "DROP TABLE gemini_attribution",
        "DROP TABLE gemini_project_markers",
        "DROP TABLE antigravity_workspaces",
        "DROP TRIGGER gemini_workspace_changed",
        "INSERT INTO gemini_attribution VALUES ('missing','event','0123456789abcdef0123456789abcdef',NULL)",
        "INSERT INTO gemini_project_markers VALUES ('missing',x'00','0123456789abcdef0123456789abcdef')",
        "INSERT INTO antigravity_workspaces VALUES ('0123456789abcdef0123456789abcdef','0123456789abcdef0123456789abcdef')"
    ].into_iter().enumerate() {
        let bad=dir.path().join(format!("损坏{i}.sqlite3"));
        fixture(&bad, 51).connection.execute_batch(damage).unwrap();
        assert!(stage_restore(&live,&bad).is_err(),"{damage}");
        assert!(!pending(&live));
    }
    check(&live, 73);
}

#[test]
fn corrupt_session_is_rejected_before_staging_and_live_analysis_is_untouched() {
    use crate::store::read::snapshot_version;
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.sqlite3");
    let snap = dir.path().join("copy.sqlite3");
    drop(fixture(&live, 50));
    let st = fixture(&snap, 99);
    st.connection
        .execute_batch(
            "INSERT INTO event_attribution(source,event_key,session_key)
         SELECT source,event_key,x'ff' FROM usage_events;",
        )
        .unwrap();
    drop(st);
    assert!(stage_restore(&live, &snap).is_err());
    assert!(!pending(&live));
    assert!(apply_pending(&live).unwrap().is_none());
    let reader = ReportReader::open(&live).unwrap();
    let analysis = reader.analysis(
        &Query::default(),
        snapshot_version(&reader.connection, false).unwrap(),
        &Selection::default(),
        || false,
    );
    let total = reader
        .report(&Query::default(), false)
        .unwrap()
        .totals
        .total;
    assert_eq!(total, Some(50));
    assert_eq!(analysis.unwrap().unwrap().matched.total, total);
}

#[test]
fn attribution_restore_requires_valid_keys_and_matching_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("原 用量.sqlite3");
    let source = dir.path().join("备份 用量.sqlite3");
    drop(fixture(&live, 50));
    let store = fixture(&source, 99);
    store.connection.execute_batch(
        "INSERT INTO event_attribution VALUES ('codex','test-99','','1234567890abcdef1234567890abcdef');
         INSERT INTO claude_pending (event_key,origin,fragments,timestamp) VALUES ('partial','file',1,1);
         INSERT INTO claude_attribution VALUES ('partial','file',1,NULL,'');
         INSERT INTO codex_response_observations
             (observation_key,origin,ordinal,response_id,explicit_thread,legacy,event_key,timestamp)
             VALUES ('obs','thread',2,'r',1,0,'test-99',1);
         INSERT INTO codex_attribution VALUES ('obs','1234567890abcdef1234567890abcdef',NULL);"
    ).unwrap();
    drop(store);
    // Unknown and conflicting evidence are both legitimate states.
    stage_restore(&live, &source).unwrap();
    cancel(&live).unwrap();
    for (index, sql) in [
        "UPDATE event_attribution SET directory_key='short'",
        "UPDATE event_attribution SET session_key='1234567890abcdef1234567890abcdeG'",
        "UPDATE event_attribution SET event_key='orphan'",
        "UPDATE event_attribution SET session_key=NULL,directory_key=NULL",
        "UPDATE claude_attribution SET pending=0",
        "UPDATE claude_attribution SET pending=2",
        "UPDATE claude_attribution SET session_key=x'41'",
        "UPDATE codex_attribution SET directory_key=x'41'",
        "UPDATE codex_attribution SET observation_key='orphan'",
    ]
    .iter()
    .enumerate()
    {
        let broken = dir.path().join(format!("failed-{index}.sqlite3"));
        fs::copy(&source, &broken).unwrap();
        Connection::open(&broken)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        assert!(stage_restore(&live, &broken).is_err(), "{sql}");
        assert!(!pending(&live));
    }
    check(&live, 50);
    stage_restore(&live, &source).unwrap();
    let original = apply_pending(&live).unwrap().unwrap();
    check(&live, 99);
    check(&original, 50);
}

#[test]
fn malformed_text_unreadable_by_real_reports_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("live.sqlite3");
    let copy = dir.path().join("bad.sqlite3");
    fixture(&copy, 12)
        .connection
        .execute_batch("UPDATE usage_events SET model=CAST(x'ff' AS TEXT)")
        .unwrap();
    assert!(stage_restore(&target, &copy).is_err());
    assert!(!pending(&target));
    assert!(!target.exists());
}

#[test]
fn v15_upgrades_and_restores_rebuild_both_projections_without_changing_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("旧格式 15.sqlite3");
    let live = dir.path().join("使用库.sqlite3");
    let mut old = fixture(&source, 123);
    old.refresh_rollups().unwrap();
    old.connection.execute_batch("DROP TABLE report_overview; UPDATE report_policy SET policy='4:old'; PRAGMA user_version=15").unwrap();
    drop(old);
    let bytes = fs::read(&source).unwrap();
    stage_restore(&live, &source).unwrap();
    apply_pending(&live).unwrap();
    assert_eq!(bytes, fs::read(&source).unwrap());
    for path in [&source, &live] {
        check(path, 123);
        let mut writer = Store::open(path).unwrap();
        assert_eq!(writer.refresh_rollups().unwrap(), 1);
        assert_eq!(
            writer
                .connection
                .query_row("SELECT sum(records) FROM report_overview", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(writer.refresh_rollups().unwrap(), 0);
        check(path, 123);
    }
}
