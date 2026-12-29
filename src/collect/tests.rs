use std::io::Write;

use super::*;
use crate::domain::Query;

mod claude_pending;
mod codex_inference;
mod codex_revisions;
mod session_names;

fn claude(id: &str, input: u64) -> String {
    format!(
        r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"id":"{id}","model":"claude-test","usage":{{"input_tokens":{input},"output_tokens":7,"cache_read_input_tokens":10,"cache_creation_input_tokens":0}}}}}}"#
    )
}

fn codex(at: u64, input: u64) -> String {
    format!(
        r#"{{"type":"token_usage_record","timestamp":"2026-12-02T03:00:{at:02}Z","payload":{{"model":"gpt-5.4","usage":{{"input_tokens":{input},"output_tokens":7}}}}}}"#
    )
}

fn codex_input(at: u64, input: u64) -> String {
    codex(at, input).replace(r#""output_tokens":7"#, r#""output_tokens":0"#)
}

fn archive(data: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn opencode_prefetch_rejects_stale_results_and_never_commits_a_partial_batch() {
    use crate::domain::Source;
    use rusqlite::{Connection, params};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("并发 上游.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
      CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
    let body = |input| {
        serde_json::json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":input,"output":1}}).to_string()
    };
    db.execute(
        "INSERT INTO message VALUES('first','s',1000,2000,?1)",
        [body(10)],
    )
    .unwrap();
    let mut paths = absent_sources(dir.path());
    paths.opencode = path.display().to_string();
    let usage = dir.path().join("用量.db");
    let mut store = Store::open(&usage).unwrap();
    let mut cache = SyncCache::default();
    let scan = |store: &mut Store, cache: &mut SyncCache| {
        let stats = synchronize_cached(store, &paths, false, cache, |_, _| {}).unwrap();
        assert_eq!((stats[2].skipped, stats[2].io_errors), (0, 0));
        stats[2].changes
    };
    assert_eq!(scan(&mut store, &mut cache), 1);
    let read = |store: &Store, cache: &mut SyncCache, full| {
        std::thread::scope(|scope| {
            native::opencode::prefetch(scope, &paths.opencode, store, &mut cache.opencode, full)
                .unwrap()
                .unwrap()
                .join()
                .unwrap()
        })
    };
    let key = file_key(Source::OpenCode, &path);
    let initial = store.cursor(&key).unwrap();
    db.execute("UPDATE message SET data=?1", [body(15)])
        .unwrap();
    let prepared = read(&store, &mut cache, false).unwrap();
    db.execute("UPDATE message SET data=?1", [body(23)])
        .unwrap();
    assert!(
        !prepared
            .apply(
                &paths.opencode,
                &mut store,
                &mut SourceStats::default(),
                &mut cache.opencode
            )
            .unwrap()
    );
    assert_eq!(store.cursor(&key).unwrap(), initial);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(11)
    );
    assert_eq!(scan(&mut store, &mut cache), 1);
    let prior = store.cursor(&key).unwrap();
    db.execute(
        "WITH RECURSIVE n(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
        INSERT INTO message SELECT printf('new%04d',i),'s',1000,2000,?2 FROM n",
        params![(BATCH_EVENTS + 1) as i64, body(3)],
    )
    .unwrap();
    assert!(read(&store, &mut cache, false).is_none());
    // Full checks can stage multiple chunks, but a failure on the last
    // cursor must leave the first chunk and the old receipt untouched.
    let staged = read(&store, &mut cache, true).unwrap();
    let inspect = Connection::open(&usage).unwrap();
    inspect
        .execute_batch(
            "CREATE TRIGGER fail_full BEFORE UPDATE ON sync_cursors
        BEGIN SELECT RAISE(ABORT,'synthetic interruption'); END;",
        )
        .unwrap();
    assert!(
        staged
            .apply(
                &paths.opencode,
                &mut store,
                &mut SourceStats::default(),
                &mut cache.opencode
            )
            .is_err()
    );
    inspect.execute_batch("DROP TRIGGER fail_full").unwrap();
    assert_eq!(store.cursor(&key).unwrap(), prior);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(24)
    );
    let checked = synchronize_cached(&mut store, &paths, true, &mut cache, |_, _| {}).unwrap();
    assert_eq!(checked[2].changes, BATCH_EVENTS + 1);
    assert_eq!(scan(&mut store, &mut cache), 0);
    let report = store.report(&Query::default()).unwrap();
    assert_eq!(
        report.totals.total,
        Some(24 + 4 * (BATCH_EVENTS + 1) as u64)
    );
    let mut clean = Store::open(Path::new(":memory:")).unwrap();
    synchronize_with_verification(&mut clean, &paths, true, |_, _| {}).unwrap();
    assert_eq!(report, clean.report(&Query::default()).unwrap());

    // Taking one replica offline must not hide an unresolved disagreement
    // during an unchanged incremental read or the staged full pass.
    let replica = dir.path().join("副本.db");
    let other = Connection::open(&replica).unwrap();
    other.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);").unwrap();
    other
        .execute(
            "INSERT INTO message VALUES('first','s',1000,2000,?1)",
            [body(5)],
        )
        .unwrap();
    let side = SourcePaths {
        opencode: replica.display().to_string(),
        ..absent_sources(dir.path())
    };
    let conflict = synchronize_cached(&mut store, &side, false, &mut cache, |_, _| {}).unwrap();
    assert_eq!(conflict[2].conflicts, 1);
    for full in [false, true] {
        let recheck = synchronize_cached(&mut store, &paths, full, &mut cache, |_, _| {}).unwrap();
        assert_eq!(recheck[2].conflicts, 1);
        assert_eq!(store.report(&Query::default()).unwrap(), report);
    }
}

