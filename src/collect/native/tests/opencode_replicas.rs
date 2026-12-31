use super::*;
use crate::store::backup;
use serde_json::Value;

const SOURCE: Source = Source::OpenCode;

#[test]
fn opencode_dictionary_shrink_readmits_an_excluded_model_on_the_first_scan() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let db = dir.path().join("usage.sqlite");
    let mut primary = message(None, None);
    primary["providerID"] = json!("openai");
    primary["tokens"]["cache"] = json!({"read":0});
    put(&a, 2, &primary);
    let upstream = Connection::open(&a).unwrap();
    upstream.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
      UPDATE session_message SET id='m0';
      WITH RECURSIVE ids(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<1899)
      INSERT INTO session_message SELECT 'm'||i,'s','assistant',1000,3000,data FROM ids,session_message WHERE id='m0';
      INSERT INTO message SELECT id,'s',1000,3000,
        json_set(json_remove(data,'$.providerID'),'$.cost',1,'$.modelID',
         printf('gpt-%05d',CAST(substr(id,2) AS INTEGER))||replace(hex(zeroblob(60)),'0','z'))
         FROM session_message;").unwrap();
    let full = || {
        let mut store = Store::open(&db).unwrap();
        let mut stats = SourceStats {
            verify_contents: true,
            ..Default::default()
        };
        sync(
            SOURCE,
            a.to_str().unwrap(),
            &mut store,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        let totals = report(&store, SOURCE).totals;
        assert_eq!(
            (
                stats.io_errors,
                stats.skipped,
                stats.conflicts,
                totals.total
            ),
            (0, 0, 0, Some(19000))
        );
        let view = Connection::open(&db).unwrap();
        let (name, fallback): (Option<String>, i64) = view
            .query_row(
                "SELECT (SELECT model FROM usage_events WHERE event_key='message:1:s:m999'),
             count(*) FROM usage_events WHERE model IS NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        (stats.changes, totals.recorded_cost_records, name, fallback)
    };
    assert_eq!(full(), (1900, 0, None, 1900));
    assert_eq!(full().0, 0);
    let saved = dir.path().join("before-shrink.sqlite");
    backup::create(&db, &saved).unwrap();
    upstream
        .execute_batch("DELETE FROM message WHERE id<>'m999'")
        .unwrap();
    let real = format!("gpt-00999{}", "z".repeat(120));
    assert_eq!(full(), (0, 0, None, 1900));
    for _ in 0..2 {
        assert_eq!(full(), (0, 0, None, 1900));
    }

    // Reuse the saturated snapshot with staged prefetch. One historical
    // observation is now offline and a different one reports a free route.
    upstream
        .execute_batch(
            "DELETE FROM session_message WHERE id='m0';
        UPDATE session_message SET data=json_set(data,'$.providerID','opencode',
        '$.modelID','big-pickle','$.cost',0) WHERE id='m1'",
        )
        .unwrap();
    let mut store = Store::open(&saved).unwrap();
    let mut watch = None;
    let path = a.to_str().unwrap();
    for pass in 0..2 {
        let prepared = std::thread::scope(|scope| {
            opencode::prefetch(scope, path, &store, &mut watch, true)
                .unwrap()
                .unwrap()
                .join()
                .unwrap()
                .unwrap()
        });
        let mut stats = SourceStats::default();
        assert!(
            prepared
                .apply(path, &mut store, &mut stats, &mut watch)
                .unwrap()
        );
        assert_eq!(
            (stats.changes, stats.conflicts),
            (if pass == 0 { 1 } else { 0 }, 0)
        );
        let totals = report(&store, SOURCE).totals;
        assert_eq!(
            (totals.total, totals.recorded_cost_records),
            (Some(19000), 1)
        );
        let proof =
            MessageProof::read(&store.cursor(&file_key(SOURCE, &a)).unwrap().unwrap()).unwrap();
        assert!(!proof.origins.unwrap().secondary_limited);
    }
    let b = dir.path().join("opencode-b.db");
    put(&b, 2, &primary);
    Connection::open(&b).unwrap().execute_batch("UPDATE session_message SET id='m0';
        INSERT INTO session_message SELECT 'm1',session_id,type,time_created,time_updated,data FROM session_message").unwrap();
    assert_eq!(collect(SOURCE, &b, &mut store).conflicts, 1);
    let view = Connection::open(&saved).unwrap();
    for (id, expected, amount) in [
        ("m0", None, None),
        ("m1", Some("big-pickle"), Some("0")),
        ("m999", None, None),
    ] {
        let row:(Option<String>,Option<String>)=view.query_row("SELECT model,recorded_cost_units FROM usage_events WHERE event_key='message:1:s:'||?1",[id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(
            (row.0.as_deref(), row.1.as_deref()),
            (expected, amount),
            "{id}"
        );
    }
    // The conflict index still retains the once-excluded secondary name.
    let state = store.cursor(&file_key(SOURCE, &a)).unwrap().unwrap().state;
    assert!(state.contains(&real));
}

#[test]
fn opencode_oversized_secondary_dictionary_keeps_references_in_both_orders() {
    for incompressible in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("opencode-a.db");
        let b = dir.path().join("opencode-b.db");
        copies(&a, 2, 3500, None, None);
        let source = Connection::open(&a).unwrap();
        source.execute_batch("CREATE TABLE kv(k INTEGER PRIMARY KEY);
        INSERT INTO message SELECT id,session_id,time_created,time_updated,
        json_set(json_remove(data,'$.providerID'),'$.role','assistant','$.modelID',
        CASE WHEN id='m' THEN 'gpt-5.4' ELSE 'gpt-custom-'||substr(id,2)||'-'||replace(hex(zeroblob(41)), '0','x') END)
        FROM session_message").unwrap();
        if incompressible {
            source.execute_batch("UPDATE message SET data=json_set(data,'$.modelID',hex(randomblob(96))) WHERE id<>'m'").unwrap();
            source
                .execute_batch("DELETE FROM message WHERE id='m'")
                .unwrap();
        }
        let mut peer = message(Some("gpt-5.4"), None);
        peer["tokens"]["cache"] = json!({"read":0});
        for (i, order) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
            peer["cost"] = Value::Null;
            put(&b, 1, &peer);
            let db = dir.path().join(format!("long-{i}.sqlite"));
            let scan = |path: &Path, full| {
                let mut store = Store::open(&db).unwrap();
                let mut stats = SourceStats {
                    verify_contents: full,
                    ..Default::default()
                };
                sync(
                    SOURCE,
                    path.to_str().unwrap(),
                    &mut store,
                    &mut stats,
                    &mut |_| {},
                )
                .unwrap();
                assert_eq!((stats.conflicts, stats.skipped, stats.io_errors), (0, 0, 0));
            };
            let verify = |_amount: Option<u32>| {
                let reader = Connection::open(&db).unwrap();
                let (model,cost):(Option<String>,Option<String>)=reader.query_row(
                "SELECT model,recorded_cost_units FROM usage_events WHERE event_key='message:1:s:m'",
                [],|row| Ok((row.get(0)?,row.get(1)?))).unwrap();
                assert_eq!((model, cost), (None, None), "{db:?}");
                let totals = report(&Store::open(&db).unwrap(), SOURCE).totals;
                assert_eq!(
                    (totals.total, totals.recorded_cost_records),
                    (Some(35000), 0)
                );
                reader
                    .prepare(
                        "SELECT model,count(*) FROM usage_events GROUP BY model ORDER BY model",
                    )
                    .unwrap()
                    .query_map([], |r| {
                        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
                    })
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            scan(order[0], true);
            scan(order[1], true);
            let before = verify(None);
            for amount in [Some(2), Some(1)] {
                peer["cost"] = json!(amount);
                put(&b, 1, &peer);
                scan(&b, false);
                assert_eq!(verify(amount), before);
                source
                    .execute_batch("INSERT INTO kv DEFAULT VALUES")
                    .unwrap();
                scan(&a, false);
                assert_eq!(verify(amount), before);
                for path in order {
                    scan(path, true);
                    assert_eq!(verify(amount), before);
                }
            }
        }
    }
}

#[test]
fn opencode_dense_checkpoint_keeps_all_references_and_secondary_models() {
    use crate::adapters::opencode::{Observation, Provenance, ZeroRoute};
    use crate::domain::UsageEvent;
    use siphasher::sip128::{Hasher128, SipHasher24};
    use std::hash::Hash;

    // The pre-route backup reader hashes exactly these two fields.
    #[derive(Hash)]
    struct Legacy {
        reference: bool,
        secondary: Option<String>,
    }
    let mut proof = MessageProof {
        blocks: vec!["0".repeat(32); MAX_BLOCKS],
        origins: Some(Default::default()),
        ..Default::default()
    };
    let mut row = Observation {
        rank_only_cost: false,
        event: UsageEvent {
            key: "message:1:s:m".into(),
            source: SOURCE,
            timestamp: 1,
            revision: Some(3000001),
            model: Some("gpt-5.6-luna".into()),
            tokens: Tokens {
                input: Some(9),
                output: Some(1),
                total: Some(10),
                ..Default::default()
            },
            recorded_cost: None,
        },
        layout: 2,
        unverified_model: false,
        attribution: Default::default(),
        provenance: Default::default(),
    };
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut indexes = Default::default();
    let mut messages = Vec::new();
    let tx = store.begin_batch().unwrap();
    for id in 0..20000 {
        row.event.key = format!("message:1:s:m{id}");
        row.provenance = Provenance {
            zero_route: Default::default(),
            reference: id % 101 != 1,
            secondary: (id % 100 == 0 && id % 101 != 1).then(|| "gpt-5.4".into()),
        };
        messages.push(row.clone());
        if messages.len() == BATCH_EVENTS {
            tx.write_opencode("opencode:test", &messages, &mut indexes)
                .unwrap();
            messages.clear();
        }
    }
    let mut free = row.clone();
    free.event.key = "message:1:s:zz-free".into();
    free.event.model = Some("big-pickle".into());
    free.event.recorded_cost = Some(0);
    free.provenance = Provenance {
        zero_route: ZeroRoute::Free,
        ..Default::default()
    };
    messages.push(free.clone());
    let cursor = Cursor {
        state: proof.save().unwrap(),
        guard: "sqlite:test".into(),
        offset: 0,
    };
    tx.write_opencode("opencode:test", &messages, &mut indexes)
        .unwrap();
    tx.commit_opencode("opencode:test", &cursor, &mut indexes)
        .unwrap();
    let cursor = store.cursor("opencode:test").unwrap().unwrap();
    let saved = MessageProof::read(&cursor).unwrap().origins.unwrap();
    assert!(!saved.limited && saved.packed.is_some());
    let packed = saved.packed.unwrap();
    let data = zstd::bulk::decompress(&packed.codes, 4 * 20001).unwrap();
    assert_eq!(data.len(), 4 * 20001);
    assert!(
        data.as_chunks::<4>()
            .0
            .iter()
            .all(|word| (u32::from_le_bytes(*word) >> 1) as usize <= packed.names.len())
    );
    let tx = store.begin_batch().unwrap();
    let saved = tx.opencode_origins("opencode:test").unwrap().unwrap();
    let mut legacy = SipHasher24::new();
    "opencode:test".hash(&mut legacy);
    let mut ids: Vec<_> = (0..20000).collect();
    ids.sort_by_cached_key(|id| id.to_string());
    for id in ids {
        row.event.key = format!("message:1:s:m{id}");
        let expected = Provenance {
            zero_route: Default::default(),
            reference: id % 101 != 1,
            secondary: (id % 100 == 0 && id % 101 != 1).then(|| "gpt-5.4".into()),
        };
        assert!(
            saved.lookup(&row.event, row.layout) == expected,
            "message {id}"
        );
        (
            &row.event,
            row.layout,
            Legacy {
                reference: expected.reference,
                secondary: expected.secondary,
            },
        )
            .hash(&mut legacy);
    }
    (
        &free.event,
        free.layout,
        Legacy {
            reference: false,
            secondary: None,
        },
    )
        .hash(&mut legacy);
    assert_eq!(
        format!("{:032x}", legacy.finish128().as_u128()),
        packed.digest
    );
    assert!(saved.lookup(&free.event, free.layout).zero_route == ZeroRoute::Free);
    // Upgrade with a subset of the observations still online. Compact and
    // pack them again without certifying the historical tail.
    let mut partial = crate::ingestion::cursor::MessageOrigins::default();
    partial.require_replay();
    for id in 0..14000 {
        row.event.key = format!("message:1:s:m{id}");
        partial.record(
            &row.event,
            row.layout,
            &saved.lookup(&row.event, row.layout),
        );
    }
    partial.record(&free.event, free.layout, &free.provenance);
    partial.secondary_limited = true;
    indexes.current = Some(partial);
    tx.compact_opencode_models("opencode:test", &mut indexes)
        .unwrap();
    tx.commit_opencode("opencode:test", &cursor, &mut indexes)
        .unwrap();
    let tx = store.begin_batch().unwrap();
    let after = tx.opencode_origins("opencode:test").unwrap().unwrap();
    for id in [0, 1, 13999, 14000, 19999] {
        row.event.key = format!("message:1:s:m{id}");
        assert_eq!(
            after.checked(&row.event, row.layout),
            id < 14000,
            "message {id}"
        );
    }
    assert!(after.lookup(&free.event, free.layout).zero_route == ZeroRoute::Free);
}

#[test]
fn opencode_sixteen_thousand_references_match_in_both_orders_after_full_replay() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let b = dir.path().join("opencode-b.db");
    copies(&a, 1, 16000, Some("gpt-5.4"), None);
    copies(&b, 2, 16000, None, None);
    for (index, order) in [[&b, &a], [&a, &b]].into_iter().enumerate() {
        let db = dir.path().join(format!("usage-{index}.sqlite"));
        collect(SOURCE, order[0], &mut Store::open(&db).unwrap());
        for (path, full) in [
            (order[1].as_path(), false),
            (dir.path(), false),
            (dir.path(), true),
        ] {
            let mut store = Store::open(&db).unwrap();
            let mut stats = SourceStats {
                verify_contents: full,
                ..Default::default()
            };
            sync(
                SOURCE,
                path.to_str().unwrap(),
                &mut store,
                &mut stats,
                &mut |_| {},
            )
            .unwrap();
            let direct: i64 = Connection::open(&db)
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM usage_events WHERE model IS NULL",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                (stats.io_errors, stats.skipped, stats.conflicts, direct),
                (0, 0, 0, 16000),
                "{db:?} {path:?} full={full}"
            );
            let totals = report(&store, SOURCE).totals;
            assert_eq!(totals.total, Some(160000));
            assert_eq!(totals.unestimated_records, 16000);
            assert_eq!(totals.estimated_usd, Some(0));
        }
    }
    // The last key was outside the old JSON budget. Restore without
    // consulting the reference provider, then revise its peer.
    let original = dir.path().join("usage-0.sqlite");
    let copy = dir.path().join("copy.sqlite");
    let restored = dir.path().join("restored.sqlite");
    backup::create(&original, &copy).unwrap();
    backup::stage_restore(&restored, &copy).unwrap();
    backup::apply_pending(&restored).unwrap();
    let scan_last = |path: &Path, model: Option<&str>, conflicts: u64| {
        let mut store = Store::open(&restored).unwrap();
        let stats = collect(SOURCE, path, &mut store);
        let last: Option<String> = Connection::open(&restored)
            .unwrap()
            .query_row(
                "SELECT model FROM usage_events WHERE event_key='message:1:s:m15999'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            (
                last.as_deref(),
                stats.conflicts,
                stats.skipped,
                stats.io_errors
            ),
            (model, conflicts, 0, 0)
        );
        assert_eq!(report(&store, SOURCE).totals.total, Some(160000));
    };
    let v1 = Connection::open(&a).unwrap();
    let v2 = Connection::open(&b).unwrap();
    v1.execute_batch(
        "UPDATE message SET data=json_set(data,'$.modelID','gpt-5.5') WHERE id='m15999'",
    )
    .unwrap();
    scan_last(&a, None, 0);
    v2.execute_batch("UPDATE session_message SET data=json_set(data,'$.modelID','gpt-5.6-luna') WHERE id='m15999'").unwrap();
    scan_last(&b, Some("gpt-5.6-luna"), 1);
    v2.execute_batch(
        "UPDATE session_message SET data=json_remove(data,'$.modelID') WHERE id='m15999'",
    )
    .unwrap();
    scan_last(&b, None, 0);
    v2.execute_batch("DELETE FROM session_message WHERE id='m15999'")
        .unwrap();
    scan_last(&b, None, 0);
    v1.execute_batch(
        "UPDATE message SET data=json_set(data,'$.modelID','gpt-5.4') WHERE id='m15999'",
    )
    .unwrap();
    scan_last(&a, None, 0);
    v1.execute_batch("UPDATE message SET time_updated=5000,data=json_set(data,'$.modelID','gpt-5.5') WHERE id='m15999'").unwrap();
    scan_last(&a, Some("gpt-5.5"), 0);
    // Removing an observation from the backup must invalidate its mapping
    // instead of shifting the remaining provenance onto a different row.
    Connection::open(&copy)
        .unwrap()
        .execute_batch(
            "DELETE FROM opencode_observations WHERE layout=2 AND event_key='message:1:s:m00001'",
        )
        .unwrap();
    assert!(backup::stage_restore(&dir.path().join("bad.sqlite"), &copy).is_err());
}

fn copies(path: &Path, layout: u8, count: usize, model: Option<&str>, cost: Option<u32>) {
    let mut row = message(model, cost);
    row["providerID"] = json!("openai");
    row["tokens"]["cache"] = json!({"read":0});
    put(path, layout, &row);
    let table = if layout == 1 {
        "message"
    } else {
        "session_message"
    };
    let kind = if layout == 1 { "" } else { "'assistant'," };
    Connection::open(path)
        .unwrap()
        .execute(
            &format!(
                "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
            INSERT INTO {table} SELECT printf('m%05d',i),'s',{kind}1000,3000,?2 FROM ids"
            ),
            params![(count - 1) as i64, row.to_string()],
        )
        .unwrap();
}

fn check_interrupted_copy(dir: &Path, a: &Path, usage: &Path, count: usize) {
    let b = dir.join("opencode-b.db");
    copies(&b, 1, count, Some("gpt-5.4"), Some(1));
    let key = file_key(SOURCE, a);
    let cursor = Store::open(usage).unwrap().cursor(&key).unwrap().unwrap();
    let copy = dir.join("backup.sqlite");
    let restored = dir.join("restored.sqlite");
    backup::create(usage, &copy).unwrap();
    backup::stage_restore(&restored, &copy).unwrap();
    backup::apply_pending(&restored).unwrap();
    // Only B is available. A's full scan has not been certified yet.
    for path in [&b, &b, a] {
        let mut store = Store::open(&restored).unwrap();
        opencode::metrics::PARSED.set(0);
        let stats = collect(SOURCE, path, &mut store);
        let totals = report(&store, SOURCE).totals;
        let direct: i64 = Connection::open(&restored)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM usage_events WHERE model IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            (
                stats.conflicts,
                stats.skipped,
                stats.io_errors,
                direct,
                totals.recorded_cost_records,
                totals.total,
                totals.estimated_usd
            ),
            (0, 0, 0, count as i64, 0, Some(10 * count as u64), Some(0)),
            "{path:?}"
        );
        if path == a {
            assert_eq!(opencode::metrics::PARSED.get(), count);
            let complete = store.cursor(&key).unwrap().unwrap();
            assert_ne!(complete.guard, cursor.guard);
            assert!(!MessageProof::read(&complete).unwrap().blocks.is_empty());
        }
    }
    assert_eq!(cursor.guard, MessageProof::PARTIAL);
    assert!(!MessageProof::has_stamp(&cursor));
    let mut proof = MessageProof::read(&cursor).unwrap();
    assert!(proof.blocks.is_empty() && proof.change.is_none());
    assert_eq!(
        proof.origins.as_ref().unwrap().packed.is_some(),
        count == 14217
    );
    proof.change = Some("invalid-marker".into());
    let invalid = Cursor {
        state: proof.save().unwrap(),
        ..cursor
    };
    assert!(MessageProof::read(&invalid).is_none());
}

