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
        let start_count = count;
        let written = Instant::now();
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
        eprintln!(
            "events={start_count}..{limit} write(us)={}",
            written.elapsed().as_micros()
        );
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
                            local_hour: None,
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
            // The new panels are separate from the default dashboard. Report
            // the full grouping cost rather than hiding it in the overview.
            let mut week = today.clone();
            week.start = this_day.checked_sub_days(chrono::Days::new(6));
            let begin = Instant::now();
            let (version, compare) = reader
                .comparison_report_interruptible(&week, false, || false)
                .unwrap()
                .unwrap();
            let elapsed = begin.elapsed().as_micros();
            assert_eq!(compare.totals, reader.report(&week, false).unwrap().totals);
            assert!(compare.comparison.is_some());
            eprintln!("records={limit} week with comparison(us)={elapsed}");
            let attributed = Instant::now();
            store.connection.execute_batch(
                "INSERT INTO event_attribution(source,event_key,session_key,directory_key)
                 SELECT source,event_key,printf('%032x',timestamp / 3600),printf('%032x',timestamp / 86400)
                 FROM usage_events;"
            ).unwrap();
            eprintln!(
                "records={limit} attribution write(us)={}",
                attributed.elapsed().as_micros()
            );
            let latest = super::read::snapshot_version(&reader.connection, false).unwrap();
            assert_ne!(latest, version);
            use super::analysis::{Dimension, Selection, Sort};
            for dimension in [Dimension::Session, Dimension::Directory] {
                // An independent cold connection per dimension. Do not include
                // a previous list cache or an extra maintenance step.
                let reader = ReportReader::open(&db).unwrap();
                let begin = Instant::now();
                let page = reader
                    .analysis(
                        &query,
                        latest,
                        &Selection {
                            dimension,
                            ..Selection::default()
                        },
                        || false,
                    )
                    .unwrap()
                    .unwrap();
                let elapsed = begin.elapsed().as_micros();
                assert_eq!(page.matched, reference.totals);
                assert_eq!(page.identified, page.matched);
                assert_eq!(page.rows.len(), super::analysis::PAGE_SIZE);
                eprintln!(
                    "records={limit} {dimension:?} groups={} first page(us)={elapsed}",
                    page.group_count
                );
                for (sort, index) in [
                    (Sort::Tokens, 1),
                    (Sort::Cost, 0),
                    (Sort::Cost, 1),
                    (Sort::Recent, 0),
                    (Sort::Recent, 1),
                    (Sort::Tokens, 0),
                ] {
                    let begin = Instant::now();
                    let next = reader
                        .analysis(
                            &query,
                            latest,
                            &Selection {
                                dimension,
                                sort,
                                page: index,
                                ..Default::default()
                            },
                            || false,
                        )
                        .unwrap()
                        .unwrap();
                    let elapsed = begin.elapsed().as_micros();
                    assert_eq!(next.matched, reference.totals);
                    assert_eq!(next.group_count, page.group_count);
                    assert_eq!(next.rows.len(), super::analysis::PAGE_SIZE);
                    if sort == Sort::Tokens && index == 0 {
                        assert_eq!(next.rows, page.rows);
                    }
                    eprintln!(
                        "records={limit} {dimension:?} sort={sort:?} page={index}(us)={elapsed}"
                    );
                }
            }
            // Query an actual mixed snapshot with direct, inferred and
            // conflicting evidence, including an edit after the warm reads.
            store
                .connection
                .execute_batch(
                    "UPDATE event_attribution SET directory_key=NULL
                    WHERE event_key LIKE '%7';
                 UPDATE event_attribution SET directory_key='' WHERE event_key='test-500';",
                )
                .unwrap();
            let edited = super::read::snapshot_version(&reader.connection, false).unwrap();
            assert_ne!(latest, edited);
            for maintained in [false, true] {
                if maintained {
                    let begin = Instant::now();
                    let refreshed = store.refresh_rollups().unwrap();
                    eprintln!(
                        "records={limit} mixed refresh {refreshed} hours(us)={}",
                        begin.elapsed().as_micros()
                    );
                }
                for confirmed_only in [false, true] {
                    let reader = ReportReader::open(&db).unwrap();
                    let selection = Selection {
                        dimension: Dimension::Directory,
                        confirmed_only,
                        ..Default::default()
                    };
                    assert!(
                        reader
                            .analysis(&query, latest, &selection, || false)
                            .unwrap()
                            .unwrap()
                            .stale
                    );
                    let begin = Instant::now();
                    let page = reader
                        .analysis(&query, edited, &selection, || false)
                        .unwrap()
                        .unwrap();
                    let elapsed = begin.elapsed().as_micros();
                    assert_eq!(page.matched, reference.totals);
                    assert_eq!(page.direct.records, 449_999);
                    assert_eq!(
                        page.identified.records,
                        page.direct.records + page.inferred.records
                    );
                    assert_eq!(
                        page.inferred.records,
                        if confirmed_only { 0 } else { 49_994 }
                    );
                    eprintln!(
                        "records={limit} mixed directory maintained={maintained} confirmed_only={confirmed_only} first(us)={elapsed}"
                    );
                }
            }
            // One unrelated unresolved session must not turn a redundant
            // turn hint into a scan of all events. Then exercise an actual
            // turn in a session whose direct evidence is contradictory.
            for (index, key) in ["test-1007", "test-507"].iter().enumerate() {
                store
                    .connection
                    .execute(
                        "INSERT INTO codex_inference_events
                     SELECT 'file',event_key,session_key,2,'turn',printf('%032x',timestamp/86400)
                     FROM usage_events JOIN event_attribution USING(source,event_key)
                     WHERE source='codex' AND event_key=?1",
                        [key],
                    )
                    .unwrap();
                store
                    .connection
                    .execute_batch(
                        "INSERT OR IGNORE INTO codex_turn_context
                     SELECT session_key,link_key,directory_key FROM codex_inference_events;
                     UPDATE report_version SET generation=generation+1;",
                    )
                    .unwrap();
                let version = super::read::snapshot_version(&reader.connection, false).unwrap();
                let fresh = ReportReader::open(&db).unwrap();
                let begin = Instant::now();
                let page = fresh
                    .analysis(
                        &query,
                        version,
                        &Selection {
                            dimension: Dimension::Directory,
                            ..Default::default()
                        },
                        || false,
                    )
                    .unwrap()
                    .unwrap();
                let elapsed = begin.elapsed().as_micros();
                assert_eq!(page.matched, reference.totals);
                assert_eq!(
                    page.inference_totals[super::analysis::Inference::Session as usize].records,
                    49_994
                );
                assert_eq!(
                    page.inference_totals[super::analysis::Inference::Turn as usize].records,
                    index as u64
                );
                let begin = Instant::now();
                let sessions = fresh
                    .analysis(
                        &query,
                        version,
                        &Selection {
                            directory: Some(page.rows[0].key.clone()),
                            ..Default::default()
                        },
                        || false,
                    )
                    .unwrap()
                    .unwrap();
                let drill = begin.elapsed().as_micros();
                assert_eq!(sessions.matched, page.rows[0].totals);
                eprintln!(
                    "records={limit} active turn hints={index} directory/drilldown(us)={elapsed}/{drill}"
                );
            }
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

