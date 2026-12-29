use super::{
    Analysis, AnalysisLine, AnalysisView, Bucket, Dimension, GroupSort, Inference, ListLoad, Local,
    Metric, NaiveDate, PAGE_SIZE, Sort, State, Totals, Ui, analysis_tokens, app_label, date_text,
    join_parts, list, model_name, t, usd,
};
use chrono::TimeZone;

fn when(stamp: Option<i64>) -> String {
    stamp
        .and_then(|s| Local.timestamp_opt(s, 0).single())
        .map_or_else(|| "—".into(), |t| t.format("%Y-%m-%d %H:%M").to_string())
}

pub(super) fn last_activity(stamp: Option<i64>, today: NaiveDate) -> (String, String) {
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

pub(super) fn display_title(
    key: &Bucket,
    dimension: Dimension,
    alias: Option<&str>,
    upstream: Option<&str>,
) -> (String, String) {
    let title = match key {
        Bucket::Known(key) if dimension == Dimension::Session => {
            return crate::ui::view::session_title(key, alias, upstream);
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
    usd(t.estimated_usd)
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

fn evidence_source(method: Inference) -> &'static str {
    match method {
        Inference::Session => t::session(),
        Inference::Turn => t::turn(),
        Inference::Agent => t::agent(),
        Inference::History => t::history(),
        Inference::Agreement => t::agreement(),
        Inference::Manual => t::confirmed(),
        Inference::Workspace => t::workspace(),
    }
}

fn method_name(method: Inference) -> String {
    if method == Inference::Manual {
        t::confirmed().into()
    } else {
        t::inferred(evidence_source(method))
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
            return method_name(method);
        }
        let label = evidence_source(method);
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
        view.review_title = join_parts(
            &t::record_count(&review.records.to_string()),
            &t::subagent_count(review.children),
        )
        .into();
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
                    tokens: t::record_count(&r.records.to_string()).into(),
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

// Use the total across all pages so bars keep the same scale when paging.
pub(super) fn group_share(totals: &Totals, matched: &Totals, sort: Sort) -> f32 {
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

pub(super) fn fill_cards(view: &mut AnalysisView, result: &Analysis, in_directory: bool) {
    let sum = &result.matched;
    // The report totals also include other models and tools when this
    // browser was opened from a comparison row. Use only the matched set.
    view.summary = crate::ui::view::usage_summary(Some(sum));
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

pub(super) fn inference_controls(
    view: &mut AnalysisView,
    source: Option<&str>,
    pending: Option<i64>,
) {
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

pub(in crate::ui) fn view(ui: &Ui) -> AnalysisView {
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
        view.scope = join_parts(
            &date_text((q.start, q.end)),
            &crate::ui::view::filter_caption(q.source.as_deref(), q.model.as_deref()),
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
    // The summary already shows the number of groups. Events and review
    // lists have a separate scope and still need their own count.
    let count = if events || choice.review {
        t::item_count(result.group_count)
    } else {
        String::new()
    };
    view.page = if result.page == 0 && !result.has_next {
        count
    } else {
        let page = result.page + 1;
        let pages = result.group_count.div_ceil(PAGE_SIZE).max(1);
        join_parts(&t::page_of(page, pages), &count)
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
                        .map_or_else(|| t::direct().to_owned(), method_name)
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
        let today = crate::ui::today();
        result
            .rows
            .iter()
            .map(|item| {
                let source = item.source.as_deref().map_or(t::multi_tool(), app_label);
                let (last_date, last_time) = last_activity(item.last, today);
                let description = join_parts(
                    source,
                    &crate::ui::view::record_count(Some(item.totals.records)),
                );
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
                    first_seen: item
                        .first
                        .map_or_else(String::new, |stamp| t::first_seen(when(Some(stamp))))
                        .into(),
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
