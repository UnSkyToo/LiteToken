use super::*;
use std::cell::Cell;

thread_local! {
    // Count successful reads through Fingerprint, including parsing. The
    // independent 1 KiB head/tail probes aren't part of the full digest.
    static FINGERPRINT_BYTES: Cell<u64> = const { Cell::new(0) };
    static MISSING_STAMP: Cell<bool> = const { Cell::new(false) };
}

pub(in crate::collect::native) fn change_stamp(file: &File) -> Option<String> {
    if MISSING_STAMP.get() {
        return None;
    }
    crate::collect::change::stamp(file)
}

pub(in crate::collect::native) fn record_bytes(count: u64) {
    FINGERPRINT_BYTES.set(FINGERPRINT_BYTES.get() + count);
}

#[test]
fn stable_files_skip_full_hashes_after_restart_and_reverify_missing_stamps() {
    let padding = " ".repeat(1024 * 1024);
    let messages = json!({"messages":[gemini_message("one", 10)]});
    let checkpoint = json!({"$set":messages});
    for (source, name, text, prefix) in [
        (
            Source::Gemini,
            "旧 会话.json",
            format!("{padding}{messages}"),
            "",
        ),
        (
            Source::Gemini,
            "新 会话.jsonl",
            format!("{padding}{checkpoint}\n"),
            JSONL_V1,
        ),
        (
            Source::Antigravity,
            "模型 切换.jsonl",
            format!("{padding}{}", anonymous_step(1)),
            ANTIGRAVITY_STATE,
        ),
    ] {
        let work = tempfile::tempdir().unwrap();
        let db = work.path().join("usage.db");
        let path = work.path().join(name);
        write_at(&path, &text, 1);
        let file = File::open(&path).unwrap();
        let trusted = change_stamp(&file).is_some();
        let key = if prefix.is_empty() {
            file_key(source, &path)
        } else {
            jsonl_key(source, &path, file_id(&file).as_deref())
        };
        let scan = |changes| {
            let mut store = Store::open(&db).unwrap();
            FINGERPRINT_BYTES.set(0);
            let stats = collect(source, &path, &mut store);
            assert_eq!(
                (stats.changes, stats.io_errors, stats.skipped),
                (changes, 0, 0)
            );
            FINGERPRINT_BYTES.get()
        };
        let cold = scan(1);
        let warm = scan(0);
        let length = text.len() as u64;
        assert_eq!(cold, 2 * length);
        assert_eq!(warm, if trusted { 0 } else { length });
        // A file with a missing change marker must still verify its saved prefix.
        {
            let mut store = Store::open(&db).unwrap();
            let mut cursor = store.cursor(&key).unwrap().unwrap();
            let mut json: serde_json::Value =
                serde_json::from_str(cursor.state.strip_prefix(prefix).unwrap()).unwrap();
            assert_eq!(
                json.as_object_mut().unwrap().remove("change").is_some(),
                trusted
            );
            cursor.state = format!("{prefix}{json}");
            store.apply_batch(&key, &cursor, &[]).unwrap();
        }
        let recheck = scan(0);
        assert_eq!(recheck, length);
        let repeat = scan(0);
        assert_eq!(repeat, warm);
        eprintln!(
            "{name}: size={length}, fingerprint bytes cold={cold}, warm={warm}, recheck={recheck}, repeat={repeat}"
        );
    }
}

#[test]
fn legacy_native_prefixes_keep_skips_without_recounting_them() {
    for (source, name, prefix, text) in [
        (
            Source::Gemini,
            "合成.json",
            "",
            r#"{"messages":[{"type":"gemini","tokens":{"input":1}}]}"#,
        ),
        (Source::Gemini, "合成.jsonl", JSONL_V1, "{bad}\n"),
        (
            Source::Antigravity,
            "合成.jsonl",
            ANTIGRAVITY_STATE,
            "{bad}\n",
        ),
    ] {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join(name);
        let mut store = Store::open(&work.path().join("usage.db")).unwrap();
        write_at(&path, text, 1);
        let key = if prefix.is_empty() {
            file_key(source, &path)
        } else {
            jsonl_key(
                source,
                &path,
                file_id(&File::open(&path).unwrap()).as_deref(),
            )
        };
        assert_eq!(collect(source, &path, &mut store).skipped, 1);
        let mut cursor = store.cursor(&key).unwrap().unwrap();
        let mut json: serde_json::Value =
            serde_json::from_str(cursor.state.strip_prefix(prefix).unwrap()).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("prefix_skipped")
            .unwrap();
        cursor.state = format!("{prefix}{json}");
        store.apply_batch(&key, &cursor, &[]).unwrap();
        let stats = collect(source, &path, &mut store);
        assert_eq!(
            (stats.changes, stats.skipped, stats.io_errors),
            (0, 0, 0),
            "{source:?} {name}"
        );
        assert!(stats.reused_skips, "{source:?} {name}");
        assert!(
            store
                .cursor(&key)
                .unwrap()
                .unwrap()
                .state
                .contains("\"prefix_skipped\":true")
        );
    }
}

