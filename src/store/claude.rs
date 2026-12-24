use rusqlite::{OptionalExtension, Row, params};

use super::{Store, UsageBatch, decode_count, encode_count, write::EventWriter};
use crate::adapters::claude::{Observation, normalize_claude_usage};
use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::{Attribution, has_usage};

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
    pub(crate) fn has_claude_history(&self, origin: &str) -> rusqlite::Result<bool> {
        self.connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM claude_prefixes WHERE origin=?1)
                     OR EXISTS(SELECT 1 FROM claude_observations WHERE origin=?1)",
            )?
            .query_row([origin], |row| row.get(0))
    }

    pub(crate) fn claude_prefix_matches(&self, origin: &str, key: &str) -> rusqlite::Result<bool> {
        self.connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM claude_prefixes p JOIN rollout_files f
             ON p.content_length=f.content_length AND p.content_hash=f.content_hash
             WHERE p.origin=?1 AND f.cursor_key=?2)",
            )?
            .query_row(params![origin, key], |row| row.get(0))
    }
}

enum Scan {
    Append,
    Replay,
}

enum Evidence {
    Published,
    Pending,
}

impl Observation {
    // Retain a zero placeholder's metadata while assembling fragments in
    // one log. Only copies with actual usage can claim the published event.
    fn merge_copy(&mut self, mut other: Self) {
        for copy in [&mut *self, &mut other] {
            if !has_usage(copy.usage) {
                copy.attribution = Attribution::default();
                copy.timestamp = i64::MAX;
                copy.model = None;
                // A full zero placeholder in another log cannot prove a
                // missing read or complete the live copy's token counts.
                // Keep isolated zero fragments and the original observation
                // on disk so a later append in that file can complete it.
                let raw = copy.usage;
                if [raw.input, raw.output, raw.cache_read, raw.cache_write]
                    .into_iter()
                    .all(|n| n == Some(0))
                {
                    copy.usage = Tokens::default();
                } else {
                    copy.usage.total = None;
                }
            }
        }
        self.merge(other);
    }

    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            attribution: Attribution {
                session: row.get(9)?,
                directory: row.get(10)?,
            },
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
    pub(crate) fn record_claude_prefix(&self, origin: &str, key: &str) -> rusqlite::Result<()> {
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO claude_prefixes
             SELECT ?1, content_length, content_hash FROM rollout_files WHERE cursor_key=?2",
            )?
            .execute(params![origin, key])?;
        Ok(())
    }

    // An empty origin is transaction-local staging during a complete replay.
    // Normal appends update just the affected message in the physical file.
    pub(super) fn observe_claude(
        &self,
        writer: &mut EventWriter<'_>,
        event: &UsageEvent,
        usage: Tokens,
        attribution: &Attribution,
        origin: &str,
    ) -> rusqlite::Result<usize> {
        let observation = Observation {
            attribution: attribution.clone(),
            usage,
            model: event.model.clone(),
            timestamp: event.timestamp,
            fragments: 1,
        };
        self.save_claude(writer, &event.key, observation, origin, Scan::Append)
    }

    pub(crate) fn finish_claude_replay(&self, origin: &str) -> rusqlite::Result<usize> {
        // A new prefix supersedes all earlier partial reconstructions. An
        // absent message has zero fragments here, regardless of its projection.
        self.0
            .execute("DELETE FROM claude_pending WHERE origin=?1", [origin])?;
        self.0.execute(
            "INSERT INTO claude_pending(event_key, origin, fragments, timestamp)
             SELECT event_key, origin, 0, ?2 FROM claude_observations old
             WHERE origin=?1 AND NOT EXISTS (
                 SELECT 1 FROM claude_observations staged
                 WHERE staged.origin='' AND staged.event_key=old.event_key)",
            params![origin, i64::MAX],
        )?;
        let mut writer = EventWriter::new(&self.0)?;
        let mut changes = 0;
        let mut after = String::new();
        loop {
            let rows = self.0.prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, timestamp, model, fragments,
                        session_key, directory_key, event_key
                 FROM claude_observations LEFT JOIN
                    (SELECT * FROM claude_attribution WHERE pending=0) USING(event_key,origin)
                 WHERE origin = '' AND event_key > ?1
                 ORDER BY event_key LIMIT 256",
            )?.query_map([&after], |row| {
                Ok((row.get::<_,String>(11)?, Observation::read(row)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            let Some((last, _)) = rows.last() else { break };
            after.clone_from(last);
            for (key, observation) in rows {
                changes +=
                    self.save_claude(&mut writer, &key, observation, origin, Scan::Replay)?;
            }
        }
        self.0
            .execute("DELETE FROM claude_observations WHERE origin = ''", [])?;
        Ok(changes)
    }

    fn save_claude(
        &self,
        writer: &mut EventWriter<'_>,
        key: &str,
        mut observation: Observation,
        origin: &str,
        scan: Scan,
    ) -> rusqlite::Result<usize> {
        let mut others = Observation {
            attribution: Attribution::default(),
            usage: Tokens::default(),
            model: None,
            timestamp: i64::MAX,
            fragments: 0,
        };
        let mut revised = false;
        {
            let mut statement = self.0.prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, timestamp, model, fragments,
                        session_key, directory_key, origin
                 FROM claude_observations LEFT JOIN
                    (SELECT * FROM claude_attribution WHERE pending=0) USING(event_key,origin)
        WHERE event_key = ?1 AND (origin = '') = (?2 = '')",
    )?;
            let mut rows = statement.query(params![key, origin])?;
            while let Some(row) = rows.next()? {
                let previous = Observation::read(row)?;
                let file = row.get_ref(11)?.as_str()?;
                if file == origin {
                    let Some(replace) =
                        self.merge_claude_prefix(key, origin, &mut observation, previous, &scan)?
                    else {
                        return Ok(0);
                    };
                    revised = replace;
                } else {
                    others.merge_copy(previous);
                }
            }
        }
        self.store_claude_observation(key, origin, &observation, Evidence::Published)?;
        if origin.is_empty() {
            return Ok(0);
        }
        observation.merge_copy(others);
        if !has_usage(observation.usage) {
            return if revised {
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
        let changes = writer.save_projection(&event, revised)?;
        self.project_attribution(Source::Claude, key, &observation.attribution)?;
        Ok(changes)
    }

    // Only merge appended lines with fragments that actually occur in this
    // prefix. Historical counters retained for display must never enter that
    // accumulator, even across restarts or a second truncation.
    fn merge_claude_prefix(
        &self,
        key: &str,
        origin: &str,
        current: &mut Observation,
        previous: Observation,
        scan: &Scan,
    ) -> rusqlite::Result<Option<bool>> {
        if matches!(scan, Scan::Append) {
            let pending = if origin.is_empty() {
                None
            } else {
                self.0.prepare_cached(
                    "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                            cache_write_tokens, cache_write_extended_tokens, timestamp, model, fragments,
                            session_key, directory_key
                     FROM claude_pending LEFT JOIN
                        (SELECT * FROM claude_attribution WHERE pending=1) USING(event_key,origin)
                     WHERE event_key=?1 AND origin=?2",
                )?.query_row(params![key, origin], Observation::read).optional()?
            };
            let Some(prefix) = pending else {
                current.fragments += previous.fragments;
                current.merge(previous);
                return Ok(Some(false));
            };
            current.fragments += prefix.fragments;
            current.merge(prefix);
        }

        if !current.can_revise(&previous) {
            self.store_claude_observation(key, origin, current, Evidence::Pending)?;
            // Keep the entire published observation, including attribution and
            // time. The pending prefix alone participates in future appends.
            return Ok(None);
        }
        if matches!(scan, Scan::Append) {
            self.0
                .prepare_cached("DELETE FROM claude_pending WHERE event_key=?1 AND origin=?2")?
                .execute(params![key, origin])?;
        }
        // Never carry a reported total into a new set of components.
        current.model = current.model.take().or(previous.model);
        Ok(Some(true))
    }

    fn store_claude_observation(
        &self,
        key: &str,
        origin: &str,
        observation: &Observation,
        evidence: Evidence,
    ) -> rusqlite::Result<()> {
        let sql = match evidence {
            Evidence::Published => {
                "INSERT OR REPLACE INTO claude_observations VALUES
                (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
            }
            Evidence::Pending => {
                "INSERT OR REPLACE INTO claude_pending VALUES
                (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
            }
        };
        let raw = observation.usage;
        self.0.prepare_cached(sql)?.execute(params![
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
        let pending = matches!(evidence, Evidence::Pending);
        let attribution = &observation.attribution;
        if attribution.session.is_some() || attribution.directory.is_some() {
            self.0
                .prepare_cached(
                    "INSERT OR REPLACE INTO claude_attribution VALUES (?1, ?2, ?3, ?4, ?5)",
                )?
                .execute(params![
                    key,
                    origin,
                    pending,
                    attribution.session,
                    attribution.directory
                ])?;
        } else {
            self.0.prepare_cached(
                "DELETE FROM claude_attribution WHERE event_key=?1 AND origin=?2 AND pending=?3"
            )?.execute(params![key, origin, pending])?;
        }
        Ok(())
    }
}
