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
    pub(crate) fn has_claude_history(&self, origin: &str) -> rusqlite::Result<bool> {
        // A v7 origin may still have observations but no v8 prefix checkpoint.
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

    pub(crate) fn claude_conflicts(&self) -> rusqlite::Result<u64> {
        self.connection
            .query_row("SELECT COUNT(*) FROM claude_unverified", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|count| count as u64)
    }
}

enum Scan {
    Append,
    Replay { upgrading: bool },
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
                // Individual zero components can complete a fragment, but
                // a placeholder total must not mask the live input + output.
                copy.usage.total = None;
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
    // v14 could copy a reported total across a complete revision even
    // though the replacement prefix supplied only raw components. Recover
    // exactly those staged observations. A partial prefix cannot tell us
    // the original amount and stays pending until more evidence arrives.
    pub(super) fn repair_claude_totals(&self) -> rusqlite::Result<()> {
        let mut writer = EventWriter::new(&self.0)?;
        let mut after = (String::new(), String::new());
        loop {
            let rows = self.0.prepare_cached(
                "SELECT p.input_tokens,p.output_tokens,p.reported_total,p.cache_read_tokens,
                    p.cache_write_tokens,p.cache_write_extended_tokens,p.timestamp,p.model,p.fragments,
                    a.session_key,a.directory_key,p.origin,p.event_key
                 FROM claude_pending p JOIN claude_observations o USING(origin,event_key)
                 LEFT JOIN claude_attribution a ON a.event_key=p.event_key AND a.origin=p.origin AND a.pending=1
                 WHERE (p.origin,p.event_key)>(?1,?2)
                   AND p.reported_total IS NULL AND o.reported_total IS NOT NULL
                   AND p.input_tokens IS NOT NULL AND p.output_tokens IS NOT NULL
                   AND p.cache_read_tokens IS NOT NULL AND p.cache_write_tokens IS NOT NULL
                   AND (p.fragments,p.timestamp,p.input_tokens,p.output_tokens,p.cache_read_tokens,
                        p.cache_write_tokens,p.cache_write_extended_tokens)
                    IS (o.fragments,o.timestamp,o.input_tokens,o.output_tokens,o.cache_read_tokens,
                        o.cache_write_tokens,o.cache_write_extended_tokens)
                   AND (p.model IS NULL OR p.model=o.model)
                   AND NOT EXISTS (SELECT 1 FROM claude_unverified WHERE event_key=p.event_key)
                 ORDER BY p.origin,p.event_key LIMIT 256")?
                .query_map(params![after.0,after.1],|r| Ok((r.get::<_,String>(11)?,r.get::<_,String>(12)?,Observation::read(r)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if rows.is_empty() {
                return Ok(());
            }
            for (origin, key, current) in rows {
                if normalize_claude_usage(current.usage).is_ok() {
                    self.save_claude(
                        &mut writer,
                        &key,
                        current,
                        &origin,
                        None,
                        Scan::Replay { upgrading: false },
                    )?;
                    self.0.execute(
                        "DELETE FROM claude_pending WHERE origin=?1 AND event_key=?2",
                        params![origin, key],
                    )?;
                }
                after = (origin, key);
            }
        }
    }

    /// Only add missing evidence. Do not run the revision writer for an
    /// unchanged prefix: retained historical counters may exceed that prefix.
    pub(crate) fn backfill_claude_attribution(&self, origin: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO claude_attribution(event_key, origin, pending, session_key, directory_key)
             SELECT s.event_key, ?1, 0, a.session_key, a.directory_key
             FROM claude_observations s
             JOIN claude_attribution a ON a.event_key=s.event_key AND a.origin='' AND a.pending=0
             JOIN claude_observations old ON old.event_key=s.event_key AND old.origin=?1
             WHERE s.origin='' AND (a.session_key IS NOT NULL OR a.directory_key IS NOT NULL)
               AND (s.fragments,s.timestamp,s.model,s.input_tokens,s.output_tokens,s.reported_total,
                    s.cache_read_tokens,s.cache_write_tokens,s.cache_write_extended_tokens)
                IS (old.fragments,old.timestamp,old.model,old.input_tokens,old.output_tokens,old.reported_total,
                    old.cache_read_tokens,old.cache_write_tokens,old.cache_write_extended_tokens)
               AND NOT EXISTS (SELECT 1 FROM claude_pending p WHERE p.origin=?1 AND p.event_key=s.event_key)
               AND NOT EXISTS (SELECT 1 FROM claude_unverified u WHERE u.event_key=s.event_key)
             ON CONFLICT(event_key,origin,pending) DO UPDATE SET
                session_key=COALESCE(session_key, excluded.session_key),
                directory_key=COALESCE(directory_key, excluded.directory_key)
             WHERE session_key IS NULL OR directory_key IS NULL",
            [origin],
        )?;
        // As in merge_copy, a zero-only copy cannot claim someone else's
        // published counters. Merge sessions and directories independently.
        self.0.execute(
            "INSERT INTO event_attribution(source,event_key,session_key,directory_key)
             SELECT 'claude', s.event_key, a.session_key, a.directory_key
             FROM claude_observations s
             JOIN claude_attribution a ON a.event_key=s.event_key AND a.origin=?1 AND a.pending=0
             JOIN usage_events u ON u.source='claude' AND u.event_key=s.event_key
             WHERE s.origin=?1 AND (a.session_key IS NOT NULL OR a.directory_key IS NOT NULL)
               AND EXISTS (SELECT 1 FROM claude_observations staged
                           WHERE staged.origin='' AND staged.event_key=s.event_key)
               AND (s.input_tokens>?2 OR s.output_tokens>?2 OR s.reported_total>?2
                    OR s.cache_read_tokens>?2 OR s.cache_write_tokens>?2 OR s.cache_write_extended_tokens>?2)
             ON CONFLICT(source,event_key) DO UPDATE SET
                session_key=CASE WHEN session_key<>excluded.session_key THEN ''
                                 ELSE COALESCE(session_key,excluded.session_key) END,
                directory_key=CASE WHEN directory_key<>excluded.directory_key THEN ''
                                   ELSE COALESCE(directory_key,excluded.directory_key) END",
            params![origin, encode_count(Some(0))],
        )?;
        self.0
            .execute("DELETE FROM claude_observations WHERE origin=''", [])?;
        Ok(())
    }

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
        legacy_key: Option<&str>,
    ) -> rusqlite::Result<usize> {
        let observation = Observation {
            attribution: attribution.clone(),
            usage,
            model: event.model.clone(),
            timestamp: event.timestamp,
            fragments: 1,
        };
        self.save_claude(
            writer,
            &event.key,
            observation,
            origin,
            legacy_key,
            Scan::Append,
        )
    }

    pub(crate) fn finish_claude_replay(
        &self,
        origin: &str,
        upgrading: bool,
    ) -> rusqlite::Result<usize> {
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
                changes += self.save_claude(
                    &mut writer,
                    &key,
                    observation,
                    origin,
                    None,
                    Scan::Replay { upgrading },
                )?;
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
        legacy_key: Option<&str>,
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
        let mut legacy = false;
        let mut observed = false;
        {
            let mut statement = self.0.prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, timestamp, model, fragments,
                        session_key, directory_key, origin
                 FROM claude_observations LEFT JOIN
                    (SELECT * FROM claude_attribution WHERE pending=0) USING(event_key,origin)
                 WHERE event_key = ?1 AND (origin = '') = (?2 = '')
                 UNION ALL
                 SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                        cache_write_tokens, cache_write_extended_tokens, ?3, model, 0, NULL, NULL, NULL
                 FROM claude_fragments WHERE event_key = ?1 AND ?2 <> ''",
            )?;
            let mut rows = statement.query(params![key, origin, observation.timestamp])?;
            while let Some(row) = rows.next()? {
                observed = true;
                let previous = Observation::read(row)?;
                let file: Option<String> = row.get(11)?;
                if file.as_deref() == Some(origin) {
                    let Some(replace) =
                        self.merge_claude_prefix(key, origin, &mut observation, previous, &scan)?
                    else {
                        return Ok(0);
                    };
                    revised = replace;
                } else if file.is_none()
                    && matches!(scan, Scan::Replay { upgrading: true })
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
                    others.merge_copy(previous);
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
        self.store_claude_observation(key, origin, &observation, Evidence::Published)?;
        if origin.is_empty() {
            return Ok(0);
        }
        observation.merge_copy(others);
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
        let changes = writer.save_projection(&event, replace)?;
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
