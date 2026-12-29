use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, mpsc::Receiver};

use chrono::NaiveDate;

use super::{Backend, ReportTarget, SettingsState, Update, UpdateSender};
use crate::collect::titles::Visible;
use crate::domain::{Query, ReportVersion, UsageOptions, UsagePosition};
use crate::store::ReportReader;
use crate::store::analysis::Selection;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Report(ReportTarget),
    Coverage,
    Ranking,
    Analysis,
    UsagePage,
    UsageSummary,
}

enum ReadTarget {
    Refresh,
    Labels(Slot, ReportVersion, Visible),
    Report(ReportTarget),
    Coverage,
    Ranking(Option<u32>, ReportVersion),
    Analysis(crate::domain::ReportVersion, Selection),
    UsagePage(UsageOptions, UsagePosition),
    UsageSummary(UsageOptions, ReportVersion),
}

impl ReadTarget {
    fn slot(&self) -> Slot {
        match self {
            Self::Refresh => Slot::Report(ReportTarget::Main),
            Self::Labels(slot, ..) => *slot,
            Self::Report(target) => Slot::Report(*target),
            Self::Coverage => Slot::Coverage,
            Self::Ranking(..) => Slot::Ranking,
            Self::Analysis(..) => Slot::Analysis,
            Self::UsagePage(..) => Slot::UsagePage,
            Self::UsageSummary(..) => Slot::UsageSummary,
        }
    }
}

struct ReadRequest {
    desktop: bool,
    target: ReadTarget,
    id: u64,
    query: Query,
    #[cfg(feature = "diagnostics")]
    queued: std::time::Instant,
}

impl ReadRequest {
    fn new(target: ReadTarget, id: u64, query: Query) -> Self {
        Self {
            desktop: false,
            target,
            id,
            query,
            #[cfg(feature = "diagnostics")]
            queued: std::time::Instant::now(),
        }
    }

    #[cfg(feature = "diagnostics")]
    fn measure(&self) -> crate::diagnostics::Read {
        use crate::store::analysis::Dimension;
        let (kind, options) = match &self.target {
            ReadTarget::Report(ReportTarget::Main) => ("overview", None),
            ReadTarget::Report(ReportTarget::Quick) => ("tray", None),
            ReadTarget::Refresh => ("refresh", None),
            ReadTarget::Labels(..) => ("labels", None),
            ReadTarget::Coverage => ("coverage", None),
            ReadTarget::Ranking(..) => ("ranking", None),
            ReadTarget::Analysis(_, s) if s.review => ("review", None),
            ReadTarget::Analysis(_, s) if s.session.is_some() => ("session_events", None),
            ReadTarget::Analysis(_, s) if s.dimension == Dimension::Directory => {
                ("directories", None)
            }
            ReadTarget::Analysis(..) => ("sessions", None),
            ReadTarget::UsagePage(o, _) => ("details", Some(*o)),
            ReadTarget::UsageSummary(o, _) => ("summary", Some(*o)),
        };
        crate::diagnostics::Read::begin(self.id, kind, &self.query, options, self.queued)
    }