#[test]
fn opencode_failed_second_batch_keeps_the_first_batch_and_prior_model_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let usage = dir.path().join("usage.sqlite");
    let a = dir.path().join("opencode-a.db");
    let count = BATCH_EVENTS + 3;
    copies(&a, 2, count, None, None);
    let mut store = Store::open(&usage).unwrap();
    assert_eq!(collect(SOURCE, &a, &mut store).changes, count);
    let db = Connection::open(&usage).unwrap();
    // 'm' sorts first, so 'm00512' is the first item after the commit.
    db.execute_batch(
        "UPDATE usage_events SET source_revision='invalid' WHERE event_key='message:1:s:m00512'",
    )
    .unwrap();
    let mut stats = SourceStats {
        verify_contents: true,
        ..Default::default()
    };
    let mut committed = 0;
    let result = sync(
        SOURCE,
        a.to_str().unwrap(),
        &mut store,
        &mut stats,
        &mut |_| committed += 1,
    );
    assert!(result.is_err());
    assert_eq!(committed, 1);
    db.execute_batch(
        "UPDATE usage_events SET source_revision=3000001 WHERE event_key='message:1:s:m00512'",
    )
    .unwrap();
    drop(db);
    drop(store);
    check_interrupted_copy(dir.path(), &a, &usage, count);
}

