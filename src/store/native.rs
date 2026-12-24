mod gemini;
mod opencode;

use rusqlite::{OptionalExtension, params};

use super::{Store, UsageBatch, encode_count};
use crate::domain::UsageEvent;

impl Store {
    pub(crate) fn gemini_location(&self, path: &str) -> rusqlite::Result<Option<String>> {
        self.connection
            .prepare_cached(
                "SELECT file_key FROM gemini_locations JOIN gemini_heads USING(file_key,layer_key)
                 WHERE path_key=?1",
            )?
            .query_row([path], |row| row.get(0))
            .optional()
    }
}

impl UsageBatch<'_> {
    // A repeated step can span spooled chunks. Resolve the final model
    // once, without keeping an unbounded set of step IDs in memory.
    pub(crate) fn begin_step_models(&self) -> rusqlite::Result<()> {
        self.0.execute_batch(
            "CREATE TEMP TABLE step_models(event_key TEXT PRIMARY KEY, model TEXT) WITHOUT ROWID;",
        )
    }

    // A late switch can only change the model of a step owned by this file.
    pub(crate) fn stage_step_model(
        &self,
        origin: &str,
        event: &UsageEvent,
        revision: i64,
        prior_model: Option<&str>,
    ) -> rusqlite::Result<usize> {
        let t = event.tokens;
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO temp.step_models
             SELECT event_key, ?10 FROM usage_events WHERE source='agy' AND event_key=?1
             AND source_revision<=?2 AND model IS ?3 AND model IS NOT ?10 AND timestamp=?4
             AND EXISTS(SELECT 1 FROM antigravity_origins WHERE event_key=?1 AND origin=?11)
             AND (input_tokens, output_tokens, total_tokens, cache_read_tokens, cache_write_tokens)
                 IS (?5,?6,?7,?8,?9)
             AND cache_write_extended_tokens IS NULL AND recorded_cost_units IS NULL",
            )?
            .execute(params![
                event.key,
                revision,
                prior_model,
                event.timestamp,
                encode_count(t.input),
                encode_count(t.output),
                encode_count(t.total),
                encode_count(t.cache_read),
                encode_count(t.cache_write),
                event.model,
                origin,
            ])
    }

    pub(crate) fn keep_step_model(&self, key: &str) -> rusqlite::Result<usize> {
        self.0
            .prepare_cached("DELETE FROM temp.step_models WHERE event_key=?1")?
            .execute([key])
    }

    pub(crate) fn publish_step_models(&self) -> rusqlite::Result<usize> {
        let changes = self.0.execute(
            "UPDATE usage_events SET model=(SELECT model FROM temp.step_models AS s
             WHERE s.event_key=usage_events.event_key)
             WHERE source='agy' AND event_key IN (SELECT event_key FROM temp.step_models)",
            [],
        )?;
        self.0.execute_batch("DROP TABLE temp.step_models;")?;
        Ok(changes)
    }
}
