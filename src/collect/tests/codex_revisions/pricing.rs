use super::*;

mod ordinal;
mod upgrade;

fn check_exports(dir: &Path, model: &str, amount: &str) {
    use crate::domain::ExportKind;
    use crate::store::{ReportReader, export};
    let db = dir.join("usage.db");
    let query = Query::default();
    let (version, _) = ReportReader::open(&db)
        .unwrap()
        .detail_summary(&query, Default::default(), false, || false)
        .unwrap()
        .unwrap();
    for (name, kind) in [
        ("detail", ExportKind::Details),
        ("daily", ExportKind::Daily),
    ] {
        let path = dir.join(format!("{name}.csv"));
        assert_eq!(export::csv(&db, &path, &query, version, kind).unwrap(), 1);
        let csv = fs::read_to_string(&path).unwrap();
        let fields = csv.lines().nth(1).unwrap().split(',').collect::<Vec<_>>();
        assert_eq!(
            (fields[7].trim_matches('"'), fields[12], fields[16]),
            (model, "1000001", amount),
            "{name}"
        );
    }
}

const LUNA: &str = "gpt-5.6-luna";

fn start(provider: Option<&str>) -> Value {
    json!({"type":"session_meta","payload":{"id":"root","model_provider":provider}})
}

fn main_row(ordinal: Option<u64>, model: Option<&str>) -> Value {
    let mut row = response("root", ordinal);
    row["payload"]["model"] = json!(model);
    row["payload"]["usage"]["input_tokens"] = json!(1_000_000);
    row["payload"]["usage"]["cache_write_input_tokens"] = json!(0);
    row
}

fn price_hint(model: &str) -> Value {
    let mut row = hint("r", 1_000_000);
    row["payload"]["info"]["model"] = json!(model);
    row["payload"]["info"]["last_token_usage"]["cache_write_input_tokens"] = json!(0);
    row
}

fn result(dir: &Path) -> (Option<String>, u64, Option<u128>) {
    let db = dir.join("usage.db");
    let (totals, conflicts) = scan(&db, dir);
    assert_eq!((totals.records, totals.total), (1, Some(1_000_001)));
    let model = Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    (model, conflicts, totals.estimated_usd)
}

#[test]
fn copies_agree_on_reported_then_corroborated_price() {
    for (a, b) in [
        (None, None),
        (Some(7), Some(7)),
        (Some(7), None),
        (None, Some(7)),
        (Some(7), Some(8)),
    ] {
        for (reported, with_hint, expected, units) in [
            (Some("gpt-5.4"), false, "gpt-5.4", 2_500_015_000_000),
            (Some("gpt-5.5"), true, "gpt-5.5", 5_000_030_000_000),
            (None, true, "gpt-5.4", 2_500_015_000_000),
            (Some(LUNA), true, LUNA, 200_001_200_000),
        ] {
            for reverse in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let head = start(Some("openai"));
                let mut left = vec![head.clone(), main_row(a, None)];
                if with_hint {
                    left.push(price_hint("gpt-5.4"));
                }
                let right = vec![head, main_row(b, reported)];
                let mut files = [("甲 副本.jsonl", left), ("乙 副本.jsonl", right)];
                if reverse {
                    files.reverse();
                }
                for (name, rows) in files {
                    append(&dir.path().join(name), &rows);
                    result(dir.path());
                }
                assert_eq!(
                    result(dir.path()),
                    (Some(expected.into()), 0, Some(units)),
                    "{a:?} {b:?} {reported:?} hint={with_hint} reverse={reverse}"
                );
            }
        }
    }
}

