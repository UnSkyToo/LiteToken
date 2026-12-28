use super::*;
use std::fs;

const SOURCE: Source = Source::Gemini;
const A: &str = "gemini-2.5-flash-lite";
const B: &str = "gemini-3.1-pro-preview";

fn message(input: u64, model: Option<&str>) -> serde_json::Value {
    let mut value = gemini_message("shared", input);
    if let Some(model) = model {
        value["model"] = json!(model);
    } else {
        value.as_object_mut().unwrap().remove("model");
    }
    value
}

fn data(ext: &str, rows: &[serde_json::Value]) -> String {
    if ext == "json" {
        json!({"messages":rows}).to_string()
    } else {
        rows.iter().map(|row| format!("{row}\n")).collect()
    }
}

#[test]
fn equal_gemini_copies_can_supply_the_model_and_explicit_cache_miss_separately() {
    let root = tempfile::tempdir().unwrap();
    let named = root.path().join("模型 记录.jsonl");
    let anonymous = root.path().join("无模型 记录.jsonl");
    let newer = root.path().join("修订 记录.jsonl");
    write_at(&newer, &data("jsonl", &[message(200, Some(A))]), 2);
    for named_read in [true, false] {
        let mut left = message(100, Some(A));
        let mut right = message(100, None);
        let measured = if named_read { &mut left } else { &mut right };
        measured["tokens"]["cached"] = json!(0);
        write_at(&named, &data("jsonl", &[left]), 1);
        write_at(&anonymous, &data("jsonl", &[right]), 1);
        for order in [[&named, &anonymous], [&anonymous, &named]] {
            let mut store = Store::open(":memory:".as_ref()).unwrap();
            for path in order {
                assert_eq!(collect(SOURCE, path, &mut store).conflicts, 0);
            }
            let totals = report(&store, SOURCE).totals;
            assert_eq!(
                (totals.records, totals.total, totals.estimated_usd),
                (1, Some(110), Some(14_000_000))
            );
            assert_eq!(
                (
                    totals.cache_sample.records,
                    totals.cache_sample.input,
                    totals.cache_read
                ),
                (1, 100, Some(0))
            );
            store.refresh_rollups().unwrap();
            assert_eq!(store.report(&Query::default()).unwrap().totals, totals);
            // A different revision needs its own observation, even if
            // the older copies agree on the explicit zero.
            assert_eq!(collect(SOURCE, &newer, &mut store).conflicts, 0);
            let revised = report(&store, SOURCE).totals;
            assert_eq!(
                (
                    revised.total,
                    revised.cache_sample.records,
                    revised.cache_read
                ),
                (Some(210), 0, None)
            );
        }
    }
}

#[test]
fn equal_stamps_and_model_recovery_commute_across_files_and_restarts() {
    for (left, right) in [("jsonl", "jsonl"), ("json", "json"), ("json", "jsonl")] {
        for (stamp, model) in [(1, Some(B)), (2, None)] {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join(format!("旧 快照.{left}"));
            let b = root.path().join(format!("新 快照.{right}"));
            let old = message(100, Some(A));
            write_at(&a, &data(left, std::slice::from_ref(&old)), 1);
            write_at(&b, &data(right, &[message(10, model)]), stamp);
            let mut expected = None;
            for (i, order) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
                let db = root.path().join(format!("order-{i}.db"));
                for file in order {
                    collect(SOURCE, file, &mut Store::open(&db).unwrap());
                }
                let mut store = Store::open(&db).unwrap();
                let result = report(&store, SOURCE);
                assert_eq!(expected.get_or_insert_with(|| result.clone()), &result);
                assert_eq!(
                    (result.totals.records, result.totals.estimated_usd.is_some()),
                    (1, true)
                );
                if stamp == 2 {
                    assert_eq!(result.totals.total, Some(20));
                    assert_eq!(result.models[0].name, A);
                }
                let conflicts = u64::from(stamp == 1 && left == right);
                for file in [&a, &b] {
                    let stats = collect(SOURCE, file, &mut store);
                    assert_eq!((stats.changes, stats.conflicts), (0, conflicts));
                }
                write_at(&a, &data(left, std::slice::from_ref(&old)), 3);
                assert_eq!(collect(SOURCE, &a, &mut store).changes, 0);
                assert_eq!(report(&store, SOURCE), result);
                write_at(
                    &a,
                    &data(left, &[old.clone(), gemini_message("extra", 5)]),
                    4,
                );
                assert_eq!(collect(SOURCE, &a, &mut store).changes, 1);
                assert_eq!(
                    report(&store, SOURCE).totals.total,
                    result.totals.total.map(|n| n + 15)
                );
                write_at(&a, &data(left, &[message(50, Some(B))]), 5);
                assert_eq!(collect(SOURCE, &a, &mut store).conflicts, 0);
                write_at(&a, &data(left, std::slice::from_ref(&old)), 1);
            }
        }
    }
}

