use chrono::{Datelike, Days, Months, NaiveDate};

use crate::domain::{Breakdown, GroupBy, Period, Totals};
use crate::pricing::{CODEX_AUTO_REVIEW_MODEL, UNITS_PER_USD, usd};

use super::{DateBounds, Metric};

pub(super) fn format_count(value: Option<u64>) -> String {
    let Some(value) = value else {
        return "—".to_owned();
    };
    let digits = value.to_string();
    let mut output = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            output.push(',');
        }
        output.push(digit);
    }
    output
}

pub(super) fn token_count(value: Option<u64>) -> String {
    let Some(count) = value.filter(|&count| count >= 10_000) else {
        return format_count(value);
    };
    for (unit, factor) in [
        ("万", 10_000),
        ("亿", 100_000_000),
        ("万亿", 1_000_000_000_000),
    ] {
        let tenths = (u128::from(count) * 10 + factor / 2) / factor;
        if tenths < 100_000 || unit == "万亿" {
            return format!("{}.{}{unit}", tenths / 10, tenths % 10);
        }
    }
    unreachable!("the largest Token unit has no upper bound")
}

fn compact_usd(value: Option<u128>) -> String {
    if let Some(value) = value {
        for (unit, factor) in [("亿", 100_000_000), ("万", 10_000)] {
            if value >= UNITS_PER_USD * factor {
                return format!(
                    "${:.1}{unit}",
                    value as f64 / (UNITS_PER_USD * factor) as f64
                );
            }
        }
    }
    usd(value)
}

impl Metric {
    pub(super) fn unit(self) -> &'static str {
        match self {
            Self::Tokens => "Token",
            Self::Cost => "USD",
        }
    }

    pub(super) fn value(self, totals: &Totals) -> Option<u128> {
        match self {
            Self::Tokens => totals.total.map(u128::from),
            Self::Cost => totals.estimated_usd,
        }
    }

    pub(super) fn detail(self, totals: &Totals) -> String {
        self.detail_value(self.value(totals))
    }

    pub(super) fn detail_value(self, value: Option<u128>) -> String {
        match self {
            Self::Tokens => format!("{} Token", token_count(value.map(|v| v as u64))),
            Self::Cost => usd(value),
        }
    }

    pub(super) fn tick(self, value: u128) -> String {
        match self {
            Self::Tokens => token_count(Some(value as u64)),
            Self::Cost => compact_usd(Some(value)),
        }
    }
}

pub fn short_date(date: NaiveDate) -> String {
    format!("{}/{}", date.month(), date.day())
}

pub(super) fn date_text(bounds: DateBounds) -> String {
    match bounds {
        (Some(start), Some(end)) if start == end => start.format("%Y-%m-%d").to_string(),
        (Some(start), Some(end)) => format!(
            "{}  —  {}",
            start.format("%Y-%m-%d"),
            end.format("%Y-%m-%d")
        ),
        _ => "全部日期".to_owned(),
    }
}

pub(super) fn price_note(totals: Option<&Totals>) -> String {
    let Some(totals) = totals else {
        return String::new();
    };
    let missing = totals.records.saturating_sub(totals.priced_records);
    if missing != 0 {
        format!("{} 条未计价", format_count(Some(missing)))
    } else if totals.historical_records > 0 {
        "含已保存的历史估算".into()
    } else if totals.recorded_cost_records > 0 {
        "含日志记录费用".into()
    } else if totals.estimated_usd.is_some() {
        "按标准 API 单价".into()
    } else {
        String::new()
    }
}

pub(super) fn review_price_note(row: &Breakdown, use_luna: bool) -> Option<&'static str> {
    (row.name == CODEX_AUTO_REVIEW_MODEL && row.totals.priced_records != 0).then_some(if use_luna {
        "含 GPT-5.6 Luna 估算"
    } else {
        "含本地零价估算"
    })
}

#[derive(Clone, Copy)]
pub(super) struct TrendBar {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub value: Option<u128>,
}

