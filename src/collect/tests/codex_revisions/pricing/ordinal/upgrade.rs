use super::*;

// Keep the real file identity, parser state, offsets and digest. Reproduce the
// interim writer's pricing entries and projection, not a pre-provenance cursor.
fn interim(root: &Path, ordinal: Option<u64>, withdrawn: bool, hint: bool) -> PathBuf {
    let log = root.join("旧版 计价.jsonl");
    let mut rows = vec![start(Some("openai")), main_row(ordinal, None)];
    if hint {
        rows.push(price_hint(if withdrawn { "gpt-5.5" } else { "gpt-5.4" }));
    }
    if !withdrawn {
        rows.push(anonymous(ordinal.unwrap(), None));
    }
    append(&log, &rows);
    result(root);
    restore_interim(
        root,
        withdrawn,
        false,
        if withdrawn { "gpt-5.4" } else { LUNA },
    );
    log
}

fn restore_interim(root: &Path, withdrawn: bool, direct: bool, model: &str) {
    let db = Connection::open(root.join("usage.db")).unwrap();
    let state: String = db
        .query_row("SELECT state FROM sync_cursors", [], |row| row.get(0))
        .unwrap();
    let mut data: Value = serde_json::from_str(state.strip_prefix("codex-v1:").unwrap()).unwrap();
    let proof = data["verified"]["responses"].as_object_mut().unwrap();
    proof.remove("pricing_checked");
    proof.remove("ordinal_models");
    if direct {
        // A unique named report had no pricing side entry. The raw numbered
        // observation, not its projected display value, still records it.
        proof.insert("pricing".into(), json!({}));
    }
    if withdrawn {
        let claims = proof.get_mut("pricing").unwrap()["response:4:root:r"]["claims"]
            .as_array_mut()
            .unwrap();
        let mut prior = claims[0].clone();
        prior["basis"] = json!({"source":"Reported","nanos":0});
        prior["model"] = json!("gpt-5.4");
        claims.insert(0, prior);
    }
    db.execute(
        "UPDATE sync_cursors SET state=?1",
        [format!("codex-v1:{data}")],
    )
    .unwrap();
    db.execute(
        "UPDATE usage_events SET model=?1 WHERE event_key='response:4:root:r'",
        [model],
    )
    .unwrap();
    db.execute("DELETE FROM codex_replay_conflicts", [])
        .unwrap();
}

#[test]
fn upgrade_uses_bound_observations_without_requiring_a_snapshot() {
    for (case, context, provider, named, alias, previous, expected, conflicts) in [
        (
            "context",
            Some("gpt-5.4"),
            None,
            None,
            "gpt-5.5",
            "gpt-5.4",
            "gpt-5.5",
            0,
        ),
        ("provider", None, Some("openai"), None, "o3", LUNA, "o3", 0),
        (
            "missing", None, None, None, "gpt-5.5", "gpt-5.5", "gpt-5.5", 0,
        ),
        (
            "conflict",
            None,
            Some("openai"),
            Some("gpt-5.4"),
            "gpt-5.5",
            "gpt-5.4",
            "gpt-5.4",
            1,
        ),
        (
            "reverse conflict",
            None,
            None,
            Some("gpt-5.5"),
            "gpt-5.4",
            "gpt-5.4",
            "gpt-5.4",
            1,
        ),
    ] {
        for reverse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let log = root.join("无快照 追加.jsonl");
            let mut head = start(provider);
            head["payload"]["model"] = json!(context);
            let mut pair = [main_row(Some(7), named), anonymous(7, Some(alias))];
            if reverse {
                pair.reverse();
            }
            append(&log, &[head, pair[0].clone()]);
            // When the anonymous row is first there is no response key yet.
            let (first, conflicts_before) = scan(&root.join("usage.db"), root);
            assert_eq!(
                (first.records, first.total, conflicts_before),
                (1, Some(1_000_001), 0)
            );
            append(&log, &pair[1..]);
            let fresh = result(root);
            assert_eq!(
                (fresh.0.as_deref(), fresh.1),
                ((conflicts == 0).then_some(expected), conflicts),
                "fresh {case} reverse={reverse}"
            );
            restore_interim(root, false, named.is_some(), previous);
            for (full, checks) in [(false, 1), (true, 0), (false, 0)] {
                let db = root.join("usage.db");
                let mut store = Store::open(&db).unwrap();
                let stats = synchronize_with_verification(
                    &mut store,
                    &codex_paths(root, root),
                    full,
                    |_, _| {},
                )
                .unwrap();
                let model: Option<String> = Connection::open(db)
                    .unwrap()
                    .query_row(
                        "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let totals = store.report(&Query::default()).unwrap().totals;
                assert_eq!(
                    (
                        model.as_deref(),
                        stats[1].io_errors,
                        stats[1].conflicts,
                        stats[1].codex_price_checks,
                        totals.total,
                        totals.estimated_usd
                    ),
                    (
                        (conflicts == 0).then_some(expected),
                        0,
                        conflicts,
                        checks,
                        Some(1_000_001),
                        fresh.2
                    ),
                    "{case} reverse={reverse} full={full}"
                );
            }
        }
    }
}

