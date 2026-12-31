use super::*;

#[test]
fn gemini_snapshot_preserves_skips_when_reusing_a_verified_document() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-snapshot.json");
    let mut store = Store::open(&work.path().join("usage.db")).unwrap();
    std::fs::write(
        &path,
        r#"{"messages":[{"type":"gemini","tokens":{"input":1}}]}"#,
    )
    .unwrap();
    let first = collect(Source::Gemini, &path, &mut store);
    assert_eq!(first.skipped, 1);
    let again = collect(Source::Gemini, &path, &mut store);
    assert_eq!(again.skipped, 0);
    assert!(again.reused_skips);
    std::fs::write(&path, r#"{"messages":[]}"#).unwrap();
    assert!(collect(Source::Gemini, &path, &mut store).clean());
}

#[test]
fn gemini_deduplicates_json_snapshots_and_jsonl_updates() {
    let work = tempfile::tempdir().unwrap();
    let chats = work.path().join("合成 Gemini/chats");
    std::fs::create_dir_all(&chats).unwrap();
    let mut message = json!({
        "id":"shared-message","type":"gemini","timestamp":"2026-07-04T11:00:00Z",
        "model":"models/gemini-2.5-flash",
        "content":"synthetic text",
        "tokens":{"input":100,"cached":70,"output":11,"thoughts":9,"tool":6}
    });
    let snapshot_file = chats.join("session-snapshot.json");
    std::fs::write(
        &snapshot_file,
        json!({"sessionId":"sample","messages":[message.clone()]}).to_string(),
    )
    .unwrap();
    let stream = chats.join("session-live.jsonl");
    let mut updated = message.clone();
    updated["tokens"]["input"] = 90.into();
    let checkpoint = json!({"$set":{"messages":[message.clone()]}});
    std::fs::write(&stream, format!("{checkpoint}\n{updated}\n")).unwrap();
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let first = collect(Source::Gemini, &chats, &mut store);
    assert_eq!((first.files, first.skipped, first.io_errors), (2, 0, 0));
    let summary = report(&store, Source::Gemini);
    // Input contains the 70 cached and 6 tool tokens. Thoughts are output.
    assert_eq!(
        (
            summary.totals.records,
            summary.totals.fresh_input,
            summary.totals.output,
            summary.totals.total
        ),
        (1, Some(26), Some(20), Some(116))
    );
    assert_eq!(summary.models[0].name, "gemini-2.5-flash");
    assert_eq!(collect(Source::Gemini, &chats, &mut store).changes, 0);

    // A copied JSON snapshot can look newer on disk without changing its messages.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&snapshot_file)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)),
        )
        .unwrap();
    assert_eq!(collect(Source::Gemini, &chats, &mut store).changes, 0);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(116));

    message["id"] = "another-call".into();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&stream)
        .unwrap();
    write!(file, "{message}").unwrap();
    file.flush().unwrap();
    collect(Source::Gemini, &chats, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.records, 1);
    writeln!(file).unwrap();
    drop(file);
    collect(Source::Gemini, &chats, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(242));
}

#[test]
fn gemini_touching_a_stale_jsonl_copy_keeps_the_newer_message() {
    use std::fs::{self, FileTimes, OpenOptions};
    use std::time::{Duration, SystemTime};

    for replay in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let old = work.path().join("session-stale.jsonl");
        let new = work.path().join("session-current.jsonl");
        let database = work.path().join("litetoken.sqlite3");
        let stale = json!({
            "id":"shared","type":"gemini","timestamp":"2026-07-04T11:00:00Z",
            "model":"gemini-2.5-flash","tokens":{"input":100,"output":10}
        });
        let mut current = stale.clone();
        current["tokens"]["input"] = json!(10);
        let base = SystemTime::now() - Duration::from_secs(60);
        let set_modified = |path: &Path, seconds| {
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(base + Duration::from_secs(seconds)))
                .unwrap();
        };
        fs::write(&old, format!("{stale}\n")).unwrap();
        fs::write(&new, format!("{current}\n")).unwrap();
        set_modified(&old, 1);
        set_modified(&new, 2);
        {
            let mut store = Store::open(&database).unwrap();
            collect(Source::Gemini, &old, &mut store);
            collect(Source::Gemini, &new, &mut store);
            assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
        }
        if replay {
            Connection::open(&database)
                .unwrap()
                .execute_batch("DELETE FROM sync_cursors;")
                .unwrap();
        }
        set_modified(&old, 120);
        let mut store = Store::open(&database).unwrap();
        assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 0);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));

        // A changed file can still contain the same outdated message.
        let mut distinct = current.clone();
        distinct["id"] = json!("new-message");
        fs::write(&old, format!("\n{stale}\n{distinct}\n")).unwrap();
        set_modified(&old, 130);
        assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 1);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(40));
    }
}