#[test]
fn opencode_changed_wal_keeps_model_evidence_without_reusing_the_snapshot() {
    for (count, model) in [(515, Some("gpt-5.4")), (3901, None), (14217, None)] {
        let dir = tempfile::tempdir().unwrap();
        let usage = dir.path().join("usage.sqlite");
        let a = dir.path().join("opencode-a.db");
        copies(&a, 2, count, model, None);
        let writer = Connection::open(&a).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL;PRAGMA wal_autocheckpoint=0;CREATE TABLE kv(k TEXT PRIMARY KEY, v INTEGER)").unwrap();
        let mut stats = SourceStats::default();
        let mut changed = false;
        sync(
            SOURCE,
            a.to_str().unwrap(),
            &mut Store::open(&usage).unwrap(),
            &mut stats,
            &mut |progress| {
                if !changed && progress.changes == BATCH_EVENTS {
                    writer
                        .execute_batch("INSERT INTO kv VALUES('tick',1)")
                        .unwrap();
                    changed = true;
                }
            },
        )
        .unwrap();
        assert!(changed);
        assert_eq!(
            (stats.changes, stats.io_errors, stats.conflicts),
            (count, 0, 0)
        );
        if model.is_some() {
            let key = file_key(SOURCE, &a);
            assert_eq!(
                Store::open(&usage).unwrap().cursor(&key).unwrap(),
                Some(Cursor::default())
            );
        } else {
            check_interrupted_copy(dir.path(), &a, &usage, count);
        }
    }
}