impl TrendBar {
    pub(super) fn tooltip(self, metric: Metric) -> (String, String) {
        let start = self.start.format("%Y-%m-%d");
        let date = if self.start == self.end {
            start.to_string()
        } else {
            format!("{start} 至 {}", self.end.format("%Y-%m-%d"))
        };
        let value = if metric == Metric::Cost && self.value.is_none() {
            "未计价".to_owned()
        } else {
            metric.detail_value(self.value)
        };
        (date, value)
    }
}

pub(super) fn empty_trend(series: &[Period], metric: Metric) -> Option<&'static str> {
    if series.is_empty() {
        Some("这个范围内暂无用量")
    } else if metric == Metric::Cost
        && !series
            .iter()
            .any(|point| point.totals.estimated_usd.is_some())
    {
        Some("这个范围内暂无可计价记录")
    } else {
        None
    }
}

pub(super) fn period_label(date: NaiveDate, group: GroupBy) -> String {
    if group == GroupBy::Month {
        date.format("%Y/%m").to_string()
    } else {
        short_date(date)
    }
}

pub(super) fn period_start(date: NaiveDate, group: GroupBy) -> NaiveDate {
    match group {
        GroupBy::Day => date,
        GroupBy::Week => date
            .checked_sub_days(chrono::Days::new(
                date.weekday().num_days_from_monday().into(),
            ))
            .unwrap_or(date),
        GroupBy::Month => date.with_day(1).unwrap_or(date),
    }
}

pub(super) fn period_span(
    start: NaiveDate,
    group: GroupBy,
    (lower, upper): DateBounds,
) -> (NaiveDate, NaiveDate) {
    let end = match group {
        GroupBy::Day => Some(start),
        GroupBy::Week => start.checked_add_days(Days::new(6)),
        GroupBy::Month => start.checked_add_months(Months::new(1)).and_then(|next| next.pred_opt()),
    }
    .unwrap_or(NaiveDate::MAX);
    (
        lower.map_or(start, |date| date.max(start)),
        upper.map_or(end, |date| date.min(end)),
    )
}

pub(super) fn period_index(date: NaiveDate, group: GroupBy) -> i64 {
    let days = i64::from(date.num_days_from_ce());
    match group {
        GroupBy::Day => days,
        GroupBy::Week => (days - 1).div_euclid(7),
        GroupBy::Month => i64::from(date.year()) * 12 + i64::from(date.month0()),
    }
}

pub(super) fn model_name(name: &str) -> &str {
    if name.is_empty() {
        "未知模型"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::token_count;
    use super::{GroupBy, NaiveDate, period_span};

    #[test]
    fn chart_periods_clip_partial_weeks_and_include_full_months() {
        let date = |year, month, day| NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let lower = date(2026, 12, 30);
        let upper = date(2027, 1, 2);
        assert_eq!(
            period_span(date(2026, 12, 28), GroupBy::Week, (Some(lower), Some(upper))),
            (lower, upper)
        );
        assert_eq!(
            period_span(date(2028, 2, 1), GroupBy::Month, (None, None)),
            (date(2028, 2, 1), date(2028, 2, 29))
        );
        assert_eq!(
            period_span(date(2026, 12, 31), GroupBy::Day, (Some(lower), Some(upper))),
            (date(2026, 12, 31), date(2026, 12, 31))
        );
    }

    #[test]
    fn token_counts_use_one_decimal_when_scaled() {
        for (count, label) in [
            (None, "—"),
            (Some(0), "0"),
            (Some(9_999), "9,999"),
            (Some(10_000), "1.0万"),
            (Some(14_500), "1.5万"),
            (Some(99_999_499), "9999.9万"),
            (Some(99_999_500), "1.0亿"),
            (Some(1_120_156_766), "11.2亿"),
            (Some(999_995_000_000), "1.0万亿"),
            (Some(u64::MAX), "18446744.1万亿"),
        ] {
            assert_eq!(token_count(count), label);
        }
    }
}
