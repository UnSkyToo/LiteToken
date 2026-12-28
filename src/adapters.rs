pub(crate) mod claude;
pub(crate) mod codex;

use claude::ClaudeFragment;
use codex::CodexState;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::{Evidence, IngestRecord, has_usage, scoped_key};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    Json,
    Record,
    Timestamp,
    Tokens,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Json => "invalid JSON",
            Self::Record => "invalid record shape",
            Self::Timestamp => "invalid or missing event timestamp",
            Self::Tokens => "invalid or overflowing token count",
        })
    }
}

impl std::error::Error for ParseError {}

#[derive(Default, Deserialize, Serialize)]
struct State {
    claude: Option<ClaudeFragment>,
    codex: CodexState,
    used_file_namespace: bool,
}

// Borrow the inner JSON and deserialize only the fields on the usage path.
// Tool outputs and assistant content can dwarf the metadata in a rollout line.
#[derive(Deserialize)]
struct LogLine<'a> {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    ordinal: Option<u64>,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    model: Option<String>,
    id: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct LogPayload<'a> {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    model: Option<String>,
    #[serde(borrow)]
    model_provider: Option<&'a RawValue>,
    id: Option<String>,
    thread_id: Option<String>,
    session_id: Option<String>,
    response_id: Option<String>,
    event_id: Option<String>,
    forked_from_id: Option<String>,
    forked_from_ordinal_exclusive: Option<u64>,
    #[serde(borrow)]
    info: Option<&'a RawValue>,
    #[serde(borrow)]
    usage: Option<&'a RawValue>,
    #[serde(borrow)]
    thread_token_usage: Option<&'a RawValue>,
    history_base: Option<HistoryBase>,
    #[serde(borrow)]
    thread_settings: Option<&'a RawValue>,
    #[serde(borrow)]
    rate_limits: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct HistoryBase {
    thread_id: Option<String>,
    end_ordinal_exclusive: Option<u64>,
}

#[derive(Deserialize)]
struct UsageCounters {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    total_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    cache_write_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    cache_creation: Option<CacheCreation>,
}

#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_1h_input_tokens: Option<i64>,
}

pub struct Parser {
    source: Source,
    namespace: String,
    file_prefix: String,
    previous_scope: Option<String>,
    state: State,
}

impl Parser {
    pub fn new(source: Source, file_namespace: &str, checkpoint: Option<&str>) -> Self {
        Self {
            source,
            namespace: file_namespace.to_owned(),
            file_prefix: format!("{}:{file_namespace}:", file_namespace.len()),
            previous_scope: None,
            state: checkpoint
                .and_then(|saved| serde_json::from_str(saved).ok())
                .unwrap_or_default(),
        }
    }

    pub(crate) fn with_previous_scope(mut self, scope: Option<&str>) -> Self {
        self.previous_scope = scope.map(str::to_owned);
        self
    }

    pub(crate) fn uses_file_namespace(&self) -> bool {
        self.state.used_file_namespace
    }

    pub fn checkpoint(&self) -> String {
        // The checkpoint contains identifiers, model context, and counters only.
        serde_json::to_string(&self.state).expect("serialize parser state")
    }

    pub(crate) fn verified_checkpoint(&self, verified: impl Serialize) -> String {
        #[derive(Serialize)]
        struct Checkpoint<'a, V> {
            #[serde(flatten)]
            parser: &'a State,
            verified: V,
        }
        serde_json::to_string(&Checkpoint {
            parser: &self.state,
            verified,
        })
        .expect("serialize verified parser state")
    }

    // A nonzero seek requires a complete checkpoint.
    pub(crate) fn valid_checkpoint(source: Source, json: &str) -> bool {
        #[derive(Deserialize)]
        struct Saved {
            codex: CodexState,
            claude: Option<ClaudeFragment>,
            #[serde(rename = "used_file_namespace")]
            _used: bool,
        }
        // Option<T> otherwise silently accepts a dropped field. A
        // deliberately null thread is valid for an anonymous rollout.
        let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
            return false;
        };
        let required = &[
            "thread",
            "model",
            "cumulative",
            "modern",
            "snapshot",
            "snapshots_by_source",
            "inherited_before",
            "inherited_thread",
            "needs_baseline",
        ];
        if root.get("claude").is_none()
            || !required
                .iter()
                .all(|field| root["codex"].get(field).is_some())
        {
            return false;
        }
        serde_json::from_str::<Saved>(json).is_ok_and(|state| match source {
            Source::Codex => state.claude.is_none() && state.codex.valid_checkpoint(),
            Source::Claude => state.codex.valid_checkpoint(),
            _ => false,
        })
    }

    pub fn parse_line(
        &mut self,
        offset: u64,
        line: &[u8],
    ) -> Result<Option<UsageEvent>, ParseError> {
        self.parse_ingest_line(offset, line)
            .map(|record| match record {
                Some(IngestRecord::Usage(record))
                    if !matches!(record.evidence, Evidence::Claude(raw) if !has_usage(raw)) => {
                    Some(record.event)
                }
                _ => None,
            })
    }

    pub(crate) fn parse_ingest_line(
        &mut self,
        offset: u64,
        line: &[u8],
    ) -> Result<Option<IngestRecord>, ParseError> {
        let line = if offset == 0 {
            line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line)
        } else {
            line
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        let line = std::str::from_utf8(line).map_err(|_| ParseError::Json)?;
        let row: LogLine = serde_json::from_str(line).map_err(json_error)?;
        let mut record = match self.source {
            Source::Claude if row.kind == "assistant" => {
                self.claude(offset, &row, line)?.map(IngestRecord::Usage)
            }
            Source::Codex => self.codex(offset, &row)?,
            _ => None,
        };
        if let Some(IngestRecord::Usage(record)) = &mut record
            && let Some((kind, scoped)) = record.event.key.split_once(':')
            && let Some(key) = scoped.strip_prefix(&self.file_prefix)
        {
            self.state.used_file_namespace = true;
            // When a verified archive later matches a plain file, move its offset keys.
            record.prior_event = self
                .previous_scope
                .as_ref()
                .map(|scope| scoped_key(kind, scope, key));
        }
        Ok(record)
    }
}

