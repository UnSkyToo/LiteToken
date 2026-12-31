use super::*;

mod upgrade;

fn anonymous(ordinal: u64, model: Option<&str>) -> Value {
    let mut row = main_row(Some(ordinal), model);
    row["payload"]
        .as_object_mut()
        .unwrap()
        .remove("response_id");
    row
}

fn replica(kind: u8) -> Value {
    match kind {
        b'T' => main_row(Some(7), Some("gpt-5.4")),
        b'N' => main_row(Some(7), Some("gpt-5.5")),
        b'P' => main_row(Some(7), None),
        b'A' => anonymous(7, Some("gpt-5.5")),
        b'B' => anonymous(7, Some("gpt-5.4")),
        b'Z' => anonymous(7, None),
        b'S' => {
            let mut hint = price_hint("gpt-5.4");
            hint["payload"]["thread_id"] = json!("root");
            hint
        }
        b'F' => {
            let mut small = main_row(Some(7), Some("gpt-5.5"));
            small["payload"]["usage"]["input_tokens"] = json!(9);
            small
        }
        _ => unreachable!(),
    }
}

#[test]
fn ordinal_three_replica_prices_survive_reordering_and_restart() {
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let mut rounds: [Vec<Value>; 3] = Default::default();
    let mut expected = Vec::new();
    for (pattern, conflict) in [
        ("TPA", true),
        ("TAF", true),
        ("NPB", true),
        ("FSP", false),
        ("FSZ", false),
    ] {
        for order in orders {
            let thread = format!("slot{}", expected.len());
            let mut head = start(Some("openai"));
            head["payload"]["id"] = json!(thread);
            for (round, i) in rounds.iter_mut().zip(order) {
                let mut row = replica(pattern.as_bytes()[i]);
                row["payload"]["thread_id"] = json!(thread);
                round.extend([head.clone(), row]);
            }
            expected.push((
                format!("response:{}:{thread}:r", thread.len()),
                format!("{pattern} {order:?}"),
                conflict,
            ));
        }
    }
    for mode in ["batch", "append", "files"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = root.join("usage.db");
        for (round, rows) in rounds.iter().enumerate() {
            let file = if mode == "files" {
                format!("{round}.jsonl")
            } else {
                "all.jsonl".into()
            };
            append(&root.join(file), rows);
            if mode != "batch" {
                scan(&db, root);
            }
        }
        for pass in 0..3 {
            if pass == 2 {
                for name in if mode == "files" {
                    &["0.jsonl", "1.jsonl", "2.jsonl"][..]
                } else {
                    &["all.jsonl"][..]
                } {
                    let path = root.join(name);
                    let text = fs::read_to_string(&path).unwrap();
                    fs::write(path, format!(" {text}")).unwrap();
                }
            }
            let (totals, conflicts) = scan(&db, root);
            let connection = Connection::open(&db).unwrap();
            let mut query = connection
                .prepare(
                    "SELECT model,EXISTS(SELECT 1 FROM codex_replay_conflicts WHERE event_key=?1)
                 FROM usage_events WHERE source='codex' AND event_key=?1",
                )
                .unwrap();
            for (key, label, conflict) in &expected {
                let (model, disputed): (String, bool) = query
                    .query_row([key], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap();
                assert_eq!(
                    (model.as_str(), disputed),
                    ("gpt-5.4", *conflict),
                    "{mode} {label} pass={pass}"
                );
            }
            assert_eq!(
                (
                    totals.records,
                    totals.total,
                    totals.estimated_usd,
                    conflicts
                ),
                (30, Some(30_000_030), Some(30 * 2_500_015_000_000), 18),
                "{mode} pass={pass}"
            );
        }
    }
}

#[test]
fn delayed_ordinal_hint_can_be_withdrawn_and_replaced() {
    for main in *b"PZ" {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("hint.jsonl");
        append(
            &root.join("partial.jsonl"),
            &[start(Some("openai")), replica(b'F')],
        );
        scan(&root.join("usage.db"), root);
        append(&file, &[start(None), replica(b'S')]);
        let (small, conflicts) = scan(&root.join("usage.db"), root);
        assert_eq!(
            (small.total, small.estimated_usd, conflicts),
            (Some(10), Some(75_000_000), 0)
        );
        append(
            &root.join("full.jsonl"),
            &[start(Some("openai")), replica(main)],
        );
        assert_eq!(
            result(root),
            (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000))
        );
        replace(&file, &[start(None)]);
        assert_eq!(result(root), (Some(LUNA.into()), 0, Some(200_001_200_000)));
        append(&file, &[price_hint("gpt-5.5")]);
        assert_eq!(
            result(root),
            (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000))
        );
    }
}

