use super::*;

mod reuse;

fn stable(path: &Path) -> bool {
    change::stamp(&File::open(path).unwrap()).is_some()
}

const P: &str = "10000000-0000-4000-8000-000000000001";
const S: &str = "20000000-0000-4000-8000-000000000002";
const R: &str = "30000000-0000-4000-8000-000000000003";
const T: &str = "40000000-0000-4000-8000-000000000004";
const AT: &str = "2026-12-02T03:00:00Z";
fn stamp() -> i64 {
    chrono::DateTime::parse_from_rfc3339(AT)
        .unwrap()
        .timestamp()
}

fn cached(f: &mut Fixture, cache: &mut SyncCache) {
    let stats = synchronize_cached(&mut f.store, &f.paths, false, cache, |_, _| {}).unwrap();
    assert_eq!(stats[1].io_errors, 0);
}

fn setup() -> (Fixture, Connection) {
    let f = Fixture::new();
    f.state
        .execute_batch("ALTER TABLE threads ADD COLUMN source TEXT")
        .unwrap();
    let db = Connection::open(Path::new(&f.paths.codex).join("thread_history_1.sqlite")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE thread_history_projection_state(thread_id TEXT PRIMARY KEY,next_rollout_ordinal INTEGER,next_rollout_byte_offset INTEGER);
        CREATE TABLE thread_turns(thread_id TEXT,turn_id TEXT,rollout_ordinal INTEGER,rollout_end_ordinal INTEGER,
            rollout_byte_offset INTEGER,rollout_end_byte_offset INTEGER,started_at INTEGER,completed_at INTEGER);").unwrap();
    (f, db)
}

fn header(id: &str, n: u64) -> Value {
    json!({"type":"session_meta","timestamp":AT,"ordinal":n,"payload":{
        "id":id,"session_id":id,"history_mode":"paginated","timestamp":AT,"cwd":A}})
}
fn continuation(id: &str, base: &str, n: u64, end: usize) -> Value {
    let mut h = header(id, n);
    h["payload"]["history_base"] =
        json!({"thread_id":base,"end_ordinal_exclusive":n,"end_byte_offset":end});
    h
}
fn register(f: &Fixture, s: &str, r: &str) -> PathBuf {
    let tail = if r == s { s.into() } else { format!("{s}_{r}") };
    let p = f
        .logs
        .join(format!("rollout-2026-12-02T03-00-00-{tail}.jsonl"));
    f.state
        .execute(
            "INSERT OR REPLACE INTO threads VALUES(?1,?2,?3,?4,?5)",
            params![
                s,
                p.to_string_lossy(),
                stamp(),
                format!(r"\\?\{A}"),
                r#"{"subagent":{"other":"synthetic"}}"#
            ],
        )
        .unwrap();
    p
}
fn project(db: &Connection, r: &str, rows: &[Value], begin: Option<usize>) {
    let n = rows[0]["ordinal"].as_i64().unwrap();
    let end = n + rows.len() as i64;
    let size = lines(rows).len() as i64;
    db.execute(
        "INSERT OR REPLACE INTO thread_history_projection_state VALUES(?1,?2,?3)",
        params![r, end, size],
    )
    .unwrap();
    if let Some(i) = begin {
        db.execute(
            "INSERT INTO thread_turns VALUES(?1,'turn',?2,?3,?4,?5,?6,?7)",
            params![
                r,
                n + i as i64,
                end - 1,
                lines(&rows[..i]).len() as i64,
                size,
                stamp(),
                stamp() + 59
            ],
        )
        .unwrap();
    }
}

#[test]
fn retained_history_verifies_both_offsets_and_never_discounts_lookalike_pairs() {
    let (mut f, db) = setup();
    let root = [header(S, 0)];
    let prefix = lines(&root);
    let path = register(&f, S, S).with_extension("jsonl.zst");
    fs::write(&path, archive(prefix.as_bytes())).unwrap();
    project(&db, S, &root, None);
    let mut close = snapshot(5);
    close["payload"]["info"]["total_token_usage"] = json!({"input_tokens":30,"output_tokens":5});
    let rows = [
        continuation(S, S, 1, prefix.len()),
        edge("task_started", "turn", 2),
        ctx("turn", A, 3),
        json!({"type":"token_usage_record","ordinal":4,"timestamp":"2026-12-02T03:00:05Z",
            "payload":{"response_id":"r","thread_id":S,"turn_id":"turn","model":"gpt-5.4",
            "usage":{"input_tokens":5,"output_tokens":1},"thread_token_usage":{"input_tokens":20,"output_tokens":1}}}),
        close,
        edge("task_complete", "turn", 6),
    ];
    let p = register(&f, S, R);
    let text = lines(&rows);
    fs::write(&p, &text[..text.len() - 1]).unwrap();
    project(&db, R, &rows, Some(1));
    f.sync();
    assert_eq!(f.load(directories()).inferred.records, 0);
    writeln!(fs::OpenOptions::new().append(true).open(&p).unwrap()).unwrap();
    let mut cache = SyncCache::default();
    cached(&mut f, &mut cache);
    let full = f.load(directories());
    assert_eq!((full.matched.records, full.matched.total), (2, Some(12)));
    assert_eq!(
        full.inference_totals[Inference::History as usize],
        full.matched
    );
    assert_eq!(full.direct.records, 0);
    assert_eq!(
        f.load(Selection {
            confirmed_only: true,
            ..directories()
        })
        .identified
        .records,
        0
    );
    let directory = Some(full.rows[0].key.clone());
    let sessions = f.load(Selection {
        directory: directory.clone(),
        ..Default::default()
    });
    assert_eq!(sessions.identified, full.matched);
    let page = f.load(Selection {
        directory,
        session: Some(sessions.rows[0].key.clone()),
        ..Default::default()
    });
    assert_eq!(
        page.inferred_events.values().copied().collect::<Vec<_>>(),
        [Inference::History; 2]
    );
    let reader = ReportReader::open(&f.db()).unwrap();
    let version = || {
        reader
            .report_interruptible(&Query::default(), false, || false)
            .unwrap()
            .unwrap()
            .0
    };
    let old = version();
    cached(&mut f, &mut cache);
    let hits = cache.lineage.hits;
    cached(&mut f, &mut cache);
    if stable(&path) && stable(&p) {
        assert!(cache.lineage.receipt.is_some());
        assert!(cache.lineage.hits > hits);
    }
    let before_full = (
        cache.lineage.hits,
        cache.lineage.resolved_hits,
        cache.checkpoints.hits,
    );
    assert_eq!(old, version());
    assert_eq!(f.load(directories()).inferred, full.matched);
    let verify = |f: &mut Fixture, cache: &mut SyncCache| {
        let stats = synchronize_cached(&mut f.store, &f.paths, true, cache, |_, _| {}).unwrap();
        assert_eq!((stats[1].io_errors, stats[1].changes), (0, 0));
    };
    verify(&mut f, &mut cache);
    assert_eq!(
        (
            cache.lineage.hits,
            cache.lineage.resolved_hits,
            cache.checkpoints.hits
        ),
        before_full
    );
    assert_eq!(old, version());
    assert_eq!(f.load(directories()).inferred, full.matched);
    // Restart with only the opaque receipt. A changed history index below
    // must invalidate it even if none of the rollout files changed.
    let mut restarted = SyncCache::default();
    restarted.lineage.receipt.clone_from(&cache.lineage.receipt);
    cached(&mut f, &mut restarted);
    assert_eq!(f.load(directories()).inferred, full.matched);
    if cache.lineage.receipt.is_some() {
        assert!(restarted.lineage.segments.is_empty());
    }
    db.execute_batch("UPDATE thread_turns SET rollout_end_byte_offset=rollout_end_byte_offset+1")
        .unwrap();
    cached(&mut f, &mut restarted);
    assert_eq!(f.load(directories()).inferred.records, 0);
    db.execute_batch("UPDATE thread_turns SET rollout_end_byte_offset=rollout_end_byte_offset-1")
        .unwrap();
    verify(&mut f, &mut cache);
    assert_eq!(f.load(directories()).inferred, full.matched);
    db.execute_batch("UPDATE thread_turns SET rollout_end_byte_offset=rollout_end_byte_offset+1")
        .unwrap();
    verify(&mut f, &mut cache);
    assert_eq!(f.load(directories()).inferred.records, 0);
    db.execute_batch("UPDATE thread_turns SET rollout_end_byte_offset=rollout_end_byte_offset-1")
        .unwrap();
    let next = [continuation(S, R, 7, text.len())];
    fs::write(register(&f, S, T), lines(&next)).unwrap();
    project(&db, T, &next, None);
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).inferred, full.matched);
    // A new head cuts the previous turn before its last row, reusing the ordinal.
    let next = [continuation(S, R, 6, lines(&rows[..5]).len())];
    fs::write(register(&f, S, T), lines(&next)).unwrap();
    project(&db, T, &next, None);
    cached(&mut f, &mut cache);
    let truncated = f.load(directories());
    assert_eq!(truncated.identified.records, 0);
    assert_eq!(truncated.matched, full.matched);
}