#[test]
fn identical_files_can_follow_opposite_histories_and_rebuild_with_one_stable_conflict() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a.jsonl");
    let b = root.path().join("b.jsonl");
    let low = root.path().join("snapshot.json");
    let left = data("jsonl", &[message(100, Some(A))]);
    let right = data("jsonl", &[message(10, Some(B))]);
    write_at(&low, &data("json", &[message(500, Some("other"))]), 99);
    // The final bytes and mtimes are identical in both histories. Only
    // the committed observations show which file was merely touched.
    for (i, (old, original, new, edited, expected)) in
        [(&a, &left, &b, &right, 20), (&b, &right, &a, &left, 110)]
            .into_iter()
            .enumerate()
    {
        let mut store = Store::open(&root.path().join(format!("history{i}.db"))).unwrap();
        write_at(old, original, 1);
        write_at(new, edited, 2);
        collect(SOURCE, old, &mut store);
        collect(SOURCE, new, &mut store);
        write_at(old, original, 2);
        collect(SOURCE, old, &mut store);
        assert_eq!(collect(SOURCE, &low, &mut store).conflicts, 0);
        assert_eq!(report(&store, SOURCE).totals.total, Some(expected));
    }
    let mut rebuilt = None;
    for (i, order) in [
        [&a, &b, &low],
        [&b, &a, &low],
        [&low, &a, &b],
        [&low, &b, &a],
        [&a, &low, &b],
        [&b, &low, &a],
    ]
    .into_iter()
    .enumerate()
    {
        let db = root.path().join(format!("empty{i}.db"));
        for file in order {
            collect(SOURCE, file, &mut Store::open(&db).unwrap());
        }
        let store = Store::open(&db).unwrap();
        let result = report(&store, SOURCE);
        assert!(matches!(result.totals.total, Some(20 | 110)));
        assert_eq!(store.gemini_conflicts().unwrap(), 1);
        assert_eq!(rebuilt.get_or_insert_with(|| result.clone()), &result);
    }
}