#[test]
fn ordinal_three_replica_withdrawal_preserves_the_remaining_reports() {
    for removed in *b"TPA" {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = |kind| root.join(format!("{kind}.jsonl"));
        for kind in *b"TAP" {
            append(&path(kind), &[start(Some("openai")), replica(kind)]);
            result(root);
        }
        let disputed = (Some("gpt-5.4".into()), 1, Some(2_500_015_000_000));
        assert_eq!(result(root), disputed);
        let offline = root.join("offline");
        fs::rename(path(removed), &offline).unwrap();
        assert_eq!(result(root), disputed);
        fs::rename(&offline, path(removed)).unwrap();
        replace(&path(removed), &[start(Some("openai"))]);
        let expected = match removed {
            b'T' => (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000)),
            b'A' => (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000)),
            _ => disputed.clone(),
        };
        assert_eq!(result(root), expected, "remove {}", removed as char);
        append(&path(removed), &[replica(removed)]);
        assert_eq!(result(root), disputed, "restore {}", removed as char);
    }
}

#[test]
fn ordinal_rebuild_prices_match_across_restarts_and_replay() {
    for (named, anon, small, expected, amount) in [
        (None, None, false, "gpt-5.4", 2_500_015_000_000),
        (None, Some("gpt-5.5"), false, "gpt-5.5", 5_000_030_000_000),
        (None, Some("gpt-5.5"), true, "gpt-5.4", 2_500_015_000_000),
        (Some("gpt-5.5"), None, false, "gpt-5.5", 5_000_030_000_000),
    ] {
        for split in [2, 0, 1] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let log = root.join("同序号 追加.jsonl");
            let mut extra = anonymous(7, anon);
            if small {
                extra["payload"]["usage"]["input_tokens"] = json!(2);
            }
            let rows = [main_row(Some(7), named), price_hint("gpt-5.4"), extra];
            let mut head = start(Some("openai"));
            append(&log, &[head.clone()]);
            if split != 0 {
                append(&log, &rows[..split]);
                result(root);
            }
            append(&log, &rows[split..]);
            for pass in 0..3 {
                if pass == 2 {
                    head["ignored"] = json!(true);
                    replace(&log, &[head.clone()]);
                    append(&log, &rows);
                }
                assert_eq!(
                    result(root),
                    (Some(expected.into()), 0, Some(amount)),
                    "named={named:?} anon={anon:?} small={small} split={split} pass={pass}"
                );
            }
            if split == 2 {
                check_exports(
                    root,
                    expected,
                    if expected == "gpt-5.4" {
                        "2.500015000000"
                    } else {
                        "5.000030000000"
                    },
                );
            }
        }
    }
}

#[test]
fn ordinal_rebuild_prices_survive_batch_boundaries() {
    for ordinal in [7, 8] {
        for padding in 508..=512 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let mut rows = vec![start(Some("openai"))];
            for i in 0..padding {
                let mut pad = response("root", None);
                pad["payload"]["response_id"] = json!(format!("pad{i}"));
                rows.push(pad);
            }
            rows.extend([
                main_row(Some(ordinal), None),
                price_hint("gpt-5.4"),
                anonymous(ordinal, None),
            ]);
            append(&root.join("batch.jsonl"), &rows);
            let db = root.join("usage.db");
            let (totals, conflicts) = scan(&db, root);
            let model: String = Connection::open(&db)
                .unwrap()
                .query_row(
                    "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                (model.as_str(), conflicts, totals.total),
                ("gpt-5.4", 0, Some(1_000_001 + 11 * padding)),
                "ordinal={ordinal} padding={padding}"
            );
        }
    }
}

#[test]
fn anonymous_price_follows_only_a_unique_response_at_its_ordinal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let log = root.join("first.jsonl");
    let db = root.join("usage.db");
    append(&log, &[start(None), anonymous(7, Some("gpt-5.5"))]);
    scan(&db, root);
    append(
        &root.join("second.jsonl"),
        &[
            start(Some("openai")),
            main_row(Some(7), None),
            price_hint("gpt-5.4"),
        ],
    );
    assert_eq!(
        result(root),
        (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000))
    );
    let mut other = main_row(Some(7), None);
    other["payload"]["response_id"] = json!("another");
    append(&log, &[other]);
    let (totals, conflicts) = scan(&db, root);
    assert_eq!(
        (totals.records, totals.total, conflicts),
        (3, Some(3_000_003), 0)
    );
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
fn anonymous_reports_survive_restore_and_release_their_price_on_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("usage.db");
    let original = root.join("named.jsonl");
    let agent = root.join("anonymous.jsonl");
    append(
        &original,
        &[
            start(Some("openai")),
            main_row(Some(7), None),
            price_hint("gpt-5.4"),
        ],
    );
    append(&agent, &[start(None), anonymous(7, Some("gpt-5.5"))]);
    assert_eq!(
        result(root),
        (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000))
    );
    let old_keys:i64=Connection::open(&db).unwrap().query_row(
        "SELECT count(*) FROM sync_cursors,json_each(substr(state,10),'$.verified.responses.pricing')
         WHERE key NOT GLOB 'response:*'",[],|r|r.get(0)).unwrap();
    assert_eq!(old_keys, 0);
    let saved = root.join("copy.db");
    backup::create(&db, &saved).unwrap();
    backup::stage_restore(&db, &saved).unwrap();
    backup::apply_pending(&db).unwrap();
    append(&original, &[price_hint("gpt-5.4")]);
    assert_eq!(
        result(root),
        (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000))
    );
    replace(&agent, &[start(None)]);
    assert_eq!(
        result(root),
        (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000))
    );
}