#[test]
fn codex_verification_discards_outdated_prefetch_and_rolls_back_renewals() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("核验.db");
    let mut store = Store::open(&db).unwrap();
    let paths = SourcePaths {
        codex: dir.path().display().to_string(),
        ..absent_sources(dir.path())
    };
    let file = |name: &str, kind| RolloutPath::new(Source::Codex, dir.path().join(name), kind);
    let plain = file("活动 记录.jsonl", RolloutKind::Plain);
    let packed = file("归档 记录.jsonl.zst", RolloutKind::Compressed);
    fs::write(&plain.path, format!("{}\n", codex_input(1, 10))).unwrap();
    fs::write(
        &packed.path,
        archive(format!("{}\n", codex_input(2, 20)).as_bytes()),
    )
    .unwrap();
    synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    let mut checks = verification::Group::prepare(&store, &[&plain, &packed]).unwrap();
    // Change both inputs after speculative reads have finished.
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&plain.path)
            .unwrap(),
        "{}",
        codex_input(3, 30)
    )
    .unwrap();
    fs::write(
        &packed.path,
        archive(format!("{}\n{}\n", codex_input(2, 20), codex_input(4, 40)).as_bytes()),
    )
    .unwrap();
    let catalog =
        RolloutCatalog::from([(plain.key.as_str(), &plain), (packed.key.as_str(), &packed)]);
    let mut stats = SourceStats {
        verify_contents: true,
        ..Default::default()
    };
    for source in [&plain, &packed] {
        visit_file(
            Source::Codex,
            source,
            &catalog,
            &mut store,
            &mut stats,
            &mut checks,
            &mut |_| {},
        )
        .unwrap();
    }
    checks.flush(&mut store).unwrap();
    assert_eq!((stats.io_errors, stats.changes), (0, 2));
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (4, Some(100)));
    let one = store.cursor(&plain.key).unwrap().unwrap();
    let two = store.cursor(&packed.key).unwrap().unwrap();
    let inspect = rusqlite::Connection::open(&db).unwrap();
    inspect
        .execute_batch(
            "CREATE TRIGGER fail_second BEFORE UPDATE ON sync_cursors
        WHEN NEW.state='synthetic-failure' BEGIN SELECT RAISE(ABORT,'stop'); END;",
        )
        .unwrap();
    checks
        .renew(&mut store, &plain.key, one.clone(), "synthetic".into())
        .unwrap();
    checks
        .renew(
            &mut store,
            &packed.key,
            two.clone(),
            "synthetic-failure".into(),
        )
        .unwrap();
    assert!(checks.flush(&mut store).is_err());
    assert_eq!(store.cursor(&plain.key).unwrap().unwrap(), one);
    assert_eq!(store.cursor(&packed.key).unwrap().unwrap(), two);
    inspect.execute_batch("DROP TRIGGER fail_second").unwrap();
    let verified = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    assert_eq!(verified[1].changes, 0);
    assert_eq!(store.report(&Query::default()).unwrap().totals, totals);
    let mut clean = Store::open(Path::new(":memory:")).unwrap();
    synchronize_with_verification(&mut clean, &paths, true, |_, _| {}).unwrap();
    assert_eq!(clean.report(&Query::default()).unwrap().totals, totals);
}