#[test]
fn last_raw_and_last_known_model_survive_every_partition_and_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("模型 修订.jsonl");
    let mut expected = None;
    for checkpoint in [false, true] {
        let lines = [Some(A), None, Some(B), None].map(|name| {
            let mut row = message(10, name);
            if checkpoint {
                if name.is_none() {
                    row["model"] = serde_json::Value::Null;
                }
                format!("{}\n", json!({"$set":{"messages":[row]}}))
            } else {
                format!("{row}\n")
            }
        });
        for partition in 0..8 {
            let db = root.path().join(format!("{checkpoint}-{partition}.db"));
            for i in 0..4 {
                if i == 3 || partition & (1 << i) != 0 {
                    write_at(&path, &lines[..=i].concat(), (i + 1) as u64);
                    let mut store = Store::open(&db).unwrap();
                    let stats = collect(SOURCE, &path, &mut store);
                    assert_eq!((stats.conflicts, stats.skipped, stats.io_errors), (0, 0, 0));
                }
            }
            let mut store = Store::open(&db).unwrap();
            assert_eq!(collect(SOURCE, &path, &mut store).changes, 0);
            let result = report(&store, SOURCE);
            assert_eq!(result.totals.total, Some(20));
            assert_eq!(result.models[0].name, B);
            assert_eq!(result.totals.estimated_usd, Some(140_000_000));
            assert_eq!(expected.get_or_insert_with(|| result.clone()), &result);
        }
    }
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn replacements_share_the_base_and_isolate_both_branches_after_they_move() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("替换 版本.jsonl");
    let moved = root.path().join("移走 副本.jsonl");
    let temp = root.path().join("new.tmp");
    let db = root.path().join("litetoken.sqlite3");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let original = (0..512)
        .map(|n| format!("{}\n", gemini_message(&n.to_string(), 10)))
        .collect::<String>();
    for i in 1..=20 {
        write_at(&temp, &original, i);
        fs::rename(&temp, &path).unwrap();
        let stats = collect(SOURCE, &path, &mut store);
        assert_eq!(stats.changes, if i == 1 { 512 } else { 0 });
        assert_eq!(
            count(&conn, "SELECT count(*) FROM gemini_observations"),
            512
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM gemini_parents"), 0);
        assert_eq!(count(&conn, "SELECT count(*) FROM sync_cursors"), 1);
        if i == 1 {
            if file_id(&File::open(&path).unwrap()).is_none() {
                return;
            }
            fs::rename(&path, &moved).unwrap();
        }
    }
    let update = |id: &str, n| format!("{original}{}\n", gemini_message(id, n));
    write_at(&path, &update("0", 11), 21);
    assert_eq!(collect(SOURCE, &path, &mut store).changes, 1);
    write_at(&moved, &update("1", 12), 22);
    assert_eq!(collect(SOURCE, &moved, &mut store).changes, 1);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM gemini_observations"),
        514
    );
    for (file, id, n) in [(&path, "0", 11), (&moved, "1", 12)] {
        write_at(file, &format!("\n{}", update(id, n)), 23);
        assert_eq!(collect(SOURCE, file, &mut store).changes, 0);
    }
    assert_eq!(report(&store, SOURCE).totals.total, Some(20 * 512 + 3));
}

