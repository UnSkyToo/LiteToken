use std::io::Write;

use chrono::DateTime;
use rusqlite::Connection;
use serde_json::json;

use super::*;
use crate::domain::Query;
use crate::ingestion::scoped_key;

#[derive(Clone, Copy)]
struct Call {
    second: u8,
    model: &'static str,
    input: u64,
}

fn call(second: u8, input: u64) -> Call {
    Call {
        second,
        model: "gpt-5.4",
        input,
    }
}

impl Call {
    fn timestamp(self) -> String {
        format!("2026-12-02T03:00:{:02}Z", self.second)
    }

    fn row(self) -> serde_json::Value {
        json!({
            "type": "token_usage_record", "timestamp": self.timestamp(),
            "payload": {"model": self.model, "usage": {
                "input_tokens": self.input, "output_tokens": 0,
                "cached_input_tokens": 0
            }}
        })
    }
}

fn lines(calls: &[Call]) -> String {
    calls
        .iter()
        .map(|call| format!("{}\n", call.row()))
        .collect()
}

fn paths(path: &Path) -> SourcePaths {
    let missing = path.with_extension("no-fixture").display().to_string();
    SourcePaths {
        claude: missing.clone(),
        codex: path.display().to_string(),
        opencode: missing.clone(),
        gemini: missing.clone(),
        antigravity: missing,
    }
}

fn pack(path: &Path, text: &str) {
    fs::write(path, zstd::stream::encode_all(text.as_bytes(), 2).unwrap()).unwrap();
}

fn scope(path: &Path) -> String {
    format!("file-{}", file_key(Source::Codex, path))
}

fn separate_scope(path: &Path, content: &str) -> String {
    format!(
        "{}-{:016x}-{:x}",
        scope(path),
        hash_bytes(content.as_bytes()),
        content.len()
    )
}

fn file_events(scope: &str, calls: &[Call]) -> Vec<(String, Call)> {
    let mut offset = 0;
    calls
        .iter()
        .map(|&call| {
            let key = scoped_key("offset", scope, &offset.to_string());
            offset += lines(&[call]).len();
            (key, call)
        })
        .collect()
}