#[test]
fn codex_archive_keeps_plain_event_keys_across_moves_and_materialization() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("Codex 合成日志");
    let sessions = home.join("sessions").join("2026").join("12").join("02");
    let archives = home.join("archived_sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&archives).unwrap();
    let paths = SourcePaths {
        claude: temp.path().join("absent").display().to_string(),
        codex: home.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let plain = sessions.join("rollout-中文.jsonl");
    let compressed = archives.join("rollout-中文.jsonl.zst");
    let complete = format!("{}\n{{bad}}\n", codex(1, 10));
    fs::write(&plain, &complete).unwrap();
    fs::write(&compressed, archive(complete.as_bytes())).unwrap();
    fs::write(archives.join("history.jsonl.zst"), archive(b"{bad}\n")).unwrap();

    let first = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(first[1].changes, 1);
    assert_eq!(first[1].files, 2);
    assert_eq!(first[1].compressed_files, 1);
    fs::remove_file(&plain).unwrap();
    let moved_dir = archives.join("移动 后");
    fs::create_dir(&moved_dir).unwrap();
    let moved_archive = moved_dir.join("rollout-中文.jsonl.zst");
    fs::rename(&compressed, &moved_archive).unwrap();

    let moved = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(moved[1].changes, 0);
    assert_eq!(moved[1].compressed_files, 1);
    assert_eq!(moved[1].skipped, 1);
    let unchanged = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(unchanged[1].changes, 0);
    assert_eq!(unchanged[1].skipped, 0);
    assert_eq!(unchanged[1].io_errors, 0);

    let updated = format!("{complete}{}\n", codex(2, 20));
    fs::remove_file(&moved_archive).unwrap();
    fs::write(&plain, updated).unwrap();
    let materialized = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(materialized[1].changes, 1);
    let total = store.report(&Query::default()).unwrap().totals;
    assert_eq!(total.records, 2);
    assert_eq!(total.total, Some(44));
}

#[test]
fn codex_reads_archives_written_by_the_full_zstd_encoder() {
    // Four synthetic frames made by unmodified Zstd 1.6 at levels 1, 3, 15
    // and 19. Generating these with the cache encoder would only exercise fast.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout 多帧.jsonl.zst");
    fs::write(
        &path,
        include_bytes!("../../tests/fixtures/codex-multiframe.jsonl.zst"),
    )
    .unwrap();
    let mut paths = absent_sources(temp.path());
    paths.codex = path.display().to_string();
    let mut store = Store::open(&temp.path().join("usage.db")).unwrap();
    for expected in [1024, 0] {
        let stats = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
        let codex = &stats[1];
        assert_eq!(
            (codex.changes, codex.skipped, codex.io_errors),
            (expected, 0, 0)
        );
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (1024, Some(1024 * 220)));
    }
}

#[test]
fn codex_archive_retries_truncated_frames_without_committing_their_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout 合成.jsonl.zst");
    let paths = SourcePaths {
        claude: temp.path().join("absent").display().to_string(),
        codex: path.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let complete = format!("{}\n", codex(1, 10)).repeat(BATCH_EVENTS + 1);
    // The final checksum is missing, after enough newline-terminated events
    // to otherwise commit a batch. A separate valid frame precedes this one.
    let mut contents = archive(complete.as_bytes());
    contents.extend(archive(b"{bad}\n"));
    fs::write(&path, &contents[..contents.len() - 1]).unwrap();
    for _ in 0..2 {
        let invalid = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(invalid[1].compressed_files, 1);
        assert_eq!(invalid[1].io_errors, 1);
        assert_eq!(invalid[1].changes, 0);
        assert!(
            store
                .cursor(&file_key(Source::Codex, &path))
                .unwrap()
                .is_none()
        );
        assert_eq!(store.report(&Query::default()).unwrap().totals.records, 0);
    }

    fs::write(&path, contents).unwrap();
    let recovered = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(recovered[1].changes, BATCH_EVENTS + 1);
    assert_eq!(recovered[1].skipped, 1);
    assert_eq!(recovered[1].io_errors, 0);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(17 * (BATCH_EVENTS as u64 + 1))
    );
    let rescanned = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(rescanned[1].changes, 0);
    assert_eq!(rescanned[1].skipped, 0);
}

#[test]
fn claude_merges_interleaved_fragments_across_sync_and_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("Claude 合成.jsonl");
    let database = temp.path().join("litetoken.sqlite3");
    let first = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","model":"claude-sonnet-4-6","usage":{"input_tokens":12,"cache_read_input_tokens":30,"output_tokens":1}}}"#;
    let other = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:01Z","message":{"id":"B","model":"claude-sonnet-4-6","usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}}"#;
    let last = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"cache_creation_input_tokens":8,"output_tokens":5}}}"#;
    fs::write(&log, format!("{first}\n{other}\n")).unwrap();
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    {
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(2)
        );
    }
    {
        let mut append = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(append, "{last}").unwrap();
    }
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!(totals.records, 2);
    assert_eq!(totals.total, Some(57));
    assert!(!totals.incomplete);
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[0].changes,
        0
    );
}