#[test]
fn gemini_append_reuses_the_committed_prefix() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("追加 usage.jsonl");
    let database = work.path().join("litetoken.sqlite3");
    let row = |id| {
        json!({
            "id":format!("sample-{id}"),"type":"gemini","timestamp":"2026-07-04T11:00:00Z",
            "model":"gemini-2.5-flash","tokens":{"input":10,"output":2}
        })
    };
    let mut data = String::from("invalid\n");
    for id in 0..1024 {
        data.push_str(&format!("{}\n", row(id)));
    }
    std::fs::write(&path, data).unwrap();
    {
        let mut store = Store::open(&database).unwrap();
        let stats = collect(Source::Gemini, &path, &mut store);
        assert_eq!((stats.changes, stats.skipped), (1024, 1));
    }
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    write!(log, "{}", row(1024)).unwrap();
    log.flush().unwrap();
    let mut store = Store::open(&database).unwrap();
    let partial = collect(Source::Gemini, &path, &mut store);
    assert_eq!((partial.changes, partial.skipped), (0, 0));
    writeln!(log).unwrap();
    drop(log);
    let appended = collect(Source::Gemini, &path, &mut store);
    assert_eq!((appended.changes, appended.skipped), (1, 0));
    assert_eq!(report(&store, Source::Gemini).totals.records, 1025);
}

#[test]
fn gemini_replay_compares_only_the_final_message_across_batches_and_checkpoints() {
    use std::fs::{self, FileTimes, OpenOptions};
    use std::time::{Duration, SystemTime};

    let work = tempfile::tempdir().unwrap();
    let old = work.path().join("session-snapshot.jsonl");
    let current = work.path().join("session-new.jsonl");
    let database = work.path().join("litetoken.sqlite3");
    let write = |path: &Path, data: &str, seconds: u64| {
        fs::write(path, data).unwrap();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_781_000_000 + seconds),
            ))
            .unwrap();
    };
    let initial = gemini_message("shared", 70);
    let final_value = gemini_message("shared", 100);
    let history = format!("{initial}\n").repeat(BATCH_EVENTS)
        + &format!("{}\n", json!({"$set":{"messages":[final_value]}}));
    write(&old, &history, 1);
    write(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
    {
        let mut store = Store::open(&database).unwrap();
        assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 1);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(110));
        collect(Source::Gemini, &current, &mut store);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    }

    let mut store = Store::open(&database).unwrap();
    write(&old, &format!("\n{history}"), 3);
    assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 0);
    assert_eq!(collect(Source::Gemini, &current, &mut store).changes, 0);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    write(
        &old,
        &format!("\n{history}{}\n", gemini_message("shared", 5)),
        4,
    );
    assert_eq!(collect(Source::Gemini, &old, &mut store).changes, 1);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(15));
}