    fn execute(
        &self,
        reader: &ReportReader,
        review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<Update>> {
        let request_id = self.id;
        Ok(match &self.target {
            ReadTarget::Ranking(hour, expected) => reader
                .ranking(&self.query, *hour, review_luna, self.desktop, should_yield)?
                .map(|(version, report)| Update::Ranking {
                    request_id,
                    report: (version == *expected).then(|| Box::new(report)),
                }),
            ReadTarget::Analysis(version, _) if version.review_luna != review_luna => {
                Some(Update::Analysis {
                    request_id,
                    result: Some(Box::new(crate::store::analysis::Analysis {
                        stale: true,
                        ..Default::default()
                    })),
                })
            }
            ReadTarget::Analysis(version, selection) => reader
                .analysis(&self.query, *version, selection, should_yield)?
                .map(|result| Update::Analysis {
                    request_id,
                    result: Some(Box::new(result)),
                }),
            ReadTarget::Labels(..) => unreachable!(),
            ReadTarget::Refresh | ReadTarget::Report(_) => match self.target.slot() {
                Slot::Report(ReportTarget::Main) => reader.comparison_report_interruptible(
                    &self.query,
                    review_luna,
                    self.desktop,
                    should_yield,
                ),
                Slot::Report(ReportTarget::Quick) => reader.tray_report_interruptible(
                    &self.query,
                    review_luna,
                    self.desktop,
                    should_yield,
                ),
                _ => unreachable!(),
            }?
            .map(|(version, report)| Update::Report {
                version,
                request_id,
                query: self.query.clone(),
                report: Box::new(report),
            }),
            ReadTarget::Coverage => reader
                .coverage_interruptible(&self.query, should_yield)?
                .map(|coverage| Update::Coverage {
                    request_id,
                    coverage: Some(coverage),
                }),
            ReadTarget::UsageSummary(options, expected) => reader
                .detail_summary(&self.query, *options, review_luna, should_yield)?
                .map(|(version, totals)| {
                    if version == *expected {
                        Update::UsageSummary {
                            request_id,
                            totals: Some(Box::new(totals)),
                        }
                    } else {
                        Update::ReportStale { request_id }
                    }
                }),
            ReadTarget::UsagePage(options, position) => reader
                .usage_page_interruptible(
                    &self.query,
                    *options,
                    position,
                    review_luna,
                    should_yield,
                )?
                .map(|page| {
                    if page.stale {
                        Update::ReportStale { request_id }
                    } else {
                        Update::UsagePage {
                            request_id,
                            page: Some(page),
                        }
                    }
                }),
        })
    }

    fn error(&self) -> Update {
        let request_id = self.id;
        match self.target {
            ReadTarget::Analysis(..) => Update::Analysis {
                request_id,
                result: None,
            },
            ReadTarget::Labels(..) => unreachable!(),
            ReadTarget::Refresh | ReadTarget::Report(_) => Update::ReportError { request_id },
            ReadTarget::Ranking(..) => Update::Ranking {
                request_id,
                report: None,
            },
            ReadTarget::Coverage => Update::Coverage {
                request_id,
                coverage: None,
            },
            ReadTarget::UsageSummary(..) => Update::UsageSummary {
                request_id,
                totals: None,
            },
            ReadTarget::UsagePage(..) => Update::UsagePage {
                request_id,
                page: None,
            },
        }
    }
}

#[derive(Default)]
pub(super) struct ReadQueue {
    pending: VecDeque<ReadRequest>,
    // Only the reader starts work. A replacement or close invalidates its
    // current slot until it finishes, even if the same view reopens meanwhile.
    active: Option<Slot>,
    // Row polling cannot see work SQLite performs before the next result
    // (sparse WHERE, DISTINCT and temporary sorts).
    interrupt: Option<rusqlite::InterruptHandle>,
    release_cache: bool,
}

impl ReadQueue {
    fn interrupt_active(&self) {
        if self.active.is_some()
            && let Some(handle) = &self.interrupt
        {
            handle.interrupt();
        }
    }

    fn cancel(&mut self, slot: Slot) {
        if self.active == Some(slot) {
            self.interrupt_active();
            self.active = None;
        }
        self.pending.retain(|request| {
            let keep = request.target.slot() != slot;
            #[cfg(feature = "diagnostics")]
            if !keep && crate::diagnostics::active() {
                request.measure().finish(None, true, false);
            }
            keep
        });
    }

    fn push(&mut self, request: ReadRequest) {
        let slot = request.target.slot();
        // Refreshing visible session names does not change the filter.
        if matches!(
            request.target,
            ReadTarget::Report(ReportTarget::Main) | ReadTarget::UsagePage(..)
        ) {
            self.cancel(Slot::UsageSummary);
        }
        if matches!(request.target, ReadTarget::Report(ReportTarget::Main)) {
            self.cancel(Slot::Ranking);
            self.cancel(Slot::UsagePage);
            self.cancel(Slot::Analysis);
        }
        self.cancel(slot);
        self.release_cache = false;
        if slot == Slot::Report(ReportTarget::Quick) {
            self.interrupt_active();
            self.pending.push_front(request);
        } else {
            self.pending.push_back(request);
        }
    }

    fn next(&mut self) -> Option<ReadRequest> {
        let at = self
            .pending
            .iter()
            .position(|r| !matches!(r.target, ReadTarget::Labels(..)))
            .unwrap_or(0);
        let request = self.pending.remove(at)?;
        self.active = Some(request.target.slot());
        Some(request)
    }

    fn should_yield(&self) -> bool {
        self.active.is_none()
            || self
                .pending
                .front()
                .is_some_and(|request| request.target.slot() == Slot::Report(ReportTarget::Quick))
    }

