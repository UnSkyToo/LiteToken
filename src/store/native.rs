mod gemini;
mod opencode;

pub(super) use gemini::{compact_gemini_cursors, upgrade_gemini};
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
    // Switches describe models, never newer versions of old counts. Before
    // v15 we can only prove a previous owner by matching the old projection.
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
             AND NOT EXISTS(SELECT 1 FROM antigravity_origins WHERE event_key=?1 AND origin<>?11)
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

    // A stable cursor supersedes the old path cursor in the same transaction.
    pub(crate) fn retire_path_cursor(&self, old: &str) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM sync_cursors WHERE cursor_key = ?1", [old])?;
        Ok(())
    }

    // An explicit session can have the same name as the old stem. Require
    // this file's verified revision, a compatible model and matching usage.
    pub(crate) fn retire_legacy_step(
        &self,
        legacy_key: &str,
        legacy_revision: i64,
        incremental: bool,
        event: &UsageEvent,
    ) -> rusqlite::Result<()> {
        let tokens = event.tokens;
        self.0
            .prepare_cached(
                "DELETE FROM usage_events WHERE source = 'agy' AND event_key = ?1
             AND timestamp = ?2 AND input_tokens IS ?3 AND output_tokens IS ?4
             AND total_tokens IS ?5 AND coalesce(cache_read_tokens,?11) IS coalesce(?6,?11)
             AND cache_write_tokens IS ?7
             AND cache_write_extended_tokens IS NULL AND recorded_cost_units IS NULL
             AND (source_revision = ?8 OR (?10 AND source_revision < ?8))
             AND (model IS NULL OR model IS ?9)",
            )?
            .execute(params![
                legacy_key,
                event.timestamp,
                encode_count(tokens.input),
                encode_count(tokens.output),
                encode_count(tokens.total),
                encode_count(tokens.cache_read),
                encode_count(tokens.cache_write),
                legacy_revision,
                event.model,
                incremental,
                encode_count(Some(0)),
            ])?;
        Ok(())
    }
}
