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
use chrono::{Local, NaiveDate, TimeZone};
use litetoken::i18n::t;
use litetoken::store::analysis::{
    Analysis, Bucket, Dimension, Inference, PAGE_SIZE, Selection, Sort,
};

#[derive(Default)]
pub(super) struct State {
    selection: Selection,
    filter: Option<ChangeFilter>,
    parents: Vec<Selection>,
    pending: Option<u64>,
    labels_id: Option<u64>,
    receipt: litetoken::app::LabelReceipt,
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
            self.selection.page = 0;
            for previous in &mut self.parents {
                previous.page = 0;
            }
            self.message = t::scope_reset().into();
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
                self.labels_id = Some(id);
                self.result = Some(data);
            }
        }
        false
    }

    pub(super) fn labels(&mut self, id: u64, labels: litetoken::app::Labels) -> bool {
        if self.labels_id != Some(id) {
            return false;
        }
        let Some(page) = self.result.as_mut() else {
            return false;
        };
        self.receipt = labels.receipt.clone();
        labels.apply_analysis(page);
        true
    }

    pub(super) fn recheck_labels(&mut self) {
        self.receipt = Default::default();
    }

    pub(super) fn refresh_labels(
        &mut self,
        backend: &litetoken::app::Backend,
        id: u64,
        keep: bool,
    ) {
        if let (Some(version), Some(page)) = (self.version, self.result.as_mut()) {
            self.labels_id = Some(id);
            if !keep {
                self.receipt = Default::default();
                litetoken::app::Labels::default().apply_analysis(page);
            }
            backend.refresh_analysis_labels(
                id,
                version,
                &self.selection,
                page,
                self.receipt.clone(),
            );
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
    state.labels_id = None;
    state.receipt = Default::default();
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
            Ok(()) => t::saving_name().into(),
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
        window.invoke_show_record_fee(fee);
    } else {
        slint_main::refresh();
    }
}

fn when(stamp: Option<i64>) -> String {
    stamp
        .and_then(|s| Local.timestamp_opt(s, 0).single())
        .map_or_else(|| "—".into(), |t| t.format("%Y-%m-%d %H:%M").to_string())
}

fn last_activity(stamp: Option<i64>, today: NaiveDate) -> (String, String) {
    let Some(time) = stamp.and_then(|s| Local.timestamp_opt(s, 0).single()) else {
        return (String::new(), "—".into());
    };
    let date = time.date_naive();
    let day = if date == today {
        t::today().into()
    } else if Some(date) == today.pred_opt() {
        t::yesterday().into()
    } else {
        date.to_string()
    };
    (day, time.format("%H:%M:%S").to_string())
}

fn title(key: &Bucket, dimension: Dimension, ui: &Ui, state: &State) -> (String, String) {
    let alias = match key {
        Bucket::Known(id) => ui.backend.analysis_label(id),
        _ => None,
    };
    let upstream = state.result.as_ref().and_then(|data| match dimension {
        Dimension::Session => data.session_names.get(key),
        Dimension::Directory => data.directory_paths.get(key),
    });
    display_title(
        key,
        dimension,
        alias.as_deref(),
        upstream.map(String::as_str),
    )
}

fn directory_title(path: &str, alias: Option<&str>) -> String {
    // Make the last component visible even when the renderer elides a long path.
    let prefix = alias.or_else(|| {
        path.chars().nth(32)?;
        path.rsplit(['/', '\\'])
            .find(|part| !part.is_empty() && *part != path)
    });
    prefix.map_or_else(|| path.to_owned(), |name| format!("{name} · {path}"))
}

fn display_title(
    key: &Bucket,
    dimension: Dimension,
    alias: Option<&str>,
    upstream: Option<&str>,
) -> (String, String) {
    let title = match key {
        Bucket::Known(key) if dimension == Dimension::Session => {
            return super::view::session_title(key, alias, upstream);
        }
        Bucket::Known(key) => {
            if let Some(path) = upstream {
                directory_title(path, alias)
            } else {
                let short = key.chars().take(8).collect::<String>();
                format!("{} · {short}", alias.unwrap_or(t::working_folder()))
            }
        }
        Bucket::Unknown => t::unassigned().into(),
        Bucket::Conflict => t::conflict().into(),
    };
    (title, String::new())
}

fn amount(t: &Totals) -> String {
    match t.estimated_usd {
        None => t::unpriced().to_owned(),
        value if t.priced_records < t.records => format!("{} *", usd(value)),
        value => usd(value),
    }
}