#[test]
fn gemini_malformed_documents_and_checkpoints_never_publish_partial_messages() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-snapshot.json");
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let token = gemini_message("partial", 100);
    let key = file_key(Source::Gemini, &path);
    let many = vec![token.clone(); BATCH_EVENTS + 1];
    let document = json!({"messages":many});
    for broken in [
        format!("{{\"messages\":[{token},"),
        format!("{document} trailing"),
    ] {
        std::fs::write(&path, broken).unwrap();
        let stats = collect(Source::Gemini, &path, &mut store);
        assert_eq!((stats.changes, stats.skipped), (0, 1));
        assert_eq!(store.cursor(&key).unwrap(), None);
        assert_eq!(report(&store, Source::Gemini).totals.records, 0);
    }
    std::fs::write(&path, r#"{"messages":[]}"#).unwrap();
    collect(Source::Gemini, &path, &mut store);
    let saved = store.cursor(&key).unwrap().unwrap();
    assert_eq!(report(&store, Source::Gemini).totals.records, 0);

    let checkpoint = json!({"$set":{"messages":[token,{"tokens":false}]}});
    let stream = work.path().join("session-live.jsonl");
    std::fs::write(
        &stream,
        format!("{checkpoint}\n{}\n", gemini_message("valid", 1)),
    )
    .unwrap();
    let stats = collect(Source::Gemini, &stream, &mut store);
    assert_eq!((stats.changes, stats.skipped), (1, 1));
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(11));

    std::fs::write(&path, format!("{document} trailing")).unwrap();
    collect(Source::Gemini, &path, &mut store);
    assert_eq!(store.cursor(&key).unwrap(), Some(saved));
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(11));
    std::fs::write(&path, document.to_string()).unwrap();
    collect(Source::Gemini, &path, &mut store);
    assert_eq!(report(&store, Source::Gemini).totals.total, Some(121));
}

#[test]
fn gemini_snapshot_changed_during_import_rolls_back_every_batch() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-修改 测试.json");
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let many = (0..=BATCH_EVENTS)
        .map(|n| gemini_message(&n.to_string(), 1))
        .collect::<Vec<_>>();
    let original = json!({"messages":many}).to_string();
    std::fs::write(&path, &original).unwrap();
    let timestamp = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut rewritten = false;
    let mut stats = SourceStats::default();
    sync(
        Source::Gemini,
        path.to_str().unwrap(),
        &mut store,
        &mut stats,
        &mut |_| {
            if !rewritten {
                // A same-size edit after the message was parsed, outside the head/tail guards.
                let updated = original.replace("\"id\":\"123\"", "\"id\":\"abc\"");
                assert_ne!(original, updated);
                std::fs::write(&path, updated).unwrap();
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(timestamp)
                    .unwrap();
                rewritten = true;
            }
        },
    )
    .unwrap();
    assert!(rewritten);
    assert_eq!((stats.changes, stats.io_errors), (0, 1));
    assert_eq!(
        store.cursor(&file_key(Source::Gemini, &path)).unwrap(),
        None
    );
    assert_eq!(report(&store, Source::Gemini).totals.records, 0);
    assert_eq!(
        collect(Source::Gemini, &path, &mut store).changes,
        BATCH_EVENTS + 1
    );
}

#[test]
fn gemini_inflight_append_requires_the_previously_read_bytes_to_match() {
    use std::fs;

    for rewrite in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("追加 usage.jsonl");
        let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
        let initial = format!("{}\n", gemini_message("first", 1)).repeat(BATCH_EVENTS);
        fs::write(&path, &initial).unwrap();
        let mut changed = false;
        let mut stats = SourceStats::default();
        sync(
            Source::Gemini,
            path.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {
                if !changed {
                    if rewrite {
                        fs::write(&path, initial.replace("first", "other")).unwrap();
                    }
                    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
                    writeln!(log, "{}", gemini_message("second", 2)).unwrap();
                    changed = true;
                }
            },
        )
        .unwrap();
        assert!(changed);
        let cursor = store
            .cursor(&jsonl_key(
                Source::Gemini,
                &path,
                file_id(&File::open(&path).unwrap()).as_deref(),
            ))
            .unwrap();
        if rewrite {
            assert_eq!((stats.changes, stats.io_errors), (0, 1));
            assert!(cursor.is_none());
            assert_eq!(report(&store, Source::Gemini).totals.records, 0);
        } else {
            assert_eq!((stats.changes, stats.io_errors), (1, 0));
            assert_eq!(cursor.unwrap().offset, initial.len() as u64);
            assert_eq!(report(&store, Source::Gemini).totals.total, Some(11));
        }
        collect(Source::Gemini, &path, &mut store);
        let totals = report(&store, Source::Gemini).totals;
        assert_eq!((totals.records, totals.total), (2, Some(23)));
    }
}