fn message(model: Option<&str>, cost: Option<u32>) -> Value {
    json!({"id":"m","sessionID":"s","role":"assistant","modelID":model,"cost":cost,
        "time":{"created":1000,"completed":3000},"tokens":{"input":9,"output":1}})
}

fn put(path: &Path, layout: u8, data: &Value) {
    if layout == 0 {
        write_at(path, &data.to_string(), 1);
        return;
    }
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE IF NOT EXISTS session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
    ).unwrap();
    let sql = if layout == 1 {
        "INSERT OR REPLACE INTO message VALUES('m','s',1000,3000,?)"
    } else {
        "INSERT OR REPLACE INTO session_message VALUES('m','s','assistant',1000,3000,?)"
    };
    db.execute(sql, [data.to_string()]).unwrap();
}

fn check(
    db: &Path,
    path: &Path,
    model: Option<&str>,
    amount: Option<u32>,
    total: u64,
    conflicts: u64,
) {
    let mut store = Store::open(db).unwrap();
    let stats = collect(SOURCE, path, &mut store);
    let totals = report(&store, SOURCE).totals;
    if let Some(amount) = amount {
        assert_eq!(
            totals.estimated_usd,
            Some(u128::from(amount) * 1_000_000_000_000),
            "{db:?}"
        );
    }
    let saved = Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT model,recorded_cost_units FROM usage_events WHERE source='opencode'",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        (
            stats.io_errors,
            stats.skipped,
            totals.records,
            totals.total,
            saved,
            stats.conflicts
        ),
        (
            0,
            0,
            1,
            Some(total),
            (
                model.map(str::to_owned),
                amount.map(|v| (v as u128 * 1_000_000_000_000).to_string())
            ),
            conflicts
        ),
        "{db:?} {path:?}"
    );
}

