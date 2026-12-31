use serde::{Deserialize, Serialize};

use super::{
    LogLine, LogPayload, ParseError, Parser, count, decode, event_time, raw_counts, sum_known, text,
};
use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::{
    Attribution, Evidence, IngestEvent, counter_values, has_usage, monotonic_merge, scoped_key,
};

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
enum TitleRecord {
    CustomTitle {
        session_id: String,
        custom_title: String,
    },
    AiTitle {
        session_id: String,
        ai_title: String,
    },
}

pub(crate) fn session_title(line: &[u8]) -> Option<(String, String, bool)> {
    // Avoid deserializing messages, tool output, summaries and prompts.
    if memchr::memmem::find(line, b"\"aiTitle\"").is_none()
        && memchr::memmem::find(line, b"\"customTitle\"").is_none()
    {
        return None;
    }
    Some(match serde_json::from_slice(line).ok()? {
        TitleRecord::CustomTitle {
            session_id,
            custom_title,
        } => (session_id, custom_title, true),
        TitleRecord::AiTitle {
            session_id,
            ai_title,
        } => (session_id, ai_title, false),
    })
}

// Some Claude Code versions use <sessionId>/custom-title.json for renames.
pub(crate) fn custom_title(id: &str, data: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CustomTitle {
        session_id: Option<String>,
        custom_title: String,
    }
    let record: CustomTitle = serde_json::from_slice(data).ok()?;
    record
        .session_id
        .as_deref()
        .is_none_or(|s| s == id)
        .then_some(record.custom_title)
}

#[derive(Deserialize, Serialize)]
pub(super) struct ClaudeFragment {
    key: String,
    model: Option<String>,
    usage: Tokens,
}

impl Parser {
    pub(super) fn claude(
        &mut self,
        offset: u64,
        row: &LogLine,
        line: &str,
    ) -> Result<Option<IngestEvent>, ParseError> {
        let message: LogPayload = decode(row.message)?.ok_or(ParseError::Record)?;
        let Some(raw) = message.usage else {
            return Ok(None);
        };
        let model = text(&message.model).or_else(|| text(&row.model));
        if model == Some("<synthetic>") {
            return Ok(None);
        }

        let stable_key = text(&message.id)
            .map(|id| format!("message:{id}"))
            .or_else(|| text(&row.request_id).map(|id| format!("request:{id}")))
            .or_else(|| text(&row.uuid).map(|id| format!("entry:{id}")));
        let mut attribution = Attribution::default();
        let key = if let Some(key) = stable_key {
            if let Some(session) = text(&row.session_id) {
                attribution = Attribution::session(Source::Claude, session);
            }
            attribution.directory = super::directory(Source::Claude, line);
            key
        } else {
            let entry = match text(&row.session_id) {
                Some(session) => scoped_key("session", session, &offset.to_string()),
                None => offset.to_string(),
            };
            scoped_key("offset", &self.namespace, &entry)
        };

        // Anthropic's input_tokens is the uncached part. Merge successive fragments
        // before composing input so missing raw components aren't mistaken for zero.
        let (mut usage, counts) = raw_counts(raw)?;
        usage.cache_write_extended = count(
            counts
                .cache_creation
                .and_then(|creation| creation.ephemeral_1h_input_tokens),
        )?;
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
            offset,
            attribution,
            event: UsageEvent {
                source: Source::Claude,
                key,
                timestamp,
                model,
                tokens: normalized,
                recorded_cost: None,
                revision: None,
            },
            evidence: Evidence::Claude(usage),
            prior_event: None,
            enclosing_response: None,
            model_basis: None,
        }))
    }
}

pub(crate) fn normalize_claude_usage(usage: Tokens) -> Result<Tokens, ParseError> {
    let input = sum_known(&[usage.input, usage.cache_read, usage.cache_write])?;
    Ok(Tokens {
        input,
        total: usage.total.or(sum_known(&[input, usage.output])?),
        ..usage
    })
}

/// Raw component evidence for one message in one physical log. A partial
/// fragment may only raise a component. A complete replay can revise it.
pub(crate) struct Observation {
    pub attribution: Attribution,
    pub usage: Tokens,
    pub timestamp: i64,
    pub model: Option<String>,
    pub fragments: i64,
}

impl Observation {
    pub(crate) fn can_revise(&self, previous: &Self) -> bool {
        // A truncated log can end with a zero-valued placeholder. Only a
        // complete set of explicit zero counters can withdraw published usage.
        let raw = self.usage;
        let old = previous.usage;
        let complete = normalize_claude_usage(raw).is_ok_and(|new| {
            (old.total.is_none() || new.total.is_some())
                && [
                    raw.input,
                    raw.output,
                    raw.cache_read,
                    raw.cache_write,
                    raw.cache_write_extended,
                ]
                .into_iter()
                .zip([
                    old.input,
                    old.output,
                    old.cache_read,
                    old.cache_write,
                    old.cache_write_extended,
                ])
                .all(|(new, old)| old.is_none() || new.is_some())
        });
        self.fragments >= previous.fragments
            && complete
            && (!has_usage(previous.usage)
                || has_usage(raw)
                || [raw.input, raw.output, raw.cache_read, raw.cache_write]
                    .into_iter()
                    .all(|count| count == Some(0)))
    }

    pub(crate) fn merge(&mut self, previous: Self) {
        self.attribution.merge(previous.attribution);
        self.usage = monotonic_merge(previous.usage, self.usage);
        self.model = previous.model.or(self.model.take());
        self.timestamp = previous.timestamp.min(self.timestamp);
    }
}
