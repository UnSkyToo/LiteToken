use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Batch, LegacySnapshot, READ_BUFFER, ScanError, date_time, disjoint_tokens, home, lines,
    read_line, usable_model,
};
use crate::domain::{Source, UsageEvent};
use crate::ingestion::scoped_key;

pub(super) fn roots() -> Vec<PathBuf> {
    home()
        .map(|home| {
            ["antigravity-cli", "antigravity", "antigravity-acp"]
                .into_iter()
                .map(|product| home.join(".gemini").join(product).join("brain"))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Step<'a> {
    #[serde(rename = "type")]
    kind: String,
    status: String,
    step_index: Option<u64>,
    session_id: String,
    created_at: String,
    model: String,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(deserialize_with = "super::cache_read")]
    cache_read_tokens: Option<u64>,
    cache_write_tokens: u64,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct ModelContext {
    switches: BTreeMap<u64, String>,
    last_response: Option<u64>,
}

pub(super) struct Session<'a> {
    folder: Option<&'a str>,
    file: &'a str,
    legacy: Option<(&'a str, LegacySnapshot)>,
}

pub(super) fn folder_session(path: &Path) -> Option<&str> {
    let system = path.parent()?.parent()?;
    // The old importer compared the directory name exactly. Treating new
    // spellings as a session would strand the corresponding legacy keys.
    if system.file_name()? != ".system_generated" {
        return None;
    }
    system.parent()?.file_name()?.to_str()
}

impl<'a> Session<'a> {
    pub(super) fn new(
        path: &'a Path,
        file: &'a str,
        folder: Option<&'a str>,
        legacy: Option<LegacySnapshot>,
    ) -> Self {
        Self {
            folder,
            file,
            legacy: path.file_stem().and_then(|name| name.to_str()).zip(legacy),
        }
    }
}

pub(super) fn transcript(
    reader: &mut impl BufRead,
    length: u64,
    offset: u64,
    revision: i64,
    session: Session<'_>,
    models: &mut ModelContext,
    batch: &mut Batch<'_>,
) -> Result<u64, ScanError> {
    lines(reader, length, offset, batch, |line, end, batch| {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let Ok(row) = serde_json::from_slice::<Step<'_>>(line) else {
            batch.skip();
            return Ok(());
        };
        if row.kind != "PLANNER_RESPONSE" || row.status != "DONE" {
            return Ok(());
        }
        if row.input_tokens.unwrap_or_default() == 0
            && row.output_tokens.unwrap_or_default() == 0
            && row.cache_read_tokens.unwrap_or_default() == 0
            && row.cache_write_tokens == 0
        {
            return Ok(());
        }
        let identity = row.step_index.zip(date_time(&row.created_at));
        let tokens = disjoint_tokens(
            row.input_tokens,
            row.output_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        );
        let (Some((step, timestamp)), Some(tokens)) = (identity, tokens) else {
            batch.skip();
            return Ok(());
        };
        let id = (!row.session_id.is_empty())
            .then_some(row.session_id.as_str())
            .or(session.folder);
        let model = usable_model(&row.model).map(model_id).or_else(|| {
            models
                .switches
                .range(..=step)
                .next_back()
                .map(|(_, model)| model.clone())
        });
        models.last_response = Some(models.last_response.map_or(step, |last| last.max(step)));
        let step = step.to_string();
        let event = UsageEvent {
            source: Source::Antigravity,
            key: match id {
                Some(id) => scoped_key("step", id, &step),
                None => scoped_key("file-step", session.file, &step),
            },
            timestamp,
            model,
            tokens,
            recorded_cost: None,
            revision: Some(revision),
        };
        if id.is_none()
            && let Some((stem, prior)) = session.legacy
            && end <= prior.end
        {
            batch.transaction.retire_legacy_step(
                &scoped_key("step", stem, &step),
                prior.revision,
                prior.incremental,
                &event,
            )?;
        }
        batch
            .transaction
            .record_step_session(&event, &row.session_id)?;
        batch.push(event)
    })
}

impl ModelContext {
    pub(super) fn read_changes(
        &mut self,
        file: &mut File,
        length: u64,
        mut offset: u64,
    ) -> Result<bool, ScanError> {
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::with_capacity(READ_BUFFER, file.take(length - offset));
        let mut line = Vec::with_capacity(4096);
        let mut revised_history = false;
        while let Some((bytes, oversized)) = read_line(&mut reader, &mut line, length - offset)? {
            if !oversized {
                let line = if offset == 0 {
                    line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&line)
                } else {
                    &line
                };
                if let Ok(row) = serde_json::from_slice::<Step<'_>>(line)
                    && row.kind == "USER_INPUT"
                    && let (Some(step), Some(raw)) = (row.step_index, row.content)
                    && let Ok(content) = serde_json::from_str::<String>(raw.get())
                    && let Some(model) = settings_model(&content)
                {
                    let model = model_id(model);
                    // A late switch can precede a committed response by step number.
                    revised_history |= self.last_response.is_some_and(|last| step <= last)
                        && self.switches.get(&step) != Some(&model);
                    self.switches.insert(step, model);
                }
            }
            offset += bytes;
        }
        Ok(revised_history)
    }
}

fn settings_model(content: &str) -> Option<&str> {
    let (_, tail) = content.split_once("</USER_REQUEST>")?;
    let (_, settings) = tail.split_once("<USER_SETTINGS_CHANGE>")?;
    let (settings, _) = settings.split_once("</USER_SETTINGS_CHANGE>")?;
    let (_, setting) = settings.split_once("changed setting `Model Selection` from ")?;
    let (_, model) = setting.split_once(" to ")?;
    let model = model.lines().next()?.trim().trim_matches(['`', '.']).trim();
    let model = model.split_once(". ").map_or(model, |(name, _)| name);
    (model.len() <= 100).then(|| usable_model(model)).flatten()
}

fn model_id(display: &str) -> String {
    let display = display.trim();
    if !display.contains(' ') {
        return display.to_owned();
    }
    display
        .to_ascii_lowercase()
        .replace(['(', ')'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}