fn chain(
    f: &Fixture,
    db: &Connection,
    context: Value,
    event: Value,
) -> (PathBuf, PathBuf, [Value; 5]) {
    let prefix = [header(S, 0)];
    let file = register(f, S, S);
    fs::write(&file, lines(&prefix)).unwrap();
    project(db, S, &prefix, None);
    let rows = [
        continuation(S, S, 1, lines(&prefix).len()),
        edge("turn_started", "turn", 2),
        context,
        event,
        edge("turn_completed", "turn", 5),
    ];
    let path = register(f, S, R);
    fs::write(&path, lines(&rows)).unwrap();
    project(db, R, &rows, Some(1));
    (file, path, rows)
}

#[test]
fn changing_an_index_or_losing_a_source_invalidates_warm_hints() {
    let (mut f, db) = setup();
    let (file, path, rows) = chain(&f, &db, ctx("turn", A, 3), snapshot(4));
    let mut cache = SyncCache::default();
    cached(&mut f, &mut cache);
    let full = f.load(directories());
    assert_eq!(full.identified.total, Some(5));
    cached(&mut f, &mut cache);
    let hits = cache.lineage.hits;
    // This session is outside the retained chain and advances the same
    // report version. The previous overlay must remain usable.
    f.store
        .apply_batch("unrelated", &Cursor::default(), &[fake_usage(T, 7)])
        .unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(cache.lineage.hits, hits);
    if stable(&file) && stable(&path) {
        assert!(cache.lineage.receipt.is_some());
        assert_eq!(cache.lineage.resolved_hits, 1);
    }
    let after_append = f.load(directories());
    assert_eq!(after_append.identified, full.matched);
    assert_eq!(after_append.matched.total, Some(15));
    // Keep the remainder of this test on its original input.
    let usage = Connection::open(f.db()).unwrap();
    usage
        .execute(
            "DELETE FROM usage_events WHERE source='codex' AND event_key=?1",
            [fake_usage(T, 7).key],
        )
        .unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).matched, full.matched);
    db.execute(
        "UPDATE thread_history_projection_state SET next_rollout_ordinal=5 WHERE thread_id=?1",
        [R],
    )
    .unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified.records, 0);
    project(&db, R, &rows, None);
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified, full.matched);
    db.execute("INSERT INTO thread_turns SELECT ?1,turn_id,rollout_ordinal,rollout_end_ordinal,rollout_byte_offset,rollout_end_byte_offset,started_at,completed_at FROM thread_turns",[T]).unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified.records, 0);
    db.execute(
        "UPDATE thread_turns SET turn_id=' turn ' WHERE thread_id=?1",
        [T],
    )
    .unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified.records, 0);
    db.execute("DELETE FROM thread_turns WHERE thread_id=?1", [T])
        .unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified, full.matched);
    fs::rename(&file, file.with_extension("away")).unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified.records, 0);
    fs::rename(file.with_extension("away"), &file).unwrap();
    cached(&mut f, &mut cache);
    assert_eq!(f.load(directories()).identified, full.matched);
    fs::write(&path, lines(&rows).replace("\"turn_context\"", "{bad}")).unwrap();
    cached(&mut f, &mut cache);
    let bad = f.load(directories());
    assert_eq!(bad.identified.records, 0);
    assert_eq!(bad.matched, full.matched);
}