#[test]
fn repeated_replacements_keep_only_deltas_and_the_bound_cursor() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("多轮 替换.jsonl");
    let temp = root.path().join("replace.tmp");
    let db = root.path().join("litetoken.sqlite3");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let base = (0..255)
        .map(|n| format!("{}\n", gemini_message(&n.to_string(), 10)))
        .collect::<String>();
    let log = |n| format!("{base}{}\n", message(n, Some(A)));
    let mut cursor_bytes = 0;
    let mut snapshots = Vec::new();
    let started = std::time::Instant::now();
    for n in 1..=48 {
        write_at(&temp, &log(n), n);
        fs::rename(&temp, &path).unwrap();
        if n == 1 && file_id(&File::open(&path).unwrap()).is_none() {
            return;
        }
        let stats = collect(SOURCE, &path, &mut store);
        assert_eq!(stats.changes, if n == 1 { 256 } else { 1 });
        assert_eq!(count(&conn, "SELECT count(*) FROM sync_cursors"), 1);
        cursor_bytes += count(
            &conn,
            "SELECT length(state)+length(guard) FROM sync_cursors",
        );
        // Keep each physical file alive off the scan path, including on
        // filesystems that can immediately reuse a deleted file's identity.
        let offline = root.path().join(format!("离线 {n}.jsonl"));
        fs::hard_link(&path, &offline).unwrap();
        snapshots.push(offline);
    }
    eprintln!(
        "48 replacements in {:?}, state + guard bytes: {cursor_bytes} -> {}",
        started.elapsed(),
        count(
            &conn,
            "SELECT length(state)+length(guard) FROM sync_cursors"
        )
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM gemini_heads"), 48);
    assert_eq!(count(&conn, "SELECT count(*) FROM gemini_parents"), 47);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM gemini_observations"),
        255 + 48
    );
    let expected = report(&store, SOURCE);
    assert_eq!(expected.totals.total, Some(255 * 20 + 58));
    drop(store);

    let mut store = Store::open(&db).unwrap();
    for n in [1, 23, 41] {
        let file = &snapshots[n - 1];
        write_at(file, &log(n as u64), 100);
        let stats = collect(SOURCE, file, &mut store);
        assert_eq!((stats.changes, stats.conflicts), (0, 0));
        assert_eq!(report(&store, SOURCE), expected);
    }
    // Genuine edits on separate branches at the same observed time are
    // ambiguous. A later touch of either must not settle the conflict.
    for (i, value) in [(0, 61), (22, 62), (40, 63)] {
        write_at(&snapshots[i], &log(value), 101);
        let stats = collect(SOURCE, &snapshots[i], &mut store);
        assert_eq!(stats.conflicts, u64::from(i != 0));
    }
    let tied = report(&store, SOURCE);
    for (i, value) in [(40, 63), (22, 62), (0, 61)] {
        write_at(&snapshots[i], &log(value), 102);
        let stats = collect(SOURCE, &snapshots[i], &mut store);
        assert_eq!((stats.changes, stats.conflicts), (0, 1));
        assert_eq!(report(&store, SOURCE), tied);
    }
    write_at(&path, &log(1), 103);
    assert_eq!(collect(SOURCE, &path, &mut store).conflicts, 0);
    assert_eq!(report(&store, SOURCE).totals.total, Some(255 * 20 + 11));
}

#[test]
fn detached_cursor_cleanup_preserves_aliases_and_moved_evidence() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("litetoken.sqlite3");
    let p = root.path().join("已替换.jsonl");
    let alias = root.path().join("别名.jsonl");
    let offline = root.path().join("离线.jsonl");
    let tmp = root.path().join("new.tmp");
    let old = data("jsonl", &[message(100, Some(A)), message(100, None)]);
    let fresh = data("jsonl", &[message(10, Some(B))]);
    write_at(&p, &old, 1);
    let Some(id) = file_id(&File::open(&p).unwrap()) else {
        return;
    };
    let key = jsonl_key(SOURCE, &p, Some(&id));
    fs::hard_link(&p, &alias).unwrap();
    let mut store = Store::open(&db).unwrap();
    collect(SOURCE, &p, &mut store);
    collect(SOURCE, &alias, &mut store);
    assert!(store.cursor(&key).unwrap().is_some());
    write_at(&tmp, &fresh, 2);
    fs::rename(&tmp, &p).unwrap();
    collect(SOURCE, &p, &mut store);
    assert!(store.cursor(&key).unwrap().is_some());
    fs::rename(&alias, &offline).unwrap();
    fs::hard_link(&p, &alias).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_rebind BEFORE INSERT ON sync_cursors
         BEGIN SELECT raise(ABORT,'test failure'); END;",
    )
    .unwrap();
    assert!(
        sync(
            SOURCE,
            alias.to_str().unwrap(),
            &mut store,
            &mut SourceStats::default(),
            &mut |_| {}
        )
        .is_err()
    );
    assert!(store.cursor(&key).unwrap().is_some());
    assert_eq!(
        store.gemini_location(&file_key(SOURCE, &alias)).unwrap(),
        Some(key.clone())
    );
    conn.execute_batch("DROP TRIGGER reject_rebind").unwrap();
    collect(SOURCE, &alias, &mut store);
    assert!(store.cursor(&key).unwrap().is_none());
    drop(store);

    let mut store = Store::open(&db).unwrap();
    assert!(store.cursor(&key).unwrap().is_none());
    assert_eq!(count(&conn, "SELECT count(*) FROM sync_cursors"), 1);
    write_at(&offline, &old, 3);
    let stats = collect(SOURCE, &offline, &mut store);
    assert_eq!((stats.changes, stats.conflicts), (0, 0));
    let result = report(&store, SOURCE);
    assert_eq!(result.totals.total, Some(20));
    assert_eq!(result.models[0].name, B);
}

