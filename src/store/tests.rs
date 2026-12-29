mod reports;
mod usage_pages;
mod writes;

use chrono::{FixedOffset, Utc};

use super::read::coverage_in_timezone;
use super::*;
use crate::domain::{
    GroupBy, Period, Source, SourceCoverage, Tokens, Totals, UsageOptions, UsagePosition, UsageSort,
};
use crate::pricing::CODEX_AUTO_REVIEW_MODEL;
use crate::reporting::{merge_totals, period_buckets};
use chrono::NaiveDate;
use std::collections::BTreeSet;

fn date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

fn time(date: NaiveDate, hour: u32, minute: u32, second: u32) -> i64 {
    date.and_hms_opt(hour, minute, second)
        .unwrap()
        .and_utc()
        .timestamp()
}

fn event(source: Source, key: &str, timestamp: i64, model: Option<&str>, count: u64) -> UsageEvent {
    UsageEvent {
        source,
        key: key.to_owned(),
        timestamp,
        model: model.map(str::to_owned),
        tokens: Tokens {
            input: Some(count),
            output: Some(0),
            total: Some(count),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: None,
    }
}
