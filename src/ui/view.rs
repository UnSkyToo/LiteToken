use chrono::{Datelike, NaiveDate};

use crate::domain::{Breakdown, CacheSample, GroupBy, Period, Totals};
use crate::pricing::{CODEX_AUTO_REVIEW_MODEL, UNITS_PER_USD, usd};

use super::slint_main::UsageSummary;
use super::{DateBounds, Metric};

pub(super) fn session_title(
    key: &str,
    alias: Option<&str>,
    upstream: Option<&str>,
) -> (String, String) {
    let short = key.chars().take(8).collect::<String>();
    match alias.or(upstream) {
        Some(name) => (name.to_owned(), short),
        None => (format!("会话 · {short}"), String::new()),
    }
}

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
    let (mut number, unit) = token_parts(value);
    number.push_str(unit);
    number
}

// Keep the same precision on every analysis tab. Compare unrounded totals.
pub(super) fn analysis_tokens(value: Option<u64>) -> String {
    let Some(count) = value.filter(|n| *n >= 10_000) else {
        return format_count(value);
    };
    let (unit, divisor) = if count >= 1_000_000_000_000 {
        ("万亿", 1_000_000_000_000)
    } else if count >= 100_000_000 {
        ("亿", 100_000_000)
    } else {
        ("万", 10_000)
    };
    let hundredths = (u128::from(count) * 100 + divisor / 2) / divisor;
    format!("{}.{:02}{unit}", hundredths / 100, hundredths % 100)
}

pub(super) fn usage_summary(totals: Option<&Totals>) -> UsageSummary {
    let (number, unit) = token_parts(totals.and_then(|total| total.total));
    UsageSummary {
        total: number.into(),
        total_unit: unit.into(),
        records: format_count(totals.map(|total| total.records)).into(),
        spent: usd(totals.and_then(|total| total.estimated_usd)).into(),
        price_note: price_note(totals).into(),
        unpriced: totals.is_some_and(|t| t.records > t.priced_records),
        incomplete: totals.is_some_and(|t| t.incomplete),
        input: token_count(totals.and_then(|total| total.fresh_input)).into(),
        output: token_count(totals.and_then(|total| total.output)).into(),
        cache_read: token_count(totals.and_then(|total| total.cache_read)).into(),
        cache_write: token_count(totals.and_then(|total| total.cache_write)).into(),
        cache_rate: totals
            .and_then(|total| cache_hit_rate(total.cache_sample))
            .unwrap_or_else(|| "—".into())
            .into(),
        cache_records: format_count(totals.map(|total| total.cache_sample.records)).into(),
    }
}

// Keep the ratio unrounded until display. Unlike additive metrics, bucket
// and group rates must always be derived from their merged input/read sums.
pub(super) const FULL_RATE: u128 = 1_000_000_000_000;

pub(super) fn rate_value(sample: CacheSample) -> Option<u128> {
    if sample.input == 0 || sample.read > sample.input {
        return None;
    }
    Some(match sample.read.checked_mul(FULL_RATE) {
        Some(scaled) => {
            scaled / sample.input + u128::from(scaled % sample.input >= sample.input.div_ceil(2))
        }
        None => ((sample.read as f64 / sample.input as f64) * FULL_RATE as f64).round() as u128,
    })
}

pub(super) fn rate_text(value: u128) -> String {
    format!("{:.1}%", 100.0 * value as f64 / FULL_RATE as f64)
}

pub(super) fn cache_hit_rate(sample: CacheSample) -> Option<String> {
    rate_value(sample).map(rate_text)
}

pub(super) fn sample_count(n: u128) -> String {
    match u64::try_from(n) {
        Ok(count) => token_count(Some(count)),
        Err(_) => format!("{:.1}万亿", n as f64 / 1e12),
    }
}

pub(super) fn hour_label(hour: u32) -> String {
    format!("{hour:02}:00 – {:02}:00", hour + 1)
}

pub(super) fn token_parts(value: Option<u64>) -> (String, &'static str) {
    let Some(count) = value.filter(|&count| count >= 10_000) else {
        return (format_count(value), "");
    };
    for (unit, factor) in [
        ("万", 10_000),
        ("亿", 100_000_000),
        ("万亿", 1_000_000_000_000),
    ] {
        let tenths = (u128::from(count) * 10 + factor / 2) / factor;
        if tenths < 100_000 || unit == "万亿" {
            return (format!("{}.{}", tenths / 10, tenths % 10), unit);
        }
    }
    unreachable!("the largest Token unit has no upper bound")
}

/// Presentation scale for the main chart. All grid lines use one unit.
/// The actual values still drive peak detection, drill-down and tooltips.
pub(super) struct TrendAxis {
    pub ceiling: u128,
    pub unit: String,
    pub labels: Vec<String>,
}

