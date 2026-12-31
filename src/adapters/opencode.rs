//! Resolve one revision from its observations. The store owns row order and transaction boundaries.
use crate::domain::{Tokens, UsageEvent};
use crate::ingestion::{Attribution, counter_values};
use serde::{Deserialize, Serialize};

pub(crate) fn compatible(a: &UsageEvent, b: &UsageEvent) -> bool {
    let counts = |t: Tokens| Tokens {
        cache_read: Some(t.cache_read.unwrap_or(0)),
        ..t
    };
    a.timestamp == b.timestamp && counts(a.tokens) == counts(b.tokens)
}

// Only the parser can authorize a free route. An explicitly different
// provider can rule it out even when both models normalize to the same ID.
#[derive(Clone, Copy, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(crate) enum ZeroRoute {
    #[default]
    Unspecified,
    Compatible,
    Foreign,
    Free,
}

#[derive(Clone, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(crate) struct Provenance {
    pub(crate) reference: bool,
    // The observation and its rank keep the original model, including NULL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) secondary: Option<String>,
    pub(crate) zero_route: ZeroRoute,
}

impl Provenance {
    fn excludes_free_route(&self) -> bool {
        self.reference || self.zero_route == ZeroRoute::Foreign
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Observation {
    pub(crate) event: UsageEvent,
    // Only the transient reader and prefetch spool need this distinction.
    // The existing observation table retains its original ranking inputs.
    pub(crate) rank_only_cost: bool,
    pub(crate) layout: u8,
    pub(crate) attribution: Attribution,
    pub(crate) provenance: Provenance,
    // A bounded checkpoint may lack evidence. Its original value still
    // ranks, but must not participate as a confirmed direct model.
    #[serde(skip)]
    pub(crate) unverified_model: bool,
}

impl Observation {
    // SQLite orders V2 before V1. Keep its explicit fields on a tie, without
    // treating the two tables of a single database as conflicting replicas.
    pub(crate) fn merge_layout(&mut self, mut other: Self) {
        if other.event.revision > self.event.revision {
            std::mem::swap(self, &mut other);
        }
        self.attribution.merge(other.attribution);
        let best = &mut self.event;
        let peer = other.event;
        if best.revision != peer.revision || !compatible(best, &peer) {
            return;
        }
        // Existing within-file rules for amounts and explicit cache misses
        // precede cross-file ranking. New model evidence remains separate.
        best.tokens.cache_read = best.tokens.cache_read.or(peer.tokens.cache_read);
        let inherit_cost = best.recorded_cost.is_none();
        self.rank_only_cost |= inherit_cost && peer.recorded_cost.is_some();
        best.recorded_cost = best.recorded_cost.or(peer.recorded_cost);
        let free = other.provenance.zero_route == ZeroRoute::Free;
        if free && self.provenance.excludes_free_route() {
            // Retain the historical within-file amount, but do not invent
            // a model or authorize that amount for a third copy.
            return;
        }
        if free && inherit_cost && (best.model.is_none() || best.model == peer.model) {
            self.provenance.zero_route = ZeroRoute::Free;
        }
        if (best.model.is_none() || self.provenance.reference)
            && !other.provenance.reference
            && let Some(name) = peer.model
            && agrees_with_reference(best.model.as_deref(), &name)
        {
            self.provenance.secondary = Some(name);
            if other.provenance.zero_route == ZeroRoute::Foreign {
                self.provenance.zero_route = ZeroRoute::Foreign;
            }
        }
    }

    fn rank(&self) -> impl Ord + '_ {
        let event = &self.event;
        let t = event.tokens;
        (
            self.layout,
            t.total.is_some(),
            event.recorded_cost.is_some(),
            event.model.is_some(),
            t.total,
            counter_values(t),
            event.recorded_cost,
            &event.model,
            event.timestamp,
        )
    }
}

fn agrees_with_reference(reference: Option<&str>, name: &str) -> bool {
    reference.is_none_or(|reference| {
        crate::pricing::model_provider_default(name).is_none_or(|vendor| vendor == reference)
    })
}

#[derive(Default)]
struct Fields {
    model: Option<String>,
    reference: Option<String>,
    unverified: Option<String>,
    cost: Option<u128>,
    verified_cost: bool,
    model_conflict: bool,
    cost_conflict: bool,
    zero_read: bool,
    free_id: Option<String>,
    excludes_free: bool,
}

impl Fields {
    fn observe(&mut self, observation: &Observation) {
        let event = &observation.event;
        self.excludes_free |= observation.provenance.excludes_free_route();
        if observation.provenance.zero_route == ZeroRoute::Free
            && event.recorded_cost == Some(0)
            && let Some(id) = event
                .model
                .as_ref()
                .or(observation.provenance.secondary.as_ref())
        {
            self.free_id.get_or_insert_with(|| id.clone());
        }
        if let Some(name) = &event.model {
            let slot = if observation.unverified_model {
                &mut self.unverified
            } else if observation.provenance.reference {
                &mut self.reference
            } else {
                &mut self.model
            };
            self.model_conflict |= slot.get_or_insert_with(|| name.clone()) != name;
        }
        if let Some(name) = &observation.provenance.secondary {
            self.model_conflict |= self.model.get_or_insert_with(|| name.clone()) != name;
        }
        if let Some(amount) = event.recorded_cost {
            self.cost_conflict |= *self.cost.get_or_insert(amount) != amount;
            self.verified_cost |= !observation.unverified_model;
        }
        self.zero_read |= event.tokens.cache_read == Some(0);
    }
}

pub(crate) struct Observations {
    winner: Observation,
    stored_winner: bool,
    fields: Fields,
    conflicting_counts: bool,
}

impl Observations {
    pub(crate) fn new(incoming: Observation) -> Self {
        let mut fields = Fields::default();
        fields.observe(&incoming);
        Self {
            winner: incoming,
            stored_winner: false,
            fields,
            conflicting_counts: false,
        }
    }

