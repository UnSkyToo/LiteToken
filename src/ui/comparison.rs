//! Compare the two periods returned with the displayed report. Changes must
//! reconcile to the exact total before we show a ranking of contributors.
use super::slint_main::{ChangeItem, ChangeMetric, ChangeView, list};
use super::sync_details::{Snapshot, SourceState, source_state};
use super::usage_details::exact_cost;
use super::view::{FULL_RATE, format_count, label_value, model_name, rate_text};
use super::{Main, Metric, Ui};
#[cfg(test)]
use crate::app::SourceSync;
use crate::app::SyncStatus;
use crate::domain::{
    Breakdown, ComparisonPeriod, ComparisonStatus, PeriodComparison, Source, Totals, app_label,
};
use litetoken::i18n::t;
use std::cell::OnceCell;
use std::collections::BTreeMap;

fn bounds(p: &ComparisonPeriod) -> String {
    use chrono::DurationRound;
    let start = p.start.format("%Y-%m-%d %H:%M");
    let cutoff = p.exclusive_end.unwrap_or_else(|| {
        p.end
            .duration_round_up(chrono::Duration::seconds(1))
            .unwrap_or(p.end)
    });
    let end = cutoff.format("%Y-%m-%d %H:%M:%S");
    format!("{start}  –  {end}")
}

// The stored interval excludes its endpoint. A full calendar day ends
// at the next midnight, which is not a second day in the short caption.
fn period_caption(p: &ComparisonPeriod, years: bool) -> String {
    let first = p.start.date();
    let last = if p.end.time() == chrono::NaiveTime::MIN && p.end > p.start {
        p.end.date().pred_opt().unwrap_or(first)
    } else {
        p.end.date()
    };
    let format = if years { "%Y/%m/%d" } else { "%m/%d" };
    if first == last {
        first.format(format).to_string()
    } else {
        format!("{}–{}", first.format(format), last.format(format))
    }
}

fn problem(status: ComparisonStatus) -> String {
    match status {
        ComparisonStatus::NotApplicable => t::no_prior_range(),
        ComparisonStatus::AmbiguousTime => t::ambiguous_clock(),
        ComparisonStatus::MissingDays => t::missing_days(),
        ComparisonStatus::NoPrevious => {
            return super::view::join_parts(t::previous(), t::no_records());
        }
        ComparisonStatus::NoCurrent => {
            return super::view::join_parts(t::current(), t::no_records());
        }
        ComparisonStatus::Ready => "",
    }
    .to_owned()
}

enum SourceWarning {
    Blocked(usize, String),
    Partial(usize, String),
}

fn source_warning(
    pair: &PeriodComparison,
    mut recent: impl FnMut(usize) -> Option<SourceState>,
) -> Option<SourceWarning> {
    // Skips belong to the last source scan, not necessarily to these dates.
    // Inspect both periods and let any hard failure take priority over skips.
    let mut first = None;
    let mut skipped = 0u128;
    let mut tools = 0;
    for (index, tool) in Source::ALL.into_iter().enumerate() {
        if !pair
            .current
            .sources
            .iter()
            .chain(&pair.previous.sources)
            .any(|row| row.name == tool.id())
        {
            continue;
        }
        let reason = match recent(index) {
            None => t::none_yet().to_string(),
            Some(SourceState::Unavailable) => t::sources_missing().to_string(),
            Some(SourceState::ReadError(n)) => t::read_errors(n),
            Some(SourceState::Conflict(n)) => t::source_conflicts(n),
            Some(SourceState::Empty) => t::no_logs().to_string(),
            Some(SourceState::Skipped(n)) => {
                first.get_or_insert(index);
                skipped += u128::from(n);
                tools += 1;
                continue;
            }
            Some(SourceState::Checked) => continue,
        };
        return Some(SourceWarning::Blocked(
            index,
            format!("{} · {reason}", tool.label()),
        ));
    }
    first.map(|index| {
        let source = if tools == 1 {
            Source::ALL[index].label().to_owned()
        } else {
            t::tool_count(tools)
        };
        let note = if skipped == 0 {
            format!("{source} · {}", t::some_skipped())
        } else {
            t::skipped_recent(source, skipped)
        };
        SourceWarning::Partial(index, note)
    })
}

pub(super) fn view(ui: &Ui, snapshot: &Snapshot) -> ChangeView {
    report_view(&ui.main, &ui.sync, |index| {
        snapshot.check.sources[index]
            .as_ref()
            .map(|row| source_state(row, snapshot.reused[index]))
    })
}