#[test]
fn claude_zero_only_fragments_complete_counts_without_empty_events() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("usage.jsonl");
    let partial = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","usage":{"input_tokens":12,"cache_read_input_tokens":30,"output_tokens":1}}}"#;
    let other_zero = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:01Z","message":{"id":"B","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#;
    let completes_a = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"cache_creation_input_tokens":0}}}"#;
    fs::write(&log, format!("{partial}\n{other_zero}\n{completes_a}\n")).unwrap();
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (1, Some(43)));
    assert!(!totals.incomplete);
}

#[test]
fn claude_zero_fragment_keeps_its_model_across_interleaving_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("usage.jsonl");
    let database = temp.path().join("litetoken.sqlite3");
    let first = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"A","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#;
    let last = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:02Z","message":{"id":"A","usage":{"output_tokens":5}}}"#;
    fs::write(&log, format!("{first}\n{}\n", claude("B", 1))).unwrap();
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    {
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(store.report(&Query::default()).unwrap().totals.records, 1);
    }
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{last}"
    )
    .unwrap();
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store
        .report(&Query {
            model: Some("claude-sonnet-4-6".into()),
            ..Query::default()
        })
        .unwrap()
        .totals;
    assert_eq!((totals.records, totals.total), (1, Some(5)));
    assert_eq!(totals.estimated_usd, Some(75_000_000));
}

#[test]
fn claude_same_named_anonymous_logs_keep_separate_records() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("litetoken.sqlite3");
    let mut store = Store::open(&database).unwrap();
    for (folder, input) in [("甲", 10), ("乙", 20)] {
        let path = temp.path().join(folder).join("usage.jsonl");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let line = format!(
            r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"usage":{{"input_tokens":{input},"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
        );
        fs::write(&path, format!("{line}\n")).unwrap();
    }
    let paths = SourcePaths {
        claude: temp.path().display().to_string(),
        ..absent_sources(temp.path())
    };
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[0].changes,
        0
    );
}