fn coverage(known: &Totals, total: &Totals) -> (String, String) {
    let known = known.total.unwrap_or(0);
    if let Some(all) = total.total.filter(|v| *v > 0)
        && !total.incomplete
    {
        (
            format!("{:.1}%", 100.0 * known as f64 / all as f64),
            format!(
                "{} / {}",
                analysis_tokens(Some(known)),
                analysis_tokens(Some(all))
            ),
        )
    } else {
        ("—".into(), t::matched_partial(analysis_tokens(Some(known))))
    }
}

fn directory_summary(result: &Analysis, cost: bool) -> (String, String) {
    let value = |totals: &Totals| {
        if cost {
            if totals.records == 0 {
                "$0".to_owned()
            } else {
                amount(totals)
            }
        } else {
            analysis_tokens(if totals.records == 0 {
                Some(0)
            } else {
                totals.total
            })
        }
    };
    let mut line = format!("{} {}", t::direct(), value(&result.direct));
    let mut extra = Vec::new();
    for method in Inference::ALL {
        let totals = &result.inference_totals[method as usize];
        if totals.records > 0 {
            let item = format!("{} {}", method_name(method), value(totals));
            if matches!(
                method,
                Inference::History
                    | Inference::Agreement
                    | Inference::Manual
                    | Inference::Workspace
            ) {
                extra.push(item);
            } else {
                line.push_str(&format!("  ·  {item}"));
            }
        }
    }
    if !cost {
        line.push(' ');
        line.push_str(t::tokens());
    }
    let mut extra = extra.join("  ·  ");
    if !cost && !extra.is_empty() {
        extra.push(' ');
        extra.push_str(t::tokens());
    }
    (line, extra)
}

fn method_name(method: Inference) -> &'static str {
    match method {
        Inference::Session => t::by_session(),
        Inference::Turn => t::by_turn(),
        Inference::Agent => t::by_agent(),
        Inference::History => t::by_history(),
        Inference::Agreement => t::by_agreement(),
        Inference::Manual => t::manual_match(),
        Inference::Workspace => t::by_workspace(),
    }
}

fn evidence_label(scoped: bool, records: u64, counts: [u64; Inference::ALL.len()]) -> String {
    if !scoped {
        return String::new();
    }
    let mut parts = Vec::new();
    for method in Inference::ALL {
        let n = counts[method as usize];
        if n == 0 {
            continue;
        }
        if n == records {
            return method_name(method).into();
        }
        let label = match method {
            Inference::Session => t::sessions(),
            Inference::Turn => t::turn(),
            Inference::Agent => t::agent(),
            Inference::History => t::history(),
            Inference::Agreement => t::agreement(),
            Inference::Manual => t::manual_match(),
            Inference::Workspace => t::workspace(),
        };
        parts.push(format!("{label} {n}"));
    }
    if parts.is_empty() {
        t::direct().into()
    } else if parts.len() > 2 {
        t::mixed_evidence(parts.len(), counts.iter().sum::<u64>())
    } else if counts[Inference::Manual as usize] != 0 {
        parts.join(" / ")
    } else {
        t::inferred(parts.join(" / "))
    }
}

fn review_view(mut view: AnalysisView, state: &State, data: &Analysis) -> AnalysisView {
    let selected = state.selected_review.and_then(|i| data.reviews.get(i));
    view.scope = t::review_scope().into();
    view.review_title = t::review_count(data.pending_reviews, data.group_count).into();
    view.coverage = t::review_warning().into();
    if let Some(review) = selected {
        view.directory_path = data
            .directory_paths
            .get(&review.directory)
            .map(String::as_str)
            .unwrap_or("")
            .into();
        view.review_title = t::review_clues(review.records, review.children).into();
        view.decision = if review.confirmed {
            t::undo_match()
        } else if !view.directory_path.is_empty() {
            t::confirm_folder()
        } else {
            ""
        }
        .into();
        if review.confirmed {
            view.coverage = t::undo_help().into();
        } else if view.directory_path.is_empty() {
            view.coverage = t::missing_path().into();
        }
        view.can_previous = false;
        view.can_next = false;
        view.page = Default::default();
    }
    view.rows = list(
        data.reviews
            .iter()
            .filter(|r| selected.is_none_or(|s| s == *r))
            .map(|r| {
                let (name, short) = display_title(&r.session, Dimension::Session, None, None);
                AnalysisLine {
                    title: data
                        .directory_paths
                        .get(&r.directory)
                        .map_or_else(
                            || t::unavailable_path().into(),
                            |path| directory_title(path, None),
                        )
                        .into(),
                    short_id: short.into(),
                    description: join_parts(
                        &name,
                        &t::date_range(when(Some(r.first)), when(Some(r.last))),
                    )
                    .into(),
                    tokens: t::row_count(&r.records.to_string()).into(),
                    cost: t::subagent_count(r.children).into(),
                    evidence: if r.confirmed {
                        t::confirmed()
                    } else {
                        t::pending_review()
                    }
                    .into(),
                    inferred: !r.confirmed,
                    enabled: selected.is_none(),
                    ..Default::default()
                }
            })
            .collect(),
    );
    if data.reviews.is_empty() {
        view.notice = t::no_pending().into()
    }
    view
}

