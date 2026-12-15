use rusqlite::{Row, params};

use super::{Store, UsageBatch, decode_count, encode_count, write::EventWriter};
use crate::adapters::claude::{Observation, normalize_claude_usage};
use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::has_usage;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS claude_observations (
    event_key TEXT NOT NULL,
    origin TEXT NOT NULL,
    fragments INTEGER NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    reported_total INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    PRIMARY KEY (event_key, origin)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS claude_by_origin ON claude_observations(origin);
CREATE TABLE IF NOT EXISTS claude_unverified (
    event_key TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS claude_prefixes (
    origin TEXT PRIMARY KEY,
    content_length INTEGER NOT NULL,
    content_hash INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS claude_pending (
    event_key TEXT NOT NULL,
    origin TEXT NOT NULL,
    fragments INTEGER NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    reported_total INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    PRIMARY KEY (origin, event_key)
) WITHOUT ROWID;
";

impl Store {
    pub(crate) fn claude_conflicts(&self) -> rusqlite::Result<u64> {
        self.connection
            .query_row("SELECT COUNT(*) FROM claude_unverified", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|count| count as u64)
    }
}

struct Replay {
    upgrading: bool,
    remaining: i64,
}

impl Observation {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            usage: Tokens {
                input: decode_count(row.get(0)?),
                output: decode_count(row.get(1)?),
                total: decode_count(row.get(2)?),
                cache_read: decode_count(row.get(3)?),
                cache_write: decode_count(row.get(4)?),
                cache_write_extended: decode_count(row.get(5)?),
            },
            timestamp: row.get(6)?,
            model: row.get(7)?,
            fragments: row.get(8)?,
        })
    }
}