#[test]
fn warm_checkpoints_do_not_hide_cursor_loss_log_changes_or_bad_lines() {
    let (mut f, _history) = setup();
    let path = f.logs.join("新增 记录.jsonl");
    let zipped = f.logs.join("压缩 记录.jsonl.zst");
    let row = |id: &str| {
        lines(&[json!({
            "type":"token_usage_record","timestamp":AT,
            "payload":{"thread_id":T,"response_id":id,"model":"gpt-5.4",
            "usage":{"input_tokens":9,"output_tokens":1}}
        })])
    };
    fs::write(&path, row("one")).unwrap();
    fs::write(&zipped, archive(row("two").as_bytes())).unwrap();
    let mut cache = SyncCache::default();
    for _ in 0..3 {
        cached(&mut f, &mut cache);
    }
    let hits = cache.checkpoints.hits;
    if change::stamp(&File::open(&path).unwrap()).is_some() {
        assert!(hits >= 2, "regular and compressed receipts");
    }
    assert_eq!(f.load(directories()).matched.total, Some(20));
    let db = Connection::open(f.db()).unwrap();
    assert_eq!(db.execute("DELETE FROM sync_cursors", []).unwrap(), 2);
    cached(&mut f, &mut cache);
    assert_eq!(cache.checkpoints.hits, hits);
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_cursors", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    for _ in 0..2 {
        cached(&mut f, &mut cache);
    }
    fs::write(&path, format!("{}{}bad\n", row("one"), row("three"))).unwrap();
    fs::write(
        &zipped,
        archive(format!("{}{}", row("two"), row("four")).as_bytes()),
    )
    .unwrap();
    let stats = synchronize_cached(&mut f.store, &f.paths, false, &mut cache, |_, _| {}).unwrap();
    assert_eq!((stats[1].skipped, stats[1].io_errors), (1, 0));
    let stats = synchronize_cached(&mut f.store, &f.paths, false, &mut cache, |_, _| {}).unwrap();
    assert!(stats[1].reused_skips);
    assert_eq!(f.load(directories()).matched.total, Some(40));
}

