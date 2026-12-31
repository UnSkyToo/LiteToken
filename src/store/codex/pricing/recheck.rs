//! Verify only suspect model claims in interim plain-file checkpoints.
//! Never replay counters, ownership or directory observations for this repair.
use super::{ModelClaim, ModelSource, OBSERVED, Prices, ResponseIndex, ResponseProof, UsageBatch};
use crate::domain::Cursor;
use crate::ingestion::{Evidence, IngestRecord, cursor::ModelProof};
use crate::store::Store;
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap};

struct Candidate {
    offset: u64,
    observation: Option<String>,
    anonymous: Option<String>,
    claims: Vec<ModelClaim>,
}

#[derive(Default)]
pub(crate) struct PriceReview {
    named: BTreeMap<String, Candidate>,
    anonymous: BTreeMap<String, ModelProof>,
}

impl Store {
    pub(crate) fn codex_price_review(
        &self,
        proof: &ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<Option<PriceReview>> {
        let Some(pricing) = &proof.pricing else {
            return Ok(None);
        };
        // A direct report may have no pricing entry at all. Find attached
        // observations once per upgrade pass, not once per file or weak row.
        if index.attached_ordinals.is_none() {
            let mut attached = HashMap::<String, BTreeSet<String>>::new();
            let mut query = self.connection.prepare(
                "SELECT s.origin, o.event_key FROM codex_response_observations o
                 CROSS JOIN codex_event_origins s ON s.event_key=o.event_key
                 WHERE o.response_id='' AND o.event_key GLOB 'response:*' AND s.origin<>''",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                attached.entry(row.get(0)?).or_default().insert(row.get(1)?);
            }
            index.attached_ordinals = Some(attached);
        }
        let mut keys = index
            .attached_ordinals
            .as_mut()
            .unwrap()
            .remove(&proof.origin)
            .unwrap_or_default();
        for (key, record) in pricing {
            if record
                .claims
                .first()
                .is_some_and(|c| c.basis.source == ModelSource::Reported)
                && record
                    .claims
                    .iter()
                    .any(|c| c.primary() && c.basis.source != ModelSource::Reported)
            {
                keys.insert(key.clone());
            }
        }
        let mut review = PriceReview::default();
        for key in keys {
            let record = pricing.get(&key);
            if record.is_some_and(|r| {
                r.disputed
                    || r.withdrawn
                    || r.unattributed_model.is_some()
                    || r.legacy_confirmed
                    || r.claims.iter().any(|c| c.carried_from.is_some())
            }) {
                continue;
            }
            // A shared slot has an empty origin. An anonymous observation
            // must be verified in this same file before it can affect pricing.
            let mut query = self.connection.prepare_cached(
                "SELECT s.byte_offset, o.observation_key FROM codex_event_origins s
                 LEFT JOIN codex_response_observations o ON o.event_key=s.event_key AND o.response_id=''
                 WHERE s.event_key=?1 AND s.origin=?2 LIMIT 2",
            )?;
            let mut rows = query.query(params![key, proof.origin])?;
            let Some(row) = rows.next()? else { continue };
            let offset = row.get::<_, i64>(0)? as u64;
            let anonymous: Option<String> = row.get(1)?;
            if rows.next()?.is_some() || (anonymous.is_none() && record.is_none()) {
                continue;
            }
            if let Some(id) = &anonymous {
                if proof.ordinal_models.contains_key(id) {
                    continue;
                }
                review.anonymous.insert(id.clone(), ModelProof::default());
            }
            review.named.insert(
                key,
                Candidate {
                    offset,
                    observation: None,
                    anonymous,
                    claims: Vec::new(),
                },
            );
        }
        Ok((!review.named.is_empty()).then_some(review))
    }
}

impl PriceReview {
    pub(crate) fn observe(&mut self, records: &[IngestRecord]) {
        for record in records {
            let (event, basis) = match record {
                IngestRecord::CodexHint(event, basis) => (event, basis),
                IngestRecord::Usage(item) => {
                    let Some(basis) = &item.model_basis else {
                        continue;
                    };
                    if let Evidence::Codex(response) = &item.evidence
                        && response.id.is_none()
                        && let Some(entry) = self.anonymous.get_mut(&response.observation_key())
                    {
                        // Repeated copies of the same anonymous claim agree.
                        let claim = ModelClaim::new(&item.event, basis.clone());
                        if entry.claims.is_empty() {
                            entry.claims.push(claim);
                        } else if entry.claims[0] != claim {
                            self.anonymous.remove(&response.observation_key());
                        }
                        continue;
                    }
                    if !matches!(item.evidence, Evidence::CodexSnapshot { .. })
                        && let Some(candidate) = self.named.get_mut(&item.event.key)
                    {
                        if candidate.offset != item.offset {
                            self.named.remove(&item.event.key);
                            continue;
                        }
                        if let Evidence::Codex(response) = &item.evidence {
                            candidate.observation = Some(response.observation_key());
                        }
                    }
                    (&item.event, basis)
                }
                _ => continue,
            };
            if let Some(candidate) = self.named.get_mut(&event.key) {
                let claim = ModelClaim::new(event, basis.clone());
                if !candidate.claims.contains(&claim) {
                    candidate.claims.push(claim);
                }
            }
        }
    }