#[test]
fn upgrade_does_not_impute_an_unverified_direct_report_from_the_projection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    append(
        &root.join("old.jsonl"),
        &[
            start(None),
            main_row(Some(7), Some("gpt-5.4")),
            anonymous(7, Some("gpt-5.5")),
        ],
    );
    assert_eq!(result(root).1, 1);
    restore_interim(root, false, true, "gpt-5.4");
    Connection::open(root.join("usage.db"))
        .unwrap()
        .execute(
            "UPDATE codex_response_observations SET model='other' WHERE response_id='r'",
            [],
        )
        .unwrap();
    assert_eq!(
        result(root),
        (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000))
    );
}

#[test]
fn upgrade_accepts_identical_anonymous_rows_across_batches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut rows = vec![
        start(Some("openai")),
        main_row(Some(7), None),
        price_hint("gpt-5.4"),
        anonymous(7, None),
    ];
    for i in 0..BATCH_EVENTS {
        let mut pad = response("root", None);
        pad["payload"]["response_id"] = json!(format!("pad{i}"));
        rows.push(pad);
    }
    rows.push(anonymous(7, None));
    append(&root.join("split.jsonl"), &rows);
    let db = root.join("usage.db");
    let initial = scan(&db, root);
    restore_interim(root, false, false, LUNA);
    assert_eq!(scan(&db, root), initial);
    let model: String = Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(model, "gpt-5.4");
}

#[test]
fn upgrade_rechecks_withdrawn_prices_before_reusing_or_extending_the_prefix() {
    for ordinal in [None, Some(7)] {
        for hint in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let log = interim(root, ordinal, true, hint);
            let away = root.join("offline");
            fs::rename(&log, &away).unwrap();
            assert_eq!(
                result(root),
                (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000))
            );
            fs::rename(away, &log).unwrap();
            if hint {
                let mut tail = response("root", None);
                tail["payload"]["response_id"] = json!("tail");
                append(&log, &[tail]);
            }
            let db = root.join("usage.db");
            for (full, checks) in [(false, 1), (true, 0), (true, 0)] {
                let mut store = Store::open(&db).unwrap();
                let stats = synchronize_with_verification(
                    &mut store,
                    &codex_paths(root, root),
                    full,
                    |_, _| {},
                )
                .unwrap();
                assert_eq!((stats[1].io_errors, stats[1].conflicts), (0, 0));
                assert_eq!(stats[1].codex_price_checks, checks);
                let totals = store.report(&Query::default()).unwrap().totals;
                assert_eq!(totals.total, Some(if hint { 1_000_012 } else { 1_000_001 }));
                assert_eq!(
                    totals.estimated_usd,
                    Some(if hint { 5_000_070_000_000 } else { 0 }),
                    "{ordinal:?} hint={hint} full={full}"
                );
            }
        }
    }
}

