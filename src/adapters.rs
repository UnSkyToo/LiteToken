use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::domain::{
    CodexFork, CodexResponse, IngestEvent, IngestRecord, PriorEvent, Source, Tokens, UsageEvent,
};

const RESPONSE_SNAPSHOT_WINDOW_MS: i64 = 2000;
const SNAPSHOT_SOURCE_LIMIT: usize = 8;
const SNAPSHOT_SOURCE_NAME_LIMIT: usize = 128;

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
#[serde(default)]
struct State {
    claude: Option<ClaudeFragment>,
    codex: CodexState,
    used_file_namespace: bool,
}

#[derive(Deserialize, Serialize)]
struct ClaudeFragment {
    key: String,
    model: Option<String>,
    usage: Tokens,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct CodexState {
    thread: Option<String>,
    model: Option<String>,
    cumulative: Option<Tokens>,
    modern: Option<RecentResponse>,
    snapshot: Option<SnapshotCounters>,
    snapshots_by_source: BTreeMap<String, SnapshotCounters>,
    inherited_before: Option<u64>,
    inherited_thread: Option<String>,
    needs_baseline: bool,
}

#[derive(Deserialize, Serialize)]
struct RecentResponse {
    id: Option<String>,
    usage: Tokens,
    timestamp_ms: Option<i64>,
    thread_total: Option<Tokens>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
struct SnapshotCounters {
    cumulative: Tokens,
    last: Option<Tokens>,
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
struct SnapshotInfo<'a> {
    model: Option<String>,
    model_name: Option<String>,
    response_id: Option<String>,
    #[serde(borrow)]
    total_token_usage: Option<&'a RawValue>,
    #[serde(borrow)]
    last_token_usage: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ModelSettings {
    model: Option<String>,
}

#[derive(Deserialize)]
struct HistoryBase {
    thread_id: Option<String>,
    end_ordinal_exclusive: Option<u64>,
}

#[derive(Deserialize)]
struct RateLimitSource<'a> {
    limit_id: Option<&'a str>,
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
    legacy_namespace: Option<(String, String)>,
    legacy_prefix: Option<(u64, Option<String>)>,
    state: State,
}

impl Parser {
    pub fn new(source: Source, file_namespace: &str, checkpoint: Option<&str>) -> Self {
        Self {
            source,
            namespace: file_namespace.to_owned(),
            legacy_namespace: None,
            legacy_prefix: None,
            state: checkpoint
                .and_then(|saved| serde_json::from_str(saved).ok())
                .unwrap_or_default(),
        }
    }

    pub(crate) fn with_legacy_namespace(mut self, namespace: String) -> Self {
        let prefix = format!("{}:{}:", self.namespace.len(), self.namespace);
        self.legacy_namespace = Some((prefix, namespace));
        self
    }

    pub(crate) fn uses_file_namespace(&self) -> bool {
        self.state.used_file_namespace
    }

    pub(crate) fn with_verified_legacy_prefix(
        mut self,
        length: u64,
        scope: Option<String>,
    ) -> Self {
        self.legacy_prefix = Some((length, scope));
        self
    }

    pub fn checkpoint(&self) -> String {
        // The checkpoint contains identifiers, model context, and counters only.
        serde_json::to_string(&self.state).expect("serialize parser state")
    }