#[test]
fn covered_snapshot_can_only_price_a_matching_response() {
    for (field, value, expected) in [
        ("input_tokens", json!(1_000_000), Some("gpt-5.4")),
        ("input_tokens", json!(1), None),
        ("output_tokens", Value::Null, None),
        ("cached_input_tokens", Value::Null, None),
        ("cached_input_tokens", json!(1), None),
        ("cache_write_input_tokens", Value::Null, None),
        ("total_tokens", json!(10), None),
        ("cache_read_input_tokens", json!(1), None),
        ("cache_creation_input_tokens", json!(1), None),
        ("reasoning_output_tokens", json!(2), None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut snap = price_hint("gpt-5.4");
        snap["payload"]["info"]["last_token_usage"][field] = value.clone();
        append(
            &dir.path().join("main.jsonl"),
            &[start(None), main_row(None, None), snap],
        );
        let (model, conflicts, _) = result(dir.path());
        assert_eq!(
            (model.as_deref(), conflicts),
            (expected, 0),
            "{field}={value}"
        );
    }
}

#[test]
fn bare_model_cannot_erase_disagreeing_vendors() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("厂商.jsonl");
        append(&log, &[start(None), main_row(None, None)]);
        for n in order {
            let mut snap = price_hint("alpha");
            snap["payload"]["model_provider"] = json!([Some("openai"), Some("anthropic"), None][n]);
            append(&log, &[snap]);
            result(dir.path());
        }
        assert_eq!(result(dir.path()), (None, 1, Some(0)), "{order:?}");
    }
}

fn replace(path: &Path, rows: &[Value]) {
    fs::write(path, "").unwrap();
    append(path, rows);
}

fn competing_files(dir: &Path, ordinal: Option<u64>, reverse: bool) -> (PathBuf, PathBuf) {
    let a = dir.join("A.jsonl");
    let b = dir.join("B.jsonl");
    let mut files = [(&a, "gpt-5.4"), (&b, "gpt-5.5")];
    if reverse {
        files.reverse();
    }
    for (file, name) in files {
        append(file, &[start(None), main_row(ordinal, Some(name))]);
        result(dir);
    }
    (a, b)
}

#[test]
fn competing_reports_end_only_when_the_owner_replays_without_the_response() {
    for ordinal in [None, Some(7)] {
        for reverse in [false, true] {
            for other in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let (a, b) = competing_files(root, ordinal, reverse);
                let offline = root.join("offline");
                fs::rename(&a, &offline).unwrap();
                assert_eq!(result(root), (None, 1, Some(0)));
                fs::rename(&offline, &a).unwrap();
                let mut rows = vec![start(None)];
                if other {
                    let mut row = response("root", None);
                    row["payload"]["response_id"] = json!("other");
                    row["payload"]["usage"]["input_tokens"] = json!(3);
                    rows.push(row);
                }
                replace(&a, &rows);
                let db = root.join("usage.db");
                for pass in 0..3 {
                    if pass == 2 {
                        append(&b, &[main_row(ordinal, Some("gpt-5.5"))]);
                    }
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
                        ("gpt-5.5", 0, Some(1_000_001 + 4 * u64::from(other))),
                        "{ordinal:?} reverse={reverse} other={other} pass={pass}"
                    );
                }
            }
        }
    }
}

fn use_legacy_prefixes(root: &Path) {
    Connection::open(root.join("usage.db")).unwrap().execute_batch(
        "UPDATE sync_cursors SET state='codex-v1:'||json_remove(substr(state,10),'$.verified.responses');
         DELETE FROM codex_replay_conflicts;"
    ).unwrap();
}

