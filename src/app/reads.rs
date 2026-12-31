//! Backend submission and the single reader loop. Scheduling and callback
//! decisions are kept independent of connection and settings lifetimes.
mod queue;
mod request;
#[cfg(test)]
mod tests;

pub(super) use queue::ReadQueue;
use request::{ReadRequest, ReadTarget, Slot};

use std::path::Path;
use std::sync::{Mutex, mpsc::Receiver};

use chrono::NaiveDate;

use super::{Backend, ReportTarget, SettingsState, Update, UpdateSender};
use crate::collect::titles::Visible;
use crate::domain::{Query, ReportVersion, UsageOptions, UsagePosition};
use crate::store::ReportReader;
use crate::store::analysis::Selection;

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

    // The desktop pin can refresh its overview on a version mismatch.
    // Compact projection alone must not change request_ranking callbacks.
    #[doc(hidden)]
    pub fn request_pinned_ranking(
        &self,
        id: u64,
        query: Query,
        hour: Option<u32>,
        version: ReportVersion,
    ) {
        self.request_read(ReadTarget::PinnedRanking(hour, version), id, query);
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