impl UsageBatch<'_> {
    // An empty origin is transaction-local staging during a complete replay.
    // Normal appends update just the affected message in the physical file.
    pub(super) fn observe_claude(
        &self,
        writer: &mut EventWriter<'_>,
        event: &UsageEvent,
        usage: Tokens,
        origin: &str,
        legacy_key: Option<&str>,
    ) -> rusqlite::Result<usize> {
        let observation = Observation {
            usage,
            model: event.model.clone(),
            timestamp: event.timestamp,
            fragments: 1,
        };
        self.save_claude(writer, &event.key, observation, origin, legacy_key, None)
    }

    pub(crate) fn finish_claude_replay(
        &self,
        origin: &str,
        upgrading: bool,
    ) -> rusqlite::Result<(usize, bool)> {
        // The writer may have stopped between fragments, even at a newline.
        // Retained evidence must not become the baseline for a later append.
        let mut replay = Replay {
            upgrading,
            remaining: self
                .0
                .prepare_cached("SELECT COUNT(*) FROM claude_observations WHERE origin = ?1")?
                .query_row([origin], |row| row.get(0))?,
        };
        let mut writer = EventWriter::new(&self.0)?;
        let mut changes = 0;
        let mut after = String::new();
        loop {
            let rows = self.0.prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, timestamp, model, fragments, event_key
                 FROM claude_observations WHERE origin = '' AND event_key > ?1
                 ORDER BY event_key LIMIT 256",
            )?.query_map([&after], |row| {
                Ok((row.get::<_,String>(9)?, Observation::read(row)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            let Some((last, _)) = rows.last() else { break };
            after.clone_from(last);
            for (key, observation) in rows {
                changes += self.save_claude(
                    &mut writer,
                    &key,
                    observation,
                    origin,
                    None,
                    Some(&mut replay),
                )?;
            }
        }
        self.0
            .execute("DELETE FROM claude_observations WHERE origin = ''", [])?;
        Ok((changes, replay.remaining != 0))
    }

    fn save_claude(
        &self,
        writer: &mut EventWriter<'_>,
        key: &str,
        mut observation: Observation,
        origin: &str,
        legacy_key: Option<&str>,
        mut replay: Option<&mut Replay>,
    ) -> rusqlite::Result<usize> {
        let mut others = Observation {
            usage: Tokens::default(),
            model: None,
            timestamp: i64::MAX,
            fragments: 0,
        };
        let mut revised = false;
        let mut legacy = false;
        let mut observed = false;
        {
            let mut statement = self.0.prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, timestamp, model, fragments, origin
                 FROM claude_observations WHERE event_key = ?1 AND (origin = '') = (?2 = '')
                 UNION ALL
                 SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, ?3, model, 0, NULL
                 FROM claude_fragments WHERE event_key = ?1 AND ?2 <> ''",
            )?;
            let mut rows = statement.query(params![key, origin, observation.timestamp])?;
            while let Some(row) = rows.next()? {
                observed = true;
                let previous = Observation::read(row)?;
                let file: Option<String> = row.get(9)?;
                if file.as_deref() == Some(origin) {
                    if let Some(scan) = replay.as_deref_mut()
                        && observation.can_revise(&previous)
                    {
                        scan.remaining -= 1;
                        observation.revise(previous);
                        revised = true;
                    } else {
                        // Shorter replays could be truncations or contain broken rows.
                        observation.fragments = if replay.is_some() {
                            previous.fragments
                        } else {
                            observation.fragments + previous.fragments
                        };
                        observation.merge(previous);
                    }
                } else if file.is_none()
                    && replay.as_ref().is_some_and(|scan| scan.upgrading)
                    && previous.usage == observation.usage
                    && previous.model == observation.model
                    && self.matches_prior_usage(key, &observation)?
                {
                    // The legacy cursor and this file explain both the raw
                    // components and every published counter of this message.
                    self.0
                        .prepare_cached("DELETE FROM claude_fragments WHERE event_key = ?1")?
                        .execute([key])?;
                    self.0
                        .prepare_cached("DELETE FROM claude_unverified WHERE event_key = ?1")?
                        .execute([key])?;
                } else {
                    legacy |= file.is_none();
                    others.merge(previous);
                }
            }
        }
        // Pre-fragment databases may only have a normalized usage row. Don't
        // let subsequent replays claim exclusive ownership of that history.
        if !observed && !origin.is_empty() {
            legacy = self
                .0
                .prepare_cached(
                    "INSERT OR IGNORE INTO claude_fragments(event_key)
                 SELECT event_key FROM usage_events WHERE source = 'claude' AND event_key = ?1",
                )?
                .execute([key])?
                != 0;
        }
        if legacy && legacy_key.is_none() {
            self.0
                .prepare_cached("INSERT OR IGNORE INTO claude_unverified VALUES (?1)")?
                .execute([key])?;
        }
        let raw = observation.usage;
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO claude_observations VALUES
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                key,
                origin,
                observation.fragments,
                observation.timestamp,
                observation.model,
                encode_count(raw.input),
                encode_count(raw.output),
                encode_count(raw.total),
                encode_count(raw.cache_read),
                encode_count(raw.cache_write),
                encode_count(raw.cache_write_extended)
            ])?;
        if origin.is_empty() {
            return Ok(0);
        }
        observation.merge(others);
        let replace = revised && !legacy;
        if !has_usage(observation.usage) {
            return if replace {
                self.0
                    .prepare_cached(
                        "DELETE FROM usage_events WHERE source = 'claude' AND event_key = ?1",
                    )?
                    .execute([key])
            } else {
                Ok(0)
            };
        }
        let event = UsageEvent {
            source: Source::Claude,
            key: key.to_owned(),
            timestamp: observation.timestamp,
            model: observation.model,
            tokens: normalize_claude_usage(observation.usage).unwrap_or(Tokens {
                input: None,
                ..observation.usage
            }),
            recorded_cost: None,
            revision: None,
        };
        if let Some(legacy_key) = legacy_key
            && let Some(changed) = self.replay_legacy_offset(&event, legacy_key)?
        {
            return Ok(changed);
        }
        writer.save_projection(&event, replace)
    }

    fn matches_prior_usage(&self, key: &str, observation: &Observation) -> rusqlite::Result<bool> {
        let Ok(tokens) = normalize_claude_usage(observation.usage) else {
            return Ok(false);
        };
        self.0.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM usage_events WHERE source = 'claude' AND event_key = ?1
             AND timestamp = ?2 AND model IS ?3 AND input_tokens IS ?4 AND output_tokens IS ?5
             AND total_tokens IS ?6 AND cache_read_tokens IS ?7 AND cache_write_tokens IS ?8
             AND cache_write_extended_tokens IS ?9)",
        )?.query_row(params![
            key, observation.timestamp, observation.model, encode_count(tokens.input),
            encode_count(tokens.output), encode_count(tokens.total), encode_count(tokens.cache_read),
            encode_count(tokens.cache_write), encode_count(tokens.cache_write_extended),
        ], |row| row.get(0))
    }
}
