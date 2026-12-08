use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::pricing::UsagePrice;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum Source {
    Claude,
    Codex,
    OpenCode,
    Gemini,
    Antigravity,
}

impl Source {
    pub const ALL: [Self; 5] = [
        Self::Claude,
        Self::Codex,
        Self::OpenCode,
        Self::Gemini,
        Self::Antigravity,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Gemini => "gemini",
            Self::Antigravity => "agy",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::OpenCode => "OpenCode",
            Self::Gemini => "Gemini CLI",
            Self::Antigravity => "Antigravity",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct SourcePaths {
    pub claude: String,
    pub codex: String,
    pub opencode: String,
    pub gemini: String,
    pub antigravity: String,
}

impl SourcePaths {
    pub fn get(&self, source: Source) -> &str {
        match source {
            Source::Claude => &self.claude,
            Source::Codex => &self.codex,
            Source::OpenCode => &self.opencode,
            Source::Gemini => &self.gemini,
            Source::Antigravity => &self.antigravity,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Tokens {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub total: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cache_write_extended: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsageEvent {
    pub source: Source,
    pub key: String,
    pub timestamp: i64,
    pub model: Option<String>,
    pub tokens: Tokens,
    pub recorded_cost: Option<u128>,
    pub revision: Option<i64>,
}

pub(crate) struct IngestEvent {
    pub event: UsageEvent,
    pub claude_usage: Option<Tokens>,
    pub prior_event: Option<PriorEvent>,
    pub codex_response: Option<CodexResponse>,
}

pub(crate) enum IngestRecord {
    Usage(IngestEvent),
    Fork(CodexFork),
}

pub(crate) struct CodexFork {
    pub thread: String,
    pub parent: String,
    pub cutoff: u64,
}

pub(crate) struct CodexResponse {
    pub thread: String,
    pub ordinal: u64,
    pub id: Option<String>,
    pub explicit_thread: bool,
}

pub(crate) enum PriorEvent {
    Inherited(String),
    File(String),
    DeferredLegacy,
}

impl From<UsageEvent> for IngestEvent {
    fn from(event: UsageEvent) -> Self {
        Self {
            event,
            claude_usage: None,
            prior_event: None,
            codex_response: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Cursor {
    pub offset: u64,
    pub state: String,
    pub guard: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GroupBy {
    #[default]
    Day,
    Week,
    Month,
}

impl GroupBy {
    pub fn period_start(self, date: NaiveDate) -> NaiveDate {
        self.start_at(self.index(date)).unwrap_or(NaiveDate::MIN)
    }

    pub(crate) fn index(self, date: NaiveDate) -> i64 {
        let days = i64::from(date.num_days_from_ce());
        match self {
            Self::Day => days,
            Self::Week => (days - 1).div_euclid(7),
            Self::Month => i64::from(date.year()) * 12 + i64::from(date.month0()),
        }
    }

    pub(crate) fn start_at(self, index: i64) -> Option<NaiveDate> {
        let day = |days: i64| NaiveDate::from_num_days_from_ce_opt(i32::try_from(days).ok()?);
        match self {
            Self::Day => day(index),
            Self::Week => day(index * 7 + 1),
            Self::Month => NaiveDate::from_ymd_opt(
                i32::try_from(index.div_euclid(12)).ok()?,
                index.rem_euclid(12) as u32 + 1,
                1,
            ),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Query {
    pub start: Option<NaiveDate>,
    pub end: Option<NaiveDate>,
    pub source: Option<String>,
    pub model: Option<String>,
    pub group: GroupBy,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UsageSort {
    #[default]
    Time,
    Cost,
    Tokens,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UsageOptions {
    pub sort: UsageSort,
    pub unpriced_only: bool,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UsageCursor {
    pub value: Option<u128>,
    pub timestamp: i64,
    pub source: String,
    pub event_key: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum UsagePosition {
    #[default]
    First,
    Next(UsageCursor),
    Previous(UsageCursor),
}

#[derive(Debug)]
pub struct UsageDetail {
    pub cursor: UsageCursor,
    pub model: String,
    pub totals: Totals,
    pub tokens: Tokens,
    pub price: UsagePrice,
}

#[derive(Debug, Default)]
pub struct UsagePage {
    pub rows: Vec<UsageDetail>,
    pub has_previous: bool,
    pub has_next: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SourceCoverage {
    pub dates: Option<(NaiveDate, NaiveDate)>,
    pub in_range: bool,
}

pub type SourceCoverages = [SourceCoverage; Source::ALL.len()];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReviewExemption {
    start_day: i32,
    end_day: i32,
}

impl ReviewExemption {
    pub fn new(start: NaiveDate, end: NaiveDate) -> Option<Self> {
        (start <= end).then(|| Self {
            start_day: start.num_days_from_ce(),
            end_day: end.num_days_from_ce(),
        })
    }

    pub fn dates(self) -> Option<(NaiveDate, NaiveDate)> {
        let start = NaiveDate::from_num_days_from_ce_opt(self.start_day)?;
        let end = NaiveDate::from_num_days_from_ce_opt(self.end_day)?;
        (start <= end).then_some((start, end))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Totals {
    pub input: Option<u64>,
    pub fresh_input: Option<u64>,
    pub output: Option<u64>,
    pub total: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub estimated_usd: Option<u128>,
    pub priced_records: u64,
    pub recorded_cost_records: u64,
    pub unpriced: UnpricedCounts,
    pub historical_records: u64,
    pub records: u64,
    pub incomplete: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnpricedCounts {
    pub unknown_model: u64,
    pub missing_counts: u64,
    pub invalid_counts: u64,
    pub missing_rate: u64,
}

impl UnpricedCounts {
    pub fn count(&self) -> u64 {
        self.unknown_model
            .saturating_add(self.missing_counts)
            .saturating_add(self.invalid_counts)
            .saturating_add(self.missing_rate)
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.unknown_model = self.unknown_model.saturating_add(other.unknown_model);
        self.missing_counts = self.missing_counts.saturating_add(other.missing_counts);
        self.invalid_counts = self.invalid_counts.saturating_add(other.invalid_counts);
        self.missing_rate = self.missing_rate.saturating_add(other.missing_rate);
    }
}

pub fn app_label(app: &str) -> &str {
    match app {
        "claude" => "Claude Code",
        "codex" => "Codex CLI",
        "opencode" => "OpenCode",
        "gemini" => "Gemini CLI",
        "grokbuild" => "Grok Build",
        "openclaw" => "OpenClaw",
        "agy" => "Antigravity",
        "hermes" => "Hermes",
        "pi" => "Pi",
        "minimax" => "MiniMax Code",
        _ => app,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Period {
    pub date: NaiveDate,
    pub totals: Totals,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DateBucket {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub totals: Totals,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Breakdown {
    pub name: String,
    pub totals: Totals,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FeeDetails {
    pub recorded_usd: Option<u128>,
    pub reference_usd: Option<u128>,
    pub historical_usd: Option<u128>,
    pub review_usd: Option<u128>,
    pub review_priced_records: u64,
    pub review_luna: bool,
    pub review_dates: Option<(NaiveDate, NaiveDate)>,
    pub gaps: Vec<FeeGap>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeGap {
    pub source: String,
    pub model: String,
    pub reasons: UnpricedCounts,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub totals: Totals,
    pub series: Vec<Period>,
    pub daily: Vec<Period>,
    pub models: Vec<Breakdown>,
    pub sources: Vec<Breakdown>,
    pub model_names: Vec<String>,
    pub source_names: Vec<String>,
    pub fees: FeeDetails,
}
