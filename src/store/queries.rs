//! Entry points for one reader. A view selects the snapshot mode and the
//! corresponding projection together. Cancellation stays with the caller.
use super::read::{
    self, ReportMode, coverage_in_timezone, detail_summary_in_timezone, detail_time,
    report_snapshot, snapshot_version,
};
use super::{ReportReader, details, rollups, schema};
use crate::domain::{
    Query, Report, ReportVersion, SourceCoverages, Totals, UsageOptions, UsagePage, UsagePosition,
};
use crate::reporting::{Projection, ReportBuilder};
use chrono::Local;
use rusqlite::Connection;
use std::path::Path;

pub(crate) enum ReportView {
    Standard,
    Overview { compact: bool },
    Tray { compact: bool },
}

impl ReportReader {
    pub(crate) fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = read::open_read_only(path)?;
        schema::require_current(&connection)?;
        schema::require_layout(&connection)?;
        Ok(Self::from_connection(connection))
    }

    pub(super) fn from_connection(connection: Connection) -> Self {
        Self {
            connection,
            analysis_spill: Default::default(),
            analysis_cache: Default::default(),
        }
    }

    pub(crate) fn matches_version(&self, expected: ReportVersion) -> bool {
        snapshot_version(&self.connection, expected.review_luna) == Ok(expected)
    }

    pub(crate) fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.connection.get_interrupt_handle()
    }

    pub(crate) fn report_for(
        &self,
        query: &Query,
        codex_review_luna: bool,
        view: ReportView,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        let (mode, projection) = match view {
            ReportView::Standard => (ReportMode::Standard, Projection::Full),
            ReportView::Overview { compact } => (
                ReportMode::Compare(Local::now().naive_local()),
                if compact {
                    Projection::Overview
                } else {
                    Projection::Full
                },
            ),
            ReportView::Tray { compact } => (
                ReportMode::Tray,
                if compact {
                    Projection::Tray
                } else {
                    Projection::Full
                },
            ),
        };
        report_snapshot(
            &self.connection,
            query,
            &Local,
            codex_review_luna,
            mode,
            projection,
            should_yield,
        )
    }

    #[cfg(test)]
    pub(crate) fn tray_report_interruptible(
        &self,
        query: &Query,
        codex_review_luna: bool,
        compact: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        self.report_for(
            query,
            codex_review_luna,
            ReportView::Tray { compact },
            should_yield,
        )
    }

    pub(crate) fn report_interruptible(
        &self,
        query: &Query,
        codex_review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        self.report_for(query, codex_review_luna, ReportView::Standard, should_yield)
    }

    #[cfg(test)]
    pub(crate) fn comparison_report_interruptible(
        &self,
        query: &Query,
        codex_review_luna: bool,
        compact: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        self.report_for(
            query,
            codex_review_luna,
            ReportView::Overview { compact },
            should_yield,
        )
    }

    pub(crate) fn coverage_interruptible(
        &self,
        dates: &Query,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<SourceCoverages>> {
        coverage_in_timezone(&self.connection, dates, &Local, should_yield)
    }

    #[cfg(test)]
    pub(crate) fn report(
        &self,
        query: &Query,
        codex_review_luna: bool,
    ) -> rusqlite::Result<Report> {
        read::report_in_timezone(&self.connection, query, &Local, codex_review_luna)
    }

    #[cfg(test)]
    pub(crate) fn coverage(&self, dates: &Query) -> rusqlite::Result<SourceCoverages> {
        self.coverage_interruptible(dates, || false)
            .map(|c| c.expect("uninterrupted coverage"))
    }

    #[cfg(test)]
    pub(crate) fn usage_page(
        &self,
        query: &Query,
        options: UsageOptions,
        position: &UsagePosition,
        codex_review_luna: bool,
    ) -> rusqlite::Result<UsagePage> {
        details::page(
            &self.connection,
            query,
            &Local,
            options,
            position,
            codex_review_luna,
        )
    }

    pub(crate) fn usage_page_interruptible(
        &self,
        query: &Query,
        options: UsageOptions,
        position: &UsagePosition,
        codex_review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<UsagePage>> {
        details::page_interruptible(
            &self.connection,
            query,
            &Local,
            options,
            position,
            codex_review_luna,
            should_yield,
        )
    }

    // The chart may represent a local hour (including both DST folds), a
    // calendar day, or several whole buckets. Reuse the same usage scan as
    // the detail summary; never group a page of individual records.
    pub(crate) fn ranking(
        &self,
        query: &Query,
        hour: Option<u32>,
        review_luna: bool,
        compact: bool,
        mut should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        let snapshot = self.connection.unchecked_transaction()?;
        let version = snapshot_version(&snapshot, review_luna)?;
        let mut builder = ReportBuilder::new(if compact {
            Projection::Ranking
        } else {
            Projection::Full
        });
        let usage = rollups::Read::Usage {
            review_luna,
            by_hour: hour.is_some(),
        };
        if !usage.visit(
            &snapshot,
            query,
            &Local,
            &[],
            &mut should_yield,
            |date, timestamp, app, model, part, review| {
                if hour.is_none() || detail_time(&Local, timestamp, query, hour).is_some() {
                    builder.add(date, app, model, part, review);
                }
            },
        )? || should_yield()
        {
            return Ok(None);
        }
        snapshot.commit()?;
        Ok(Some((version, builder.finish(query.group))))
    }

    pub(crate) fn detail_summary(
        &self,
        query: &Query,
        options: UsageOptions,
        review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Totals)>> {
        detail_summary_in_timezone(
            &self.connection,
            query,
            options,
            &Local,
            review_luna,
            should_yield,
        )
    }

    pub(crate) fn release_cache(&self) {
        self.analysis_cache.take();
        self.analysis_spill.take();
        let _ = super::analysis::spill::clear(&self.connection);
        self.connection.flush_prepared_statement_cache();
        let _ = self.connection.release_memory();
    }
}
