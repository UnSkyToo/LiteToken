//! Apply evidence in log order, then commit the cursor with the same transaction.
use rusqlite::{CachedStatement, Connection, params};

use super::{UsageBatch, encode_count};
use crate::domain::{Cursor, Source, UsageEvent};
use crate::ingestion::{Evidence, IngestRecord, PriorEvent, scoped_key};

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
}

impl<'a> EventWriter<'a> {
    pub(super) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            monotonic: connection.prepare_cached(UPSERT_EVENT)?,
            revised: connection.prepare_cached(UPSERT_NATIVE_EVENT)?,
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
        file_origin: Option<&str>,
    ) -> rusqlite::Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let mut writer = EventWriter::new(&self.0)?;
        let mut changed = 0;
        let mut unresolved = self
            .0
            .prepare_cached(
                "SELECT 1 FROM codex_replay_conflicts WHERE replacement IS NOT NULL LIMIT 1",
            )?
            .exists([])?;
        for record in records {
            let ingest = match record {
                IngestRecord::CodexRepair {
                    previous,
                    replacement,
                } => {
                    let Some(repaired) = self.reconcile_codex_replay(
                        previous,
                        replacement.as_deref(),
                        file_origin.unwrap_or_default(),
                    )?
                    else {
                        unresolved = true;
                        continue;
                    };
                    changed += repaired;
                    let Some(new) = replacement else { continue };
                    new.as_ref()
                }
                IngestRecord::CodexContext { fork, directory } => {
                    if let Some(fork) = fork {
                        changed += self.record_codex_fork(fork)?;
                    }
                    if let Some(directory) = directory {
                        self.record_codex_context(directory)?;
                    }
                    continue;
                }
                IngestRecord::Usage(ingest) => ingest,
            };
            let event = &ingest.event;
            // Repeated snapshots or a later rewrite of the same file must
            // not publish a second key for a still-unexplained old alias.
            if unresolved
                && event.source == Source::Codex
                && let Some(origin) = file_origin
                && self
                    .0
                    .prepare_cached(
                        "SELECT 1 FROM codex_replay_conflicts c WHERE replacement=?1 AND EXISTS
                    (SELECT 1 FROM usage_events WHERE source='codex' AND event_key=c.event_key)",
                    )?
                    .exists([scoped_key("copy", origin, &event.key)])?
            {
                continue;
            }
            let prior = ingest.prior_event.as_ref();
            if matches!(prior, Some(PriorEvent::DeferredLegacy)) {
                continue;
            }
            match &ingest.evidence {
                Evidence::Codex(response) => {
                    changed +=
                        self.write_codex_response(event, response, prior, &ingest.attribution)?;
                    continue;
                }
                Evidence::Claude(usage) => {
                    let (origin, legacy) = match prior {
                        Some(PriorEvent::File(key)) => ("anonymous", Some(key.as_str())),
                        _ => (file_origin.unwrap_or("unknown"), None),
                    };
                    changed += self.observe_claude(
                        &mut writer,
                        event,
                        *usage,
                        &ingest.attribution,
                        origin,
                        legacy,
                    )?;
                    continue;
                }
                Evidence::Direct => {}
            };
            if let Some(PriorEvent::File(key)) = prior
                && let Some(repaired) = self.replay_legacy_offset(event, key)?
            {
                changed += repaired;
                continue;
            }
            changed += writer.save(event)?;
            if event.source == Source::Codex {
                self.attribute_direct_codex(event, &ingest.attribution)?;
            } else if ingest.attribution.session.is_some() {
                self.merge_attribution(event.source, &event.key, &ingest.attribution)?;
            }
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