#[test]
fn verified_primary_replay_can_withdraw_its_reported_model() {
    for ordinal in [None, Some(7)] {
        for (original, provider, hint, expected, units, amount) in [
            ("gpt-5.4", Some("openai"), None, None, 0, "0.000000000000"),
            (
                "gpt-5.4",
                Some("openai"),
                Some("gpt-5.5"),
                Some("gpt-5.5"),
                5_000_030_000_000,
                "5.000030000000",
            ),
            (
                "gpt-5.4",
                None,
                Some("gpt-5.5"),
                Some("gpt-5.5"),
                5_000_030_000_000,
                "5.000030000000",
            ),
            ("gpt-5.4", None, None, None, 0, "0.000000000000"),
            (
                LUNA,
                Some("openai"),
                Some("gpt-5.5"),
                Some("gpt-5.5"),
                5_000_030_000_000,
                "5.000030000000",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let log = root.join("同一 位置.jsonl");
            let head = start(provider);
            append(&log, &[head.clone(), main_row(ordinal, Some(original))]);
            assert_eq!(
                result(root),
                (
                    Some(original.into()),
                    0,
                    Some(if original == LUNA {
                        200_001_200_000
                    } else {
                        2_500_015_000_000
                    })
                )
            );
            let mut rows = vec![head.clone(), main_row(ordinal, None)];
            rows.extend(hint.map(price_hint));
            replace(&log, &rows);
            for pass in 0..2 {
                assert_eq!(
                    result(root),
                    (expected.map(str::to_owned), 0, Some(units)),
                    "{original} {ordinal:?} {provider:?} {hint:?} pass={pass}"
                );
            }
            if let Some(model) = expected {
                check_exports(root, model, amount);
            }
            if ordinal.is_some() {
                let raw: Option<String> = Connection::open(root.join("usage.db"))
                    .unwrap()
                    .query_row("SELECT model FROM codex_response_observations", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(raw.as_deref(), provider.map(|_| LUNA));
            }
            replace(&log, &[head, main_row(ordinal, Some("gpt-5.5"))]);
            assert_eq!(
                result(root),
                (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000))
            );
        }
    }
}

#[test]
fn withdrawing_one_report_does_not_erase_an_offline_copy_or_unverified_history() {
    for ordinal in [None, Some(7)] {
        for legacy in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let log = root.join("active.jsonl");
            let head = start(Some("openai"));
            let reported = [head.clone(), main_row(ordinal, Some("gpt-5.4"))];
            let expected = (Some("gpt-5.4".to_owned()), 0, Some(2_500_015_000_000));
            append(&log, &reported);
            assert_eq!(result(root), expected);
            if legacy {
                use_legacy_prefixes(root);
                Connection::open(root.join("usage.db"))
                    .unwrap()
                    .execute("DELETE FROM codex_event_origins", [])
                    .unwrap();
            } else {
                let peer = root.join("offline.jsonl");
                append(&peer, &reported);
                assert_eq!(result(root), expected);
                fs::rename(&peer, root.join("offline")).unwrap();
            }
            replace(
                &log,
                &[head, main_row(ordinal, None), price_hint("gpt-5.5")],
            );
            assert_eq!(result(root), expected, "{ordinal:?} legacy={legacy}");
        }
    }
}

#[test]
fn competing_reports_preserve_offline_legacy_model_until_its_owner_returns() {
    for ordinal in [None, Some(7)] {
        for provider in [Some("openai"), None] {
            for scenario in ["single", "old-c", "new-c", "rewrite-b"] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let a = root.join("A.jsonl");
                let b = root.join("B.jsonl");
                let c = root.join("C.jsonl");
                let offline = root.join("offline");
                let expected = (Some("gpt-5.4".to_owned()), 0, Some(2_500_015_000_000));
                append(&a, &[start(None), main_row(ordinal, Some("gpt-5.4"))]);
                assert_eq!(result(root), expected);
                let weak = [start(provider), main_row(ordinal, None)];
                append(&b, &weak);
                assert_eq!(result(root), expected);
                if scenario == "old-c" {
                    append(&c, &weak);
                    assert_eq!(result(root), expected);
                }
                use_legacy_prefixes(root);
                fs::rename(&a, &offline).unwrap();
                let case = format!("{scenario} {ordinal:?} {provider:?}");
                assert_eq!(result(root), expected, "offline {case}");
                if scenario == "new-c" {
                    append(&c, &weak);
                }
                if scenario == "rewrite-b" {
                    let mut edited = weak.clone();
                    edited[0]["other"] = json!(true);
                    replace(&b, &edited);
                }
                let mut store = Store::open(&root.join("usage.db")).unwrap();
                let stats = synchronize(&mut store, &codex_paths(root, root), |_, _| {}).unwrap();
                assert_eq!((stats[1].conflicts, stats[1].io_errors), (0, 0));
                assert_eq!(
                    store
                        .report(&Query::default())
                        .unwrap()
                        .totals
                        .estimated_usd,
                    expected.2,
                    "incremental {case}"
                );
                drop(store);
                assert_eq!(result(root), expected, "full {case}");
                append(&b, &[main_row(ordinal, None)]);
                assert_eq!(result(root), expected, "append {case}");
                fs::rename(&offline, &a).unwrap();
                assert_eq!(result(root), expected, "online {case}");
                replace(&a, &[start(None)]);
                let fallback = (None, 0, Some(0));
                assert_eq!(result(root), fallback, "withdraw {case}");
                append(if c.exists() { &c } else { &b }, &weak);
                assert_eq!(result(root), fallback, "repeat {case}");
            }
        }
    }
}