    pub fn parse_line(
        &mut self,
        offset: u64,
        line: &[u8],
    ) -> Result<Option<UsageEvent>, ParseError> {
        self.parse_ingest_line(offset, line)
            .map(|record| match record {
                Some(IngestRecord::Usage(record)) if record.claude_usage.is_none_or(has_usage) => {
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
                self.claude(offset, &row)?.map(IngestRecord::Usage)
            }
            Source::Codex => self.codex(offset, &row)?,
            _ => None,
        };
        if let Some(IngestRecord::Usage(record)) = &mut record
            && let Some((prefix, legacy)) = &self.legacy_namespace
            && let Some((kind, scoped)) = record.event.key.split_once(':')
            && let Some(key) = scoped.strip_prefix(prefix)
        {
            self.state.used_file_namespace = true;
            record.prior_event = Some(match &self.legacy_prefix {
                Some((length, scope)) if offset.saturating_add(line.len() as u64) <= *length => {
                    match scope {
                        Some(scope) => PriorEvent::File(scoped_key(kind, scope, key)),
                        None => PriorEvent::DeferredLegacy,
                    }
                }
                _ => PriorEvent::File(scoped_key(kind, legacy, key)),
            });
        }
        Ok(record)
    }

    fn claude(&mut self, offset: u64, row: &LogLine) -> Result<Option<IngestEvent>, ParseError> {
        let message: LogPayload = decode(row.message)?.ok_or(ParseError::Record)?;
        let Some(raw) = message.usage else {
            return Ok(None);
        };
        let model = text(&message.model).or_else(|| text(&row.model));
        if model == Some("<synthetic>") {
            return Ok(None);
        }

        let key = if let Some(id) = text(&message.id) {
            format!("message:{id}")
        } else if let Some(id) = text(&row.request_id) {
            format!("request:{id}")
        } else if let Some(id) = text(&row.uuid) {
            format!("entry:{id}")
        } else {
            let entry = match text(&row.session_id) {
                Some(session) => scoped_key("session", session, &offset.to_string()),
                None => offset.to_string(),
            };
            scoped_key("offset", &self.namespace, &entry)
        };

        // Anthropic's input_tokens is the uncached part. Merge successive fragments
        // before composing input so missing raw components aren't mistaken for zero.
        let mut usage = tokens(raw, Source::Claude)?;
        if !counter_values(usage)
            .into_iter()
            .any(|value| value.is_some())
            && usage.cache_write_extended.is_none()
        {
            return Ok(None);
        }
        let prior = self.state.claude.as_ref().filter(|prior| prior.key == key);
        if let Some(prior) = prior {
            usage = monotonic_merge(prior.usage, usage);
        }
        let model = model
            .map(str::to_owned)
            .or_else(|| prior.and_then(|prior| prior.model.clone()));
        let normalized = normalize_claude_usage(usage)?;
        let timestamp = event_time(&row.timestamp, &message.timestamp)?.timestamp();
        self.state.claude = Some(ClaudeFragment {
            key: key.clone(),
            model: model.clone(),
            usage,
        });
        Ok(Some(IngestEvent {
            event: UsageEvent {
                source: Source::Claude,
                key,
                timestamp,
                model,
                tokens: normalized,
                recorded_cost: None,
                revision: None,
            },
            claude_usage: Some(usage),
            prior_event: None,
            codex_response: None,
        }))
    }

    fn codex(&mut self, offset: u64, row: &LogLine) -> Result<Option<IngestRecord>, ParseError> {
        let kind = row.kind.as_str();
        match kind {
            "session_meta" | "turn_context" | "token_usage_record" | "event_msg" => {}
            _ => return Ok(None),
        }
        let payload: LogPayload = decode(row.payload)?.ok_or(ParseError::Record)?;
        let state = &mut self.state.codex;
        match kind {
            "session_meta" => {
                let thread = text(&payload.thread_id).or_else(|| text(&payload.id));
                if let Some(thread) = thread {
                    // A genuinely new logical thread needs a fresh baseline. A new run
                    // within the same thread can restate the saved cumulative counters.
                    if state.thread.as_deref().is_some_and(|prior| prior != thread) {
                        *state = CodexState::default();
                    }
                    state.thread = Some(thread.to_owned());
                }
                state.modern = None;
                let parent = text(&payload.forked_from_id);
                let history_thread = payload
                    .history_base
                    .as_ref()
                    .and_then(|base| text(&base.thread_id));
                let declared_parent = match (parent, history_thread) {
                    (Some(parent), Some(history)) if parent != history => None,
                    _ => parent.or(history_thread),
                };
                state.inherited_thread = declared_parent
                    .filter(|parent| {
                        state
                            .thread
                            .as_deref()
                            .is_some_and(|thread| thread != *parent)
                    })
                    .map(str::to_owned);
                let history_end = payload
                    .history_base
                    .as_ref()
                    .and_then(|base| base.end_ordinal_exclusive);
                state.inherited_before = state.inherited_thread.as_ref().and_then(|_| {
                    match (payload.forked_from_ordinal_exclusive, history_end) {
                        (Some(declared), Some(stored)) => Some(declared.min(stored)),
                        (declared, stored) => declared.or(stored),
                    }
                });
                state.needs_baseline =
                    state.cumulative.is_none() && history_end.is_some_and(|end| end > 0);
                state.update_model(text(&payload.model));
                Ok(state.fork().map(IngestRecord::Fork))
            }
            "turn_context" => {
                state.modern = None;
                state.update_model(text(&payload.model));
                Ok(None)
            }
            "token_usage_record" => state
                .response(
                    &self.namespace,
                    self.legacy_namespace
                        .as_ref()
                        .map_or(self.namespace.as_str(), |(_, legacy)| legacy),
                    offset,
                    row,
                    &payload,
                )
                .map(|event| event.map(IngestRecord::Usage)),
            "event_msg" => match text(&payload.kind) {
                Some("thread_settings_applied") => {
                    let settings: Option<ModelSettings> = decode(payload.thread_settings)?;
                    state
                        .update_model(settings.as_ref().and_then(|settings| text(&settings.model)));
                    Ok(None)
                }
                Some("token_count") => state
                    .snapshot(&self.namespace, row, &payload)
                    .map(|event| event.map(|event| IngestRecord::Usage(event.into()))),
                Some("task_started" | "turn_started" | "turn_aborted" | "user_message") => {
                    state.modern = None;
                    Ok(None)
                }
                _ => Ok(None),
            },
            _ => unreachable!(),
        }
    }
}

impl CodexState {
    fn fork(&self) -> Option<CodexFork> {
        Some(CodexFork {
            thread: self.thread.as_ref()?.clone(),
            parent: self.inherited_thread.as_ref()?.clone(),
            cutoff: self.inherited_before?,
        })
    }

