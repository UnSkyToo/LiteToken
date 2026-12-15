//! Repeatable local baseline. Measures queries only, without UI or queue delay.
use super::{ReportReader, Store};
use crate::domain::{
    Cursor, Query, Source, Tokens, UsageEvent, UsageOptions, UsagePosition, UsageSort,
};
use std::time::Instant;

#[test]
#[ignore = "release-only benchmark, generates 500,000 synthetic events"]
fn query_latency() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("probe.sqlite3");
    let mut store = Store::open(&db).unwrap();
    let reader = ReportReader::open(&db).unwrap();
    let query = Query::default();
    let mut count = 0;
    for limit in [10_000usize, 100_000, 500_000] {
        while count < limit {
            let chunk = (count..(count + 1000).min(limit))
                .map(|i| UsageEvent {
                    source: Source::Codex,
                    key: format!("test-{i}"),
                    timestamp: 1781000000 + i as i64 * 60,
                    model: Some("gpt-5.4".into()),
                    tokens: Tokens {
                        input: Some(300),
                        output: Some(i as u64 % 1000),
                        total: Some(300 + i as u64 % 1000),
                        cache_read: Some(10),
                        ..Tokens::default()
                    },
                    recorded_cost: None,
                    revision: None,
                })
                .collect::<Vec<_>>();
            store
                .apply_batch("test", &Cursor::default(), &chunk)
                .unwrap();
            count += chunk.len();
        }
        // Read the same snapshot before and after the sync worker's
        // maintenance step. Time maintenance separately from interactive reads.
        let before = Instant::now();
        let reference = reader.report(&query, false).unwrap();
        let raw_overview = before.elapsed().as_micros();
        let before = Instant::now();
        let raw_coverage = reader.coverage(&query).unwrap();
        let coverage_us = before.elapsed().as_micros();
        let before = Instant::now();
        let refreshed = store.refresh_rollups().unwrap();
        let refresh_us = before.elapsed().as_micros();
        assert_eq!(store.refresh_rollups().unwrap(), 0);
        eprintln!(
            "events={limit} raw report/coverage(us)={raw_overview}/{coverage_us} refresh {refreshed} hours(us)={refresh_us}"
        );
        let mut timers = [[0u128; 3]; 5];
        let this_day = chrono::DateTime::from_timestamp(1781000000 + (limit - 1) as i64 * 60, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        let today = Query {
            start: Some(this_day),
            end: Some(this_day),
            ..Query::default()
        };
        for sample in 0..3 {
            let started = Instant::now();
            let report = reader.report(&query, false).unwrap();
            timers[0][sample] = started.elapsed().as_micros();
            assert_eq!(report.totals.records, limit as u64);
            assert_eq!(report, reference);
            let started = Instant::now();
            let _ = reader.report(&today, false).unwrap();
            timers[1][sample] = started.elapsed().as_micros();
            let started = Instant::now();
            let coverage = reader.coverage(&query).unwrap();
            timers[2][sample] = started.elapsed().as_micros();
            assert_eq!(coverage, raw_coverage);
            for (idx, sort) in [UsageSort::Time, UsageSort::Tokens].into_iter().enumerate() {
                let started = Instant::now();
                let page = reader
                    .usage_page(
                        &query,
                        UsageOptions {
                            sort,
                            unpriced_only: false,
                        },
                        &UsagePosition::First,
                        false,
                    )
                    .unwrap();
                timers[3 + idx][sample] = started.elapsed().as_micros();
                assert_eq!(page.rows.len(), 12);
            }
        }
        let medians = timers.map(|mut a| {
            a.sort_unstable();
            a[1]
        });
        if limit == 500_000 {
            assert!(
                medians[0] < 150_000,
                "Overview exceeded 150ms: {medians:?} us"
            );
            assert!(
                medians[2] < 75_000,
                "Coverage exceeded 75ms: {medians:?} us"
            );
            assert!(
                medians[4] < 50_000,
                "Token page exceeded 50ms: {medians:?} us"
            );
        }
        eprintln!("records={limit} times(us) all/today/coverage/time-page/token-page: {medians:?}");
    }
}
