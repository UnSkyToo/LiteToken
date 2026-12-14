use rusqlite::{OptionalExtension, params};

use super::{Store, UsageBatch, decode_count, encode_count};
use crate::domain::{Source, Tokens, UsageEvent};

impl Store {
    pub(crate) fn gemini_location(&self, path: &str) -> rusqlite::Result<Option<String>> {
        self.connection
            .prepare_cached("SELECT file_key FROM gemini_locations WHERE path_key=?1")?
            .query_row([path], |row| row.get(0))
            .optional()
    }
}

impl UsageBatch<'_> {
    // A stable cursor supersedes the old path cursor in the same transaction.
    pub(crate) fn retire_path_cursor(&self, old: &str) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM sync_cursors WHERE cursor_key = ?1", [old])?;
        Ok(())
    }

    // A known file carries its own observations when it moves. Only a
    // previously unseen physical file may inherit the path's prior evidence
    // (atomic save, or migration of a legacy path-based observation).
    pub(crate) fn bind_gemini_location(
        &self,
        path: &str,
        key: &str,
        inherit: Option<&str>,
    ) -> rusqlite::Result<()> {
        if let Some(old) = inherit
            && old != key
        {
            self.0.execute(
                "INSERT OR IGNORE INTO gemini_observations (cursor_key, event_key, projection)
                 SELECT ?2, event_key, projection FROM gemini_observations WHERE cursor_key = ?1",
                params![old, key],
            )?;
        }
        self.0.execute(
            "INSERT INTO gemini_locations(path_key,file_key) VALUES (?1,?2)
             ON CONFLICT(path_key) DO UPDATE SET file_key=excluded.file_key",
            params![path, key],
        )?;
        Ok(())
    }

    // A file may repeat an ID in earlier lines, checkpoints and later batches.
    // Only its final value is comparable to the previous committed observation.
    pub(crate) fn stage_gemini(
        &self,
        events: &[UsageEvent],
        fingerprint: impl Fn(&UsageEvent) -> u64,
    ) -> rusqlite::Result<()> {
        self.0.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS gemini_pending (
                event_key TEXT PRIMARY KEY, timestamp INTEGER, model TEXT,
                input_tokens INTEGER, output_tokens INTEGER, total_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, revision INTEGER, projection INTEGER
            ) WITHOUT ROWID;",
        )?;
        let mut stage = self.0.prepare_cached(
            // Preserve the last known model like the permanent event upsert,
            // but compare the raw final observation across replays.
            "INSERT INTO temp.gemini_pending VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(event_key) DO UPDATE SET
                timestamp=excluded.timestamp, model=coalesce(excluded.model,gemini_pending.model),
                input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens,
                total_tokens=excluded.total_tokens, cache_read_tokens=excluded.cache_read_tokens,
                cache_write_tokens=excluded.cache_write_tokens, revision=excluded.revision,
                projection=excluded.projection",
        )?;
        for event in events {
            let tokens = event.tokens;
            stage.execute(params![
                event.key,
                event.timestamp,
                event.model,
                encode_count(tokens.input),
                encode_count(tokens.output),
                encode_count(tokens.total),
                encode_count(tokens.cache_read),
                encode_count(tokens.cache_write),
                event.revision,
                fingerprint(event) as i64,
            ])?;
        }
        Ok(())
    }

    pub(crate) fn publish_gemini(&self, cursor_key: &str) -> rusqlite::Result<usize> {
        let mut messages = self.0.prepare_cached(
            "SELECT event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                    cache_read_tokens, cache_write_tokens, revision, projection FROM temp.gemini_pending",
        )?;
        let mut observe = self.0.prepare_cached(
            "INSERT INTO gemini_observations VALUES (?1, ?2, ?3)
             ON CONFLICT(cursor_key, event_key) DO UPDATE SET projection = excluded.projection
             WHERE gemini_observations.projection <> excluded.projection",
        )?;
        let mut changed = 0;
        let mut rows = messages.query([])?;
        while let Some(row) = rows.next()? {
            let event = UsageEvent {
                source: Source::Gemini,
                key: row.get(0)?,
                timestamp: row.get(1)?,
                model: row.get(2)?,
                tokens: Tokens {
                    input: decode_count(row.get(3)?),
                    output: decode_count(row.get(4)?),
                    total: decode_count(row.get(5)?),
                    cache_read: decode_count(row.get(6)?),
                    cache_write: decode_count(row.get(7)?),
                    ..Tokens::default()
                },
                recorded_cost: None,
                revision: row.get(8)?,
            };
            if observe.execute(params![cursor_key, event.key, row.get::<_, i64>(9)?])? != 0 {
                changed += self.write(&[event])?;
            }
        }
        self.0.execute("DELETE FROM temp.gemini_pending", [])?;
        Ok(changed)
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
             AND total_tokens IS ?5 AND cache_read_tokens IS ?6 AND cache_write_tokens IS ?7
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
            ])?;
        Ok(())
    }
}
