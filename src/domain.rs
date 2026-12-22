use chrono::{Datelike, NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};

mod price;
pub use price::{PriceBasis, PriceError, Rates, UsagePrice};

/// Stable, source-scoped identifiers. No raw directory is retained. This
/// is pseudonymization, not encryption of a predictable directory name.
pub(crate) fn fingerprint(source: Source, kind: &str, value: &str) -> String {
    fingerprint_parts(source, kind, value.len() as u64, |hash| {
        hash.write(value.as_bytes())
    })
}

pub(crate) fn fingerprint_parts(
    source: Source,
    kind: &str,
    length: u64,
    write: impl FnOnce(&mut dyn std::hash::Hasher),
) -> String {
    use siphasher::sip128::{Hasher128, SipHasher24};
    use std::hash::Hasher;
    let mut hash = SipHasher24::new();
    for part in ["LiteToken-v1", source.id(), kind] {
        hash.write(&(part.len() as u64).to_le_bytes());
        hash.write(part.as_bytes());
    }
    hash.write(&length.to_le_bytes());
    write(&mut hash);
    format!("{:032x}", hash.finish128().as_u128())
}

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

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Tokens {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub total: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cache_write_extended: Option<u64>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct UsageEvent {
    pub source: Source,
    pub key: String,
    pub timestamp: i64,
    pub model: Option<String>,
    pub tokens: Tokens,
    pub recorded_cost: Option<u128>,
    pub revision: Option<i64>,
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

/// Opaque identity of the committed usage and pricing policy used for a read.
/// Distinct from UI request IDs, which only order work for a particular view.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct ReportVersion {
    pub(crate) zone: u64,
    pub(crate) database: i64,
    pub(crate) generation: i64,
    pub(crate) review_luna: bool,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UsageCursor {
    pub value: Option<u128>,
    pub timestamp: i64,
    pub source: String,
    pub event_key: String,
    pub version: ReportVersion,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum UsagePosition {
    #[default]
    First,
    /// First page of an already displayed overview.
    FirstAt(ReportVersion),
    Next(UsageCursor),
    Previous(UsageCursor),
}

#[derive(Debug)]
pub struct UsageSession {
    pub fingerprint: String,
    /// Visible page only. Never used for cursor comparisons or exports.
    pub title: Option<String>,
}

#[derive(Debug)]
pub struct UsageDetail {
    pub cursor: UsageCursor,
    pub session: Option<UsageSession>,
    pub model: String,
    pub totals: Totals,
    pub tokens: Tokens,
    pub price: UsagePrice,
}

#[derive(Debug, Default)]
pub struct UsagePage {
    /// The requested snapshot is no longer available. No rows were read.
    pub stale: bool,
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

/// Sums over the same records. Missing cache information is not a cache miss.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheSample {
    pub input: u128,
    pub read: u128,
    pub records: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, Eq, PartialEq)]
pub struct Totals {
    pub cache_sample: CacheSample,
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

#[derive(Serialize, Deserialize, Clone, Debug, Default, Eq, PartialEq)]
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
    /// Local clock hours 0..23 for a single-day tray query. Empty when a
    /// saved daily total cannot be placed in an hour.
    pub hourly: Vec<Totals>,
    pub series: Vec<Period>,
    pub daily: Vec<Period>,
    pub models: Vec<Breakdown>,
    pub sources: Vec<Breakdown>,
    pub model_names: Vec<String>,
    pub source_names: Vec<String>,
    pub fees: FeeDetails,
    pub comparison: Option<Box<PeriodComparison>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PeriodComparison {
    pub current: ComparisonPeriod,
    pub previous: ComparisonPeriod,
    pub status: ComparisonStatus,
}

/// Local wall times, including the start and excluding the end. Bounds are
/// unavailable for NotApplicable and AmbiguousTime.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ComparisonPeriod {
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub totals: Totals,
    pub models: Vec<Breakdown>,
    pub sources: Vec<Breakdown>,
}

/// Coverage of both time windows. Token and pricing completeness are separate
/// checks on each period's totals, even when the windows are Ready.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ComparisonStatus {
    Ready,
    #[default]
    NotApplicable,
    AmbiguousTime,
    DailyHistory,
    MissingDays,
    NoPrevious,
    NoCurrent,
}