    pub(crate) fn observe(&mut self, other: Observation) {
        self.conflicting_counts |= !compatible(&other.event, &self.winner.event);
        self.fields.observe(&other);
        if other.rank() > self.winner.rank() {
            self.winner = other;
            self.stored_winner = true;
        }
    }

    // Only a count disagreement needs a second pass. A lower-ranked
    // observation may still corroborate the final winner.
    pub(crate) fn needs_recheck(&mut self) -> bool {
        if self.conflicting_counts {
            self.fields = Fields::default();
            self.fields.observe(&self.winner);
        }
        self.conflicting_counts
    }

    pub(crate) fn corroborate(&mut self, other: &Observation) {
        if compatible(&self.winner.event, &other.event) {
            self.fields.observe(other);
        }
    }

    pub(crate) fn needs_published_fields(&self) -> bool {
        (self.stored_winner && self.winner.layout == 2 && self.winner.event.recorded_cost.is_some())
            || self.fields.unverified.is_some()
            || (self.fields.cost.is_some() && !self.fields.verified_cost)
    }

    pub(crate) fn finish(self, published: Option<&UsageEvent>) -> (UsageEvent, bool) {
        let mut event = self.winner.event;
        let fields = self.fields;
        // A stored V2 ranking amount can have come from V1. When another
        // database is being scanned, only retain an already published match.
        if self.winner.rank_only_cost
            || (self.stored_winner
                && self.winner.layout == 2
                && !published.is_some_and(|old| {
                    old.revision == event.revision
                        && compatible(old, &event)
                        && old.recorded_cost == event.recorded_cost
                }))
        {
            event.recorded_cost = None;
        }
        if self.winner.provenance.reference {
            event.model = None;
        }
        // A legacy observation can retain an existing value and dispute a
        // different name. It cannot establish a new direct ID or log price.
        if let Some(old) =
            published.filter(|old| old.revision == event.revision && compatible(old, &event))
        {
            if (event.model.is_none() || self.winner.provenance.reference)
                && fields.unverified.is_some()
                && fields.unverified == old.model
            {
                event.model.clone_from(&old.model);
            }
            if event.recorded_cost.is_none()
                && !fields.verified_cost
                && !fields.cost_conflict
                && fields.cost == old.recorded_cost
            {
                event.recorded_cost = old.recorded_cost;
            }
        }
        let model_conflict = fields.model_conflict
            || fields.unverified.as_ref().is_some_and(|legacy| {
                fields
                    .model
                    .iter()
                    .chain(&fields.reference)
                    .any(|name| name != legacy)
            })
            || (fields.free_id.is_some() && fields.excludes_free)
            || fields
                .model
                .as_deref()
                .is_some_and(|id| !agrees_with_reference(fields.reference.as_deref(), id));
        if fields.zero_read && event.tokens.cache_read.is_none() {
            event.tokens.cache_read = Some(0);
        }
        (
            event,
            self.conflicting_counts || model_conflict || fields.cost_conflict,
        )
    }
}