pub(super) fn report_view(
    main: &Main,
    sync: &SyncStatus,
    recent: impl FnMut(usize) -> Option<SourceState>,
) -> ChangeView {
    let Some(shown) = &main.report else {
        return ChangeView::default();
    };
    let Some(pair) = shown.data.comparison.as_deref() else {
        return ChangeView::default();
    };
    let period_issue = problem(pair.status);
    let mut sync_issue = false;
    let mut sync_tool = -1;
    let mut partial = String::new();
    let source_issue;
    let issue = if main.surface.failed() {
        t::read_stale()
    } else if main.surface.pending() {
        t::updating()
    } else if sync.busy() {
        t::syncing()
    } else if matches!(
        sync,
        SyncStatus::Failed | SyncStatus::ConfigError | SyncStatus::IncompatibleDatabase
    ) {
        sync_issue = true;
        match sync {
            SyncStatus::ConfigError => t::settings_error(),
            SyncStatus::IncompatibleDatabase => t::incompatible(),
            _ => super::sync_status::failure_title(Some(&shown.data)),
        }
    } else {
        match source_warning(pair, recent) {
            Some(SourceWarning::Blocked(index, message)) => {
                sync_issue = true;
                sync_tool = index as i32;
                source_issue = message;
                &source_issue
            }
            Some(SourceWarning::Partial(index, message)) => {
                sync_tool = index as i32;
                partial = message;
                &period_issue
            }
            None => &period_issue,
        }
    };
    let unavailable = matches!(
        pair.status,
        ComparisonStatus::NotApplicable | ComparisonStatus::AmbiguousTime
    );
    let current = if unavailable {
        String::new()
    } else {
        bounds(&pair.current)
    };
    let previous = if unavailable {
        String::new()
    } else {
        bounds(&pair.previous)
    };
    let scope =
        super::view::filter_caption(shown.query.source.as_deref(), shown.query.model.as_deref());
    let periods = if unavailable {
        String::new()
    } else {
        use chrono::Datelike;
        let years = pair.previous.start.year() != pair.current.end.year();
        format!(
            "{}  ·  {}",
            label_value(t::current(), period_caption(&pair.current, years)),
            label_value(t::previous(), period_caption(&pair.previous, years)),
        )
    };
    // Align the additive metrics once per dimension. Cache rates need
    // their own intersection of sampled rows, before matching by name.
    let groups = OnceCell::new();
    let metric = |metric| metric_view(pair, metric, issue, &shown.data.totals, &groups);
    ChangeView {
        periods: periods.into(),
        sync_issue,
        sync_tool,
        partial: partial.into(),
        scope: scope.into(),
        current: current.into(),
        previous: previous.into(),
        tokens: metric(Metric::Tokens),
        records: metric(Metric::Records),
        cost: metric(Metric::Cost),
        cache: metric(Metric::Cache),
    }
}

fn relative(now: u128, old: u128) -> String {
    if now == old {
        return t::unchanged().into();
    }
    if old == 0 {
        return t::added().into();
    }
    let sign = if now > old { "+" } else { "−" };
    let percent = now.abs_diff(old) as f64 * 100.0 / old as f64;
    if percent < 0.005 {
        return format!("{sign}<0.01%");
    }
    if percent > 99999.9 {
        return format!("{sign}>99999%");
    }
    let mut digits = format!("{percent:.2}");
    if digits.ends_with('0') {
        digits.pop();
    }
    format!("{sign}{digits}%")
}

fn delta(metric: Metric, now: u128, old: u128) -> String {
    if now == old {
        return t::unchanged().into();
    }
    let sign = if now > old { "+" } else { "−" };
    let diff = now.abs_diff(old);
    if metric == Metric::Cache {
        let points = diff as f64 * 100.0 / FULL_RATE as f64;
        return if points < 0.05 {
            t::rate_delta(format_args!("{sign}<0.1"))
        } else {
            t::rate_delta(format_args!("{sign}{points:.1}"))
        };
    }
    let amount = metric.tick(diff);
    if old == 0 {
        return format!("{} {amount}", t::added());
    }
    format!("{sign}{amount}  ·  {}", relative(now, old))
}

fn card_value(metric: Metric, value: Option<u128>) -> String {
    let Some(v) = value else { return "—".into() };
    match metric {
        Metric::Tokens => super::view::analysis_tokens(u64::try_from(v).ok()),
        Metric::Cost => crate::pricing::usd(Some(v)),
        _ => exact(metric, v),
    }
}

