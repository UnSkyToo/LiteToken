use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;

use super::{
    LogLine, LogPayload, ParseError, Parser, count, decode, event_time, raw_counts, sum_known, text,
};
use crate::domain::{Source, Tokens, UsageEvent, fingerprint};
use crate::ingestion::cursor::{ModelBasis, ModelSource};
use crate::ingestion::{
    Attribution, CodexDirectory, CodexFork, CodexResponse, Evidence, IngestEvent, IngestRecord,
    counter_values, has_usage, monotonic_merge, scoped_key,
};

pub(crate) mod inference;
pub(crate) mod lineage;

const RESPONSE_SNAPSHOT_WINDOW_MS: i64 = 2000;
const SNAPSHOT_SOURCE_LIMIT: usize = 8;
const SNAPSHOT_SOURCE_NAME_LIMIT: usize = 128;
const FOREIGN_THREAD_LIMIT: usize = 8;

pub(crate) fn index_name(line: &[u8]) -> Option<(String, String)> {
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        thread_name: String,
    }
    let entry: Entry = serde_json::from_slice(line).ok()?;
    Some((entry.id, entry.thread_name))
}

pub(crate) fn open_state(
    path: &std::path::Path,
) -> rusqlite::Result<crate::external_db::ExternalDb> {
    let db = crate::external_db::open(path)?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-512;")?;
    Ok(db)
}

// Only "name" is an explicit thread label. Both "title" and "preview"
// can contain the original user message.
pub(crate) fn state_names(
    path: &std::path::Path,
    mut visit: impl FnMut(&str, &str) -> bool,
) -> rusqlite::Result<()> {
    let db = open_state(path)?;
    let mut query = db.prepare(
        "SELECT id,name FROM threads
         WHERE typeof(id)='text' AND typeof(name)='text' AND name<>''",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if let (Ok(id), Ok(name)) = (row.get_ref(0)?.as_str(), row.get_ref(1)?.as_str())
            && !visit(id, name)
        {
            break;
        }
    }
    Ok(())
}

/// threads.cwd can change between turns. It supplies possible spellings,
/// never a reason to assign any event to a directory.
pub(crate) fn state_directories(
    path: &std::path::Path,
    mut visit: impl FnMut(&str) -> bool,
) -> rusqlite::Result<()> {
    let db = open_state(path)?;
    let mut query = db.prepare("SELECT cwd FROM threads WHERE typeof(cwd)='text' AND cwd<>''")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let Ok(path) = row.get_ref(0)?.as_str() else {
            continue;
        };
        if !visit(path) {
            break;
        }
        // Windows may store a verbatim drive or UNC prefix in the state DB.
        // No path lookup, canonicalization, case folding or trimming.
        if let Some(rest) = path.strip_prefix(r"\\?\") {
            if let Some(share) = rest.strip_prefix(r"UNC\") {
                if !visit(&format!(r"\\{share}")) {
                    break;
                }
            } else if matches!(rest.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
                && !visit(rest)
            {
                break;
            }
        }
    }
    Ok(())
}

