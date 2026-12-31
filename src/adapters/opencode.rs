//! Resolve one revision from its observations. The store owns row order and transaction boundaries.
use crate::domain::{Tokens, UsageEvent};
use crate::ingestion::counter_values;

pub(crate) fn compatible(a: &UsageEvent, b: &UsageEvent) -> bool {
    let counts = |t: Tokens| Tokens {
        cache_read: Some(t.cache_read.unwrap_or(0)),
        ..t
    };
    a.timestamp == b.timestamp && counts(a.tokens) == counts(b.tokens)
}

// Prefer a whole observation. Use stable content, never directory traversal,
// file mtimes or a sum of components from disagreeing messages, to break ties.
fn rank(event: &UsageEvent, layout: u8) -> impl Ord + '_ {
    let t = event.tokens;
    (
        layout,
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

pub(crate) struct Observations<'a> {
    incoming: &'a UsageEvent,
    winner: (UsageEvent, u8),
    conflict: bool,
    model: Option<String>,
    cost: Option<u128>,
}

impl<'a> Observations<'a> {
    pub(crate) fn new(incoming: &'a UsageEvent, layout: u8) -> Self {
        Self {
            incoming,
            winner: (incoming.clone(), layout),
            conflict: false,
            model: None,
            cost: None,
        }
    }

    pub(crate) fn observe(&mut self, other: UsageEvent, layout: u8) {
        self.conflict |= !compatible(&other, self.incoming);
        if let Some(name) = &other.model {
            self.conflict |= self.model.get_or_insert_with(|| name.clone()) != name;
        }
        if let Some(amount) = other.recorded_cost {
            self.conflict |= *self.cost.get_or_insert(amount) != amount;
        }
        if rank(&other, layout) > rank(&self.winner.0, self.winner.1) {
            self.winner = (other, layout);
        }
    }

    pub(crate) fn finish(self) -> (UsageEvent, bool) {
        (self.winner.0, self.conflict)
    }
}
