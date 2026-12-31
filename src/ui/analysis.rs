//! On-demand attribution browser. Keep navigation independent of the dashboard
//! so that closing it never changes the selected chart, period, or scroll.
use super::{
    Metric, Ui,
    slint_main::{self, AnalysisLine, AnalysisView, GroupSort, list},
    usage_details,
    view::{analysis_tokens, date_text, join_parts, model_name},
    with_ui,
};
#[cfg(test)]
use crate::domain::ReportVersion;
use crate::domain::{Totals, app_label};
use crate::pricing::usd;
#[cfg(test)]
use chrono::TimeZone;
use chrono::{Local, NaiveDate};
use litetoken::i18n::t;
use litetoken::store::analysis::{
    Analysis, Bucket, Dimension, Inference, PAGE_SIZE, Selection, Sort,
};

mod presentation;
pub(super) use presentation::view;
#[cfg(test)]
use presentation::{display_title, fill_cards, group_share, inference_controls, last_activity};

mod state;
pub(super) use state::State;
use state::{ChangeFilter, ListLoad};

impl State {
    pub(super) fn refresh_labels(
        &mut self,
        backend: &litetoken::app::Backend,
        id: u64,
        keep: bool,
    ) {
        if let (Some(version), Some(page)) = (self.version, self.result.as_mut()) {
            let receipt = self.page_labels.refresh(id, keep);
            if !keep {
                litetoken::app::Labels::default().apply_analysis(page);
            }
            backend.refresh_analysis_labels(id, version, &self.selection, page, receipt);
        }
    }
}

pub(super) fn reload(ui: &mut Ui) {
    let (Some(state), Some(shown)) = (&mut ui.analysis, &ui.main.report) else {
        return;
    };
    if ui.main.surface.pending() || ui.main.surface.failed() {
        return;
    }
    state.set_snapshot(shown.version, (shown.query.start, shown.query.end));
    state.selected_review = None;
    ui.next_request = ui.next_request.wrapping_add(1);
    let query = state.query(&shown.query);
    state.prepare_page(&query);
    state.page_labels = Default::default();
    state.pending = Some(ui.next_request);
    ui.backend.request_analysis(
        ui.next_request,
        query,
        shown.version,
        state.selection.clone(),
    );
}

pub(super) fn verify(value: slint::SharedString) {
    with_ui(|ui| {
        let Some(state) = ui.analysis.as_mut() else {
            return;
        };
        let Some(key @ Bucket::Known(_)) = state.selection.directory.as_ref() else {
            return;
        };
        state.message = if key.matches_directory(&value) {
            t::path_matched()
        } else {
            t::path_mismatch()
        }
        .into();
    });
    slint_main::refresh();
}

pub(super) fn label(value: slint::SharedString) {
    with_ui(|ui| {
        let Some(state) = ui.analysis.as_mut() else {
            return;
        };
        let Some(Bucket::Known(key)) = state.current() else {
            return;
        };
        state.message = match ui.backend.set_analysis_label(key.to_owned(), &value) {
            Ok(()) => t::saving().into(),
            Err(message) => message,
        };
    });
    slint_main::refresh();
}

fn initial_sort(cost: bool) -> Sort {
    if cost { Sort::Cost } else { Sort::Tokens }
}

pub(super) fn open_change(by_model: bool, key: slint::SharedString, cost: bool) {
    with_ui(|ui| {
        let filter = if by_model {
            ChangeFilter::Model(key.to_string())
        } else {
            ChangeFilter::Source(key.to_string())
        };
        ui.analysis = Some(State {
            filter: Some(filter),
            selection: Selection {
                sort: initial_sort(cost),
                ..Default::default()
            },
            ..Default::default()
        });
        reload(ui);
    });
    slint_main::refresh();
}

