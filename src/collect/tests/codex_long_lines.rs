use super::*;
use std::fmt::Write as _;

fn write_log(path: &Path, text: &str) {
    if path.extension().unwrap() == "zst" {
        fs::write(path, archive(text.as_bytes())).unwrap();
    } else {
        fs::write(path, text).unwrap();
    }
}

#[test]
fn oversized_codex_metadata_is_quiet_between_usage_records() {
    let body = "x".repeat(MAX_LINE);
    let input = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        codex(1, 10),
        format_args!(r#"{{"type":"compacted","payload":{{"message":"{body}"}}}}"#),
        format_args!(r#"{{"payload":{{"output":"{body}"}},"type":"response_item"}}"#),
        format_args!(
            r#"{{"type":"event_msg","payload":{{"item":{{"text":"{body}"}},"type":"item_completed"}}}}"#
        ),
        codex(2, 20)
    );
    for name in ["合成 超长.jsonl", "合成 超长.jsonl.zst"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        write_log(&path, &input);
        let paths = codex_paths(dir.path(), &path);
        let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!((stats[1].skipped, stats[1].io_errors), (0, 0), "{name}");
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (2, Some(44)), "{name}");
        assert_eq!(
            store
                .cursor(&file_key(Source::Codex, &path))
                .unwrap()
                .unwrap()
                .offset,
            input.len() as u64
        );
    }
}

#[test]
fn old_codex_skip_flags_are_reviewed_once_without_republishing_usage() {
    let body = "中文".repeat(MAX_LINE / 6 + 1);
    for name in ["旧 日志.jsonl", "旧 日志.jsonl.zst"] {
        for broken in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("usage.db");
            let path = dir.path().join(name);
            let paths = codex_paths(dir.path(), &path);
            let input = format!(
                "{}\n{{\"type\":\"response_item\",\"payload\":{{\"output\":\"{body}\"}}}}\n{}",
                codex(1, 10),
                if broken { "{bad}\n" } else { "" }
            );
            write_log(&path, &input);
            let key = file_key(Source::Codex, &path);
            let mut store = Store::open(&db).unwrap();
            let first = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(first[1].skipped, u64::from(broken), "{name}");
            let prefix = rollout_cursor_prefix(Source::Codex);
            let json = |cursor: &Cursor| -> serde_json::Value {
                serde_json::from_str(cursor.state.strip_prefix(prefix).unwrap()).unwrap()
            };
            let mut cursor = store.cursor(&key).unwrap().unwrap();
            let mut old = json(&cursor);
            old["prefix_skipped"] = true.into();
            old.as_object_mut().unwrap().remove("codex_skips_checked");
            cursor.state = format!("{prefix}{old}");
            store.apply_batch(&key, &cursor, &[]).unwrap();
            let report = store.report(&Query::default()).unwrap();
            let version = store.recovery_version().unwrap();
            drop(store);
            for full in [false, false, true] {
                let mut store = Store::open(&db).unwrap();
                let stats =
                    synchronize_with_verification(&mut store, &paths, full, |_, _| {}).unwrap();
                let row = &stats[1];
                assert_eq!(
                    (row.skipped, row.io_errors, row.changes, row.reused_skips),
                    (0, 0, 0, broken),
                    "{name} {full}"
                );
                assert_eq!(store.report(&Query::default()).unwrap(), report);
                assert_eq!(store.recovery_version().unwrap(), version);
                let next = store.cursor(&key).unwrap().unwrap();
                assert_eq!(next.offset, cursor.offset);
                assert_eq!(next.guard, cursor.guard);
                assert_eq!(
                    checked_rollout_cursor(Source::Codex, &next).unwrap().1,
                    Some(broken)
                );
                let state = json(&next);
                assert_eq!(state["prefix_skipped"], broken);
                assert_eq!(state["verified"]["responses"], old["verified"]["responses"]);
            }
        }
    }
}

#[test]
fn oversized_codex_skips_stay_conservative_and_wait_for_the_newline() {
    let body = "x".repeat(MAX_LINE);
    let cases = [
        r#""type":"token_usage_record""#,
        r#""type":"session_meta""#,
        r#""type":"turn_context""#,
        r#""type":"event_msg","payload":{"type":"thread_settings_applied"}"#,
        r#""type":"event_msg","payload":{"type":"unknown","text":"\"type\":\"item_completed\""}"#,
        r#""type":"event_msg","payload":["item_completed"]"#,
        r#""type":"response_item","payload":{"type":"token_count"}"#,
        r#""type":"event_msg","payload":{"type":"token_count","item":{"type":"item_completed"}}"#,
        r#""type":"event_msg","payload":{"item":{"type":"item_completed"}}"#,
        r#""type":"event_msg","payload":{"type":"item_completed","type":"token_count"}"#,
        r#""type":"unknown","nested":{"type":"response_item"}"#,
        r#""type":"response_item","type":"token_usage_record""#,
        r#""type":"compacted","bad":]"#,
    ];
    let mut input = String::new();
    // An unknown type still uses ordinary parsing at exactly MAX_LINE.
    let header = r#"{"type":"unknown","text":""#;
    let exact = format!("{header}{}\"}}\n", "x".repeat(MAX_LINE - header.len() - 3));
    assert_eq!(exact.len(), MAX_LINE);
    input.push_str(&exact);
    input.push(' ');
    input.push_str(&exact);
    for fields in cases {
        writeln!(input, r#"{{"text":"{body}",{fields}}}"#).unwrap();
    }
    let tail =
        format!(r#"{{"type":"event_msg","payload":{{"text":"{body}","type":"token_count"}}}}"#);
    let limit = input.len();
    input.push_str(&tail);
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("合成 日志.jsonl");
    let mut store = Store::open(&dir.path().join("usage.db")).unwrap();
    let paths = codex_paths(dir.path(), &log);
    write_log(&log, &input);
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[1].skipped, cases.len() as u64 + 1);
    let key = file_key(Source::Codex, &log);
    assert_eq!(store.cursor(&key).unwrap().unwrap().offset, limit as u64);
    fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(stats[1].skipped, 1);
    let claude = dir.path().join("其他 来源.jsonl");
    write_log(
        &claude,
        &format!("{{\"type\":\"compacted\",\"text\":\"{body}\"}}\n"),
    );
    let stats = synchronize(&mut store, &claude_paths(dir.path(), &claude), |_, _| {}).unwrap();
    assert_eq!(stats[0].skipped, 1);
}
