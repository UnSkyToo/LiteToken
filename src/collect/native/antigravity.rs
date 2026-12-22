mod summaries;
pub(in crate::collect) use summaries::labels;
pub(super) use summaries::workspaces;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Batch, Fingerprint, LegacySnapshot, READ_BUFFER, ScanError, SnapshotReader, UsageBatch,
    date_time, disjoint_tokens, home, lines, read_line, usable_model,
};
use crate::domain::{Source, Tokens, UsageEvent, fingerprint};
use crate::ingestion::scoped_key;

const PRODUCTS: [&str; 4] = [
    "antigravity-cli",
    "antigravity",
    "antigravity-acp",
    "antigravity-ide",
];

pub(super) fn roots() -> Vec<PathBuf> {
    home()
        .map(|home| {
            PRODUCTS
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

impl Step<'_> {
    fn counted_response(&self) -> bool {
        self.kind == "PLANNER_RESPONSE"
            && self.status == "DONE"
            && (self.input_tokens.unwrap_or_default() != 0
                || self.output_tokens.unwrap_or_default() != 0
                || self.cache_read_tokens.unwrap_or_default() != 0
                || self.cache_write_tokens != 0)
    }

    fn usage(&self) -> Option<(u64, i64, Tokens)> {
        Some((
            self.step_index?,
            date_time(&self.created_at)?,
            disjoint_tokens(
                self.input_tokens,
                self.output_tokens,
                self.cache_read_tokens,
                self.cache_write_tokens,
            )?,
        ))
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct ModelContext {
    switches: BTreeMap<u64, String>,
    // Older checkpoints put even explicitly scoped switches into the
    // file-wide map. Replay those files once to recover their scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sessions: Option<BTreeMap<String, BTreeMap<u64, String>>>,
    last_response: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inferred_through: Option<BTreeMap<String, u64>>,
    #[serde(default)]
    layout_checked: bool,
}

pub(super) struct Session<'a> {
    folder: Option<&'a str>,
    conversation: Option<&'a str>,
    file: &'a str,
    legacy: Option<(&'a str, LegacySnapshot)>,
    model_prefix: Option<(u64, i64, ModelContext)>,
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

// The broad legacy scope above also matches arbitrary exports. Only the
// documented brain/<conversationId> layout with a UUID identifies a session.
// A move must never relabel a file whose original deduplication scope differs.
fn conversation_id<'a>(path: &Path, folder: Option<&'a str>) -> Option<&'a str> {
    let id = folder?;
    let brain = path.ancestors().nth(4)?;
    let product = brain.parent()?.file_name()?.to_str()?;
    (PRODUCTS.contains(&product)
        && brain.file_name()? == "brain"
        && path.ends_with(".system_generated/logs/transcript_full.jsonl")
        && folder_session(path) == Some(id)
        && id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        }))
    .then_some(id)
}

impl<'a> Session<'a> {
    pub(super) fn new(
        path: &'a Path,
        file: &'a str,
        folder: Option<&'a str>,
        legacy: Option<LegacySnapshot>,
        model_prefix: Option<(u64, i64, ModelContext)>,
    ) -> Self {
        Self {
            folder,
            conversation: conversation_id(path, folder),
            file,
            legacy: path.file_stem().and_then(|name| name.to_str()).zip(legacy),
            model_prefix,
        }
    }
}

// Only anonymous steps gain new evidence from the product layout. Recheck
// the bytes used here, so a concurrent rewrite rolls back this batch too.
pub(super) fn backfill_layout(
    file: &mut File,
    prefix: Fingerprint,
    folder: &str,
    transaction: &UsageBatch<'_>,
) -> Result<(), ScanError> {
    let session_key = fingerprint(Source::Antigravity, "session", folder);
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(
        READ_BUFFER,
        SnapshotReader {
            input: file.take(prefix.length()),
            fingerprint: Fingerprint::default(),
        },
    );
    let mut offset = 0;
    let mut line = Vec::with_capacity(4096);
    while let Some((bytes, oversized)) =
        read_line(&mut reader, &mut line, prefix.length() - offset)?
    {
        let row = if offset == 0 {
            line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&line)
        } else {
            &line
        };
        if !oversized
            && let Ok(row) = serde_json::from_slice::<Step<'_>>(row)
            && row.session_id.is_empty()
            && row.counted_response()
            && let Some((step, _, _)) = row.usage()
        {
            let key = scoped_key("step", folder, &step.to_string());
            transaction.backfill_step_session(&key, &session_key)?;
        }
        offset += bytes;
    }
    if offset != prefix.length() || reader.into_inner().fingerprint != prefix {
        return Err(ScanError::File);
    }
    Ok(())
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
    models.layout_checked = session.conversation.is_some();
    if offset == 0 {
        models.inferred_through = Some(BTreeMap::new());
        models.last_response = None;
    }
    lines(reader, length, offset, batch, |line, end, batch| {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let Ok(row) = serde_json::from_slice::<Step<'_>>(line) else {
            batch.skip();
            return Ok(());
        };
        if !row.counted_response() {
            return Ok(());
        }
        let Some((step, timestamp, tokens)) = row.usage() else {
            batch.skip();
            return Ok(());
        };
        let id = (!row.session_id.is_empty())
            .then_some(row.session_id.as_str())
            .or(session.folder);
        let explicit = usable_model(&row.model).map(model_id);
        let model = explicit.clone().or_else(|| models.at(id, step));
        if explicit.is_none() {
            models.last_response = Some(models.last_response.map_or(step, |last| last.max(step)));
            if let Some(through) = &mut models.inferred_through {
                let last = through
                    .entry(id.unwrap_or_default().to_owned())
                    .or_default();
                *last = (*last).max(step);
            }
        }
        let number = step.to_string();
        let event = UsageEvent {
            source: Source::Antigravity,
            key: match id {
                Some(id) => scoped_key("step", id, &number),
                None => scoped_key("file-step", session.file, &number),
            },
            timestamp,
            model,
            tokens,
            recorded_cost: None,
            revision: Some(revision),
        };
        if let Some((limit, old_revision, context)) = &session.model_prefix
            && end <= *limit
        {
            let prior = context.at(id, step);
            if explicit.is_none() && prior != event.model {
                batch.pending_changes += batch.transaction.revise_step_model(
                    &batch.key,
                    &event,
                    *old_revision,
                    prior.as_deref(),
                )?;
            }
            if row.session_id.is_empty()
                && let Some(conversation) = session.conversation
            {
                batch.transaction.backfill_step_session(
                    &event.key,
                    &fingerprint(Source::Antigravity, "session", conversation),
                )?;
            }
            return Ok(());
        }
        if id.is_none()
            && let Some((stem, prior)) = session.legacy
            && end <= prior.end
        {
            batch.transaction.retire_legacy_step(
                &scoped_key("step", stem, &number),
                prior.revision,
                prior.incremental,
                &event,
            )?;
        }
        let session_id = if row.session_id.is_empty() {
            session.conversation.unwrap_or_default()
        } else {
            &row.session_id
        };
        batch.transaction.record_step_session(&event, session_id)?;
        batch.push(event)
    })
}

