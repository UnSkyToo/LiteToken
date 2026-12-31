use super::*;

const HISTORICAL: (Option<&str>, u128) = (Some("gpt-5.4"), 2_500_015_000_000);
const REFERENCE: (Option<&str>, u128) = (None, 0);

fn report(root: &Path, expected: (Option<&str>, u128), case: &str) {
    assert_eq!(
        result(root),
        (expected.0.map(str::to_owned), 0, Some(expected.1)),
        "{case}"
    );
}

fn rows(ordinal: Option<u64>, input: u64, model: Option<&str>) -> [Value; 2] {
    let mut row = main_row(ordinal, model);
    row["payload"]["usage"]["input_tokens"] = json!(input);
    [start(Some("openai")), row]
}

fn seed(
    root: &Path,
    ordinal: Option<u64>,
    reverse: bool,
    third: Option<[Value; 2]>,
) -> [PathBuf; 3] {
    let small = root.join(if reverse { "b.jsonl" } else { "a.jsonl" });
    let full = root.join(if reverse { "a.jsonl" } else { "b.jsonl" });
    let c = root.join("c.jsonl");
    append(&small, &rows(ordinal, 1, Some("gpt-5.4")));
    scan(&root.join("usage.db"), root);
    append(&full, &rows(ordinal, 1_000_000, None));
    if let Some(extra) = third {
        append(&c, &extra);
    }
    scan(&root.join("usage.db"), root);
    use_legacy_prefixes(root);
    // The legacy writer kept the first name while merging larger counts.
    Connection::open(root.join("usage.db"))
        .unwrap()
        .execute(
            "UPDATE usage_events SET model='gpt-5.4' WHERE event_key='response:4:root:r'",
            [],
        )
        .unwrap();
    [small, full, c]
}

#[test]
fn legacy_price_requires_the_complete_original_sources() {
    for ordinal in [None, Some(7)] {
        for reverse in [false, true] {
            for away in [Some(0), Some(1), None] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let paths = seed(root, ordinal, reverse, None);
                let hidden = root.join("offline");
                let case = format!("ordinal={ordinal:?} reverse={reverse} away={away:?}");
                if let Some(i) = away {
                    fs::rename(&paths[i], &hidden).unwrap();
                    report(root, HISTORICAL, &format!("first {case}"));
                    fs::rename(&hidden, &paths[i]).unwrap();
                }
                report(root, REFERENCE, &format!("back {case}"));
                report(root, REFERENCE, &format!("repeat {case}"));
            }
        }
    }
}

#[test]
fn legacy_price_cannot_discard_an_offline_or_unverifiable_third_report() {
    for ordinal in [None, Some(7)] {
        for (third, expected) in [
            ("matching", HISTORICAL),
            ("partial", REFERENCE),
            ("changed", HISTORICAL),
            ("unrelated", REFERENCE),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let mut extra = rows(
                ordinal,
                if third == "partial" { 3 } else { 1_000_000 },
                Some("gpt-5.4"),
            );
            if third == "unrelated" {
                extra[1]["payload"]["response_id"] = json!("other");
            }
            let [small, _, c] = seed(root, ordinal, false, Some(extra));
            let hidden = root.join("offline");
            let hold = root.join("hold");
            fs::rename(&c, &hidden).unwrap();
            fs::rename(&small, &hold).unwrap();
            let case = format!("ordinal={ordinal:?} third={third}");
            let check = |expected: (Option<&str>, u128)| {
                let db = root.join("usage.db");
                let (_, conflicts) = scan(&db, root);
                let model: Option<String> = Connection::open(db)
                    .unwrap()
                    .query_row(
                        "SELECT model FROM usage_events WHERE event_key='response:4:root:r'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!((model.as_deref(), conflicts), (expected.0, 0), "{case}");
            };
            check(HISTORICAL);
            fs::rename(&hold, &small).unwrap();
            check(HISTORICAL);
            fs::rename(&hidden, &c).unwrap();
            if third == "changed" {
                replace(&c, &rows(ordinal, 5, Some("gpt-5.4")));
            }
            check(expected);
            check(expected);
        }
    }
}

#[test]
fn legacy_price_does_not_trust_a_new_small_report_as_the_old_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let [small, full, c] = seed(root, None, false, None);
    fs::rename(&small, root.join("offline")).unwrap();
    report(root, HISTORICAL, "first");
    append(&full, &rows(None, 1, Some("gpt-5.4")));
    report(root, HISTORICAL, "new suffix");
    append(&c, &rows(None, 1, Some("gpt-5.4")));
    report(root, HISTORICAL, "new copy");
    replace(&small, &rows(None, 2, Some("gpt-5.4")));
    report(root, HISTORICAL, "replaced file");
}