#[test]
fn opencode_cross_database_cost_survives_restart_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-甲.db");
    let b = dir.path().join("opencode-乙.db");
    let model = Some("gpt-5.4");
    put(&a, 1, &message(model, Some(1)));
    put(&b, 2, &message(model, None));
    for (index, order) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
        let db = dir.path().join(format!("用量 {index}.db"));
        collect(SOURCE, order[0], &mut Store::open(&db).unwrap());
        check(&db, order[1], model, None, 10, 0);
        assert_eq!(
            report(&Store::open(&db).unwrap(), SOURCE)
                .totals
                .estimated_usd,
            Some(37_500_000)
        );
        let copy = dir.path().join(format!("backup{index}.db"));
        let restored = dir.path().join(format!("restore{index}.db"));
        backup::create(&db, &copy).unwrap();
        backup::stage_restore(&restored, &copy).unwrap();
        backup::apply_pending(&restored).unwrap();
        check(&restored, &b, model, None, 10, 0);
        check(&restored, dir.path(), model, None, 10, 0);
    }
}

#[test]
fn opencode_only_the_winning_direct_model_is_priced() {
    for (kind, layouts) in [("json", [0, 0]), ("sqlite", [1, 2]), ("dual", [1, 2])] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join(format!("{kind}-a.{kind}"));
        let b = if kind == "dual" {
            a.clone()
        } else {
            dir.path().join(format!("{kind}-b.{kind}"))
        };
        let model = Some("gpt-5.4");
        let mut fallback = message(None, None);
        fallback["providerID"] = json!("openai");
        fallback["tokens"]["input"] = json!(1_000_000);
        let mut named = message(model, None);
        named["tokens"]["input"] = json!(1_000_000);
        put(&a, layouts[0], &named);
        put(&b, layouts[1], &fallback);
        for (index, order) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
            let db = dir.path().join(format!("{kind}-{index}.db"));
            collect(SOURCE, order[0], &mut Store::open(&db).unwrap());
            check(&db, order[1], None, None, 1_000_001, 0);
            check(&db, &b, None, None, 1_000_001, 0);
            assert_eq!(
                report(&Store::open(&db).unwrap(), SOURCE)
                    .totals
                    .estimated_usd,
                Some(0)
            );
            // The same display name can be an explicit ID after a rewrite.
            fallback["modelID"] = json!("gpt-5.6-luna");
            put(&b, layouts[1], &fallback);
            check(
                &db,
                &b,
                Some("gpt-5.6-luna"),
                None,
                1_000_001,
                u64::from(kind != "dual"),
            );
            fallback["modelID"] = Value::Null;
            put(&b, layouts[1], &fallback);
            check(&db, &b, None, None, 1_000_001, 0);
        }
    }
}

#[test]
fn opencode_opaque_model_does_not_borrow_a_provider() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.json");
    let b = dir.path().join("b.json");
    let c = dir.path().join("c.json");
    let mut row = message(None, None);
    row["tokens"] = json!({"input":1_000_000,"output":0});
    let mut provider = row.clone();
    provider["providerID"] = json!("openai");
    put(&a, 0, &provider);
    provider["providerID"] = json!("anthropic");
    put(&c, 0, &provider);
    for name in ["custom", "zz-custom"] {
        let expected = (name != "custom").then_some(name);
        row["modelID"] = json!(name);
        put(&b, 0, &row);
        for (i, paths) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
            let db = dir.path().join(format!("{name}-{i}.sqlite"));
            collect(SOURCE, paths[0], &mut Store::open(&db).unwrap());
            check(&db, paths[1], expected, None, 1_000_000, 0);
            let totals = report(&Store::open(&db).unwrap(), SOURCE).totals;
            assert_eq!(
                (totals.estimated_usd, totals.unestimated_records),
                (Some(0), 1)
            );
            check(&db, &c, expected, None, 1_000_000, 1);
        }
    }
}

