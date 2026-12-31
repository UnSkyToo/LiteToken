//! The persisted receipt and the worker's in-memory history proof have
//! different scopes. Exercise them through successive real scanner passes.
use super::*;

fn unrelated(f: &Fixture) {
    let row = json!({"type":"token_usage_record","timestamp":AT,
        "payload":{"thread_id":T,"response_id":"unrelated","model":"gpt-5.4",
        "usage":{"input_tokens":9,"output_tokens":1}}});
    fs::write(f.logs.join("另一会话.jsonl"), lines(&[row])).unwrap();
}

fn warm(f: &mut Fixture) -> SyncCache {
    let mut cache = SyncCache::default();
    for _ in 0..3 {
        cached(f, &mut cache);
        f.store.release_cache();
    }
    if fs::read_dir(&f.logs)
        .unwrap()
        .all(|file| stable(&file.unwrap().path()))
    {
        assert!(cache.lineage.receipt.is_some());
        assert!(cache.lineage.hits > 0);
    }
    cache
}

fn overlay(db: &Connection) -> i64 {
    db.query_row("SELECT count(*) FROM codex_recovery", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_receipt_cannot_revalidate_a_changed_raw_response() {
    for restart in [false, true] {
        let (mut f, history) = setup();
        let mut context = ctx("turn", A, 3);
        context["payload"].as_object_mut().unwrap().remove("model");
        let mut row = json!({"type":"token_usage_record","ordinal":4,"timestamp":"2026-12-02T03:00:05Z",
            "payload":{"response_id":"r","thread_id":S,"turn_id":"turn",
            "usage":{"input_tokens":5,"output_tokens":1,"cached_input_tokens":0}}});
        let (root, head, _) = chain(&f, &history, context, row.clone());
        let peer = f
            .logs
            .join(format!("rollout-2026-12-02T03-00-00-{T}.jsonl"));
        row["ordinal"] = json!(7);
        row["payload"]["model"] = json!("gpt-5.4");
        fs::write(&peer, lines(&[row.clone()])).unwrap();
        let mut cache = warm(&mut f);
        let db = Connection::open(f.db()).unwrap();
        let raw = || {
            db.query_row(
                "SELECT model FROM codex_response_observations WHERE ordinal=4",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
        };
        let first = f.load(directories());
        assert_eq!(
            (first.identified.total, raw(), overlay(&db)),
            (Some(6), None, 1)
        );
        let version = f.store.recovery_version().unwrap();
        row["ordinal"] = json!(4);
        writeln!(
            fs::OpenOptions::new().append(true).open(&peer).unwrap(),
            "{row}"
        )
        .unwrap();
        cached(&mut f, &mut cache);
        assert_eq!(raw().as_deref(), Some("gpt-5.4"));
        let supported = stable(&root) && stable(&head);
        if supported {
            // The baseline still accepts its persisted receipt this round.
            assert_eq!(f.store.recovery_version().unwrap(), version);
            assert_eq!(overlay(&db), 1);
        }
        assert_eq!(f.load(directories()).matched, first.matched);
        if restart {
            let saved = cache.lineage.receipt.take();
            cache = SyncCache::default();
            cache.lineage.receipt = saved;
            f.store = Store::open(&f.db()).unwrap();
            cached(&mut f, &mut cache);
        }
        unrelated(&f);
        for _ in 0..2 {
            cached(&mut f, &mut cache);
            let after = f.load(directories());
            assert_eq!(
                (after.matched.total, after.identified.records, overlay(&db)),
                (Some(16), 0, 0),
                "restart={restart}"
            );
        }
        assert_eq!(cache.lineage.resolved_hits, 0);
        assert!(f.store.recovery_version().unwrap().1 > version.1);
    }
}

#[test]
fn retired_overlay_is_restored_on_the_next_generation() {
    let (mut f, history) = setup();
    let (root, head, _) = chain(&f, &history, ctx("turn", A, 3), snapshot(4));
    let mut cache = warm(&mut f);
    let db = Connection::open(f.db()).unwrap();
    let before = f.store.recovery_version().unwrap();
    assert_eq!(overlay(&db), 1);
    assert_eq!(
        db.execute(
            "UPDATE usage_events SET total_tokens=total_tokens WHERE source='codex'",
            []
        )
        .unwrap(),
        1
    );
    assert_eq!(overlay(&db), 0);
    assert_eq!(f.store.recovery_version().unwrap(), before);
    cached(&mut f, &mut cache);
    if stable(&root) && stable(&head) {
        assert_eq!(overlay(&db), 0);
    }
    unrelated(&f);
    cached(&mut f, &mut cache);
    let report = f.load(directories());
    assert_eq!(
        (report.matched.total, report.identified.total, overlay(&db)),
        (Some(15), Some(5), 1)
    );
    assert_eq!(cache.lineage.resolved_hits, 0);
}

#[test]
fn history_reuse_checks_dependencies_again_after_usage_commits() {
    for (action, full) in [
        ("move", false),
        ("rewrite", false),
        ("replace", false),
        ("archive", false),
        ("move", true),
    ] {
        let (mut f, history) = setup();
        let (mut root, _, _) = chain(&f, &history, ctx("turn", A, 3), snapshot(4));
        if action == "archive" {
            let zipped = root.with_extension("jsonl.zst");
            fs::write(&zipped, archive(&fs::read(&root).unwrap())).unwrap();
            fs::remove_file(&root).unwrap();
            root = zipped;
        }
        let mut cache = warm(&mut f);
        assert_eq!(f.load(directories()).identified.total, Some(5));
        unrelated(&f);
        let body = fs::read(&root).unwrap();
        let hidden = root.with_extension("offline");
        let mut changed = false;
        let stats = synchronize_cached(&mut f.store, &f.paths, full, &mut cache, |step, _| {
            if step != SyncStep::CodexLinks || changed {
                return;
            }
            changed = true;
            if action != "rewrite" {
                fs::rename(&root, &hidden).unwrap();
            }
            if matches!(action, "rewrite" | "replace") {
                fs::write(&root, lines(&[header(T, 0)])).unwrap();
            }
        })
        .unwrap();
        assert!(changed);
        let report = f.load(directories());
        assert_eq!(
            (report.matched.total, report.identified.records),
            (Some(15), 0),
            "{action} full={full}"
        );
        assert_eq!(
            (stats[1].changes, stats[1].io_errors, stats[1].conflicts),
            (1, 0, 0)
        );
        assert_eq!(cache.lineage.resolved_hits, 0);
        assert!(cache.lineage.receipt.is_none(), "{action} full={full}");
        fs::write(&root, body).unwrap();
        cached(&mut f, &mut cache);
        let restored = f.load(directories());
        assert_eq!(restored.matched, report.matched);
        assert_eq!(restored.identified.total, Some(5));
    }
}

#[test]
fn an_external_commit_can_retire_a_cursor_during_maintenance() {
    for (at, full) in [
        ("barrier", false),
        ("inference", false),
        ("inference", true),
        ("publication", true),
        ("reuse", false),
        ("two withdrawals", false),
    ] {
        let (mut f, history) = setup();
        let (root, head, _) = chain(&f, &history, ctx("turn", A, 3), snapshot(4));
        let mut cache = warm(&mut f);
        assert_eq!(f.load(directories()).identified.total, Some(5));
        // A fresh file forces an inference write. With no fresh file the
        // next writer after the barrier publishes the history overlay.
        let expected = if at == "publication" {
            5
        } else if matches!(at, "reuse" | "two withdrawals") {
            f.store
                .apply_batch("unrelated", &Cursor::default(), &[fake_usage(T, 7)])
                .unwrap();
            15
        } else {
            unrelated(&f);
            15
        };
        let key = file_key(Source::Codex, &root);
        let db = f.db();
        let head_key = file_key(Source::Codex, &head);
        let mut retire = Some(move || {
            withdraw(&db, key);
            if at == "two withdrawals" {
                crate::store::BEFORE_BATCH.set(Some(Box::new(move || withdraw(&db, head_key))));
            }
        });
        let stats = synchronize_cached(&mut f.store, &f.paths, full, &mut cache, |step, _| {
            if step == SyncStep::CodexLinks
                && let Some(action) = retire.take()
            {
                if at == "barrier" {
                    action();
                } else {
                    crate::store::BEFORE_BATCH.set(Some(Box::new(action)));
                }
            }
        })
        .unwrap();
        assert!(retire.is_none() && crate::store::BEFORE_BATCH.take().is_none());
        if at == "two withdrawals" {
            assert!(
                f.store
                    .read_cursor(&file_key(Source::Codex, &head))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            f.store
                .read_cursor(&file_key(Source::Codex, &root))
                .unwrap()
                .is_none()
        );
        let report = f.load(directories());
        assert_eq!(
            (report.matched.total, report.identified.records),
            (Some(expected), 0),
            "{at} full={full}"
        );
        assert_eq!(stats[1].io_errors, 0);
        assert!(cache.lineage.receipt.is_none());
        assert_eq!(cache.lineage.resolved_hits, 0);
        let again =
            synchronize_cached(&mut f.store, &f.paths, false, &mut cache, |_, _| {}).unwrap();
        let restored = f.load(directories());
        assert_eq!(again[1].changes, 0);
        assert_eq!(restored.matched, report.matched);
        assert_eq!(restored.identified.total, Some(5));
    }
}

#[test]
fn cancelled_reuse_does_not_publish_a_new_receipt() {
    use std::sync::{Arc, Mutex};
    for append in [false, true] {
        let (mut f, history) = setup();
        let (root, head, _) = chain(&f, &history, ctx("turn", A, 3), snapshot(4));
        if !stable(&root) || !stable(&head) {
            continue;
        }
        let mut cache = warm(&mut f);
        let prior = cache.lineage.receipt.clone();
        if append {
            let path = f.dir.path().join("claude.jsonl");
            fs::write(&path, format!("{}\n", claude("sample", 11))).unwrap();
            f.paths.claude = path.display().to_string();
        }
        let cancel = Arc::new(Mutex::new(false));
        f.store.set_sync_cancellation(Some(cancel.clone()));
        let result = synchronize_cached(&mut f.store, &f.paths, false, &mut cache, |step, _| {
            if step == SyncStep::CodexLinks {
                *cancel.lock().unwrap() = true;
            }
        });
        f.store.set_sync_cancellation(None);
        assert!(*cancel.lock().unwrap());
        if append {
            assert_eq!(
                result.err().and_then(|e| e.sqlite_error_code()),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
            assert!(cache.lineage.receipt.is_none());
        } else {
            // No generation change means no publication, as in the baseline.
            assert!(result.is_ok());
            assert_eq!(cache.lineage.receipt, prior);
        }
        let report = f.load(directories());
        assert_eq!(report.matched.total, Some(if append { 33 } else { 5 }));
        assert_eq!(report.identified.total, Some(5));
        let retry =
            synchronize_cached(&mut f.store, &f.paths, false, &mut cache, |_, _| {}).unwrap();
        assert!(retry.iter().all(|s| s.changes == 0));
        assert_eq!(f.load(directories()).matched, report.matched);
        assert!(cache.lineage.receipt.is_some());
    }
}

fn withdraw(db: &Path, key: String) {
    let other = Connection::open(db).unwrap();
    assert_eq!(
        other
            .execute("DELETE FROM sync_cursors WHERE cursor_key=?1", [key])
            .unwrap(),
        1
    );
}

#[test]
fn withdrawn_peer_cannot_leave_a_permanent_turn_conflict() {
    for full in [false, true] {
        let (mut f, _history) = setup();
        let main = f.logs.join("main.jsonl");
        f.state
            .execute(
                "INSERT INTO threads(id,rollout_path,created_at,cwd) VALUES('t',?,0,?)",
                params![main.to_string_lossy(), A],
            )
            .unwrap();
        fs::write(main, complete("t")).unwrap();
        let mut cache = warm(&mut f);
        let initial = f.load(directories());
        assert_eq!(initial.identified.total, Some(4));
        let reader = Connection::open(f.db()).unwrap();
        let mut committed = None;
        // The new current file starts an inference transaction before the
        // conflicting archive is processed. Its cursor is withdrawn then.
        fs::write(f.logs.join("next.jsonl"), lines(&[meta("other")])).unwrap();
        let archive = Path::new(&f.paths.codex).join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let peer = archive.join("conflict.jsonl");
        fs::write(&peer, lines(&[meta("t"), ctx("turn", B, 9)])).unwrap();
        let db = f.db();
        let key = file_key(Source::Codex, &peer);
        let mut action = Some(move || withdraw(&db, key));
        synchronize_cached(&mut f.store, &f.paths, full, &mut cache, |step, _| {
            if step == SyncStep::CodexLinks
                && let Some(retire) = action.take()
            {
                // Both new session headers have already been committed.
                committed = Some(
                    reader
                        .query_row(
                            "SELECT database_id,generation FROM report_version WHERE singleton=1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap(),
                );
                crate::store::BEFORE_BATCH.set(Some(Box::new(retire)));
            }
        })
        .unwrap();
        assert!(action.is_none() && crate::store::BEFORE_BATCH.take().is_none());
        assert!(
            f.store
                .read_cursor(&file_key(Source::Codex, &peer))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            f.load(directories()).identified,
            initial.identified,
            "full={full}"
        );
        assert_eq!(Some(f.store.recovery_version().unwrap()), committed);
        let conflicts: i64 = reader
            .query_row(
                "SELECT count(*) FROM codex_turn_context WHERE directory_key=''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conflicts, 0);
        fs::rename(&peer, peer.with_extension("offline")).unwrap();
        cached(&mut f, &mut cache);
        f.store = Store::open(&f.db()).unwrap();
        synchronize_with_verification(&mut f.store, &f.paths, true, |_, _| {}).unwrap();
        let report = f.load(directories());
        assert_eq!(report.matched, initial.matched);
        assert_eq!(report.identified, initial.identified);
    }
}
