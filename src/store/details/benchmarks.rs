//! Query-only timings on a synthetic file, using the desktop read connection.
use super::*;
use crate::store::{ReportReader, Store};
use std::time::Instant;

#[test]
#[ignore = "release-only benchmark, generates 500,000 synthetic events"]
fn detail_latency() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("明细 性能.sqlite3");
    let writer = Store::open(&path).unwrap();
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
    let reader = ReportReader::open(&path).unwrap();
    let all = Query::default();
    let rare = Query {
        model: Some("rare".into()),
        ..Query::default()
    };
    for (query, sort, unpriced_only) in [
        (&all, UsageSort::Cost, false),
        (&rare, UsageSort::Time, false),
        (&rare, UsageSort::Tokens, false),
        (&rare, UsageSort::Cost, false),
        (&all, UsageSort::Cost, true),
    ] {
        let options = UsageOptions {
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
        times.sort_unstable();
        eprintln!(
            "records=500000 model={:?} sort={sort:?} unpriced_only={unpriced_only} median(us)={}",
            query.model, times[1]
        );
    }
}
