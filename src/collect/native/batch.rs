//! Buffer native records, replay the spool in order, and commit the cursor with the writes.
use super::{BATCH_BYTES, BATCH_EVENTS, ScanError, SourceStats, gemini};
use crate::domain::{Cursor, UsageEvent};
use crate::store::{Store, UsageBatch};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub(super) enum Edit {
    Revise(UsageEvent, i64, Option<String>),
    KeepModel(String),
    Backfill(String, String),
    Session(usize, String),
}

#[derive(Default, Serialize, Deserialize)]
struct Chunk {
    events: Vec<UsageEvent>,
    edits: Vec<Edit>,
}
impl Chunk {
    fn publish(
        self,
        tx: &UsageBatch<'_>,
        key: &str,
        gemini: bool,
        models: &mut bool,
    ) -> rusqlite::Result<usize> {
        if gemini {
            tx.stage_gemini(&self.events)?;
            return Ok(0);
        }
        let mut changes = 0;
        for edit in self.edits {
            match edit {
                Edit::Revise(event, revision, prior) => {
                    if !*models {
                        tx.begin_step_models()?;
                        *models = true;
                    }
                    tx.stage_step_model(key, &event, revision, prior.as_deref())?;
                }
                Edit::KeepModel(event) => {
                    if *models {
                        tx.keep_step_model(&event)?;
                    }
                }
                Edit::Backfill(event, session) => tx.backfill_step_session(&event, &session)?,
                Edit::Session(index, id) => tx.record_step_session(
                    self.events
                        .get(index)
                        .ok_or(rusqlite::Error::InvalidQuery)?,
                    &id,
                )?,
            }
        }
        if !self.events.is_empty() {
            // All model corrections concern the verified prefix. Publish
            // them before the first new response in the appended suffix.
            if std::mem::take(models) {
                changes += tx.publish_step_models()?;
            }
            changes += tx.write_from(&self.events, Some(key))?;
        }
        Ok(changes)
    }
}

pub(super) struct Batch<'a> {
    store: &'a mut Store,
    pub(super) stats: &'a mut SourceStats,
    progress: &'a mut dyn FnMut(&SourceStats),
    pub(super) key: String,
    chunk: Chunk,
    staged: crate::collect::staging::Spool,
    buffered_bytes: usize,
    pub(super) binding: Option<(String, String)>,
    pub(super) json_message: Option<crate::adapters::opencode::Observation>,
    pub(super) observe_gemini: Option<(String, String)>,
    pub(super) gemini: gemini::Scope,
    pub(super) gemini_append: bool,
}

impl<'a> Batch<'a> {
    pub(super) fn new(
        store: &'a mut Store,
        stats: &'a mut SourceStats,
        progress: &'a mut dyn FnMut(&SourceStats),
        key: String,
    ) -> Self {
        Self {
            store,
            stats,
            progress,
            key,
            chunk: Chunk::default(),
            staged: Default::default(),
            buffered_bytes: 0,
            binding: None,
            json_message: None,
            observe_gemini: None,
            gemini: Default::default(),
            gemini_append: false,
        }
    }
    // Session metadata must stay in the same staged chunk as the next event.
    pub(super) fn step_session(&mut self, session_id: &str) {
        self.buffered_bytes += session_id.len();
        self.chunk.edits.push(Edit::Session(
            self.chunk.events.len(),
            session_id.to_owned(),
        ));
    }

    pub(super) fn push(&mut self, event: UsageEvent) -> Result<(), ScanError> {
        self.buffered_bytes += event.key.len() + event.model.as_ref().map_or(0, String::len);
        self.chunk.events.push(event);
        self.flush_if_full()
    }
    pub(super) fn edit(&mut self, edit: Edit) -> Result<(), ScanError> {
        self.buffered_bytes += match &edit {
            Edit::Revise(e, _, prior) => {
                e.key.len()
                    + e.model.as_ref().map_or(0, String::len)
                    + prior.as_ref().map_or(0, String::len)
            }
            Edit::KeepModel(key) => key.len(),
            Edit::Backfill(k, s) => k.len() + s.len(),
            _ => unreachable!(),
        };
        self.chunk.edits.push(edit);
        self.flush_if_full()
    }
    fn flush_if_full(&mut self) -> Result<(), ScanError> {
        if self.chunk.events.len() >= BATCH_EVENTS
            || self.chunk.edits.len() >= BATCH_EVENTS
            || self.buffered_bytes >= BATCH_BYTES as usize
        {
            self.staged.push(&self.chunk)?;
            self.chunk = Chunk::default();
            self.buffered_bytes = 0;
            (self.progress)(self.stats);
        }
        Ok(())
    }
    pub(super) fn skip(&mut self) {
        self.stats.skipped += 1;
    }
    pub(super) fn finish(mut self, path: &Path, cursor: Cursor) -> Result<(), ScanError> {
        let tx = self.store.begin_batch()?;
        if let Some((alias, file)) = &self.binding {
            tx.bind_gemini_location(alias, file)?;
        }
        let mut changes = 0;
        let mut models = false;
        let mut publish = |chunk: Chunk| {
            changes += chunk.publish(&tx, &self.key, self.observe_gemini.is_some(), &mut models)?;
            Ok(())
        };
        self.staged.replay(&mut publish)?;
        publish(self.chunk)?;
        if models {
            changes += tx.publish_step_models()?;
        }
        if let Some((file, alias)) = &self.observe_gemini {
            self.gemini
                .resolve(path, &tx, file, alias, self.gemini_append)?;
            changes +=
                tx.publish_gemini(file, alias, &self.gemini.attribution(), self.gemini_append)?;
        }
        if let Some(record) = self.json_message {
            changes += tx.write_opencode(&self.key, &[record], &mut Default::default())?;
        }
        tx.commit(&self.key, &cursor)?;
        self.stats.changes += changes;
        (self.progress)(self.stats);
        Ok(())
    }
}