#[test]
fn ordinal_direct_conflict_ends_when_the_anonymous_observation_detaches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let log = root.join("ordered.jsonl");
    append(
        &log,
        &[
            start(None),
            main_row(Some(7), Some("gpt-5.5")),
            anonymous(7, Some("gpt-5.4")),
        ],
    );
    assert_eq!(
        result(root),
        (Some("gpt-5.4".into()), 1, Some(2_500_015_000_000))
    );
    let mut other = main_row(Some(7), None);
    other["payload"]["response_id"] = json!("another");
    append(&log, &[other]);
    let db = root.join("usage.db");
    let (totals, conflicts) = scan(&db, root);
    assert_eq!((totals.records, conflicts), (3, 0));
    let model: String = Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(model, "gpt-5.5");
}

#[test]
fn ordinal_replica_decodes_follow_final_assignments() {
    let mut measurements = Vec::new();
    let count = 60;
    for mixed in [false, true] {
        for copies in [9, 10, 11] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let db = root.join("usage.db");
            let mut named = replica_rows(count);
            let mut rows = vec![start(Some("openai"))];
            for (i, row) in named.iter_mut().skip(1).enumerate() {
                row["ordinal"] = json!(i);
                if mixed {
                    rows.push(row.clone());
                }
                let mut anon = row.clone();
                anon["payload"]["response_id"] = Value::Null;
                anon["payload"]["model"] = json!("gpt-5.5");
                rows.push(anon);
            }
            for i in 0..copies {
                append(&root.join(format!("{i}.jsonl")), &rows);
            }
            let sample = |stage: &str, records: u64, cost: u128, measurements: &mut Vec<_>| {
                crate::store::ResponseIndex::take_decodes();
                let (totals, conflicts) = scan(&db, root);
                let decoded = crate::store::ResponseIndex::take_decodes();
                let case = format!("mixed={mixed} copies={copies} {stage}");
                eprintln!("{case} decodes={decoded}");
                assert_eq!(
                    (
                        totals.records,
                        totals.total,
                        totals.estimated_usd,
                        conflicts
                    ),
                    (records, Some(11 * records), Some(cost), 0),
                    "{case}"
                );
                measurements.push((case, decoded, copies));
            };
            sample("initial", 60, 60 * 80_000_000, &mut measurements);
            if !mixed {
                append(&root.join("named.jsonl"), &named);
                sample("attached", 60, 60 * 80_000_000, &mut measurements);
                for (i, row) in named.iter_mut().skip(1).enumerate() {
                    row["payload"]["response_id"] = json!(format!("other{i}"));
                }
                append(&root.join("other.jsonl"), &named);
                sample(
                    "detached",
                    180,
                    60 * (80_000_000 + 2 * 3_200_000),
                    &mut measurements,
                );
            }
            assert_eq!(scan(&db, root).1, 0);
            assert_eq!(crate::store::ResponseIndex::take_decodes(), 0);
        }
    }
    for (case, decoded, copies) in measurements {
        assert!(decoded <= copies * 3, "{case} decodes={decoded}");
    }
}

#[test]
fn ordinal_spill_keeps_offline_models_for_local_and_foreign_responses() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("usage.db");
    let mut named = replica_rows(60);
    let mut weak = vec![start(Some("openai"))];
    for (i, row) in named.iter_mut().skip(1).enumerate() {
        row["ordinal"] = json!(i);
        if i % 2 == 0 {
            row["payload"]["thread_id"] = json!("child");
        }
        let mut anon = row.clone();
        anon["payload"]["response_id"] = Value::Null;
        if i % 2 != 0 {
            anon["payload"]["thread_id"] = Value::Null;
        }
        weak.push(anon);
    }
    let mut files = (0..11)
        .map(|n| root.join(format!("{n}.jsonl")))
        .collect::<Vec<_>>();
    for file in &files {
        append(file, &weak);
    }
    // Peer lookup iterates the saved cursor keys. Put the only model in
    // the final peer so an eight-entry cache cannot answer on its own.
    files.sort_by_key(|file| file_key(Source::Codex, file));
    let last = files.last().unwrap();
    for row in &mut weak[1..] {
        row["payload"]["model"] = json!("gpt-5.5");
    }
    replace(last, &weak);
    scan(&db, root);
    fs::rename(last, root.join("offline")).unwrap();
    append(&root.join("named.jsonl"), &named);
    crate::store::ResponseIndex::take_decodes();
    let (totals, conflicts) = scan(&db, root);
    let decodes = crate::store::ResponseIndex::take_decodes();
    eprintln!("external + implicit, offline model: {decodes} decodes");
    assert!(decodes <= 33);
    assert_eq!(
        (
            totals.records,
            totals.total,
            totals.estimated_usd,
            conflicts
        ),
        (60, Some(660), Some(60 * 80_000_000), 0)
    );
}