#[test]
fn gemini_missing_model_has_the_same_price_in_full_incremental_and_checkpoint_imports() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("session-合成 消息.jsonl");
    let mut first = gemini_message("shared", 1);
    first["model"] = json!("gemini-2.5-flash-lite");
    let mut last = gemini_message("shared", 10);
    last.as_object_mut().unwrap().remove("model");
    let full = format!("{first}\n{last}\n");
    let checkpoint = json!({"$set":{"messages":[first,last]}});
    let mut expected = None;
    for (index, text) in [full.clone(), full, format!("{checkpoint}\n")]
        .into_iter()
        .enumerate()
    {
        let mut store = Store::open(&root.path().join(format!("usage-{index}.db"))).unwrap();
        if index == 0 {
            write_at(&file, &format!("{first}\n"), 1);
            collect(Source::Gemini, &file, &mut store);
        }
        write_at(&file, &text, 2);
        collect(Source::Gemini, &file, &mut store);
        let result = report(&store, Source::Gemini);
        assert_eq!(result.totals.total, Some(20));
        assert_eq!(result.models[0].name, "gemini-2.5-flash-lite");
        assert!(result.totals.estimated_usd.is_some());
        assert_eq!(expected.get_or_insert_with(|| result.clone()), &result);
        let current = root.path().join("session-current.jsonl");
        write_at(&current, &format!("{}\n", gemini_message("shared", 40)), 3);
        collect(Source::Gemini, &current, &mut store);
        write_at(&file, &format!("\n{text}"), 4);
        assert_eq!(collect(Source::Gemini, &file, &mut store).changes, 0);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(50));
    }
}

#[test]
fn gemini_moved_stale_file_keeps_prior_observations_after_append_and_rewrite() {
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("session-snapshot.jsonl");
    let current = root.path().join("session-current.jsonl");
    let moved = root.path().join("session-已移动 文件.jsonl");
    let database = root.path().join("litetoken.sqlite3");
    let stale = format!(
        "{}\n{}\n",
        gemini_message("shared", 70),
        gemini_message("shared", 100)
    );
    write_at(&old, &stale, 1);
    if file_id(&File::open(&old).unwrap()).is_none() {
        return;
    }
    write_at(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
    {
        let mut store = Store::open(&database).unwrap();
        collect(Source::Gemini, &old, &mut store);
        collect(Source::Gemini, &current, &mut store);
        assert_eq!(report(&store, Source::Gemini).totals.total, Some(20));
    }
    fs::rename(&old, &moved).unwrap();
    let appended = format!("{stale}{}\n", gemini_message("distinct", 5));
    for (n, text) in [appended.clone(), format!("\n{appended}")]
        .into_iter()
        .enumerate()
    {
        write_at(&moved, &text, 3 + n as u64);
        let mut store = Store::open(&database).unwrap();
        collect(Source::Gemini, &moved, &mut store);
        collect(Source::Gemini, &current, &mut store);
        let totals = report(&store, Source::Gemini).totals;
        assert_eq!((totals.records, totals.total), (2, Some(35)));
    }
}

#[test]
fn gemini_same_stamp_interior_edits_invalidate_the_saved_projection() {
    let root = tempfile::tempdir().unwrap();
    for ext in ["jsonl", "json"] {
        let mut store = Store::open(&root.path().join(format!("usage-{ext}.db"))).unwrap();
        let path = root.path().join(format!("session-interior.{ext}"));
        let a = gemini_message("first", 10);
        let b = gemini_message("last", 10);
        let gap = " ".repeat(1400);
        for input in [10, 20] {
            let middle = gemini_message("middle", input);
            let text = if ext == "jsonl" {
                format!("{a}\n{gap}{middle}\n{gap}{b}\n")
            } else {
                format!("{{\"messages\":[{a},{gap}{middle},{gap}{b}]}}")
            };
            write_at(&path, &text, 1);
            collect(Source::Gemini, &path, &mut store);
            assert_eq!(
                report(&store, Source::Gemini).totals.total,
                Some(50 + input)
            );
        }
    }
}

#[test]
fn gemini_skips_the_whole_checkpoint_when_a_usage_record_is_invalid() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("session-broken.jsonl");
    for (field, value) in [
        ("id", json!("")),
        ("timestamp", json!("broken")),
        ("tokens", json!({"input":2,"cached":10})),
    ] {
        let mut store = Store::open(&work.path().join(format!("{field}.db"))).unwrap();
        let mut bad = gemini_message("broken", 1);
        bad[field] = value;
        let checkpoint = json!({"$set":{"messages":[gemini_message("partial",1), bad]}});
        let next = gemini_message("good", 5);
        write_at(&path, &format!("{checkpoint}\n{next}\n"), 1);
        let stats = collect(Source::Gemini, &path, &mut store);
        let totals = report(&store, Source::Gemini).totals;
        assert_eq!(
            (stats.skipped, totals.records, totals.total),
            (1, 1, Some(15))
        );
    }
}

