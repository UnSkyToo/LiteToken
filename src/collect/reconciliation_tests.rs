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
        let database = root.join("litetoken.sqlite3");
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
fn archive_longer_than_plain_merges_prefix_across_discovery_orders_and_offline_archive() {
    for first in ["plain", "archive", "both", "archive-offline"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let database = root.join("litetoken.sqlite3");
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
        let database = root.join("litetoken.sqlite3");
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
        let database = root.join("litetoken.sqlite3");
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
            let database = root.join("litetoken.sqlite3");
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
        let database = root.join("litetoken.sqlite3");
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