#[test]
fn live_models_and_offline_winners_survive_a_touch() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("usage.db");
    let live = root.path().join("session-a.jsonl");
    let offline = root.path().join("session-b.jsonl");
    let text = data(
        "jsonl",
        &[
            message(10, Some(A)),
            message(10, None),
            message(10, Some(B)),
            message(10, None),
            gemini_message("older", 100),
        ],
    );
    write_at(&live, &text, 1);
    write_at(&offline, &format!("{}\n", gemini_message("older", 10)), 2);
    {
        let mut store = Store::open(&db).unwrap();
        collect(SOURCE, &live, &mut store);
        collect(SOURCE, &offline, &mut store);
        // The guard can be newer than both the original observation
        // and the offline winner if an older file had already been touched.
        write_at(&live, &text, 3);
        collect(SOURCE, &live, &mut store);
    }
    fs::remove_file(offline).unwrap();
    write_at(&live, &text, 4);
    let mut store = Store::open(&db).unwrap();
    let stats = collect(SOURCE, &live, &mut store);
    assert_eq!((stats.changes, stats.conflicts), (0, 0));
    let result = report(&store, SOURCE);
    assert_eq!(result.totals.total, Some(40));
    assert!(result.models.iter().any(|model| model.name == B));
    assert_eq!(collect(SOURCE, &live, &mut store).changes, 0);
}

#[test]
fn model_only_change_cannot_revive_an_older_usage_revision() {
    for ext in ["jsonl", "json"] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("litetoken.sqlite3");
        let old = dir.path().join(format!("旧 副本.{ext}"));
        let new = dir.path().join(format!("更新.{ext}"));
        write_at(&old, &data(ext, &[message(100, Some(A))]), 1);
        write_at(&new, &data(ext, &[message(10, None)]), 2);
        for path in [&old, &new] {
            collect(SOURCE, path, &mut Store::open(&db).unwrap());
        }
        write_at(&old, &data(ext, &[message(100, Some(B))]), 3);
        let mut store = Store::open(&db).unwrap();
        collect(SOURCE, &old, &mut store);
        store.refresh_rollups().unwrap();
        let summary = report(&store, SOURCE);
        assert_eq!(summary.totals.total, Some(20));
        assert_eq!(summary.models[0].name, B);
        assert_eq!(summary.totals.estimated_usd, Some(140_000_000));
        assert_eq!(collect(SOURCE, &old, &mut store).changes, 0);
    }
}