#[test]
fn opencode_legacy_row_requires_its_own_replay_in_either_file_order() {
    for case in ["empty", "other", "lower", "partial"] {
        for order in ["ab", "ba"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let a = root.join(format!("opencode-{}.db", &order[..1]));
            let b = root.join(format!("opencode-{}.db", &order[1..]));
            let db = root.join(format!("{case}-{order}.sqlite"));
            let mut donor = message(None, None);
            donor["providerID"] = json!("openai");
            donor["tokens"]["input"] = json!(1_000_000);
            let mut winner = donor.clone();
            winner["providerID"] = Value::Null;
            put(&a, 1, &donor);
            put(&b, 2, &winner);
            collect(SOURCE, root, &mut Store::open(&db).unwrap());
            Connection::open(&db).unwrap().execute_batch(
                "UPDATE sync_cursors SET state='copies-v1:'||json_remove(substr(state,11),'$.origins');
                 UPDATE usage_events SET model=NULL;").unwrap();
            let upstream = Connection::open(&a).unwrap();
            upstream.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE kv(k INTEGER PRIMARY KEY);").unwrap();
            match case {
                "lower"=>upstream.execute_batch("UPDATE message SET time_updated=2999,data=json_set(data,'$.time.completed',2999)").unwrap(),
                "other"|"partial"=>upstream.execute_batch("UPDATE message SET id='unrelated',data=json_set(data,'$.modelID','gpt-5.4')").unwrap(),
                _=>upstream.execute_batch("DELETE FROM message").unwrap(),
            }
            if case == "partial" {
                upstream.execute_batch("WITH RECURSIVE ids(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<513)
                INSERT INTO message SELECT printf('n%04d',i),session_id,time_created,time_updated,data FROM message,ids WHERE id='unrelated'").unwrap();
            }
            let scan = |db: &Path, path: &Path, full, expected: Option<&str>| {
                let mut store = Store::open(db).unwrap();
                let mut stats = SourceStats {
                    verify_contents: full,
                    ..Default::default()
                };
                let interrupt = case == "partial" && path == root && !full;
                let mut changed = false;
                sync(
                    SOURCE,
                    path.to_str().unwrap(),
                    &mut store,
                    &mut stats,
                    &mut |progress| {
                        if interrupt && !changed && progress.changes >= BATCH_EVENTS {
                            upstream
                                .execute_batch("INSERT INTO kv DEFAULT VALUES")
                                .unwrap();
                            changed = true;
                        }
                    },
                )
                .unwrap();
                if interrupt {
                    assert!(changed);
                    assert_eq!(
                        store.cursor(&file_key(SOURCE, &a)).unwrap().unwrap().guard,
                        MessageProof::PARTIAL
                    );
                }
                let model: Option<String> = Connection::open(db)
                    .unwrap()
                    .query_row(
                        "SELECT model FROM usage_events WHERE event_key='message:1:s:m'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    (
                        model.as_deref(),
                        stats.io_errors,
                        stats.skipped,
                        stats.conflicts
                    ),
                    (expected, 0, 0, 0),
                    "{case} {order} {path:?} full={full}"
                );
            };
            scan(&db, root, false, None);
            scan(&db, root, true, None);
            upstream
                .execute_batch("INSERT INTO kv DEFAULT VALUES")
                .unwrap();
            scan(&db, &a, false, None);
            let restored = root.join("restored.sqlite");
            backup::stage_restore(&restored, &db).unwrap();
            backup::apply_pending(&restored).unwrap();
            winner["tokens"]["cache"] = json!({"read":0});
            put(&b, 2, &winner);
            scan(&restored, &b, true, None);
            donor["modelID"] = json!("gpt-5.6-luna");
            put(&a, 1, &donor);
            scan(&restored, &a, false, None);
            donor["modelID"] = Value::Null;
            put(&a, 1, &donor);
            scan(&restored, root, true, None);
        }
    }
}

#[test]
fn opencode_legacy_offline_donor_cannot_create_new_reported_fields() {
    for (case, id, provider, cost, _online) in [
        ("reference", None, Some("openai"), None, None),
        (
            "literal",
            Some("gpt-5.6-luna"),
            None,
            None,
            Some("gpt-5.6-luna"),
        ),
        ("direct", Some("gpt-5.4"), None, None, Some("gpt-5.4")),
        ("priced", Some("gpt-5.4"), None, Some(1), Some("gpt-5.4")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("opencode-a.db");
        let b = dir.path().join("opencode-b.db");
        let db = dir.path().join(format!("{case}.sqlite"));
        let mut donor = message(id, cost);
        donor["providerID"] = json!(provider);
        let mut winner = message(None, None);
        for row in [&mut donor, &mut winner] {
            row["tokens"] = json!({"input":1_000_000,"output":1,"cache":{"read":0}});
        }
        put(&a, 1, &donor);
        put(&b, 2, &winner);
        collect(SOURCE, dir.path(), &mut Store::open(&db).unwrap());
        // 4b72580 retained both observations, but only the V2 raw values
        // were published. Neither source had model provenance.
        Connection::open(&db).unwrap().execute_batch(
            "UPDATE sync_cursors SET state='copies-v1:'||json_remove(substr(state,11),'$.origins');
             UPDATE usage_events SET model=NULL,recorded_cost_units=NULL;").unwrap();
        check(&db, &b, None, None, 1_000_001, 0);
        let backup = dir.path().join("backup.sqlite");
        let restored = dir.path().join("restored.sqlite");
        backup::create(&db, &backup).unwrap();
        backup::stage_restore(&restored, &backup).unwrap();
        backup::apply_pending(&restored).unwrap();
        let mut stats = SourceStats {
            verify_contents: true,
            ..Default::default()
        };
        sync(
            SOURCE,
            b.to_str().unwrap(),
            &mut Store::open(&restored).unwrap(),
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        check(&restored, &b, None, None, 1_000_001, 0);
        assert_eq!(
            report(&Store::open(&restored).unwrap(), SOURCE)
                .totals
                .estimated_usd,
            Some(0)
        );
        check(&restored, &a, None, None, 1_000_001, 0);
        check(&restored, &b, None, None, 1_000_001, 0);
    }
}

#[test]
fn opencode_legacy_json_keeps_the_paid_winner_when_either_file_is_offline() {
    for (case, first) in [("donor-away", 1), ("winner-away", 0)] {
        let dir = tempfile::tempdir().unwrap();
        let files = [dir.path().join("a.json"), dir.path().join("b.json")];
        let db = dir.path().join(format!("{case}.sqlite"));
        put(&files[0], 0, &message(Some("gpt-5.4"), None));
        put(&files[1], 0, &message(None, Some(2)));
        collect(SOURCE, dir.path(), &mut Store::open(&db).unwrap());
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "UPDATE sync_cursors SET state=json_remove(state,'$.origins');
             UPDATE usage_events SET model=NULL;",
            )
            .unwrap();
        check(&db, &files[first], None, Some(2), 10, 0);
        check(&db, &files[1 - first], None, Some(2), 10, 0);
    }
}

#[test]
fn opencode_missing_proof_keeps_published_model_and_cost_on_matching_usage() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let b = dir.path().join("opencode-b.db");
    let db = dir.path().join("usage.sqlite");
    let model = Some("gpt-5.4");
    put(&a, 1, &message(model, Some(1)));
    put(&b, 2, &message(None, None));
    check(&db, dir.path(), None, None, 10, 0);
    Connection::open(&db)
        .unwrap()
        .execute_batch("UPDATE usage_events SET model='gpt-5.4', recorded_cost_units='1000000000000'; DELETE FROM sync_cursors")
        .unwrap();
    check(&db, &b, model, Some(1), 10, 0);
    let mut newer = message(None, None);
    newer["time"]["completed"] = json!(4000);
    put(&b, 2, &newer);
    check(&db, &b, None, None, 10, 0);
}

#[test]
fn opencode_legacy_reference_name_needs_its_source_to_return() {
    for (layout, extension) in [(0, "json"), (2, "db")] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let a = dir.path().join(format!("opencode-a.{extension}"));
        let b = dir.path().join(format!("opencode-b.{extension}"));
        let mut fallback = message(None, None);
        fallback["providerID"] = json!("openai");
        put(&a, layout, &fallback);
        let model = Some("gpt-5.4");
        put(&b, if layout == 0 { 0 } else { 1 }, &message(model, None));
        check(&db, &a, None, None, 10, 0);
        // Remove just the optional proof to reproduce a legacy checkpoint.
        let sql = if layout == 0 {
            "UPDATE sync_cursors SET state=json_remove(state,'$.origins')"
        } else {
            "UPDATE sync_cursors SET state='copies-v1:'||json_remove(substr(state,11),'$.origins')"
        };
        Connection::open(&db).unwrap().execute_batch(sql).unwrap();
        check(&db, &b, Some("gpt-5.6-luna"), None, 10, 1);
        check(&db, &a, None, None, 10, 0);
        check(&db, &b, None, None, 10, 0);
    }
}

#[test]
fn opencode_dual_layout_model_does_not_promote_the_winning_counts() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let b = dir.path().join("opencode-b.db");
    let db = dir.path().join("usage.db");
    put(&a, 1, &message(Some("gpt-5.4"), None));
    put(&a, 2, &message(None, None));
    check(&db, &a, None, None, 10, 0);
    let mut small = message(Some("custom"), None);
    small["tokens"]["input"] = json!(1);
    put(&b, 2, &small);
    check(&db, &b, Some("custom"), None, 2, 1);
    check(&db, &a, Some("custom"), None, 2, 1);
}