#[test]
fn fork_uses_physical_prefix_and_logical_parent_and_rejects_bad_boundaries() {
    let (mut f, db) = setup();
    let root = [header(P, 0)];
    let mid = [continuation(P, P, 1, lines(&root).len())];
    fs::write(register(&f, P, P), lines(&root)).unwrap();
    fs::write(register(&f, P, R), lines(&mid)).unwrap();
    project(&db, P, &root, None);
    project(&db, R, &mid, None);
    let mut h = continuation(S, R, 2, lines(&mid).len());
    h["payload"]["forked_from_id"] = json!(P);
    h["payload"]["forked_from_ordinal_exclusive"] = json!(2);
    let mut rows = [
        h,
        edge("task_started", "turn", 3),
        ctx("turn", A, 4),
        snapshot(5),
        edge("turn_completed", "turn", 6),
    ];
    let path = register(&f, S, S);
    fs::write(&path, lines(&rows)).unwrap();
    project(&db, S, &rows, Some(1));
    f.sync();
    let full = f.load(directories());
    assert_eq!(
        full.inference_totals[Inference::History as usize].total,
        Some(6)
    );
    rows[0]["payload"]["history_base"]["end_byte_offset"] = json!(lines(&mid).len() - 1);
    fs::write(&path, lines(&rows)).unwrap();
    f.sync();
    let bad = f.load(directories());
    assert_eq!(bad.matched, full.matched);
    assert_eq!(bad.identified.records, 0);
}