pub(crate) fn checkpoint_session(state: &str) -> Option<String> {
    let json = state.strip_prefix(crate::ingestion::cursor::rollout_cursor_prefix(
        Source::Codex,
    ))?;
    let saved: super::State = serde_json::from_str(json).ok()?;
    Some(fingerprint(
        Source::Codex,
        "session",
        saved.codex.thread.as_deref()?,
    ))
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct CodexState {
    thread: Option<String>,
    directory: Option<TurnDirectory>,
    missing_thread: bool,
    ambiguous_fork: bool,
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_model: Option<String>,
    // A token_count can establish the model for later requests. It cannot
    // independently vouch for its own response if the main arrives later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_snapshot: Option<SnapshotContext>,
    cumulative: Option<Tokens>,
    modern: Option<RecentResponse>,
    snapshot: Option<SnapshotCounters>,
    snapshots_by_source: BTreeMap<String, SnapshotCounters>,
    inherited_before: Option<u64>,
    inherited_thread: Option<String>,
    needs_baseline: bool,
    // A rollout can interleave another thread's events with its own.
    // Only the root has children. Do not evict a known baseline to make
    // room for an unbounded stream of unrelated thread identifiers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    foreign: BTreeMap<String, CodexState>,
}

#[derive(Deserialize, Serialize)]
struct SnapshotContext {
    id: String,
    model: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct TurnDirectory {
    key: String,
    turn: Option<String>,
}

// Decode optional turn metadata independently. A duplicate or malformed
// field invalidates the hint, never the usage record.
fn turn_key(row: &LogLine) -> Result<Option<String>, ()> {
    #[derive(Deserialize)]
    struct Turn {
        #[serde(alias = "turnId")]
        turn_id: Option<String>,
    }
    let raw = row.payload.ok_or(())?;
    let turn = serde_json::from_str::<Turn>(raw.get()).map_err(|_| ())?;
    match turn.turn_id {
        None => Ok(None),
        Some(id) if !id.trim().is_empty() => {
            Ok(Some(fingerprint(Source::Codex, "turn", id.trim())))
        }
        _ => Err(()),
    }
}

#[derive(Deserialize, Serialize)]
struct RecentResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<String>,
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

// The report clock is rounded to seconds and reasoning is already included
// in output. Neither normalization may turn two different requests into a match.
fn basis(source: ModelSource, time: DateTime<Utc>, raw: &RawValue) -> ModelBasis {
    #[derive(Deserialize)]
    struct Extra {
        reasoning_output_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        cache_read_input_tokens: Option<u64>,
        cache_write_input_tokens: Option<u64>,
        cache_creation_input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    }
    let extra = serde_json::from_str::<Extra>(raw.get()).ok();
    let inconsistent = extra.as_ref().is_none_or(|e| {
        e.cached_input_tokens
            .zip(e.cache_read_input_tokens)
            .is_some_and(|(a, b)| a != b)
            || e.cache_write_input_tokens
                .zip(e.cache_creation_input_tokens)
                .is_some_and(|(a, b)| a != b)
            || e.reasoning_output_tokens
                .zip(e.output_tokens)
                .is_some_and(|(n, total)| n > total)
    });
    ModelBasis {
        source,
        nanos: time.timestamp_subsec_nanos(),
        reasoning: extra.and_then(|e| e.reasoning_output_tokens),
        inconsistent,
    }
}

fn provider_default(payload: &LogPayload<'_>) -> Option<&'static str> {
    let provider: &str = serde_json::from_str(payload.model_provider?.get()).ok()?;
    crate::pricing::provider_default(provider)
}

#[derive(Deserialize)]
struct RateLimitSource<'a> {
    limit_id: Option<&'a str>,
}

impl Parser {
    pub(super) fn codex(
        &mut self,
        offset: u64,
        row: &LogLine,
    ) -> Result<Option<IngestRecord>, ParseError> {
        let kind = row.kind.as_str();
        match kind {
            "session_meta" | "turn_context" | "token_usage_record" | "event_msg" => {}
            _ => return Ok(None),
        }
        let state = &mut self.state.codex;
        let payload = decode(row.payload).and_then(|payload| payload.ok_or(ParseError::Record));
        if kind == "session_meta" || (kind == "turn_context" && payload.is_err()) {
            state.directory = None;
        }
        if kind == "session_meta" {
            state.missing_thread = true;
        }
        let payload: LogPayload = payload?;
        let mut temporary = CodexState::default();
        let foreign = text(&payload.thread_id).filter(|&thread| {
            state.thread.as_deref() != Some(thread)
                && (kind == "event_msg"
                    || (matches!(kind, "token_usage_record" | "turn_context")
                        && state.thread.is_some()))
        });
        let enclosing_response = if foreign.is_some() && kind == "token_usage_record" {
            state
                .thread
                .as_deref()
                .zip(text(&payload.response_id))
                .map(|(thread, id)| scoped_key("response", thread, id))
        } else {
            None
        };
        let state = if let Some(thread) = foreign {
            let child = if state.foreign.len() < FOREIGN_THREAD_LIMIT
                || state.foreign.contains_key(thread)
            {
                if !state.foreign.contains_key(thread)
                    && kind == "event_msg"
                    && !matches!(
                        text(&payload.kind),
                        Some("thread_settings_applied" | "token_count")
                    )
                {
                    return Ok(None);
                }
                state.foreign.entry(thread.to_owned()).or_default()
            } else {
                &mut temporary
            };
            if child.thread.is_none() {
                child.thread = Some(thread.to_owned());
                child.needs_baseline = true;
            }
            if state.thread.is_none()
                && state.modern.as_ref().and_then(|r| r.thread.as_deref()) == Some(thread)
            {
                child.modern = state.modern.take();
            }
            child
        } else {
            state
        };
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
                    state.missing_thread = false;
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
                state.ambiguous_fork = (parent.is_some()
                    || history_thread.is_some()
                    || history_end.is_some_and(|n| n > 0)
                    || payload.forked_from_ordinal_exclusive.is_some())
                    && (state.inherited_before.is_none()
                        || matches!(
                            (payload.forked_from_ordinal_exclusive, history_end), (Some(a), Some(b)) if a != b
                        ));
                state.needs_baseline = state.cumulative.is_none()
                    && (history_end.is_some_and(|end| end > 0)
                        || state.inherited_before.is_some_and(|end| end > 0));
                state.fallback_model = provider_default(&payload).map(str::to_owned);
                state.update_model(text(&payload.model));
                let fork = state.fork();
                let directory = thread.and_then(|thread| {
                    Some(CodexDirectory {
                        session: fingerprint(Source::Codex, "session", thread),
                        directory: super::directory(Source::Codex, row.payload?.get())?,
                    })
                });
                Ok((fork.is_some() || directory.is_some())
                    .then_some(IngestRecord::CodexContext { fork, directory }))
            }
            "turn_context" => {
                // Only reset the addressed thread. Its parent may still be
                // waiting for a matching token_count in the same turn.
                state.directory = None;
                let mut directory = None;
                if let Some(thread) = state.thread.as_deref()
                    && !state.missing_thread
                    && !state.ambiguous_fork
                    && (state.inherited_thread.is_none() || row.ordinal.is_some())
                    && !state.is_inherited(row)
                    && text(&payload.thread_id).is_none_or(|id| state.thread.as_deref() == Some(id))
                    && let Some(key) = row
                        .payload
                        .and_then(|raw| super::directory(Source::Codex, raw.get()))
                    && let Ok(turn) = turn_key(row)
                {
                    directory = Some(CodexDirectory {
                        session: fingerprint(Source::Codex, "session", thread),
                        directory: key.clone(),
                    });
                    state.directory = Some(TurnDirectory { key, turn });
                }
                state.modern = None;
                if !state.is_inherited(row)
                    && text(&payload.thread_id).is_none_or(|id| state.thread.as_deref() == Some(id))
                {
                    if payload.model_provider.is_some() {
                        state.fallback_model = provider_default(&payload).map(str::to_owned);
                    }
                    state.update_model(text(&payload.model));
                }
                Ok(directory.map(|context| IngestRecord::CodexContext {
                    fork: None,
                    directory: Some(context),
                }))
            }
            "token_usage_record" => state
                .response(&self.namespace, offset, row, &payload, enclosing_response)
                .map(|event| event.map(IngestRecord::Usage)),
            "event_msg" => match text(&payload.kind) {
                Some("thread_settings_applied") => {
                    let settings: Option<ModelSettings> = decode(payload.thread_settings)?;
                    if !state.is_inherited(row) {
                        state.update_model(
                            settings.as_ref().and_then(|settings| text(&settings.model)),
                        );
                    }
                    Ok(None)
                }
                Some("token_count") => {
                    let event = state.snapshot(&self.namespace, row, &payload)?;
                    Ok(event.and_then(|(event, model_basis, covered)| {
                        if covered {
                            return Some(IngestRecord::CodexHint(event, model_basis?));
                        }
                        let mut ingest = IngestEvent::from(event);
                        ingest.offset = offset;
                        ingest.model_basis = model_basis;
                        if ingest.event.key.starts_with("response:") {
                            ingest.evidence = Evidence::CodexSnapshot {
                                implicit_thread: text(&payload.thread_id).is_none(),
                            };
                        }
                        if let Some(thread) = &state.thread
                            && text(&payload.thread_id).is_none_or(|id| id == thread)
                        {
                            ingest.attribution = state.attribution(thread, row, false);
                        }
                        Some(IngestRecord::Usage(ingest))
                    }))
                }
                Some("task_started" | "turn_started" | "user_message") => {
                    // A message inside an identified turn is not a boundary.
                    let same_turn = state.directory.as_ref().is_some_and(|context| {
                        context.turn.is_some()
                            && text(&payload.thread_id)
                                .is_none_or(|id| state.thread.as_deref() == Some(id))
                            && turn_key(row).is_ok_and(|turn| turn == context.turn)
                    });
                    if !same_turn {
                        state.directory = None;
                    }
                    state.modern = None;
                    Ok(None)
                }
                Some("turn_aborted") => {
                    state.directory = None;
                    state.modern = None;
                    Ok(None)
                }
                Some("task_complete" | "turn_complete" | "turn_completed") => {
                    state.directory = None;
                    Ok(None)
                }
                _ => Ok(None),
            },
            _ => unreachable!(),
        }
    }
}