#[test]
fn gemini_path_evidence_survives_atomic_replacement_and_in_place_rewrite() {
    for rewrite in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let db = work.path().join("litetoken.sqlite3");
        let old = work.path().join("session-snapshot.jsonl");
        let current = work.path().join("session-current.jsonl");
        let stale = gemini_message("shared", 100);
        write_at(&old, &format!("{stale}\n"), 1);
        write_at(&current, &format!("{}\n", gemini_message("shared", 10)), 2);
        let source = Source::Gemini;
        {
            let mut store = Store::open(&db).unwrap();
            collect(source, &old, &mut store);
            collect(source, &current, &mut store);
        }
        if rewrite {
            write_at(
                &old,
                &format!("\n{stale}\n{}\n", gemini_message("added", 5)),
                3,
            );
        } else {
            let tmp = work.path().join("replace.tmp");
            write_at(
                &tmp,
                &format!("{stale}\n{}\n", gemini_message("added", 5)),
                3,
            );
            std::fs::rename(tmp, &old).unwrap();
        }
        let mut store = Store::open(&db).unwrap();
        collect(source, &old, &mut store);
        collect(source, &current, &mut store);
        let totals = report(&store, source).totals;
        assert_eq!((totals.records, totals.total), (2, Some(35)));
    }
}

#[test]
fn gemini_moved_copy_does_not_inherit_the_replacement_files_revisions() {
    for replace_first in [true, false] {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("session-a.jsonl");
        let moved = work.path().join("session-b.jsonl");
        let db = work.path().join("litetoken.sqlite3");
        let stale = gemini_message("shared", 100);
        write_at(&path, &format!("{stale}\n"), 1);
        if file_id(&File::open(&path).unwrap()).is_none() {
            return;
        }
        let source = Source::Gemini;
        {
            let mut store = Store::open(&db).unwrap();
            collect(source, &path, &mut store);
        }
        std::fs::rename(&path, &moved).unwrap();
        write_at(&path, &format!("{}\n", gemini_message("shared", 10)), 2);
        write_at(&moved, &format!("\n{stale}\n"), 3);
        let order = if replace_first {
            [&path, &moved]
        } else {
            [&moved, &path]
        };
        for file in order {
            let mut store = Store::open(&db).unwrap();
            collect(source, file, &mut store);
        }
        let mut store = Store::open(&db).unwrap();
        collect(source, work.path(), &mut store);
        let totals = report(&store, source).totals;
        assert_eq!((totals.records, totals.total), (1, Some(20)));
    }
}
