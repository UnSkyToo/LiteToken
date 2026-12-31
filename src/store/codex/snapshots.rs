use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};

mod parts;

use super::{OBSERVED, UsageBatch, read_rollout_event};
use crate::domain::{Cursor, Source, Tokens, UsageEvent, fingerprint};
use crate::ingestion::{
    Evidence, IngestEvent,
    cursor::{
        ProvisionalSnapshots, ResponseProof, SharedResponse, SnapshotSlot, checked_rollout_cursor,
    },
    monotonic_merge,
};

fn identity(key: &str) -> String {
    fingerprint(Source::Codex, "response", key)
}

pub(super) struct Slot {
    pub origin: String,
    pub offset: u64,
}

// A scan needs one lookup per physical snapshot writer, plus exceptions for
// foreign or shared IDs. Never retain every independent snapshot in the index.
// Pin the peers already read in this batch. Additional peers contribute
// only the evidence for requested response keys to a bounded spool.
#[derive(Default)]
pub(crate) struct ResponseIndex {
    pub(super) pending_prices: Option<HashSet<String>>,
    pub(super) attached_ordinals: Option<HashMap<String, std::collections::BTreeSet<String>>>,
    loaded: bool,
    // A bounded negative filter across scans, including offline cursors.
    // A hit (including a collision) always falls back to the original SQL
    // lookup and complete, ordered evidence. Never reuse a price or count.
    possible: Option<(i64, HashSet<u64>)>,
    files: HashMap<String, Vec<String>>,
    sources: HashMap<String, Vec<String>>,
    cached: Vec<(String, usize, ResponseProof)>,
    pinned: usize,
    parts: parts::Parts,
}

#[cfg(test)]
thread_local! {
    static DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HIGH_WATER: std::cell::Cell<(usize, u64)> = const { std::cell::Cell::new((0,0)) };
}

impl ResponseIndex {
    pub(crate) fn resume(version: i64, keys: Option<HashSet<u64>>) -> Self {
        Self {
            possible: keys.map(|set| (version, set)),
            ..Self::default()
        }
    }

    pub(crate) fn filter(self) -> Option<HashSet<u64>> {
        const LIMIT: usize = 65_536;
        let mut keys = if self.loaded {
            HashSet::new()
        } else {
            self.possible?.1
        };
        for key in self.sources.keys() {
            if keys.len() >= LIMIT {
                return None;
            }
            keys.insert(crate::ingestion::hash_bytes(key.as_bytes()));
        }
        Some(keys)
    }

    #[cfg(test)]
    pub(crate) fn take_decodes() -> usize {
        DECODES.take()
    }
    #[cfg(test)]
    pub(crate) fn take_high_water() -> (usize, u64) {
        HIGH_WATER.take()
    }

