use std::fmt;
use std::io::{BufRead, Read};
use std::path::PathBuf;

use serde::{
    Deserialize,
    de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;

use super::{
    Batch, ScanError, date_time, disjoint_tokens, home, lines, nonempty_env, usable_model,
};
use crate::domain::{Source, UsageEvent};

mod metadata;
use metadata::Metadata;
pub(super) use metadata::Scope;
pub(in crate::collect) use metadata::labels;
#[cfg(test)]
mod tests;

pub(super) fn roots() -> Vec<PathBuf> {
    nonempty_env("GEMINI_CLI_HOME")
        .or_else(home)
        .map(|home| home.join(".gemini").join("tmp"))
        .into_iter()
        .collect()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Usage {
    input: Option<u64>,
    output: Option<u64>,
    #[serde(deserialize_with = "super::cache_read")]
    cached: Option<u64>,
    thoughts: u64,
    tool: u64,
}

impl Usage {
    fn tokens(&self) -> Option<crate::domain::Tokens> {
        // The prompt count includes cache hits. Tool-use prompts and thinking
        // are separate fields in GenerateContent usage metadata.
        let fresh = match self.input {
            Some(input) => Some(
                input
                    .checked_sub(self.cached.unwrap_or_default())?
                    .checked_add(self.tool)?,
            ),
            None => None,
        };
        let output = match self.output {
            Some(output) => Some(output.checked_add(self.thoughts)?),
            None => None,
        };
        disjoint_tokens(fresh, output, self.cached, 0)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Message {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    timestamp: String,
    model: Option<String>,
    tokens: Option<Usage>,
    #[serde(rename = "$set")]
    checkpoint: Option<Box<RawValue>>,
}

impl Message {
    // Irrelevant messages are valid checkpoint members. A malformed usage
    // record invalidates the checkpoint before any of its rows are staged.
    fn event(&self, revision: i64) -> Result<Option<UsageEvent>, &'static str> {
        let Some(usage) = &self.tokens else {
            return Ok(None);
        };
        if self.kind != "gemini" {
            return Ok(None);
        }
        if usage.input.unwrap_or_default() == 0
            && usage.output.unwrap_or_default() == 0
            && usage.cached.unwrap_or_default() == 0
            && usage.thoughts == 0
            && usage.tool == 0
        {
            return Ok(None);
        }
        let timestamp = date_time(&self.timestamp).ok_or("invalid time")?;
        if self.id.trim().is_empty() {
            return Err("missing message id");
        }
        let tokens = usage.tokens().ok_or("invalid token counts")?;
        let model = self
            .model
            .as_deref()
            .and_then(|name| usable_model(name.strip_prefix("models/").unwrap_or(name)))
            .map(str::to_owned);
        Ok(Some(UsageEvent {
            source: Source::Gemini,
            key: format!("message:{}", self.id),
            timestamp,
            model,
            tokens,
            recorded_cost: None,
            revision: Some(revision),
        }))
    }

    fn emit(&self, revision: i64, batch: &mut Batch<'_>) -> Result<(), ScanError> {
        match self.event(revision) {
            Ok(Some(event)) => batch.push(event)?,
            Ok(None) => {}
            Err(_) => batch.skip(),
        }
        Ok(())
    }
}

pub(super) fn append_log(
    reader: &mut impl BufRead,
    length: u64,
    offset: u64,
    revision: i64,
    batch: &mut Batch<'_>,
) -> Result<u64, ScanError> {
    lines(reader, length, offset, batch, |line, _, batch| {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let Ok(message) = serde_json::from_slice::<Message>(line) else {
            batch.skip();
            return Ok(());
        };
        if let Some(checkpoint) = message.checkpoint {
            // A checkpoint can be valid JSON with an invalid later message.
            // Validate the bounded line before any part can enter the file's
            // pending projection. Other valid lines are still importable.
            let bytes = checkpoint.get().as_bytes();
            if let Some(meta) = parse_document(bytes, revision, None, true, false)? {
                if message.kind.is_empty() && message.id.is_empty() {
                    batch.gemini.update(&meta);
                }
                parse_document(bytes, revision, Some(batch), true, false)?;
            } else {
                batch.skip();
            }
        } else if message.kind.is_empty() && message.id.is_empty() {
            if let Some(meta) = Metadata::header(line, false) {
                batch.gemini.update(&meta);
            }
        } else {
            message.emit(revision, batch)?;
        }
        Ok(())
    })
}

pub(super) fn document(
    reader: impl Read,
    revision: i64,
    batch: &mut Batch<'_>,
) -> Result<bool, ScanError> {
    if let Some(meta) = parse_document(reader, revision, Some(batch), true, false)? {
        batch.gemini.update(&meta);
        Ok(true)
    } else {
        batch.skip();
        Ok(false)
    }
}

fn parse_document(
    reader: impl Read,
    revision: i64,
    batch: Option<&mut Batch<'_>>,
    messages: bool,
    labels: bool,
) -> Result<Option<Metadata>, ScanError> {
    let mut error = None;
    let mut metadata = Metadata::default();
    let mut parser = serde_json::Deserializer::from_reader(reader);
    let complete = Session {
        batch,
        revision,
        error: &mut error,
        metadata: &mut metadata,
        messages,
        labels,
    }
    .deserialize(&mut parser)
    .and_then(|()| parser.end())
    .is_ok();
    if let Some(error) = error {
        return Err(error);
    }
    Ok(complete.then_some(metadata))
}

struct Session<'a, 'db> {
    batch: Option<&'a mut Batch<'db>>,
    revision: i64,
    error: &'a mut Option<ScanError>,
    metadata: &'a mut Metadata,
    messages: bool,
    labels: bool,
}

impl<'de> DeserializeSeed<'de> for Session<'_, '_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, parser: D) -> Result<(), D::Error> {
        parser.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Session<'_, '_> {
    type Value = ();
    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("a Gemini session")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if self.messages && key == "messages" {
                map.next_value_seed(Messages(Session {
                    batch: self.batch.as_deref_mut(),
                    revision: self.revision,
                    error: self.error,
                    metadata: self.metadata,
                    messages: true,
                    labels: self.labels,
                }))?;
            } else {
                self.metadata.field(&key, &mut map, self.labels)?;
            }
        }
        Ok(())
    }
}

struct Messages<'a, 'db>(Session<'a, 'db>);

impl<'de> DeserializeSeed<'de> for Messages<'_, '_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, parser: D) -> Result<(), D::Error> {
        parser.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Messages<'_, '_> {
    type Value = ();
    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("Gemini messages")
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
        while let Some(message) = seq.next_element::<Message>()? {
            if let Some(batch) = self.0.batch.as_deref_mut() {
                if let Err(error) = message.emit(self.0.revision, batch) {
                    *self.0.error = Some(error);
                    return Err(A::Error::custom("failed to save usage"));
                }
            } else {
                message.event(self.0.revision).map_err(A::Error::custom)?;
            }
        }
        Ok(())
    }
}
