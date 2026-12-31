use super::*;
use crate::app::{
    DATABASE_NAME,
    settings::{Preferences, SyncState},
    tests::event,
};
use crate::domain::{Cursor, Source, UsageSort};
use crate::store::Store;
use std::{
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

fn request(id: u64, target: ReadTarget) -> ReadRequest {
    ReadRequest::new(target, id, Query::default())
}

#[test]
fn pinned_rank_matches_the_local_hour_and_rejects_an_obsolete_snapshot() {
    use chrono::{Local, TimeZone};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(DATABASE_NAME);
    let mut store = Store::open(&path).unwrap();
    let ten = Local
        .with_ymd_and_hms(2026, 12, 19, 10, 1, 0)
        .single()
        .unwrap();
    let sample = |key: &str, model: &str, offset, total| {
        let mut record = event(Source::Codex, key, total);
        record.timestamp = ten.timestamp() + offset;
        record.model = Some(model.to_owned());
        record
    };
    let rows = [
        sample("a", "first", 0, 2),
        sample("b", "second", 20, 7),
        sample("c", "first", 1800, 3),
        sample("d", "first", 3600, 19),
        sample("e", "second", 86400, 41),
    ];
    store
        .apply_batch("fixture", &Cursor::default(), &rows)
        .unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let day = Some(ten.date_naive());
    let query = Query {
        start: day,
        end: day,
        source: Some(Source::Codex.id().into()),
        ..Default::default()
    };
    let overview = ReadRequest::new(ReadTarget::Report(ReportTarget::Main), 1, query.clone());
    let Some(Update::Report {
        version, report, ..
    }) = overview.execute(&reader, false, || false).unwrap()
    else {
        panic!("missing report")
    };
    assert_eq!(report.totals.total, Some(31));
    let rank = |hour, query| {
        let read = ReadRequest::new(ReadTarget::Ranking(hour, version), 2, query);
        let Some(Update::Ranking {
            request_id: 2,
            report,
        }) = read.execute(&reader, false, || false).unwrap()
        else {
            panic!("missing ranking")
        };
        report
    };
    let subset = rank(Some(10), query.clone()).unwrap();
    let mut projected = ReadRequest::new(ReadTarget::Ranking(Some(10), version), 3, query.clone());
    projected.desktop = true;
    let Some(Update::Ranking {
        report: Some(light),
        ..
    }) = projected.execute(&reader, false, || false).unwrap()
    else {
        panic!("missing desktop ranking")
    };
    assert_eq!(light.totals, subset.totals);
    assert_eq!(light.models, subset.models);
    assert_eq!(light.sources, subset.sources);
    assert!(light.daily.is_empty() && light.series.is_empty());
    assert!(!subset.daily.is_empty());
    assert_eq!(subset.totals.total, Some(12));
    assert_eq!(subset.models.len(), 2);
    assert_eq!(subset.sources[0].totals.records, 3);
    assert_eq!(
        rank(None, query.clone()).unwrap().totals.total,
        report.totals.total
    );
    let filtered = Query {
        model: Some("first".into()),
        ..query.clone()
    };
    assert_eq!(rank(Some(10), filtered).unwrap().totals.total, Some(5));
    store
        .apply_batch("more", &Cursor::default(), &[sample("f", "first", 60, 100)])
        .unwrap();
    assert!(rank(Some(10), query).is_none());
    assert!(matches!(
        projected.error(),
        Update::Ranking {
            request_id: 3,
            report: None
        }
    ));
    assert!(matches!(
        projected.execute(&reader, false, || false).unwrap(),
        Some(Update::Ranking {
            request_id: 3,
            report: None
        })
    ));
    projected.target = ReadTarget::PinnedRanking(Some(10), version);
    assert!(matches!(
        projected.error(),
        Update::Ranking {
            request_id: 3,
            report: None
        }
    ));
    assert!(matches!(
        projected.execute(&reader, false, || false).unwrap(),
        Some(Update::ReportStale { request_id: 3 })
    ));
}

#[test]
fn stale_pricing_is_not_a_read_error_or_a_retry_of_an_obsolete_page() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join(DATABASE_NAME);
    let _writer = Store::open(&database).unwrap();
    let reader = ReportReader::open(&database).unwrap();
    let query = request(1, ReadTarget::Report(ReportTarget::Main));
    let Some(Update::Report { version, .. }) = query.execute(&reader, false, || false).unwrap()
    else {
        panic!("missing overview")
    };
    for desktop in [false, true] {
        let mut analysis = request(4, ReadTarget::Analysis(version, Selection::default()));
        analysis.desktop = desktop;
        assert!(matches!(
            analysis.execute(&reader, true, || false).unwrap(),
            Some(Update::Analysis { request_id: 4, result: Some(page) }) if page.stale
        ));
        let mut rank = request(5, ReadTarget::Ranking(None, version));
        rank.desktop = desktop;
        let result = rank.execute(&reader, true, || false).unwrap();
        assert!(matches!(
            result,
            Some(Update::Ranking {
                request_id: 5,
                report: None
            })
        ));
        rank.target = ReadTarget::PinnedRanking(None, version);
        assert!(matches!(
            rank.execute(&reader, true, || false).unwrap(),
            Some(Update::ReportStale { request_id: 5 })
        ));
    }
    let summary = request(
        3,
        ReadTarget::UsageSummary(UsageOptions::default(), version),
    );
    assert!(matches!(
        summary.execute(&reader, true, || false).unwrap(),
        Some(Update::ReportStale { request_id: 3 })
    ));
    assert!(
        matches!(summary.execute(&reader, false, || false).unwrap(), Some(Update::UsageSummary {request_id:3, totals:Some(t)} ) if t.records==0)
    );
    let page = request(
        2,
        ReadTarget::UsagePage(UsageOptions::default(), UsagePosition::FirstAt(version)),
    );
    assert!(matches!(
        page.execute(&reader, true, || false).unwrap(),
        Some(Update::ReportStale { request_id: 2 })
    ));
    assert!(matches!(
        page.execute(&reader, false, || false).unwrap(),
        Some(Update::UsagePage {
            request_id: 2,
            page: Some(_)
        })
    ));
}