fn assert_events(store: &Store, database: &Path, evidence: &[(String, Call)]) {
    let mut expected: Vec<_> = evidence
        .iter()
        .map(|(key, call)| {
            let timestamp = DateTime::parse_from_rfc3339(&call.timestamp())
                .unwrap()
                .timestamp();
            (
                key.clone(),
                timestamp,
                Some(call.model.to_owned()),
                Some(call.input),
                Some(0),
                Some(call.input),
                Some(0),
                None::<u64>,
                None::<u64>,
            )
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    let reader =
        Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut query = reader
        .prepare(
            "SELECT event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                cache_read_tokens, cache_write_tokens, cache_write_extended_tokens
         FROM usage_events WHERE source = 'codex' ORDER BY event_key",
        )
        .unwrap();
    let actual: Vec<_> = query
        .query_map([], |row| {
            let count = |column| -> rusqlite::Result<Option<u64>> {
                Ok(row
                    .get::<_, Option<i64>>(column)?
                    .map(|encoded| (encoded as u64) ^ (1 << 63)))
            };
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                count(3)?,
                count(4)?,
                count(5)?,
                count(6)?,
                count(7)?,
                count(8)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(actual, expected);
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!(totals.records, evidence.len() as u64);
    assert_eq!(
        totals.total,
        Some(evidence.iter().map(|(_, call)| call.input).sum())
    );
}

#[test]
fn rotated_generation_matches_a_later_archive_and_keeps_independent_same_name_content() {
    for (arrives_late, replace_handle) in [(false, true), (true, true), (false, false)] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        let live = root.join("usage.jsonl");
        let archive = root.join("usage.jsonl.zst");
        let original = call(1, 10);
        let replacement = call(2, 20);
        let independent = call(3, 30);
        let prior = lines(&[original]);
        fs::write(&live, &prior).unwrap();
        let base_scope = scope(&live);
        let mut store = Store::open(&database).unwrap();
        let configured = paths(root);
        synchronize(&mut store, &configured, |_, _| {}).unwrap();
        assert_events(&store, &database, &file_events(&base_scope, &[original]));
        if replace_handle {
            fs::rename(&live, root.join("rotated.tmp")).unwrap();
        }
        let next = lines(&[replacement]);
        fs::write(&live, &next).unwrap();
        let next_scope = format!(
            "{base_scope}-{:016x}-{:x}",
            hash_bytes(next.as_bytes()),
            next.len()
        );
        let mut expected = file_events(&base_scope, &[original]);
        expected.extend(file_events(&next_scope, &[replacement]));
        if arrives_late {
            synchronize(&mut store, &configured, |_, _| {}).unwrap();
            assert_events(&store, &database, &expected);
            drop(store);
            store = Store::open(&database).unwrap();
        }
        pack(&archive, &prior);
        synchronize(&mut store, &configured, |_, _| {}).unwrap();
        assert_events(&store, &database, &expected);

        let distinct = root.join("other/usage.jsonl.zst");
        fs::create_dir(distinct.parent().unwrap()).unwrap();
        pack(&distinct, &lines(&[independent]));
        expected.extend(file_events(&scope(&distinct), &[independent]));
        drop(store);
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &configured, |_, _| {}).unwrap();
        assert_events(&store, &database, &expected);
        assert_eq!(
            synchronize(&mut store, &configured, |_, _| {}).unwrap()[1].changes,
            0
        );

        let clean_database = root.join("from-scratch.sqlite3");
        let mut clean = Store::open(&clean_database).unwrap();
        synchronize(&mut clean, &configured, |_, _| {}).unwrap();
        let mut expected = file_events(&scope(&archive), &[original]);
        expected.extend(file_events(&scope(&live), &[replacement]));
        expected.extend(file_events(&scope(&distinct), &[independent]));
        assert_events(&clean, &clean_database, &expected);
    }
}

#[test]
fn upgrading_a_counted_rotation_repairs_only_archives_with_saved_provenance() {
    for evidence_available in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        let active = root.join("usage.jsonl");
        let archive = root.join("usage.jsonl.zst");
        let original = [call(1, 10)];
        let replacement = [call(2, 20)];
        fs::write(&active, lines(&original)).unwrap();
        let original_scope = scope(&active);
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        fs::rename(&active, root.join("retired.tmp")).unwrap();
        let second = lines(&replacement);
        fs::write(&active, &second).unwrap();
        let replacement_scope = format!(
            "{original_scope}-{:016x}-{:x}",
            hash_bytes(second.as_bytes()),
            second.len()
        );
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();

        let fixture = Connection::open(&database).unwrap();
        // The prior version recorded the retired identity without its name.
        fixture
            .execute("UPDATE retired_rollout_files SET name_key = NULL", [])
            .unwrap();
        pack(&archive, &lines(&original));
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        let mut repaired = file_events(&original_scope, &original);
        repaired.extend(file_events(&replacement_scope, &replacement));
        let mut duplicated = repaired.clone();
        duplicated.extend(file_events(&scope(&archive), &original));
        assert_events(&store, &database, &duplicated);
        fs::rename(&archive, root.join("archive-offline.tmp")).unwrap();
        if !evidence_available {
            fixture
                .execute("DELETE FROM retired_rollout_files", [])
                .unwrap();
        }
        fixture
            .execute_batch(
                "DROP INDEX retired_rollout_by_name;
             ALTER TABLE retired_rollout_files DROP COLUMN name_key;
             PRAGMA user_version = 3;",
            )
            .unwrap();
        drop(fixture);
        drop(store);

        let mut store = Store::open(&database).unwrap();
        let expected = if evidence_available {
            &repaired
        } else {
            &duplicated
        };
        assert_events(&store, &database, expected);
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, expected);
    }
}

