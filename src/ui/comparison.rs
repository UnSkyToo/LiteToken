//! Compare the two periods returned with the displayed report. Changes must
//! reconcile to the exact total before we show a ranking of contributors.
use super::slint_main::{ChangeItem, ChangeMetric, ChangeView, list};
use super::usage_details::exact_cost;
use super::view::{format_count, model_name};
use super::{Metric, Ui};
use crate::app::SyncStatus;
use crate::domain::{
    Breakdown, ComparisonPeriod, ComparisonStatus, PeriodComparison, Source, Totals, app_label,
};
use std::collections::BTreeMap;

fn bounds(p: &ComparisonPeriod) -> String {
    let start = p.start.format("%Y-%m-%d %H:%M");
    let end = p.end.format("%Y-%m-%d %H:%M");
    format!("{start}  –  {end}")
}

fn problem(status: ComparisonStatus) -> &'static str {
    match status {
        ComparisonStatus::NotApplicable => "此范围没有可用的上一周期",
        ComparisonStatus::AmbiguousTime => "本地时区变化，无法确定同一截止时间",
        ComparisonStatus::MissingDays => "部分日期没有记录，无法确认数据覆盖",
        ComparisonStatus::NoPrevious => "上一周期暂无记录",
        ComparisonStatus::NoCurrent => "本期暂无记录",
        ComparisonStatus::Ready => "",
    }
}

fn source_warning(pair: &PeriodComparison, mut available: impl FnMut(Source) -> bool) -> bool {
    // Only tools observed in one of these windows can contribute a change.
    // An offline tool's old rows must never be presented as a real decrease.
    Source::ALL.into_iter().any(|tool| {
        pair.current
            .sources
            .iter()
            .chain(&pair.previous.sources)
            .any(|row| row.name == tool.id())
            && !available(tool)
    })
}

pub(super) fn view(ui: &Ui) -> ChangeView {
    let Some(shown) = &ui.main.report else {
        return ChangeView::default();
    };
    let Some(pair) = shown.data.comparison.as_deref() else {
        return ChangeView::default();
    };
    let issue = if ui.main.surface.failed() {
        "读取失败，当前显示上次结果"
    } else if ui.main.surface.pending() {
        "正在更新报表"
    } else if ui.sync.busy() {
        "正在同步，完成后再比较"
    } else if matches!(
        ui.sync,
        SyncStatus::Failed | SyncStatus::ConfigError | SyncStatus::IncompatibleDatabase
    ) || source_warning(pair, |source| {
        ui.backend.source_sync(source).1.is_some_and(|row| {
            row.found
                && row.files > 0
                && row.io_errors == 0
                && row.skipped == 0
                && row.conflicts == 0
        })
    }) {
        "来源离线、存在异常或冲突，请查看同步详情"
    } else {
        problem(pair.status)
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
    let scope = format!(
        "{}  /  {}",
        shown.query.source.as_deref().map_or("全部工具", app_label),
        shown.query.model.as_deref().map_or("全部模型", model_name)
    );
    ChangeView {
        scope: scope.into(),
        current: current.into(),
        previous: previous.into(),
        tokens: metric_view(pair, Metric::Tokens, issue, &shown.data.totals),
        records: metric_view(pair, Metric::Records, issue, &shown.data.totals),
        cost: metric_view(pair, Metric::Cost, issue, &shown.data.totals),
    }
}

fn delta(metric: Metric, now: u128, old: u128) -> String {
    if now == old {
        return "持平".into();
    }
    let sign = if now > old { "+" } else { "−" };
    let diff = now.abs_diff(old);
    let amount = metric.tick(diff);
    if old == 0 {
        return format!("新增 {amount}");
    }
    let relative = diff as f64 * 100.0 / old as f64;
    let percent = if relative < 0.05 {
        "<0.1".to_owned()
    } else if relative > 99999.9 {
        ">99999".to_owned()
    } else {
        format!("{relative:.1}")
    };
    format!("{sign}{amount}  ·  {sign}{percent}%")
}

fn exact(metric: Metric, n: u128) -> String {
    match metric {
        Metric::Tokens | Metric::Records => format_count(Some(n as u64)),
        Metric::Cost => exact_cost(n),
    }
}
fn metric_view(
    pair: &PeriodComparison,
    metric: Metric,
    problem: &str,
    shown: &Totals,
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
        baseline: value(old).into(),
        ..Default::default()
    };
    if show {
        result.coverage = format!(
            "计价覆盖  本期 {}/{} 条  ·  上期 {}/{} 条",
            a.priced_records, a.records, b.priced_records, b.records
        )
        .into();
    }
    let issue = if !problem.is_empty() {
        problem
    } else if shown.records != a.records || metric.value(shown) != now {
        "本期有截止时间以后的记录"
    } else if metric == Metric::Tokens && (a.incomplete || b.incomplete) {
        "部分记录的 Token 计数不完整"
    } else if metric == Metric::Cost
        && (a.priced_records < a.records || b.priced_records < b.records)
    {
        "部分记录未计价，仅列已计价小计"
    } else if now.is_none() || old.is_none() {
        "暂无可比数据"
    } else {
        ""
    };
    if !issue.is_empty() {
        result.summary = match pair.status {
            ComparisonStatus::NotApplicable => "此范围不比较",
            ComparisonStatus::NoPrevious => "暂无上期数据",
            ComparisonStatus::NoCurrent => "本期暂无数据",
            _ => "暂无法比较",
        }
        .into();
        result.reason = issue.into();
        return result;
    }
    let now = now.unwrap();
    let old = old.unwrap();
    let models = contributors(
        metric,
        &pair.current.models,
        &pair.previous.models,
        (now, old),
        true,
    );
    let sources = contributors(
        metric,
        &pair.current.sources,
        &pair.previous.sources,
        (now, old),
        false,
    );
    if let (Some(models), Some(sources)) = (models, sources) {
        result.summary = delta(metric, now, old).into();
        result.models = list(models);
        result.sources = list(sources);
    } else {
        result.summary = "暂无法比较".into();
        result.reason = "分组数据无法与总量核对".into();
    }
    result
}