    pub(crate) fn publish(
        mut self,
        batch: &UsageBatch<'_>,
        file: &str,
        cursor: &Cursor,
        proof: &mut ResponseProof,
        index: &mut ResponseIndex,
    ) -> rusqlite::Result<usize> {
        // The prefix was read outside the write transaction. Do not publish
        // against a different checkpoint, even at the same byte offset.
        let current = batch
            .0
            .prepare(
                "SELECT 1 FROM sync_cursors WHERE cursor_key=?1 AND byte_offset=?2
                 AND state=?3 AND guard=?4",
            )?
            .exists(params![
                file,
                cursor.offset as i64,
                cursor.state,
                cursor.guard
            ])?;
        if !current {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let mut prices = Prices::new(file);
        for (key, candidate) in self.named {
            let Some(main) = candidate.claims.iter().find(|c| c.primary()) else {
                continue;
            };
            let Some(target) = batch.price_target(&key)? else {
                continue;
            };
            let record = proof.pricing.as_mut().unwrap().get_mut(&key);
            if !main.matches(&target)
                || !batch.response_slot(&key)?.is_some_and(|slot| {
                    slot.origin == proof.origin && slot.offset == candidate.offset
                })
                || index.visit(batch, &key, file, |_| true)?
            {
                continue;
            }
            if let Some(record) = record.as_deref() {
                // The only unexplained claim allowed here is the old display
                // value that was incorrectly copied back as a reported model.
                let previous = record
                    .claims
                    .strip_prefix(&[ModelClaim::stored_report(&target)])
                    .unwrap_or(&record.claims);
                if main.basis.source == ModelSource::Reported || previous != candidate.claims {
                    continue;
                }
            } else if main.basis.source != ModelSource::Reported || candidate.anonymous.is_none() {
                continue;
            }
            if let Some(id) = candidate.anonymous {
                // Check the named observation too. A projected name alone is
                // not proof that this log actually reported it.
                let Some(named) = candidate.observation else {
                    continue;
                };
                let Some(entry) = self
                    .anonymous
                    .remove(&id)
                    .filter(|entry| !entry.claims.is_empty())
                else {
                    continue;
                };
                let anonymous = &entry.claims[0];
                if (record.is_none()
                    && target.model != main.model
                    && target.model != anonymous.model)
                    || !batch.matches_price_pair(&key, (&named, main), (&id, anonymous))?
                    || index.visit(batch, &id, file, |_| true)?
                {
                    continue;
                }
                proof.ordinal_models.insert(id, entry);
            }
            if let Some(record) = record {
                record.claims = candidate.claims;
            }
            prices.touch(&key);
        }
        proof.pricing_checked = true;
        prices.publish(batch, proof, index)
    }
}

impl UsageBatch<'_> {
    fn matches_price_pair(
        &self,
        key: &str,
        named: (&str, &ModelClaim),
        anonymous: (&str, &ModelClaim),
    ) -> rusqlite::Result<bool> {
        // Reject extra observations: ordinal_prices would otherwise also
        // treat an unrelated stored name as a direct report.
        let mut query = self.0.prepare_cached(&format!(
            "SELECT {OBSERVED}, observation_key, response_id, origin, ordinal
             FROM codex_response_observations WHERE event_key=?1 LIMIT 3"
        ))?;
        let mut rows = query.query([key])?;
        let mut slot = None;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let (id, claim) = if row.get_ref(10)?.as_str()?.is_empty() {
                anonymous
            } else {
                named
            };
            let current = (row.get::<_, String>(11)?, row.get::<_, i64>(12)?);
            let raw = self.read_observation(row)?;
            if row.get_ref(9)?.as_str()? != id
                || raw.model != claim.model
                || raw.timestamp != claim.timestamp
                || raw.tokens != claim.tokens
                || slot.as_ref().is_some_and(|s| *s != current)
            {
                return Ok(false);
            }
            slot = Some(current);
            count += 1;
        }
        Ok(count == 2)
    }
}
