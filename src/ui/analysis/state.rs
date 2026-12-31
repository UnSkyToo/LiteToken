//! Analysis scope, retained results and feedback for the current request.
use crate::domain::{Query, ReportVersion};
use crate::ui::{DateBounds, PageLabels};
use litetoken::i18n::t;
use litetoken::store::analysis::{Analysis, Bucket, Selection};

#[derive(Default)]
pub(in crate::ui) struct State {
    pub(super) selection: Selection,
    pub(super) filter: Option<ChangeFilter>,
    pub(super) parents: Vec<Selection>,
    pub(super) pending: Option<u64>,
    pub(in crate::ui) page_labels: PageLabels,
    pub(super) version: Option<ReportVersion>,
    pub(super) dates: Option<DateBounds>,
    pub(super) result: Option<Box<Analysis>>,
    // A failed refresh may show this page read-only, but never for a different scope.
    pub(super) requested: Option<(Query, Selection)>,
    pub(super) message: String,
    pub(super) load: ListLoad,
    pub(super) selected_review: Option<usize>,
    pub(super) saving_review: bool,
}

// A transient load state ends when the next request starts, even when
// retrying the same snapshot. Keep it separate from saved-name notices.
#[derive(Default, PartialEq)]
pub(super) enum ListLoad {
    #[default]
    Ready,
    Refreshing,
    Failed,
}

pub(super) enum ChangeFilter {
    Model(String),
    Source(String),
}

impl State {
    pub(super) fn set_snapshot(&mut self, version: ReportVersion, dates: DateBounds) {
        self.load = ListLoad::Ready;
        if self.version.is_some_and(|old| old != version)
            || self.dates.is_some_and(|old| old != dates)
        {
            if self.selection.page != 0 {
                self.message = t::scope_reset().into();
            }
            self.selection.page = 0;
            for previous in &mut self.parents {
                previous.page = 0;
            }
        }
        self.version = Some(version);
        self.dates = Some(dates);
    }

    // A comparison drill-down only narrows this browser. Leave the dashboard's
    // dates, filters and ranking page intact for the return trip.
    pub(super) fn query(&self, displayed: &Query) -> Query {
        let mut query = displayed.clone();
        match &self.filter {
            Some(ChangeFilter::Model(name)) => query.model = Some(name.clone()),
            Some(ChangeFilter::Source(name)) => query.source = Some(name.clone()),
            None => {}
        }
        query
    }

    pub(super) fn prepare_page(&mut self, query: &Query) {
        let same_page = self
            .requested
            .as_ref()
            .is_some_and(|(q, s)| q == query && s == &self.selection);
        if !same_page || self.selection.review {
            self.result = None;
        }
        self.requested = Some((query.clone(), self.selection.clone()));
    }

    pub(in crate::ui) fn reviewed(&mut self, result: Result<bool, String>) {
        if !self.saving_review {
            return;
        }
        self.saving_review = false;
        self.selected_review = None;
        if result.is_ok() {
            self.version = None;
        }
        self.message = match result {
            Ok(true) => t::folder_saved().into(),
            Ok(false) => t::folder_changed().into(),
            Err(message) => message,
        };
    }
    pub(in crate::ui) fn apply(&mut self, id: u64, result: Option<Box<Analysis>>) -> bool {
        if self.pending != Some(id) {
            return false;
        }
        self.pending = None;
        match result {
            None => {
                self.load = ListLoad::Failed;
                self.message.clear();
            }
            Some(data) if data.stale => {
                self.load = ListLoad::Refreshing;
                self.message.clear();
                return true;
            }
            Some(data) => {
                self.selection.page = data.page;
                if let Some((_, requested)) = &mut self.requested {
                    requested.page = data.page;
                }
                self.page_labels.request = Some(id);
                self.result = Some(data);
            }
        }
        false
    }

    pub(super) fn prepare_labels(
        &mut self,
        id: u64,
        keep: bool,
    ) -> Option<(&Selection, &Analysis, litetoken::app::LabelReceipt)> {
        let page = self.result.as_mut()?;
        if !keep {
            litetoken::app::Labels::default().apply_analysis(page);
        }
        // Retained rows may need clearing after a settings change, but
        // their replacement will schedule its own lookup on arrival.
        if self.pending.is_some() || self.selection.page != page.page {
            return None;
        }
        let receipt = self.page_labels.refresh(id, keep);
        Some((&self.selection, page, receipt))
    }

    pub(in crate::ui) fn labels(&mut self, id: u64, labels: litetoken::app::Labels) -> bool {
        let Some(page) = self.result.as_mut() else {
            return false;
        };
        if !self.page_labels.accept(id, &labels) {
            return false;
        }
        labels.apply_analysis(page);
        true
    }

    pub(super) fn current(&self) -> Option<&Bucket> {
        self.selection
            .session
            .as_ref()
            .or(self.selection.directory.as_ref())
    }

    pub(in crate::ui) fn saved(&mut self, saved: bool) {
        self.message = if saved {
            t::name_saved()
        } else {
            t::name_error()
        }
        .into();
    }
}
