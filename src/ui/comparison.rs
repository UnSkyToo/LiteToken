//! Compare the two periods returned with the displayed report. Changes must
//! reconcile to the exact total before we show a ranking of contributors.
use super::slint_main::{ChangeItem, ChangeMetric, ChangeView, list};
use super::usage_details::exact_cost;
use super::view::{FULL_RATE, format_count, model_name, rate_text};
use super::{Metric, Ui};
use crate::app::{SourceSync, SyncStatus};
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

fn source_warning(
    pair: &PeriodComparison,
    mut recent: impl FnMut(Source) -> Option<SourceSync>,
) -> Option<(usize, String)> {
    // Check both periods, so an offline source cannot look like a real drop.
    Source::ALL
        .into_iter()
        .enumerate()
        .find_map(|(index, tool)| {
            if !pair
                .current
                .sources
                .iter()
                .chain(&pair.previous.sources)
                .any(|row| row.name == tool.id())
            {
                return None;
            }
            let message = match recent(tool) {
                None => "尚无检查结果".to_string(),
                Some(row) if !row.found => "未找到来源".to_string(),
                Some(row) if row.io_errors > 0 => format!("读取异常 {} 项", row.io_errors),
                Some(row) if row.conflicts > 0 => format!("来源冲突 {} 条", row.conflicts),
                Some(row) if row.skipped > 0 => format!("同步跳过 {} 条记录", row.skipped),
                Some(row) if row.files == 0 => "没有可读取的日志".to_string(),
                Some(_) => return None,
            };
            Some((index, format!("{} · {message}", tool.label())))
        })
}

pub(super) fn view(ui: &Ui) -> ChangeView {
    let Some(shown) = &ui.main.report else {
        return ChangeView::default();
    };
    let Some(pair) = shown.data.comparison.as_deref() else {
        return ChangeView::default();
    };
    let mut sync_issue = false;
    let mut sync_tool = -1;
    let source_issue;
    let issue = if ui.main.surface.failed() {
        "读取失败，当前显示上次结果"
    } else if ui.main.surface.pending() {
        "正在更新报表"
    } else if ui.sync.busy() {
        "正在同步，完成后再比较"
    } else if matches!(
        ui.sync,
        SyncStatus::Failed | SyncStatus::ConfigError | SyncStatus::IncompatibleDatabase
    ) {
        sync_issue = true;
        match ui.sync {
            SyncStatus::ConfigError => "配置读取失败",
            SyncStatus::IncompatibleDatabase => "数据库格式不兼容",
            _ => "同步失败，当前使用上次结果",
        }
    } else if let Some((index, message)) =
        source_warning(pair, |source| ui.backend.source_sync(source).1)
    {
        sync_issue = true;
        sync_tool = index as i32;
        source_issue = message;
        &source_issue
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
        sync_issue,
        sync_tool,
        scope: scope.into(),
        current: current.into(),
        previous: previous.into(),
        tokens: metric_view(pair, Metric::Tokens, issue, &shown.data.totals),
        records: metric_view(pair, Metric::Records, issue, &shown.data.totals),
        cost: metric_view(pair, Metric::Cost, issue, &shown.data.totals),
        cache: metric_view(pair, Metric::Cache, issue, &shown.data.totals),
    }
}

fn delta(metric: Metric, now: u128, old: u128) -> String {
    if now == old {
        return "持平".into();
    }
    let sign = if now > old { "+" } else { "−" };
    let diff = now.abs_diff(old);
    if metric == Metric::Cache {
        let points = diff as f64 * 100.0 / FULL_RATE as f64;
        return if points < 0.05 {
            format!("{sign}<0.1 个百分点")
        } else {
            format!("{sign}{points:.1} 个百分点")
        };
    }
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
        Metric::Cache => rate_text(n),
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
    if show && metric == Metric::Cache {
        result.coverage = format!(
            "有效缓存样本  本期 {}/{} 条  ·  上期 {}/{} 条",
            a.cache_sample.records, a.records, b.cache_sample.records, b.records
        )
        .into();
    } else if show {
        result.coverage = format!(
            "计价覆盖  本期 {}/{} 条  ·  上期 {}/{} 条",
            a.priced_records, a.records, b.priced_records, b.records
        )
        .into();
    }
    let issue = if !problem.is_empty() {
        problem
    } else if shown.records != a.records
        || metric.value(shown) != now
        || (metric == Metric::Cache && shown.cache_sample != a.cache_sample)
    {
        "本期有截止时间以后的记录"
    } else if metric == Metric::Tokens && (a.incomplete || b.incomplete) {
        "部分记录的 Token 计数不完整"
    } else if metric == Metric::Cost
        && (a.priced_records < a.records || b.priced_records < b.records)
    {
        result.unpriced = true;
        "部分记录未计价，仅列已计价小计"
    } else if metric == Metric::Cache && (now.is_none() || old.is_none()) {
        "本期或上期没有有效缓存样本"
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
    if metric == Metric::Cache {
        result.summary = delta(metric, now, old).into();
        result.models = list(rate_changes(
            &pair.current.models,
            &pair.previous.models,
            true,
        ));
        result.sources = list(rate_changes(
            &pair.current.sources,
            &pair.previous.sources,
            false,
        ));
        return result;
    }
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

// Rates are non-additive. Compare only groups sampled in both periods
// and never add their percentage point changes into an "other" row.
fn rate_changes(current: &[Breakdown], previous: &[Breakdown], models: bool) -> Vec<ChangeItem> {
    let previous: BTreeMap<_, _> = previous
        .iter()
        .filter_map(|r| Some((r.name.as_str(), Metric::Cache.value(&r.totals)?)))
        .collect();
    let mut changes: Vec<_> = current
        .iter()
        .filter_map(|r| {
            let name = r.name.as_str();
            let a = Metric::Cache.value(&r.totals)?;
            let b = *previous.get(name)?;
            (a != b).then_some((name, a, b))
        })
        .collect();
    changes.sort_unstable_by_key(|&(name, a, b)| (std::cmp::Reverse(a.abs_diff(b)), name));
    changes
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
                can_browse: true,
            }
        })
        .collect()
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
        assert!(source_warning(&pair, |s| (s == Source::Claude).then(good)).is_none());
        pair.previous.sources.push(Breakdown {
            name: "gemini".into(),
            totals: Totals::default(),
        });
        let (index, reason) = source_warning(&pair, |s| (s == Source::Claude).then(good)).unwrap();
        assert_eq!(Source::ALL[index], Source::Gemini);
        assert!(reason.contains("Gemini"));
        assert!(
            source_warning(&pair, |s| matches!(s, Source::Claude | Source::Gemini)
                .then(good))
            .is_none()
        );
        let (_, reason) = source_warning(&pair, |_| {
            Some(SourceSync {
                skipped: 53,
                ..good()
            })
        })
        .unwrap();
        assert!(reason.contains("跳过 53 条"));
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