#[test]
fn archive_longer_than_plain_merges_prefix_across_discovery_orders_and_offline_archive() {
    for first in ["plain", "archive", "both", "archive-offline"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        let plain = root.join("raw/usage.jsonl");
        let archive = root.join("zipped/usage.jsonl.zst");
        fs::create_dir(plain.parent().unwrap()).unwrap();
        fs::create_dir(archive.parent().unwrap()).unwrap();
        let calls = [call(1, 10), call(2, 20)];
        pack(&archive, &lines(&calls));
        fs::write(&plain, lines(&calls[..1])).unwrap();
        let canonical = match first {
            "archive" | "archive-offline" => scope(&archive),
            _ => scope(&plain),
        };
        let mut store = Store::open(&database).unwrap();
        match first {
            "plain" => {
                synchronize(&mut store, &paths(&plain), |_, _| {}).unwrap();
            }
            "archive" | "archive-offline" => {
                synchronize(&mut store, &paths(&archive), |_, _| {}).unwrap();
            }
            _ => {}
        }
        if first == "archive-offline" {
            fs::rename(&archive, root.join("offline.tmp")).unwrap();
        }
        drop(store);
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, &file_events(&canonical, &calls));
        assert_eq!(
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn an_appended_plain_tail_must_match_the_scope_it_was_attached_to() {
    for (archive_online, matching_tail) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        let archive = root.join("usage.jsonl.zst");
        let plain = root.join("usage.jsonl");
        let archived = [call(1, 10), call(2, 20)];
        let extra = Call {
            model: "gpt-6.2-sol",
            ..call(3, 30)
        };
        pack(&archive, &lines(&archived));
        let archive_scope = scope(&archive);
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        fs::write(&plain, lines(&archived[..1])).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, &file_events(&archive_scope, &archived));
        drop(store);

        if !archive_online {
            fs::rename(&archive, root.join("archive.offline")).unwrap();
        }
        let mut input = fs::OpenOptions::new().append(true).open(&plain).unwrap();
        let mut actual_plain = vec![archived[0]];
        if matching_tail {
            actual_plain.push(archived[1]);
            input.write_all(lines(&archived[1..]).as_bytes()).unwrap();
        }
        actual_plain.push(extra);
        input.write_all(lines(&[extra]).as_bytes()).unwrap();
        drop(input);

        let mut expected = if matching_tail {
            file_events(&archive_scope, &actual_plain)
        } else {
            let mut result = file_events(&archive_scope, &archived);
            result.extend(file_events(
                &separate_scope(&plain, &lines(&actual_plain)),
                &actual_plain,
            ));
            result
        };
        for _ in 0..2 {
            let mut store = Store::open(&database).unwrap();
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
            assert_events(&store, &database, &expected);
        }

        if !archive_online {
            fs::rename(root.join("archive.offline"), &archive).unwrap();
        }
        let from_scratch = root.join("full.sqlite3");
        let mut store = Store::open(&from_scratch).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        expected.clear();
        expected.extend(file_events(&scope(&plain), &actual_plain));
        if !matching_tail {
            expected.extend(file_events(&archive_scope, &archived));
        }
        assert_events(&store, &from_scratch, &expected);
    }
}

#[test]
fn offline_archive_matching_ignores_the_plain_files_unterminated_tail() {
    for archive_online in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        let plain = root.join("usage.jsonl");
        let archive = root.join("usage.jsonl.zst");
        let calls = [call(1, 10), call(2, 20)];
        pack(&archive, &lines(&calls));
        let expected = file_events(&scope(&archive), &calls);
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        if !archive_online {
            fs::rename(&archive, root.join("archive.offline")).unwrap();
        }
        let first = lines(&calls[..1]);
        let second = lines(&calls[1..]);
        fs::write(&plain, format!("{first}{}", &second[..41])).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, &expected);
        drop(store);
        fs::OpenOptions::new()
            .append(true)
            .open(&plain)
            .unwrap()
            .write_all(&second.as_bytes()[41..])
            .unwrap();
        for _ in 0..2 {
            let mut store = Store::open(&database).unwrap();
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
            assert_events(&store, &database, &expected);
        }
    }
}