impl TrendAxis {
    pub fn new(metric: Metric, peak: u128) -> Self {
        if metric == Metric::Cache {
            return Self {
                ceiling: FULL_RATE,
                unit: String::new(),
                labels: ["100%", "75%", "50%", "25%", "0%"]
                    .map(String::from)
                    .to_vec(),
            };
        }
        if peak == 0 {
            return Self {
                ceiling: 1,
                unit: metric.unit().into(),
                labels: vec![String::new(), "0".into()],
            };
        }

        // Round the step up to a short number, with at most four intervals.
        let target = peak.div_ceil(4);
        let power = 10u128.pow(target.ilog10());
        let step = [1, 2, 4, 5, 8, 10]
            .into_iter()
            .map(|n| n * power)
            .find(|&x| x >= target)
            .unwrap_or(target);
        let count = peak.div_ceil(step);
        let ceiling = step.saturating_mul(count);
        let base = if metric == Metric::Cost {
            UNITS_PER_USD
        } else {
            1
        };
        let (unit, divisor) = [
            ("万亿", 1_000_000_000_000),
            ("亿", 100_000_000),
            ("万", 10_000),
        ]
        .into_iter()
        .find(|&(_, n)| ceiling / base >= n)
        .unwrap_or(("", 1));
        let label = if unit.is_empty() {
            metric.unit().to_owned()
        } else if metric == Metric::Records {
            format!("{unit}条")
        } else {
            format!("{unit} {}", metric.unit())
        };
        let range = ceiling as f64 / (base * divisor) as f64;
        let labels = (0..=count)
            .rev()
            .map(|i| {
                if i == 0 {
                    return "0".to_owned();
                }
                let value = range * i as f64 / count as f64;
                if range / (count as f64) < 0.0001 || range >= 1_000_000.0 {
                    format!("{value:.1e}")
                } else {
                    format!("{value:.4}")
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .to_owned()
                }
            })
            .collect();
        Self {
            ceiling,
            unit: label,
            labels,
        }
    }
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
            Self::Records => "条",
            Self::Cost => "USD",
            Self::Cache => "%",
        }
    }

    pub(super) fn value(self, totals: &Totals) -> Option<u128> {
        match self {
            Self::Tokens => totals.total.map(u128::from),
            Self::Records => Some(totals.records.into()),
            Self::Cost => totals.estimated_usd,
            Self::Cache => rate_value(totals.cache_sample),
        }
    }

    pub(super) fn detail(self, totals: &Totals) -> String {
        self.detail_value(self.value(totals))
    }

    pub(super) fn detail_value(self, value: Option<u128>) -> String {
        match self {
            Self::Tokens => format!("{} Token", token_count(value.map(|v| v as u64))),
            Self::Records => format!("{} 条记录", format_count(value.map(|v| v as u64))),
            Self::Cost => usd(value),
            Self::Cache => value.map_or_else(|| "无有效样本".into(), rate_text),
        }
    }

    pub(super) fn tick(self, value: u128) -> String {
        match self {
            Self::Tokens | Self::Records => token_count(Some(value as u64)),
            Self::Cost => compact_usd(Some(value)),
            Self::Cache => {
                if value.is_multiple_of(FULL_RATE / 100) {
                    format!("{}%", value / (FULL_RATE / 100))
                } else {
                    rate_text(value)
                }
            }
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
    pub(super) fn date_label(self) -> String {
        let start = self.start.format("%Y-%m-%d");
        if self.start == self.end {
            start.to_string()
        } else {
            format!("{start} 至 {}", self.end.format("%Y-%m-%d"))
        }
    }

    pub(super) fn value_label(self, metric: Metric) -> String {
        if metric == Metric::Cost && self.value.is_none() {
            "未计价".to_owned()
        } else {
            metric.detail_value(self.value)
        }
    }

    pub(super) fn tooltip(self, metric: Metric) -> (String, String) {
        (self.date_label(), self.value_label(metric))
    }
}

pub(super) fn empty_trend(series: &[Period], metric: Metric) -> Option<&'static str> {
    if series.is_empty() {
        Some("这个范围内暂无用量")
    } else if metric == Metric::Cache
        && !series
            .iter()
            .any(|point| metric.value(&point.totals).is_some())
    {
        Some("这个范围内暂无有效缓存样本")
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

pub(super) fn model_name(name: &str) -> &str {
    if name.is_empty() {
        "未知模型"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::{FULL_RATE, Metric, TrendAxis, UNITS_PER_USD, token_count};

    #[test]
    fn chart_units_are_uniform_and_always_cover_the_original_peak() {
        let axis = TrendAxis::new(Metric::Tokens, 104_640_000);
        assert_eq!(axis.unit, "亿 Token");
        assert_eq!(axis.ceiling, 120_000_000);
        assert_eq!(axis.labels, ["1.2", "0.8", "0.4", "0"]);
        assert_eq!(TrendAxis::new(Metric::Cache, 0).ceiling, FULL_RATE);
        for (metric, peak) in [
            (Metric::Cost, 1),
            (Metric::Cost, UNITS_PER_USD / 100),
            (Metric::Tokens, 1),
            (Metric::Records, 7),
            (Metric::Tokens, 99_999_999),
            (Metric::Tokens, u64::MAX as u128),
            (Metric::Cost, u128::MAX),
        ] {
            let axis = TrendAxis::new(metric, peak);
            assert!(axis.ceiling >= peak);
            assert!((2..=5).contains(&axis.labels.len()));
            assert_eq!(axis.labels.last().unwrap(), "0");
            assert!(axis.labels.windows(2).all(|v| v[0] != v[1]));
        }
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
