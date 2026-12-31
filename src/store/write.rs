//! Apply evidence in log order, then commit the cursor with the same transaction.
use rusqlite::{CachedStatement, Connection, params};

use super::{UsageBatch, encode_count};
use crate::domain::{Cursor, Source, UsageEvent};
use crate::ingestion::{Evidence, IngestRecord};

impl super::Store {
    /// A failed renewal leaves the previous proof valid for its original
    /// lifetime. Never overwrite a cursor advanced by a different batch.
    pub(crate) fn renew_codex_cursors(
        &mut self,
        rows: &[(String, Cursor, String)],
    ) -> rusqlite::Result<()> {
        let batch = self.begin_batch()?;
        let version = super::cursor::version(&batch.0)?;
        let mut renewed = Vec::new();
        {
            let mut renew = batch.0.prepare_cached(
                "UPDATE sync_cursors SET state=?1
                 WHERE cursor_key=?2 AND byte_offset=?3 AND guard=?4 AND state=?5",
            )?;
            for (key, prior, state) in rows {
                let offset = i64::try_from(prior.offset)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                if renew.execute(params![state, key, offset, prior.guard, prior.state])? == 1 {
                    renewed.push((key, prior, state));
                }
            }
        }
        batch.finish()?;
        // A missed renewal leaves both the newer row and our old observation
        // alone. Never advance the expected version on a miss or rollback.
        for (key, prior, state) in renewed {
            self.observed
                .committed(key, version, prior.offset, state, &prior.guard);
        }
        Ok(())
    }
}