pub(super) fn action(code: i32) {
    if code == 7 {
        super::request(super::Kind::Main);
        return;
    }
    let mut fee = None;
    with_ui(|ui| {
        // The overview can enter comparison directly. Start the first group
        // query only when the user actually selects sessions or directories.
        if code == 0 || (ui.analysis.is_none() && matches!(code, 3 | 4)) {
            ui.analysis = Some(State {
                selection: Selection {
                    dimension: if code == 4 {
                        Dimension::Directory
                    } else {
                        Dimension::Session
                    },
                    sort: initial_sort(ui.main.metric == Metric::Cost),
                    ..Default::default()
                },
                ..Default::default()
            });
            reload(ui);
            return;
        }
        if code == 2 {
            ui.backend.cancel_analysis();
            ui.analysis = None;
            return;
        }
        let Some(state) = ui.analysis.as_mut() else {
            return;
        };
        if state.saving_review
            || (code != 1 && (ui.main.surface.pending() || ui.main.surface.failed()))
        {
            return;
        }
        state.message.clear();
        match code {
            -5 if state.selection.review => {
                state.selected_review = None;
                return;
            }
            -4 if state.selection.review => {
                let (Some(data), Some(index), Some(version)) =
                    (&state.result, state.selected_review, state.version)
                else {
                    return;
                };
                let Some(review) = data.reviews.get(index) else {
                    return;
                };
                if !review.confirmed && !data.directory_paths.contains_key(&review.directory) {
                    return;
                }
                let job = litetoken::app::DataJob::ReviewDirectory {
                    version,
                    review: review.clone(),
                };
                match ui.backend.run_data_job(job) {
                    Ok(()) => state.saving_review = true,
                    Err(message) => state.message = message,
                }
                return;
            }
            -3 if state.selection.dimension == Dimension::Directory && !state.selection.review => {
                state.parents.push(state.selection.clone());
                state.selection.review = true;
                state.selection.page = 0;
            }
            -2 if state.selection.dimension == Dimension::Directory
                && !state.selection.confirmed_only =>
            {
                state.selection.exclude_agents = !state.selection.exclude_agents;
                state.selection.page = 0;
            }
            -1 if state.selection.dimension == Dimension::Directory => {
                state.selection.confirmed_only = !state.selection.confirmed_only;
                state.selection.page = 0;
            }
            1 => {
                if state.selected_review.take().is_some() {
                    return;
                }
                if let Some(previous) = state.parents.pop() {
                    state.selection = previous;
                    state.pending = None;
                    state.result = None;
                } else {
                    return;
                }
            }
            3 | 4 => {
                state.parents.clear();
                state.selection = Selection {
                    dimension: if code == 3 {
                        Dimension::Session
                    } else {
                        Dimension::Directory
                    },
                    sort: state.selection.sort,
                    confirmed_only: state.selection.confirmed_only,
                    exclude_agents: state.selection.exclude_agents,
                    ..Default::default()
                };
            }
            5 | 6 | -6 => {
                state.selection.sort = match code {
                    5 => Sort::Tokens,
                    6 => Sort::Cost,
                    _ => Sort::Recent,
                };
                state.selection.page = 0;
            }
            8 => state.selection.page = state.selection.page.saturating_sub(1),
            9 if state.result.as_ref().is_some_and(|r| r.has_next) => state.selection.page += 1,
            10.. => {
                let Some(data) = &state.result else { return };
                let i = (code - 10) as usize;
                if state.selection.review {
                    if data.reviews.get(i).is_some() {
                        state.selected_review = Some(i)
                    }
                    return;
                }
                if state.selection.session.is_some() {
                    fee = data.events.get(i).map(|record| {
                        usage_details::record_fee(record, |key| ui.backend.analysis_label(key))
                    });
                    return;
                }
                let Some(row) = data.rows.get(i) else { return };
                state.parents.push(state.selection.clone());
                if state.selection.dimension == Dimension::Directory {
                    state.selection.directory = Some(row.key.clone());
                    state.selection.dimension = Dimension::Session;
                } else {
                    state.selection.session = Some(row.key.clone());
                }
                state.selection.page = 0;
            }
            _ => return,
        }
        reload(ui);
    });
    if let Some(fee) = fee
        && let Some(window) = slint_main::main_window()
    {
        window.invoke_show_record_fee(code - 10, fee);
    } else {
        slint_main::refresh();
    }
}

#[cfg(test)]
mod tests;
