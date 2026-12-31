//! OpenCode message decoding shared by database and JSON imports.
use super::{
    Attribution, Batch, BufRead, MAX_INSPECTION_BYTES, MAX_MESSAGE_BYTES, ParseError, Path, Read,
    ScanError, Source, Tokens, UsageEvent, directories, disjoint_tokens, fingerprint, scoped_key,
    usable_model,
};
use crate::adapters::opencode::{Observation, Provenance, ZeroRoute};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;

// Check a complete JSON document, not a prefix or a substring in user content.
// serde skips unrelated strings and arrays without retaining their contents.
#[derive(Deserialize)]
struct MessageMetadata {
    role: Option<String>,
    #[serde(alias = "usage")]
    tokens: Option<IgnoredAny>,
    cost: Option<IgnoredAny>,
    message: Option<Box<MessageMetadata>>,
}

pub(super) fn non_usage_message(reader: impl Read, length: u64) -> bool {
    if length > MAX_INSPECTION_BYTES {
        return false;
    }
    let Ok(outer) = serde_json::from_reader::<_, MessageMetadata>(reader) else {
        return false;
    };
    let value = outer.message.as_deref().unwrap_or(&outer);
    value.role.as_deref() == Some("user")
        && outer.role.as_deref().is_none_or(|r| r == "user")
        && value.message.is_none()
        && outer.tokens.is_none()
        && outer.cost.is_none()
        && value.tokens.is_none()
        && value.cost.is_none()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Clock {
    created: Option<i64>,
    completed: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Cache {
    #[serde(deserialize_with = "crate::collect::native::cache_read")]
    read: Option<u64>,
    write: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Usage {
    input: Option<u64>,
    output: Option<u64>,
    reasoning: u64,
    cache: Cache,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Message<'a> {
    #[serde(borrow)]
    message: Option<Box<Message<'a>>>,
    id: Option<String>,
    #[serde(rename = "sessionID", alias = "session_id")]
    session: Option<String>,
    role: String,
    status: String,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    #[serde(rename = "providerID", alias = "providerId")]
    provider_id: Option<String>,
    #[serde(borrow)]
    model: Option<&'a RawValue>,
    time: Clock,
    tokens: Option<Usage>,
    #[serde(borrow)]
    cost: Option<&'a RawValue>,
}

impl Message<'_> {
    fn consistent_with(&self, session: &str, id: &str) -> bool {
        self.session.as_deref().is_none_or(|s| s == session)
            && self.id.as_deref().is_none_or(|i| i == id)
    }

    // Session and message columns are authoritative for SQLite. A copied
    // payload identifying another message cannot establish this one's cwd.
    pub(super) fn v1_attribution(&self, data: &[u8], session: &str, id: &str) -> Attribution {
        let mut attribution = Attribution::session(Source::OpenCode, session);
        if attribution.session.is_some()
            && !id.trim().is_empty()
            && self.consistent_with(session, id)
            && self
                .message
                .as_ref()
                .is_none_or(|m| m.consistent_with(session, id))
            && let Some(cwd) = directories::cwd(data)
        {
            attribution.directory = Some(fingerprint(Source::OpenCode, "directory", &cwd));
        }
        attribution
    }

    pub(super) fn event(
        &self,
        kind: Option<&str>,
        session: &str,
        id: &str,
        created: i64,
        updated: i64,
        from_db: bool,
    ) -> Result<Option<Observation>, ParseError> {
        let value = self.message.as_deref().unwrap_or(self);
        let complete = match kind {
            Some("compaction") => matches!(value.status.as_str(), "completed" | "failed"),
            Some("assistant") => value.time.completed.is_some(),
            None => value.role == "assistant" && value.time.completed.is_some(),
            _ => false,
        };
        if !complete {
            return Ok(None);
        }
        if session.trim().is_empty() || id.trim().is_empty() {
            return Err(ParseError::Record);
        }
        let usage = value.tokens.as_ref();
        let tokens = if let Some(usage) = usage {
            let output = match usage.output {
                Some(output) => Some(
                    output
                        .checked_add(usage.reasoning)
                        .ok_or(ParseError::Tokens)?,
                ),
                None => None,
            };
            disjoint_tokens(usage.input, output, usage.cache.read, usage.cache.write)
                .ok_or(ParseError::Tokens)?
        } else {
            Tokens::default()
        };
        let millis = value
            .time
            .created
            .filter(|time| *time > 0)
            .unwrap_or(created);
        if millis <= 0 || chrono::DateTime::from_timestamp_millis(millis).is_none() {
            return Err(ParseError::Timestamp);
        }
        let revision = if from_db {
            updated
                .max(value.time.completed.unwrap_or(0))
                .saturating_mul(1_000)
                .saturating_add(1)
        } else {
            value.time.completed.unwrap_or(millis).saturating_mul(1_000)
        };
        let identity = value.model.and_then(model_identifier);
        let name = value
            .model_id
            .as_deref()
            .and_then(usable_model)
            .or_else(|| identity.as_ref().and_then(|model| usable_model(&model.id)));
        let provider = value.provider_id.as_deref().or_else(|| {
            let nested = identity.as_ref()?;
            (name == usable_model(&nested.id))
                .then_some(nested.provider_id.as_deref())
                .flatten()
        });
        let mut model = crate::pricing::model_with_vendor(
            name,
            provider.and_then(crate::pricing::provider_default),
        );
        // Console-specific IDs use a separate, exact price table.
        if provider == Some("opencode")
            && let Some(id) = model.as_mut()
            && crate::pricing::opencode_console_rates(id).is_some()
        {
            id.insert_str(0, "opencode/");
        }
        // Zero is often a placeholder. Verify the exact free route instead
        // of inferring one from a suffix or from a missing cost.
        let listed = matches!(
            name,
            Some(
                "big-pickle"
                    | "mimo-v2-pro-free"
                    | "muse-ember-1.1-free"
                    | "tidepool-alpha-free"
                    | "iceman-free"
                    | "deepseek-v4.1-flash-free"
                    | "flint-v1.1-free"
                    | "hy4-flash-free"
                    | "mimo-v2.6-flash-free"
                    | "nemotron-3.5-lightning-free"
                    | "nemotron-3.5-super-vl-free"
                    | "subq-savant-1.4-free"
                    | "jev-1.13-free"
            )
        );
        let recorded_cost = value
            .cost
            .and_then(|value| cost_units(value.get()))
            .filter(|amount| *amount != 0 || (listed && provider == Some("opencode")));
        if usage.is_none_or(|usage| {
            usage.input.unwrap_or_default() == 0
                && usage.output.unwrap_or_default() == 0
                && usage.reasoning == 0
                && usage.cache.read.unwrap_or_default() == 0
                && usage.cache.write == 0
        }) && !recorded_cost.is_some_and(|amount| amount > 0)
        {
            return Ok(None);
        }
        let event = UsageEvent {
            source: Source::OpenCode,
            key: scoped_key("message", session, id),
            timestamp: millis / 1_000,
            model,
            tokens,
            recorded_cost,
            revision: Some(revision),
        };
        let provenance = Provenance {
            reference: name.is_none() && event.model.is_some(),
            secondary: None,
            zero_route: if recorded_cost == Some(0) {
                ZeroRoute::Free
            } else if provider.is_none_or(|p| p == "opencode") && (listed || name.is_none()) {
                ZeroRoute::Compatible
            } else if provider.is_some_and(|p| p != "opencode") && (listed || event.model.is_none())
            {
                // Distinct explicit model IDs already conflict. Keep the
                // channel exclusion where normalization could hide it.
                ZeroRoute::Foreign
            } else {
                ZeroRoute::Unspecified
            },
        };
        Ok(Some(Observation {
            event,
            rank_only_cost: false,
            provenance,
            unverified_model: false,
            layout: if !from_db {
                0
            } else if kind.is_none() {
                1
            } else {
                2
            },
            attribution: Attribution::default(),
        }))
    }
}

#[derive(Deserialize)]
struct Identity {
    #[serde(default)]
    id: String,
    #[serde(rename = "providerID", alias = "providerId")]
    provider_id: Option<String>,
}

fn model_identifier(raw: &RawValue) -> Option<Identity> {
    if raw.get().starts_with('"') {
        Some(Identity {
            id: serde_json::from_str(raw.get()).ok()?,
            provider_id: None,
        })
    } else {
        serde_json::from_str(raw.get()).ok()
    }
}

// OpenCode JSON files contain one message. Bound both ingestion and display lookups.
pub(super) fn json_data(reader: impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    reader
        .take((MAX_MESSAGE_BYTES + 1) as u64)
        .read_to_end(&mut data)?;
    Ok((data.len() <= MAX_MESSAGE_BYTES).then_some(data))
}

pub(in crate::collect::native) fn json_message(
    reader: &mut impl BufRead,
    length: u64,
    path: &Path,
    batch: &mut Batch<'_>,
) -> Result<bool, ScanError> {
    if length > MAX_MESSAGE_BYTES as u64 {
        if !non_usage_message(reader, length) {
            batch.skip();
            return Ok(false);
        }
        return Ok(true);
    }
    let Some(data) = json_data(reader)? else {
        batch.skip();
        return Ok(true);
    };
    let Ok(message) = serde_json::from_slice::<Message<'_>>(&data) else {
        batch.skip();
        return Ok(false);
    };
    let value = message.message.as_deref().unwrap_or(&message);
    let id = value
        .id
        .as_deref()
        .or_else(|| path.file_stem()?.to_str())
        .unwrap_or("");
    let session = value
        .session
        .as_deref()
        .or_else(|| path.parent()?.file_name()?.to_str())
        .unwrap_or("");
    let Ok(event) = message.event(None, session, id, 0, 0, false) else {
        batch.skip();
        return Ok(false);
    };
    if let Some(mut record) = event {
        // Keep filename fallbacks for the existing usage key only. Moving
        // an anonymous file must not give it a different session or cwd.
        if value.session.is_some()
            && value.id.is_some()
            && !id.trim().is_empty()
            && message.consistent_with(session, id)
        {
            record.attribution = message.v1_attribution(&data, session, id);
        }
        batch.json_message = Some(record);
    }
    Ok(true)
}

fn cost_units(raw: &str) -> Option<u128> {
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (raw, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty()
        || whole
            .bytes()
            .chain(fraction.bytes())
            .any(|ch| !ch.is_ascii_digit())
    {
        return None;
    }
    let digits: u128 = format!("{whole}{fraction}").parse().ok()?;
    let scale = 12_i32
        .checked_add(exponent)?
        .checked_sub(i32::try_from(fraction.len()).ok()?)?;
    if digits == 0 {
        return Some(0);
    }
    if scale >= 0 {
        digits.checked_mul(10_u128.checked_pow(scale as u32)?)
    } else {
        let power = scale.unsigned_abs();
        if power > 38 {
            return Some(0);
        }
        let divisor = 10_u128.checked_pow(power)?;
        Some(digits / divisor + u128::from(digits % divisor >= divisor / 2))
    }
}
