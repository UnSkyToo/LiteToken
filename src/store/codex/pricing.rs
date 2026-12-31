//! Only price the usage that survived reconciliation. A hint never enters
//! either the counter writer or the numbered observations.
use super::{OBSERVED, ResponseIndex, Source, UsageBatch, UsageEvent, read_rollout_event};
use crate::domain::Cursor;
use crate::ingestion::cursor::{
    ModelBasis, ModelClaim, ModelProof, ModelSource, ResponseProof, checked_rollout_cursor,
};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};

mod recheck;

impl ModelClaim {
    // A plain, unique direct report is normally stored without a second
    // copy in the cursor. Preserve it when another writer joins the slot.
    fn stored_report(event: &UsageEvent) -> Self {
        Self::new(
            event,
            ModelBasis {
                source: ModelSource::Reported,
                nanos: 0,
                reasoning: None,
                inconsistent: false,
            },
        )
    }

    fn new(event: &UsageEvent, basis: ModelBasis) -> Self {
        Self {
            from_legacy_prefix: false,
            basis,
            timestamp: event.timestamp,
            tokens: event.tokens,
            model: event.model.clone(),
            carried_from: None,
        }
    }

    fn primary(&self) -> bool {
        !matches!(self.basis.source, ModelSource::Snapshot { .. })
    }

    fn matches(&self, event: &UsageEvent) -> bool {
        if self.timestamp != event.timestamp {
            return false;
        }
        let (a, b) = (self.tokens, event.tokens);
        // A second main may fill missing cache counters without changing
        // the request. Only a first-hand model can survive that enrichment.
        a == b
            || (self.basis.source == ModelSource::Reported
                && a.input.is_some()
                && a.input == b.input
                && a.output.is_some()
                && a.output == b.output
                && a.total == b.total
                && a.cache_read.is_none_or(|n| Some(n) == b.cache_read)
                && a.cache_write.is_none_or(|n| Some(n) == b.cache_write)
                && a.cache_write_extended
                    .is_none_or(|n| Some(n) == b.cache_write_extended))
    }

    // Require an actual smaller report, not just any mismatching row.
    // The full counterpart must describe the same request and the exact
    // final counters. Only original bytes can explain a legacy projection.
    fn explains_smaller_price(&self, old: &UsageEvent, claims: &[Self]) -> bool {
        let (a, b) = (self.tokens, old.tokens);
        let (Some(input), Some(output), Some(full_input), Some(full_output)) =
            (a.input, a.output, b.input, b.output)
        else {
            return false;
        };
        self.from_legacy_prefix
            && self.basis.source == ModelSource::Reported
            && self.model == old.model
            && !self.basis.inconsistent
            && self.timestamp == old.timestamp
            && input <= full_input
            && output <= full_output
            && input.checked_add(output) == a.total
            && full_input.checked_add(full_output) == b.total
            && a.total
                .zip(b.total)
                .is_some_and(|(small, full)| small < full)
            && a.cache_read == b.cache_read
            && a.cache_write == b.cache_write
            && a.cache_write_extended == b.cache_write_extended
            && claims.iter().any(|c| {
                c.from_legacy_prefix
                    && c.primary()
                    && !c.basis.inconsistent
                    && c.basis.nanos == self.basis.nanos
                    && self
                        .basis
                        .reasoning
                        .zip(c.basis.reasoning)
                        .is_none_or(|(small, full)| small <= full)
                    && c.timestamp == old.timestamp
                    && c.tokens == b
            })
    }
}

// An ordinal conflict can belong to a file that supplied only an
// anonymous observation. Its dispute receipt is not the named report.
fn has_named_evidence(record: &ModelProof) -> bool {
    !record.claims.is_empty()
        || record.withdrawn
        || record.legacy_confirmed
        || record.unattributed_model.is_some()
}