#[test]
fn an_old_offline_archive_duplicate_is_rekeyed_from_saved_complete_line_fingerprints() {
    use rusqlite::params;

    for complete_before_upgrade in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        let plain = root.join("usage.jsonl");
        let archive = root.join("usage.jsonl.zst");
        let calls = [call(1, 10), call(2, 20)];
        pack(&archive, &lines(&calls));
        let expected = file_events(&scope(&archive), &calls);
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        let archive_key = file_key(Source::Codex, &archive);
        let fixture = Connection::open(&database).unwrap();
        let name: String = fixture
            .query_row(
                "SELECT name_key FROM rollout_files WHERE cursor_key = ?1",
                [&archive_key],
                |row| row.get(0),
            )
            .unwrap();
        // Emulate the former importer missing the match because the digest
        // ended inside the last incomplete line.
        fixture
            .execute(
                "UPDATE rollout_files SET name_key = '' WHERE cursor_key = ?1",
                [&archive_key],
            )
            .unwrap();
        fs::rename(&archive, root.join("archive.offline")).unwrap();
        let first = lines(&calls[..1]);
        let second = lines(&calls[1..]);
        fs::write(&plain, format!("{first}{}", &second[..41])).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        if complete_before_upgrade {
            fs::OpenOptions::new()
                .append(true)
                .open(&plain)
                .unwrap()
                .write_all(&second.as_bytes()[41..])
                .unwrap();
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        }
        let mut before = expected.clone();
        let recorded = if complete_before_upgrade {
            &calls[..]
        } else {
            &calls[..1]
        };
        before.extend(file_events(&scope(&plain), recorded));
        assert_events(&store, &database, &before);
        fixture
            .execute(
                "UPDATE rollout_files SET name_key = ?2 WHERE cursor_key = ?1",
                params![archive_key, name],
            )
            .unwrap();
        fixture
            .execute_batch(
                "UPDATE sync_cursors SET state = 'rollout-v4:' || substr(state, 12)
              WHERE cursor_key GLOB 'codex:*' AND state GLOB 'rollout-v7:*';
             PRAGMA user_version = 4;",
            )
            .unwrap();
        drop(fixture);
        drop(store);

        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, &expected);
        drop(store);
        if !complete_before_upgrade {
            fs::OpenOptions::new()
                .append(true)
                .open(&plain)
                .unwrap()
                .write_all(&second.as_bytes()[41..])
                .unwrap();
        }
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, &expected);
    }
}

#[test]
fn an_old_mixed_archive_projection_waits_for_both_inputs_to_be_reconstructed() {
    use rusqlite::params;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let database = root.join("usage.sqlite3");
    let plain = root.join("usage.jsonl");
    let archive = root.join("usage.jsonl.zst");
    let archived = [call(1, 10), call(2, 20)];
    let distinct = Call {
        model: "gpt-6.2-sol",
        ..call(3, 30)
    };
    let ordinary = [archived[0], distinct];
    pack(&archive, &lines(&archived));
    let archive_scope = scope(&archive);
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
    fs::write(&plain, lines(&archived[..1])).unwrap();
    synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
    let final_plain = lines(&ordinary);
    fs::write(&plain, &final_plain).unwrap();
    let bad_second = Call {
        input: 30,
        ..archived[1]
    };
    let half = file_events(&archive_scope, &[archived[0], bad_second]);
    let fixture = Connection::open(&database).unwrap();
    fixture
        .execute(
            "UPDATE usage_events SET input_tokens = ?2, total_tokens = ?2 WHERE event_key = ?1",
            params![half[1].0, (30 ^ (1u64 << 63)) as i64],
        )
        .unwrap();
    assert_eq!(fixture.execute(
        "UPDATE rollout_files SET content_length = ?2, content_hash = ?3 WHERE cursor_key = ?1",
        params![file_key(Source::Codex, &plain), final_plain.len() as i64, hash_bytes(final_plain.as_bytes()) as i64],
    ).unwrap(), 1);
    fixture.pragma_update(None, "user_version", 4).unwrap();
    drop(fixture);
    drop(store);

    let offline = root.join("archive.offline");
    fs::rename(&archive, &offline).unwrap();
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
    assert_events(&store, &database, &half);
    drop(store);
    fs::rename(&offline, &archive).unwrap();
    let mut expected = file_events(&separate_scope(&plain, &final_plain), &ordinary);
    expected.extend(file_events(
        &separate_scope(&archive, &lines(&archived)),
        &archived,
    ));
    for _ in 0..2 {
        let mut store = Store::open(&database).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        assert_events(&store, &database, &expected);
    }
}

