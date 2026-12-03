use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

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

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Query {
    pub start: Option<NaiveDate>,
    pub end: Option<NaiveDate>,
    pub source: Option<String>,
    pub model: Option<String>,
    pub group: GroupBy,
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
pub struct Report {
    pub totals: Totals,
    pub series: Vec<Period>,
    pub daily: Vec<Period>,
    pub models: Vec<Breakdown>,
    pub sources: Vec<Breakdown>,
    pub model_names: Vec<String>,
    pub source_names: Vec<String>,
}