#[test]
fn rollback_recomputes_the_winner_and_model_evidence_has_its_own_revision() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("session-first.jsonl");
    let other = root.path().join("session-other.jsonl");
    let db = root.path().join("litetoken.sqlite3");
    let mut store = Store::open(&db).unwrap();
    let history = data("jsonl", &[message(100, Some(A)), message(100, None)]);
    write_at(&first, &history, 1);
    collect(SOURCE, &first, &mut store);
    write_at(&other, &data("jsonl", &[message(10, None)]), 2);
    collect(SOURCE, &other, &mut store);
    let update = data("jsonl", &[message(100, Some(B)), message(100, None)]);
    write_at(&first, &format!("{history}{update}"), 3);
    collect(SOURCE, &first, &mut store);
    let result = report(&store, SOURCE);
    assert_eq!(result.totals.total, Some(20));
    assert_eq!(result.models[0].name, B);
    // A clock correction makes the other candidate the best one again.
    write_at(&first, &data("jsonl", &[message(40, Some(A))]), 5);
    collect(SOURCE, &first, &mut store);
    assert_eq!(report(&store, SOURCE).totals.total, Some(50));
    write_at(&first, &data("jsonl", &[message(60, Some(B))]), 1);
    collect(SOURCE, &first, &mut store);
    assert_eq!(report(&store, SOURCE), result);
}
#[test]
fn failed_cursor_commit_rolls_back_the_conflict_and_all_evidence() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("litetoken.sqlite3");
    let first = root.path().join("one.jsonl");
    let second = root.path().join("two.jsonl");
    write_at(&first, &data("jsonl", &[message(10, Some(A))]), 1);
    write_at(&second, &data("jsonl", &[message(100, Some(B))]), 1);
    let mut store = Store::open(&db).unwrap();
    collect(SOURCE, &first, &mut store);
    let original = report(&store, SOURCE);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_cursor BEFORE INSERT ON sync_cursors
         BEGIN SELECT raise(ABORT,'test failure'); END;",
    )
    .unwrap();
    assert!(
        sync(
            SOURCE,
            second.to_str().unwrap(),
            &mut store,
            &mut SourceStats::default(),
            &mut |_| {}
        )
        .is_err()
    );
    assert_eq!(report(&store, SOURCE), original);
    assert_eq!(store.gemini_conflicts().unwrap(), 0);
    for query in [
        "SELECT count(*) FROM gemini_heads",
        "SELECT count(*) FROM gemini_observations",
        "SELECT count(*) FROM gemini_locations",
        "SELECT count(*) FROM sync_cursors",
    ] {
        assert_eq!(count(&conn, query), 1);
    }
    conn.execute_batch("DROP TRIGGER fail_cursor").unwrap();
    assert_eq!(collect(SOURCE, &second, &mut store).conflicts, 1);
}

#[test]
fn a_frozen_message_is_pruned_only_after_the_last_file_overrides_it() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("litetoken.sqlite3");
    let path = root.path().join("one.jsonl");
    let moved = root.path().join("moved.jsonl");
    let mut store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    write_at(&path, &data("jsonl", &[message(100, Some(A))]), 5);
    if file_id(&File::open(&path).unwrap()).is_none() {
        return;
    }
    collect(SOURCE, &path, &mut store);
    fs::rename(&path, &moved).unwrap();
    write_at(&path, &data("jsonl", &[message(10, Some(A))]), 1);
    collect(SOURCE, &path, &mut store);
    assert_eq!(report(&store, SOURCE).totals.total, Some(110));
    assert_eq!(count(&conn, "SELECT count(*) FROM gemini_observations"), 2);
    write_at(&moved, &data("jsonl", &[message(20, Some(B))]), 2);
    collect(SOURCE, &moved, &mut store);
    assert_eq!(report(&store, SOURCE).totals.total, Some(30));
    assert_eq!(count(&conn, "SELECT count(*) FROM gemini_observations"), 2);
}

#[test]
fn missing_last_model_keeps_its_old_rank_across_replay_and_atomic_replace() {
    for ext in ["jsonl", "json"] {
        for replace in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("litetoken.sqlite3");
            let p = root.path().join(format!("p.{ext}"));
            let other = root.path().join(format!("other.{ext}"));
            let tmp = root.path().join("new.tmp");
            let old = message(100, Some(A));
            write_at(&p, &data(ext, std::slice::from_ref(&old)), 1);
            write_at(&other, &data(ext, &[message(10, Some(B))]), 2);
            {
                let mut store = Store::open(&db).unwrap();
                collect(SOURCE, &p, &mut store);
                collect(SOURCE, &other, &mut store);
            }
            let next = data(ext, &[old.clone(), message(30, None)]);
            if replace {
                write_at(&tmp, &next, 3);
                fs::rename(tmp, &p).unwrap();
            } else {
                write_at(&p, &next, 3);
            }
            let mut store = Store::open(&db).unwrap();
            collect(SOURCE, &p, &mut store);
            let actual = report(&store, SOURCE);
            assert_eq!(actual.totals.total, Some(40));
            assert_eq!(actual.models[0].name, B, "{ext}: replace={replace}");
            write_at(
                &p,
                &data(ext, &[old, message(30, None), message(30, Some(A))]),
                4,
            );
            collect(SOURCE, &p, &mut store);
            assert_eq!(report(&store, SOURCE).models[0].name, A);
        }
    }
}