#[test]
fn opencode_supplements_require_one_compatible_value() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let b = dir.path().join("opencode-b.db");
    let c = dir.path().join("opencode-c.db");
    let model = Some("gpt-5.4");
    let donor = message(model, Some(1));
    put(&a, 1, &donor);
    for (case, field, value, conflicts) in [
        ("revision", "/time/completed", 4000, 0),
        ("time", "/time/created", 2000, 1),
        ("counts", "/tokens/input", 90, 1),
    ] {
        let db = dir.path().join(format!("{case}.sqlite"));
        let mut row = message(None, None);
        *row.pointer_mut(field).unwrap() = json!(value);
        put(&b, 2, &row);
        check(
            &db,
            dir.path(),
            None,
            None,
            if case == "counts" { 91 } else { 10 },
            conflicts,
        );
    }
    let db = dir.path().join("usage.db");
    put(&b, 2, &message(model, None));
    put(&c, 1, &message(model, Some(2)));
    check(&db, dir.path(), model, None, 10, 1);
    put(&b, 2, &message(model, Some(3)));
    check(&db, &b, model, Some(3), 10, 1);
    put(&b, 1, &donor);
    check(&dir.path().join("dual.db"), &b, model, Some(3), 10, 0);
}

#[test]
fn opencode_cross_database_zero_stays_on_its_reported_route() {
    for (id, provider, explicit, receiver, conflict) in [
        ("big-pickle", "openai", false, Some("gpt-5.6-luna"), 1),
        (
            "big-pickle",
            "anthropic",
            false,
            Some("claude-haiku-5-5"),
            1,
        ),
        ("big-pickle", "openai", true, Some("openai/big-pickle"), 1),
        (
            "mimo-v2-pro-free",
            "openai",
            true,
            Some("mimo-v2-pro-free"),
            1,
        ),
        ("mimo-v2-pro-free", "custom", false, None, 1),
        ("big-pickle", "OpenCode", false, None, 1),
        ("big-pickle", "opencode ", false, None, 1),
        ("big-pickle", "opencode", false, Some("big-pickle"), 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("opencode-a.db");
        let b = dir.path().join("opencode-b.db");
        let mut free = message(Some(id), Some(0));
        free["providerID"] = json!("opencode");
        let mut other = message(explicit.then_some(id), None);
        other["providerID"] = json!(provider);
        for row in [&mut free, &mut other] {
            row["tokens"] = json!({"input":1_000_000,"output":1,"cache":{"read":0}});
        }
        for layout in [1, 2] {
            put(&a, layout, &free);
            put(&b, 3 - layout, &other);
            for (i, order) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
                let db = dir
                    .path()
                    .join(format!("{provider}-{id}-{explicit}-{layout}-{i}.sqlite"));
                collect(SOURCE, order[0], &mut Store::open(&db).unwrap());
                let model = if layout == 2 {
                    Some(id)
                } else if explicit {
                    receiver
                } else {
                    None
                };
                let cost = (layout == 2).then_some(0);
                check(&db, order[1], model, cost, 1_000_001, conflict);
                check(&db, dir.path(), model, cost, 1_000_001, conflict);
                if model.is_none() {
                    assert_eq!(
                        report(&Store::open(&db).unwrap(), SOURCE)
                            .totals
                            .estimated_usd,
                        Some(0)
                    );
                }
            }
            // Each layout in the next case belongs to a different file.
            Connection::open(&a)
                .unwrap()
                .execute_batch("DELETE FROM message; DELETE FROM session_message;")
                .unwrap();
            Connection::open(&b)
                .unwrap()
                .execute_batch("DELETE FROM message; DELETE FROM session_message;")
                .unwrap();
        }
    }
}