fn seed_legacy(store: &mut Store, path: &Path, calls: &[Call], kind: RolloutKind) {
    let contents = lines(calls);
    let old_scope = namespace(match kind {
        RolloutKind::Plain => path,
        RolloutKind::Compressed => Path::new(path.file_stem().unwrap()),
    });
    let mut parser = Parser::new(Source::Codex, &old_scope, None);
    let mut offset = 0;
    let events: Vec<_> = contents
        .split_inclusive('\n')
        .map(|line| {
            let record = parser.parse_line(offset, line.as_bytes()).unwrap().unwrap();
            offset += line.len() as u64;
            record
        })
        .collect();
    let file = File::open(path).unwrap();
    let created = file.metadata().unwrap().created().ok();
    let mut old = checkpoint(&parser, offset);
    old.guard = match kind {
        RolloutKind::Plain => guard(&mut BufReader::new(file), offset, created).unwrap(),
        RolloutKind::Compressed => format!("zstd:complete:{}", archive_stamp(&file).unwrap()),
    };
    store
        .apply_batch(&path_key(Source::Codex, path), &old, &events)
        .unwrap();
}

#[test]
fn legacy_rename_resolves_the_whole_file_using_the_distinguishing_second_line() {
    for renamed_first in [false, true] {
        for reopen_between in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let database = root.join("历史.sqlite3");
            let original = root.join("原 文件.jsonl");
            let other = root.join("其它 文件.jsonl");
            let renamed = root.join("改名 后.jsonl");
            let first = [call(1, 10), call(2, 5)];
            let second = [call(1, 10), call(3, 20)];
            fs::write(&original, lines(&first)).unwrap();
            fs::write(&other, lines(&second)).unwrap();
            let mut store = Store::open(&database).unwrap();
            seed_legacy(&mut store, &original, &first, RolloutKind::Plain);
            seed_legacy(&mut store, &other, &second, RolloutKind::Plain);
            fs::rename(&original, &renamed).unwrap();
            let order = if renamed_first {
                [&renamed, &other]
            } else {
                [&other, &renamed]
            };
            let mut expected = file_events(&scope(&renamed), &first);
            expected.extend(file_events(&scope(&other), &second));
            for file in order {
                if reopen_between {
                    drop(store);
                    store = Store::open(&database).unwrap();
                }
                synchronize(&mut store, &paths(file), |_, _| {}).unwrap();
                assert_eq!(
                    store.report(&Query::default()).unwrap().totals.total,
                    Some(45)
                );
            }
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
            assert_events(&store, &database, &expected);
        }
    }
}

#[test]
fn legacy_completed_archive_can_be_renamed_without_counting_its_records_again() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let database = root.join("usage.sqlite3");
    let original = root.join("旧存档.jsonl.zst");
    let renamed = root.join("新存档.jsonl.zst");
    let calls = [call(1, 10)];
    pack(&original, &lines(&calls));
    let mut store = Store::open(&database).unwrap();
    seed_legacy(&mut store, &original, &calls, RolloutKind::Compressed);
    fs::rename(&original, &renamed).unwrap();
    drop(store);
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
    assert_events(&store, &database, &file_events(&scope(&renamed), &calls));
    assert_eq!(
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap()[1].changes,
        0
    );
}