#[test]
fn competing_reports_verified_provider_explains_legacy_price_in_either_order() {
    for ordinal in [None, Some(7)] {
        for reverse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let hinted = root.join(if reverse { "b.jsonl" } else { "a.jsonl" });
            let vendor = root.join(if reverse { "a.jsonl" } else { "b.jsonl" });
            let mut rows = [start(None), main_row(ordinal, None), price_hint("gpt-5.4")];
            append(&hinted, &rows);
            append(&vendor, &[start(Some("openai")), main_row(ordinal, None)]);
            let matched = (Some("gpt-5.4".to_owned()), 0, Some(2_500_015_000_000));
            assert_eq!(result(root), matched);
            use_legacy_prefixes(root);
            // The old writer discarded the covered hint and kept the
            // provider's reference price on this shared response.
            Connection::open(root.join("usage.db"))
                .unwrap()
                .execute("UPDATE usage_events SET model=?1", [LUNA])
                .unwrap();
            for pass in 0..2 {
                assert_eq!(
                    result(root),
                    matched,
                    "{ordinal:?} reverse={reverse} pass={pass}"
                );
            }
            rows[2] = price_hint("gpt-5.5");
            replace(&hinted, &rows);
            assert_eq!(
                result(root),
                (Some("gpt-5.5".to_owned()), 0, Some(5_000_030_000_000))
            );
            replace(&hinted, &rows[..2]);
            assert_eq!(result(root), (None, 0, Some(0)));
            append(&hinted, &[price_hint("gpt-5.4")]);
            assert_eq!(result(root), matched);
        }
    }
}

#[test]
fn competing_reports_survive_upgrade_from_unpriced_shared_prefixes() {
    for ordinal in [None, Some(7)] {
        for reverse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            competing_files(root, ordinal, reverse);
            use_legacy_prefixes(root);
            for pass in 0..2 {
                assert_eq!(
                    result(root),
                    (None, 1, Some(0)),
                    "{ordinal:?} reverse={reverse} pass={pass}"
                );
            }
        }
    }
}

#[test]
fn competing_reports_bound_cursor_decodes_per_scan() {
    for count in [160, 320] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut rows = vec![start(Some("openai"))];
        for i in 0..count {
            let mut row = main_row(None, None);
            row["payload"]["response_id"] = json!(format!("row{i}"));
            rows.push(row);
        }
        for name in ["A", "B", "C"] {
            append(&root.join(format!("{name}.jsonl")), &rows);
            let mut store = Store::open(&root.join("usage.db")).unwrap();
            let paths = codex_paths(root, root);
            crate::store::ResponseIndex::take_decodes();
            let now = std::time::Instant::now();
            let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            let decoded = crate::store::ResponseIndex::take_decodes();
            assert_eq!((stats[1].io_errors, stats[1].conflicts), (0, 0));
            if name == "C" {
                eprintln!(
                    "{count} responses, {decoded} cursor decodes in {:?}",
                    now.elapsed()
                );
                assert!(decoded <= 4, "{count} responses, {decoded} decodes");
            }
        }
    }
}

