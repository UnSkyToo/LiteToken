use std::fmt;
use std::io::{BufRead, Read};
use std::path::PathBuf;

use serde::{
    Deserialize,
    de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;

use super::{
    Batch, ScanError, date_time, disjoint_tokens, home, lines, nonempty_env, usable_model,
};
use crate::domain::{Source, UsageEvent};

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
    cached: u64,
    thoughts: u64,
    tool: u64,
}

impl Usage {
    fn tokens(&self) -> Option<crate::domain::Tokens> {
        // The prompt count includes cache hits. Tool-use prompts and thinking
        // are separate fields in GenerateContent usage metadata.
        let fresh = match self.input {
            Some(input) => Some(input.checked_sub(self.cached)?.checked_add(self.tool)?),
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
    model: String,
    tokens: Option<Usage>,
    #[serde(rename = "$set")]
    checkpoint: Option<Box<RawValue>>,
}

impl Message {
    fn emit(&self, revision: i64, batch: &mut Batch<'_>) -> Result<(), ScanError> {
        let Some(usage) = &self.tokens else {
            return Ok(());
        };
        if self.kind != "gemini" {
            return Ok(());
        }
        if usage.input.unwrap_or_default() == 0
            && usage.output.unwrap_or_default() == 0
            && usage.cached == 0
            && usage.thoughts == 0
            && usage.tool == 0
        {
            return Ok(());
        }
        let Some(timestamp) = date_time(&self.timestamp) else {
            batch.skip();
            return Ok(());
        };
        if self.id.is_empty() {
            batch.skip();
            return Ok(());
        }
        let Some(tokens) = usage.tokens() else {
            batch.skip();
            return Ok(());
        };
        let model = usable_model(self.model.strip_prefix("models/").unwrap_or(&self.model))
            .map(str::to_owned);
        batch.push(UsageEvent {
            source: Source::Gemini,
            key: format!("message:{}", self.id),
            timestamp,
            model,
            tokens,
            recorded_cost: None,
            revision: Some(revision),
        })
    }
}

pub(super) fn append_log(
    reader: &mut impl BufRead,
    length: u64,
    offset: u64,
    revision: i64,
    batch: &mut Batch<'_>,
) -> Result<u64, ScanError> {
    lines(reader, length, offset, batch, |line, batch| {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let Ok(message) = serde_json::from_slice::<Message>(line) else {
            batch.skip();
            return Ok(());
        };
        if let Some(checkpoint) = message.checkpoint {
            document(checkpoint.get().as_bytes(), revision, batch)?;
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
    let mut error = None;
    let mut parser = serde_json::Deserializer::from_reader(reader);
    let complete = Session {
        batch,
        revision,
        error: &mut error,
    }
    .deserialize(&mut parser)
    .and_then(|()| parser.end())
    .is_ok();
    if let Some(error) = error {
        return Err(error);
    }
    if !complete {
        batch.skip();
    }
    Ok(complete)
}

struct Session<'a, 'db> {
    batch: &'a mut Batch<'db>,
    revision: i64,
    error: &'a mut Option<ScanError>,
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
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key == "messages" {
                map.next_value_seed(Messages(Session {
                    batch: self.batch,
                    revision: self.revision,
                    error: self.error,
                }))?;
            } else {
                map.next_value::<IgnoredAny>()?;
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
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(message) = seq.next_element::<Message>()? {
            if let Err(error) = message.emit(self.0.revision, self.0.batch) {
                *self.0.error = Some(error);
                return Err(A::Error::custom("failed to save usage"));
            }
        }
        Ok(())
    }
}
