use std::collections::{BTreeSet, HashSet};

use rusqlite::{OptionalExtension, params};

use super::{Store, UsageBatch, encode_count, rollouts::read_rollout_event};
use crate::domain::{Source, UsageEvent};
use crate::ingestion::{
    Attribution, CodexDirectory, CodexFork, CodexResponse, Evidence, IngestEvent, IngestRecord,
    PriorEvent, monotonic_merge, scoped_key,
};

const OBSERVED: &str = "event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                        cache_read_tokens, cache_write_tokens, cache_write_extended_tokens";

struct Observation {
    key: String,
    response: String,
    legacy: bool,
    event: UsageEvent,
}

impl Store {
    pub(crate) fn codex_replay_conflicts(&self) -> rusqlite::Result<u64> {
        self.connection
            .query_row("SELECT count(*) FROM codex_replay_conflicts", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|count| count as u64)
    }
}

impl CodexResponse {
    pub(super) fn observation_key(&self) -> String {
        scoped_key(
            if self.explicit_thread {
                "explicit"
            } else {
                "observed"
            },
            &self.thread,
            &format!(
                "{}:{}",
                self.ordinal,
                self.id.as_deref().unwrap_or_default()
            ),
        )
    }
}

impl UsageBatch<'_> {
    /// A downward correction needs a unique physical writer and an unchanged
    /// logical slot. Once another file or offset contributes we cannot safely
    /// subtract its counters, even if that copy later goes offline.
    pub(crate) fn write_codex_file(
        &self,
        records: &[IngestRecord],
        origin: &str,
        replay: bool,
    ) -> rusqlite::Result<usize> {
        let mut changes = 0;
        let mut remember = self.0.prepare_cached(
            "INSERT INTO codex_event_origins VALUES(?1,
                CASE WHEN EXISTS (SELECT 1 FROM usage_events WHERE source='codex' AND event_key=?1)
                     THEN '' ELSE ?2 END,?3)
             ON CONFLICT(event_key) DO UPDATE SET origin=''
             WHERE origin<>'' AND (origin<>?2 OR byte_offset<>?3)",
        )?;
        for record in records {
            let IngestRecord::Usage(current) = record else {
                continue;
            };
            let key = &current.event.key;
            if current.prior_event.is_some()
                || !(key.starts_with("response:") || key.starts_with("event:"))
            {
                continue;
            }
            let offset = current.offset as i64;
            if replay
                && let Some(old) = self
                    .0
                    .prepare_cached(&format!(
                        "SELECT {OBSERVED} FROM usage_events WHERE source='codex' AND event_key=?1
                 AND EXISTS (SELECT 1 FROM codex_event_origins
                     WHERE event_key=?1 AND origin=?2 AND byte_offset=?3)"
                    ))?
                    .query_row(params![key, origin, offset], |r| {
                        read_rollout_event(Source::Codex, r)
                    })
                    .optional()?
                && old != current.event
                && old.timestamp == current.event.timestamp
                && old
                    .model
                    .as_ref()
                    .is_none_or(|_| current.event.model.is_some())
                && crate::ingestion::counter_values(old.tokens)
                    .into_iter()
                    .zip(crate::ingestion::counter_values(current.event.tokens))
                    .all(|(a, b)| a.is_none() || b.is_some())
            {
                changes += self
                    .reconcile_codex_replay(&old, Some(current), origin)?
                    .unwrap_or(0);
            }
            remember.execute(params![key, origin, offset])?;
        }
        Ok(changes + self.write_ingested(records, Some(origin))?)
    }

    // A pre-v15 foreign snapshot had no attribution of its own. Require
    // the exact former projection before retiring that alias. A conflicting
    // local response or an unexplained amount must survive the upgrade.
    pub(super) fn reconcile_codex_replay(
        &self,
        old: &UsageEvent,
        new: Option<&IngestEvent>,
        origin: &str,
    ) -> rusqlite::Result<Option<usize>> {
        let prior = self
            .0
            .prepare_cached(&format!(
                "SELECT {OBSERVED} FROM usage_events WHERE source='codex' AND event_key=?1"
            ))?
            .query_row([&old.key], |r| read_rollout_event(Source::Codex, r))
            .optional()?;
        let Some(prior) = prior else {
            return Ok(Some(0));
        };
        let defer = || -> rusqlite::Result<Option<usize>> {
            self.0
                .prepare_cached("INSERT OR REPLACE INTO codex_replay_conflicts VALUES (?1,?2)")?
                .execute(params![
                    old.key,
                    new.filter(|r| r.event.key != old.key).map(|r| scoped_key(
                        "copy",
                        origin,
                        &r.event.key
                    ))
                ])?;
            Ok(None)
        };
        let Some(new) = new else { return defer() };
        if prior == new.event {
            return Ok(Some(0));
        }
        if prior != *old {
            return defer();
        }
        let moved = old.key != new.event.key;
        let observed = self
            .0
            .prepare_cached("SELECT 1 FROM codex_response_observations WHERE event_key=?1")?
            .exists([&old.key])?;
        if moved {
            if observed
                || self
                    .0
                    .prepare_cached(
                        "SELECT 1 FROM event_attribution WHERE source='codex' AND event_key=?1
                 UNION ALL SELECT 1 FROM codex_attribution WHERE observation_key=?1",
                    )?
                    .exists([&old.key])?
            {
                return defer();
            }
            let target = self
                .0
                .prepare_cached(&format!(
                    "SELECT {OBSERVED} FROM usage_events WHERE source='codex' AND event_key=?1"
                ))?
                .query_row([&new.event.key], |r| read_rollout_event(Source::Codex, r))
                .optional()?;
            if let Some(target) = target
                && (target.timestamp != new.event.timestamp
                    || target.tokens != new.event.tokens
                    || target
                        .model
                        .as_ref()
                        .zip(new.event.model.as_ref())
                        .is_some_and(|(a, b)| a != b))
            {
                return defer();
            }
            self.0.execute(
                "DELETE FROM codex_replay_conflicts WHERE event_key=?1",
                [&old.key],
            )?;
            return self
                .0
                .execute(
                    "DELETE FROM usage_events WHERE source='codex' AND event_key=?1",
                    [&old.key],
                )
                .map(Some);
        }
        if let Evidence::Codex(response) = &new.evidence {
            // Correct a model inherited from the foreign snapshot in
            // the observation as well, or a later rebuild would undo it.
            let key = response.observation_key();
            let raw = self
                .0
                .prepare_cached(&format!(
                    "SELECT {OBSERVED} FROM codex_response_observations
                 WHERE observation_key=?1 AND legacy=0 AND origin=?2"
                ))?
                .query_row(params![key, response.thread], |r| {
                    read_rollout_event(Source::Codex, r)
                })
                .optional()?;
            if raw.as_ref() != Some(old) {
                return defer();
            }
            self.record_observation(&key, &response.thread, response, false, &new.event)?;
            return Ok(Some(0));
        }
        if observed || self.0.prepare_cached(
            "SELECT 1 FROM event_attribution WHERE source='codex' AND event_key=?1 AND session_key IS NOT ?2"
        )?.exists(params![old.key,new.attribution.session])? {
            return defer();
        }
        let t = new.event.tokens;
        self.0
            .execute(
                "UPDATE usage_events SET model=?2,input_tokens=?3,output_tokens=?4,
            total_tokens=?5,cache_read_tokens=?6,cache_write_tokens=?7
            WHERE source='codex' AND event_key=?1",
                params![
                    old.key,
                    new.event.model,
                    encode_count(t.input),
                    encode_count(t.output),
                    encode_count(t.total),
                    encode_count(t.cache_read),
                    encode_count(t.cache_write)
                ],
            )
            .map(Some)
    }

    // Once two valid paths have been observed, even a later switch back
    // cannot establish that the entire session used only one directory.
    pub(super) fn record_codex_context(&self, context: &CodexDirectory) -> rusqlite::Result<()> {
        let changed = self
            .0
            .prepare_cached(
                "INSERT INTO codex_directory_context(session_key,directory_key) VALUES (?1,?2)
             ON CONFLICT(session_key) DO UPDATE SET directory_key=''
             WHERE directory_key<>'' AND directory_key<>excluded.directory_key",
            )?
            .execute(params![context.session, context.directory])?;
        if changed != 0 {
            // A context-only append can retract prior inferences without
            // changing a usage row or any of the directly confirmed keys.
            self.0.execute(
                "UPDATE report_version SET generation=generation+1 WHERE singleton=1",
                [],
            )?;
        }
        Ok(())
    }

    /// An old cursor authorizes inspecting the committed prefix, never
    /// re-ingesting it. Recover only evidence for an exact published event.
    pub(crate) fn backfill_codex_attribution(
        &self,
        records: &[IngestRecord],
    ) -> rusqlite::Result<()> {
        let mut published = self.0.prepare_cached(&format!(
            "SELECT {OBSERVED} FROM usage_events
             WHERE source='codex' AND event_key=?1
               AND NOT EXISTS (SELECT 1 FROM event_attribution WHERE source='codex'
                   AND event_key=?1 AND session_key IS NOT NULL AND session_key<>?2)"
        ))?;
        let mut observed = self.0.prepare_cached(&format!(
            "SELECT {OBSERVED} FROM codex_response_observations
             WHERE observation_key=?1 AND origin=?2 AND ordinal=?3 AND response_id=?4
               AND explicit_thread=?5 AND legacy=0"
        ))?;
        for record in records {
            let item = match record {
                IngestRecord::CodexRepair { .. } => continue,
                IngestRecord::CodexContext { directory, .. } => {
                    if let Some(directory) = directory {
                        self.record_codex_context(directory)?;
                    }
                    continue;
                }
                IngestRecord::Usage(item) => item,
            };
            let Some(session) = item.attribution.session.as_deref() else {
                continue;
            };
            if item.prior_event.is_some() {
                continue;
            }
            let event = &item.event;
            let matches = |old: &UsageEvent| {
                old.timestamp == event.timestamp
                    && old.model == event.model
                    && old.tokens == event.tokens
            };
            let (key, observation) = match &item.evidence {
                Evidence::Codex(response) => {
                    // Never move an inherited child's directory onto the parent.
                    // Also verify the original slot, even for a named response.
                    let ordinal = response.ordinal as i64;
                    let id = response.id.as_deref().unwrap_or_default();
                    let obs = response.observation_key();
                    let Some(previous) = observed
                        .query_row(
                            params![obs, response.thread, ordinal, id, response.explicit_thread],
                            |r| read_rollout_event(Source::Codex, r),
                        )
                        .optional()?
                    else {
                        continue;
                    };
                    if !matches(&previous)
                        || previous.key != codex_event_key(&response.thread, ordinal, id)
                    {
                        continue;
                    }
                    (previous.key, Some(obs))
                }
                Evidence::Direct
                    if event.key.starts_with("response:")
                        || event.key.starts_with("event:")
                        || event.key.starts_with("snapshot:") =>
                {
                    (event.key.clone(), None)
                }
                _ => continue,
            };
            if !published
                .query_row(params![key, session], |r| {
                    read_rollout_event(Source::Codex, r)
                })
                .optional()?
                .as_ref()
                .is_some_and(matches)
            {
                continue;
            }
            if let Some(obs) = observation {
                self.record_codex_evidence(&obs, &item.attribution)?;
                self.merge_codex_attribution(&key, &item.attribution)?;
            } else {
                self.attribute_direct_codex(event, &item.attribution)?;
            }
        }
        Ok(())
    }

    pub(super) fn load_codex_observations(&self) -> rusqlite::Result<()> {
        self.0.execute_batch(
            "INSERT OR IGNORE INTO codex_response_observations
             SELECT 'legacy:' || origin.event_key, origin.origin, origin.ordinal,
                    coalesce(origin.response_id, ''), NOT origin.inferred, 1, origin.event_key,
                    event.timestamp, event.model, event.input_tokens, event.output_tokens,
                    event.total_tokens, event.cache_read_tokens, event.cache_write_tokens,
                    event.cache_write_extended_tokens
             FROM codex_response_origins AS origin
             JOIN usage_events AS event ON event.source = 'codex' AND event.event_key = origin.event_key;
             DELETE FROM codex_response_origins;",
        )
    }

    pub(super) fn record_codex_fork(&self, fork: &CodexFork) -> rusqlite::Result<usize> {
        let Ok(cutoff) = i64::try_from(fork.cutoff) else {
            return Ok(0);
        };
        let cycle: bool = self
            .0
            .prepare_cached(
                "WITH RECURSIVE ancestors(thread) AS (
                SELECT ?1 UNION
                SELECT f.parent FROM codex_forks AS f JOIN ancestors AS a USING(thread)
             ) SELECT EXISTS(SELECT 1 FROM ancestors WHERE thread = ?2)",
            )?
            .query_row(params![fork.parent, fork.thread], |row| row.get(0))?;
        if cycle
            || self
                .0
                .prepare_cached("INSERT OR IGNORE INTO codex_forks VALUES (?1, ?2, ?3)")?
                .execute(params![fork.thread, fork.parent, cutoff])?
                == 0
        {
            return Ok(0);
        }

        let mut changes = 0;
        loop {
            let ordinals = self
                .0
                .prepare_cached(
                    "SELECT DISTINCT ordinal FROM codex_response_observations
                 WHERE origin = ?1 AND ordinal < ?2 AND explicit_thread = 0 LIMIT 256",
                )?
                .query_map(params![fork.thread, cutoff], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if ordinals.is_empty() {
                return Ok(changes);
            }
            for ordinal in ordinals {
                let origin = self.original_thread(&fork.thread, ordinal)?;
                let mut keys: BTreeSet<String> = self
                    .0
                    .prepare_cached(
                        "SELECT DISTINCT event_key FROM codex_response_observations
                     WHERE origin = ?1 AND ordinal = ?2 AND explicit_thread = 0",
                    )?
                    .query_map(params![fork.thread, ordinal], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                self.0
                    .prepare_cached(
                        "UPDATE codex_response_observations SET origin = ?3
                     WHERE origin = ?1 AND ordinal = ?2 AND explicit_thread = 0",
                    )?
                    .execute(params![fork.thread, ordinal, origin])?;
                self.assign_codex_slot(&fork.thread, ordinal, &mut keys)?;
                self.assign_codex_slot(&origin, ordinal, &mut keys)?;
                changes += self.rebuild_codex_projections(keys)?;
            }
        }
    }

    pub(super) fn write_codex_response(
        &self,
        event: &UsageEvent,
        response: &CodexResponse,
        prior: Option<&PriorEvent>,
        attribution: &Attribution,
    ) -> rusqlite::Result<usize> {
        let ordinal = response.ordinal as i64;
        let origin = if response.explicit_thread {
            response.thread.clone()
        } else {
            self.original_thread(&response.thread, ordinal)?
        };
        let id = response.id.as_deref().unwrap_or_default();
        let natural_key = codex_event_key(&origin, ordinal, id);
        self.remember_untracked_alias(&event.key, &origin, response)?;
        if let Some(PriorEvent::Inherited(alias)) = prior
            && alias != &event.key
        {
            self.remember_untracked_alias(alias, &origin, response)?;
        }
        if natural_key != event.key {
            self.remember_untracked_alias(&natural_key, &origin, response)?;
        }

        let observation = response.observation_key();
        let previous = self
            .0
            .prepare_cached(&format!(
                "SELECT {OBSERVED} FROM codex_response_observations WHERE observation_key = ?1",
            ))?
            .query_row([&observation], |row| read_rollout_event(Source::Codex, row))
            .optional()?;
        let mut normalized = event.clone();
        normalized.key = natural_key;
        if let Some(previous) = &previous {
            normalized.key.clone_from(&previous.key);
            merge_observation(&mut normalized, previous);
        }
        if previous.as_ref() != Some(&normalized) {
            self.record_observation(&observation, &origin, response, false, &normalized)?;
        }
        self.record_codex_evidence(&observation, attribution)?;
        let mut keys = BTreeSet::new();
        self.assign_codex_slot(&origin, ordinal, &mut keys)?;
        self.rebuild_codex_projections(keys)
    }

    pub(super) fn repair_codex_ordinals(&self) -> rusqlite::Result<()> {
        let mut after = (String::new(), -1);
        loop {
            let slots = self
                .0
                .prepare_cached(
                    "SELECT origin, ordinal FROM codex_response_observations
                 WHERE (origin, ordinal) > (?1, ?2) GROUP BY origin, ordinal
                 HAVING min(response_id) = '' AND max(response_id) <> ''
                 ORDER BY origin, ordinal LIMIT 256",
                )?
                .query_map(params![after.0, after.1], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let Some(last) = slots.last() else {
                return Ok(());
            };
            after.clone_from(last);
            for (origin, ordinal) in slots {
                let mut keys = BTreeSet::new();
                self.assign_codex_slot(&origin, ordinal, &mut keys)?;
                self.rebuild_codex_projections(keys)?;
            }
        }
    }

    fn remember_untracked_alias(
        &self,
        alias: &str,
        origin: &str,
        response: &CodexResponse,
    ) -> rusqlite::Result<()> {
        let event = self
            .0
            .prepare_cached(&format!(
                "SELECT {OBSERVED} FROM usage_events WHERE source = 'codex' AND event_key = ?1
             AND NOT EXISTS(SELECT 1 FROM codex_response_observations WHERE event_key = ?1)",
            ))?
            .query_row([alias], |row| read_rollout_event(Source::Codex, row))
            .optional()?;
        if let Some(event) = event {
            self.record_observation(&format!("legacy:{alias}"), origin, response, true, &event)?;
        }
        Ok(())
    }

    fn record_observation(
        &self,
        observation: &str,
        origin: &str,
        response: &CodexResponse,
        legacy: bool,
        event: &UsageEvent,
    ) -> rusqlite::Result<()> {
        self.0.prepare_cached(
            "INSERT INTO codex_response_observations VALUES
                (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(observation_key) DO UPDATE SET
                origin = excluded.origin, timestamp = excluded.timestamp, model = excluded.model,
                input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
                total_tokens = excluded.total_tokens, cache_read_tokens = excluded.cache_read_tokens,
                cache_write_tokens = excluded.cache_write_tokens,
                cache_write_extended_tokens = excluded.cache_write_extended_tokens",
        )?.execute(params![
            observation, origin, response.ordinal as i64, response.id.as_deref().unwrap_or_default(),
            response.explicit_thread, legacy, event.key, event.timestamp, event.model,
            encode_count(event.tokens.input), encode_count(event.tokens.output),
            encode_count(event.tokens.total), encode_count(event.tokens.cache_read),
            encode_count(event.tokens.cache_write), encode_count(event.tokens.cache_write_extended),
        ])?;
        Ok(())
    }

    fn assign_codex_slot(
        &self,
        origin: &str,
        ordinal: i64,
        keys: &mut BTreeSet<String>,
    ) -> rusqlite::Result<()> {
        let observations = self
            .0
            .prepare_cached(&format!(
                "SELECT {OBSERVED}, observation_key, response_id, legacy
             FROM codex_response_observations WHERE origin = ?1 AND ordinal = ?2",
            ))?
            .query_map(params![origin, ordinal], |row| {
                Ok(Observation {
                    event: read_rollout_event(Source::Codex, row)?,
                    key: row.get(9)?,
                    response: row.get(10)?,
                    legacy: row.get(11)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let ids: BTreeSet<_> = observations
            .iter()
            .map(|item| item.response.as_str())
            .filter(|id| !id.is_empty())
            .collect();
        let single_id = (ids.len() == 1).then(|| *ids.first().unwrap());
        for item in &observations {
            keys.insert(item.event.key.clone());
            if item.legacy && reconstructed(item, &observations) {
                self.0
                    .prepare_cached(
                        "DELETE FROM codex_response_observations WHERE observation_key = ?1",
                    )?
                    .execute([&item.key])?;
                continue;
            }
            let id = if item.response.is_empty() {
                single_id.unwrap_or_default()
            } else {
                &item.response
            };
            let expected = codex_event_key(origin, ordinal, id);
            if expected != item.event.key {
                self.0.prepare_cached(
                    "UPDATE codex_response_observations SET event_key = ?2 WHERE observation_key = ?1",
                )?.execute(params![item.key, expected])?;
                keys.insert(expected);
            }
        }
        Ok(())
    }

    fn rebuild_codex_projections(&self, keys: BTreeSet<String>) -> rusqlite::Result<usize> {
        let mut changes = 0;
        for key in keys {
            let mut statement = self.0.prepare_cached(&format!(
                "SELECT {OBSERVED}, origin, session_key, directory_key
                 FROM codex_response_observations LEFT JOIN codex_attribution USING(observation_key)
                 WHERE event_key = ?1",
            ))?;
            let mut rows = statement.query([&key])?;
            let mut next = None;
            let mut attribution = self.codex_evidence(&key)?;
            while let Some(row) = rows.next()? {
                let seen = read_rollout_event(Source::Codex, row)?;
                if let Some(event) = &mut next {
                    merge_observation(event, &seen);
                } else {
                    next = Some(seen);
                }
                // Only a verified observation can vouch for the final
                // thread. A fork can move its usage but not its cwd.
                if let Some(context) = row.get::<_, Option<String>>(10)? {
                    let origin: String = row.get(9)?;
                    let mut proof = Attribution::session(Source::Codex, &origin);
                    if proof.session.as_ref() == Some(&context) {
                        proof.directory = row.get(11)?;
                    }
                    attribution.merge(proof);
                }
            }
            let previous = self
                .0
                .prepare_cached(&format!(
                    "SELECT {OBSERVED} FROM usage_events WHERE source = 'codex' AND event_key = ?1",
                ))?
                .query_row([&key], |row| read_rollout_event(Source::Codex, row))
                .optional()?;
            if next != previous {
                changes += self
                    .0
                    .prepare_cached(
                        "DELETE FROM usage_events WHERE source = 'codex' AND event_key = ?1",
                    )?
                    .execute([&key])?;
                if let Some(event) = &next {
                    changes += self.write(std::slice::from_ref(event))?;
                }
            }
            if next.is_some() {
                self.project_attribution(Source::Codex, &key, &attribution)?;
            } else {
                self.0
                    .prepare_cached("DELETE FROM codex_attribution WHERE observation_key=?1")?
                    .execute([&key])?;
            }
        }
        Ok(changes)
    }

    fn original_thread(&self, thread: &str, ordinal: i64) -> rusqlite::Result<String> {
        let mut origin = thread.to_owned();
        let mut seen = HashSet::new();
        let mut parents = self
            .0
            .prepare_cached("SELECT parent FROM codex_forks WHERE thread = ?1 AND ?2 < cutoff")?;
        while let Some(parent) = parents
            .query_row(params![origin, ordinal], |row| row.get::<_, String>(0))
            .optional()?
        {
            if !seen.insert(origin) {
                return Ok(thread.to_owned());
            }
            origin = parent;
        }
        Ok(origin)
    }
}

fn codex_event_key(origin: &str, ordinal: i64, response: &str) -> String {
    if response.is_empty() {
        scoped_key("ordinal", origin, &ordinal.to_string())
    } else {
        scoped_key("response", origin, response)
    }
}

fn merge_observation(left: &mut UsageEvent, right: &UsageEvent) {
    left.timestamp = left.timestamp.min(right.timestamp);
    left.tokens = monotonic_merge(left.tokens, right.tokens);
    if let Some(model) = &right.model
        && left.model.as_ref().is_none_or(|current| model < current)
    {
        left.model = Some(model.clone());
    }
}

fn reconstructed(legacy: &Observation, observations: &[Observation]) -> bool {
    let mut raw = observations
        .iter()
        .filter(|item| !item.legacy && item.response == legacy.response);
    let Some(first) = raw.next() else {
        return false;
    };
    let mut combined = first.event.clone();
    let mut matching_model = combined.model == legacy.event.model;
    for item in raw {
        matching_model |= item.event.model == legacy.event.model;
        merge_observation(&mut combined, &item.event);
    }
    let explains = |event: &UsageEvent, model_seen: bool| {
        event.timestamp == legacy.event.timestamp
            && event.tokens == legacy.event.tokens
            && if legacy.event.model.is_some() {
                model_seen
            } else {
                event.model.is_none()
            }
    };
    if explains(&combined, matching_model) {
        return true;
    }
    // Older ID projections retained the first known model, and may also
    // contain contributions from a nameless observation.
    for item in observations
        .iter()
        .filter(|item| !item.legacy && item.response.is_empty())
    {
        matching_model |= item.event.model == legacy.event.model;
        merge_observation(&mut combined, &item.event);
    }
    explains(&combined, matching_model)
}
