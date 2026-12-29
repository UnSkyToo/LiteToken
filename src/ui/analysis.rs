//! On-demand attribution browser. Keep navigation independent of the dashboard
//! so that closing it never changes the selected chart, period, or scroll.
use super::{
    Metric, Ui,
    slint_main::{self, AnalysisLine, AnalysisView, GroupSort, list},
    usage_details,
    view::{analysis_tokens, date_text, join_parts, model_name},
    with_ui,
};
use crate::domain::{ReportVersion, Totals, app_label};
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

#[derive(Default)]
pub(super) struct State {
    selection: Selection,
    filter: Option<ChangeFilter>,
    parents: Vec<Selection>,
    pending: Option<u64>,
    pub(super) page_labels: super::PageLabels,
    version: Option<ReportVersion>,
    dates: Option<super::DateBounds>,
    result: Option<Box<Analysis>>,
    // A failed refresh may show this page read-only, but never for a different scope.
    requested: Option<(super::Query, Selection)>,
    message: String,
    load: ListLoad,
    selected_review: Option<usize>,
    saving_review: bool,
}

// A transient load state ends when the next request starts, even when
// retrying the same snapshot. Keep it separate from saved-name notices.
#[derive(Default, PartialEq)]
enum ListLoad {
    #[default]
    Ready,
    Refreshing,
    Failed,
}

enum ChangeFilter {
    Model(String),
    Source(String),
}

