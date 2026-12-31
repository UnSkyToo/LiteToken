//! Apply a batch of worker messages while Ui is borrowed, then update
//! Slint once per affected surface after releasing the borrow.
#[cfg(feature = "diagnostics")]
use super::measurements;
use super::{
    DisplayedReport, Kind, Language, Query, Report, ReportLoad, ReportVersion, SettingsWrite,
    SyncStatus, Ui, Update, analysis, display_language, refresh, request_rank, request_view,
    slint_main, sync_details, usage_details, win32, with_ui,
};

fn refresh_labels(ui: &mut Ui, keep: bool) {
    let Some(report) = ui.main.report.as_ref() else {
        return;
    };
    ui.next_request = ui.next_request.wrapping_add(1);
    ui.main
        .usage_details
        .refresh_labels(&ui.backend, ui.next_request, report.version, keep);
    if let Some(state) = ui.analysis.as_mut() {
        ui.next_request = ui.next_request.wrapping_add(1);
        state.refresh_labels(&ui.backend, ui.next_request, keep);
    }
}

#[derive(Default)]
struct Updates {
    refresh: bool,
    rank_refresh: bool,
    background: bool,
    main_changed: bool,
    quick_changed: bool,
    details_changed: bool,
    usage_reload: bool,
    usage_changed: bool,
    sync_changed: bool,
    tray_usage_ready: bool,
    released: bool,
    settings_saved: Option<(bool, Language)>,
}

pub(super) fn drain_updates() {
    let Some(updates) = with_ui(|ui| {
        let mut updates = Updates::default();
        while let Some(message) = ui.backend.try_recv() {
            updates.apply(ui, message);
        }
        updates.release_idle(ui);
        updates
    }) else {
        return;
    };
    updates.render();
}

impl Updates {
    fn apply(&mut self, ui: &mut Ui, update: Update) {
        match update {
            Update::Report {
                request_id,
                query,
                report,
                version,
            } => self.report(ui, request_id, query, report, version),
            Update::ReportError { request_id } => self.report_error(ui, request_id),
            Update::Sync(status) => self.sync(ui, status),
            Update::Ranking { request_id, report } => {
                self.ranking(&mut ui.main, request_id, report, false);
            }
            Update::Coverage {
                request_id,
                coverage,
            } => {
                if let Some(details) = ui.sync_details.as_mut()
                    && details.request_id == request_id
                {
                    details.coverage = coverage.map_or(
                        sync_details::Coverage::Unavailable,
                        sync_details::Coverage::Ready,
                    );
                    self.details_changed = true;
                }
            }
            Update::ReportStale { request_id } => {
                if ui.is_open(Kind::Main)
                    && ui.main.usage_details.invalidate(request_id, ui.sync.busy())
                {
                    // Do not loop over a changing database during a long
                    // import. Its completion already refreshes the views.
                    self.refresh |= !ui.sync.busy();
                    self.usage_changed = true;
                } else if ui.is_open(Kind::Main) {
                    self.ranking(&mut ui.main, request_id, None, true);
                }
            }
            Update::UsageSummary { request_id, totals } => {
                if ui.is_open(Kind::Main) {
                    self.usage_changed |= ui
                        .main
                        .usage_details
                        .apply_summary(request_id, totals.as_deref());
                }
            }
            Update::UsagePage { request_id, page } => {
                if ui.is_open(Kind::Main) {
                    self.usage_changed |= ui.main.usage_details.apply(request_id, page);
                }
            }
            Update::Labels {
                request_id,
                version,
                labels,
                ..
            } => {
                if ui.is_open(Kind::Main)
                    && ui.main.surface.load == ReportLoad::Idle
                    && ui
                        .main
                        .report
                        .as_ref()
                        .is_some_and(|r| r.version == version)
                {
                    if ui.main.usage_details.labels(request_id, &labels) {
                        self.usage_changed = true;
                    } else if let Some(state) = ui.analysis.as_mut() {
                        self.main_changed |= state.labels(request_id, labels);
                    }
                }
            }
            Update::LabelSaved(saved) => {
                if saved {
                    refresh_labels(ui, false);
                }
                if let Some(state) = ui.analysis.as_mut() {
                    state.saved(saved);
                }
                self.main_changed = true;
            }
            Update::DirectoryReviewed(result) => {
                self.refresh |= result.is_ok();
                if let Some(state) = ui.analysis.as_mut() {
                    state.reviewed(result);
                }
                self.main_changed = true;
            }
            Update::Analysis { request_id, result } => {
                if let Some(state) = ui.analysis.as_mut() {
                    self.refresh |= state.apply(request_id, result) && !ui.sync.busy();
                    self.main_changed = true;
                }
            }
            Update::DataFinished(result) => {
                ui.data.active = false;
                ui.data.notice = Some(result);
                self.main_changed = true;
            }
            Update::ReportCacheReleased => {
                #[cfg(feature = "diagnostics")]
                litetoken::diagnostics::cache_released();
                self.released = true;
            }
            Update::SettingsFinished {
                request_id,
                saved,
                pricing_changed,
            } => {
                self.refresh |= pricing_changed;
                if ui.settings_write == SettingsWrite::Saving(request_id) {
                    self.settings_saved = Some((saved, ui.backend.language()));
                    if saved {
                        ui.settings_write = SettingsWrite::Idle;
                        refresh_labels(ui, false);
                    } else {
                        // The editor stays open and owns the retry message.
                        ui.settings_write = SettingsWrite::Failed(request_id);
                    }
                    self.main_changed = true;
                    self.quick_changed = true;
                }
            }
        }
    }

