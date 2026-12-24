//! Gemini has ordered updates inside one file. Across files the message time
//! identifies usage, not an edit. The format and the observed content change
//! are our only revision evidence. A digest breaks ties, never dates them.
use crate::domain::{Tokens, UsageEvent};

// The original digest and revision policy treated an omitted cached
// count as zero. Its presence only qualifies a cache hit sample.
fn revision_tokens(mut tokens: Tokens) -> Tokens {
    if tokens.cache_write.is_some() {
        tokens.cache_read.get_or_insert(0);
    }
    tokens
}

// Include the model in the fingerprint to detect model-only edits.
fn extend_hash(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}
pub(crate) fn projection(event: &UsageEvent) -> i64 {
    let mut hash = extend_hash(0xcbf29ce484222325, &event.timestamp.to_le_bytes());
    let tokens = revision_tokens(event.tokens);
    for count in [
        tokens.input,
        tokens.output,
        tokens.total,
        tokens.cache_read,
        tokens.cache_write,
        tokens.cache_write_extended,
    ] {
        hash = extend_hash(hash, &[u8::from(count.is_some())]);
        if let Some(count) = count {
            hash = extend_hash(hash, &count.to_le_bytes());
        }
    }
    event
        .model
        .as_deref()
        .map_or(hash, |model| extend_hash(hash, model.as_bytes())) as i64
}

pub(crate) struct Observation {
    pub event: UsageEvent,
    pub raw: i64,
    pub model_revision: Option<i64>,
}

impl Observation {
    /// Staging kept the last raw row and the last usable model in this scan.
    /// A verified append can continue a previous scan's model. Replaying the
    /// same final evidence, even via different intermediate rows, is a no-op.
    pub fn reconcile(&mut self, previous: &Self, explicit_model: bool) -> bool {
        if self.event.model.is_none() {
            self.event.model.clone_from(&previous.event.model);
        }
        // A full replay may have recovered the same model from an older
        // line. It has no stronger provenance than a verified append.
        if !explicit_model && self.event.model == previous.event.model {
            self.model_revision = previous.model_revision;
        }
        // A model correction alone must not promote stale counts over a newer copy.
        if revision_tokens(self.event.tokens) == revision_tokens(previous.event.tokens)
            && self.event.timestamp == previous.event.timestamp
        {
            self.event.revision = previous.event.revision;
            if self.raw == previous.raw && self.event.model == previous.event.model {
                self.model_revision = previous.model_revision;
                return self.event.tokens.cache_read != previous.event.tokens.cache_read;
            }
        }
        true
    }

    // The final components make the ordering total even in the exceptional
    // case of a 64-bit digest collision. They have no revision semantics.
    fn tie_break(&self) -> (i64, i64, [Option<u64>; 5]) {
        (
            self.raw,
            self.event.timestamp,
            super::counter_values(revision_tokens(self.event.tokens)),
        )
    }
}

#[derive(Default)]
pub(crate) struct Decision {
    winner: Option<Observation>,
    model: Option<(i64, i64, u64, String)>,
    reported_zero: bool,
    usage_conflict: bool,
    model_conflict: bool,
}

impl Decision {
    pub fn consider(&mut self, candidate: Observation) {
        if let (Some(name), Some(revision)) = (&candidate.event.model, candidate.model_revision) {
            let digest = extend_hash(0xcbf29ce484222325, name.as_bytes());
            match &self.model {
                Some((best, ..)) if revision < *best => {}
                Some((best, raw, hash, known)) if revision == *best => {
                    self.model_conflict |= known != name;
                    if (candidate.raw, digest, name) > (*raw, *hash, known) {
                        self.model = Some((revision, candidate.raw, digest, name.clone()));
                    }
                }
                _ => {
                    self.model_conflict = false;
                    self.model = Some((revision, candidate.raw, digest, name.clone()));
                }
            }
        }

        if let Some(winner) = &self.winner {
            match candidate.event.revision.cmp(&winner.event.revision) {
                std::cmp::Ordering::Less => return,
                std::cmp::Ordering::Equal => {
                    // Model presence affects the digest, but identical
                    // counts can still corroborate an explicit cache miss.
                    self.reported_zero |= winner.event.tokens.cache_read == Some(0)
                        || candidate.event.tokens.cache_read == Some(0);
                    self.usage_conflict |= winner.event.timestamp != candidate.event.timestamp
                        || revision_tokens(winner.event.tokens)
                            != revision_tokens(candidate.event.tokens);
                    // Identical revisions can corroborate an explicit miss.
                    if (
                        candidate.tie_break(),
                        candidate.event.tokens.cache_read.is_some(),
                    ) <= (winner.tie_break(), winner.event.tokens.cache_read.is_some())
                    {
                        return;
                    }
                }
                std::cmp::Ordering::Greater => {
                    self.usage_conflict = false;
                    self.reported_zero = false;
                }
            }
        }
        self.winner = Some(candidate);
    }

    pub fn finish(self) -> Option<(UsageEvent, bool)> {
        let mut event = self.winner?.event;
        if !self.usage_conflict && self.reported_zero {
            event.tokens.cache_read = Some(0);
        }
        event.model = self.model.map(|(_, _, _, name)| name);
        Some((event, self.usage_conflict || self.model_conflict))
    }
}