#[test]
fn manual_and_expired_checks_reread_even_when_the_os_marker_matches() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.db");
    let path = dir.path().join("silent.jsonl");
    let mut store = Store::open(&db).unwrap();
    let padding = " ".repeat(2048);
    let log = |input| format!("{padding}{}{padding}\n", gemini_message("one", input));
    write_at(&path, &log(10), 1);
    assert_eq!(collect(Source::Gemini, &path, &mut store).changes, 1);
    for (input, manual) in [(20, true), (30, false)] {
        write_at(&path, &log(input), 1);
        let file = File::open(&path).unwrap();
        let key = jsonl_key(Source::Gemini, &path, file_id(&file).as_deref());
        let mut cursor = store.cursor(&key).unwrap().unwrap();
        let mut state: LogState =
            serde_json::from_str(cursor.state.strip_prefix(JSONL_V1).unwrap()).unwrap();
        // Simulate a mapped edit that changed neither the USN nor the two
        // guard blocks. Keep the previous digest as the only content proof.
        state.change = change_stamp(&file).map(|s| {
            if manual {
                crate::collect::change::verified(&s)
            } else {
                format!("0@{s}")
            }
        });
        cursor.state = format!("{JSONL_V1}{}", serde_json::to_string(&state).unwrap());
        store.apply_batch(&key, &cursor, &[]).unwrap();
        let mut stats = SourceStats {
            verify_contents: manual,
            ..SourceStats::default()
        };
        FINGERPRINT_BYTES.set(0);
        sync(
            Source::Gemini,
            path.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((stats.changes, stats.io_errors), (1, 0));
        assert!(FINGERPRINT_BYTES.get() >= cursor.offset);
        assert_eq!(
            report(&store, Source::Gemini).totals.total,
            Some(input + 10)
        );
    }
}

#[test]
fn unavailable_stamps_always_recheck_the_full_prefix_even_with_matching_edges() {
    let work = tempfile::tempdir().unwrap();
    let padding = " ".repeat(2048);
    let message = gemini_message("one", 10);
    let document = json!({"messages":[message]});
    let step = anonymous_step(1);
    for (source, name, row) in [
        (Source::Gemini, "one.json", document.to_string()),
        (Source::Gemini, "two.jsonl", message.to_string()),
        (
            Source::Antigravity,
            "three.jsonl",
            step.trim_end().to_owned(),
        ),
    ] {
        let path = work.path().join(name);
        let mut store = Store::open(&path.with_extension("db")).unwrap();
        let text = format!("{padding}{row}{padding}\n");
        let updated = text
            .replace("\"input\":10", "\"input\":11")
            .replace("\"input_tokens\":8", "\"input_tokens\":7");
        assert_ne!(text, updated);
        write_at(&path, &text, 1);
        assert_eq!(collect(source, &path, &mut store).changes, 1);
        MISSING_STAMP.set(true);
        // First the persisted stamp is present, then both are absent.
        for (data, changes) in [(&updated, 1), (&updated, 0), (&text, 1)] {
            write_at(&path, data, 1);
            FINGERPRINT_BYTES.set(0);
            let stats = collect(source, &path, &mut store);
            assert_eq!((stats.io_errors, stats.changes), (0, changes));
            assert!(FINGERPRINT_BYTES.get() >= text.len() as u64);
        }
        MISSING_STAMP.set(false);
    }
}

#[test]
fn a_newline_inside_the_uncommitted_tail_is_not_a_cursor_only_update() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("追加 会话.jsonl");
    let mut store = Store::open(&work.path().join("usage.db")).unwrap();
    let padding = " ".repeat(2048);
    let first = gemini_message("one", 10);
    let second = gemini_message("two", 20);
    // Both snapshots have the same length, mtime, complete prefix and edges.
    for (separator, records) in [(' ', 1), ('\n', 2)] {
        let text = format!("{first}\n{padding}{second}{separator}{padding}");
        write_at(&path, &text, 1);
        let stats = collect(Source::Gemini, &path, &mut store);
        assert_eq!((stats.changes, stats.io_errors), (1, 0));
        assert_eq!(report(&store, Source::Gemini).totals.records, records);
    }
}