fn signed_amount(metric: Metric, now: u128, old: u128) -> String {
    if metric == Metric::Cache || now == old {
        return delta(metric, now, old);
    }
    let sign = if now > old { "+" } else { "−" };
    format!("{sign}{}", exact(metric, now.abs_diff(old)))
}

fn exact(metric: Metric, n: u128) -> String {
    match metric {
        Metric::Tokens | Metric::Records => format_count(Some(n as u64)),
        Metric::Cost => exact_cost(n),
        Metric::Cache => rate_text(n),
    }
}

type Pairs<'a> = BTreeMap<&'a str, (Option<&'a Totals>, Option<&'a Totals>)>;

fn align<'a>(current: &'a [Breakdown], previous: &'a [Breakdown]) -> Pairs<'a> {
    let mut groups = Pairs::new();
    for row in current {
        groups.insert(&row.name, (Some(&row.totals), None));
    }
    for row in previous {
        groups.entry(&row.name).or_default().1 = Some(&row.totals);
    }
    groups
}

fn metric_view<'a>(
    pair: &'a PeriodComparison,
    metric: Metric,
    problem: &str,
    shown: &Totals,
    groups: &OnceCell<(Pairs<'a>, Pairs<'a>)>,
) -> ChangeMetric {
    let a = &pair.current.totals;
    let b = &pair.previous.totals;
    let now = metric.value(a);
    let old = metric.value(b);
    let show = !matches!(
        pair.status,
        ComparisonStatus::NotApplicable | ComparisonStatus::AmbiguousTime
    );
    let value = |v: Option<u128>| {
        v.filter(|_| show)
            .map_or_else(|| "—".into(), |n| exact(metric, n))
    };
    let mut result = ChangeMetric {
        value: value(now).into(),
        baseline: value(old.filter(|_| b.records != 0)).into(),
        card_value: card_value(metric, if !show { metric.value(shown) } else { now }).into(),
        card_baseline: card_value(metric, old.filter(|_| show && b.records > 0)).into(),
        ..Default::default()
    };
    // Without a pair the card is the only place displaying report cost.
    // For real periods the footer already describes each side separately.
    if !show && metric == Metric::Cost && shown.unestimated_records > 0 {
        result.card_unestimated = format_count(Some(shown.unestimated_records)).into();
    }
    if show && metric == Metric::Cost {
        let missing = |period: &str, totals: &Totals| {
            if totals.unestimated_records == 0 {
                String::new()
            } else {
                label_value(period, super::usage_details::unestimated_note(totals))
            }
        };
        result.coverage =
            super::view::join_parts(&missing(t::previous(), b), &missing(t::current(), a)).into();
    }
    if show && metric == Metric::Cache {
        result.inputs = t::rate_inputs(
            b.cache_sample.read,
            b.cache_sample.input,
            a.cache_sample.read,
            a.cache_sample.input,
        )
        .into();
        result.previous_input = b.cache_sample.input.to_string().into();
        result.current_input = a.cache_sample.input.to_string().into();
        result.coverage = t::sample_coverage(
            a.cache_sample.records,
            a.records,
            b.cache_sample.records,
            b.records,
        )
        .into();
    }
    let issue = if !problem.is_empty() {
        problem
    } else if shown.records != a.records
        || metric.value(shown) != now
        || (metric == Metric::Cache && shown.cache_sample != a.cache_sample)
    {
        t::past_cutoff()
    } else if metric == Metric::Tokens && (a.incomplete || b.incomplete) {
        t::incomplete_counts()
    } else if metric == Metric::Cache && (now.is_none() || old.is_none()) {
        t::no_valid_samples()
    } else if now.is_none() || old.is_none() {
        // Missing values with no specific failure are the generic empty state.
        return result;
    } else {
        ""
    };
    if !issue.is_empty() {
        result.summary = match pair.status {
            // Use the specific reason once, including any higher priority source error.
            ComparisonStatus::NotApplicable
            | ComparisonStatus::NoPrevious
            | ComparisonStatus::NoCurrent => "",
            _ => t::cannot_compare(),
        }
        .into();
        result.reason = issue.into();
        return result;
    }
    let now = now.unwrap();
    let old = old.unwrap();
    if metric == Metric::Cache {
        result.summary = delta(metric, now, old).into();
        result.relative = result.summary.clone();
        result.net = result.summary.clone();
        let (models, model_note) = rate_changes(&pair.current.models, &pair.previous.models, true);
        let (sources, source_note) =
            rate_changes(&pair.current.sources, &pair.previous.sources, false);
        result.models = list(models);
        result.model_note = model_note.into();
        result.sources = list(sources);
        result.source_note = source_note.into();
        return result;
    }
    let (by_model, by_source) = groups.get_or_init(|| {
        (
            align(&pair.current.models, &pair.previous.models),
            align(&pair.current.sources, &pair.previous.sources),
        )
    });
    let models = contributors(metric, by_model, (now, old), true);
    let sources = contributors(metric, by_source, (now, old), false);
    if let (Some(models), Some(sources)) = (models, sources) {
        result.summary = delta(metric, now, old).into();
        result.relative = relative(now, old).into();
        result.net = signed_amount(metric, now, old).into();
        result.models = list(models);
        result.sources = list(sources);
    } else {
        result.summary = t::cannot_compare().into();
        result.reason = t::mismatch().into();
    }
    result
}

