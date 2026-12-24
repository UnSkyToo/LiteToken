//! Pure projections shared by the desktop, tray and store queries.
#[cfg(test)]
mod tests;

use crate::domain::{
    Breakdown, CacheSample, DateBucket, FeeDetails, FeeGap, GroupBy, Period, Report, Tokens,
    Totals, UnpricedCounts,
};
use crate::pricing::PriceError;
use chrono::NaiveDate;
use std::collections::BTreeMap;

pub(crate) fn event_totals(
    tokens: Tokens,
    reported_read: bool,
    price: Result<u128, PriceError>,
    recorded: bool,
) -> Totals {
    let mut unpriced = UnpricedCounts::default();
    match price {
        Err(PriceError::UnknownModel) => unpriced.unknown_model = 1,
        Err(PriceError::MissingCounts) => unpriced.missing_counts = 1,
        Err(PriceError::InvalidCounts) => unpriced.invalid_counts = 1,
        Err(PriceError::MissingRate) => unpriced.missing_rate = 1,
        Ok(_) => {}
    }
    let fresh_input = tokens.input.and_then(|input| {
        if input == 0 && tokens.cache_read.is_none() && tokens.cache_write.is_none() {
            return Some(0);
        }
        input
            .checked_sub(tokens.cache_read?)?
            .checked_sub(tokens.cache_write.unwrap_or(0))
    });
    let cache_sample = match (tokens.input, tokens.cache_read) {
        (Some(input), Some(read))
            if reported_read
                && input > 0
                && read <= input
                && tokens.cache_write.unwrap_or(0) <= input - read =>
        {
            CacheSample {
                input: input.into(),
                read: read.into(),
                records: 1,
            }
        }
        _ => CacheSample::default(),
    };
    Totals {
        cache_sample,
        input: tokens.input,
        fresh_input,
        output: tokens.output,
        total: tokens.total,
        // Pricing and fresh input can use an adapter's effective zero.
        // Only an observed count belongs in the displayed aggregate.
        cache_read: tokens.cache_read.filter(|_| reported_read),
        cache_write: tokens.cache_write,
        estimated_usd: price.ok(),
        priced_records: u64::from(price.is_ok()),
        recorded_cost_records: u64::from(recorded),
        unpriced,
        records: 1,
        incomplete: tokens.input.is_none() || tokens.output.is_none() || tokens.total.is_none(),
    }
}

#[derive(Default)]
pub(crate) struct ReportBuilder {
    totals: Totals,
    daily: BTreeMap<NaiveDate, Totals>,
    models: BTreeMap<String, Totals>,
    sources: BTreeMap<String, Totals>,
    fees: FeeDetails,
    fee_gaps: BTreeMap<(String, String), UnpricedCounts>,
}

impl ReportBuilder {
    pub(crate) fn new(review_luna: bool) -> Self {
        Self {
            fees: FeeDetails {
                review_luna,
                ..FeeDetails::default()
            },
            ..Self::default()
        }
    }

    fn note_review_date(&mut self, date: NaiveDate) {
        self.fees.review_dates =
            Some(self.fees.review_dates.map_or((date, date), |(start, end)| {
                (start.min(date), end.max(date))
            }));
    }

    pub(crate) fn add(
        &mut self,
        date: NaiveDate,
        app: &str,
        model: &str,
        usage: &Totals,
        is_review: bool,
    ) {
        if is_review {
            self.note_review_date(date);
        }
        merge_totals(&mut self.totals, usage);
        merge_totals(self.daily.entry(date).or_default(), usage);
        add_breakdown(&mut self.models, model, usage);
        add_breakdown(&mut self.sources, app, usage);
        if usage.unpriced.count() != 0 {
            self.fee_gaps
                .entry((app.to_owned(), model.to_owned()))
                .or_default()
                .merge(&usage.unpriced);
        }
        if let Some(amount) = usage.estimated_usd {
            let subtotal = if is_review {
                self.fees.review_priced_records = self
                    .fees
                    .review_priced_records
                    .saturating_add(usage.priced_records);
                &mut self.fees.review_usd
            } else if usage.recorded_cost_records != 0 {
                &mut self.fees.recorded_usd
            } else {
                &mut self.fees.reference_usd
            };
            *subtotal = Some(subtotal.unwrap_or(0).saturating_add(amount));
        }
    }

    pub(crate) fn finish(
        mut self,
        group: GroupBy,
        model_names: Vec<String>,
        source_names: Vec<String>,
    ) -> Report {
        let daily = periods(self.daily);
        let series = if group == GroupBy::Day {
            daily.clone()
        } else {
            let mut grouped = BTreeMap::new();
            for day in &daily {
                merge_totals(
                    grouped.entry(group.period_start(day.date)).or_default(),
                    &day.totals,
                );
            }
            periods(grouped)
        };
        self.fees.gaps = self
            .fee_gaps
            .into_iter()
            .map(|((source, model), reasons)| FeeGap {
                source,
                model,
                reasons,
            })
            .collect();
        self.fees
            .gaps
            .sort_by_key(|gap| std::cmp::Reverse(gap.reasons.count()));
        Report {
            comparison: None,
            hourly: Vec::new(),
            totals: self.totals,
            series,
            daily,
            models: breakdowns(self.models),
            sources: breakdowns(self.sources),
            model_names,
            source_names,
            fees: self.fees,
        }
    }
}

