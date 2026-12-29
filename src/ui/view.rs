use chrono::{Datelike, NaiveDate};
use litetoken::i18n::t;

use crate::domain::{CacheSample, GroupBy, Period, Totals};
use crate::pricing::{UNITS_PER_USD, usd};

use super::slint_main::UsageSummary;
use super::{DateBounds, Metric};

// Keep spacing and separators out of translations for independent labels and
// already formatted values. Sentences with language-specific order stay in t.
pub(super) fn label_value(label: &str, value: impl std::fmt::Display) -> String {
    format!("{label} {value}")
}

pub(super) fn join_parts(first: &str, second: &str) -> String {
    match (first, second) {
        ("", part) | (part, "") => part.to_owned(),
        _ => format!("{first} · {second}"),
    }
}

pub(super) fn filter_caption(source: Option<&str>, model: Option<&str>) -> String {
    join_parts(
        source.map_or("", crate::domain::app_label),
        model.map_or("", model_name),
    )
}

pub(super) fn session_title(
    key: &str,
    alias: Option<&str>,
    upstream: Option<&str>,
) -> (String, String) {
    let short = key.chars().take(8).collect::<String>();
    match alias.or(upstream) {
        Some(name) => (name.to_owned(), short),
        None => (join_parts(t::session(), &short), String::new()),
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
    let Some(count) = value else {
        return format_count(value);
    };
    let Some(&(divisor, unit)) = scale(u128::from(count)) else {
        return format_count(value);
    };
    let hundredths = (u128::from(count) * 100 + divisor / 2) / divisor;
    format!("{}.{:02}{unit}", hundredths / 100, hundredths % 100)
}

fn cost_per_record(amount: u128, records: u64) -> String {
    // Keep sub-cent averages distinct from both free and unpriced records.
    let step = u128::from(records) * (UNITS_PER_USD / 1_000);
    if amount == 0 {
        return usd(Some(0));
    }
    if amount < step {
        return "<$0.001".into();
    }
    let mills = amount / step + u128::from(amount % step >= step / 2);
    format!("${}.{:03}", mills / 1_000, mills % 1_000)
}

pub(super) fn usage_summary(totals: Option<&Totals>) -> UsageSummary {
    let (number, unit) = token_parts(totals.and_then(|total| total.total));
    let populated = totals.filter(|t| t.records != 0);
    UsageSummary {
        total: number.into(),
        total_unit: unit.into(),
        records: format_count(totals.map(|total| total.records)).into(),
        spent: usd(totals.and_then(|total| total.estimated_usd)).into(),
        average_cost: populated
            .filter(|t| t.unestimated_records == 0)
            .and_then(|t| {
                t.estimated_usd
                    .map(|amount| cost_per_record(amount, t.records))
            })
            .unwrap_or_else(|| "—".into())
            .into(),
        average_tokens: populated
            .filter(|t| !t.incomplete)
            .and_then(|t| t.total.map(|count| token_ratio_parts(count, t.records)))
            .map_or_else(|| "—".into(), |(number, unit)| (number + unit).into()),
        unestimated: totals
            .filter(|t| t.unestimated_records != 0)
            .map_or_else(Default::default, |t| {
                format_count(Some(t.unestimated_records)).into()
            }),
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
        Err(_) => {
            let &(factor, unit) = t::compact_units().last().unwrap();
            format!("{:.1}{unit}", n as f64 / factor as f64)
        }
    }
}

pub(super) fn hour_label(hour: u32) -> String {
    format!("{hour:02}:00 – {:02}:00", hour + 1)
}

fn scale(value: u128) -> Option<&'static (u128, &'static str)> {
    t::compact_units()
        .iter()
        .rev()
        .find(|(factor, _)| value >= *factor)
}

pub(super) fn token_parts(value: Option<u64>) -> (String, &'static str) {
    value.map_or_else(
        || (format_count(None), ""),
        |count| token_ratio_parts(count, 1),
    )
}

// Scale the exact ratio before rounding, including at unit boundaries.
fn token_ratio_parts(count: u64, records: u64) -> (String, &'static str) {
    let units = t::compact_units();
    let count = u128::from(count);
    let records = u128::from(records);
    if count != 0 && count < records {
        return ("<1".into(), "");
    }
    if count < units[0].0 * records {
        return (
            format_count(Some(((count + records / 2) / records) as u64)),
            "",
        );
    }
    for (index, &(factor, unit)) in units.iter().enumerate() {
        let step = factor * records;
        let tenths = (count * 10 + step / 2) / step;
        // Carry 1000.0K into 1.0M (or the corresponding Chinese scale).
        if units
            .get(index + 1)
            .is_none_or(|&(next, _)| tenths * factor < next * 10)
        {
            return (format!("{}.{}", tenths / 10, tenths % 10), unit);
        }
    }
    unreachable!("the largest Token unit has no upper bound")
}

