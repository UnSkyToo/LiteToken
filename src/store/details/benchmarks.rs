//! Query-only timings on a synthetic file, using the desktop read connection.
use super::*;
use crate::store::{ReportReader, Store};
use std::time::Instant;

#[test]
#[ignore = "release-only benchmark, generates 500,000 synthetic events"]
fn detail_latency() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("明细 性能.sqlite3");
    let mut writer = Store::open(&path).unwrap();
    let start = Instant::now();
    // Fewer than a full page of unpriced rows, all at the oldest end, so
    // unpriced-only must exhaust the index. All remaining rows need estimates.
    writer
        .connection
        .execute(
            "WITH RECURSIVE ids(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM ids WHERE i<499999)
         INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,
            cache_read_tokens,total_tokens)
         SELECT CASE i%2 WHEN 0 THEN 'codex' ELSE 'opencode' END,printf('test-%06d', i),
            1781000000+i*60, CASE WHEN i<7 THEN 'rare' ELSE 'gpt-5.4' END,
            ?1,?2+i%1000,?3,?1+i%1000 FROM ids",
            [
                encode_count(Some(300)),
                encode_count(Some(0)),
                encode_count(Some(10)),
            ],
        )
        .unwrap();
    eprintln!(
        "records=500000 detail fixture write(us)={}",
        start.elapsed().as_micros()
    );
    let all = Query::default();
    let rare = Query {
        model: Some("rare".into()),
        ..Query::default()
    };
    for maintained in [false, true] {
        if maintained {
            let start = Instant::now();
            let hours = writer.refresh_rollups().unwrap();
            eprintln!(
                "records=500000 detail maintenance hours={hours} (us)={}",
                start.elapsed().as_micros()
            );
        }
        for (query, sort, unpriced_only) in [
            (&all, UsageSort::Cost, false),
            (&rare, UsageSort::Time, false),
            (&rare, UsageSort::Tokens, false),
            (&rare, UsageSort::Cost, false),
            (&all, UsageSort::Cost, true),
            (&all, UsageSort::Time, true),
            (&all, UsageSort::Tokens, true),
        ] {
            let reader = ReportReader::open(&path).unwrap();
            let options = UsageOptions {
                local_hour: None,
                sort,
                unpriced_only,
            };
            let mut times = [0; 3];
            for sample in &mut times {
                let start = Instant::now();
                let page = reader
                    .usage_page(query, options, &UsagePosition::First, false)
                    .unwrap();
                *sample = start.elapsed().as_micros();
                if query.model.is_some() || unpriced_only {
                    assert_eq!(page.rows.len(), 7);
                    assert!(!page.has_next);
                    assert!(page.rows.iter().all(|r| r.price.amount.is_err()));
                } else {
                    assert_eq!(page.rows.len(), PAGE_SIZE);
                    assert!(page.has_next);
                    assert_eq!(page.rows[0].cursor.event_key, "test-499999");
                    assert_eq!(page.rows[0].cursor.value, Some(15_712_500_000));
                }
            }
            let first = times[0];
            times.sort_unstable();
            eprintln!(
                "records=500000 maintained={maintained} model={:?} sort={sort:?} unpriced_only={unpriced_only} cold(us)={first} median(us)={}",
                query.model, times[1]
            );
            if maintained && query.model.is_none() && !unpriced_only {
                let first = reader
                    .usage_page(query, options, &UsagePosition::First, false)
                    .unwrap();
                let start = Instant::now();
                let second = reader
                    .usage_page(
                        query,
                        options,
                        &UsagePosition::Next(first.rows.last().unwrap().cursor.clone()),
                        false,
                    )
                    .unwrap();
                let next = start.elapsed().as_micros();
                assert_eq!(second.rows[0].cursor.event_key, "test-487999");
                let start = Instant::now();
                let previous = reader
                    .usage_page(
                        query,
                        options,
                        &UsagePosition::Previous(second.rows[0].cursor.clone()),
                        false,
                    )
                    .unwrap();
                let prev = start.elapsed().as_micros();
                assert!(
                    first
                        .rows
                        .iter()
                        .map(|r| &r.cursor)
                        .eq(previous.rows.iter().map(|r| &r.cursor))
                );
                eprintln!("records=500000 cost next/previous(us)={next}/{prev}");
            }
        }
    }
}
