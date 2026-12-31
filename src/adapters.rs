pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod fields;
pub(crate) mod opencode;
use fields::{count, decode, event_time, json_error, raw_counts, sum_known, text};

use claude::ClaudeFragment;
use codex::CodexState;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[cfg(test)]
use crate::domain::Tokens;
use crate::domain::{Source, UsageEvent};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix_skipped: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    codex_skips_checked: bool,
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

    pub(crate) fn is_codex(&self) -> bool {
        self.source == Source::Codex
    }

    pub(crate) fn set_prefix_skipped(&mut self, bad: bool) {
        self.state.prefix_skipped = Some(bad);
        self.state.codex_skips_checked = bad && self.is_codex();
    }

    pub(crate) fn record_skips(&mut self, skipped: u64) {
        self.set_prefix_skipped(self.state.prefix_skipped == Some(true) || skipped != 0);
    }

    #[cfg(test)]
    pub(crate) fn valid_checkpoint(source: Source, json: &str) -> bool {
        Self::checkpoint_skips(source, json).is_ok()
    }

    // A nonzero seek requires a complete checkpoint. Older checkpoints
    // have valid parser context but no evidence about skipped lines.
    pub(crate) fn checkpoint_skips(source: Source, json: &str) -> Result<Option<bool>, ()> {
        #[derive(Deserialize)]
        struct Saved {
            prefix_skipped: Option<bool>,
            #[serde(default)]
            codex_skips_checked: bool,
            codex: CodexState,
            claude: Option<ClaudeFragment>,
            #[serde(rename = "used_file_namespace")]
            _used: bool,
        }
        // Option<T> otherwise silently accepts a dropped field. A
        // deliberately null thread is valid for an anonymous rollout.
        let root = serde_json::from_str::<serde_json::Value>(json).map_err(|_| ())?;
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
            return Err(());
        }
        let state = serde_json::from_str::<Saved>(json).map_err(|_| ())?;
        let valid = match source {
            Source::Codex => state.claude.is_none() && state.codex.valid_checkpoint(),
            Source::Claude => state.codex.valid_checkpoint(),
            _ => false,
        };
        // Old positive Codex flags include every oversized line. Recheck
        // only those prefixes once, retaining clean and non-Codex proofs.
        let skips = state
            .prefix_skipped
            .filter(|&bad| !bad || source != Source::Codex || state.codex_skips_checked);
        valid.then_some(skips).ok_or(())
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

#[cfg(test)]
mod tests;