#[test]
fn changed_moved_file_and_reused_path_commute_when_the_old_path_reappears() {
    for ext in ["jsonl", "json"] {
        for moved_first in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("litetoken.sqlite3");
            let p = root.path().join(format!("p.{ext}"));
            let m = root.path().join(format!("m.{ext}"));
            let old = data(ext, &[message(100, Some(A))]);
            write_at(&p, &old, 1);
            if file_id(&File::open(&p).unwrap()).is_none() {
                return;
            }
            collect(SOURCE, &p, &mut Store::open(&db).unwrap());
            fs::rename(&p, &m).unwrap();
            write_at(&m, &data(ext, &[message(10, Some(B))]), 2);
            write_at(&p, &format!(" {old}"), 3);
            for file in if moved_first { [&m, &p] } else { [&p, &m] } {
                collect(SOURCE, file, &mut Store::open(&db).unwrap());
            }
            let mut store = Store::open(&db).unwrap();
            let result = report(&store, SOURCE);
            assert_eq!(
                result.totals.total,
                Some(20),
                "{ext}, moved first={moved_first}"
            );
            assert_eq!(result.models[0].name, B);
            fs::rename(&m, &p).unwrap();
            collect(SOURCE, &p, &mut store);
            assert_eq!(report(&store, SOURCE), result);
        }
    }
}

#[test]
fn interior_repair_uses_current_stamp_even_if_the_edges_match() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("litetoken.sqlite3");
    let p = root.path().join("p.jsonl");
    let other = root.path().join("other.jsonl");
    let log = |input| {
        let padding = json!({"type":"user","text":"x".repeat(1400)});
        format!("{padding}\n{}\n{padding}\n", message(input, Some(A)))
    };
    write_at(&p, &log(100), 1);
    write_at(&other, &data("jsonl", &[message(10, Some(B))]), 2);
    {
        let mut store = Store::open(&db).unwrap();
        collect(SOURCE, &p, &mut store);
        collect(SOURCE, &other, &mut store);
    }
    write_at(&p, &log(200), 3);
    let mut store = Store::open(&db).unwrap();
    collect(SOURCE, &p, &mut store);
    collect(SOURCE, &other, &mut store);
    assert_eq!(report(&store, SOURCE).totals.total, Some(210));
}

#[test]
fn alternating_moves_release_unreferenced_layers_without_voting_for_old_models() {
    for ext in ["jsonl", "json"] {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("litetoken.sqlite3");
        let mut p = root.path().join(format!("p.{ext}"));
        let mut m = root.path().join(format!("m.{ext}"));
        let mut store = Store::open(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        for n in 1..=20 {
            if n > 1 {
                fs::rename(&p, &m).unwrap();
                std::mem::swap(&mut p, &mut m);
            }
            let name = if n % 2 == 0 { A } else { B };
            write_at(&p, &data(ext, &[message(n, Some(name))]), 21 - n);
            if file_id(&File::open(&p).unwrap()).is_none() {
                return;
            }
            let stats = collect(SOURCE, &p, &mut store);
            assert_eq!(stats.conflicts, 0);
            let result = report(&store, SOURCE);
            assert_eq!(result.totals.total, Some(n + 10));
            assert_eq!(result.models[0].name, name);
            assert!(count(&conn, "SELECT count(*) FROM gemini_observations") <= 2);
            assert!(count(&conn, "SELECT count(*) FROM gemini_parents") <= 1);
        }
    }
}