#[test]
fn antigravity_rescans_same_size_interior_edits_with_restored_mtime() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("transcript_full.jsonl");
    let mut store = Store::open(&work.path().join("usage.db")).unwrap();
    let padding = " ".repeat(4096);
    let text = format!("{padding}{}{padding}\n", anonymous_step(1));
    let updated = text.replace("\"input_tokens\":8", "\"input_tokens\":6");
    assert_ne!(text, updated);
    for (data, total) in [(text, 10), (updated, 8)] {
        write_at(&path, &data, 1);
        collect(Source::Antigravity, &path, &mut store);
        assert_eq!(
            report(&store, Source::Antigravity).totals.total,
            Some(total)
        );
    }
}

#[test]
fn concurrent_append_does_not_cache_a_stamp_for_the_shorter_prefix() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("正在 追加.jsonl");
    let mut store = Store::open(&work.path().join("usage.db")).unwrap();
    let initial = anonymous_step(1).repeat(BATCH_EVENTS);
    std::fs::write(&path, &initial).unwrap();
    let source = Source::Antigravity;
    let key = jsonl_key(
        source,
        &path,
        file_id(&File::open(&path).unwrap()).as_deref(),
    );
    let mut appended = false;
    let mut stats = SourceStats::default();
    sync(
        source,
        path.to_str().unwrap(),
        &mut store,
        &mut stats,
        &mut |_| {
            if !appended {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap();
                write!(file, "{}", anonymous_step(2)).unwrap();
                appended = true;
            }
        },
    )
    .unwrap();
    assert!(appended);
    assert_eq!(stats.io_errors, 0);
    let cursor = store.cursor(&key).unwrap().unwrap();
    assert_eq!(cursor.offset, initial.len() as u64);
    let state: LogState =
        serde_json::from_str(cursor.state.strip_prefix(ANTIGRAVITY_STATE).unwrap()).unwrap();
    assert_eq!(state.change, None);
    assert_eq!(collect(source, &path, &mut store).changes, 1);
    assert_eq!(report(&store, source).totals.total, Some(30));
}

#[test]
fn append_validates_one_whole_prefix_and_retries_a_coincident_middle_edit() {
    let work = tempfile::tempdir().unwrap();
    for source in [Source::Gemini, Source::Antigravity] {
        let path = work.path().join(format!("追加 验证 {}.jsonl", source.id()));
        let mut store = Store::open(&path.with_extension("db")).unwrap();
        let row = |n| {
            if source == Source::Gemini {
                format!("{}\n", gemini_message(&format!("m{n}"), 10))
            } else {
                anonymous_step(n)
            }
        };
        let padding = " ".repeat(128 * 1024);
        let initial = format!("{padding}\n{}{padding}\n", row(1));
        write_at(&path, &initial, 1);
        assert_eq!(collect(source, &path, &mut store).changes, 1);
        let appended = initial + &row(2);
        write_at(&path, &appended, 2);
        FINGERPRINT_BYTES.set(0);
        let stats = collect(source, &path, &mut store);
        assert_eq!((stats.changes, stats.io_errors), (1, 0));
        assert_eq!(
            FINGERPRINT_BYTES.get(),
            (appended.len() + row(2).len()) as u64
        );
        let changed = appended
            .replacen("\"input\":10", "\"input\":11", 1)
            .replacen("\"input_tokens\":8", "\"input_tokens\":9", 1);
        assert_ne!(changed, appended);
        write_at(&path, &(changed + &row(3)), 3);
        let stats = collect(source, &path, &mut store);
        assert_eq!(stats.io_errors, 0);
        let totals = report(&store, source).totals;
        assert_eq!(totals.records, 3);
        assert_eq!(
            totals.input,
            Some(if source == Source::Gemini { 31 } else { 55 })
        );
    }
}

#[test]
fn large_native_parse_has_no_writer_lock_until_verified_publication() {
    for source in [Source::Gemini, Source::Antigravity] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("写入 期间.jsonl");
        let db = dir.path().join("usage.db");
        let mut store = Store::open(&db).unwrap();
        let witness = Connection::open(&db).unwrap();
        witness.busy_timeout(std::time::Duration::ZERO).unwrap();
        let line = if source == Source::Gemini {
            format!("{}\n", gemini_message("same", 10))
        } else {
            anonymous_step(1)
        };
        std::fs::write(&path, line.repeat(BATCH_EVENTS + 1)).unwrap();
        let mut calls = 0;
        let mut stats = SourceStats::default();
        sync(
            source,
            path.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {
                if calls == 0 {
                    witness.execute_batch("BEGIN IMMEDIATE;ROLLBACK").unwrap();
                    assert_eq!(
                        witness
                            .query_row("SELECT count(*) FROM usage_events", [], |r| r
                                .get::<_, i64>(0))
                            .unwrap(),
                        0
                    );
                }
                calls += 1;
            },
        )
        .unwrap();
        assert!(calls >= 2);
        assert_eq!(stats.io_errors, 0);
        assert_eq!(report(&store, source).totals.records, 1);
    }
}