#[test]
fn codex_fork_origins_are_stable_across_orders_and_missing_response_ids() {
    use serde_json::json;

    let orders = [
        ["A", "B", "C", "D"],
        ["A", "C", "B", "D"],
        ["B", "A", "C", "D"],
        ["B", "C", "A", "D"],
        ["C", "A", "B", "D"],
        ["C", "B", "A", "D"],
    ];
    for (order, mask) in orders
        .into_iter()
        .flat_map(|order| (0..8).map(move |mask| (order, mask)))
    {
        let with_id = [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, true];
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("litetoken.sqlite3");
        for thread in order {
            let index = (thread.as_bytes()[0] - b'A') as usize;
            let mut meta = json!({"type":"session_meta","payload":{"id":thread}});
            if let Some((parent, cutoff)) = match thread {
                "B" => Some(("A", 5)),
                "C" => Some(("B", 8)),
                _ => None,
            } {
                meta["payload"]["history_base"] = json!({
                    "thread_id":parent,"end_ordinal_exclusive":cutoff
                });
                if with_id[index] || thread == "C" {
                    meta["payload"]["forked_from_id"] = json!(parent);
                    meta["payload"]["forked_from_ordinal_exclusive"] = json!(cutoff);
                }
            }
            let usage = |ordinal, input, id| {
                let mut row = json!({
                    "type":"token_usage_record","ordinal":ordinal,
                    "timestamp":"2026-12-02T03:00:01Z",
                    "payload":{"model":"gpt-5.4","usage":{"input_tokens":input,"output_tokens":0}}
                });
                if with_id[index] {
                    row["payload"]["response_id"] = json!(id);
                }
                row
            };
            let log = temp.path().join(format!("{thread}.jsonl"));
            let mut contents = format!("{meta}\n{}\n", usage(4, 10, "shared"));
            if thread == "B" || thread == "C" {
                contents.push_str(&format!("{}\n", usage(7, 15, "second")));
            }
            fs::write(&log, contents).unwrap();
            let paths = SourcePaths {
                codex: log.display().to_string(),
                ..absent_sources(temp.path())
            };
            synchronize(&mut Store::open(&database).unwrap(), &paths, |_, _| {}).unwrap();
        }
        let mut store = Store::open(&database).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (3, Some(35)),
            "{order:?} {with_id:?}"
        );
        let paths = SourcePaths {
            codex: temp.path().display().to_string(),
            ..absent_sources(temp.path())
        };
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn codex_inherited_response_is_counted_once_without_the_parent_file() {
    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("child.jsonl");
    let response = r#"{"type":"token_usage_record","ordinal":4,"timestamp":"2026-12-02T03:00:00Z","payload":{"model":"gpt-5.4","response_id":"same","usage":{"input_tokens":7,"output_tokens":3,"cached_input_tokens":0}}}"#;
    let metadata = r#"{"type":"session_meta","ordinal":5,"payload":{"id":"child","forked_from_id":"parent","forked_from_ordinal_exclusive":5,"history_base":{"thread_id":"parent","end_ordinal_exclusive":5}}}"#;
    fs::write(&child, format!("{metadata}\n{response}\n")).unwrap();
    let paths = SourcePaths {
        codex: child.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (1, Some(10)));

    let mut fresh = Store::open(&temp.path().join("child-only.sqlite3")).unwrap();
    synchronize(&mut fresh, &paths, |_, _| {}).unwrap();
    assert_eq!(
        fresh.report(&Query::default()).unwrap().totals.total,
        Some(10)
    );
}

#[test]
fn codex_archive_and_appended_plain_copy_count_the_prefix_once_in_every_order() {
    for first_source in ["archive", "plain", "both"] {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("litetoken.sqlite3");
        let compressed = temp.path().join("archived/usage.jsonl.zst");
        let plain = temp.path().join("sessions/usage.jsonl");
        fs::create_dir(compressed.parent().unwrap()).unwrap();
        fs::create_dir(plain.parent().unwrap()).unwrap();
        let first = format!("{}\n", codex_input(1, 10));
        fs::write(&compressed, archive(first.as_bytes())).unwrap();
        fs::write(&plain, format!("{first}{}\n", codex_input(2, 20))).unwrap();
        let mut store = Store::open(&database).unwrap();
        let mut paths = absent_sources(temp.path());
        if let Some(first) = match first_source {
            "archive" => Some(&compressed),
            "plain" => Some(&plain),
            _ => None,
        } {
            paths.codex = first.display().to_string();
            synchronize(&mut store, &paths, |_, _| {}).unwrap();
        }
        paths.codex = temp.path().display().to_string();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        drop(store);
        let mut store = Store::open(&database).unwrap();
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (2, Some(30)),
            "{first_source}"
        );
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn codex_repairs_an_already_counted_archive_when_its_plain_prefix_is_proven() {
    use rusqlite::Connection;

    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("litetoken.sqlite3");
    let compressed = temp.path().join("usage.jsonl.zst");
    let plain = temp.path().join("usage.jsonl");
    let first = format!("{}\n", codex_input(1, 10));
    fs::write(&compressed, archive(first.as_bytes())).unwrap();
    fs::write(&plain, format!("{first}{}\n", codex_input(2, 20))).unwrap();
    let mut paths = SourcePaths {
        codex: plain.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();

    let fixture = Connection::open(&database).unwrap();
    let name = format!(
        "{:016x}",
        hash_bytes(rollout_name(&plain, RolloutKind::Plain).as_encoded_bytes())
    );
    fixture
        .execute(
            "UPDATE rollout_files SET name_key = 'hidden-from-the-old-importer'",
            [],
        )
        .unwrap();
    paths.codex = compressed.display().to_string();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    fixture
        .execute("UPDATE rollout_files SET name_key = ?1", [&name])
        .unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(40)));
    drop(fixture);
    drop(store);

    paths.codex = temp.path().display().to_string();
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
        0
    );
}

#[test]
fn codex_physical_move_and_replaced_filename_keep_their_own_usage() {
    let temp = tempfile::tempdir().unwrap();
    let original = temp.path().join("usage.jsonl");
    let moved = temp.path().join("移动 后/renamed.jsonl");
    let archived = temp.path().join("usage.jsonl.zst");
    let first = format!("{}\n", codex_input(1, 10));
    fs::write(&original, &first).unwrap();
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let paths = SourcePaths {
        codex: temp.path().display().to_string(),
        ..absent_sources(temp.path())
    };
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    fs::write(&archived, archive(first.as_bytes())).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    fs::create_dir(moved.parent().unwrap()).unwrap();
    fs::rename(&original, &moved).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(10)
    );
    fs::write(&original, format!("{}\n", codex_input(2, 20))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    fs::write(&original, format!("{}\n", codex_input(3, 30))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(60)));
}