// Rates are non-additive. Compare only groups sampled in both periods
// and never add their percentage point changes into an "other" row.
fn rate_changes(
    current: &[Breakdown],
    previous: &[Breakdown],
    models: bool,
) -> (Vec<ChangeItem>, &'static str) {
    let previous: BTreeMap<_, _> = previous
        .iter()
        .filter_map(|r| Some((r.name.as_str(), Metric::Cache.value(&r.totals)?)))
        .collect();
    let mut comparable = false;
    let mut changes: Vec<_> = current
        .iter()
        .filter_map(|r| {
            let name = r.name.as_str();
            let a = Metric::Cache.value(&r.totals)?;
            let b = *previous.get(name)?;
            comparable = true;
            (a != b).then_some((name, a, b))
        })
        .collect();
    if changes.is_empty() {
        let note = match (models, comparable) {
            (true, false) => t::no_common_models(),
            (false, false) => t::no_common_tools(),
            (true, true) => t::models_steady(),
            (false, true) => t::tools_steady(),
        };
        return (Vec::new(), note);
    }
    changes.sort_unstable_by_key(|&(name, a, b)| (std::cmp::Reverse(a.abs_diff(b)), name));
    let peak = changes.first().map_or(1, |(_, a, b)| a.abs_diff(*b));
    let rows = changes
        .into_iter()
        .take(5)
        .map(|(name, a, b)| {
            let change = delta(Metric::Cache, a, b);
            ChangeItem {
                key: name.into(),
                title: (if models {
                    model_name(name)
                } else {
                    app_label(name)
                })
                .into(),
                current: rate_text(a).into(),
                previous: rate_text(b).into(),
                change: change.as_str().into(),
                brief: change.into(),
                increase: a > b,
                magnitude: (a.abs_diff(b) as f64 / peak as f64) as f32,
                can_browse: true,
            }
        })
        .collect();
    (rows, "")
}