    fn is_inherited(&self, row: &LogLine) -> bool {
        row.ordinal
            .zip(self.inherited_before)
            .is_some_and(|(ordinal, cutoff)| ordinal < cutoff)
    }

    fn update_model(&mut self, model: Option<&str>) {
        if let Some(model) = model {
            self.model = Some(model.to_owned());
        }
    }

    fn response(
        &mut self,
        namespace: &str,
        legacy_namespace: &str,
        offset: u64,
        row: &LogLine,
        payload: &LogPayload,
    ) -> Result<Option<IngestEvent>, ParseError> {
        let raw = payload.usage.ok_or(ParseError::Record)?;
        let usage = tokens(raw, Source::Codex)?;
        if !has_usage(usage) {
            return Ok(None);
        }
        let time = event_time(&row.timestamp, &payload.timestamp)?;
        // Replayed or archived responses retain the thread that issued the request.
        let former_thread = text(&payload.thread_id)
            .or(self.thread.as_deref())
            .or_else(|| text(&payload.session_id))
            .unwrap_or(namespace);
        let id = text(&payload.response_id);
        let thread = if id.is_some() && text(&payload.thread_id).is_none() && self.is_inherited(row)
        {
            self.inherited_thread.as_deref().unwrap_or(former_thread)
        } else {
            former_thread
        };
        let key = id.map_or_else(
            || scoped_key("offset", thread, &offset.to_string()),
            |id| scoped_key("response", thread, id),
        );
        self.modern = Some(RecentResponse {
            id: id.map(str::to_owned),
            usage,
            timestamp_ms: Some(time.timestamp_millis()),
            thread_total: payload
                .thread_token_usage
                .and_then(|raw| tokens(raw, Source::Codex).ok()),
        });
        Ok(Some(IngestEvent {
            event: UsageEvent {
                source: Source::Codex,
                key,
                timestamp: time.timestamp(),
                model: text(&payload.model)
                    .or_else(|| text(&row.model))
                    .map(str::to_owned)
                    .or_else(|| self.model.clone()),
                tokens: usage,
                recorded_cost: None,
                revision: None,
            },
            claude_usage: None,
            prior_event: id.filter(|_| thread != former_thread).map(|id| {
                let old_scope = if former_thread == namespace {
                    legacy_namespace
                } else {
                    former_thread
                };
                PriorEvent::Inherited(scoped_key("response", old_scope, id))
            }),
            codex_response: row
                .ordinal
                .filter(|ordinal| *ordinal <= i64::MAX as u64 && former_thread != namespace)
                .map(|ordinal| CodexResponse {
                    thread: former_thread.to_owned(),
                    ordinal,
                    id: id.map(str::to_owned),
                    explicit_thread: text(&payload.thread_id).is_some(),
                }),
        }))
    }