impl ModelContext {
    pub(super) fn needs_layout(&self, path: &Path, folder: Option<&str>) -> bool {
        !self.layout_checked && conversation_id(path, folder).is_some()
    }

    pub(super) fn needs_model_replay(&self) -> bool {
        self.sessions.is_none() && !self.switches.is_empty()
    }

    fn at(&self, id: Option<&str>, step: u64) -> Option<String> {
        let scoped = id
            .and_then(|id| self.sessions.as_ref()?.get(id))
            .and_then(|switches| switches.range(..=step).next_back());
        self.switches
            .range(..=step)
            .next_back()
            .into_iter()
            .chain(scoped)
            .max_by_key(|(step, _)| *step)
            .map(|(_, model)| model.clone())
    }

    pub(super) fn read_changes(
        &mut self,
        file: &mut File,
        length: u64,
        mut offset: u64,
        previous: &mut Option<(u64, i64, Self)>,
        revision: Option<i64>,
    ) -> Result<bool, ScanError> {
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::with_capacity(READ_BUFFER, file.take(length - offset));
        let mut line = Vec::with_capacity(4096);
        let prefix = offset;
        let mut before = None;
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
                    let last = match &self.inferred_through {
                        Some(sessions) if !row.session_id.is_empty() => {
                            sessions.get(&row.session_id).copied()
                        }
                        _ => self.last_response,
                    };
                    if prefix > 0 && before.is_none() && previous.is_none() {
                        before = Some(self.clone());
                    }
                    let sessions = self.sessions.get_or_insert_with(BTreeMap::new);
                    let switches = if row.session_id.is_empty() {
                        &mut self.switches
                    } else {
                        sessions.entry(row.session_id).or_default()
                    };
                    // A late switch can precede a committed response by step number.
                    if last.is_some_and(|last| step <= last)
                        && switches.get(&step) != Some(&model)
                        && let Some(before) = before.take()
                        && previous.is_none()
                    {
                        *previous = Some((prefix, revision.ok_or(ScanError::File)?, before));
                    }
                    switches.insert(step, model);
                }
            }
            offset += bytes;
        }
        Ok(previous.is_some())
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