// A page may start well below the largest group. Keep a stable denominator
// across pages, and leave groups with no priced amount without a cost bar.
fn group_share(totals: &Totals, matched: &Totals, sort: Sort) -> f32 {
    let metric = match sort {
        Sort::Recent => return 0.,
        Sort::Tokens => Metric::Tokens,
        Sort::Cost => Metric::Cost,
    };
    match (metric.value(totals), metric.value(matched)) {
        (Some(part), Some(all)) if all > 0 && part <= all => (part as f64 / all as f64) as f32,
        _ => 0.,
    }
}

fn fill_cards(view: &mut AnalysisView, result: &Analysis, in_directory: bool) {
    let sum = &result.matched;
    // The report totals also include other models and tools when this
    // browser was opened from a comparison row. Use only the matched set.
    view.summary = super::view::usage_summary(Some(sum));
    view.token_value = analysis_tokens(sum.total).into();
    if !view.events {
        let dimension = if view.directory {
            t::folders()
        } else {
            t::sessions()
        };
        view.group_note = t::group_count(result.group_count, dimension).into();
    }
    if !view.events && !in_directory {
        let (percent, counts) = coverage(&result.identified, sum);
        view.share = percent.into();
        view.share_note = counts.into();
    }
}

fn inference_controls(view: &mut AnalysisView, source: Option<&str>, pending: Option<i64>) {
    if !view.directory || view.reviewing {
        return;
    }
    // Workspace links also honor "confirmed only". Manual confirmation
    // and the two agent rules apply exclusively to Codex.
    let codex = source.is_none_or(|s| s == "codex");
    view.can_infer = codex || matches!(source, Some("gemini" | "agy"));
    // Retain the disabled controls while the count loads. Otherwise the
    // inference checkboxes change position as each new page arrives.
    if codex {
        view.review_button = match pending {
            Some(count) if count > 0 => format!("{} ({count})", t::manual_review()).into(),
            _ => t::manual_review().into(),
        };
    }
}