    fn finish(
        &mut self,
        request: ReadRequest,
        result: rusqlite::Result<Option<Update>>,
    ) -> Option<Update> {
        self.active.take()?;
        match result {
            Ok(Some(update)) => {
                let visible = match (&request.target, &update) {
                    (
                        ReadTarget::Analysis(version, selection),
                        Update::Analysis {
                            result: Some(page), ..
                        },
                    ) if !page.stale => Some((*version, Visible::analysis(selection, page))),
                    (
                        _,
                        Update::UsagePage {
                            page: Some(page), ..
                        },
                    ) => page
                        .rows
                        .iter()
                        .find(|r| r.session.is_some())
                        .map(|r| (r.cursor.version, Visible::usage(page))),
                    _ => None,
                };
                if let Some((version, keys)) = visible {
                    self.pending.push_back(ReadRequest {
                        target: ReadTarget::Labels(request.target.slot(), version, keys),
                        #[cfg(feature = "diagnostics")]
                        queued: std::time::Instant::now(),
                        ..request
                    });
                }
                Some(update)
            }
            Err(_) if matches!(request.target, ReadTarget::Labels(..)) => None,
            Err(error)
                if error.sqlite_error_code() != Some(rusqlite::ErrorCode::OperationInterrupted) =>
            {
                Some(request.error())
            }
            Ok(None) | Err(_) => {
                // The tray interrupted this read. It may already have closed,
                // but the active request still needs a fresh snapshot.
                #[cfg(feature = "diagnostics")]
                let request = ReadRequest {
                    queued: std::time::Instant::now(),
                    ..request
                };
                self.pending.push_back(request);
                None
            }
        }
    }
}

impl Backend {
    pub fn request_ranking(
        &self,
        id: u64,
        query: Query,
        hour: Option<u32>,
        version: ReportVersion,
    ) {
        self.request_read(ReadTarget::Ranking(hour, version), id, query);
    }

    pub fn cancel_ranking(&self) {
        self.reports.lock().unwrap().cancel(Slot::Ranking);
    }

    pub fn refresh_main(&self, request_id: u64, query: Query) {
        self.request_read(ReadTarget::Refresh, request_id, query);
    }

    pub fn refresh_usage_labels(
        &self,
        id: u64,
        version: ReportVersion,
        page: &crate::domain::UsagePage,
        receipt: super::LabelReceipt,
    ) {
        self.refresh_labels(Slot::UsagePage, id, version, Visible::usage(page), receipt);
    }

    pub fn refresh_analysis_labels(
        &self,
        id: u64,
        version: ReportVersion,
        selection: &Selection,
        page: &crate::store::analysis::Analysis,
        receipt: super::LabelReceipt,
    ) {
        self.refresh_labels(
            Slot::Analysis,
            id,
            version,
            Visible::analysis(selection, page),
            receipt,
        );
    }

    fn refresh_labels(
        &self,
        slot: Slot,
        id: u64,
        version: ReportVersion,
        mut visible: Visible,
        receipt: super::LabelReceipt,
    ) {
        visible.receipt = receipt;
        self.request_read(
            ReadTarget::Labels(slot, version, visible),
            id,
            Query::default(),
        );
    }

    pub fn request_analysis(
        &self,
        request_id: u64,
        query: Query,
        version: crate::domain::ReportVersion,
        selection: Selection,
    ) {
        self.request_read(ReadTarget::Analysis(version, selection), request_id, query);
    }

    pub fn cancel_analysis(&self) {
        self.reports.lock().unwrap().cancel(Slot::Analysis);
    }

    pub fn request_report(&self, target: ReportTarget, request_id: u64, query: Query) {
        self.request_read(ReadTarget::Report(target), request_id, query);
    }

    pub fn request_usage_page(
        &self,
        request_id: u64,
        query: Query,
        options: UsageOptions,
        position: UsagePosition,
    ) {
        self.request_read(ReadTarget::UsagePage(options, position), request_id, query);
    }

    pub fn request_usage_summary(
        &self,
        request_id: u64,
        query: Query,
        options: UsageOptions,
        version: ReportVersion,
    ) {
        self.request_read(
            ReadTarget::UsageSummary(options, version),
            request_id,
            query,
        );
    }

    pub fn request_coverage(
        &self,
        request_id: u64,
        start: Option<NaiveDate>,
        end: Option<NaiveDate>,
    ) {
        self.request_read(
            ReadTarget::Coverage,
            request_id,
            Query {
                start,
                end,
                ..Query::default()
            },
        );
    }

    fn request_read(&self, target: ReadTarget, request_id: u64, query: Query) {
        self.reports.lock().unwrap().push(ReadRequest {
            desktop: self.desktop_reports,
            ..ReadRequest::new(target, request_id, query)
        });
        // A queued wakeup is enough for all pending reads.
        let _ = self.report_ready.try_send(());
    }