#[test]
fn a_tray_request_interrupts_sqlite_even_between_returned_rows() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    let mut queue = ReadQueue {
        interrupt: Some(connection.get_interrupt_handle()),
        ..ReadQueue::default()
    };
    queue.push(request(1, ReadTarget::Coverage));
    let active = queue.next().unwrap();
    let mut stmt = connection
        .prepare(
            "WITH RECURSIVE t(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM t WHERE n<10000)
         SELECT n FROM t WHERE n=1 OR n=10000",
        )
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    assert!(rows.next().unwrap().is_some());
    queue.push(request(2, ReadTarget::Report(ReportTarget::Quick)));
    let interruption = rows.next().unwrap_err();
    assert_eq!(
        interruption.sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    assert!(queue.finish(active, Err(interruption)).is_none());
    assert_eq!(queue.next().unwrap().id, 2);
    assert_eq!(queue.next().unwrap().id, 1);
}

#[test]
fn tray_interrupts_and_retries_active_scans_without_reporting_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join(DATABASE_NAME);
    let mut store = Store::open(&database).unwrap();
    let records = (1..=256)
        .map(|i| event(Source::Codex, &i.to_string(), i))
        .collect::<Vec<_>>();
    store
        .apply_batch("fixture", &Cursor::default(), &records)
        .unwrap();
    let reader = ReportReader::open(&database).unwrap();
    for target in [
        ReadTarget::Report(ReportTarget::Main),
        ReadTarget::Coverage,
        ReadTarget::UsagePage(
            UsageOptions {
                sort: UsageSort::Cost,
                ..UsageOptions::default()
            },
            UsagePosition::First,
        ),
    ] {
        let mut queue = ReadQueue::default();
        queue.push(request(1, target));
        let active = queue.next().unwrap();
        let mut polls = 0;
        let result = active.execute(&reader, false, || {
            polls += 1;
            if polls == 2 {
                queue.push(request(2, ReadTarget::Report(ReportTarget::Quick)));
            }
            queue.should_yield()
        });
        assert!(matches!(result, Ok(None)));
        assert!(queue.finish(active, result).is_none());
        let tray = queue.next().unwrap();
        let result = tray.execute(&reader, false, || queue.should_yield());
        assert!(matches!(
            queue.finish(tray, result),
            Some(Update::Report { request_id: 2, .. })
        ));
        let retry = queue.next().unwrap();
        let result = retry.execute(&reader, false, || queue.should_yield());
        assert!(matches!(
            queue.finish(retry, result),
            Some(
                Update::Report { request_id: 1, .. }
                    | Update::Coverage {
                        request_id: 1,
                        coverage: Some(_)
                    }
                    | Update::UsagePage {
                        request_id: 1,
                        page: Some(_)
                    }
            )
        ));
        assert!(queue.next().is_none());
    }
}