#[test]
#[ignore = "large synthetic sparse and contiguous session distributions"]
fn interleaved_session_pages() {
    use super::analysis::Selection;
    for (records, groups, spread) in [
        (100000, 12288, true),
        (100000, 12289, true),
        (500000, 12500, false),
        (500000, 12500, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("分组 性能.sqlite3");
        let mut writer = Store::open(&path).unwrap();
        writer.connection.execute("WITH RECURSIVE ids(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM ids WHERE i+1<?1)
             INSERT INTO usage_events(source,event_key,timestamp,model,total_tokens,recorded_cost_units)
             SELECT 'codex',printf('%08d',i),i*60,'synthetic',-9223372036854775787,'60500000' FROM ids",[records]).unwrap();
        writer.connection.execute("INSERT INTO event_attribution SELECT source,event_key,printf('%032x',CASE WHEN ?1 THEN CAST(event_key AS INTEGER)%?2 ELSE CAST(event_key AS INTEGER)/40 END),NULL FROM usage_events",rusqlite::params![spread,groups as i64]).unwrap();
        writer.refresh_rollups().unwrap();
        let r = ReportReader::open(&path).unwrap();
        let start = Instant::now();
        let (version, report) = r
            .report_interruptible(&Query::default(), false, || false)
            .unwrap()
            .unwrap();
        let overview = start.elapsed().as_micros();
        assert_eq!(report.totals.total, Some(records as u64 * 21));
        assert_eq!(
            report.totals.estimated_usd,
            Some(records as u128 * 60500000)
        );
        let times = [0, 1, 256, 1024].map(|page| {
            let start = Instant::now();
            let list = r
                .analysis(
                    &Query::default(),
                    version,
                    &Selection {
                        page,
                        ..Default::default()
                    },
                    || false,
                )
                .unwrap()
                .unwrap();
            assert_eq!(list.matched, report.totals);
            assert_eq!(list.group_count, groups);
            assert_eq!(list.rows.len(), 7);
            start.elapsed().as_micros()
        });
        eprintln!(
            "records={records} groups={groups} interleaved={spread} overview(us)={overview} pages(us)={times:?}"
        );
    }
}