    fn snapshot(
        &mut self,
        namespace: &str,
        row: &LogLine,
        payload: &LogPayload,
    ) -> Result<Option<UsageEvent>, ParseError> {
        let Some(info): Option<SnapshotInfo> = decode(payload.info)? else {
            // Rate-limit-only events may carry null info.
            return Ok(None);
        };
        let cumulative = info
            .total_token_usage
            .map(|raw| tokens(raw, Source::Codex))
            .transpose()?;
        let last = info
            .last_token_usage
            .map(|raw| tokens(raw, Source::Codex))
            .transpose()?;

        // Codex also reports locally estimated context size through token_count.
        // Its last-token snapshot has zero input and output but a nonzero total.
        if last.is_some_and(context_estimate) || cumulative.is_some_and(context_estimate) {
            return Ok(None);
        }
        let response_id = text(&payload.response_id).or_else(|| text(&info.response_id));
        let event_id = text(&payload.event_id).or_else(|| text(&row.id));
        let mut repeated = false;
        let anchored_delta = cumulative
            .zip(self.cumulative)
            .map(|(current, prior)| cumulative_delta(prior, current));
        let delta = anchored_delta.or(cumulative);
        if let Some(current) = cumulative {
            let signature = SnapshotCounters {
                cumulative: current,
                last,
            };
            repeated = self
                .snapshot
                .as_ref()
                .map_or(self.cumulative == cumulative, |prior| *prior == signature);
            // A rate-limit refresh can replay a source's previous snapshot
            // after a different source has already advanced its counters.
            if let Some(source) = snapshot_source(payload.rate_limits) {
                repeated |= self.snapshots_by_source.get(source) == Some(&signature);
                if self.snapshots_by_source.len() < SNAPSHOT_SOURCE_LIMIT
                    || self.snapshots_by_source.contains_key(source)
                {
                    self.snapshots_by_source
                        .insert(source.to_owned(), signature);
                }
            }
            self.snapshot = Some(signature);
            self.cumulative = Some(
                self.cumulative
                    .map_or(current, |prior| monotonic_merge(prior, current)),
            );
        }
        let establishing_baseline = self.needs_baseline && cumulative.is_some();
        self.needs_baseline &= cumulative.is_none();
        let inherited = self.is_inherited(row);
        let Some(usage) = last.or(delta) else {
            return Ok(None);
        };
        if !has_usage(usage) || (repeated && response_id.is_none() && event_id.is_none()) {
            return Ok(None);
        }
        let response = self.modern.take();
        if inherited || (establishing_baseline && last.is_none() && response_id.is_none()) {
            return Ok(None);
        }
        let time = event_time(&row.timestamp, &payload.timestamp)?;
        if response.as_ref().is_some_and(|response| {
            response.covers(
                response_id,
                usage,
                cumulative,
                anchored_delta,
                time.timestamp_millis(),
            )
        }) {
            return Ok(None);
        }
        let model = text(&info.model)
            .or_else(|| text(&info.model_name))
            .or_else(|| text(&payload.model))
            .or_else(|| text(&row.model));
        self.update_model(model);
        let thread = self.thread.as_deref().unwrap_or(namespace);
        let key = if let Some(id) = response_id {
            scoped_key("response", thread, id)
        } else if let Some(id) = event_id {
            scoped_key("event", thread, id)
        } else {
            // Legacy events lack response ids. Timestamp and counters are stable if
            // the file is moved or reserialized, unlike physical byte positions.
            let identity = snapshot_identity(time, cumulative.unwrap_or(usage));
            scoped_key("snapshot", thread, &identity)
        };
        Ok(Some(UsageEvent {
            source: Source::Codex,
            key,
            timestamp: time.timestamp(),
            model: self.model.clone(),
            tokens: usage,
            recorded_cost: None,
            revision: None,
        }))
    }
}

pub(crate) fn fork_from_checkpoint(checkpoint: &str) -> Option<CodexFork> {
    let checkpoint = checkpoint.strip_prefix("rollout-v2:")?;
    serde_json::from_str::<State>(checkpoint).ok()?.codex.fork()
}

impl RecentResponse {
    fn covers(
        &self,
        response_id: Option<&str>,
        usage: Tokens,
        cumulative: Option<Tokens>,
        anchored_delta: Option<Tokens>,
        timestamp_ms: i64,
    ) -> bool {
        if let Some(id) = response_id {
            return self.id.as_deref() == Some(id);
        }
        if self.timestamp_ms.is_some_and(|at| {
            !timestamp_ms
                .checked_sub(at)
                .is_some_and(|lag| (0..=RESPONSE_SNAPSHOT_WINDOW_MS).contains(&lag))
        }) {
            return false;
        }
        same_usage(usage, self.usage)
            && (cumulative
                .zip(self.thread_total)
                .is_none_or(|(snapshot, thread)| same_usage(snapshot, thread))
                || anchored_delta.is_some_and(|delta| same_usage(delta, self.usage)))
    }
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

fn snapshot_source(raw: Option<&RawValue>) -> Option<&str> {
    decode::<RateLimitSource>(raw)
        .ok()
        .flatten()?
        .limit_id
        .filter(|source| !source.is_empty() && source.len() <= SNAPSHOT_SOURCE_NAME_LIMIT)
}

fn count(value: Option<i64>) -> Result<Option<u64>, ParseError> {
    value
        .map(|value| u64::try_from(value).map_err(|_| ParseError::Tokens))
        .transpose()
}

fn tokens(raw: &RawValue, source: Source) -> Result<Tokens, ParseError> {
    if !raw.get().starts_with('{') {
        return Err(ParseError::Record);
    }
    let counts: UsageCounters = serde_json::from_str(raw.get()).map_err(|_| ParseError::Tokens)?;
    let mut usage = Tokens {
        input: count(counts.input_tokens)?,
        output: count(counts.output_tokens)?,
        total: count(counts.total_tokens)?,
        cache_read: count(counts.cache_read_input_tokens)?,
        cache_write: count(counts.cache_creation_input_tokens)?,
        cache_write_extended: None,
    };
    if source == Source::Codex {
        usage.total = usage.total.or(sum_known(&[usage.input, usage.output])?);
        usage.cache_read = count(counts.cached_input_tokens)?.or(usage.cache_read);
        usage.cache_write = count(counts.cache_write_input_tokens)?.or(usage.cache_write);
    } else {
        usage.cache_write_extended = count(
            counts
                .cache_creation
                .and_then(|creation| creation.ephemeral_1h_input_tokens),
        )?;
    }
    Ok(usage)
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

fn counter_values(tokens: Tokens) -> [Option<u64>; 5] {
    [
        tokens.input,
        tokens.output,
        tokens.total,
        tokens.cache_read,
        tokens.cache_write,
    ]
}

pub(crate) fn has_usage(tokens: Tokens) -> bool {
    counter_values(tokens)
        .into_iter()
        .chain([tokens.cache_write_extended])
        .flatten()
        .any(|value| value > 0)
}

pub(crate) fn normalize_claude_usage(usage: Tokens) -> Result<Tokens, ParseError> {
    let input = sum_known(&[usage.input, usage.cache_read, usage.cache_write])?;
    Ok(Tokens {
        input,
        total: usage.total.or(sum_known(&[input, usage.output])?),
        ..usage
    })
}

pub(crate) fn monotonic_merge(prior: Tokens, next: Tokens) -> Tokens {
    Tokens {
        input: prior.input.max(next.input),
        output: prior.output.max(next.output),
        total: prior.total.max(next.total),
        cache_read: prior.cache_read.max(next.cache_read),
        cache_write: prior.cache_write.max(next.cache_write),
        cache_write_extended: prior.cache_write_extended.max(next.cache_write_extended),
    }
}

fn context_estimate(tokens: Tokens) -> bool {
    tokens.input == Some(0)
        && tokens.output == Some(0)
        && tokens.total.is_some_and(|total| total > 0)
}

fn cumulative_delta(previous: Tokens, current: Tokens) -> Tokens {
    // Legacy totals can rewind or replay on resume. Only exact last-request
    // counters can prove additional usage below the highest observed total.
    if current
        .total
        .zip(previous.total)
        .is_some_and(|(after, before)| after <= before)
    {
        return Tokens::default();
    }
    let difference = |after: Option<u64>, before: Option<u64>| after?.checked_sub(before?);
    Tokens {
        input: difference(current.input, previous.input),
        output: difference(current.output, previous.output),
        total: difference(current.total, previous.total),
        cache_read: difference(current.cache_read, previous.cache_read),
        cache_write: difference(current.cache_write, previous.cache_write),
        cache_write_extended: difference(
            current.cache_write_extended,
            previous.cache_write_extended,
        ),
    }
}

fn same_usage(left: Tokens, right: Tokens) -> bool {
    if left.input.is_none()
        || left.input != right.input
        || left.output.is_none()
        || left.output != right.output
    {
        return false;
    }
    counter_values(left)
        .into_iter()
        .zip(counter_values(right))
        .all(|(left, right)| left.zip(right).is_none_or(|(left, right)| left == right))
}

fn event_time(row: &Option<String>, payload: &Option<String>) -> Result<DateTime<Utc>, ParseError> {
    text(row)
        .or_else(|| text(payload))
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|time| time.to_utc())
        .ok_or(ParseError::Timestamp)
}

pub(crate) fn scoped_key(kind: &str, scope: &str, suffix: &str) -> String {
    format!("{kind}:{}:{scope}:{suffix}", scope.len())
}

fn snapshot_identity(time: DateTime<Utc>, tokens: Tokens) -> String {
    let counts =
        counter_values(tokens).map(|value| value.map_or_else(String::new, |n| n.to_string()));
    format!(
        "{}.{:09}:{}",
        time.timestamp(),
        time.timestamp_subsec_nanos(),
        counts.join(",")
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn parse(parser: &mut Parser, offset: u64, row: Value) -> Option<UsageEvent> {
        parser
            .parse_line(offset, row.to_string().as_bytes())
            .unwrap()
    }

    fn assistant(id: &str, model: Option<&str>, usage: Value) -> Value {
        json!({
            "type": "assistant",
            "timestamp": "2026-01-02T08:00:00+08:00",
            "message": { "id": id, "model": model, "usage": usage, "content": ["synthetic text"] }
        })
    }

    fn snapshot(time: &str, cumulative: Value, last: Value) -> Value {
        json!({
            "timestamp": time, "type": "event_msg", "payload": {
                "type": "token_count", "info": {
                    "total_token_usage": cumulative,
                    "last_token_usage": last
                }
            }
        })
    }

    fn counters(input: u64, output: u64, cache_read: u64, cache_write: Option<u64>) -> Value {
        json!({
            "input_tokens": input, "output_tokens": output, "total_tokens": input + output,
            "cached_input_tokens": cache_read, "cache_write_input_tokens": cache_write,
            "reasoning_output_tokens": output / 2
        })
    }

    #[test]
    fn claude_fragments_share_a_key_and_merge_across_checkpoints() {
        let mut parser = Parser::new(Source::Claude, "会话", None);
        let first = parse(
            &mut parser,
            0,
            assistant(
                "msg_a",
                Some("claude-example"),
                json!({
                    "input_tokens": 12, "cache_read_input_tokens": 30, "output_tokens": 1
                }),
            ),
        )
        .unwrap();
        assert_eq!(first.timestamp, 1_767_312_000);
        assert_eq!(
            first.tokens,
            Tokens {
                output: Some(1),
                cache_read: Some(30),
                ..Tokens::default()
            }
        );
        let state = parser.checkpoint();
        assert!(!state.contains("synthetic text"));
        let mut parser = Parser::new(Source::Claude, "会话", Some(&state));
        let final_row = assistant(
            "msg_a",
            None,
            json!({
                "cache_creation_input_tokens": 8, "output_tokens": 5,
                "cache_creation": { "ephemeral_5m_input_tokens": 5, "ephemeral_1h_input_tokens": 3 }
            }),
        );
        let last = parse(&mut parser, 200, final_row.clone()).unwrap();
        assert_eq!(last.key, first.key);
        assert_eq!(last.model.as_deref(), Some("claude-example"));
        assert_eq!(
            last.tokens,
            Tokens {
                input: Some(50),
                output: Some(5),
                total: Some(55),
                cache_read: Some(30),
                cache_write: Some(8),
                cache_write_extended: Some(3)
            }
        );
        assert_eq!(parse(&mut parser, 400, final_row), Some(last));
    }

    #[test]
    fn claude_skips_non_usage_and_flags_invalid_signed_counts() {
        let mut parser = Parser::new(Source::Claude, "a", None);
        assert_eq!(parser.parse_line(0, b"\xef\xbb\xbf\r\n"), Ok(None));
        assert_eq!(parser.parse_line(1, b"{bad}\r\n"), Err(ParseError::Json));
        assert_eq!(
            parser.parse_line(8, b"{\"type\":\"user\",\"content\":\"\xff\"}"),
            Err(ParseError::Json)
        );
        assert!(
            parse(
                &mut parser,
                10,
                json!({ "type": "user", "message": "synthetic" })
            )
            .is_none()
        );
        assert!(
            parse(
                &mut parser,
                20,
                assistant(
                    "synthetic",
                    Some("<synthetic>"),
                    json!({
                        "output_tokens": 10
                    })
                )
            )
            .is_none()
        );
        let invalid = assistant("invalid", None, json!({ "cache_read_input_tokens": -1 }));
        assert_eq!(
            parser.parse_line(30, invalid.to_string().as_bytes()),
            Err(ParseError::Tokens)
        );
        let overflow = assistant(
            "overflow",
            None,
            json!({
                "input_tokens": i64::MAX, "cache_read_input_tokens": 1, "cache_creation_input_tokens": 0
            }),
        );
        assert_eq!(
            parser.parse_line(40, overflow.to_string().as_bytes()),
            Err(ParseError::Tokens)
        );
        let recovered = parse(&mut parser, 50, assistant("valid", None, json!({
            "input_tokens": 4, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 3
        }))).unwrap();
        assert_eq!(recovered.model, None);
        assert_eq!(recovered.tokens.total, Some(7));
    }

    #[test]
    fn codex_keeps_last_request_and_subtracts_cumulative_after_resume() {
        let mut parser = Parser::new(Source::Codex, "rollout-1", None);
        assert!(parse(&mut parser, 0, json!({
            "type": "session_meta", "payload": { "id": "thread-1", "model_provider": "openai" }
        })).is_none());
        assert!(
            parse(
                &mut parser,
                20,
                json!({
                    "type": "turn_context", "payload": { "model": "first-model" }
                })
            )
            .is_none()
        );
        let first = snapshot(
            "2026-01-02T00:00:01Z",
            counters(90, 15, 60, None),
            counters(20, 5, 10, None),
        );
        let first = parse(&mut parser, 30, first).unwrap();
        assert_eq!(first.model.as_deref(), Some("first-model"));
        assert_eq!(
            first.tokens,
            Tokens {
                input: Some(20),
                output: Some(5),
                total: Some(25),
                cache_read: Some(10),
                cache_write: None,
                cache_write_extended: None
            }
        );

        let mut parser = Parser::new(Source::Codex, "rollout-1", Some(&parser.checkpoint()));
        let unchanged = snapshot(
            "2026-01-02T00:00:02Z",
            counters(90, 15, 60, None),
            counters(20, 5, 10, None),
        );
        assert!(parse(&mut parser, 40, unchanged).is_none());
        assert!(parse(&mut parser, 50, json!({
            "type": "event_msg", "payload": {
                "type": "thread_settings_applied", "thread_settings": { "model": "second-model" }
            }
        })).is_none());

        let delta = snapshot(
            "2026-01-02T00:00:03Z",
            counters(100, 18, 65, Some(1)),
            Value::Null,
        );
        let delta = parse(&mut parser, 60, delta).unwrap();
        assert_eq!(delta.model.as_deref(), Some("second-model"));
        assert_eq!(
            delta.tokens,
            Tokens {
                input: Some(10),
                output: Some(3),
                total: Some(13),
                cache_read: Some(5),
                cache_write: None,
                cache_write_extended: None
            }
        );

        let rewind = snapshot(
            "2026-01-02T00:00:04Z",
            counters(6, 1, 0, Some(0)),
            Value::Null,
        );
        assert!(parse(&mut parser, 70, rewind).is_none());
        let recovered = snapshot(
            "2026-01-02T00:00:05Z",
            counters(107, 20, 65, Some(1)),
            Value::Null,
        );
        let recovered = parse(&mut parser, 80, recovered).unwrap();
        assert_eq!(recovered.tokens.total, Some(9));
        assert_ne!(recovered.key, delta.key);
    }

    #[test]
    fn codex_response_preserves_exact_usage_and_suppresses_legacy_copy() {
        let response = json!({
            "timestamp": "2026-01-02T00:00:00Z", "type": "token_usage_record", "payload": {
                "thread_id": "thread-modern", "session_id": "session-modern", "turn_id": "turn-a",
                "root_turn_id": "turn-a", "response_id": "resp_a", "model": "request-model",
                "usage": counters(36, 3, 30, Some(4)), "thread_token_usage": counters(78, 9, 55, Some(6))
            }
        });
        let mut parser = Parser::new(Source::Codex, "plain", None);
        let primary = parse(&mut parser, 200, response.clone()).unwrap();
        assert_eq!(primary.model.as_deref(), Some("request-model"));
        assert_eq!(
            primary.tokens,
            Tokens {
                input: Some(36),
                output: Some(3),
                total: Some(39),
                cache_read: Some(30),
                cache_write: Some(4),
                cache_write_extended: None
            }
        );
        let mut parser = Parser::new(Source::Codex, "plain", Some(&parser.checkpoint()));
        let legacy_copy = snapshot(
            "2026-01-02T00:00:01Z",
            counters(78, 9, 55, Some(6)),
            counters(36, 3, 30, Some(4)),
        );
        assert!(parse(&mut parser, 300, legacy_copy).is_none());
        let context_size = snapshot(
            "2026-01-02T00:00:02Z",
            counters(78, 9, 55, Some(6)),
            json!({
                "input_tokens": 0, "output_tokens": 0, "total_tokens": 128_000
            }),
        );
        assert!(parse(&mut parser, 400, context_size).is_none());

        let next = snapshot(
            "2026-01-02T00:00:03Z",
            counters(90, 10, 60, Some(6)),
            Value::Null,
        );
        assert_eq!(
            parse(&mut parser, 500, next).unwrap().tokens.total,
            Some(13)
        );

        let mut archive = Parser::new(Source::Codex, "fork-with-copied-history", None);
        assert_eq!(parse(&mut archive, 10, response).unwrap().key, primary.key);
    }

    #[test]
    fn codex_missing_timestamp_does_not_reattribute_usage_to_next_day() {
        let mut parser = Parser::new(Source::Codex, "rollout", None);
        let invalid_time = snapshot("", counters(20, 10, 0, None), Value::Null);
        assert_eq!(
            parser.parse_line(0, invalid_time.to_string().as_bytes()),
            Err(ParseError::Timestamp)
        );
        let valid = snapshot(
            "2026-01-03T00:00:00Z",
            counters(30, 15, 0, None),
            Value::Null,
        );
        let event = parse(&mut parser, 10, valid).unwrap();
        assert_eq!(event.tokens.total, Some(15));
        assert_eq!(event.model, None);
    }

    #[test]
    fn explicit_codex_response_identifiers_distinguish_identical_usage() {
        let mut parser = Parser::new(Source::Codex, "rollout", None);
        let primary = parse(
            &mut parser,
            0,
            json!({
                "timestamp": "2026-01-02T00:00:00Z", "type": "token_usage_record", "payload": {
                    "response_id": "resp_one", "usage": counters(10, 5, 1, None)
                }
            }),
        )
        .unwrap();
        let mut legacy = snapshot(
            "2026-01-02T00:00:01Z",
            Value::Null,
            counters(10, 5, 1, None),
        );
        legacy["payload"]["response_id"] = "resp_two".into();
        let next = parse(&mut parser, 10, legacy).unwrap();
        assert_eq!(primary.tokens, next.tokens);
        assert_ne!(primary.key, next.key);
    }

    #[test]
    fn codex_does_not_pair_distant_or_inconsistent_legacy_snapshots() {
        let response = json!({
            "timestamp": "2026-01-02T00:00:00Z", "type": "token_usage_record", "payload": {
                "response_id": "resp_one", "usage": counters(10, 5, 1, None),
                "thread_token_usage": counters(100, 50, 10, None)
            }
        });
        for (time, cumulative) in [
            ("2026-01-02T00:00:01Z", counters(110, 55, 11, None)),
            ("2026-01-02T00:10:00Z", counters(100, 50, 10, None)),
        ] {
            let mut parser = Parser::new(Source::Codex, "rollout", None);
            assert!(parse(&mut parser, 0, response.clone()).is_some());
            let same_usage = snapshot(time, cumulative, counters(10, 5, 1, None));
            let event = parse(&mut parser, 100, same_usage).unwrap();
            assert_eq!(event.tokens.total, Some(15));
        }

        let mut parser = Parser::new(Source::Codex, "rollout", None);
        let prior = snapshot(
            "2026-01-01T23:59:59Z",
            counters(90, 30, 10, None),
            Value::Null,
        );
        assert!(parse(&mut parser, 0, prior).is_some());
        assert!(parse(&mut parser, 100, response).is_some());
        let shadow = snapshot(
            "2026-01-02T00:00:01Z",
            counters(100, 35, 11, None),
            counters(10, 5, 1, None),
        );
        assert!(parse(&mut parser, 200, shadow).is_none());
    }

    #[test]
    fn codex_distinguishes_new_exact_usage_from_rate_limit_repeats() {
        let mut parser = Parser::new(Source::Codex, "rollout", None);
        let total = counters(40, 10, 2, None);
        let mut first = snapshot(
            "2026-01-02T00:00:00Z",
            total.clone(),
            counters(10, 5, 1, None),
        );
        first["payload"]["rate_limits"]["limit_id"] = "priority".into();
        assert!(parse(&mut parser, 0, first.clone()).is_some());
        assert!(parse(&mut parser, 100, first.clone()).is_none());
        let mut changed = snapshot("2026-01-02T00:00:01Z", total, counters(11, 6, 2, None));
        changed["payload"]["rate_limits"]["limit_id"] = "standard".into();
        assert_eq!(
            parse(&mut parser, 200, changed).unwrap().tokens.total,
            Some(17)
        );
        let mut parser = Parser::new(Source::Codex, "rollout", Some(&parser.checkpoint()));
        first["timestamp"] = "2026-01-02T00:00:02Z".into();
        assert!(parse(&mut parser, 300, first).is_none());
    }

    #[test]
    fn codex_fork_skips_proven_inherited_ordinals_and_establishes_baseline() {
        let mut parser = Parser::new(Source::Codex, "child-file", None);
        parse(
            &mut parser,
            0,
            json!({
                "type": "session_meta", "ordinal": 82, "payload": {
                    "id": "child", "forked_from_id": "parent",
                    "forked_from_ordinal_exclusive": 82,
                    "history_base": { "thread_id": "parent", "end_ordinal_exclusive": 82 }
                }
            }),
        );
        let checkpoint = parser.checkpoint();
        let mut parser = Parser::new(Source::Codex, "child-file", Some(&checkpoint));
        let mut inherited = snapshot(
            "2026-01-02T00:00:01Z",
            counters(90, 15, 60, None),
            counters(20, 5, 10, None),
        );
        inherited["ordinal"] = 81.into();
        assert!(parse(&mut parser, 100, inherited).is_none());
        let mut child = snapshot(
            "2026-01-02T00:00:02Z",
            counters(92, 16, 60, None),
            Value::Null,
        );
        child["ordinal"] = 83.into();
        let event = parse(&mut parser, 200, child.clone()).unwrap();
        assert!(event.key.starts_with("snapshot:5:child:"));
        assert_eq!(event.tokens.total, Some(3));

        let mut untethered = Parser::new(Source::Codex, "child-file", Some(&checkpoint));
        assert!(parse(&mut untethered, 200, child).is_none());
        let last = snapshot(
            "2026-01-02T00:00:03Z",
            counters(97, 18, 60, None),
            Value::Null,
        );
        assert_eq!(
            parse(&mut untethered, 300, last).unwrap().tokens.total,
            Some(7)
        );
    }

    #[test]
    fn previous_claude_and_codex_checkpoints_deserialize() {
        let checkpoint = r#"{
            "claude":{"key":"message:msg_a","model":"retained-model",
                "usage":{"input":4,"output":1,"total":null,"cache_read":2,"cache_write":0}},
            "codex":{"thread":"saved-thread","modern":{"id":"saved-response",
                "usage":{"input":4,"output":1,"total":5,"cache_read":2,"cache_write":null}}}
        }"#;
        let mut claude = Parser::new(Source::Claude, "rollout", Some(checkpoint));
        let event = parse(
            &mut claude,
            100,
            assistant("msg_a", None, json!({"output_tokens":3})),
        )
        .unwrap();
        assert_eq!(event.model.as_deref(), Some("retained-model"));
        assert_eq!(event.tokens.total, Some(9));
        assert_eq!(event.tokens.cache_write_extended, None);

        let mut codex = Parser::new(Source::Codex, "rollout", Some(checkpoint));
        let mut duplicate = snapshot("2026-01-02T00:00:01Z", Value::Null, counters(4, 1, 2, None));
        duplicate["payload"]["response_id"] = "saved-response".into();
        assert!(parse(&mut codex, 100, duplicate).is_none());
    }

    #[test]
    fn large_transcript_content_is_ignored_while_usage_is_parsed() {
        let content = r#"{"usage":{"input_tokens":"ignored"},"parts":[0,1,2]},"#.repeat(24_000);
        let claude = format!(
            r#"{{"type":"assistant","timestamp":"2026-01-02T00:00:00Z","message":{{"content":[{content}null],"id":"msg_large","usage":{{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":3,"cache_read_input_tokens":4}}}}}}"#,
        );
        let mut parser = Parser::new(Source::Claude, "large", None);
        let event = parser.parse_line(0, claude.as_bytes()).unwrap().unwrap();
        assert_eq!(event.tokens.total, Some(22));
        assert!(!parser.checkpoint().contains("ignored"));

        let codex = format!(
            r#"{{"type":"response_item","payload":{{"type":"message","content":[{content}null]}}}}"#,
        );
        let mut parser = Parser::new(Source::Codex, "large", None);
        assert_eq!(parser.parse_line(0, codex.as_bytes()), Ok(None));
    }
}