#[test]
fn reprice_only_the_source_that_was_rewritten() {
    for ordinal in [None, Some(7)] {
        for peer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("主.jsonl");
            let other = dir.path().join("副本.jsonl");
            let offline = dir.path().join("offline");
            for (step, (hint, expected, conflicts)) in [
                (Some("gpt-5.4"), Some("gpt-5.4"), 0),
                (Some("gpt-5.4"), Some("gpt-5.4"), 0),
                (
                    Some("gpt-5.5"),
                    if peer { None } else { Some("gpt-5.5") },
                    u64::from(peer),
                ),
                (None, peer.then_some("gpt-5.4"), 0),
                (None, None, 0),
            ]
            .into_iter()
            .enumerate()
            {
                let mut head = start(Some("openai"));
                if step > 0 {
                    head["ignored"] = json!("x".repeat(step));
                }
                let mut rows = vec![head.clone(), main_row(ordinal, None)];
                rows.extend(hint.map(price_hint));
                replace(&log, &rows);
                if peer {
                    if step == 1 {
                        append(
                            &other,
                            &[head.clone(), main_row(Some(8), None), price_hint("gpt-5.4")],
                        );
                    }
                    if step == 2 {
                        fs::rename(&other, &offline).unwrap();
                    }
                    if step == 4 {
                        fs::rename(&offline, &other).unwrap();
                        replace(&other, &[head, main_row(Some(8), None)]);
                    }
                }
                let current = result(dir.path());
                assert_eq!(
                    (current.0.as_deref(), current.1),
                    (expected, conflicts),
                    "{ordinal:?} {peer} {step}"
                );
                assert_eq!(current, result(dir.path()));
            }
        }
    }
}

#[test]
fn only_compatible_model_evidence_can_price_the_final_counts() {
    for (case, expected) in [
        ("subsecond", None),
        ("reasoning", None),
        ("small", None),
        ("no-cache", Some("gpt-5.4")),
        ("context", Some("gpt-5.4")),
        ("earlier", Some("gpt-5.4")),
        ("earlier-small", None),
        ("earlier-context", Some("gpt-5.5")),
        ("unknown", Some("gpt-5.4")),
        ("direct-luna", Some(LUNA)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("main.jsonl");
        let mut head = start(Some("openai"));
        let mut main = main_row(Some(7), None);
        let mut snap = price_hint("gpt-5.4");
        let counters = &mut snap["payload"]["info"]["last_token_usage"];
        match case {
            "subsecond" => main["timestamp"] = json!("2026-12-02T03:00:00.001Z"),
            "reasoning" => {
                main["payload"]["usage"]["reasoning_output_tokens"] = json!(0);
                counters["reasoning_output_tokens"] = json!(1);
            }
            "small" => {
                let mut small = main.clone();
                small["payload"]["usage"]["input_tokens"] = json!(1);
                counters["input_tokens"] = json!(1);
                append(&log, &[head.clone(), small, snap.clone()]);
                scan(&dir.path().join("usage.db"), dir.path());
            }
            "context" => head["payload"]["model"] = json!("gpt-5.5"),
            "no-cache" => {
                main["payload"]["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cached_input_tokens");
                counters
                    .as_object_mut()
                    .unwrap()
                    .remove("cached_input_tokens");
            }
            "direct-luna" => main["payload"]["model"] = json!(LUNA),
            "unknown" => main["payload"]["model"] = json!("UNKNOWN"),
            "earlier" | "earlier-small" | "earlier-context" => {
                if case != "earlier" {
                    counters["input_tokens"] = json!(1);
                }
                if case == "earlier-context" {
                    head["payload"]["model"] = json!("gpt-5.5");
                }
                append(&log, &[head.clone(), snap.clone()]);
                scan(&dir.path().join("usage.db"), dir.path());
            }
            _ => unreachable!(),
        }
        if case.starts_with("earlier") {
            append(&log, &[main]);
        } else {
            append(&log, &[head, main]);
        }
        if !case.starts_with("earlier") && case != "small" {
            append(&log, &[snap]);
        }
        let (model, conflicts, _) = result(dir.path());
        assert_eq!((model.as_deref(), conflicts), (expected, 0), "{case}");
    }
}

#[test]
fn legacy_prefix_and_backup_restore_keep_later_hints_retractable() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("旧 前缀.jsonl");
    let rows = [
        start(Some("openai")),
        main_row(Some(7), None),
        price_hint("gpt-5.4"),
    ];
    append(&log, &rows);
    result(dir.path());
    Connection::open(&db).unwrap().execute_batch(
        "UPDATE sync_cursors SET state='codex-v1:'||json_remove(substr(state,10),'$.verified.responses.pricing');
         UPDATE usage_events SET model='gpt-5.6-luna'"
    ).unwrap();
    assert_eq!(
        result(dir.path()),
        (Some("gpt-5.4".into()), 0, Some(2_500_015_000_000))
    );
    let file = dir.path().join("backup.db");
    backup::create(&db, &file).unwrap();
    backup::stage_restore(&db, &file).unwrap();
    backup::apply_pending(&db).unwrap();
    replace(&log, &rows[..2]);
    assert_eq!(result(dir.path()), (None, 0, Some(0)));
}