fn contributors(
    metric: Metric,
    current: &[Breakdown],
    previous: &[Breakdown],
    expected: (u128, u128),
    model: bool,
) -> Option<Vec<ChangeItem>> {
    let mut values = BTreeMap::new();
    let mut check = (0u128, 0u128);
    for r in current {
        let v = metric.value(&r.totals)?;
        check.0 = check.0.checked_add(v)?;
        values.insert(r.name.as_str(), (v, 0u128, true));
    }
    for r in previous {
        let v = metric.value(&r.totals)?;
        check.1 = check.1.checked_add(v)?;
        values.entry(r.name.as_str()).or_default().1 = v;
    }
    if check != expected {
        return None;
    }
    let mut rows = values
        .into_iter()
        .filter(|(_, (a, b, _))| a != b)
        .collect::<Vec<_>>();
    rows.sort_unstable_by_key(|(name, (a, b, _))| (std::cmp::Reverse(a.abs_diff(*b)), *name));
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
    if rows.len() > 5 {
        let (a, b) = rows[5..]
            .iter()
            .fold((0, 0), |(a, b), (_, (x, y, _))| (a + x, b + y));
        result.push(item("其他变化项", a, b));
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_previous_source_blocks_a_false_drop_but_unused_tools_do_not() {
        let mut pair = PeriodComparison::default();
        pair.current.sources.push(Breakdown {
            name: "claude".into(),
            totals: Totals::default(),
        });
        assert!(!source_warning(&pair, |s| s == Source::Claude));
        pair.previous.sources.push(Breakdown {
            name: "gemini".into(),
            totals: Totals::default(),
        });
        assert!(source_warning(&pair, |s| s == Source::Claude));
        assert!(!source_warning(&pair, |s| matches!(
            s,
            Source::Claude | Source::Gemini
        )));
    }
    #[test]
    fn zero_is_distinct_from_missing_and_unpriced_values_hide_only_cost_delta() {
        assert_eq!(delta(Metric::Tokens, 0, 0), "持平");
        assert_eq!(delta(Metric::Tokens, 8, 0), "新增 8");
        assert!(delta(Metric::Tokens, 1_000_000, 800_000).contains("+25.0%"));
        let total = Totals {
            total: Some(90),
            estimated_usd: Some(100),
            records: 3,
            priced_records: 2,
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
        assert!(
            metric_view(&pair, Metric::Cost, "", &total)
                .reason
                .contains("未计价")
        );
        assert!(
            !metric_view(&pair, Metric::Tokens, "来源有异常", &total)
                .reason
                .is_empty()
        );
    }
    #[test]
    fn record_changes_include_unpriced_and_incomplete_rows() {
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
            priced_records: 1,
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
            priced_records: 2,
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
            &[row("A", 12)],
            &[row("A", 4), row("B", 2)],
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
        let top = contributors(Metric::Cost, &many, &[], (6 * usd, 0), true).unwrap();
        assert_eq!(top.len(), 6);
        assert!(top[4].can_browse);
        assert!(!top[5].can_browse);
        assert!(contributors(Metric::Cost, &[row("A", 12)], &[], (0, 0), true).is_none());
    }
}