    pub fn cancel_report(&self, target: ReportTarget) {
        let mut queue = self.reports.lock().unwrap();
        queue.cancel(Slot::Report(target));
        if target == ReportTarget::Main {
            queue.cancel(Slot::Ranking);
            queue.cancel(Slot::UsagePage);
            queue.cancel(Slot::UsageSummary);
            queue.cancel(Slot::Coverage);
            queue.cancel(Slot::Analysis);
        }
    }

    pub fn cancel_usage_page(&self) {
        let mut queue = self.reports.lock().unwrap();
        queue.cancel(Slot::UsagePage);
        queue.cancel(Slot::UsageSummary);
    }

    pub fn cancel_coverage(&self) {
        self.reports.lock().unwrap().cancel(Slot::Coverage);
    }

    pub fn release_report_cache(&self) {
        self.reports.lock().unwrap().release_cache = true;
        let _ = self.report_ready.try_send(());
    }
}

pub(super) fn run_reports(
    database: &Path,
    reports: &Mutex<ReadQueue>,
    wakeups: Receiver<()>,
    settings: &Mutex<SettingsState>,
    updates: &UpdateSender,
) {
    let mut reader: Option<ReportReader> = None;
    loop {
        let (next, release_cache) = {
            let mut queue = reports.lock().unwrap();
            let next = queue.next();
            let release_cache = next.is_none() && std::mem::take(&mut queue.release_cache);
            (next, release_cache)
        };
        let Some(request) = next else {
            if release_cache {
                // Closing also returns SQLite's private temp file, including
                // pages from previously dropped or rolled-back rankings.
                reports.lock().unwrap().interrupt = None;
                if let Some(reader) = reader.take() {
                    reader.release_cache();
                }
                updates.publish(Update::ReportCacheReleased);
            }
            if wakeups.recv().is_err() {
                return;
            }
            continue;
        };
        #[cfg(feature = "diagnostics")]
        let measurement = crate::diagnostics::active().then(|| request.measure());
        let result = (|| {
            if reader.is_none() {
                let opened = ReportReader::open(database)?;
                reports.lock().unwrap().interrupt = Some(opened.interrupt_handle());
                reader = Some(opened);
            }
            let reader = reader.as_ref().unwrap();
            if let ReadTarget::Labels(_, version, visible) = &request.target {
                let (paths, generation, broken) = {
                    let state = settings.lock().unwrap();
                    (
                        state.preferences.paths.clone(),
                        state.paths_generation,
                        state.config_error,
                    )
                };
                let should_yield = || {
                    let q = reports.lock().unwrap();
                    q.active.is_none()
                        || q.pending
                            .iter()
                            .any(|r| !matches!(r.target, ReadTarget::Labels(..)))
                        || settings.lock().unwrap().paths_generation != generation
                };
                let labels = if broken {
                    Default::default()
                } else {
                    visible.resolve(
                        reader,
                        &paths,
                        |key| {
                            settings
                                .lock()
                                .unwrap()
                                .preferences
                                .analysis_names
                                .contains_key(key)
                        },
                        should_yield,
                    )
                };
                if should_yield() {
                    return Ok(None);
                }
                if !reader.matches_version(*version) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                return Ok(Some(Update::Labels {
                    request_id: request.id,
                    version: *version,
                    paths_generation: generation,
                    labels,
                }));
            }
            let review_luna = settings.lock().unwrap().preferences.codex_review_luna;
            request.execute(reader, review_luna, || {
                reports.lock().unwrap().should_yield()
            })
        })();
        if result.is_err() {
            // Reopen after SQLite errors, including a forcibly interrupted
            // statement, so a retried read always takes a fresh snapshot.
            reports.lock().unwrap().interrupt = None;
            reader = None;
        }
        #[cfg(feature = "diagnostics")]
        let failed = result.as_ref().is_err_and(|e| {
            e.sqlite_error_code() != Some(rusqlite::ErrorCode::OperationInterrupted)
        });
        let mut queue = reports.lock().unwrap();
        #[cfg(feature = "diagnostics")]
        let cancelled = queue.active.is_none();
        let update = queue.finish(request, result);
        drop(queue);
        #[cfg(feature = "diagnostics")]
        if let Some(measurement) = measurement {
            measurement.finish(update.as_ref(), cancelled, failed);
        }
        if let Some(update) = update {
            updates.publish(update);
        }
    }
}

#[cfg(test)]
mod tests {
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
        let mut projected =
            ReadRequest::new(ReadTarget::Ranking(Some(10), version), 3, query.clone());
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
    fn quick_report_overtakes_a_queued_page_during_a_pending_write_on_one_hundred_thousand_records()
    {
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
}