// Names are compared within a single evidence tier. A bare ID cannot
// contradict a qualified spelling, or reconcile two distinct vendors.
// Only equivalent spellings may share a price.
fn choose(names: Vec<&str>) -> (Option<String>, bool) {
    let explicit = names
        .iter()
        .copied()
        .filter(|id| id.contains('/'))
        .collect::<Vec<_>>();
    let mut choices = names.into_iter().filter(|id| {
        id.contains('/')
            || !explicit.iter().any(|e| {
                e.split_once('/').is_some_and(|(vendor, name)| {
                    crate::pricing::provider_default(vendor).is_some()
                        && name.eq_ignore_ascii_case(id)
                })
            })
    });
    let Some(first) = choices.clone().min() else {
        return (None, false);
    };
    if choices.any(|name| !name.eq_ignore_ascii_case(first)) {
        (None, true)
    } else {
        (Some(first.to_owned()), false)
    }
}

fn decide(
    event: &UsageEvent,
    claims: &[ModelClaim],
    ambiguous: bool,
) -> Option<(Option<String>, bool)> {
    let primary = claims
        .iter()
        // Pricing requires one complete matching report. A model from
        // another copy cannot fill a gap in the final usage counters.
        .filter(|c| c.primary() && c.timestamp == event.timestamp && c.tokens == event.tokens)
        .collect::<Vec<_>>();
    if primary.is_empty() {
        return None;
    }
    let select = |source| {
        primary
            .iter()
            .filter_map(|c| match &c.basis.source {
                ModelSource::BeforeSnapshot {
                    context: true,
                    model,
                } if source == ModelSource::Context => model.as_deref(),
                ModelSource::BeforeSnapshot {
                    context: false,
                    model,
                } if source == ModelSource::Provider => model.as_deref(),
                kind if *kind == source => c.model.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let reported = select(ModelSource::Reported);
    if !reported.is_empty() {
        return Some(choose(reported));
    }
    let hints = claims
        .iter()
        .filter(|c| {
            matches!(c.basis.source, ModelSource::Snapshot{implicit} if !implicit || !ambiguous)
                && !c.basis.inconsistent
                && c.matches(event)
                && primary.iter().all(|main| {
                    !main.basis.inconsistent
                        && main.basis.nanos == c.basis.nanos
                        && main
                            .basis
                            .reasoning
                            .zip(c.basis.reasoning)
                            .is_none_or(|(a, b)| a == b)
                })
        })
        .filter_map(|c| c.model.as_deref())
        .collect::<Vec<_>>();
    if !hints.is_empty() {
        return Some(choose(hints));
    }
    let context = select(ModelSource::Context);
    if !context.is_empty() {
        return Some(choose(context));
    }
    // Provider claims remain useful for detecting disputes and verifying
    // legacy projections, but cannot establish a model for charging.
    Some((None, choose(select(ModelSource::Provider)).1))
}

impl ResponseProof {
    pub(super) fn remember_ordinal(
        &mut self,
        observation: String,
        event: &UsageEvent,
        basis: &ModelBasis,
    ) {
        let record = self.ordinal_models.entry(observation).or_default();
        if record.stale {
            record.claims.clear();
            record.stale = false;
        }
        let claim = ModelClaim::new(event, basis.clone());
        if !record.claims.contains(&claim) {
            record.claims.push(claim);
        }
    }

    pub(super) fn restore_report(&self, event: &mut UsageEvent) {
        if let Some(record) = self.pricing.as_ref().and_then(|p| p.get(&event.key))
            && let Some(primary) = record
                .claims
                .iter()
                .find(|c| c.primary() && c.matches(event) && c.carried_from.is_none())
        {
            event.model.clone_from(&primary.model);
        }
    }
}

pub(super) enum Input {
    Hint,
    Standalone,
    Primary {
        replay: bool,
        offset: u64,
        withdrawn: bool,
    },
}

pub(super) struct Prices<'a> {
    file: &'a str,
    complete_history: bool,
    // Only the checked part of an old log can explain the original price.
    verified_references: BTreeSet<String>,
    // A raw ordinal rebuild can change the model even if a smaller report
    // contributed no counters. Keep the prior projection for this batch only.
    dirty: BTreeMap<String, Option<UsageEvent>>,
}

impl<'a> Prices<'a> {
    pub(super) fn new(file: &'a str) -> Self {
        Self {
            file,
            complete_history: false,
            verified_references: BTreeSet::new(),
            dirty: BTreeMap::new(),
        }
    }
    pub(super) fn touch(&mut self, key: &str) {
        self.dirty.entry(key.to_owned()).or_default();
    }

    pub(super) fn remember(
        &mut self,
        batch: &UsageBatch<'_>,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
        event: &UsageEvent,
        basis: &ModelBasis,
        input: Input,
    ) -> rusqlite::Result<()> {
        let key = &event.key;
        let mut claim = ModelClaim::new(event, basis.clone());
        claim.from_legacy_prefix = matches!(input, Input::Primary { offset, .. }
            if proof.pricing_prefix.is_some_and(|end| offset < end));
        let prices = proof.pricing.as_mut().unwrap();
        let old = if claim.primary() && !self.dirty.contains_key(key) {
            batch.price_target(key)?
        } else {
            None
        };
        let previous = old.as_ref().or_else(|| self.dirty.get(key)?.as_ref());
        if claim.from_legacy_prefix
            && matches!(basis.source, ModelSource::Provider | ModelSource::Context)
            && event.model.is_some()
            && previous == Some(event)
        {
            self.verified_references.insert(key.clone());
        }
        let mut prior = None;
        let mut unattributed = None;
        if !prices.get(key).is_some_and(has_named_evidence) && !matches!(input, Input::Standalone) {
            let known = index.visit(batch, key, self.file, |other| {
                other
                    .pricing
                    .as_ref()
                    .and_then(|p| p.get(key))
                    .is_some_and(has_named_evidence)
            })?;
            if !known && matches!(input, Input::Hint) {
                // The first named report can be partial. A later main
                // (including an anonymous one) may corroborate this hint.
                let Some(raw) = batch.single_ordinal_report(key)? else {
                    return Ok(());
                };
                if raw.timestamp != event.timestamp || raw.tokens == event.tokens {
                    return Ok(());
                }
                let Some(slot) = batch.response_slot(key)? else {
                    return Ok(());
                };
                if slot.origin.is_empty() {
                    return Ok(());
                }
                let mut saved = ModelClaim::stored_report(&raw);
                if slot.origin != proof.origin {
                    saved.carried_from = Some(slot.origin);
                }
                prior = Some(saved);
            } else if !known {
                // No side record for a plain reported model. Its event is the
                // evidence until another writer or offset first collides.
                let Input::Primary {
                    replay,
                    offset,
                    withdrawn,
                } = input
                else {
                    return Ok(());
                };
                if let Some(old) = &old {
                    let slot = batch.response_slot(key)?;
                    let verified = claim.from_legacy_prefix;
                    // Missing origin metadata is weaker than a recorded
                    // shared slot, even with two byte-identical prefixes.
                    claim.from_legacy_prefix &= slot.is_some();
                    let same = slot
                        .as_ref()
                        .is_some_and(|s| s.origin == proof.origin && s.offset == offset);
                    let origin = slot.map(|s| s.origin).unwrap_or_default();
                    // On a shared legacy slot, every verified writer must
                    // attest independently, including one equal to the old
                    // display value. It need not have supplied that value.
                    if (same || (replay && origin == proof.origin))
                        && basis.source == ModelSource::Reported
                        && old == event
                    {
                        return Ok(());
                    }
                    let replacing = withdrawn
                        || (replay || verified)
                            && (origin == proof.origin || origin.is_empty())
                            && (basis.source == ModelSource::Reported
                                || (verified && old.model == event.model));
                    // The small copy may be the first file back online.
                    // It cannot establish the price of the whole response.
                    if origin.is_empty()
                        && (((verified || proof.unverified_history) && !claim.matches(old))
                            || (!replacing && basis.source != ModelSource::Reported))
                    {
                        unattributed.clone_from(&old.model);
                    } else if !replacing {
                        // The projection may already include an anonymous
                        // model or larger counters. Recover the named source
                        // before the incoming row merges into its observation.
                        let raw = if origin.is_empty() {
                            None
                        } else {
                            batch.single_ordinal_report(key)?
                        };
                        if let Some(report) =
                            raw.as_ref().or_else(|| old.model.as_ref().map(|_| old))
                        {
                            let mut saved = ModelClaim::stored_report(report);
                            if !origin.is_empty() && origin != proof.origin {
                                saved.carried_from = Some(origin);
                            }
                            prior = Some(saved);
                        }
                    }
                } else if basis.source == ModelSource::Reported {
                    return Ok(());
                }
            }
        }
        let record = prices.entry(key.clone()).or_default();
        if record.stale {
            record.claims.retain(|c| c.carried_from.is_some());
            record.stale = false;
        }
        if claim.primary() {
            record.withdrawn = false;
            if unattributed.is_some() {
                record.unattributed_model = unattributed;
            } else if basis.source == ModelSource::Reported
                && previous.is_some_and(|old| claim.matches(old))
            {
                record.unattributed_model = None;
            }
        }
        record.claims.extend(prior);
        if !record.claims.contains(&claim) {
            record.claims.push(claim);
        }
        self.dirty.entry(key.clone()).or_insert(old);
        Ok(())
    }

    pub(super) fn publish(
        mut self,
        batch: &UsageBatch<'_>,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<usize> {
        let mut changes = 0;
        let mut slots = std::collections::VecDeque::new();
        while let Some((key, prior)) = self.dirty.pop_first() {
            if slots.is_empty() {
                slots = index.prepare_prices(
                    batch,
                    std::iter::once(key.as_str()).chain(self.dirty.keys().map(String::as_str)),
                )?;
            }
            let mut claims = vec![];
            let mut origins = BTreeSet::new();
            let mut disputed = false;
            let mut protected = BTreeSet::new();
            let mut confirmed = false;
            let mut consider = |p: &ResponseProof| {
                if let Some(record) = p.pricing.as_ref().and_then(|m| m.get(&key)) {
                    disputed |= record.disputed;
                    confirmed |= record.legacy_confirmed;
                    if let Some(name) = &record.unattributed_model {
                        protected.insert(name.clone());
                    }
                    if record.withdrawn {
                        origins.insert(p.origin.clone());
                    }
                    if !record.stale {
                        if record
                            .claims
                            .iter()
                            .any(|c| c.primary() && c.carried_from.is_none())
                        {
                            origins.insert(p.origin.clone());
                        }
                        claims.extend_from_slice(&record.claims);
                    }
                }
                false
            };
            consider(proof);
            index.visit(batch, &key, self.file, consider)?;
            claims.retain(|c| {
                c.carried_from
                    .as_ref()
                    .is_none_or(|origin| !origins.contains(origin))
            });
            // Resolve aliases after the last assignment in the batch. An
            // anonymous observation contributes only while actually attached.
            let observations = slots.pop_front().unwrap();
            batch.ordinal_prices(
                (&key, &observations),
                self.file,
                proof,
                index,
                &mut claims,
                disputed,
            )?;
            if !claims.iter().any(ModelClaim::primary) {
                continue;
            }
            let Some(target) = batch.price_target(&key)? else {
                continue;
            };
            let ambiguous = claims
                .iter()
                .any(|c| matches!(c.basis.source, ModelSource::Snapshot { implicit: true }))
                && batch.ambiguous_snapshot(&key, proof, index)?;
            // Protect the shared projection across weak replicas. Only
            // update the current cursor, including when the owner returns.
            let previous = prior.as_ref().unwrap_or(&target);
            let mut guard = !confirmed
                && previous
                    .model
                    .as_ref()
                    .is_some_and(|m| protected.contains(m))
                && previous.timestamp == target.timestamp
                && previous.tokens == target.tokens;
            if self.complete_history {
                if !guard
                    || !claims
                        .iter()
                        .any(|c| c.explains_smaller_price(previous, &claims))
                {
                    continue;
                }
                guard = false;
                if let Some(local) = proof.pricing.as_mut().unwrap().get_mut(&key) {
                    local.legacy_confirmed = true;
                }
            }
            if !confirmed
                && !protected.is_empty()
                && let Some(local) = proof.pricing.as_mut().unwrap().get_mut(&key)
            {
                if (guard && self.verified_references.contains(&key))
                    || local.claims.iter().any(|c| {
                        c.basis.source == ModelSource::Reported
                            && c.carried_from.is_none()
                            && c.model
                                .as_ref()
                                .is_some_and(|name| protected.contains(name))
                            && c.matches(&target)
                    })
                {
                    local.legacy_confirmed = true;
                    guard = false;
                } else if guard
                    && local.claims.iter().any(|c| {
                        c.primary() && c.basis.source != ModelSource::Reported && c.matches(&target)
                    })
                {
                    local.unattributed_model.clone_from(&previous.model);
                }
            }
            let (model, conflict) = match decide(&target, &claims, ambiguous) {
                _ if guard
                    && !claims
                        .iter()
                        .any(|c| c.basis.source == ModelSource::Reported && c.matches(&target)) =>
                {
                    (previous.model.clone(), false)
                }
                Some(price) => price,
                None => {
                    let Some(old) = prior.filter(|old| {
                        old.tokens == target.tokens && old.timestamp == target.timestamp
                    }) else {
                        continue;
                    };
                    (old.model, disputed)
                }
            };
            if target.model != model {
                // The update trigger retires directory evidence. Allow its
                // writer to verify the raw observation again on this pass.
                batch
                    .0
                    .prepare_cached(
                        "DELETE FROM codex_inference_files WHERE cursor_key IN
                     (SELECT cursor_key FROM codex_inference_events WHERE event_key=?1)",
                    )?
                    .execute([&key])?;
                changes += batch
                    .0
                    .prepare_cached(
                        "UPDATE usage_events SET model=?2 WHERE source='codex' AND event_key=?1",
                    )?
                    .execute(params![key, model])?;
            }
            if conflict {
                let added = batch
                    .0
                    .prepare_cached("INSERT OR IGNORE INTO codex_replay_conflicts VALUES (?1)")?
                    .execute([&key])?;
                if added != 0 || disputed {
                    proof
                        .pricing
                        .as_mut()
                        .unwrap()
                        .entry(key)
                        .or_default()
                        .disputed = true;
                }
            } else if disputed {
                batch
                    .0
                    .prepare_cached("DELETE FROM codex_replay_conflicts WHERE event_key=?1")?
                    .execute([&key])?;
                if let Some(record) = proof.pricing.as_mut().unwrap().get_mut(&key) {
                    record.disputed = false;
                }
            }
        }
        Ok(changes)
    }
}

impl UsageBatch<'_> {
    fn single_ordinal_report(&self, key: &str) -> rusqlite::Result<Option<UsageEvent>> {
        let mut query = self.0.prepare_cached(&format!(
            "SELECT {OBSERVED} FROM codex_response_observations
             WHERE event_key=?1 AND response_id<>'' LIMIT 2"
        ))?;
        let mut rows = query.query([key])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let report = self.read_observation(row)?;
        Ok((report.model.is_some() && rows.next()?.is_none()).then_some(report))
    }

    // A legacy shared slot records no list of physical writers. Check
    // coverage once per upgrade pass, not once per response. Only committed
    // files leave the pending set. The final verified writer also revisits
    // guarded keys belonging to other files, even when it has no such row.
    fn complete_legacy_prices(
        &self,
        file: &str,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<usize> {
        if proof.pricing_prefix.is_none() || proof.unverified_history {
            return Ok(0);
        }
        if index.pending_prices.is_none() {
            let mut pending = std::collections::HashSet::new();
            self.visit_price_cursors(false, |key, saved| {
                if saved.is_none_or(|p| {
                    p.pricing.is_none() || p.prior_end.is_some() || p.unverified_history
                }) {
                    pending.insert(key.to_owned());
                }
            })?;
            index.pending_prices = Some(pending);
        }
        let pending = index.pending_prices.as_ref().unwrap();
        if pending.len() != 1 || !pending.contains(file) {
            return Ok(0);
        }
        let mut prices = Prices::new(file);
        prices.complete_history = true;
        let mut gather = |p: &ResponseProof| {
            if let Some(models) = &p.pricing {
                for (key, record) in models {
                    if record.unattributed_model.is_some() && !record.legacy_confirmed {
                        prices.touch(key);
                    }
                }
            }
        };
        gather(proof);
        self.visit_price_cursors(true, |key, saved| {
            if key != file
                && let Some(other) = saved
            {
                gather(other);
            }
        })?;
        prices.publish(self, proof, index)
    }

    fn visit_price_cursors(
        &self,
        guarded: bool,
        mut visit: impl FnMut(&str, Option<&ResponseProof>),
    ) -> rusqlite::Result<()> {
        let mut statement = self.0.prepare_cached(
            "SELECT cursor_key,byte_offset,state,guard FROM sync_cursors
             WHERE cursor_key GLOB 'codex:*' AND byte_offset>0
               AND (NOT ?1 OR instr(state,'unattributed_model'))",
        )?;
        let mut rows = statement.query([guarded])?;
        while let Some(row) = rows.next()? {
            let cursor = Cursor {
                offset: row.get::<_, i64>(1)? as u64,
                state: row.get(2)?,
                guard: row.get(3)?,
            };
            let saved = checked_rollout_cursor(Source::Codex, &cursor)
                .ok()
                .and_then(|(v, _)| v)
                .and_then(|v| v.responses);
            visit(row.get_ref(0)?.as_str()?, saved.as_ref());
        }
        Ok(())
    }

    fn ordinal_prices(
        &self,
        (key, observations): (&str, &[String]),
        file: &str,
        proof: &ResponseProof,
        index: &mut ResponseIndex,
        claims: &mut Vec<ModelClaim>,
        disputed: bool,
    ) -> rusqlite::Result<()> {
        let named = claims.iter().any(ModelClaim::primary);
        for observation in observations {
            let mut collect = |p: &ResponseProof| {
                if let Some(entry) = p.ordinal_models.get(observation)
                    && !entry.stale
                {
                    claims.extend_from_slice(&entry.claims);
                }
                false
            };
            collect(proof);
            index.visit(self, observation, file, collect)?;
        }
        if !named && (disputed || claims.iter().any(ModelClaim::primary)) {
            // As for duplicate named reports, an ordinary direct model may
            // have no cursor entry. Use its raw observation, never the merged
            // projection which may already contain the anonymous model.
            let mut raw = self.0.prepare_cached(&format!(
                "SELECT {OBSERVED} FROM codex_response_observations
                 WHERE event_key=?1 AND response_id<>'' AND model IS NOT NULL"
            ))?;
            let mut rows = raw.query([key])?;
            while let Some(row) = rows.next()? {
                claims.push(ModelClaim::stored_report(&self.read_observation(row)?));
            }
        }
        Ok(())
    }

    fn price_target(&self, key: &str) -> rusqlite::Result<Option<UsageEvent>> {
        self.0
            .prepare_cached(&format!(
                "SELECT {OBSERVED} FROM usage_events WHERE source='codex' AND event_key=?1"
            ))?
            .query_row([key], |r| read_rollout_event(Source::Codex, r))
            .optional()
    }

    pub(crate) fn retire_models(
        &self,
        file: &str,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<usize> {
        let mut prices = Prices::new(file);
        let models = proof.pricing.as_mut().unwrap();
        // Only a completed replay can contradict another file's memory of
        // this owner. Retain the withdrawal across restarts and later appends.
        index.visit(self, &proof.origin, file, |other| {
            if let Some(records) = &other.pricing {
                for (key, record) in records {
                    if record
                        .claims
                        .iter()
                        .any(|c| c.carried_from.as_ref() == Some(&proof.origin))
                    {
                        let local = models.entry(key.clone()).or_default();
                        if local.stale
                            || !local
                                .claims
                                .iter()
                                .any(|c| c.primary() && c.carried_from.is_none())
                        {
                            local.withdrawn = true;
                            prices.touch(key);
                        }
                    }
                }
            }
            false
        })?;
        for (key, entry) in models {
            if entry.stale {
                prices.touch(key);
                entry.claims.retain(|c| c.carried_from.is_some());
                entry.stale = false;
            }
        }
        for (observation, entry) in &proof.ordinal_models {
            if entry.stale
                && let Some(key) = self
                    .0
                    .prepare_cached(
                        "SELECT event_key FROM codex_response_observations
                 WHERE observation_key=?1 AND response_id=''",
                    )?
                    .query_row([observation], |r| r.get::<_, String>(0))
                    .optional()?
            {
                prices.touch(&key);
            }
        }
        proof.ordinal_models.retain(|_, entry| !entry.stale);
        let changes = prices.publish(self, proof, index)?;
        let resolved = self.complete_legacy_prices(file, proof, index)?;
        proof
            .pricing
            .as_mut()
            .unwrap()
            .retain(|_, p| !p.claims.is_empty() || p.disputed || p.withdrawn || p.legacy_confirmed);
        Ok(changes + resolved)
    }
}