impl CodexState {
    pub(super) fn valid_checkpoint(&self) -> bool {
        self.thread.as_ref().is_none_or(|id| !id.trim().is_empty())
            && self.snapshots_by_source.len() <= SNAPSHOT_SOURCE_LIMIT
            && self.foreign.len() <= FOREIGN_THREAD_LIMIT
            && self.foreign.iter().all(|(thread, state)| {
                state.foreign.is_empty()
                    && state.thread.as_ref() == Some(thread)
                    && state.valid_checkpoint()
            })
    }

    fn attribution(&self, thread: &str, row: &LogLine, explicit: bool) -> Attribution {
        if !explicit
            && (self.missing_thread
                || self.ambiguous_fork
                || (self.inherited_thread.is_some() && row.ordinal.is_none()))
        {
            return Attribution::default();
        }
        let mut attribution = Attribution::session(Source::Codex, thread);
        if !self.missing_thread
            && self.thread.as_deref() == Some(thread)
            && let Some(context) = &self.directory
            && turn_key(row).is_ok_and(|turn| turn == context.turn)
        {
            attribution.directory = Some(context.key.clone());
        }
        attribution
    }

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
        if let Some(model) = model.filter(|name| !name.eq_ignore_ascii_case("unknown")) {
            self.before_snapshot = None;
            self.model = Some(model.to_owned());
        }
    }

    fn response(
        &mut self,
        namespace: &str,
        offset: u64,
        row: &LogLine,
        payload: &LogPayload,
        enclosing_response: Option<String>,
    ) -> Result<Option<IngestEvent>, ParseError> {
        let raw = payload.usage.ok_or(ParseError::Record)?;
        let usage = tokens(raw)?;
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
            thread: text(&payload.thread_id).map(str::to_owned),
            id: id.map(str::to_owned),
            usage,
            timestamp_ms: Some(time.timestamp_millis()),
            thread_total: payload.thread_token_usage.and_then(|raw| tokens(raw).ok()),
        });
        let local = self.thread.as_deref().is_none_or(|id| id == thread)
            && !(self.is_inherited(row) && text(&payload.thread_id).is_none());
        let reported = text(&payload.model)
            .filter(|name| !name.eq_ignore_ascii_case("unknown"))
            .or_else(|| text(&row.model).filter(|name| !name.eq_ignore_ascii_case("unknown")));
        let name = reported.or_else(|| local.then_some(self.model.as_deref()).flatten());
        let fallback = if payload.model_provider.is_some() {
            provider_default(payload)
        } else if self.thread.as_deref() == Some(thread) && !self.is_inherited(row) {
            self.fallback_model.as_deref()
        } else {
            None
        };
        let source = if reported.is_some() {
            ModelSource::Reported
        } else if local
            && let Some(before) = self
                .before_snapshot
                .as_ref()
                .filter(|s| Some(s.id.as_str()) == id)
        {
            ModelSource::BeforeSnapshot {
                context: before.model.is_some(),
                model: crate::pricing::model_with_vendor(before.model.as_deref(), fallback),
            }
        } else if name.is_some() {
            ModelSource::Context
        } else {
            ModelSource::Provider
        };
        Ok(Some(IngestEvent {
            offset,
            model_basis: (id.is_some() || row.ordinal.is_some()).then(|| basis(source, time, raw)),
            attribution: if former_thread == namespace {
                Attribution::default()
            } else {
                self.attribution(former_thread, row, text(&payload.thread_id).is_some())
            },
            event: UsageEvent {
                source: Source::Codex,
                key,
                timestamp: time.timestamp(),
                model: crate::pricing::model_with_vendor(name, fallback),
                tokens: usage,
                recorded_cost: None,
                revision: None,
            },
            prior_event: None,
            enclosing_response,
            evidence: row
                .ordinal
                .filter(|ordinal| *ordinal <= i64::MAX as u64 && former_thread != namespace)
                .map_or(Evidence::Direct, |ordinal| {
                    Evidence::Codex(CodexResponse {
                        thread: former_thread.to_owned(),
                        ordinal,
                        id: id.map(str::to_owned),
                        explicit_thread: text(&payload.thread_id).is_some(),
                        inferred_model: reported.is_none(),
                    })
                }),
        }))
    }

    fn snapshot(
        &mut self,
        namespace: &str,
        row: &LogLine,
        payload: &LogPayload,
    ) -> Result<Option<(UsageEvent, Option<ModelBasis>, bool)>, ParseError> {
        let Some(info): Option<SnapshotInfo> = decode(payload.info)? else {
            // Rate-limit-only events may carry null info.
            return Ok(None);
        };
        let cumulative = info.total_token_usage.map(tokens).transpose()?;
        let last = info.last_token_usage.map(tokens).transpose()?;

        // Codex also reports locally estimated context size through token_count.
        // Its last-token snapshot has zero input and output but a nonzero total.
        if last.is_some_and(context_estimate) || cumulative.is_some_and(context_estimate) {
            return Ok(None);
        }
        let response_id = text(&payload.response_id).or_else(|| text(&info.response_id));
        // A replay without a thread can cite an explicit response from the
        // child. This is not a snapshot of the enclosing thread's counters.
        if text(&payload.thread_id).is_none()
            && let Some(id) = response_id
            && self.modern.as_ref().and_then(|r| r.id.as_deref()) != Some(id)
        {
            let mut matching = self
                .foreign
                .values_mut()
                .filter(|child| child.modern.as_ref().and_then(|r| r.id.as_deref()) == Some(id));
            if let Some(child) = matching.next() {
                if matching.next().is_some() {
                    // No unique thread owns these counters or the next baseline.
                    return Ok(None);
                }
                // The heuristic is sufficient to suppress a duplicate count.
                // A threadless hint cannot price a foreign request.
                return child
                    .snapshot(namespace, row, payload)
                    .map(|item| item.filter(|(_, _, covered)| !*covered));
            }
        }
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
        // A response ID identifies the request, but cannot tell us which
        // part of the first cumulative counter belongs to the child.
        if inherited || (establishing_baseline && last.is_none()) {
            return Ok(None);
        }
        let time = event_time(&row.timestamp, &payload.timestamp)?;
        let covered = response.as_ref().is_some_and(|response| {
            // A matching response ID is stronger evidence than the enclosing
            // log's thread. Only apply the thread guard to heuristic matching.
            if response_id.is_none()
                && let (Some(origin), Some(snapshot)) = (
                    response.thread.as_deref(),
                    text(&payload.thread_id).or(self.thread.as_deref()),
                )
                && origin != snapshot
            {
                return false;
            }
            response.covers(
                response_id,
                usage,
                cumulative,
                anchored_delta,
                time.timestamp_millis(),
            )
        });
        let model = text(&info.model)
            .or_else(|| text(&info.model_name))
            .or_else(|| text(&payload.model))
            .or_else(|| text(&row.model));
        let implicit = text(&payload.thread_id).is_none();
        let evidence = info
            .last_token_usage
            .filter(|_| {
                response_id.is_some()
                    && model.is_some_and(|m| !m.eq_ignore_ascii_case("unknown"))
                    && self.thread.is_some()
                    && !(implicit && (self.missing_thread || self.ambiguous_fork))
                    && usage.input.is_some()
                    && usage.output.is_some()
                    && text(&payload.response_id)
                        .zip(text(&info.response_id))
                        .is_none_or(|(a, b)| a == b)
            })
            .map(|raw| basis(ModelSource::Snapshot { implicit }, time, raw));
        if covered {
            if evidence.is_none() {
                return Ok(None);
            }
        } else if let Some(name) = model.filter(|name| !name.eq_ignore_ascii_case("unknown")) {
            if self.before_snapshot.as_ref().map(|s| s.id.as_str()) != response_id {
                self.before_snapshot = response_id.map(|id| SnapshotContext {
                    id: id.to_owned(),
                    model: self.model.take(),
                });
            }
            self.model = Some(name.to_owned());
        }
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
        Ok(Some((
            UsageEvent {
                source: Source::Codex,
                key,
                timestamp: time.timestamp(),
                model: crate::pricing::model_with_vendor(
                    if covered {
                        model
                    } else {
                        self.model.as_deref()
                    },
                    if payload.model_provider.is_some() {
                        provider_default(payload)
                    } else {
                        self.fallback_model.as_deref()
                    },
                ),
                tokens: usage,
                recorded_cost: None,
                revision: None,
            },
            evidence,
            covered,
        )))
    }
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

fn snapshot_source(raw: Option<&RawValue>) -> Option<&str> {
    decode::<RateLimitSource>(raw)
        .ok()
        .flatten()?
        .limit_id
        .filter(|source| !source.is_empty() && source.len() <= SNAPSHOT_SOURCE_NAME_LIMIT)
}

fn tokens(raw: &RawValue) -> Result<Tokens, ParseError> {
    let (mut usage, counts) = raw_counts(raw)?;
    usage.total = usage.total.or(sum_known(&[usage.input, usage.output])?);
    usage.cache_read = count(counts.cached_input_tokens)?.or(usage.cache_read);
    usage.cache_write = count(counts.cache_write_input_tokens)?.or(usage.cache_write);
    Ok(usage)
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
