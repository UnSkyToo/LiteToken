use serde::{Deserialize, Serialize};

use super::{
    LogLine, LogPayload, ParseError, Parser, count, decode, event_time, raw_counts, sum_known, text,
};
use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::{Evidence, IngestEvent, counter_values, monotonic_merge, scoped_key};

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
    ) -> Result<Option<IngestEvent>, ParseError> {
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