#[test]
fn legacy_price_requires_comparable_complete_counts_and_matching_time() {
    for (case, expected) in [
        ("output", REFERENCE),
        ("different-time", HISTORICAL),
        ("missing-output", HISTORICAL),
        ("conflicting-total", HISTORICAL),
        ("unrelated-model", HISTORICAL),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut small = rows(None, 1, Some("gpt-5.4"));
        let usage = &mut small[1]["payload"]["usage"];
        match case {
            "output" => {
                usage["input_tokens"] = json!(1_000_000);
                usage["output_tokens"] = json!(0);
            }
            "different-time" => small[1]["timestamp"] = json!("2026-12-02T03:00:00.100Z"),
            "missing-output" => usage["output_tokens"] = Value::Null,
            "conflicting-total" => usage["total_tokens"] = json!(100),
            "unrelated-model" => small[1]["payload"]["model"] = json!("gpt-5.5"),
            _ => unreachable!(),
        }
        let first = root.join("small.jsonl");
        append(&first, &small);
        append(&root.join("full.jsonl"), &rows(None, 1_000_000, None));
        scan(&root.join("usage.db"), root);
        use_legacy_prefixes(root);
        Connection::open(root.join("usage.db"))
            .unwrap()
            .execute("UPDATE usage_events SET model='gpt-5.4'", [])
            .unwrap();
        let offline = root.join("offline");
        fs::rename(&first, &offline).unwrap();
        report(root, HISTORICAL, case);
        fs::rename(&offline, &first).unwrap();
        report(root, expected, case);
    }
}

#[test]
fn legacy_price_cannot_use_a_rewritten_small_source_even_when_it_returns_first() {
    for ordinal in [None, Some(7)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let [small, full, _] = seed(root, ordinal, false, None);
        let hold = root.join("offline");
        fs::rename(&full, &hold).unwrap();
        replace(&small, &rows(ordinal, 2, Some("gpt-5.4")));
        report(root, HISTORICAL, "changed first");
        fs::rename(hold, &full).unwrap();
        report(root, HISTORICAL, "other verified prefix");
    }
}

#[test]
fn legacy_price_preserves_unowned_history_even_after_both_copies_return() {
    for reverse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        seed(root, None, reverse, None);
        Connection::open(root.join("usage.db"))
            .unwrap()
            .execute("DELETE FROM codex_event_origins", [])
            .unwrap();
        report(root, HISTORICAL, "missing ownership");
        report(root, HISTORICAL, "repeat");
    }
}

#[test]
fn verified_large_copy_can_supply_a_matching_snapshot_after_rejoining() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let [small, full, _] = seed(root, Some(7), true, None);
    let hold = root.join("offline");
    fs::rename(&small, &hold).unwrap();
    append(&full, &[price_hint("gpt-5.5")]);
    report(root, HISTORICAL, "unresolved history");
    fs::rename(hold, &small).unwrap();
    report(
        root,
        (Some("gpt-5.5"), 5_000_030_000_000),
        "matching snapshot",
    );
}