#[test]
fn mixed_metadata_uses_only_new_child_turns_and_retracts_on_either_side() {
    let (mut f, db) = setup();
    register(&f, P, P);
    f.state
        .execute("INSERT INTO thread_spawn_edges VALUES(?1,?2)", [S, P])
        .unwrap();
    let mut h = header(S, 0);
    for (key, value) in [
        ("session_id", json!(P)),
        ("parent_thread_id", json!(P)),
        ("forked_from_id", json!(P)),
        ("subagent_history_start_ordinal", json!(3)),
        (
            "source",
            json!({"subagent":{"thread_spawn":{"parent_thread_id":P}}}),
        ),
    ] {
        h["payload"][key] = value
    }
    let rows = [
        h,
        header(P, 1),
        snapshot(2),
        edge("turn_started", "turn", 3),
        ctx("turn", A, 4),
        snapshot(5),
        edge("turn_aborted", "turn", 6),
    ];
    fs::write(register(&f, S, S), lines(&rows)).unwrap();
    project(&db, S, &rows, Some(3));
    f.sync();
    let full = f.load(directories());
    assert_eq!(full.matched.total, Some(9));
    assert_eq!(
        full.inference_totals[Inference::Agreement as usize].total,
        Some(6)
    );
    assert_eq!(full.identified.total, Some(6));
    assert_eq!(
        f.load(Selection {
            exclude_agents: true,
            ..directories()
        })
        .identified
        .records,
        0
    );
    for id in [S, P] {
        f.state
            .execute("UPDATE threads SET cwd=?1 WHERE id=?2", [B, id])
            .unwrap();
        f.sync();
        assert_eq!(f.load(directories()).identified.records, 0);
        f.state
            .execute("UPDATE threads SET cwd=?1 WHERE id=?2", [A, id])
            .unwrap();
        f.sync();
        assert_eq!(f.load(directories()).identified.total, Some(6));
    }
    f.state
        .execute("DELETE FROM thread_spawn_edges", [])
        .unwrap();
    f.sync();
    assert_eq!(f.load(directories()).identified.records, 0);
    assert_eq!(f.load(directories()).matched, full.matched);
}

#[test]
fn missing_parent_needs_explicit_versioned_review_and_can_be_undone() {
    let (mut f, history) = setup();
    let mut event = fake_usage(P, 0);
    f.store
        .apply_batch("test", &Cursor::default(), &[event.clone()])
        .unwrap();
    let mut h = header(S, 0);
    h["payload"]["parent_thread_id"] = json!(P);
    h["payload"]["session_id"] = json!(P);
    h["payload"]["source"] = json!({"subagent":{"other":"synthetic"}});
    fs::write(register(&f, S, S), lines(&[h])).unwrap();
    f.sync();
    let read = |f: &Fixture| {
        let q = Query::default();
        let reader = ReportReader::open(&f.db()).unwrap();
        let v = reader
            .report_interruptible(&q, false, || false)
            .unwrap()
            .unwrap()
            .0;
        let choice = Selection {
            review: true,
            ..directories()
        };
        let mut data = reader.analysis(&q, v, &choice, || false).unwrap().unwrap();
        titles::load(&reader, &f.paths, &choice, &mut data, || false);
        assert_eq!(data.reviews.len(), 1);
        let review = data.reviews.remove(0);
        assert_eq!(data.directory_paths[&review.directory], A);
        (v, review)
    };
    let (v, review) = read(&f);
    assert!(!review.confirmed);
    assert_eq!(f.load(directories()).identified.records, 0);
    assert!(f.store.review_directory(v, &review).unwrap());
    assert!(!f.store.review_directory(v, &review).unwrap());
    f.sync();
    let approved = f.load(directories());
    assert_eq!(
        approved.inference_totals[Inference::Manual as usize].total,
        Some(10)
    );
    assert_eq!(
        f.load(Selection {
            confirmed_only: true,
            ..directories()
        })
        .identified
        .records,
        0
    );
    let (v, review) = read(&f);
    assert!(review.confirmed);
    history
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE")
        .unwrap();
    f.sync();
    f.sync();
    assert_eq!(f.load(directories()).identified.records, 0);
    assert!(!f.store.review_directory(v, &review).unwrap());
    crate::store::backup::create(&f.db(), &f.dir.path().join("paused.sqlite3")).unwrap();
    history.execute_batch("ROLLBACK").unwrap();
    f.store = Store::open(&f.db()).unwrap();
    f.sync();
    let (v, resumed) = read(&f);
    assert_eq!(resumed.session, review.session);
    assert!(resumed.confirmed);
    assert_eq!(f.load(directories()).identified.records, 1);
    assert!(f.store.review_directory(v, &review).unwrap());
    assert_eq!(f.load(directories()).identified.records, 0);
    let (v, review) = read(&f);
    assert!(f.store.review_directory(v, &review).unwrap());
    event.key.push('x');
    f.store
        .apply_batch("test", &Cursor::default(), &[event])
        .unwrap();
    f.sync();
    let (v, review) = read(&f);
    assert_eq!(review.records, 2);
    assert!(!review.confirmed);
    assert!(f.store.review_directory(v, &review).unwrap());
    crate::store::backup::create(&f.db(), &f.dir.path().join("checked.sqlite3")).unwrap();
    f.state.execute("UPDATE threads SET cwd=?1", [B]).unwrap();
    f.sync();
    assert_eq!(f.load(directories()).identified.records, 0);
    f.state.execute("UPDATE threads SET cwd=?1", [A]).unwrap();
    f.sync();
    assert!(!read(&f).1.confirmed);
}