fn contributors(
    metric: Metric,
    groups: &Pairs<'_>,
    expected: (u128, u128),
    model: bool,
) -> Option<Vec<ChangeItem>> {
    // An absent group contributes zero. A present group without a value
    // invalidates the comparison, even if the other period is empty.
    let value = |group: Option<&Totals>| group.map_or(Some(0), |row| metric.value(row));
    let mut check = (0u128, 0u128);
    let mut rows = Vec::new();
    for (&name, &(current, previous)) in groups {
        let (a, b) = (value(current)?, value(previous)?);
        check.0 = check.0.checked_add(a)?;
        check.1 = check.1.checked_add(b)?;
        if a != b {
            rows.push((name, (a, b, current.is_some())));
        }
    }
    if check != expected {
        return None;
    }
    rows.sort_unstable_by_key(|(name, (a, b, _))| (std::cmp::Reverse(a.abs_diff(*b)), *name));
    let rest = (rows.len() > 5).then(|| {
        rows[5..]
            .iter()
            .fold((0u128, 0u128), |(a, b), (_, (x, y, _))| (a + x, b + y))
    });
    // Normalize before formatting. The combined tail can exceed the first individual change.
    let peak = rows
        .first()
        .map_or(0, |(_, (a, b, _))| a.abs_diff(*b))
        .max(rest.map_or(0, |(a, b)| a.abs_diff(b)))
        .max(1);
    let mut result = Vec::new();
    let item = |title: &str, a: u128, b: u128| {
        let sign = if a > b {
            "+"
        } else if b > a {
            "−"
        } else {
            ""
        };
        let diff = a.abs_diff(b);
        ChangeItem {
            title: title.into(),
            current: exact(metric, a).into(),
            previous: exact(metric, b).into(),
            change: format!("{sign}{}", exact(metric, diff)).into(),
            brief: format!("{sign}{}", metric.tick(diff)).into(),
            increase: a > b,
            magnitude: (diff as f64 / peak as f64) as f32,
            ..Default::default()
        }
    };
    for &(name, (a, b, present)) in rows.iter().take(5) {
        let mut row = item(
            if model {
                model_name(name)
            } else {
                app_label(name)
            },
            a,
            b,
        );
        row.key = name.into();
        row.can_browse = present;
        result.push(row);
    }
    if let Some((a, b)) = rest {
        result.push(item(t::other_changes(), a, b));
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metric_view(
        pair: &PeriodComparison,
        metric: Metric,
        problem: &str,
        shown: &Totals,
    ) -> ChangeMetric {
        super::metric_view(pair, metric, problem, shown, &OnceCell::new())
    }
    #[test]
    fn signed_percentage_points_preserve_small_nonzero_changes_in_both_languages() {
        use litetoken::i18n::Language;
        for (language, unit) in [
            (Language::SimplifiedChinese, "个百分点"),
            (Language::English, "pp"),
        ] {
            language.activate();
            assert_eq!(delta(Metric::Cache, 1, 0), format!("+<0.1 {unit}"));
            assert_eq!(delta(Metric::Cache, 0, 1), format!("−<0.1 {unit}"));
            assert_eq!(
                delta(Metric::Cache, FULL_RATE / 500, 0),
                format!("+0.2 {unit}")
            );
            assert_eq!(delta(Metric::Cache, 0, 0), t::unchanged());
        }
        Language::SimplifiedChinese.activate();
    }

    #[test]
    fn short_periods_include_the_last_partial_day_but_exclude_a_midnight_cutoff() {
        let day = |year, month, date| chrono::NaiveDate::from_ymd_opt(year, month, date).unwrap();
        let mut p = ComparisonPeriod {
            start: day(2026, 12, 31).and_hms_opt(0, 0, 0).unwrap(),
            end: day(2027, 1, 1).and_hms_opt(0, 0, 0).unwrap(),
            ..Default::default()
        };
        assert_eq!(period_caption(&p, true), "2026/12/31");
        p.end += chrono::Duration::minutes(1);
        assert_eq!(period_caption(&p, true), "2026/12/31–2027/01/01");
        p.start = day(2027, 1, 1).and_hms_opt(0, 0, 0).unwrap();
        p.end = day(2027, 1, 8).and_hms_opt(0, 0, 0).unwrap();
        assert_eq!(period_caption(&p, false), "01/01–01/07");
        assert!(bounds(&p).contains("2027-01-08 00:00"));
    }

    #[test]
    fn whole_second_bounds_keep_the_requested_dates_in_the_caption() {
        let mut p = ComparisonPeriod {
            start: "2026-12-31T00:00:00".parse().unwrap(),
            end: "2026-12-31T14:27:33".parse().unwrap(),
            ..Default::default()
        };
        assert!(bounds(&p).ends_with("14:27:33"));
        p.end += chrono::Duration::milliseconds(500);
        assert!(bounds(&p).ends_with("14:27:34"));
        p.end = "2026-12-31T23:59:59.500".parse().unwrap();
        assert!(bounds(&p).ends_with("2027-01-01 00:00:00"));
        assert_eq!(period_caption(&p, true), "2026/12/31");
        p.end = "2026-03-29T01:59:59.500".parse().unwrap();
        p.start = p.end.date().and_time(chrono::NaiveTime::MIN);
        p.exclusive_end = Some("2026-03-29T03:00:00".parse().unwrap());
        assert!(bounds(&p).ends_with("03:00:00"));
    }

    #[test]
    fn fallback_card_and_period_footer_use_disjoint_cost_scopes() {
        use litetoken::i18n::Language;
        for language in [Language::SimplifiedChinese, Language::English] {
            language.activate();
            for status in [
                ComparisonStatus::NotApplicable,
                ComparisonStatus::AmbiguousTime,
            ] {
                let pair = PeriodComparison {
                    status,
                    ..Default::default()
                };
                for (amount, misses, expected) in [
                    (0, 1, "1"),
                    (0, 0, ""),
                    (3 * crate::pricing::UNITS_PER_USD, 2, "2"),
                ] {
                    let shown = Totals {
                        records: 5,
                        recorded_cost_records: 5 - misses,
                        unestimated_records: misses,
                        estimated_usd: Some(amount),
                        ..Default::default()
                    };
                    let result = metric_view(&pair, Metric::Cost, &problem(status), &shown);
                    assert_eq!(result.card_value, crate::pricing::usd(Some(amount)));
                    assert_eq!(result.card_unestimated, expected);
                    assert_eq!(result.reason, problem(status));
                    assert!(result.coverage.is_empty());
                    assert!(
                        metric_view(&pair, Metric::Tokens, &problem(status), &shown)
                            .card_unestimated
                            .is_empty()
                    );
                }
            }
            let period = |count| ComparisonPeriod {
                totals: Totals {
                    records: 5,
                    estimated_usd: Some(0),
                    unestimated_records: count,
                    ..Default::default()
                },
                ..Default::default()
            };
            let pair = PeriodComparison {
                current: period(1),
                previous: period(2),
                status: ComparisonStatus::Ready,
            };
            let shown = period(4);
            let result = metric_view(&pair, Metric::Cost, "", &shown.totals);
            assert!(result.card_unestimated.is_empty());
            assert!(result.coverage.contains(&t::unestimated_count("1")));
            assert!(result.coverage.contains(&t::unestimated_count("2")));
            assert!(!result.coverage.contains(&t::unestimated_count("4")));
        }
        Language::SimplifiedChinese.activate();
    }

    #[test]
    fn offline_previous_source_blocks_a_false_drop_but_unused_tools_do_not() {
        let mut pair = PeriodComparison::default();
        pair.current.sources.push(Breakdown {
            name: "claude".into(),
            totals: Totals::default(),
        });
        let check = |pair: &PeriodComparison, rows: &dyn Fn(Source) -> Option<SourceSync>| {
            source_warning(pair, |i| {
                rows(Source::ALL[i])
                    .as_ref()
                    .map(|s| source_state(s, false))
            })
        };
        let good = || SourceSync {
            found: true,
            files: 1,
            paths: Vec::new(),
            checked_at: 1,
            last_success_at: Some(1),
            compressed_files: 0,
            skipped: 0,
            io_errors: 0,
            conflicts: 0,
        };
        assert!(check(&pair, &|s| (s == Source::Claude).then(good)).is_none());
        pair.previous.sources.push(Breakdown {
            name: "gemini".into(),
            totals: Totals::default(),
        });
        let Some(SourceWarning::Blocked(index, reason)) =
            check(&pair, &|s| (s == Source::Claude).then(good))
        else {
            panic!("offline source")
        };
        assert_eq!(Source::ALL[index], Source::Gemini);
        assert!(reason.contains("Gemini"));
        assert!(
            check(&pair, &|s| matches!(s, Source::Claude | Source::Gemini)
                .then(good))
            .is_none()
        );
        let Some(SourceWarning::Partial(index, note)) = check(&pair, &|tool| {
            Some(SourceSync {
                skipped: if tool == Source::Claude { 53 } else { 0 },
                ..good()
            })
        }) else {
            panic!("skips should allow a qualified comparison")
        };
        assert_eq!(Source::ALL[index], Source::Claude);
        assert!(note.contains("跳过 53 条"));
        let Some(SourceWarning::Partial(index, note)) = source_warning(&pair, |i| {
            Some(source_state(&good(), Source::ALL[i] == Source::Gemini))
        }) else {
            panic!("unresolved prefix should qualify the comparison")
        };
        assert_eq!(Source::ALL[index], Source::Gemini);
        assert_eq!(note, format!("Gemini CLI · {}", t::some_skipped()));
        for (io_errors, conflicts) in [(1, 0), (0, 1)] {
            let warning = check(&pair, &|tool| {
                Some(if tool == Source::Claude {
                    SourceSync {
                        skipped: 53,
                        ..good()
                    }
                } else {
                    SourceSync {
                        io_errors,
                        conflicts,
                        ..good()
                    }
                })
            });
            assert!(
                matches!(warning, Some(SourceWarning::Blocked(i,_)) if Source::ALL[i]==Source::Gemini)
            );
        }
    }
    #[test]
    fn weighted_hit_rates_keep_comparability_separate_from_overall_change() {
        use crate::domain::CacheSample;
        use slint::Model;
        fn period(groups: &[(&str, u128, u128)]) -> ComparisonPeriod {
            let mut p = ComparisonPeriod::default();
            for &(name, read, input) in groups {
                let mut totals = Totals {
                    records: 1,
                    ..Default::default()
                };
                if input > 0 {
                    totals.cache_sample = CacheSample {
                        read,
                        input,
                        records: 1,
                    };
                    p.totals.cache_sample.input += input;
                    p.totals.cache_sample.read += read;
                    p.totals.cache_sample.records += 1;
                }
                p.totals.records += 1;
                p.models.push(Breakdown {
                    name: name.into(),
                    totals,
                });
            }
            p.sources = p.models.clone();
            p
        }
        let compare = |previous, current| {
            let pair = PeriodComparison {
                status: ComparisonStatus::Ready,
                previous,
                current,
            };
            metric_view(&pair, Metric::Cache, "", &pair.current.totals)
        };
        for language in [
            litetoken::i18n::Language::English,
            litetoken::i18n::Language::SimplifiedChinese,
        ] {
            language.activate();
            let absent = compare(period(&[("A", 80, 100)]), period(&[("B", 20, 100)]));
            assert_eq!(absent.summary, t::rate_delta("−60.0"));
            assert_eq!(absent.model_note, t::no_common_models());
            assert_eq!(absent.source_note, t::no_common_tools());
            let shifted = compare(
                period(&[("A", 810, 900), ("B", 30, 100)]),
                period(&[("A", 90, 100), ("B", 270, 900)]),
            );
            assert_eq!(shifted.baseline, "84.0%");
            assert_eq!(shifted.value, "36.0%");
            assert_eq!(shifted.net, t::rate_delta("−48.0"));
            assert_eq!(shifted.inputs, t::rate_inputs(840, 1000, 360, 1000));
            let flat = compare(period(&[("A", 60, 100)]), period(&[("A", 30, 50)]));
            assert_eq!(flat.summary, t::unchanged());
            for r in [shifted, flat] {
                assert_eq!(r.model_note, t::models_steady());
                assert_eq!(r.source_note, t::tools_steady());
                assert_eq!(r.models.row_count() + r.sources.row_count(), 0);
            }
            let offset = compare(
                period(&[("A", 80, 100), ("B", 20, 100)]),
                period(&[("A", 20, 100), ("B", 80, 100)]),
            );
            assert_eq!(offset.net, t::unchanged());
            assert!(offset.model_note.is_empty() && offset.source_note.is_empty());
            for rows in [offset.models, offset.sources] {
                assert_eq!(rows.row_count(), 2);
                assert_eq!(rows.row_data(0).unwrap().change, t::rate_delta("−60.0"));
                assert_eq!(rows.row_data(1).unwrap().change, t::rate_delta("+60.0"));
            }
            let mut one = period(&[("B", 20, 100), ("A", 0, 0)]);
            one.sources[0].name = "A".into();
            let mixed = compare(period(&[("A", 80, 100)]), one);
            assert_eq!(mixed.model_note, t::no_common_models());
            assert_eq!(mixed.sources.row_count(), 1);
            assert_eq!(
                compare(period(&[("A", 0, 0)]), period(&[("A", 60, 100)])).reason,
                t::no_valid_samples()
            );
            let states = [
                ComparisonStatus::NoPrevious,
                ComparisonStatus::NoCurrent,
                ComparisonStatus::NotApplicable,
            ]
            .map(problem);
            assert_eq!(
                states
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                3
            );
        }
        litetoken::i18n::Language::SimplifiedChinese.activate();
    }

    #[test]
    fn rates_use_paired_totals_and_percentage_points_without_adding_subgroups() {
        use crate::domain::CacheSample;
        use slint::Model;
        let totals = |read, input| Totals {
            records: 3,
            cache_sample: CacheSample {
                input,
                read,
                records: 2,
            },
            ..Default::default()
        };
        let row = |name: &str, read, input| Breakdown {
            name: name.into(),
            totals: totals(read, input),
        };
        let mut pair = PeriodComparison {
            status: ComparisonStatus::Ready,
            current: ComparisonPeriod {
                totals: totals(90, 110),
                models: vec![row("a", 90, 100), row("b", 0, 10), row("c", 0, 0)],
                ..Default::default()
            },
            previous: ComparisonPeriod {
                totals: totals(55, 110),
                models: vec![row("a", 50, 100), row("b", 5, 10)],
                ..Default::default()
            },
        };
        let compare = |p: &PeriodComparison| metric_view(p, Metric::Cache, "", &p.current.totals);
        let change = compare(&pair);
        assert_eq!(change.value, "81.8%");
        assert_eq!(change.summary, "+31.8 个百分点");
        assert_eq!(change.models.row_count(), 2);
        assert_eq!(change.models.row_data(0).unwrap().change, "−50.0 个百分点");
        assert_eq!(change.models.row_data(1).unwrap().change, "+40.0 个百分点");
        pair.previous.totals.cache_sample = CacheSample::default();
        assert!(!compare(&pair).reason.is_empty());
        assert_eq!(compare(&pair).baseline, "—");
        assert_eq!(delta(Metric::Cache, FULL_RATE / 2, 0), "+50.0 个百分点");
    }

    #[test]
    fn zero_cost_comparisons_respect_sync_and_source_status() {
        assert_eq!(delta(Metric::Tokens, 0, 0), "持平");
        assert_eq!(delta(Metric::Tokens, 8, 0), "新增 8");
        assert!(delta(Metric::Tokens, 1_000_000, 800_000).contains("+25.0%"));
        let total = Totals {
            total: Some(90),
            estimated_usd: Some(100),
            records: 3,
            ..Totals::default()
        };
        let row = Breakdown {
            name: "item".into(),
            totals: total.clone(),
        };
        let period = ComparisonPeriod {
            totals: total.clone(),
            models: vec![row.clone()],
            sources: vec![row],
            ..Default::default()
        };
        let pair = PeriodComparison {
            status: ComparisonStatus::Ready,
            current: period.clone(),
            previous: period,
        };
        assert_eq!(
            metric_view(&pair, Metric::Tokens, "", &total)
                .summary
                .as_str(),
            "持平"
        );
        let cost = metric_view(&pair, Metric::Cost, "", &total);
        assert!(cost.coverage.is_empty() && cost.reason.is_empty());
        assert_eq!(cost.summary, "持平");
        let busy = metric_view(&pair, Metric::Cost, "正在同步，完成后再比较", &total);
        assert_eq!(busy.reason, "正在同步，完成后再比较");
        assert!(
            !metric_view(&pair, Metric::Tokens, "来源有异常", &total)
                .reason
                .is_empty()
        );
    }
    #[test]
    fn record_changes_include_incomplete_rows() {
        use slint::Model;

        let period = |records| {
            let totals = Totals {
                records,
                incomplete: true,
                ..Default::default()
            };
            let row = Breakdown {
                name: "item".into(),
                totals: totals.clone(),
            };
            ComparisonPeriod {
                totals,
                models: vec![row.clone()],
                sources: vec![row],
                ..Default::default()
            }
        };
        let pair = PeriodComparison {
            status: ComparisonStatus::Ready,
            current: period(28),
            previous: period(20),
        };
        let change = metric_view(&pair, Metric::Records, "", &pair.current.totals);
        assert_eq!(change.summary, "+8  ·  +40.0%");
        assert_eq!(change.models.row_data(0).unwrap().change, "+8");
        assert_eq!(change.sources.row_data(0).unwrap().current, "28");
    }

    #[test]
    fn zero_cost_future_event_still_prevents_drill_into_a_different_period() {
        let totals = Totals {
            records: 1,
            estimated_usd: Some(0),
            ..Totals::default()
        };
        let period = ComparisonPeriod {
            totals: totals.clone(),
            ..Default::default()
        };
        let pair = PeriodComparison {
            current: period.clone(),
            previous: period,
            status: ComparisonStatus::Ready,
        };
        let shown = Totals {
            records: 2,
            ..totals
        };
        assert!(
            metric_view(&pair, Metric::Cost, "", &shown)
                .reason
                .contains("截止时间")
        );
    }

    #[test]
    fn signed_changes_use_union_and_exact_units() {
        let row = |name: &str, v: u64| Breakdown {
            name: name.into(),
            totals: Totals {
                estimated_usd: Some(u128::from(v) * crate::pricing::UNITS_PER_USD),
                ..Totals::default()
            },
        };
        let usd = crate::pricing::UNITS_PER_USD;
        let rows = contributors(
            Metric::Cost,
            &align(&[row("A", 12)], &[row("A", 4), row("B", 2)]),
            (12 * usd, 6 * usd),
            true,
        )
        .unwrap();
        assert_eq!(rows[0].change.as_str(), "+$8.00");
        assert_eq!(rows[0].brief, "+$8.00");
        assert_eq!(rows[0].key, "A");
        assert!(rows[0].can_browse);
        assert_eq!(rows[1].change.as_str(), "−$2.00");
        assert!(!rows[1].can_browse);
        let many = ["A", "B", "C", "D", "E", "F"].map(|name| row(name, 1));
        let top = contributors(Metric::Cost, &align(&many, &[]), (6 * usd, 0), true).unwrap();
        assert_eq!(top.len(), 6);
        assert!(top[4].can_browse);
        assert!(!top[5].can_browse);
        assert!(contributors(Metric::Cost, &align(&[row("A", 12)], &[]), (0, 0), true).is_none());
    }
}