impl Report {
    /// Sum the displayed snapshot within a detail drill-down. A report's
    /// daily buckets keep the original totals even when chart bars are grouped.
    pub fn detail_totals(
        &self,
        period: Option<(NaiveDate, NaiveDate)>,
        hour: Option<u32>,
    ) -> Option<Totals> {
        if let Some(h) = hour {
            // Clock buckets are populated only for single-day reports.
            return self.hourly.get(h as usize).cloned();
        }
        let Some((start, end)) = period else {
            return Some(self.totals.clone());
        };
        let mut total = Totals::default();
        let from = self.daily.partition_point(|row| row.date < start);
        for row in self.daily[from..].iter().take_while(|row| row.date <= end) {
            merge_totals(&mut total, &row.totals);
        }
        Some(total)
    }
}

pub(crate) fn merge_totals(total: &mut Totals, item: &Totals) {
    total.cache_sample.input = total
        .cache_sample
        .input
        .saturating_add(item.cache_sample.input);
    total.cache_sample.read = total
        .cache_sample
        .read
        .saturating_add(item.cache_sample.read);
    total.cache_sample.records = total
        .cache_sample
        .records
        .saturating_add(item.cache_sample.records);
    total.records = total.records.saturating_add(item.records);
    total.priced_records = total.priced_records.saturating_add(item.priced_records);
    total.recorded_cost_records = total
        .recorded_cost_records
        .saturating_add(item.recorded_cost_records);
    total.unpriced.merge(&item.unpriced);
    total.incomplete |= item.incomplete;
    if let Some(cost) = item.estimated_usd {
        let sum = total.estimated_usd.unwrap_or(0).checked_add(cost);
        total.estimated_usd = Some(sum.unwrap_or(u128::MAX));
        total.incomplete |= sum.is_none();
    }
    total.incomplete |= add_count(&mut total.input, item.input);
    total.incomplete |= add_count(&mut total.fresh_input, item.fresh_input);
    total.incomplete |= add_count(&mut total.output, item.output);
    total.incomplete |= add_count(&mut total.total, item.total);
    total.incomplete |= add_count(&mut total.cache_read, item.cache_read);
    total.incomplete |= add_count(&mut total.cache_write, item.cache_write);
}

fn add_count(sum: &mut Option<u64>, count: Option<u64>) -> bool {
    let Some(count) = count else {
        return false;
    };
    let added = sum.unwrap_or(0).checked_add(count);
    *sum = Some(added.unwrap_or(u64::MAX));
    added.is_none()
}

/// Group daily totals into consecutive date ranges, including slots without usage.
pub fn daily_buckets(daily: &[Period], max_buckets: usize) -> Vec<Option<DateBucket>> {
    period_buckets(daily, GroupBy::Day, (None, None), max_buckets)
}

/// Combine a filtered series into consecutive slots of whole groups.
/// The plotted dates are clipped to the bounds used to query the series.
pub fn period_buckets(
    series: &[Period],
    group: GroupBy,
    (lower, upper): (Option<NaiveDate>, Option<NaiveDate>),
    max_buckets: usize,
) -> Vec<Option<DateBucket>> {
    let Some(start) = lower.or_else(|| series.iter().map(|period| period.date).min()) else {
        return Vec::new();
    };
    let end = upper
        .or_else(|| series.iter().map(|period| period.date).max())
        .unwrap_or(start);
    let first = group.index(start);
    let span = group.index(end) - first + 1;
    if series.is_empty() || span <= 0 || lower.zip(upper).is_some_and(|(start, end)| start > end) {
        return Vec::new();
    }

    let count = span.min(i64::try_from(max_buckets).unwrap_or(i64::MAX).max(1));
    let mut buckets = vec![None; count as usize];
    for period in series {
        let offset = group.index(period.date) - first;
        if !(0..span).contains(&offset) {
            continue;
        }
        let index = offset * count / span;
        let bucket = buckets[index as usize].get_or_insert_with(|| {
            // Invert the slot assignment to recover its full inclusive date range.
            let group_start = first + (index * span + count - 1) / count;
            let next_group = first + ((index + 1) * span + count - 1) / count;
            let start = group.start_at(group_start).unwrap_or(NaiveDate::MIN);
            let end = group
                .start_at(next_group)
                .and_then(|date| date.pred_opt())
                .unwrap_or(NaiveDate::MAX);
            DateBucket {
                start: lower.map_or(start, |bound| start.max(bound)),
                end: upper.map_or(end, |bound| end.min(bound)),
                totals: Totals::default(),
            }
        });
        merge_totals(&mut bucket.totals, &period.totals);
    }
    buckets
}

fn periods(entries: BTreeMap<NaiveDate, Totals>) -> Vec<Period> {
    entries
        .into_iter()
        .map(|(date, totals)| Period { date, totals })
        .collect()
}

fn add_breakdown(entries: &mut BTreeMap<String, Totals>, key: &str, usage: &Totals) {
    // Reports usually contain many rows for a small set of sources and models.
    if let Some(total) = entries.get_mut(key) {
        merge_totals(total, usage);
    } else {
        entries.insert(key.to_owned(), usage.clone());
    }
}

fn breakdowns(entries: BTreeMap<impl Into<String>, Totals>) -> Vec<Breakdown> {
    let mut breakdowns: Vec<_> = entries
        .into_iter()
        .map(|(name, totals)| Breakdown {
            name: name.into(),
            totals,
        })
        .collect();
    breakdowns.sort_by(|left, right| {
        right
            .totals
            .total
            .cmp(&left.totals.total)
            .then_with(|| left.name.cmp(&right.name))
    });
    breakdowns
}