fn fake_usage(parent: &str, n: i64) -> crate::domain::UsageEvent {
    crate::domain::UsageEvent {
        source: Source::Codex,
        key: format!("response:36:{parent}:old-{n}"),
        timestamp: stamp() + n,
        model: Some("gpt-5.4".into()),
        tokens: crate::domain::Tokens {
            input: Some(9),
            output: Some(1),
            total: Some(10),
            ..Default::default()
        },
        recorded_cost: None,
        revision: None,
    }
}

#[test]
fn a_turn_without_projection_vetoes_missing_parent_and_restores_on_removal() {
    let (mut f, db) = setup();
    let mut h = header(S, 0);
    h["payload"]["parent_thread_id"] = json!(P);
    h["payload"]["session_id"] = json!(P);
    h["payload"]["source"] = json!({"subagent":{"other":"synthetic"}});
    fs::write(register(&f, S, S), lines(&[h])).unwrap();
    let mut events: Vec<_> = (-520..=520).map(|n| fake_usage(P, n)).collect();
    events.extend((0..512).map(|n| fake_usage(T, n)));
    f.store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();
    let reviews = |f: &Fixture| {
        let r = ReportReader::open(&f.db()).unwrap();
        let q = Query::default();
        let (version, _) = r
            .report_interruptible(&q, false, || false)
            .unwrap()
            .unwrap();
        r.analysis(
            &q,
            version,
            &Selection {
                review: true,
                ..directories()
            },
            || false,
        )
        .unwrap()
        .unwrap()
        .reviews
    };
    f.sync();
    let before = reviews(&f);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].records, 1041);
    let mut keys = events[..1041].iter().map(|e| &e.key).collect::<Vec<_>>();
    keys.sort();
    let mut proof = crate::domain::fingerprint(Source::Codex, "session", S);
    for key in keys {
        proof.push_str(&crate::domain::fingerprint(
            Source::Codex,
            "review-event",
            key,
        ));
    }
    let usage = Connection::open(f.db()).unwrap();
    let stored: String = usage
        .query_row("SELECT proof FROM codex_review", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        stored,
        crate::domain::fingerprint(Source::Codex, "review", &proof)
    );
    db.execute(
        "INSERT INTO thread_turns VALUES(?,'unique',1,2,3,4,5,6)",
        [P],
    )
    .unwrap();
    f.sync();
    assert!(reviews(&f).is_empty());
    db.execute("DELETE FROM thread_turns", []).unwrap();
    f.sync();
    assert_eq!(reviews(&f), before);
}

#[test]
#[ignore = "large synthetic Codex index and gap benchmark"]
fn unrelated_history_does_not_materialize_projections_or_gaps() {
    let (mut f, db) = setup();
    db.execute_batch("WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<200000)
        INSERT INTO thread_turns SELECT printf('other-%d',i),printf('turn-%d',i),1,2,3,4,5,6 FROM ids").unwrap();
    for first in (0..250000).step_by(500) {
        let events = (first..first + 500)
            .map(|n| fake_usage(P, n))
            .collect::<Vec<_>>();
        f.store
            .apply_batch("fixture", &Cursor::default(), &events)
            .unwrap();
    }
    for discovered in [false, true] {
        if discovered {
            fs::write(register(&f, S, S), lines(&[header(S, 0)])).unwrap();
        }
        let mut cache = SyncCache::default();
        cached(&mut f, &mut cache);
        let timer = std::time::Instant::now();
        cached(&mut f, &mut cache);
        eprintln!(
            "codex gaps=250000 unrelated_turns=200000 discovered={discovered} unchanged(us)={}",
            timer.elapsed().as_micros()
        );
        assert!(cache.lineage.segments.is_empty());
    }
}
