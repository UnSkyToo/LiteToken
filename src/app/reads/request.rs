//! The request contract and per-operation translation to Backend callbacks.
use super::{ReportTarget, Update};
use crate::collect::titles::Visible;
use crate::domain::{Query, ReportVersion, UsageOptions, UsagePosition};
use crate::store::{ReportReader, ReportView, analysis::Selection};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Report(ReportTarget),
    Coverage,
    Ranking,
    Analysis,
    UsagePage,
    UsageSummary,
}

pub(super) enum ReadTarget {
    Refresh,
    Labels(Slot, ReportVersion, Visible),
    Report(ReportTarget),
    Coverage,
    Ranking(Option<u32>, ReportVersion),
    PinnedRanking(Option<u32>, ReportVersion),
    Analysis(crate::domain::ReportVersion, Selection),
    UsagePage(UsageOptions, UsagePosition),
    UsageSummary(UsageOptions, ReportVersion),
}

impl ReadTarget {
    pub(super) fn slot(&self) -> Slot {
        match self {
            Self::Refresh => Slot::Report(ReportTarget::Main),
            Self::Labels(slot, ..) => *slot,
            Self::Report(target) => Slot::Report(*target),
            Self::Coverage => Slot::Coverage,
            Self::Ranking(..) | Self::PinnedRanking(..) => Slot::Ranking,
            Self::Analysis(..) => Slot::Analysis,
            Self::UsagePage(..) => Slot::UsagePage,
            Self::UsageSummary(..) => Slot::UsageSummary,
        }
    }
}

pub(super) struct ReadRequest {
    pub(super) desktop: bool,
    pub(super) target: ReadTarget,
    pub(super) id: u64,
    pub(super) query: Query,
    #[cfg(feature = "diagnostics")]
    pub(super) queued: std::time::Instant,
}

impl ReadRequest {
    pub(super) fn new(target: ReadTarget, id: u64, query: Query) -> Self {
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
    pub(super) fn measure(&self) -> crate::diagnostics::Read {
        use crate::store::analysis::Dimension;
        let (kind, options) = match &self.target {
            ReadTarget::Report(ReportTarget::Main) => ("overview", None),
            ReadTarget::Report(ReportTarget::Quick) => ("tray", None),
            ReadTarget::Refresh => ("refresh", None),
            ReadTarget::Labels(..) => ("labels", None),
            ReadTarget::Coverage => ("coverage", None),
            ReadTarget::Ranking(..) | ReadTarget::PinnedRanking(..) => ("ranking", None),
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

    pub(super) fn execute(
        &self,
        reader: &ReportReader,
        review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<Update>> {
        let request_id = self.id;
        Ok(match &self.target {
            ReadTarget::Ranking(hour, expected) | ReadTarget::PinnedRanking(hour, expected) => {
                reader
                    .ranking(&self.query, *hour, review_luna, self.desktop, should_yield)?
                    .map(|(version, report)| {
                        if version != *expected
                            && matches!(self.target, ReadTarget::PinnedRanking(..))
                        {
                            Update::ReportStale { request_id }
                        } else {
                            Update::Ranking {
                                request_id,
                                report: (version == *expected).then(|| Box::new(report)),
                            }
                        }
                    })
            }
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
            ReadTarget::Refresh | ReadTarget::Report(_) => reader
                .report_for(
                    &self.query,
                    review_luna,
                    match self.target.slot() {
                        Slot::Report(ReportTarget::Main) => ReportView::Overview {
                            compact: self.desktop,
                        },
                        Slot::Report(ReportTarget::Quick) => ReportView::Tray {
                            compact: self.desktop,
                        },
                        _ => unreachable!(),
                    },
                    should_yield,
                )?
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

    pub(super) fn error(&self) -> Update {
        let request_id = self.id;
        match self.target {
            ReadTarget::Analysis(..) => Update::Analysis {
                request_id,
                result: None,
            },
            ReadTarget::Labels(..) => unreachable!(),
            ReadTarget::Refresh | ReadTarget::Report(_) => Update::ReportError { request_id },
            ReadTarget::Ranking(..) | ReadTarget::PinnedRanking(..) => Update::Ranking {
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