#[test]
fn background_refresh_preserves_page_requests_but_user_navigation_cancels_them() {
    let mut q = ReadQueue::default();
    q.push(request(
        1,
        ReadTarget::Analysis(Default::default(), Selection::default()),
    ));
    q.push(request(
        2,
        ReadTarget::UsagePage(Default::default(), UsagePosition::First),
    ));
    let _active = q.next().unwrap();
    q.push(request(3, ReadTarget::Refresh));
    assert!(!q.should_yield());
    assert_eq!(q.pending.len(), 2);
    q.push(request(4, ReadTarget::Report(ReportTarget::Main)));
    assert!(q.should_yield());
    assert_eq!(q.next().unwrap().id, 4);
    assert!(q.pending.is_empty());
}

#[test]
fn late_labels_never_replace_pending_or_active_page_reads() {
    for slot in [Slot::Analysis, Slot::UsagePage] {
        let page = || match slot {
            Slot::Analysis => ReadTarget::Analysis(Default::default(), Selection::default()),
            _ => ReadTarget::UsagePage(Default::default(), UsagePosition::First),
        };
        let labels = || ReadTarget::Labels(slot, Default::default(), Visible::default());
        for active in [false, true] {
            let mut queue = ReadQueue::default();
            queue.push(request(1, page()));
            let running = active.then(|| queue.next().unwrap());
            queue.push(request(2, labels()));
            let read = running.unwrap_or_else(|| queue.next().unwrap());
            assert_eq!(read.id, 1, "active={active}");
            assert!(!queue.should_yield());
            assert!(
                queue
                    .finish(read, Err(rusqlite::Error::InvalidQuery))
                    .is_some()
            );
            assert!(queue.next().is_none());
        }
    }
}

#[test]
fn deferred_labels_follow_the_latest_page_across_tray_and_close() {
    let mut queue = ReadQueue::default();
    let page = || ReadTarget::Analysis(Default::default(), Selection::default());
    let labels = |slot| ReadTarget::Labels(slot, Default::default(), Visible::default());
    queue.push(request(1, labels(Slot::Analysis)));
    let old = queue.next().unwrap();
    queue.push(request(2, page()));
    assert!(queue.should_yield());
    assert!(queue.finish(old, Ok(None)).is_none());
    queue.push(request(3, page()));
    let read = queue.next().unwrap();
    assert_eq!(read.id, 3);
    queue.push(request(4, labels(Slot::UsagePage)));
    queue.push(request(5, ReadTarget::Report(ReportTarget::Quick)));
    queue.push(request(6, labels(Slot::Analysis)));
    assert!(queue.should_yield());
    assert!(queue.finish(read, Ok(None)).is_none());
    let tray = queue.next().unwrap();
    assert_eq!(tray.id, 5);
    assert!(matches!(
        queue.finish(tray, Err(rusqlite::Error::InvalidQuery)),
        Some(Update::ReportError { request_id: 5 })
    ));
    let retry = queue.next().unwrap();
    assert_eq!(retry.id, 3);
    let result = Update::Analysis {
        request_id: 3,
        result: Some(Box::default()),
    };
    assert!(queue.finish(retry, Ok(Some(result))).is_some());
    let other = queue.next().unwrap();
    assert_eq!(other.id, 4);
    assert!(
        queue
            .finish(other, Err(rusqlite::Error::InvalidQuery))
            .is_none()
    );
    let automatic = queue.next().unwrap();
    assert_eq!(automatic.id, 3);
    assert!(matches!(
        automatic.target,
        ReadTarget::Labels(Slot::Analysis, ..)
    ));
    queue.cancel(Slot::Analysis);
    queue.push(request(7, page()));
    assert!(queue.finish(automatic, Ok(None)).is_none());
    assert_eq!(queue.next().unwrap().id, 7);
    assert!(queue.pending.is_empty());
}

