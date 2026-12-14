//! Apply evidence in log order, then commit the cursor with the same transaction.
use rusqlite::{CachedStatement, Connection, params};

use super::{UsageBatch, encode_count};
use crate::domain::{Cursor, Tokens, UsageEvent};
use crate::ingestion::{Evidence, IngestRecord, PriorEvent};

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
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
ON CONFLICT (source, event_key) DO UPDATE SET
    timestamp = excluded.timestamp,
    model = COALESCE(excluded.model, usage_events.model),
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
        (excluded.timestamp, COALESCE(excluded.model, usage_events.model), excluded.input_tokens, excluded.output_tokens,
         excluded.total_tokens, excluded.cache_read_tokens, excluded.cache_write_tokens,
         excluded.cache_write_extended_tokens, excluded.recorded_cost_units, excluded.source_revision);
";

const UPSERT_CURSOR: &str = "
INSERT INTO sync_cursors (cursor_key, byte_offset, state, guard) VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (cursor_key) DO UPDATE SET
    byte_offset = excluded.byte_offset, state = excluded.state, guard = excluded.guard;
";

struct EventWriter<'a> {
    monotonic: CachedStatement<'a>,
    revised: CachedStatement<'a>,
}

impl<'a> EventWriter<'a> {
    fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            monotonic: connection.prepare_cached(UPSERT_EVENT)?,
            revised: connection.prepare_cached(UPSERT_NATIVE_EVENT)?,
        })
    }

    fn save(
        &mut self,
        event: &UsageEvent,
        tokens: Tokens,
        model: Option<&str>,
    ) -> rusqlite::Result<usize> {
        let model = model.filter(|name| !name.is_empty());
        let statement = if event.revision.is_some() {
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
        if events.is_empty() {
            return Ok(0);
        }
        let mut writer = EventWriter::new(&self.0)?;
        let mut changed = 0;
        for event in events {
            changed += writer.save(event, event.tokens, event.model.as_deref())?;
        }
        Ok(changed)
    }

    pub(crate) fn write_gemini(
        &self,
        cursor_key: &str,
        events: &[UsageEvent],
        fingerprint: impl Fn(&UsageEvent) -> u64,
    ) -> rusqlite::Result<usize> {
        let mut observe = self.0.prepare_cached(
            "INSERT INTO gemini_observations VALUES (?1, ?2, ?3)
             ON CONFLICT(cursor_key, event_key) DO UPDATE SET projection = excluded.projection
             WHERE gemini_observations.projection <> excluded.projection",
        )?;
        let mut writer = EventWriter::new(&self.0)?;
        let mut changed = 0;
        for event in events {
            // A newer file stamp alone does not make an unchanged message newer.
            if observe.execute(params![cursor_key, event.key, fingerprint(event) as i64])? != 0 {
                changed += writer.save(event, event.tokens, event.model.as_deref())?;
            }
        }
        Ok(changed)
    }

    pub(crate) fn write_ingested(&self, records: &[IngestRecord]) -> rusqlite::Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let mut writer = EventWriter::new(&self.0)?;
        let mut changed = 0;
        for record in records {
            let ingest = match record {
                IngestRecord::Fork(fork) => {
                    changed += self.record_codex_fork(fork)?;
                    continue;
                }
                IngestRecord::Usage(ingest) => ingest,
            };
            let event = &ingest.event;
            let prior = ingest.prior_event.as_ref();
            if matches!(prior, Some(PriorEvent::DeferredLegacy)) {
                continue;
            }
            let (tokens, merged_model) = match &ingest.evidence {
                Evidence::Codex(response) => {
                    changed += self.write_codex_response(event, response, prior)?;
                    continue;
                }
                Evidence::Claude(usage) => {
                    let Some(fragment) =
                        self.merge_claude_fragments(&event.key, *usage, event.model.as_deref())?
                    else {
                        continue;
                    };
                    fragment
                }
                Evidence::Direct => (event.tokens, None),
            };
            let model = merged_model
                .as_deref()
                .or(event.model.as_deref())
                .filter(|model| !model.is_empty());
            if let Some(PriorEvent::File(key)) = prior {
                let mut projected = event.clone();
                projected.tokens = tokens;
                projected.model = model.map(str::to_owned);
                if let Some(repaired) = self.replay_legacy_offset(&projected, key)? {
                    changed += repaired;
                    continue;
                }
            }
            changed += writer.save(event, tokens, model)?;
            if let Some(PriorEvent::Inherited(key)) = prior
                && key != &event.key
            {
                changed += self.replay_inherited_response(key, &event.key)?;
            }
        }
        Ok(changed)
    }

    pub(crate) fn commit(self, key: &str, cursor: &Cursor) -> rusqlite::Result<()> {
        let byte_offset = i64::try_from(cursor.offset)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        self.0.prepare_cached(UPSERT_CURSOR)?.execute(params![
            key,
            byte_offset,
            cursor.state,
            cursor.guard,
        ])?;
        self.0.commit()
    }
}