#[test]
fn upgrade_preserves_unproven_or_shared_reports() {
    for (sql, expected_checks) in [
        ("UPDATE codex_event_origins SET origin=''", 0),
        (
            "UPDATE codex_event_origins SET byte_offset=byte_offset+1",
            1,
        ),
        (
            "UPDATE sync_cursors SET state=replace(state,'gpt-5.4','gpt-5.5')",
            1,
        ),
        ("DELETE FROM codex_event_origins", 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        interim(root, Some(7), true, true);
        let db = root.join("usage.db");
        Connection::open(&db).unwrap().execute_batch(sql).unwrap();
        let mut store = Store::open(&db).unwrap();
        for count in [expected_checks, 0] {
            let stats = synchronize_with_verification(
                &mut store,
                &codex_paths(root, root),
                true,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(
                (
                    stats[1].codex_price_checks,
                    stats[1].changes,
                    stats[1].conflicts
                ),
                (count, 0, 0),
                "{sql}"
            );
            assert_eq!(
                store
                    .report(&Query::default())
                    .unwrap()
                    .totals
                    .estimated_usd,
                Some(2_500_015_000_000),
                "{sql}"
            );
        }
    }
}

#[test]
fn upgrade_commits_the_repaired_price_and_cursor_together() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    interim(root, Some(7), true, false);
    let db = root.join("usage.db");
    let mut store = Store::open(&db).unwrap();
    let connection = Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_upgrade BEFORE UPDATE ON sync_cursors
             BEGIN SELECT RAISE(ABORT,'synthetic interruption'); END;",
        )
        .unwrap();
    assert!(synchronize(&mut store, &codex_paths(root, root), |_, _| {}).is_err());
    assert_eq!(
        store
            .report(&Query::default())
            .unwrap()
            .totals
            .estimated_usd,
        Some(2_500_015_000_000)
    );
    drop(store);
    connection
        .execute_batch("DROP TRIGGER fail_upgrade")
        .unwrap();
    assert_eq!(result(root), (None, 0, Some(0)));
}

#[test]
fn fresh_and_unaffected_prices_skip_the_upgrade_scan() {
    for old in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = root.join("usage.db");
        let mut rows = vec![
            start(Some("openai")),
            main_row(Some(7), None),
            price_hint("gpt-5.4"),
        ];
        if !old {
            rows.push(anonymous(7, None));
        }
        append(&root.join("price.jsonl"), &rows);
        let expected = (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000));
        assert_eq!(result(root), expected);
        let checked = || -> bool {
            Connection::open(&db).unwrap().query_row(
            "SELECT coalesce(json_extract(substr(state,10),'$.verified.responses.pricing_checked'),0) FROM sync_cursors",
            [], |row| row.get(0),
        ).unwrap()
        };
        assert!(checked());
        if old {
            Connection::open(&db).unwrap().execute_batch(
                "UPDATE sync_cursors SET state='codex-v1:'||json_remove(substr(state,10),'$.verified.responses.pricing_checked')"
            ).unwrap();
        }
        let mut store = Store::open(&db).unwrap();
        for full in [false, true] {
            let stats = synchronize_with_verification(
                &mut store,
                &codex_paths(root, root),
                full,
                |_, _| {},
            )
            .unwrap();
            assert!(checked(), "old={old} full={full}");
            assert_eq!(
                (
                    stats[1].codex_price_checks,
                    stats[1].changes,
                    stats[1].conflicts
                ),
                (0, 0, 0),
                "old={old} full={full}"
            );
        }
        assert_eq!(result(root), expected);
    }
}

#[test]
fn upgrade_rechecks_anonymous_ordinal_without_replaying_counts() {
    for (other, model, price, amount) in [
        (false, "gpt-5.4", 2_500_015_000_000, "2.500015000000"),
        (true, LUNA, 200_001_200_000, "0.200001200000"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        interim(root, Some(7), false, true);
        if other {
            Connection::open(root.join("usage.db"))
                .unwrap()
                .execute(
                    "UPDATE codex_response_observations SET model='other' WHERE response_id=''",
                    [],
                )
                .unwrap();
        }
        for _ in 0..2 {
            assert_eq!(
                result(root),
                (Some(model.into()), 0, Some(price)),
                "other={other}"
            );
        }
        check_exports(root, model, amount);
    }
}