#[test]
fn a_renamed_prefix_can_wait_for_a_later_file_without_publishing_a_duplicate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let database = root.join("usage.sqlite3");
    let original = root.join("old.jsonl");
    let renamed = root.join("renamed.jsonl");
    let other = root.join("different.jsonl");
    let first = [call(1, 10)];
    let second = [call(1, 10), call(3, 20)];
    fs::write(&original, lines(&first)).unwrap();
    fs::write(&other, lines(&second)).unwrap();
    let mut store = Store::open(&database).unwrap();
    seed_legacy(&mut store, &original, &first, RolloutKind::Plain);
    seed_legacy(&mut store, &other, &second, RolloutKind::Plain);
    fs::rename(&original, &renamed).unwrap();
    let mut expected = file_events(&namespace(&original), &first);
    expected.extend(file_events(&namespace(&other), &second));
    synchronize(&mut store, &paths(&renamed), |_, _| {}).unwrap();
    assert_events(&store, &database, &expected);
    drop(store);
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths(&other), |_, _| {}).unwrap();
    synchronize(&mut store, &paths(&renamed), |_, _| {}).unwrap();
    let mut expected = file_events(&scope(&renamed), &first);
    expected.extend(file_events(&scope(&other), &second));
    assert_events(&store, &database, &expected);
}

#[test]
fn a_previously_retired_cursor_can_repair_a_remaining_legacy_row_only_with_proof() {
    use crate::domain::Cursor;

    for (renamed_first, sibling_available) in [(true, true), (false, true), (true, false)] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("旧账.sqlite3");
        let original = root.join("m-original.jsonl");
        let renamed = root.join(if renamed_first {
            "a-renamed.jsonl"
        } else {
            "z-renamed.jsonl"
        });
        let other = root.join("n-other.jsonl");
        let first = [call(1, 10), call(2, 5)];
        let second = [call(1, 10), call(3, 20)];
        fs::write(&original, lines(&first)).unwrap();
        fs::write(&other, lines(&second)).unwrap();
        let mut store = Store::open(&database).unwrap();
        seed_legacy(&mut store, &original, &first, RolloutKind::Plain);
        seed_legacy(&mut store, &other, &second, RolloutKind::Plain);
        fs::rename(&original, &renamed).unwrap();
        synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
        let mut expected = file_events(&scope(&renamed), &first);
        expected.extend(file_events(&scope(&other), &second));
        assert_events(&store, &database, &expected);

        let stem = namespace(&original);
        let mut parser = Parser::new(Source::Codex, &stem, None);
        let leftover = parser
            .parse_line(0, lines(&first[..1]).as_bytes())
            .unwrap()
            .unwrap();
        store
            .apply_batch("old-importer", &Cursor::default(), &[leftover])
            .unwrap();
        let mut duplicated = expected.clone();
        duplicated.extend(file_events(&stem, &first[..1]));
        assert_events(&store, &database, &duplicated);
        let fixture = Connection::open(&database).unwrap();
        assert_eq!(
            fixture
                .execute("DELETE FROM legacy_rollout_bindings", [])
                .unwrap(),
            2
        );
        fixture.pragma_update(None, "user_version", 4).unwrap();
        drop(fixture);
        drop(store);
        if !sibling_available {
            fs::rename(&other, root.join("other.unavailable")).unwrap();
        }
        let expectation = if sibling_available {
            &expected
        } else {
            &duplicated
        };
        for _ in 0..2 {
            let mut store = Store::open(&database).unwrap();
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
            assert_events(&store, &database, expectation);
        }
    }
}

const RESPONSE_ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];
const RESPONSE_CALLS: [Call; 3] = [
    Call {
        second: 1,
        model: "gpt-5.4",
        input: 15,
    },
    Call {
        second: 2,
        model: "gpt-6.2-sol",
        input: 20,
    },
    Call {
        second: 3,
        model: "gpt-6.2-astra",
        input: 25,
    },
];
const RESPONSE_IDS: [&str; 3] = ["", "one", "two"];

fn ordinal_row(index: usize) -> serde_json::Value {
    let mut row = RESPONSE_CALLS[index].row();
    row["ordinal"] = json!(4);
    if !RESPONSE_IDS[index].is_empty() {
        row["payload"]["response_id"] = json!(RESPONSE_IDS[index]);
    }
    row
}

fn response_events() -> [(String, Call); 3] {
    [
        (scoped_key("ordinal", "root", "4"), RESPONSE_CALLS[0]),
        (
            scoped_key("response", "root", RESPONSE_IDS[1]),
            RESPONSE_CALLS[1],
        ),
        (
            scoped_key("response", "root", RESPONSE_IDS[2]),
            RESPONSE_CALLS[2],
        ),
    ]
}