    fn ranking(
        &mut self,
        main: &mut super::Main,
        id: u64,
        report: Option<Box<Report>>,
        stale: bool,
    ) {
        let Some(pin) = &mut main.pinned else { return };
        if pin.request != Some(id) || (stale && main.surface.load != ReportLoad::Idle) {
            return;
        }
        pin.request = None;
        pin.report = report;
        self.main_changed = true;
        if stale && !pin.retrying {
            // Only the current pin may restart its overview. A second mismatch
            // ends this attempt at the existing manual retry action.
            pin.retrying = true;
            self.rank_refresh = true;
            main.refreshing = None;
        } else {
            pin.retrying = false;
            if stale {
                main.usage_details.fail_grouped();
            } else {
                self.usage_reload |= main.usage_details.grouped();
            }
        }
    }

    fn report(
        &mut self,
        ui: &mut Ui,
        request_id: u64,
        query: Query,
        report: Box<Report>,
        version: ReportVersion,
    ) {
        let soft = ui.main.refreshing == Some(request_id);
        if ui.is_open(Kind::Main)
            && (soft || ui.main.surface.load == ReportLoad::Pending(request_id))
        {
            ui.main.refreshing = None;
            #[cfg(feature = "diagnostics")]
            measurements::ready(Kind::Main, request_id);
            let keep = soft && ui.main.retains_page(&query, version);
            ui.main.apply_report(query, report, version);
            if keep {
                refresh_labels(ui, true);
            } else {
                ui.main.usage_details.cancel();
                ui.backend.cancel_usage_page();
                if let Some(pin) = &ui.main.pinned {
                    if ui
                        .main
                        .displayed_report()
                        .and_then(|r| {
                            r.detail_totals(
                                Some((pin.period.start, pin.period.end)),
                                pin.period.hour,
                            )
                        })
                        .is_some_and(|t| t.records > 0)
                    {
                        request_rank(ui, pin.period, pin.retrying);
                    } else {
                        ui.main.clear_pin();
                    }
                }
                analysis::reload(ui);
                self.usage_reload = true;
            }
            self.main_changed = true;
        } else if ui.is_open(Kind::Quick)
            && ui.quick.surface.load == ReportLoad::Pending(request_id)
        {
            ui.quick.surface.load = ReportLoad::Idle;
            #[cfg(feature = "diagnostics")]
            measurements::ready(Kind::Quick, request_id);
            ui.quick.report = Some(DisplayedReport {
                version,
                query,
                data: report,
            });
            self.quick_changed = true;
        }
    }

    fn report_error(&mut self, ui: &mut Ui, request_id: u64) {
        if ui.main.refreshing == Some(request_id) {
            ui.main.refreshing = None;
            ui.main.surface.load = ReportLoad::Failed;
            self.main_changed = true;
        }
        for (kind, changed) in [
            (Kind::Main, &mut self.main_changed),
            (Kind::Quick, &mut self.quick_changed),
        ] {
            if ui.is_open(kind) && ui.surface(kind).load == ReportLoad::Pending(request_id) {
                ui.surface(kind).load = ReportLoad::Failed;
                // Never relabel yesterday's cached totals as today's.
                if kind == Kind::Quick && ui.quick.displayed_dates() != ui.quick.range.bounds() {
                    ui.quick.report = None;
                }
                *changed = true;
            }
        }
    }