    // Resolve anonymous slots after the last reassignment, including keys
    // brought back by an owner withdrawal or a fork. Price publication uses
    // this same ordered list, so the mappings are read only once.
    pub(super) fn prepare_prices<'a>(
        &mut self,
        batch: &UsageBatch<'_>,
        keys: impl Iterator<Item = &'a str>,
    ) -> rusqlite::Result<std::collections::VecDeque<Vec<String>>> {
        let mut query = batch.0.prepare_cached(
            "SELECT observation_key FROM codex_response_observations
             WHERE event_key=?1 AND response_id=''",
        )?;
        let mut responses = Vec::new();
        let mut slots = std::collections::VecDeque::new();
        let mut bytes = 0;
        for key in keys.take(512) {
            if bytes != 0 && bytes + key.len() > 4 * 1024 * 1024 {
                break;
            }
            bytes += key.len();
            responses.push(key);
            let mut observations = Vec::new();
            let mut rows = query.query([key])?;
            while let Some(row) = rows.next()? {
                let observation = row.get_ref(0)?.as_str()?;
                bytes += observation.len();
                observations.push(observation.to_owned());
            }
            slots.push_back(observations);
        }
        let requested = responses
            .into_iter()
            .chain(slots.iter().flatten().map(String::as_str));
        if !requested.clone().all(|key| self.parts.covers(key)) {
            self.begin(requested);
        }
        Ok(slots)
    }

    pub(super) fn begin<'a>(&mut self, keys: impl Iterator<Item = &'a str>) {
        self.pinned = 0;
        self.parts = parts::Parts::new(keys);
    }

    fn replace(&mut self, file: &str, proof: &ResponseProof) {
        self.cached.retain(|(key, _, _)| key != file);
        if let Some(old) = self.files.remove(file) {
            for id in old {
                if let Some(list) = self.sources.get_mut(&id) {
                    list.retain(|entry| entry != file);
                    if list.is_empty() {
                        self.sources.remove(&id);
                    }
                }
            }
        }
        // The first report may live only in the second file's proof.
        // Index that dependency by physical owner as well as response.
        let carried: HashSet<_> = proof
            .pricing
            .iter()
            .flat_map(|m| m.values())
            .flat_map(|p| p.claims.iter().filter_map(|c| c.carried_from.as_ref()))
            .collect();
        let ids: Vec<_> = (!proof.snapshots.is_empty())
            .then_some(&proof.origin)
            .into_iter()
            .chain(carried)
            .chain(&proof.foreign)
            .chain(proof.shared.keys())
            .chain(proof.pricing.iter().flat_map(|models| models.keys()))
            .chain(proof.ordinal_models.keys())
            .cloned()
            .collect();
        if !ids.is_empty() {
            for id in &ids {
                self.sources
                    .entry(id.clone())
                    .or_default()
                    .push(file.to_owned());
            }
            self.files.insert(file.to_owned(), ids);
        }
    }

    pub(crate) fn committed(&mut self, file: &str, proof: &ResponseProof) {
        self.parts = parts::Parts::default();
        self.pinned = 0;
        if !proof.unverified_history
            && proof.prior_end.is_none()
            && let Some(pending) = &mut self.pending_prices
        {
            pending.remove(file);
        }
        if self.loaded || self.possible.is_some() {
            self.replace(file, proof);
        }
    }

    fn proof(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<(usize, ResponseProof)>> {
        #[cfg(test)]
        DECODES.set(DECODES.get() + 1);
        let cursor = Cursor {
            offset: row.get::<_, i64>(0)? as u64,
            state: row.get(1)?,
            guard: row.get(2)?,
        };
        Ok(checked_rollout_cursor(Source::Codex, &cursor)
            .ok()
            .and_then(|(verified, _)| verified)
            .and_then(|saved| saved.responses)
            .map(|p| (cursor.state.len(), p)))
    }

    fn any(
        &mut self,
        batch: &UsageBatch<'_>,
        id: &str,
        matches: impl Fn(&ResponseProof) -> bool,
    ) -> rusqlite::Result<bool> {
        self.visit(batch, id, "", matches)
    }

    pub(super) fn visit(
        &mut self,
        batch: &UsageBatch<'_>,
        id: &str,
        exclude: &str,
        matches: impl FnMut(&ResponseProof) -> bool,
    ) -> rusqlite::Result<bool> {
        self.visit_key(batch, id, id, exclude, matches)
    }

    fn visit_key(
        &mut self,
        batch: &UsageBatch<'_>,
        id: &str,
        key: &str,
        exclude: &str,
        mut matches: impl FnMut(&ResponseProof) -> bool,
    ) -> rusqlite::Result<bool> {
        if !self.loaded {
            if let Some((version, keys)) = &self.possible
                && !keys.contains(&crate::ingestion::hash_bytes(id.as_bytes()))
                && !self.sources.contains_key(id)
                && *version == super::super::cursor::version(&batch.0)?
            {
                return Ok(false);
            }
            // The committed rows already include new peers from this scan.
            self.possible = None;
            self.sources.clear();
            self.files.clear();
            let mut statement = batch.0.prepare_cached(
                "SELECT byte_offset,state,guard,cursor_key FROM sync_cursors
                 WHERE cursor_key GLOB 'codex:*' AND
                     (instr(state,'\"snapshots\"') OR instr(state,'\"foreign\"') OR instr(state,'\"shared\"')
                      OR instr(state,'\"pricing\":{\"') OR instr(state,'\"ordinal_models\"'))",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                if let Some((_, proof)) = Self::proof(row)? {
                    self.replace(&row.get::<_, String>(3)?, &proof);
                }
            }
            self.loaded = true;
        }
        let Some(files) = self.sources.get(id) else {
            return Ok(false);
        };
        for file in files {
            if file == exclude {
                continue;
            }
            if let Some(pos) = self.cached.iter().position(|(key, _, _)| key == file) {
                let found = matches(&self.cached[pos].2);
                if pos >= self.pinned {
                    self.cached.swap(pos, self.pinned);
                    self.pinned += 1;
                }
                if found {
                    return Ok(true);
                }
                continue;
            }
            if let Some(part) = self.parts.get(file, key)? {
                if matches(&part) {
                    return Ok(true);
                }
                continue;
            }
            let Some((bytes, proof)) = batch
                .0
                .prepare_cached(
                    "SELECT byte_offset,state,guard FROM sync_cursors WHERE cursor_key=?1",
                )?
                .query_row([file], Self::proof)
                .optional()?
                .flatten()
            else {
                continue;
            };
            let found = matches(&proof);
            const MAX_BYTES: usize = 4 * 1024 * 1024;
            let mut used =
                self.parts.reserved() + self.cached.iter().map(|(_, size, _)| *size).sum::<usize>();
            while self.cached.len() > self.pinned
                && (self.cached.len() >= 8 || used + bytes > MAX_BYTES)
            {
                used -= self.cached.pop().unwrap().1;
            }
            if self.cached.len() < 8 && used + bytes <= MAX_BYTES {
                self.cached
                    .insert(self.pinned, (file.clone(), bytes, proof));
                self.pinned += 1;
            } else if self.parts.covers(key) {
                self.parts.put(file, proof, MAX_BYTES - used)?;
            }
            #[cfg(test)]
            {
                let retained = self.parts.reserved()
                    + self.cached.iter().map(|(_, size, _)| *size).sum::<usize>();
                let (memory, disk) = HIGH_WATER.get();
                HIGH_WATER.set((memory.max(retained), disk.max(self.parts.disk_bytes())));
            }
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl UsageBatch<'_> {
    pub(super) fn response_slot(&self, key: &str) -> rusqlite::Result<Option<Slot>> {
        self.0
            .prepare_cached(
                "SELECT origin,byte_offset FROM codex_event_origins WHERE event_key=?1",
            )?
            .query_row([key], |row| {
                Ok(Slot {
                    origin: row.get(0)?,
                    offset: row.get::<_, i64>(1)? as u64,
                })
            })
            .optional()
    }

    pub(super) fn ambiguous_snapshot(
        &self,
        key: &str,
        proof: &ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<bool> {
        let id = identity(key);
        Ok(proof.foreign.contains(&id) || index.any(self, &id, |p| p.foreign.contains(&id))?)
    }

    fn snapshot_at(
        &self,
        id: &str,
        proof: &ResponseProof,
        slot: &Slot,
        implicit_only: bool,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<bool> {
        let matches = |p: &ResponseProof| {
            p.origin == slot.origin
                && p.snapshots.get(id).is_some_and(|s| {
                    s.offset == slot.offset && (!implicit_only || s.implicit_thread)
                })
        };
        if matches(proof) {
            return Ok(true);
        }
        if slot.origin.is_empty() || slot.origin == proof.origin {
            return Ok(false);
        }
        index.visit_key(self, &slot.origin, id, "", matches)
    }

    fn shared_snapshots(
        &self,
        id: &str,
        proof: &ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<bool> {
        let primary = |p: &ResponseProof| p.shared.get(id) == Some(&SharedResponse::Primary);
        let snapshot = |p: &ResponseProof| p.shared.get(id) == Some(&SharedResponse::Snapshot);
        Ok(!primary(proof)
            && !index.any(self, id, primary)?
            && (snapshot(proof) || index.any(self, id, snapshot)?))
    }

    fn projected_snapshot(&self, key: &str) -> rusqlite::Result<Option<UsageEvent>> {
        self.0
            .prepare_cached(&format!(
                "SELECT {OBSERVED} FROM usage_events WHERE source='codex' AND event_key=?1"
            ))?
            .query_row([key], |row| read_rollout_event(Source::Codex, row))
            .optional()
    }

    // Each writer keeps only the earliest timestamp and maximum counters it
    // contributed. Recombine them exactly as the direct event writer does.
    // Missing legacy evidence, a primary or an unexplained counter vetoes removal.
    fn provisional_only(
        &self,
        key: &str,
        id: &str,
        proof: &ResponseProof,
        slot: &Slot,
        foreign: bool,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<bool> {
        let mut anchor = None;
        let mut timestamp = i64::MAX;
        let mut tokens = Tokens::default();
        let mut veto = |source: &ResponseProof| {
            if !source.shared.contains_key(id) {
                return false;
            }
            let Some(group) = source.provisional.get(id) else {
                return true;
            };
            if let Some(first) = group.first_offset {
                // A file can be indexed by both a foreign reference and a
                // shared slot. Only a different physical writer conflicts.
                if first != slot.offset
                    || anchor
                        .as_ref()
                        .is_some_and(|origin| origin != &source.origin)
                {
                    return true;
                }
                anchor.get_or_insert_with(|| source.origin.clone());
            }
            timestamp = timestamp.min(group.timestamp);
            tokens = monotonic_merge(tokens, group.tokens);
            foreign && !group.implicit_only
        };
        if veto(proof) || index.visit(self, id, "", |p| p.origin != proof.origin && veto(p))? {
            return Ok(false);
        }
        Ok(anchor.is_some()
            && self
                .projected_snapshot(key)?
                .is_some_and(|event| event.timestamp == timestamp && event.tokens == tokens))
    }

    // A numbered observation can own a response even if it reached the
    // final key indirectly through a fork or an otherwise anonymous slot.
    fn observed(&self, key: &str) -> rusqlite::Result<bool> {
        self.0
            .prepare_cached("SELECT 1 FROM codex_response_observations WHERE event_key=?1")?
            .exists([key])
    }

    pub(super) fn accept_snapshot(
        &self,
        current: &IngestEvent,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<bool> {
        let Evidence::CodexSnapshot { implicit_thread } = current.evidence else {
            unreachable!()
        };
        let key = &current.event.key;
        let id = identity(key);
        if self.observed(key)? || (implicit_thread && self.ambiguous_snapshot(key, proof, index)?) {
            return Ok(false);
        }
        if let Some(slot) = self.response_slot(key)? {
            if slot.origin.is_empty() {
                if !self.shared_snapshots(&id, proof, index)? {
                    return Ok(false);
                }
                // Never manufacture the missing first contribution of an old
                // shared slot from a later update, even on a full replay.
                if !proof.shared.contains_key(&id) || proof.provisional.contains_key(&id) {
                    let group =
                        proof
                            .provisional
                            .entry(id.clone())
                            .or_insert(ProvisionalSnapshots {
                                first_offset: None,
                                timestamp: current.event.timestamp,
                                tokens: Tokens::default(),
                                implicit_only: true,
                            });
                    group.timestamp = group.timestamp.min(current.event.timestamp);
                    group.tokens = monotonic_merge(group.tokens, current.event.tokens);
                    group.implicit_only &= implicit_thread;
                    proof.shared.insert(id, SharedResponse::Snapshot);
                }
                return Ok(true);
            }
            let same_slot = slot.origin == proof.origin && slot.offset == current.offset;
            if !(same_slot && proof.legacy) && !self.snapshot_at(&id, proof, &slot, false, index)? {
                return Ok(false);
            }
            if !same_slot {
                // The unique snapshot still owns the projection here. Carry
                // its contribution forward before remember clears the origin.
                if let Some(first) = self.projected_snapshot(key)? {
                    let implicit_only =
                        implicit_thread && self.snapshot_at(&id, proof, &slot, true, index)?;
                    proof.provisional.insert(
                        id.clone(),
                        ProvisionalSnapshots {
                            first_offset: Some(slot.offset),
                            timestamp: first.timestamp.min(current.event.timestamp),
                            tokens: monotonic_merge(first.tokens, current.event.tokens),
                            implicit_only,
                        },
                    );
                }
                proof.snapshots.remove(&id);
                proof.shared.insert(id, SharedResponse::Snapshot);
                return Ok(true);
            }
        }
        proof.snapshots.insert(
            id,
            SnapshotSlot {
                offset: current.offset,
                implicit_thread,
            },
        );
        Ok(true)
    }

    pub(super) fn supersede_snapshot(
        &self,
        key: &str,
        proof: &mut ResponseProof,
        foreign: bool,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<usize> {
        if foreign {
            proof.foreign.insert(identity(key));
        }
        let Some(slot) = self.response_slot(key)? else {
            return Ok(0);
        };
        let id = identity(key);
        if slot.origin.is_empty() {
            if !self.shared_snapshots(&id, proof, index)? {
                return Ok(0);
            }
            let replace = !self.observed(key)?
                && self.provisional_only(key, &id, proof, &slot, foreign, index)?;
            if !foreign {
                proof.provisional.remove(&id);
                proof.shared.insert(id.clone(), SharedResponse::Primary);
            }
            if !replace {
                return Ok(0);
            }
            if foreign {
                proof.provisional.remove(&id);
                proof.shared.remove(&id);
            }
        } else if !self.snapshot_at(&id, proof, &slot, foreign, index)? || self.observed(key)? {
            return Ok(0);
        }
        // Drop the provisional projection and its direct evidence together.
        // Otherwise an ordinal rebuild would merge the old snapshot back in.
        proof.snapshots.remove(&id);
        self.0
            .prepare_cached("DELETE FROM codex_event_origins WHERE event_key=?1")?
            .execute([key])?;
        self.0
            .prepare_cached("DELETE FROM codex_attribution WHERE observation_key=?1")?
            .execute([key])?;
        self.0
            .prepare_cached("DELETE FROM usage_events WHERE source='codex' AND event_key=?1")?
            .execute([key])
    }
}