impl State {
    fn set_snapshot(&mut self, version: ReportVersion, dates: super::DateBounds) {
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
    fn query(&self, displayed: &super::Query) -> super::Query {
        let mut query = displayed.clone();
        match &self.filter {
            Some(ChangeFilter::Model(name)) => query.model = Some(name.clone()),
            Some(ChangeFilter::Source(name)) => query.source = Some(name.clone()),
            None => {}
        }
        query
    }

    fn prepare_page(&mut self, query: &super::Query) {
        let same_page = self
            .requested
            .as_ref()
            .is_some_and(|(q, s)| q == query && s == &self.selection);
        if !same_page || self.selection.review {
            self.result = None;
        }
        self.requested = Some((query.clone(), self.selection.clone()));
    }

    pub(super) fn reviewed(&mut self, result: Result<bool, String>) {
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
    pub(super) fn apply(&mut self, id: u64, result: Option<Box<Analysis>>) -> bool {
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

    pub(super) fn labels(&mut self, id: u64, labels: litetoken::app::Labels) -> bool {
        let Some(page) = self.result.as_mut() else {
            return false;
        };
        if !self.page_labels.accept(id, &labels) {
            return false;
        }
        labels.apply_analysis(page);
        true
    }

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

    fn current(&self) -> Option<&Bucket> {
        self.selection
            .session
            .as_ref()
            .or(self.selection.directory.as_ref())
    }

    pub(super) fn saved(&mut self, saved: bool) {
        self.message = if saved {
            t::name_saved()
        } else {
            t::name_error()
        }
        .into();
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
mod tests {
    use super::*;

    #[test]
    fn group_bars_use_the_matched_scope_and_keep_unknown_costs_empty() {
        let mut item = Totals {
            total: Some(5),
            ..Default::default()
        };
        let matched = Totals {
            total: Some(20),
            estimated_usd: Some(50),
            ..Default::default()
        };
        assert_eq!(group_share(&item, &matched, Sort::Tokens), 0.25);
        assert_eq!(group_share(&item, &matched, Sort::Cost), 0.);
        item.estimated_usd = Some(25);
        assert_eq!(group_share(&item, &matched, Sort::Cost), 0.5);
        assert_eq!(group_share(&item, &matched, Sort::Recent), 0.);
        assert_eq!(group_share(&item, &Totals::default(), Sort::Tokens), 0.);
    }

    #[test]
    fn recent_activity_uses_local_days_and_keeps_seconds_across_new_year() {
        let time = Local.with_ymd_and_hms(2026, 12, 31, 23, 59, 48).unwrap();
        let stamp = Some(time.timestamp());
        let day = time.date_naive();
        let next = day.succ_opt().unwrap();
        for (today, label) in [
            (day, "今天"),
            (next, "昨天"),
            (next.succ_opt().unwrap(), "2026-12-31"),
        ] {
            assert_eq!(
                last_activity(stamp, today),
                (label.into(), "23:59:48".into())
            );
        }
        assert_eq!(last_activity(None, day), (String::new(), "—".into()));
    }

    #[test]
    fn workspace_only_filters_can_disable_inference_without_codex_actions() {
        for (source, can_infer, codex) in [
            (None, true, true),
            (Some("codex"), true, true),
            (Some("gemini"), true, false),
            (Some("agy"), true, false),
            (Some("opencode"), false, false),
            (Some("claude"), false, false),
        ] {
            for (directory, reviewing) in [(true, false), (false, false), (true, true)] {
                let mut view = AnalysisView {
                    directory,
                    reviewing,
                    ..Default::default()
                };
                inference_controls(&mut view, source, None);
                assert_eq!(
                    !view.review_button.is_empty(),
                    directory && !reviewing && codex
                );
                inference_controls(&mut view, source, Some(2));
                assert_eq!(view.can_infer, directory && !reviewing && can_infer);
                assert_eq!(
                    !view.review_button.is_empty(),
                    directory && !reviewing && codex
                );
            }
        }
    }

    #[test]
    fn failed_analysis_may_only_reuse_the_same_page_and_sort() {
        let query = crate::domain::Query::default();
        let mut state = State::default();
        state.selection.page = 2;
        state.selection.sort = Sort::Cost;
        state.prepare_page(&query);
        state.result = Some(Box::default());
        state.prepare_page(&query);
        state.pending = Some(9);
        assert!(!state.apply(9, None));
        assert!(state.result.is_some());
        assert_eq!(state.selection.page, 2);
        assert_eq!(state.selection.sort, Sort::Cost);
        state.selection.page = 1;
        state.prepare_page(&query);
        assert!(state.result.is_none());
        state.result = Some(Box::default());
        state.selection.sort = Sort::Tokens;
        state.prepare_page(&query);
        assert!(state.result.is_none());
        state.result = Some(Box::default());
        state.prepare_page(&crate::domain::Query {
            model: Some("other".into()),
            ..query
        });
        assert!(state.result.is_none());
    }

    #[test]
    fn retrying_the_same_snapshot_clears_transient_feedback() {
        let mut state = State::default();
        let version = ReportVersion::default();
        let dates = (None, None);
        state.set_snapshot(version, dates);
        state.pending = Some(1);
        assert!(!state.apply(1, None));
        assert!(state.load == ListLoad::Failed);
        state.set_snapshot(version, dates);
        assert!(state.load == ListLoad::Ready && state.message.is_empty());
        state.pending = Some(2);
        assert!(state.apply(
            2,
            Some(Box::new(Analysis {
                stale: true,
                ..Default::default()
            }))
        ));
        assert!(state.load == ListLoad::Refreshing);
        state.set_snapshot(version, dates);
        state.pending = Some(3);
        assert!(!state.apply(2, None));
        assert!(!state.apply(3, Some(Box::default())));
        assert!(state.load == ListLoad::Ready && state.message.is_empty());
        state.saved(true);
        state.set_snapshot(version, dates);
        assert!(state.message.contains("已保存"));
    }

    #[test]
    fn scoped_cards_use_the_matched_totals_not_one_page_or_the_entire_report() {
        let mut data = Analysis {
            matched: Totals {
                records: 90,
                total: Some(1_248_000),
                estimated_usd: Some(12_800_000_000_000),
                cache_sample: crate::domain::CacheSample {
                    input: 1000,
                    read: 285,
                    records: 17,
                },
                ..Default::default()
            },
            identified: Totals {
                total: Some(936_000),
                ..Default::default()
            },
            page: 1,
            group_count: 60,
            ..Default::default()
        };
        let mut view = AnalysisView {
            filtered: true,
            directory: true,
            ..Default::default()
        };
        fill_cards(&mut view, &data, false);
        assert_eq!(view.token_value, "124.80万");
        assert_eq!(view.summary.records, "90");
        assert_eq!(view.group_note, "60 个目录");
        assert_eq!(view.summary.spent, "$12.80");
        assert_eq!(view.summary.cache_rate, "28.5%");
        assert_eq!(view.summary.cache_records, "17");
        assert_eq!(view.share, "75.0%");
        assert_eq!(view.share_note, "93.60万 / 124.80万");
        data.matched.incomplete = true;
        data.matched.cache_sample = Default::default();
        fill_cards(&mut view, &data, false);
        assert_eq!(view.share, "—");
        assert_eq!(view.summary.cache_rate, "—");
    }

    #[test]
    fn midnight_rollover_resets_drilldown_and_parent_pages_without_database_changes() {
        let mut state = State::default();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 31);
        state.set_snapshot(ReportVersion::default(), (day, day));
        state.selection.page = 3;
        state.parents.push(state.selection.clone());
        state.set_snapshot(ReportVersion::default(), (day, day));
        assert_eq!(state.selection.page, 3);
        let next = day.unwrap().succ_opt();
        state.set_snapshot(ReportVersion::default(), (next, next));
        assert_eq!(state.selection.page, 0);
        assert_eq!(state.parents[0].page, 0);
    }

    #[test]
    fn change_filter_preserves_the_other_dimension_and_original_query() {
        let query = super::super::Query {
            start: chrono::NaiveDate::from_ymd_opt(2026, 12, 11),
            end: chrono::NaiveDate::from_ymd_opt(2026, 12, 17),
            source: Some("codex".into()),
            ..Default::default()
        };
        let mut state = State {
            filter: Some(ChangeFilter::Model(String::new())),
            ..Default::default()
        };
        let model = state.query(&query);
        assert_eq!(model.model.as_deref(), Some(""));
        assert_eq!(model.source, query.source);
        assert_eq!((model.start, model.end), (query.start, query.end));
        assert!(query.model.is_none());
        let by_model = super::super::Query {
            model: Some("gpt-5.4".into()),
            source: None,
            ..query
        };
        state.filter = Some(ChangeFilter::Source("codex".into()));
        let tool = state.query(&by_model);
        assert_eq!(tool.source.as_deref(), Some("codex"));
        assert_eq!(tool.model, by_model.model);
        assert!(by_model.source.is_none());
    }

    #[test]
    fn local_alias_overrides_upstream_title_but_preserves_the_short_id() {
        let key = Bucket::Known("abcd1234ef:codex".into());
        let session = |alias, title| display_title(&key, Dimension::Session, alias, title);
        assert_eq!(
            session(Some("别名"), Some("标题")),
            ("别名".into(), "abcd1234".into())
        );
        assert_eq!(
            session(None, Some("标题")),
            ("标题".into(), "abcd1234".into())
        );
        assert_eq!(
            session(None, None),
            ("会话 · abcd1234".into(), String::new())
        );
    }

    #[test]
    fn directory_path_replaces_id_and_remains_visible_with_alias() {
        let key = Bucket::Known("abcd1234ef:codex".into());
        let directory = |alias, path| display_title(&key, Dimension::Directory, alias, path);
        let path = r"C:\开发 目录\api";
        assert_eq!(directory(None, Some(path)), (path.into(), String::new()));
        let deep = r"C:\开发 目录\desktop\sources\workspace\日志分析\客户端";
        assert_eq!(directory(None, Some(deep)).0, format!("客户端 · {deep}"));
        assert_eq!(
            directory(Some("项目"), Some(deep)).0,
            format!("项目 · {deep}")
        );
        assert_eq!(
            directory(Some("后端"), Some(path)).0,
            format!("后端 · {path}")
        );
        assert_eq!(directory(None, None).0, "工作目录 · abcd1234");
        assert_eq!(directory(Some("后端"), None).0, "后端 · abcd1234");
        assert_eq!(
            display_title(&Bucket::Unknown, Dimension::Directory, None, Some(path)).0,
            "未归属"
        );
    }
}