#[test]
fn conflicting_response_ids_restore_the_nameless_observation_in_every_order() {
    let expected = response_events();
    for order in RESPONSE_ORDERS {
        for split_and_reopen in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let database = root.join("usage.sqlite3");
            let log = root.join("responses.jsonl");
            let mut writer = File::create(&log).unwrap();
            writeln!(
                writer,
                "{}",
                json!({"type":"session_meta","payload":{"id":"root"}})
            )
            .unwrap();
            let mut store = Store::open(&database).unwrap();
            for index in order {
                writeln!(writer, "{}", ordinal_row(index)).unwrap();
                writer.flush().unwrap();
                if split_and_reopen {
                    synchronize(&mut store, &paths(&log), |_, _| {}).unwrap();
                    drop(store);
                    store = Store::open(&database).unwrap();
                }
            }
            synchronize(&mut store, &paths(&log), |_, _| {}).unwrap();
            assert_events(&store, &database, &expected);
            assert_eq!(
                synchronize(&mut store, &paths(&log), |_, _| {}).unwrap()[1].changes,
                0
            );
        }
    }
}

#[test]
fn late_ancestry_and_conflicting_response_ids_rebuild_each_projection() {
    let threads = ["root", "child", "grandchild"];
    for order in RESPONSE_ORDERS {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("usage.sqlite3");
        for index in order {
            let current = threads[index];
            let mut metadata = json!({"type": "session_meta", "payload": {"id": current}});
            if index != 0 {
                metadata["payload"]["forked_from_id"] = json!(threads[index - 1]);
                metadata["payload"]["forked_from_ordinal_exclusive"] = json!(5);
            }
            let log = root.join(format!("{current}.jsonl"));
            fs::write(&log, format!("{metadata}\n{}\n", ordinal_row(index))).unwrap();
            let mut store = Store::open(&database).unwrap();
            synchronize(&mut store, &paths(&log), |_, _| {}).unwrap();
        }
        let mut store = Store::open(&database).unwrap();
        assert_eq!(
            synchronize(&mut store, &paths(root), |_, _| {}).unwrap()[1].changes,
            0
        );
        assert_events(&store, &database, &response_events());
    }
}

#[test]
fn readable_observations_recover_a_previously_merged_conflict_from_a_trial_database() {
    use rusqlite::params;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let database = root.join("usage.sqlite3");
    let log = root.join("responses.jsonl");
    let mut text = format!(
        "{}\n",
        json!({"type": "session_meta", "payload":{"id":"root"}})
    );
    for index in 0..3 {
        text.push_str(&format!("{}\n", ordinal_row(index)));
    }
    fs::write(&log, text).unwrap();
    let mut store = Store::open(&database).unwrap();
    let fixture = Connection::open(&database).unwrap();
    let mut merged = RESPONSE_CALLS[1];
    // The old projection used the nameless timestamp and the first known ID's model.
    merged.second = RESPONSE_CALLS[0].second;
    let previous = [
        (scoped_key("response", "root", "one"), merged),
        (scoped_key("response", "root", "two"), RESPONSE_CALLS[2]),
    ];
    for ((key, call), id) in previous.iter().zip(["one", "two"]) {
        let mut parser = Parser::new(Source::Codex, "trial", None);
        let mut event = parser
            .parse_line(0, call.row().to_string().as_bytes())
            .unwrap()
            .unwrap();
        event.key.clone_from(key);
        store
            .apply_batch("trial", &Cursor::default(), &[event])
            .unwrap();
        fixture
            .execute(
                "INSERT INTO codex_response_origins VALUES (?1, 'root', 4, ?2, 1)",
                params![key, id],
            )
            .unwrap();
    }
    assert_events(&store, &database, &previous);
    fixture.pragma_update(None, "user_version", 3).unwrap();
    drop(fixture);
    drop(store);

    let mut store = Store::open(&database).unwrap();
    assert_events(&store, &database, &previous);
    synchronize(&mut store, &paths(root), |_, _| {}).unwrap();
    assert_events(&store, &database, &response_events());
}