#[test]
fn navigation_cancels_old_summary_without_stalling_the_new_page() {
    let mut queue = ReadQueue::default();
    queue.push(request(
        1,
        ReadTarget::UsageSummary(UsageOptions::default(), ReportVersion::default()),
    ));
    let job = queue.next().unwrap();
    queue.push(request(
        2,
        ReadTarget::UsagePage(UsageOptions::default(), UsagePosition::First),
    ));
    assert!(queue.should_yield());
    assert!(queue.finish(job, Ok(None)).is_none());
    assert_eq!(queue.next().unwrap().id, 2);
    assert!(queue.pending.is_empty());
}

#[test]
fn replacements_and_reopened_views_never_revive_old_reads() {
    for make_target in [
        (|| ReadTarget::Report(ReportTarget::Main)) as fn() -> ReadTarget,
        || ReadTarget::Report(ReportTarget::Quick),
        || ReadTarget::Coverage,
        || ReadTarget::UsagePage(UsageOptions::default(), UsagePosition::First),
        || ReadTarget::UsageSummary(UsageOptions::default(), ReportVersion::default()),
    ] {
        let mut queue = ReadQueue::default();
        queue.push(request(1, make_target()));
        let active = queue.next().unwrap();
        queue.push(request(2, make_target()));
        queue.push(request(3, make_target()));
        assert!(queue.should_yield());
        assert!(queue.finish(active, Ok(None)).is_none());
        let latest = queue.next().unwrap();
        assert_eq!(latest.id, 3);
        queue.cancel(latest.target.slot());
        queue.push(request(4, make_target()));
        assert!(queue.should_yield());
        assert!(
            queue
                .finish(latest, Err(rusqlite::Error::InvalidQuery))
                .is_none()
        );
        assert_eq!(queue.next().unwrap().id, 4);
        assert!(!queue.should_yield());
        assert!(queue.pending.is_empty());
    }
}

#[test]
fn quick_report_overtakes_a_queued_page_during_a_pending_write_on_one_hundred_thousand_records() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join(DATABASE_NAME);
    let mut store = Store::open(&database).unwrap();
    let records = (1..=100_000)
        .map(|value| event(Source::Codex, &value.to_string(), value))
        .collect::<Vec<_>>();
    store
        .apply_batch("fixture", &Cursor::default(), &records)
        .unwrap();
    drop(records);
    store.refresh_rollups().unwrap();
    let pending = store.begin_batch().unwrap();
    pending
        .write(&[event(Source::Codex, "pending", 100_001)])
        .unwrap();

    let mut queue = ReadQueue::default();
    queue.push(request(
        1,
        ReadTarget::UsagePage(
            UsageOptions {
                sort: UsageSort::Tokens,
                ..UsageOptions::default()
            },
            UsagePosition::First,
        ),
    ));
    queue.push(request(2, ReadTarget::Report(ReportTarget::Quick)));

    let queue = Mutex::new(queue);
    let settings = Mutex::new(SettingsState {
        preferences: Preferences::default(),
        sync: SyncState::default(),
        ..SettingsState::default()
    });
    let (ready, wakeups) = mpsc::channel();
    let (updates, received) = mpsc::channel();
    let sender = UpdateSender {
        updates,
        wake: Arc::new(Mutex::new(None)),
    };

    thread::scope(|scope| {
        let start = std::time::Instant::now();
        scope.spawn(|| run_reports(&database, &queue, wakeups, &settings, &sender));
        drop(ready);
        let timeout = Duration::from_secs(5);
        assert!(matches!(
            received.recv_timeout(timeout).unwrap(),
            Update::Report { request_id: 2, report, .. } if report.totals.records == 100_000
        ));
        eprintln!(
            "records=100000 queued tray report with writer open(us)={}",
            start.elapsed().as_micros()
        );
        assert!(matches!(
            received.recv_timeout(timeout).unwrap(),
            Update::UsagePage { request_id: 1, page: Some(page) }
                if page.rows.len() == 12 && page.rows[0].totals.total == Some(100_000)
        ));
    });
}
