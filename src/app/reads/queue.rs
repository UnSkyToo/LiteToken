//! Coalescing, interruption, retry and deferred label priority. No connection ownership.
use super::{ReadRequest, ReadTarget, ReportTarget, Slot, Update};
use crate::collect::titles::Visible;
use std::collections::VecDeque;

// A page owns both reads for cancellation, but only a numeric query
// may supersede another numeric query.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Work {
    Query(Slot),
    Labels(Slot),
}

impl ReadTarget {
    fn work(&self) -> Work {
        match self {
            Self::Labels(slot, ..) => Work::Labels(*slot),
            _ => Work::Query(self.slot()),
        }
    }
}

#[derive(Default)]
pub(in crate::app) struct ReadQueue {
    pub(super) pending: VecDeque<ReadRequest>,
    // Only the reader starts work. A replacement or close invalidates its
    // current slot until it finishes, even if the same view reopens meanwhile.
    pub(super) active: Option<Work>,
    // Row polling cannot see work SQLite performs before the next result
    // (sparse WHERE, DISTINCT and temporary sorts).
    pub(super) interrupt: Option<rusqlite::InterruptHandle>,
    pub(super) release_cache: bool,
}

impl ReadQueue {
    fn interrupt_active(&self) {
        if self.active.is_some()
            && let Some(handle) = &self.interrupt
        {
            handle.interrupt();
        }
    }

    pub(super) fn cancel(&mut self, slot: Slot) {
        if self.active == Some(Work::Query(slot)) || self.active == Some(Work::Labels(slot)) {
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

    pub(super) fn push(&mut self, request: ReadRequest) {
        let slot = request.target.slot();
        // The incoming labels still describe the old page. Completion of
        // the new query schedules its own labels from the returned rows.
        if matches!(request.target, ReadTarget::Labels(..))
            && (self.active == Some(Work::Query(slot))
                || self
                    .pending
                    .iter()
                    .any(|r| r.target.work() == Work::Query(slot)))
        {
            #[cfg(feature = "diagnostics")]
            if crate::diagnostics::active() {
                request.measure().finish(None, true, false);
            }
            return;
        }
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

    pub(super) fn next(&mut self) -> Option<ReadRequest> {
        let at = self
            .pending
            .iter()
            .position(|r| !matches!(r.target, ReadTarget::Labels(..)))
            .unwrap_or(0);
        let request = self.pending.remove(at)?;
        self.active = Some(request.target.work());
        Some(request)
    }

    pub(super) fn should_yield(&self) -> bool {
        self.active.is_none()
            || self
                .pending
                .front()
                .is_some_and(|request| request.target.slot() == Slot::Report(ReportTarget::Quick))
    }

    pub(super) fn finish(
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