const UPSERT_EVENT: &str = "
INSERT INTO usage_events (
    source, event_key, timestamp, model, input_tokens, output_tokens,
    total_tokens, cache_read_tokens, cache_write_tokens, cache_write_extended_tokens,
    recorded_cost_units, source_revision
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
ON CONFLICT (source, event_key) DO UPDATE SET
    timestamp = MIN(usage_events.timestamp, excluded.timestamp),
    model = COALESCE(usage_events.model, excluded.model),
    input_tokens = COALESCE(MAX(usage_events.input_tokens, excluded.input_tokens), usage_events.input_tokens, excluded.input_tokens),
    output_tokens = COALESCE(MAX(usage_events.output_tokens, excluded.output_tokens), usage_events.output_tokens, excluded.output_tokens),
    total_tokens = COALESCE(MAX(usage_events.total_tokens, excluded.total_tokens), usage_events.total_tokens, excluded.total_tokens),
    cache_read_tokens = COALESCE(MAX(usage_events.cache_read_tokens, excluded.cache_read_tokens), usage_events.cache_read_tokens, excluded.cache_read_tokens),
    cache_write_tokens = COALESCE(MAX(usage_events.cache_write_tokens, excluded.cache_write_tokens), usage_events.cache_write_tokens, excluded.cache_write_tokens),
    cache_write_extended_tokens = COALESCE(MAX(usage_events.cache_write_extended_tokens, excluded.cache_write_extended_tokens), usage_events.cache_write_extended_tokens, excluded.cache_write_extended_tokens)
WHERE excluded.timestamp < usage_events.timestamp
    OR (usage_events.model IS NULL AND excluded.model IS NOT NULL)
    OR (excluded.input_tokens IS NOT NULL AND (usage_events.input_tokens IS NULL OR excluded.input_tokens > usage_events.input_tokens))
    OR (excluded.output_tokens IS NOT NULL AND (usage_events.output_tokens IS NULL OR excluded.output_tokens > usage_events.output_tokens))
    OR (excluded.total_tokens IS NOT NULL AND (usage_events.total_tokens IS NULL OR excluded.total_tokens > usage_events.total_tokens))
    OR (excluded.cache_read_tokens IS NOT NULL AND (usage_events.cache_read_tokens IS NULL OR excluded.cache_read_tokens > usage_events.cache_read_tokens))
    OR (excluded.cache_write_tokens IS NOT NULL AND (usage_events.cache_write_tokens IS NULL OR excluded.cache_write_tokens > usage_events.cache_write_tokens))
    OR (excluded.cache_write_extended_tokens IS NOT NULL AND (usage_events.cache_write_extended_tokens IS NULL OR excluded.cache_write_extended_tokens > usage_events.cache_write_extended_tokens));
";

const UPSERT_NATIVE_EVENT: &str = "
INSERT INTO usage_events (
    source, event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
    cache_read_tokens, cache_write_tokens, cache_write_extended_tokens, recorded_cost_units,
    source_revision
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7,
    -- Only corroborate an explicit zero on the same revision and counters.
    -- Resolve it before the upsert so an unchanged copy remains a no-op.
    CASE WHEN ?8 IS NULL AND ?1 IN ('opencode','agy') AND ?12 IS NOT NULL THEN
        (SELECT cache_read_tokens FROM usage_events
         WHERE source=?1 AND event_key=?2 AND source_revision=?12
           AND cache_read_tokens=-9223372036854775808
           AND (timestamp,input_tokens,output_tokens,total_tokens,cache_write_tokens,
                cache_write_extended_tokens) IS (?3,?5,?6,?7,?9,?10))
    ELSE ?8 END, ?9, ?10, ?11, ?12)
ON CONFLICT (source, event_key) DO UPDATE SET
    timestamp = excluded.timestamp,
    model = CASE WHEN ?1='opencode' THEN excluded.model ELSE COALESCE(excluded.model, usage_events.model) END,
    input_tokens = excluded.input_tokens,
    output_tokens = excluded.output_tokens,
    total_tokens = excluded.total_tokens,
    cache_read_tokens = excluded.cache_read_tokens,
    cache_write_tokens = excluded.cache_write_tokens,
    cache_write_extended_tokens = excluded.cache_write_extended_tokens,
    recorded_cost_units = excluded.recorded_cost_units,
    source_revision = excluded.source_revision
WHERE (usage_events.source_revision IS NULL OR excluded.source_revision >= usage_events.source_revision)
    AND (usage_events.timestamp, usage_events.model, usage_events.input_tokens, usage_events.output_tokens,
         usage_events.total_tokens, usage_events.cache_read_tokens, usage_events.cache_write_tokens,
         usage_events.cache_write_extended_tokens, usage_events.recorded_cost_units, usage_events.source_revision)
        IS NOT
        (excluded.timestamp, CASE WHEN ?1='opencode' THEN excluded.model ELSE COALESCE(excluded.model, usage_events.model) END,
         excluded.input_tokens, excluded.output_tokens,
         excluded.total_tokens, excluded.cache_read_tokens, excluded.cache_write_tokens,
         excluded.cache_write_extended_tokens, excluded.recorded_cost_units, excluded.source_revision);
";

const UPSERT_CURSOR: &str = "
INSERT INTO sync_cursors (cursor_key, byte_offset, state, guard) VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (cursor_key) DO UPDATE SET
    byte_offset = excluded.byte_offset, state = excluded.state, guard = excluded.guard;
";

pub(super) struct EventWriter<'a> {
    monotonic: CachedStatement<'a>,
    revised: CachedStatement<'a>,
    pub(super) rebuilt: std::collections::BTreeSet<String>,
}

impl<'a> EventWriter<'a> {
    pub(super) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            monotonic: connection.prepare_cached(UPSERT_EVENT)?,
            revised: connection.prepare_cached(UPSERT_NATIVE_EVENT)?,
            rebuilt: Default::default(),
        })
    }

    fn save(&mut self, event: &UsageEvent) -> rusqlite::Result<usize> {
        self.save_projection(event, event.revision.is_some())
    }

    pub(super) fn save_projection(
        &mut self,
        event: &UsageEvent,
        replace: bool,
    ) -> rusqlite::Result<usize> {
        let tokens = event.tokens;
        let model = event.model.as_deref().filter(|name| !name.is_empty());
        let statement = if replace {
            &mut self.revised
        } else {
            &mut self.monotonic
        };
        statement.execute(params![
            event.source.id(),
            event.key,
            event.timestamp,
            model,
            encode_count(tokens.input),
            encode_count(tokens.output),
            encode_count(tokens.total),
            encode_count(tokens.cache_read),
            encode_count(tokens.cache_write),
            encode_count(tokens.cache_write_extended),
            event.recorded_cost.map(|amount| amount.to_string()),
            event.revision,
        ])
    }
}

