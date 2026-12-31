//! Evidence attached to a parsed event until the writer reconciles it with
//! existing usage. These values are never part of a report or UI request.
use crate::domain::{Source, Tokens, UsageEvent, fingerprint};

pub(crate) mod cursor;
mod file_id;
pub(crate) mod gemini;
pub(crate) mod lineage;
pub(crate) use file_id::file_id;

// Stored rollout prefixes and Gemini projections use the same FNV-1a
// update. Each caller owns the byte layout of its persisted fingerprint.
pub(crate) const HASH_OFFSET: u64 = 0xcbf29ce484222325;

pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    extend_hash(HASH_OFFSET, bytes)
}

pub(crate) fn extend_hash(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

// Preserve the format tier ahead of the observation time in the stored revision.
pub(crate) const GEMINI_JSONL_PRIORITY: i64 = 1 << 62;

pub(crate) enum GeminiFormat {
    Snapshot,
    JsonLines,
}

impl GeminiFormat {
    pub(crate) fn revision(self, modified_micros: i64) -> i64 {
        let timestamp = modified_micros.min(GEMINI_JSONL_PRIORITY - 1);
        match self {
            Self::Snapshot => timestamp,
            Self::JsonLines => GEMINI_JSONL_PRIORITY + timestamp,
        }
    }
}

pub(crate) struct IngestEvent {
    pub offset: u64,
    pub event: UsageEvent,
    pub attribution: Attribution,
    pub evidence: Evidence,
    pub prior_event: Option<String>,
    // A foreign response can also be cited without a thread in this rollout.
    pub enclosing_response: Option<String>,
    pub model_basis: Option<cursor::ModelBasis>,
}

/// No evidence, exactly one identifier, or a conflict (empty identifier).
/// Merge the dimensions independently so a disputed directory cannot hide a
/// known session. Only fingerprints leave the parser.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Attribution {
    pub session: Option<String>,
    pub directory: Option<String>,
}

impl Attribution {
    pub(crate) fn session(source: Source, id: &str) -> Self {
        Self {
            session: (!id.trim().is_empty()).then(|| fingerprint(source, "session", id)),
            directory: None,
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        fn combine(current: &mut Option<String>, incoming: Option<String>) {
            if let Some(value) = incoming {
                match current {
                    None => *current = Some(value),
                    Some(prior) if *prior != value => prior.clear(),
                    _ => {}
                }
            }
        }
        combine(&mut self.session, other.session);
        combine(&mut self.directory, other.directory);
    }
}

/// Source-specific evidence is mutually exclusive. Direct events can be upserted
/// immediately, while fragments and forked responses need a committed baseline.
pub(crate) enum Evidence {
    Direct,
    Claude(Tokens),
    Codex(CodexResponse),
    CodexSnapshot { implicit_thread: bool },
}

// Almost every record is usage. Keep the bounded batch contiguous instead
// of allocating one box per parsed line just to shrink the rare fork variant.
#[allow(clippy::large_enum_variant)]
pub(crate) enum IngestRecord {
    Usage(IngestEvent),
    // The parser already matched this snapshot. It can never supply usage.
    CodexHint(UsageEvent, cursor::ModelBasis),
    CodexContext {
        fork: Option<CodexFork>,
        directory: Option<CodexDirectory>,
    },
}

/// Context may rule out a single-directory session. It cannot by itself
/// assign any usage to a directory.
pub(crate) struct CodexDirectory {
    pub session: String,
    pub directory: String,
}

pub(crate) struct CodexFork {
    pub thread: String,
    pub parent: String,
    pub cutoff: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexResponse {
    pub thread: String,
    pub ordinal: u64,
    pub id: Option<String>,
    pub explicit_thread: bool,
    #[serde(default)]
    pub inferred_model: bool,
}

// The raw ordinal observation is still checked in full before publishing
// directory evidence. Only the model on its projection may have been filled.
pub(crate) fn matches_projection(
    stored: &UsageEvent,
    raw: &UsageEvent,
    response: Option<&CodexResponse>,
) -> bool {
    if stored == raw {
        return true;
    }
    if !response.is_some_and(|r| r.inferred_model) {
        return false;
    }
    let mut projected = raw.clone();
    projected.model.clone_from(&stored.model);
    stored == &projected
}

impl From<UsageEvent> for IngestEvent {
    fn from(event: UsageEvent) -> Self {
        Self {
            offset: 0,
            event,
            attribution: Attribution::default(),
            evidence: Evidence::Direct,
            prior_event: None,
            enclosing_response: None,
            model_basis: None,
        }
    }
}

/// Length-prefix the scope so separators inside identifiers are unambiguous.
pub(crate) fn scoped_key(kind: &str, scope: &str, suffix: &str) -> String {
    format!("{kind}:{}:{scope}:{suffix}", scope.len())
}

pub(crate) fn counter_values(tokens: Tokens) -> [Option<u64>; 5] {
    [
        tokens.input,
        tokens.output,
        tokens.total,
        tokens.cache_read,
        tokens.cache_write,
    ]
}

pub(crate) fn has_usage(tokens: Tokens) -> bool {
    counter_values(tokens)
        .into_iter()
        .chain([tokens.cache_write_extended])
        .flatten()
        .any(|value| value > 0)
}

/// Only for monotonic counters. Revised snapshots can legitimately decrease.
pub(crate) fn monotonic_merge(prior: Tokens, next: Tokens) -> Tokens {
    Tokens {
        input: prior.input.max(next.input),
        output: prior.output.max(next.output),
        total: prior.total.max(next.total),
        cache_read: prior.cache_read.max(next.cache_read),
        cache_write: prior.cache_write.max(next.cache_write),
        cache_write_extended: prior.cache_write_extended.max(next.cache_write_extended),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_fingerprints_do_not_depend_on_chunk_boundaries() {
        let expected = 0x8594_4171_f739_67e8;
        assert_eq!(hash_bytes(b"foobar"), expected);
        assert_eq!(extend_hash(hash_bytes(b"foo"), b"bar"), expected);
        assert_eq!(hash_bytes(b""), HASH_OFFSET);
    }

    #[test]
    fn a_newer_snapshot_cannot_outrank_a_jsonl_record() {
        assert!(GeminiFormat::Snapshot.revision(i64::MAX) < GeminiFormat::JsonLines.revision(0));
        assert_eq!(GeminiFormat::JsonLines.revision(i64::MAX), i64::MAX);
        assert!(GeminiFormat::JsonLines.revision(2) > GeminiFormat::JsonLines.revision(1));
    }

    #[test]
    fn scoped_ids_keep_embedded_separators_and_utf8_lengths() {
        assert_ne!(
            scoped_key("step", "a:b", "c"),
            scoped_key("step", "a", "b:c")
        );
        assert_eq!(scoped_key("message", "会话 A", "1"), "message:8:会话 A:1");
    }

    #[test]
    fn monotonic_fragments_preserve_unknown_and_observed_zero_in_any_order() {
        let first = Tokens {
            input: Some(8),
            output: None,
            cache_read: Some(0),
            ..Tokens::default()
        };
        let second = Tokens {
            input: Some(1),
            output: Some(3),
            ..Tokens::default()
        };
        let combined = monotonic_merge(first, second);
        assert_eq!(combined, monotonic_merge(second, first));
        assert_eq!(combined, monotonic_merge(combined, first));
        assert_eq!(
            (
                combined.input,
                combined.output,
                combined.cache_read,
                combined.cache_write
            ),
            (Some(8), Some(3), Some(0), None)
        );
    }
}