#[test]
fn opencode_same_database_uses_only_the_selected_rows_cost() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("opencode.db");
    let db = dir.path().join("usage.sqlite");
    let mut free = message(Some("big-pickle"), Some(0));
    free["providerID"] = json!("opencode");
    let mut other = message(None, None);
    other["providerID"] = json!("openai");
    put(&source, 1, &free);
    put(&source, 2, &other);
    check(&db, &source, None, None, 10, 0);
    other["cost"] = json!(2);
    put(&source, 2, &other);
    check(&db, &source, None, Some(2), 10, 0);
}

#[test]
fn opencode_zero_rechecks_legacy_route_proof_and_leaves_positive_costs_alone() {
    for (layout, extension) in [(0, "json"), (2, "db")] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join(format!("a.{extension}"));
        let b = dir.path().join(format!("b.{extension}"));
        let db = dir.path().join("usage.sqlite");
        let mut other = message(None, None);
        other["providerID"] = json!("openai");
        let mut donor = message(Some("big-pickle"), Some(0));
        donor["providerID"] = json!("opencode");
        put(&a, if layout == 0 { 0 } else { 1 }, &donor);
        put(&b, layout, &other);
        let winner = if layout == 0 {
            Some("big-pickle")
        } else {
            None
        };
        let cost = (layout == 0).then_some(0);
        collect(SOURCE, &a, &mut Store::open(&db).unwrap());
        check(&db, &b, winner, cost, 10, 1);
        // Simulate a checkpoint written before channel verification. No
        // normalized observation changes when the files are read again.
        let sql = if layout == 0 {
            "UPDATE sync_cursors SET state=json_remove(state,'$.origins.routes_verified','$.origins.routes')"
        } else {
            "UPDATE sync_cursors SET state='copies-v1:'||json_remove(substr(state,11),'$.origins.routes_verified','$.origins.routes')"
        };
        Connection::open(&db).unwrap().execute_batch(sql).unwrap();
        check(&db, &a, winner, cost, 10, 1);
        check(&db, &b, winner, cost, 10, 1);
        donor["modelID"] = json!("abc");
        donor["cost"] = json!(1);
        put(&a, if layout == 0 { 0 } else { 1 }, &donor);
        check(
            &db,
            &a,
            (layout == 0).then_some("abc"),
            (layout == 0).then_some(1),
            10,
            0,
        );
    }
}

#[test]
fn opencode_replica_cost_requires_an_exact_free_route_for_zero() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let b = dir.path().join("opencode-b.db");
    for (index, (provider, id, cost)) in [
        ("opencode", "big-pickle", Some(0)),
        ("OpenCode", "big-pickle", None),
        ("opencode ", "big-pickle", None),
        ("opencode", "unlisted-free", None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut donor = message(Some(id), Some(0));
        donor["providerID"] = json!(provider);
        put(&a, 2, &donor);
        put(&b, 1, &message(None, None));
        check(
            &dir.path().join(format!("usage-{index}.sqlite")),
            dir.path(),
            Some(id),
            cost,
            10,
            0,
        );
    }
}

#[test]
fn opencode_prefetch_keeps_secondary_fields_out_of_rank_across_batches() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("opencode-a.db");
    let b = dir.path().join("opencode-b.db");
    let db = dir.path().join("usage.db");
    put(&a, 2, &message(None, None));
    let mut store = Store::open(&db).unwrap();
    collect(SOURCE, &a, &mut store);
    put(&a, 1, &message(Some("gpt-5.4"), None));
    Connection::open(&a)
        .unwrap()
        .execute(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?)
         INSERT INTO message SELECT printf('z%04d',i),'s',1000,3000,? FROM ids",
            params![BATCH_EVENTS as i64, message(None, None).to_string()],
        )
        .unwrap();
    let path = a.to_str().unwrap();
    let mut watch = None;
    let prepared = std::thread::scope(|scope| {
        opencode::prefetch(scope, path, &store, &mut watch, true)
            .unwrap()
            .unwrap()
            .join()
            .unwrap()
            .unwrap()
    });
    let mut stats = SourceStats::default();
    assert!(
        prepared
            .apply(path, &mut store, &mut stats, &mut watch)
            .unwrap()
    );
    assert_eq!(stats.changes, BATCH_EVENTS);
    let saved = || {
        Connection::open(&db).unwrap().query_row(
        "SELECT model, recorded_cost_units FROM usage_events WHERE event_key='message:1:s:m'",[],
        |row| Ok((row.get::<_,Option<String>>(0)?,row.get::<_,Option<String>>(1)?))
    ).unwrap()
    };
    assert_eq!(saved(), (None, None));
    drop(store);
    let mut peer = message(Some("custom"), None);
    peer["tokens"]["input"] = json!(1);
    put(&b, 2, &peer);
    let mut store = Store::open(&db).unwrap();
    assert_eq!(collect(SOURCE, &b, &mut store).conflicts, 1);
    assert_eq!(saved(), (Some("custom".into()), None));
    assert_eq!(
        report(&store, SOURCE).totals.total,
        Some(BATCH_EVENTS as u64 * 10 + 2)
    );
}

#[test]
fn opencode_original_dual_layout_cost_and_zero_still_rank_before_other_databases() {
    for (case, a_cost, b_cost, input) in [("cost", 1, 2, 9), ("cache", 2, 1, 99)] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("opencode-a.db");
        let b = dir.path().join("opencode-b.db");
        let model = Some("gpt-5.4");
        let mut v2 = message(model, if case == "cost" { None } else { Some(a_cost) });
        v2["tokens"]["input"] = json!(99);
        let mut v1 = v2.clone();
        v1["cost"] = json!(a_cost);
        if case == "cache" {
            v1["tokens"]["cache"] = json!({"read":0});
        }
        let mut competitor = message(model, Some(b_cost));
        competitor["tokens"] = json!({"input":input,"output":1,"cache":{"read":0}});
        put(&a, 1, &v1);
        put(&a, 2, &v2);
        put(&b, 2, &competitor);
        for (index, order) in [[&a, &b], [&b, &a]].into_iter().enumerate() {
            let db = dir.path().join(format!("{case}-{index}.db"));
            collect(SOURCE, order[0], &mut Store::open(&db).unwrap());
            check(
                &db,
                order[1],
                model,
                (case == "cache").then_some(a_cost),
                100,
                1,
            );
        }
    }
}