#[test]
fn codex_rename_and_replace_together_keep_the_same_total_in_both_orders() {
    for moved_first in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("litetoken.sqlite3");
        let active = temp.path().join("usage.jsonl");
        let moved = temp.path().join("轮换 后.jsonl");
        fs::write(&active, format!("{}\n", codex_input(1, 10))).unwrap();
        let mut store = Store::open(&database).unwrap();
        let paths = SourcePaths {
            codex: temp.path().display().to_string(),
            ..absent_sources(temp.path())
        };
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        fs::rename(&active, &moved).unwrap();
        fs::write(&active, format!("{}\n", codex_input(2, 20))).unwrap();
        let order = if moved_first {
            [&moved, &active]
        } else {
            [&active, &moved]
        };
        for path in order {
            let file = RolloutPath::new(Source::Codex, path.clone(), RolloutKind::Plain);
            visit_file(
                Source::Codex,
                &file,
                &RolloutCatalog::new(),
                &mut store,
                &mut SourceStats::default(),
                &mut verification::Group::default(),
                &mut |_| {},
            )
            .unwrap();
        }
        drop(store);
        let mut store = Store::open(&database).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (2, Some(30)),
            "{moved_first:?}"
        );
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn codex_only_reuses_one_plain_identity_per_verified_archive() {
    let temp = tempfile::tempdir().unwrap();
    let archive_path = temp.path().join("usage.jsonl.zst");
    let contents = format!("{}\n", codex(1, 10));
    fs::write(&archive_path, archive(contents.as_bytes())).unwrap();
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let paths = SourcePaths {
        codex: temp.path().display().to_string(),
        ..absent_sources(temp.path())
    };
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    for dir in ["first", "second"] {
        let dir = temp.path().join(dir);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("usage.jsonl"), &contents).unwrap();
    }
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(34)));
}

#[test]
fn codex_verifies_sibling_copies_without_hiding_other_same_named_archives() {
    let temp = tempfile::tempdir().unwrap();
    for dir in ["first", "second", "third"] {
        fs::create_dir(temp.path().join(dir)).unwrap();
    }
    let shared = format!("{}\n", codex(1, 10));
    let other = format!("{}\n", codex(2, 20));
    for dir in ["first", "second"] {
        fs::write(temp.path().join(dir).join("usage.jsonl"), &shared).unwrap();
    }
    fs::write(
        temp.path().join("first/usage.jsonl.zst"),
        archive(shared.as_bytes()),
    )
    .unwrap();
    fs::write(
        temp.path().join("third/usage.jsonl.zst"),
        archive(other.as_bytes()),
    )
    .unwrap();
    let paths = SourcePaths {
        codex: temp.path().display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(61)));
}

#[test]
fn incremental_sync_retries_tail_and_handles_truncation_in_unicode_path() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("合成 会话");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("会话 一.jsonl");
    let codex = temp.path().join("absent");
    let paths = SourcePaths {
        claude: dir.display().to_string(),
        codex: codex.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let first = claude("one", 11);
    let second = claude("two", 20);
    let split = second.len() / 2;
    fs::write(&path, format!("{first}\n{{broken}}\n{}", &second[..split])).unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[0].changes, 1);
    assert_eq!(stats[0].skipped, 1);
    assert!(!stats[1].found);
    let retry = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(retry[0].changes, 0);
    assert_eq!(retry[0].skipped, 0);

    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(writer, "{}", &second[split..]).unwrap();
    drop(writer);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(65)
    );

    fs::write(&path, format!("{first}\n{}\n", claude("three", 30))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let total = store.report(&Query::default()).unwrap().totals;
    assert_eq!(total.records, 3);
    assert_eq!(total.total, Some(112));
}

fn absent_sources(root: &Path) -> SourcePaths {
    let absent = root.join("absent").display().to_string();
    SourcePaths {
        claude: absent.clone(),
        codex: absent.clone(),
        opencode: absent.clone(),
        gemini: absent.clone(),
        antigravity: absent,
    }
}

#[test]
fn a_long_line_is_skipped_once_with_a_bounded_buffer() {
    let mut bytes = vec![b'x'; MAX_LINE + 10];
    bytes.extend_from_slice(b"\nnext\npartial");
    let mut input = BufReader::with_capacity(1024, bytes.as_slice());
    let mut line = Vec::new();
    let first = read_line(&mut input, &mut line, bytes.len() as u64)
        .unwrap()
        .unwrap();
    assert_eq!(first, (MAX_LINE as u64 + 11, true));
    assert!(line.len() <= MAX_LINE);
    let remaining = bytes.len() as u64 - first.0;
    assert_eq!(
        read_line(&mut input, &mut line, remaining).unwrap(),
        Some((5, false))
    );
    assert_eq!(line, b"next\n");
    assert_eq!(
        read_line(&mut input, &mut line, remaining - 5).unwrap(),
        None
    );
}

