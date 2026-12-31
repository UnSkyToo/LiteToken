use std::collections::{BTreeSet, HashSet};

use rusqlite::{
    Error, OptionalExtension, Row, params,
    types::{Type, ValueRef},
};

mod pricing;
mod snapshots;
pub(crate) use snapshots::ResponseIndex;

use super::{Store, UsageBatch, encode_count, rollouts::read_rollout_event, write::EventWriter};
use crate::domain::{Source, UsageEvent};
use crate::ingestion::cursor::{ModelSource, ResponseProof};
use crate::ingestion::{
    Attribution, CodexDirectory, CodexFork, CodexResponse, Evidence, IngestEvent, IngestRecord,
    monotonic_merge, scoped_key,
};

const OBSERVED: &str = "event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                        cache_read_tokens, cache_write_tokens, cache_write_extended_tokens";

struct Observation {
    key: String,
    response: String,
    event: UsageEvent,
}

#[derive(Debug)]
pub(crate) struct LegacyCodexModel;

impl std::fmt::Display for LegacyCodexModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported legacy Codex model encoding")
    }
}

impl std::error::Error for LegacyCodexModel {}

impl UsageBatch<'_> {
    // Only observation queries use this decoder. Never reinterpret BLOBs in
    // usage_events or accept a legacy value in place of the expected text.
    fn read_observation(&self, row: &Row<'_>) -> rusqlite::Result<UsageEvent> {
        read_rollout_event(Source::Codex, row).map_err(|error| {
            if matches!(error, Error::InvalidColumnType(2, _, Type::Blob))
                && self.has_legacy_model(row).unwrap_or(false)
            {
                Error::FromSqlConversionFailure(2, Type::Blob, Box::new(LegacyCodexModel))
            } else {
                error
            }
        })
    }

    // A development build stored the negated tag as the event revision.
    // Verify that exact pair by primary key in the same transaction.
    fn has_legacy_model(&self, row: &Row<'_>) -> rusqlite::Result<bool> {
        let ValueRef::Blob([tag @ 1..=4, bytes @ ..]) = row.get_ref(2)? else {
            return Ok(false);
        };
        let Ok(name) = std::str::from_utf8(bytes) else {
            return Ok(false);
        };
        if name.trim().is_empty() || name.contains(char::is_control) {
            return Ok(false);
        }
        self.0
            .prepare(
                "SELECT 1 FROM usage_events WHERE source='codex' AND event_key=?1
                 AND typeof(model)='text' AND model=?2
                 AND typeof(source_revision)='integer' AND source_revision=?3",
            )?
            .exists(params![row.get::<_, String>(0)?, name, -i64::from(*tag)])
    }

    // Inference and history recovery must verify the same explicit response
    // against the observations in the transaction publishing the hint.
    pub(super) fn matches_codex_response(
        &self,
        r: &CodexResponse,
        event: &UsageEvent,
    ) -> rusqlite::Result<bool> {
        let observed = self
            .0
            .prepare_cached(
                "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                        cache_read_tokens,cache_write_tokens,cache_write_extended_tokens
                 FROM codex_response_observations
                 WHERE observation_key=?1 AND origin=?2 AND ordinal=?3 AND response_id=?4
                   AND explicit_thread=1",
            )?
            .query_row(
                params![r.observation_key(), r.thread, r.ordinal as i64, r.id],
                |row| self.read_observation(row),
            )
            .optional()?;
        Ok(observed.as_ref() == Some(event))
    }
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
    /// Revising a primary requires a unique physical writer and an unchanged
    /// slot. Replacing provisional snapshots requires proof of the entire
    /// projection before the primary is written.
    pub(crate) fn write_codex_file(
        &self,
        records: &[IngestRecord],
        file: &str,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
        replay: bool,
        finish: bool,
    ) -> rusqlite::Result<usize> {
        let mut changes = 0;
        index.begin(records.iter().flat_map(|record| {
            let (key, enclosing) = match record {
                IngestRecord::Usage(item) => (
                    Some(item.event.key.as_str()),
                    item.enclosing_response.as_deref(),
                ),
                IngestRecord::CodexHint(event, _) => (Some(event.key.as_str()), None),
                IngestRecord::CodexContext { .. } => (None, None),
            };
            key.into_iter().chain(enclosing)
        }));
        let mut prices = pricing::Prices::new(file);
        let mut writer = EventWriter::new(&self.0)?;
        let mut remember = self.0.prepare_cached(
            "INSERT INTO codex_event_origins VALUES(?1,
                CASE WHEN EXISTS (SELECT 1 FROM usage_events WHERE source='codex' AND event_key=?1)
                     THEN '' ELSE ?2 END,?3)
             ON CONFLICT(event_key) DO UPDATE SET origin=''
             WHERE origin<>'' AND (origin<>?2 OR byte_offset<>?3)",
        )?;
        for record in records {
            if let IngestRecord::CodexHint(event, basis) = record {
                prices.remember(self, proof, index, event, basis, pricing::Input::Hint)?;
                continue;
            }
            let IngestRecord::Usage(current) = record else {
                changes += self.write_record(&mut writer, record, &proof.origin)?;
                continue;
            };
            let key = &current.event.key;
            if let Evidence::Codex(response) = &current.evidence
                && response.id.is_none()
                && let Some(basis) = &current.model_basis
            {
                proof.remember_ordinal(response.observation_key(), &current.event, basis);
            }
            if current.prior_event.is_some()
                || !(key.starts_with("response:") || key.starts_with("event:"))
            {
                changes += self.write_record(&mut writer, record, &proof.origin)?;
                continue;
            }
            if let Some(enclosing) = &current.enclosing_response {
                changes += self.supersede_snapshot(enclosing, proof, true, index)?;
                prices.touch(enclosing);
            }
            if matches!(current.evidence, Evidence::CodexSnapshot { .. }) {
                let accepted = self.accept_snapshot(current, proof, index)?;
                if let Some(basis) = &current.model_basis {
                    let input = if accepted {
                        pricing::Input::Standalone
                    } else {
                        pricing::Input::Hint
                    };
                    prices.remember(self, proof, index, &current.event, basis, input)?;
                }
                if !accepted {
                    continue;
                }
            } else if key.starts_with("response:") {
                changes += self.supersede_snapshot(key, proof, false, index)?;
            }
            let origin = &proof.origin;
            let offset = current.offset as i64;
            let old = if replay {
                self.0
                    .prepare_cached(&format!(
                        "SELECT {OBSERVED} FROM usage_events WHERE source='codex' AND event_key=?1
                 AND EXISTS (SELECT 1 FROM codex_event_origins
                     WHERE event_key=?1 AND origin=?2 AND byte_offset=?3)"
                    ))?
                    .query_row(params![key, origin, offset], |r| {
                        let mut prior = read_rollout_event(Source::Codex, r)?;
                        // Replay compares raw reports. A projected price must
                        // neither block nor authorize a counter correction.
                        if !matches!(current.evidence, Evidence::CodexSnapshot { .. }) {
                            proof.restore_report(&mut prior);
                        }
                        Ok(prior)
                    })
                    .optional()?
            } else {
                None
            };
            // A missing name is a valid correction of an otherwise identical
            // primary. Do not relax the completeness check for counter edits.
            let withdrawn = if let Some(old) = &old
                && old.model.is_some()
                && old.timestamp == current.event.timestamp
                && old.tokens == current.event.tokens
                && current.model_basis.as_ref().is_some_and(|basis| {
                    !matches!(
                        basis.source,
                        ModelSource::Reported | ModelSource::Snapshot { .. }
                    )
                }) {
                self.matches_replay_slot(old, current)?
            } else {
                false
            };
            if let Some(basis) = &current.model_basis
                && !matches!(current.evidence, Evidence::CodexSnapshot { .. })
            {
                let input = pricing::Input::Primary {
                    replay,
                    offset: current.offset,
                    withdrawn,
                };
                prices.remember(self, proof, index, &current.event, basis, input)?;
            }
            if let Some(old) = old
                && old != current.event
                && old.timestamp == current.event.timestamp
                && (withdrawn || old.model.is_none() || current.event.model.is_some())
                && crate::ingestion::counter_values(old.tokens)
                    .into_iter()
                    .zip(crate::ingestion::counter_values(current.event.tokens))
                    .all(|(a, b)| a.is_none() || b.is_some())
            {
                if withdrawn || self.matches_replay_slot(&old, current)? {
                    changes += self.reconcile_codex_replay(&old, current)?;
                } else {
                    self.0
                        .prepare_cached("INSERT OR IGNORE INTO codex_replay_conflicts VALUES (?1)")?
                        .execute([key])?;
                }
            }
            remember.execute(params![key, proof.origin, offset])?;
            changes += self.write_record(&mut writer, record, &proof.origin)?;
        }
        for key in writer.rebuilt {
            prices.touch(&key);
        }
        changes += prices.publish(self, proof, index)?;
        if finish {
            changes += self.retire_models(file, proof, index)?;
        }
        Ok(changes)
    }

    fn matches_replay_slot(&self, old: &UsageEvent, new: &IngestEvent) -> rusqlite::Result<bool> {
        if let Evidence::Codex(response) = &new.evidence {
            let key = response.observation_key();
            let raw = self
                .0
                .prepare_cached(&format!(
                    "SELECT {OBSERVED} FROM codex_response_observations
WHERE observation_key=?1 AND origin=?2"
                ))?
                .query_row(params![key, response.thread], |r| self.read_observation(r))
                .optional()?;
            return Ok(raw.as_ref() == Some(old));
        }
        let observed = self
            .0
            .prepare_cached("SELECT 1 FROM codex_response_observations WHERE event_key=?1")?
            .exists([&old.key])?;
        Ok(!observed && !self.0.prepare_cached(
            "SELECT 1 FROM event_attribution WHERE source='codex' AND event_key=?1 AND session_key IS NOT ?2"
        )?.exists(params![old.key,new.attribution.session])?)
    }

    // Only the writer of a verified slot may revise its counters.
    fn reconcile_codex_replay(
        &self,
        old: &UsageEvent,
        new: &IngestEvent,
    ) -> rusqlite::Result<usize> {
        if let Evidence::Codex(response) = &new.evidence {
            // Revise the observation first so the next projection keeps the correction.
            self.record_observation(
                &response.observation_key(),
                &response.thread,
                response,
                &new.event,
            )?;
            return Ok(0);
        }
        let t = new.event.tokens;
        self.0.execute(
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

    pub(super) fn record_codex_fork(
        &self,
        fork: &CodexFork,
        rebuilt: &mut BTreeSet<String>,
    ) -> rusqlite::Result<usize> {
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
                changes += self.rebuild_codex_projections(keys, rebuilt)?;
            }
        }
    }

    pub(super) fn write_codex_response(
        &self,
        event: &UsageEvent,
        response: &CodexResponse,
        attribution: &Attribution,
        rebuilt: &mut BTreeSet<String>,
    ) -> rusqlite::Result<usize> {
        let ordinal = response.ordinal as i64;
        let origin = if response.explicit_thread {
            response.thread.clone()
        } else {
            self.original_thread(&response.thread, ordinal)?
        };
        let id = response.id.as_deref().unwrap_or_default();
        let natural_key = codex_event_key(&origin, ordinal, id);
        let observation = response.observation_key();
        let previous = self
            .0
            .prepare_cached(&format!(
                "SELECT {OBSERVED} FROM codex_response_observations WHERE observation_key = ?1",
            ))?
            .query_row([&observation], |row| self.read_observation(row))
            .optional()?;
        let mut normalized = event.clone();
        normalized.key = natural_key;
        if let Some(previous) = &previous {
            normalized.key.clone_from(&previous.key);
            merge_observation(&mut normalized, previous);
        }
        if previous.as_ref() != Some(&normalized) {
            self.record_observation(&observation, &origin, response, &normalized)?;
        }
        self.record_codex_evidence(&observation, attribution)?;
        // Don't replace the price of an unrelated response that happens
        // to occupy this ordinal. Rebuild this report and any moved slots.
        let mut keys = BTreeSet::from([normalized.key]);
        self.assign_codex_slot(&origin, ordinal, &mut keys)?;
        self.rebuild_codex_projections(keys, rebuilt)
    }

    fn record_observation(
        &self,
        observation: &str,
        origin: &str,
        response: &CodexResponse,
        event: &UsageEvent,
    ) -> rusqlite::Result<()> {
        self.0.prepare_cached(
            "INSERT INTO codex_response_observations VALUES
(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(observation_key) DO UPDATE SET
                origin = excluded.origin, timestamp = excluded.timestamp, model = excluded.model,
                input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
                total_tokens = excluded.total_tokens, cache_read_tokens = excluded.cache_read_tokens,
                cache_write_tokens = excluded.cache_write_tokens,
                cache_write_extended_tokens = excluded.cache_write_extended_tokens",
        )?.execute(params![
            observation, origin, response.ordinal as i64, response.id.as_deref().unwrap_or_default(),
response.explicit_thread, event.key, event.timestamp, event.model,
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
                "SELECT {OBSERVED}, observation_key, response_id
             FROM codex_response_observations WHERE origin = ?1 AND ordinal = ?2",
            ))?
            .query_map(params![origin, ordinal], |row| {
                Ok(Observation {
                    event: self.read_observation(row)?,
                    key: row.get(9)?,
                    response: row.get(10)?,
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
            let id = if item.response.is_empty() {
                single_id.unwrap_or_default()
            } else {
                &item.response
            };
            let expected = codex_event_key(origin, ordinal, id);
            if expected != item.event.key {
                keys.insert(item.event.key.clone());
                self.0.prepare_cached(
                    "UPDATE codex_response_observations SET event_key = ?2 WHERE observation_key = ?1",
                )?.execute(params![item.key, expected])?;
                keys.insert(expected);
            }
        }
        Ok(())
    }

    fn rebuild_codex_projections(
        &self,
        keys: BTreeSet<String>,
        rebuilt: &mut BTreeSet<String>,
    ) -> rusqlite::Result<usize> {
        let mut changes = 0;
        for key in keys {
            let mut statement = self.0.prepare_cached(&format!(
                "SELECT {OBSERVED}, origin, session_key, directory_key
                 FROM codex_response_observations LEFT JOIN codex_attribution USING(observation_key)
                 WHERE event_key = ?1",
            ))?;
            let mut rows = statement.query([&key])?;
            let previous = self
                .0
                .prepare_cached(&format!(
                    "SELECT {OBSERVED} FROM usage_events WHERE source = 'codex' AND event_key = ?1",
                ))?
                .query_row([&key], |row| read_rollout_event(Source::Codex, row))
                .optional()?;
            // A response ID can occur both in an unnumbered snapshot and in
            // an ordinal slot. Only direct evidence belongs to the key itself.
            // Rebuilding the slot must not discard that response's counters.
            let mut attribution = self.codex_evidence(&key)?;
            let mut next = if attribution.session.is_some() {
                previous.clone()
            } else {
                None
            };
            while let Some(row) = rows.next()? {
                let seen = self.read_observation(row)?;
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
                if key.starts_with("response:") {
                    rebuilt.insert(key);
                }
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
