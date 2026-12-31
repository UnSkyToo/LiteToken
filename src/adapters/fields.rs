//! Stateless decoders. Each source still selects its own missing-field semantics.
use super::{ParseError, UsageCounters};
use crate::domain::Tokens;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;

pub(super) fn text(field: &Option<String>) -> Option<&str> {
    field
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn json_error(error: serde_json::Error) -> ParseError {
    if error.is_data() {
        ParseError::Record
    } else {
        ParseError::Json
    }
}

pub(super) fn decode<'a, T: Deserialize<'a>>(
    raw: Option<&'a RawValue>,
) -> Result<Option<T>, ParseError> {
    raw.map(|raw| {
        if !raw.get().starts_with('{') {
            return Err(ParseError::Record);
        }
        serde_json::from_str(raw.get()).map_err(json_error)
    })
    .transpose()
}

pub(super) fn count(value: Option<i64>) -> Result<Option<u64>, ParseError> {
    value
        .map(|value| u64::try_from(value).map_err(|_| ParseError::Tokens))
        .transpose()
}

pub(super) fn raw_counts(raw: &RawValue) -> Result<(Tokens, UsageCounters), ParseError> {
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

pub(super) fn sum_known(values: &[Option<u64>]) -> Result<Option<u64>, ParseError> {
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

pub(super) fn event_time(
    row: &Option<String>,
    payload: &Option<String>,
) -> Result<DateTime<Utc>, ParseError> {
    text(row)
        .or_else(|| text(payload))
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|time| time.to_utc())
        .ok_or(ParseError::Timestamp)
}

pub(crate) fn date_time(ts: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|ts| ts.timestamp())
}

pub(crate) fn usable_model(model: &str) -> Option<&str> {
    let model = model.trim();
    (!model.is_empty() && !model.eq_ignore_ascii_case("unknown")).then_some(model)
}

// Absence is distinct from a measured zero. Keep rejecting malformed
// present fields (including null) as the former u64 decoder did.
pub(crate) fn cache_read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

pub(crate) fn disjoint_tokens(
    fresh: Option<u64>,
    output: Option<u64>,
    read: Option<u64>,
    write: u64,
) -> Option<Tokens> {
    let input = match fresh {
        Some(fresh) => Some(
            fresh
                .checked_add(read.unwrap_or_default())?
                .checked_add(write)?,
        ),
        None => None,
    };
    let total = match (input, output) {
        (Some(input), Some(output)) => Some(input.checked_add(output)?),
        _ => None,
    };
    Some(Tokens {
        input,
        output,
        total,
        cache_read: read,
        cache_write: Some(write),
        ..Tokens::default()
    })
}