fn replace_claude_log(path: &Path, body: &str, revision: u64) {
    fs::write(path, body).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_760_000_000 + revision))
        .unwrap();
}

#[test]
fn claude_middle_corrections_match_a_fresh_import_and_resume_after_append() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("合成 追加.jsonl");
    let database = temp.path().join("existing.sqlite3");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let line = |id: &str, input: u64| {
        serde_json::json!({"type":"assistant","timestamp":"2026-12-01T11:12:13Z",
            "message":{"id":id,"model":"claude-sonnet-4-6","usage":{"input_tokens":input,
            "output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}})
        .to_string()
    };
    let pad = serde_json::json!({"type":"user","text":"x".repeat(1300)});
    let after = line("b", 5);
    for (version, input, suffix, total, count) in [
        (1, 10, "", 20, 1),
        (2, 99, "", 109, 1),
        (3, 11, "", 21, 1),
        (4, 23, &after[..20], 33, 1),
        (5, 23, after.as_str(), 48, 2),
    ] {
        let mut body = format!("{pad}\n{}\n{pad}\n{suffix}", line("a", input));
        if count == 2 {
            body.push('\n');
        }
        // Equal lengths and mtime, and the edits are beyond both edge guards.
        replace_claude_log(&log, &body, 1);
        for db in [&database, &temp.path().join(format!("fresh-{version}"))] {
            let mut store = Store::open(db).unwrap();
            let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(
                (stats[0].io_errors, stats[0].skipped, stats[0].conflicts),
                (0, 0, 0)
            );
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!((totals.records, totals.total), (count, Some(total)));
            let repeated = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(repeated[0].changes, 0);
        }
    }
}

#[test]
fn claude_replay_merges_across_batches_before_revising_one_copy() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("原始 记录.jsonl");
    let copy = temp.path().join("副本.jsonl");
    let db = temp.path().join("litetoken.sqlite3");
    let paths = SourcePaths {
        claude: temp.path().display().to_string(),
        ..absent_sources(temp.path())
    };
    let body = |input| {
        format!(
            "{}\n{}{}\n",
            claude("shared", input),
            format!("{}\n", claude("other", 1)).repeat(BATCH_EVENTS),
            claude("shared", 22)
        )
    };
    let scan = |expected: u64| {
        let mut store = Store::open(&db).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!((stats[0].io_errors, stats[0].skipped), (0, 0));
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (2, Some(expected + 17 + 18))
        );
    };
    replace_claude_log(&log, &body(90), 1);
    replace_claude_log(&copy, &body(40), 2);
    scan(90);
    replace_claude_log(&log, &body(10), 3);
    scan(40);
    let moved = temp.path().join("移动 副本.jsonl");
    fs::rename(&copy, &moved).unwrap();
    replace_claude_log(&moved, &body(11), 4);
    scan(22);
    // A truncated replay with fewer fragments cannot withdraw previous evidence.
    replace_claude_log(&moved, &format!("{}\n", claude("shared", 7)), 5);
    scan(22);
    let connection = rusqlite::Connection::open(&db).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM claude_observations", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        4
    );
}

#[test]
fn claude_replay_rolls_back_observations_usage_and_cursor_together() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("活跃 会话.jsonl");
    let db = temp.path().join("litetoken.sqlite3");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&db).unwrap();
    replace_claude_log(&log, &format!("{}\n", claude("shared", 90)), 1);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let key = file_key(Source::Claude, &log);
    let original = store.cursor(&key).unwrap();
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_checkpoint BEFORE UPDATE ON sync_cursors
         BEGIN SELECT RAISE(ABORT,'synthetic checkpoint failure'); END;",
        )
        .unwrap();
    replace_claude_log(&log, &format!("{}\n", claude("shared", 10)), 2);
    assert!(synchronize(&mut store, &paths, |_, _| {}).is_err());
    assert_eq!(store.cursor(&key).unwrap(), original);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(107)
    );
    let raw = connection
        .query_row("SELECT input_tokens FROM claude_observations", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(raw, i64::MIN + 90);
    connection
        .execute_batch("DROP TRIGGER reject_checkpoint")
        .unwrap();
    drop(store);
    let mut reopened = Store::open(&db).unwrap();
    synchronize(&mut reopened, &paths, |_, _| {}).unwrap();
    assert_eq!(
        reopened.report(&Query::default()).unwrap().totals.total,
        Some(27)
    );
}