#[test]
fn another_numbered_response_and_batch_boundary_preserve_the_projected_price() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let log = dir.path().join("前缀.jsonl");
    let mut rows = vec![start(Some("openai"))];
    for i in 1..BATCH_EVENTS {
        let mut pad = response("root", None);
        pad["payload"]["response_id"] = json!(format!("p{i}"));
        rows.push(pad);
    }
    rows.extend([main_row(Some(7), None), price_hint("gpt-5.4")]);
    append(&log, &rows);
    let check = || {
        let (_, conflicts) = scan(&db, dir.path());
        let conn = Connection::open(&db).unwrap();
        let model: String = conn
            .query_row(
                "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let saved: i64 = conn
            .query_row(
                "SELECT count(*) FROM sync_cursors,
             json_each(substr(state,10),'$.verified.responses.pricing')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((model.as_str(), conflicts, saved), ("gpt-5.4", 0, 1));
    };
    check();
    let mut extra = response("root", Some(7));
    extra["payload"]["response_id"] = json!("next");
    append(&log, &[extra]);
    check();
    let mut original = fs::read_to_string(&log).unwrap();
    original.insert_str(0, "  ");
    fs::write(&log, original).unwrap();
    check();
}

#[test]
fn conflicting_direct_reports_are_unpriced_until_resolved() {
    for reverse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("direct.jsonl");
        let mut reports = [
            main_row(None, Some("gpt-5.4")),
            main_row(Some(7), Some("gpt-5.5")),
        ];
        if reverse {
            reports.reverse();
        }
        append(&log, &[start(None), reports[0].clone()]);
        result(dir.path());
        append(&log, &reports[1..]);
        assert_eq!(result(dir.path()), (None, 1, Some(0)));
        replace(&log, &[start(None), main_row(Some(7), Some("gpt-5.5"))]);
        assert_eq!(
            result(dir.path()),
            (Some("gpt-5.5".into()), 0, Some(5_000_030_000_000))
        );
    }
}

#[test]
fn a_small_report_cannot_reprice_an_unchanged_larger_usage() {
    for ordinal in [None, Some(7)] {
        for reverse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("counts.jsonl");
            let large = main_row(ordinal, Some("gpt-5.5"));
            let mut small = main_row(ordinal, Some("gpt-5.4"));
            small["payload"]["usage"]["input_tokens"] = json!(1);
            let mut rows = [large, small.clone()];
            if reverse {
                rows.reverse();
            }
            append(&log, &[start(None)]);
            append(&log, &rows);
            let expected = (Some("gpt-5.5".to_owned()), 0, Some(5_000_030_000_000));
            assert_eq!(result(dir.path()), expected);
            replace(&log, &[start(None), small]);
            assert_eq!(result(dir.path()), expected, "{ordinal:?} {reverse}");
        }
    }
}