pub(super) fn record_count(value: Option<u64>) -> String {
    t::record_count(&format_count(value))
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
        let &(divisor, unit) = scale(ceiling / base).unwrap_or(&(1, ""));
        let label = if unit.is_empty() {
            metric.unit().to_owned()
        } else if metric == Metric::Records {
            t::record_axis(unit)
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
    if let Some(value) = value
        && let Some(&(factor, unit)) = scale(value / UNITS_PER_USD)
    {
        return format!(
            "${:.1}{unit}",
            value as f64 / (UNITS_PER_USD * factor) as f64
        );
    }
    usd(value)
}

impl Metric {
    pub(super) fn unit(self) -> &'static str {
        match self {
            Self::Tokens => t::tokens(),
            Self::Records => t::record_unit(),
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
            Self::Tokens => format!("{} {}", token_count(value.map(|v| v as u64)), t::tokens()),
            Self::Records => record_count(value.map(|v| v as u64)),
            Self::Cost => usd(value),
            Self::Cache => value.map_or_else(|| t::no_valid_samples().into(), rate_text),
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

/// Calendar slots are Monday-based in both the picker and the overview.
pub(super) fn month_cells(first: NaiveDate) -> impl Iterator<Item = (NaiveDate, i32, i32)> {
    debug_assert_eq!(first.day(), 1);
    let offset = first.weekday().num_days_from_monday();
    std::iter::successors(Some(first), NaiveDate::succ_opt)
        .take_while(move |date| date.month() == first.month())
        .map(move |date| {
            let slot = (offset + date.day0()) as i32;
            (date, slot / 7, slot % 7)
        })
}

pub(super) fn date_text(bounds: DateBounds) -> String {
    match bounds {
        (Some(start), Some(end)) if start == end => start.format("%Y-%m-%d").to_string(),
        (Some(start), Some(end)) => format!(
            "{}  —  {}",
            start.format("%Y-%m-%d"),
            end.format("%Y-%m-%d")
        ),
        _ => t::all().to_owned(),
    }
}

#[derive(Clone, Copy)]
pub(super) struct TrendBar {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub value: Option<u128>,
    pub sample_input: u128,
}

pub(super) struct Trend {
    pub bars: Vec<Option<TrendBar>>,
    pub peak: u128,
    pub peak_index: i32,
}

pub(super) fn trend(
    series: &[Period],
    hours: Option<&[Totals]>,
    dates: DateBounds,
    group: GroupBy,
    limit: usize,
    metric: Metric,
) -> Trend {
    let bar = |start, end, totals: &Totals| TrendBar {
        start,
        end,
        value: metric.value(totals),
        sample_input: totals.cache_sample.input,
    };
    let bars: Vec<_> = if let Some(hours) = hours {
        let day = dates.0.unwrap_or_else(|| series[0].date);
        hours
            .iter()
            .map(|hour| (hour.records != 0).then(|| bar(day, day, hour)))
            .collect()
    } else {
        litetoken::reporting::period_buckets(series, group, dates, limit)
            .into_iter()
            .map(|slot| slot.map(|bucket| bar(bucket.start, bucket.end, &bucket.totals)))
            .collect()
    };
    // The latest measured value wins a tie, including a measured zero.
    let best = bars
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| Some((slot.as_ref()?.value?, index)))
        .max();
    Trend {
        bars,
        peak: best.map_or(0, |(value, _)| value),
        peak_index: best.map_or(-1, |(_, index)| index as i32),
    }
}

impl TrendBar {
    pub(super) fn date_label(self) -> String {
        let start = self.start.format("%Y-%m-%d");
        if self.start == self.end {
            start.to_string()
        } else {
            t::date_range(start, self.end.format("%Y-%m-%d"))
        }
    }

    pub(super) fn value_label(self, metric: Metric) -> String {
        metric.detail_value(self.value)
    }

    pub(super) fn tooltip(self, metric: Metric) -> (String, String) {
        (self.date_label(), self.value_label(metric))
    }
}

pub(super) fn empty_trend(series: &[Period], metric: Metric) -> Option<&'static str> {
    if series.is_empty() {
        Some(t::empty_range())
    } else if metric == Metric::Cache
        && !series
            .iter()
            .any(|point| metric.value(&point.totals).is_some())
    {
        Some(t::no_valid_samples())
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
        t::unknown_model()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::{FULL_RATE, Metric, Totals, TrendAxis, UNITS_PER_USD, token_count, usage_summary};

    #[test]
    fn per_record_averages_use_unrounded_totals_and_all_records() {
        let mut totals = Totals {
            records: 9_932,
            total: Some(2_570_000_000),
            estimated_usd: Some(126_049 * UNITS_PER_USD / 100),
            ..Default::default()
        };
        totals.cache_sample.records = 1;
        let summary = usage_summary(Some(&totals));
        assert_eq!(summary.average_cost, "$0.127");
        assert_eq!(summary.average_tokens, "25.9万");

        // 28,999 / 2 is just below the 1.45万 rounding boundary.
        totals.records = 2;
        totals.total = Some(28_999);
        totals.estimated_usd = Some(UNITS_PER_USD / 200);
        let summary = usage_summary(Some(&totals));
        assert_eq!(summary.average_cost, "$0.003");
        assert_eq!(summary.average_tokens, "1.4万");
        totals.incomplete = true;
        totals.estimated_usd = Some(1);
        let partial = usage_summary(Some(&totals));
        assert_eq!(partial.average_cost, "<$0.001");
        assert_eq!(partial.average_tokens, "—");
        totals.incomplete = false;
        totals.unestimated_records = 1;
        let partial = usage_summary(Some(&totals));
        assert_eq!(partial.average_cost, "—");
        assert_eq!(partial.average_tokens, "1.4万");
    }

    #[test]
    fn averages_distinguish_missing_values_from_zero() {
        let mut totals = Totals {
            total: Some(0),
            estimated_usd: Some(0),
            ..Default::default()
        };
        for summary in [usage_summary(None), usage_summary(Some(&totals))] {
            assert_eq!(summary.average_cost, "—");
            assert_eq!(summary.average_tokens, "—");
        }
        totals.records = 1;
        let zero = usage_summary(Some(&totals));
        assert_eq!(zero.average_cost, "$0.00");
        assert_eq!(zero.average_tokens, "0");
    }

    #[test]
    fn labels_and_compact_session_ids_use_the_active_language() {
        use litetoken::i18n::{Language, t};
        for (language, session, samples) in [
            (
                Language::SimplifiedChinese,
                "会话 · 12345678",
                "缓存样本 1,024",
            ),
            (
                Language::English,
                "Session · 12345678",
                "Cache samples 1,024",
            ),
        ] {
            language.activate();
            assert_eq!(super::session_title("123456789", None, None).0, session);
            assert_eq!(
                super::label_value(t::cache_samples(), super::format_count(Some(1024))),
                samples
            );
            assert_eq!(super::join_parts("", t::updating()), t::updating());
            assert_eq!(super::join_parts(t::last_check(), ""), t::last_check());
        }
        Language::SimplifiedChinese.activate();
    }

    #[test]
    fn record_counts_follow_language_and_number() {
        use litetoken::i18n::Language;

        for (n, label) in [(0, "0"), (1, "1"), (2, "2"), (1_001, "1,001")] {
            Language::SimplifiedChinese.activate();
            assert_eq!(super::record_count(Some(n)), format!("{label} 条"));
            Language::English.activate();
            let plural = if n == 1 { "" } else { "s" };
            assert_eq!(
                super::record_count(Some(n)),
                format!("{label} record{plural}")
            );
        }
        assert_eq!(super::record_count(None), "— records");
        Language::SimplifiedChinese.activate();
    }

    #[test]
    fn english_scales_change_labels_but_keep_chart_values() {
        use litetoken::i18n::Language;
        Language::English.activate();
        for (count, label) in [
            (999, "999"),
            (1_000, "1.0K"),
            (999_949, "999.9K"),
            (999_950, "1.0M"),
            (1_120_156_766, "1.1B"),
            (999_950_000_000, "1.0T"),
        ] {
            assert_eq!(token_count(Some(count)), label);
        }
        assert_eq!(super::analysis_tokens(Some(1_234_500)), "1.23M");
        assert_eq!(Metric::Records.detail_value(Some(1)), "1 record");
        assert_eq!(Metric::Records.detail_value(Some(2)), "2 records");
        let axis = TrendAxis::new(Metric::Tokens, 104_640_000);
        assert_eq!(axis.unit, "M Tokens");
        assert_eq!(axis.ceiling, 120_000_000);
        assert_eq!(axis.labels, ["120", "80", "40", "0"]);
        Language::SimplifiedChinese.activate();
        assert_eq!(token_count(Some(10_000)), "1.0万");
    }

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
