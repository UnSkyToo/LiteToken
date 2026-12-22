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
    // A late switch can only change the model of a step owned by this file.
    pub(crate) fn revise_step_model(
        &self,
        origin: &str,
        event: &UsageEvent,
        revision: i64,
        prior_model: Option<&str>,
    ) -> rusqlite::Result<usize> {
        let t = event.tokens;
        self.0
            .prepare_cached(
                "UPDATE usage_events SET model=?10 WHERE source='agy' AND event_key=?1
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
}