impl UsageBatch<'_> {
    pub(crate) fn write(&self, events: &[UsageEvent]) -> rusqlite::Result<usize> {
        self.write_from(events, None)
    }

    pub(crate) fn write_from(
        &self,
        events: &[UsageEvent],
        origin: Option<&str>,
    ) -> rusqlite::Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut writer = EventWriter::new(&self.0)?;
        let mut changed = 0;
        for event in events {
            let saved = writer.save(event)?;
            if saved != 0
                && event.source == Source::Antigravity
                && let Some(origin) = origin
            {
                self.0
                    .prepare_cached("INSERT OR REPLACE INTO antigravity_origins VALUES (?1,?2)")?
                    .execute(params![event.key, origin])?;
            }
            changed += saved;
        }
        Ok(changed)
    }

    pub(crate) fn write_ingested(
        &self,
        records: &[IngestRecord],
        file_origin: &str,
    ) -> rusqlite::Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let mut writer = EventWriter::new(&self.0)?;
        let mut changed = 0;
        for record in records {
            changed += self.write_record(&mut writer, record, file_origin)?;
        }
        Ok(changed)
    }

    pub(super) fn write_record(
        &self,
        writer: &mut EventWriter<'_>,
        record: &IngestRecord,
        file_origin: &str,
    ) -> rusqlite::Result<usize> {
        let mut changed = 0;
        let ingest = match record {
            IngestRecord::CodexHint(..) => return Ok(0),
            IngestRecord::CodexContext { fork, directory } => {
                if let Some(fork) = fork {
                    changed += self.record_codex_fork(fork, &mut writer.rebuilt)?;
                }
                if let Some(directory) = directory {
                    self.record_codex_context(directory)?;
                }
                return Ok(changed);
            }
            IngestRecord::Usage(ingest) => ingest,
        };
        let event = &ingest.event;
        match &ingest.evidence {
            Evidence::Codex(response) => {
                changed += self.write_codex_response(
                    event,
                    response,
                    &ingest.attribution,
                    &mut writer.rebuilt,
                )?;
                return Ok(changed);
            }
            Evidence::Claude(usage) => {
                changed +=
                    self.observe_claude(writer, event, *usage, &ingest.attribution, file_origin)?;
                return Ok(changed);
            }
            Evidence::Direct | Evidence::CodexSnapshot { .. } => {}
        };
        changed += writer.save(event)?;
        if event.source == Source::Codex {
            self.attribute_direct_codex(event, &ingest.attribution)?;
        } else if ingest.attribution.session.is_some() {
            self.merge_attribution(event.source, &event.key, &ingest.attribution)?;
        }
        if let Some(key) = &ingest.prior_event {
            changed += self.merge_verified_archive_copy(key, &event.key)?;
        }
        Ok(changed)
    }

    pub(crate) fn commit(self, key: &str, cursor: &Cursor) -> rusqlite::Result<()> {
        self.commit_if(key, cursor, || true).map(|_| ())
    }

    pub(crate) fn commit_if(
        self,
        key: &str,
        cursor: &Cursor,
        current: impl FnOnce() -> bool,
    ) -> rusqlite::Result<bool> {
        let observed = self.2;
        let version = observed.check(&self.0, key)?;
        let byte_offset = i64::try_from(cursor.offset)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        self.0.prepare_cached(UPSERT_CURSOR)?.execute(params![
            key,
            byte_offset,
            cursor.state,
            cursor.guard,
        ])?;
        #[cfg(test)]
        if let Some(pause) = super::BEFORE_CHECKPOINT.take() {
            pause();
        }
        if !current() {
            return Ok(false);
        }
        self.finish()?;
        if let Some(version) = version {
            observed.committed(key, version, cursor.offset, &cursor.state, &cursor.guard);
        } else {
            observed.invalidate();
        }
        Ok(true)
    }
}