#[test]
fn inferred_model_does_not_change_the_right_to_revise_a_unique_slot() {
    for ordinal in [None, Some(7)] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("修订.jsonl");
        let mut main = main_row(ordinal, None);
        replace(&log, &[start(None), main.clone(), price_hint("gpt-5.4")]);
        assert_eq!(result(dir.path()).0.as_deref(), Some("gpt-5.4"));
        main["payload"]["usage"]["input_tokens"] = json!(10);
        replace(&log, &[start(None), main]);
        let (totals, conflicts) = scan(&dir.path().join("usage.db"), dir.path());
        assert_eq!(
            (
                totals.total,
                totals.records,
                totals.estimated_usd,
                conflicts
            ),
            (Some(11), 1, Some(0), 0),
            "{ordinal:?}"
        );
    }
}

#[test]
fn pricing_requires_matching_cache_fields_on_the_report_itself() {
    for (a, b) in [
        (None, Some(7)),
        (Some(7), None),
        (Some(7), Some(8)),
        (None, None),
    ] {
        for reverse in [false, true] {
            for read in [0, 100] {
                let dir = tempfile::tempdir().unwrap();
                let direct = dir.path().join("主.jsonl");
                let fallback = dir.path().join("厂商.jsonl");
                let mut row = main_row(a, Some("gpt-5.4"));
                row["payload"]["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cached_input_tokens");
                let mut peer = main_row(b, None);
                peer["payload"]["usage"]["cached_input_tokens"] = json!(read);
                let write_peer = || replace(&fallback, &[start(Some("openai")), peer.clone()]);
                if reverse {
                    write_peer();
                    result(dir.path());
                }
                for (step, hint) in [Some("gpt-5.4"), Some("gpt-5.5"), None]
                    .into_iter()
                    .enumerate()
                {
                    let mut head = start(Some("openai"));
                    head["padding"] = json!("a".repeat(step));
                    let mut rows = vec![head, row.clone()];
                    if let Some(name) = hint {
                        let mut snap = price_hint(name);
                        snap["payload"]["info"]["last_token_usage"] =
                            row["payload"]["usage"].clone();
                        rows.push(snap);
                    }
                    replace(&direct, &rows);
                    if step == 0 && !reverse {
                        result(dir.path());
                        write_peer();
                    }
                    assert_eq!(
                        result(dir.path()),
                        (None, 0, Some(0)),
                        "{a:?} {b:?} reverse={reverse} read={read} step={step}"
                    );
                }
            }
        }
    }
}

#[test]
fn pricing_never_borrows_a_model_from_another_response() {
    for context in [None, Some("gpt-5.5")] {
        let dir = tempfile::tempdir().unwrap();
        let mut head = start(Some("openai"));
        head["payload"]["model"] = json!(context);
        let mut other = price_hint("gpt-5.4");
        other["payload"]["response_id"] = json!("different");
        append(
            &dir.path().join("usage.jsonl"),
            &[head, other, main_row(None, None)],
        );
        let db = dir.path().join("usage.db");
        let (totals, conflicts) = scan(&db, dir.path());
        let model: Option<String> = Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            (model.as_deref(), totals.records, totals.total, conflicts),
            (context, 2, Some(2_000_002), 0)
        );
        assert_eq!(totals.unestimated_records, u64::from(context.is_none()));
    }
}

fn replica_rows(count: usize) -> Vec<Value> {
    let mut rows = vec![start(Some("openai"))];
    for i in 0..count {
        let mut row = main_row(None, None);
        row["payload"]["response_id"] = json!(format!("req_{i:05}"));
        row["payload"]["usage"]["input_tokens"] = json!(10);
        rows.push(row);
    }
    rows
}