#[test]
fn claude_inflight_replay_rejects_a_changed_prefix_but_allows_a_later_append() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("写入中 会话.jsonl");
    let db = temp.path().join("litetoken.sqlite3");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&db).unwrap();
    let body = |input| format!("{}\n", claude("a", input));
    replace_claude_log(&log, &body(50), 1);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let file = RolloutPath::new(Source::Claude, log.clone(), RolloutKind::Plain);
    let original = store.cursor(&file.key).unwrap();
    replace_claude_log(&log, &body(21), 2);
    let scan = |store: &mut Store, write: &dyn Fn()| {
        scan_file(
            Source::Claude,
            &file,
            &RolloutCatalog::new(),
            store,
            &mut SourceStats::default(),
            &mut verification::Group::default(),
            &mut |_| write(),
        )
    };
    let result = scan(&mut store, &|| replace_claude_log(&log, &body(11), 2));
    assert!(matches!(result, Err(ScanError::File)));
    assert_eq!(store.cursor(&file.key).unwrap(), original);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(67)
    );
    let result = scan(&mut store, &|| {
        writeln!(
            fs::OpenOptions::new().append(true).open(&log).unwrap(),
            "{}",
            claude("b", 1)
        )
        .unwrap();
    });
    assert!(result.is_ok());
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(28)
    );
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(46)));
}

#[test]
fn claude_a_partial_zero_fragment_does_not_withdraw_a_published_message() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("残缺 会话.jsonl");
    let paths = SourcePaths {
        claude: log.display().to_string(),
        ..absent_sources(temp.path())
    };
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let row = |input| {
        claude("a", input)
            .replace(r#""output_tokens":7"#, r#""output_tokens":0"#)
            .replace(
                r#""cache_read_input_tokens":10"#,
                r#""cache_read_input_tokens":0"#,
            )
    };
    replace_claude_log(&log, &format!("{}\n", row(50)), 1);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let partial = r#"{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{"id":"a","usage":{"input_tokens":0}}}"#;
    replace_claude_log(&log, &format!("{partial}\n{{\"type\":"), 2);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(50)
    );
    replace_claude_log(&log, &format!("{}\n", row(0)), 3);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(store.report(&Query::default()).unwrap().totals.records, 0);

    // A placeholder can also be followed by the corrected value on a new
    // line, with the same fragment count as the old file at the first cut.
    replace_claude_log(&log, &format!("{}\n", row(50)), 4);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    replace_claude_log(&log, &format!("{partial}\n"), 5);
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{}",
        row(11)
    )
    .unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(11)
    );
}

#[test]
fn claude_truncated_replay_resumes_without_counting_retained_fragments_again() {
    for cut in ["newline", "half", "absent"] {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("分段 重写.jsonl");
        let db = temp.path().join("litetoken.sqlite3");
        let paths = SourcePaths {
            claude: log.display().to_string(),
            ..absent_sources(temp.path())
        };
        let first = |input| format!("{}\n", claude("shared", input));
        let second = first(10);
        let head = "{broken}\n";
        let scan = |input: u64, skipped: u64| {
            let mut store = Store::open(&db).unwrap();
            let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(
                (stats[0].skipped, stats[0].io_errors),
                (skipped, 0),
                "{cut}"
            );
            let totals = store.report(&Query::default()).unwrap().totals;
            assert_eq!(
                (totals.records, totals.total),
                (1, Some(input + 17)),
                "{cut}"
            );
            let count = rusqlite::Connection::open(&db)
                .unwrap()
                .query_row(
                    "SELECT fragments FROM claude_observations WHERE event_key='message:shared'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap();
            assert_eq!(count, 2, "{cut}");
        };
        replace_claude_log(&log, &format!("{head}{}{second}", first(99)), 1);
        scan(99, 1);
        let revised = format!("{head}{}{second}", first(11));
        let split = match cut {
            "newline" => revised.len() - second.len(),
            "half" => revised.len() - second.len() / 2,
            _ => head.len(),
        };
        replace_claude_log(&log, &revised[..split], 2);
        scan(99, 1);
        scan(99, 0);
        let mut append = fs::OpenOptions::new().append(true).open(&log).unwrap();
        append.write_all(&revised.as_bytes()[split..]).unwrap();
        drop(append);
        // The broken header was already diagnosed during the replay.
        scan(11, 0);
        scan(11, 0);
        writeln!(
            fs::OpenOptions::new().append(true).open(&log).unwrap(),
            "{{broken}}"
        )
        .unwrap();
        scan(11, 1);
        replace_claude_log(&log, &format!("{head}{}{second}", first(10)), 4);
        scan(10, 1);
    }
}