// Logs can be copied across platforms. Never resolve against the current
// process, consult the filesystem, or collapse aliases and worktrees.
fn directory(source: Source, object: &str) -> Option<String> {
    let path = directory_path(object)?;
    Some(crate::domain::fingerprint(source, "directory", &path))
}

/// Display candidates only. The caller must match a previously attributed
/// full directory key before exposing any path to the view.
pub(crate) fn logged_directory(source: Source, line: &[u8]) -> Option<String> {
    memchr::memmem::find(line, b"\"cwd\"")?;
    let line = std::str::from_utf8(line).ok()?;
    let record: LogLine = serde_json::from_str(line).ok()?;
    match (source, record.kind.as_str()) {
        (Source::Claude, "assistant") => directory_path(line),
        (Source::Codex, "turn_context" | "session_meta") => directory_path(record.payload?.get()),
        _ => None,
    }
}

pub(crate) fn directory_path(object: &str) -> Option<String> {
    // An optional, duplicate or malformed cwd must never invalidate usage.
    #[derive(Deserialize)]
    struct Context {
        cwd: Option<String>,
    }
    let path = serde_json::from_str::<Context>(object).ok()?.cwd?;
    let bytes = path.as_bytes();
    let drive = matches!(bytes, [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic());
    let unc = path.strip_prefix(r"\\").is_some_and(|tail| {
        let mut parts = tail.split(['\\', '/']);
        parts
            .next()
            .is_some_and(|host| !matches!(host, "" | "." | "?"))
            && parts.next().is_some_and(|share| !share.is_empty())
    });
    if path.contains(char::is_control) || !(drive || unc || path.starts_with('/')) {
        return None;
    }
    Some(path)
}

fn text(field: &Option<String>) -> Option<&str> {
    field
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn json_error(error: serde_json::Error) -> ParseError {
    if error.is_data() {
        ParseError::Record
    } else {
        ParseError::Json
    }
}

fn decode<'a, T: Deserialize<'a>>(raw: Option<&'a RawValue>) -> Result<Option<T>, ParseError> {
    raw.map(|raw| {
        if !raw.get().starts_with('{') {
            return Err(ParseError::Record);
        }
        serde_json::from_str(raw.get()).map_err(json_error)
    })
    .transpose()
}

fn count(value: Option<i64>) -> Result<Option<u64>, ParseError> {
    value
        .map(|value| u64::try_from(value).map_err(|_| ParseError::Tokens))
        .transpose()
}

fn raw_counts(raw: &RawValue) -> Result<(Tokens, UsageCounters), ParseError> {
    if !raw.get().starts_with('{') {
        return Err(ParseError::Record);
    }
    let counts: UsageCounters = serde_json::from_str(raw.get()).map_err(|_| ParseError::Tokens)?;
    let usage = Tokens {
        input: count(counts.input_tokens)?,
        output: count(counts.output_tokens)?,
        total: count(counts.total_tokens)?,
        cache_read: count(counts.cache_read_input_tokens)?,
        cache_write: count(counts.cache_creation_input_tokens)?,
        cache_write_extended: None,
    };
    Ok((usage, counts))
}

fn sum_known(values: &[Option<u64>]) -> Result<Option<u64>, ParseError> {
    let mut sum = 0_u64;
    for value in values {
        let Some(value) = value else { return Ok(None) };
        sum = sum
            .checked_add(*value)
            .filter(|sum| *sum <= i64::MAX as u64)
            .ok_or(ParseError::Tokens)?;
    }
    Ok(Some(sum))
}

fn event_time(row: &Option<String>, payload: &Option<String>) -> Result<DateTime<Utc>, ParseError> {
    text(row)
        .or_else(|| text(payload))
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|time| time.to_utc())
        .ok_or(ParseError::Timestamp)
}

#[cfg(test)]
mod tests;