#[test]
fn replica_decodes_follow_sources_and_batches() {
    for count in [60, 550] {
        let mut samples = Vec::new();
        for copies in [8, 9, 10, 11] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("usage.db");
            let rows = replica_rows(count);
            for n in 0..copies {
                append(&dir.path().join(format!("{n}.jsonl")), &rows);
            }
            crate::store::ResponseIndex::take_decodes();
            let (totals, conflicts) = scan(&db, dir.path());
            let decoded = crate::store::ResponseIndex::take_decodes();
            eprintln!("{count} rows, {copies} copies, {decoded} decodes");
            assert_eq!(
                (
                    totals.records,
                    totals.total,
                    totals.estimated_usd,
                    conflicts
                ),
                (count as u64, Some(count as u64 * 11), Some(0), 0)
            );
            assert_eq!(scan(&db, dir.path()), (totals, 0));
            assert_eq!(crate::store::ResponseIndex::take_decodes(), 0);
            samples.push((copies, decoded));
        }
        for (copies, decoded) in samples {
            let batches = count.div_ceil(BATCH_EVENTS);
            assert!(
                decoded <= copies * (copies - 1) / 2 * batches,
                "{count} rows, {copies} copies: {decoded}"
            );
        }
    }
}

#[test]
fn replica_decodes_bound_oversized_offline_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("usage.db");
    let source = root.join("source.jsonl");
    let mut rows = replica_rows(12);
    for n in 0..3 {
        // Distinct, non-matching hints make the checkpoint large without
        // changing any final price or exceeding the line limit.
        let mut row = hint("req_00000", n + 1);
        row["payload"]["info"]["model"] = json!("x".repeat(1_420_000));
        rows.push(row);
    }
    // Only the offline writer can corroborate one match and explain
    // the two competing claims on another response.
    for (id, model) in [
        ("req_00011", "gpt-5.5"),
        ("req_00010", "gpt-5.4"),
        ("req_00010", "gpt-5.5"),
    ] {
        let mut row = hint(id, 10);
        row["payload"]["info"]["model"] = json!(model);
        row["payload"]["info"]["last_token_usage"]["cache_write_input_tokens"] = json!(0);
        rows.push(row);
    }
    append(&source, &rows);
    let expected = scan(&db, root);
    assert_eq!(expected.1, 1);
    assert_eq!(expected.0.estimated_usd, Some(80_000_000));
    let key = file_key(Source::Codex, &source);
    let cursor = Store::open(&db).unwrap().cursor(&key).unwrap().unwrap();
    assert!(
        cursor.state.len() > 4 * 1024 * 1024,
        "{} bytes",
        cursor.state.len()
    );
    fs::rename(&source, root.join("offline")).unwrap();
    append(&root.join("copy.jsonl"), &replica_rows(12));
    for rewrite in [false, true] {
        if rewrite {
            replace(&root.join("copy.jsonl"), &[start(Some("openai"))]);
        }
        crate::store::ResponseIndex::take_decodes();
        crate::store::ResponseIndex::take_high_water();
        assert_eq!(scan(&db, root), expected);
        let decoded = crate::store::ResponseIndex::take_decodes();
        let (retained, spilled) = crate::store::ResponseIndex::take_high_water();
        eprintln!(
            "{} bytes, rewrite={rewrite}, {decoded} decodes, {retained} cache budget, {spilled} spilled",
            cursor.state.len()
        );
        assert!(decoded <= if rewrite { 3 } else { 2 }, "{decoded} decodes");
        assert!(retained <= 4 * 1024 * 1024);
        assert!(spilled >= 4 * 1024 * 1024);
    }
    assert_eq!(
        Store::open(&db).unwrap().cursor(&key).unwrap(),
        Some(cursor)
    );
}