    fn sync(&mut self, ui: &mut Ui, status: SyncStatus) {
        // Manual refresh publishes one committed snapshot to
        // both windows before the slower historical check.
        if let SyncStatus::Progress {
            step: crate::app::SyncStep::Verifying,
            run: _run,
            ..
        } = &status
        {
            self.background = true;
            #[cfg(feature = "diagnostics")]
            for kind in [Kind::Main, Kind::Quick] {
                if ui.is_open(kind) {
                    measurements::manual_ready(kind, _run.started);
                }
            }
        }
        // All usage batches are committed before the directory
        // pass. The quick report can read dirty hours directly.
        let checking_links = |s: &SyncStatus| {
            matches!(
                s,
                SyncStatus::Progress {
                    step: crate::app::SyncStep::CodexLinks,
                    ..
                }
            )
        };
        if checking_links(&status) && !checking_links(&ui.sync) {
            self.tray_usage_ready = true;
            #[cfg(feature = "diagnostics")]
            if let SyncStatus::Progress { run, .. } = &status {
                measurements::tray_usage_ready(*run);
            }
        }
        let finished = matches!(
            status,
            SyncStatus::Finished(_) | SyncStatus::Failed | SyncStatus::IncompatibleDatabase
        );
        // A batch update must not rebuild the chart, reset its
        // hover state or recreate the tray and analysis models.
        let transition = ui.sync.busy() != status.busy() || !status.busy();
        self.details_changed |= ui.sync_details.is_some() && transition;
        ui.sync = status;
        self.sync_changed = true;
        self.background |= finished;
        self.main_changed |= transition;
        self.quick_changed |= transition;
    }

    fn release_idle(&self, ui: &Ui) {
        // A reopen, or a newer close with its own timer, invalidates an
        // outstanding idle notification. Never evict an active import.
        if self.released && !ui.has_open_report_window() && !ui.report_cache_timer.running() {
            if ui.sync.busy() {
                ui.schedule_report_cache_release();
            } else {
                #[cfg(feature = "diagnostics")]
                litetoken::diagnostics::trim(win32::release_idle_pages);
                #[cfg(not(feature = "diagnostics"))]
                win32::release_idle_pages();
            }
        }
    }

    fn render(self) {
        let request_report = self.refresh || self.background;
        let background = self.background && !self.refresh;
        let surfaces = [
            (Kind::Main, self.main_changed),
            (Kind::Quick, self.quick_changed),
        ];
        // Finishing the editor borrows Ui again. Keep a rejected draft on screen.
        if let Some((saved, language)) = self.settings_saved {
            if saved {
                display_language(language);
            }
            if let Some(window) = slint_main::main_window() {
                window.invoke_finish_settings_save(saved);
            }
        }
        // A full main refresh already binds the details and open data settings.
        let main_refreshed = request_report || self.main_changed;
        for (kind, changed) in surfaces {
            if kind == Kind::Main && self.rank_refresh {
                request_view(kind, false);
            } else if request_report || (kind == Kind::Quick && self.tray_usage_ready) {
                request_view(kind, background);
            } else if changed {
                refresh(kind);
            }
        }
        if self.sync_changed {
            slint_main::refresh_sync_feedback();
        }
        if self.details_changed && !request_report {
            slint_main::refresh_sync_details();
        }
        if self.usage_reload && (!request_report || background) {
            usage_details::first_page();
        } else if self.usage_changed && !main_refreshed {
            slint_main::refresh_usage_details();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Main, PinnedRank, RankPeriod};
    use chrono::NaiveDate;

    #[test]
    fn only_the_current_pin_can_refresh_once_after_a_stale_read() {
        let mut main = Main::new();
        let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        main.pinned = Some(PinnedRank {
            period: RankPeriod {
                start: day,
                end: day,
                hour: Some(10),
            },
            retrying: false,
            request: Some(2),
            report: None,
        });
        let mut updates = Updates::default();
        updates.ranking(&mut main, 1, None, true);
        updates.ranking(&mut main, 1, Some(Box::default()), false);
        assert!(!updates.rank_refresh && !updates.main_changed);
        assert_eq!(main.pinned.as_ref().unwrap().request, Some(2));
        updates.ranking(&mut main, 2, None, true);
        assert!(updates.rank_refresh && !updates.refresh);
        let pin = main.pinned.as_mut().unwrap();
        assert!(pin.retrying && pin.request.is_none());
        pin.request = Some(4);
        let mut retry = Updates::default();
        retry.ranking(&mut main, 2, Some(Box::default()), false);
        assert!(!retry.main_changed);
        retry.ranking(&mut main, 4, None, true);
        let pin = main.pinned.as_mut().unwrap();
        assert!(retry.main_changed && !retry.rank_refresh && !retry.refresh);
        assert!(pin.request.is_none() && pin.report.is_none() && !pin.retrying);

        pin.request = Some(5);
        let mut error = Updates::default();
        error.ranking(&mut main, 5, None, false);
        assert!(error.main_changed && !error.rank_refresh && !error.refresh);
        main.clear_pin();
        error.ranking(&mut main, 5, None, true);
        assert!(!error.rank_refresh && main.pinned.is_none());
    }
}
