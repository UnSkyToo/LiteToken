use super::*;
use crate::domain::Query;
use crate::store::{
    ReportReader, Store,
    analysis::{Bucket, Selection},
    encode_count,
};

#[test]
fn parallel_batches_match_events_and_cannot_mix_generations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("并行 会话.sqlite3");
    let mut writer = Store::open(&path).unwrap();
    let reader = ReportReader::open(&path).unwrap();
    writer
        .connection
        .execute(
            "WITH RECURSIVE ids(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM ids WHERE i<2047)
        INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
        SELECT CASE WHEN i%2=0 THEN 'codex' ELSE 'claude' END, printf('%d',i),
            (i-1024)*60, CASE WHEN i%5=0 THEN 'other' ELSE 'same' END,
            ?1+i, CASE WHEN i%7=0 THEN '0' ELSE '12345678901234567890' END FROM ids",
            [encode_count(Some(0))],
        )
        .unwrap();
    writer.connection.execute_batch("INSERT INTO event_attribution
        SELECT source,event_key, CASE WHEN event_key%13=0 THEN '' ELSE '会话:' || (event_key%2) END,NULL
        FROM usage_events WHERE event_key%17<>0;").unwrap();
    let query = Query::default();
    let selection = Selection::default();
    let version = read::snapshot_version(&reader.connection, false).unwrap();
    let expected = reader
        .analysis(&query, version, &selection, || false)
        .unwrap()
        .unwrap();
    assert_eq!(expected.group_count, 4);
    assert!(expected.rows.iter().any(|r| r.key == Bucket::Unknown));
    assert!(expected.rows.iter().any(|r| r.key == Bucket::Conflict));
    writer.refresh_rollups().unwrap();
    let scan = Scan {
        query: &query,
        version,
        selection: &selection,
        infer: false,
        workspace: false,
    };
    let ranges = [[-18, -10], [-9, -1], [0, 8], [9, 17]];
    let run = |add: &mut dyn FnMut(Part<&str>) -> Result<()>, cancel: &mut dyn FnMut() -> bool| {
        scan.parallel_sessions(
            path.to_str().unwrap(),
            &ranges,
            &mut |row| add(row),
            &mut || cancel(),
        )
        .unwrap()
    };
    let mut calls = 0;
    assert!(matches!(
        run(&mut |_| Ok(()), &mut || {
            calls += 1;
            calls == 2
        }),
        Outcome::Cancelled
    ));
    // A consumer-side SQL failure must also release all pending senders.
    assert!(
        scan.parallel_sessions(
            path.to_str().unwrap(),
            &ranges,
            &mut |_| Err(rusqlite::Error::InvalidQuery),
            &mut || false
        )
        .is_err()
    );
    let mut rows = Vec::new();
    let mut groups = Groups::default();
    let mut collect = |part: Part<&str>| {
        let row = groups.entry(&reader.connection, &mut rows, part.session, part.source)?;
        row.include(part.source, part.first, &part.totals);
        row.last = Some(row.last.unwrap_or(part.last).max(part.last));
        Ok(())
    };
    let outcome = run(&mut collect, &mut || false);
    assert!(matches!(outcome, Outcome::Complete(hours) if hours.is_empty()));
    rows.sort_unstable_by(|a, b| {
        b.totals
            .total
            .cmp(&a.totals.total)
            .then_with(|| a.key.cmp(&b.key))
    });
    assert_eq!(rows, expected.rows);

    // A commit after the parent established its snapshot must not leak
    // through the auxiliary readers, even if maintenance already finished.
    let pinned = reader.connection.unchecked_transaction().unwrap();
    assert_eq!(read::snapshot_version(&pinned, false).unwrap(), version);
    writer
        .connection
        .execute_batch("UPDATE usage_events SET recorded_cost_units='3' WHERE event_key='12'")
        .unwrap();
    writer.refresh_rollups().unwrap();
    assert!(matches!(
        run(&mut |_| panic!("stale reader emitted rows"), &mut || false),
        Outcome::Events
    ));
    assert_eq!(read::snapshot_version(&pinned, false).unwrap(), version);
}

#[test]
fn shared_buffer_preserves_multibyte_keys_missing_values_and_conflicts() {
    let mut batch = Batch::default();
    let keys = [Some("含:标点"), None, Some(""), Some("后续")];
    for session in keys {
        batch.push(Part {
            source: "codex",
            session,
            first: -1,
            last: 2,
            totals: Totals::default(),
        });
    }
    let mut expected = keys.into_iter();
    batch
        .merge(&mut |part| {
            assert_eq!(part.source, "codex");
            assert_eq!(Some(part.session), expected.next());
            Ok(())
        })
        .unwrap();
    assert_eq!(expected.next(), None);
}