pub(super) fn view(ui: &Ui) -> AnalysisView {
    let Some(state) = ui.analysis.as_ref() else {
        return AnalysisView::default();
    };
    let choice = &state.selection;
    let events = choice.session.is_some();
    let directory = choice.dimension == Dimension::Directory;
    let in_directory = matches!(choice.directory, Some(Bucket::Known(_)));
    let scope = ui
        .main
        .report
        .as_ref()
        .map(|shown| state.query(&shown.query));
    let mut view = AnalysisView {
        open: true,
        filtered: state.filter.is_some(),
        directory,
        reviewing: choice.review,
        deciding: state.selected_review.is_some(),
        include_inferred: !choice.confirmed_only,
        include_agents: !choice.confirmed_only && !choice.exclude_agents,
        events,
        sort: match choice.sort {
            Sort::Tokens => GroupSort::Tokens,
            Sort::Cost => GroupSort::Cost,
            Sort::Recent => GroupSort::Recent,
        },
        can_back: !state.parents.is_empty(),
        busy: state.pending.is_some() || ui.main.surface.pending() || state.saving_review,
        saving: state.saving_review,
        failed: state.load == ListLoad::Failed || ui.main.surface.failed(),
        refreshing: state.load == ListLoad::Refreshing,
        notice: state.message.as_str().into(),
        ..Default::default()
    };
    if choice.review {
        view.parent_title = t::review_folders().into()
    }
    if let Some(q) = scope {
        inference_controls(
            &mut view,
            q.source.as_deref(),
            state.result.as_ref().map(|r| r.pending_reviews),
        );
        view.scope = format!(
            "{}  ·  {}  ·  {}",
            date_text((q.start, q.end)),
            q.source.as_deref().map_or(t::all_tools(), app_label),
            q.model.as_deref().map_or(t::all_models(), model_name)
        )
        .into();
    }
    if let Some(key) = state.current() {
        let layer = if events {
            Dimension::Session
        } else {
            Dimension::Directory
        };
        let (name, short) = title(key, layer, ui, state);
        view.parent_title = name.into();
        view.parent_id = short.into();
        if let Bucket::Known(id) = key {
            view.can_name = true;
            view.alias = ui.backend.analysis_label(id).unwrap_or_default().into();
        }
    }
    if let Some(key) = &choice.directory
        && let Some(path) = state
            .result
            .as_ref()
            .and_then(|data| data.directory_paths.get(key))
    {
        view.directory_path = path.as_str().into();
        if !events {
            view.parent_title = if view.alias.is_empty() {
                path.rsplit(['/', '\\'])
                    .find(|part| !part.is_empty())
                    .unwrap_or(path)
                    .into()
            } else {
                view.alias.clone()
            };
        }
    }
    if view.failed {
        view.busy = false;
        view.can_name = false;
        // A report refresh can fail while the last displayed analysis is still
        // available. Never offer stale directory evidence for confirmation.
        if choice.review {
            view.deciding = false;
            return view;
        }
    } else if view.busy || view.refreshing {
        return view;
    }
    let Some(result) = &state.result else {
        return view;
    };
    view.page = if result.page == 0 && !result.has_next {
        t::item_count(result.group_count)
    } else {
        t::page_items(
            result.page + 1,
            result.group_count.div_ceil(PAGE_SIZE).max(1),
            result.group_count,
        )
    }
    .into();
    view.can_next = result.has_next;
    view.can_previous = result.page > 0;
    if choice.review {
        return review_view(view, state, result);
    }
    fill_cards(&mut view, result, in_directory);
    if directory || in_directory {
        let (first, second) = directory_summary(result, choice.sort == Sort::Cost);
        view.coverage = first.into();
        view.extra_coverage = second.into();
    }
    let rows = if events {
        result
            .events
            .iter()
            .enumerate()
            .map(|(index, item)| AnalysisLine {
                title: model_name(&item.model).into(),
                evidence: if in_directory {
                    result
                        .inferred_events
                        .get(&index)
                        .copied()
                        .map_or(t::direct(), method_name)
                        .into()
                } else {
                    Default::default()
                },
                inferred: result.inferred_events.contains_key(&index),
                description: format!(
                    "{}  ·  {}",
                    app_label(&item.cursor.source),
                    when(Some(item.cursor.timestamp))
                )
                .into(),
                tokens: analysis_tokens(item.totals.total).into(),
                cost: amount(&item.totals).into(),
                enabled: true,
                ..Default::default()
            })
            .collect()
    } else {
        let today = super::today();
        result
            .rows
            .iter()
            .map(|item| {
                let source = item.source.as_deref().map_or(t::multi_tool(), app_label);
                let (last_date, last_time) = last_activity(item.last, today);
                let mut description = t::tool_rows(source, item.totals.records);
                if item.first != item.last {
                    description.push_str(&t::first_seen(when(item.first)));
                }
                let (name, short) = title(&item.key, choice.dimension, ui, state);
                AnalysisLine {
                    title: name.into(),
                    short_id: short.into(),
                    evidence: evidence_label(
                        in_directory || (directory && matches!(item.key, Bucket::Known(_))),
                        item.totals.records,
                        item.inference_counts,
                    )
                    .into(),
                    inferred: item.inferred_records != 0,
                    description: description.into(),
                    last_date: last_date.into(),
                    last_time: last_time.into(),
                    tokens: analysis_tokens(item.totals.total).into(),
                    cost: amount(&item.totals).into(),
                    share: group_share(&item.totals, &result.matched, choice.sort),
                    enabled: true,
                }
            })
            .collect()
    };
    view.rows = list(rows);
    view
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
                priced_records: 81,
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
        assert_eq!(view.group_note, "60 个目录分组");
        assert_eq!(view.summary.spent, "$12.80");
        assert!(view.summary.unpriced && view.summary.price_note.contains("9 条未计价"));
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
