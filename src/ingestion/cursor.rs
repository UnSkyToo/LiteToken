//! Shared, storage-independent checkpoint formats. Importers and restore
//! validation must agree on the exact version, identity and prefix evidence.
use crate::adapters::Parser;
use crate::domain::{Cursor, Source};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
pub(crate) struct Fingerprint {
    pub(crate) length: u64,
    pub(crate) hash: u64,
}

impl Fingerprint {
    pub(crate) fn length(self) -> u64 {
        self.length
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Verified {
    pub offset: u64,
    pub prefix: Option<Fingerprint>,
    pub change: Option<String>,
}

impl Verified {
    pub(crate) fn read(cursor: &Cursor) -> Option<Self> {
        #[derive(Deserialize)]
        struct Checkpoint {
            verified: Verified,
        }
        let json = cursor.state.split_once(':')?.1;
        let saved = serde_json::from_str::<Checkpoint>(json).ok()?.verified;
        (saved.offset == cursor.offset
            && saved.prefix.map_or_else(
                || cursor.guard.starts_with("zstd:"),
                |p| !cursor.guard.starts_with("zstd:") && p.length() == cursor.offset,
            ))
        .then_some(saved)
    }

    pub(crate) fn save(&self, parser: &Parser) -> String {
        format!(
            "{}{}",
            rollout_cursor_prefix(Source::Codex),
            parser.verified_checkpoint(self)
        )
    }
}

pub(crate) fn valid_proof(cursor: &Cursor, json: &str) -> bool {
    #[derive(Deserialize)]
    struct Saved {
        #[serde(default)]
        verified: Option<Verified>,
    }
    serde_json::from_str::<Saved>(json)
        .is_ok_and(|s| s.verified.is_none() || Verified::read(cursor).is_some())
}

pub(crate) fn needs_backfill(cursor: &Cursor) -> bool {
    cursor.state.starts_with("rollout-v5:") || cursor.state.starts_with("rollout-v6:")
}

// Keep the v6 snapshot's top-level length and hash fields readable.
#[derive(Deserialize, Serialize)]
pub(crate) struct SnapshotState {
    #[serde(default)]
    pub(crate) gemini: Option<Scope>,
    #[serde(flatten)]
    pub(crate) fingerprint: Fingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) change: Option<String>,
}

pub(crate) const JSONL_V1: &str = "jsonl-v1:";
pub(crate) const ANTIGRAVITY_STATE: &str = "jsonl-v2:";

pub(crate) const MAX_BLOCKS: usize = 8192;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct MessageProof {
    pub(crate) blocks: Vec<String>,
    pub(crate) change: Option<String>,
}
impl MessageProof {
    pub(crate) fn read(cursor: &Cursor) -> Option<Self> {
        let json = cursor.state.strip_prefix("copies-v2:")?;
        if json.len() > MAX_BLOCKS * 36 + 1024 {
            return None;
        }
        let proof: Self = serde_json::from_str(json).ok()?;
        (proof.blocks.len() <= MAX_BLOCKS
            && proof.blocks.iter().all(|b| {
                b.is_empty() || (b.len() == 32 && b.bytes().all(|c| c.is_ascii_hexdigit()))
            }))
        .then_some(proof)
    }
    pub(crate) fn save(&self) -> std::io::Result<String> {
        Ok(format!(
            "copies-v2:{}",
            serde_json::to_string(self).map_err(std::io::Error::other)?
        ))
    }
}

fn valid_native(source: Source, cursor: &Cursor) -> bool {
    if source == Source::OpenCode {
        if cursor.guard.starts_with("sqlite:") {
            return cursor.offset == 0
                && (matches!(cursor.state.as_str(), "" | "copies-v1")
                    || MessageProof::read(cursor).is_some());
        }
        return cursor.state.is_empty()
            || (cursor.guard.starts_with("snapshot:opencode-")
                && serde_json::from_str::<Fingerprint>(&cursor.state)
                    .is_ok_and(|prefix| prefix.length() == cursor.offset));
    }
    if let Some(json) = cursor.state.strip_prefix(JSONL_V1).or_else(|| {
        (source == Source::Antigravity)
            .then(|| cursor.state.strip_prefix(ANTIGRAVITY_STATE))
            .flatten()
    }) {
        return cursor.guard.starts_with("snapshot:")
            && serde_json::from_str::<LogState>(json)
                .is_ok_and(|state| state.prefix.length() == cursor.offset);
    }
    cursor.state.is_empty()
        || (source == Source::Gemini
            && cursor.guard.starts_with("snapshot:")
            && serde_json::from_str::<SnapshotState>(&cursor.state)
                .is_ok_and(|state| state.fingerprint.length() == cursor.offset))
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct LogState {
    pub(crate) prefix: Fingerprint,
    #[serde(default)]
    pub(crate) checked_envelopes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gemini: Option<Scope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) change: Option<String>,
    pub(crate) antigravity: ModelContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file_identity: Option<String>,
    // Keep the initial fallback scope even when a transcript is moved into
    // or out of .system_generated/logs. An absent scope means file identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) folder_session: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Scope {
    pub(crate) session: Option<String>,
    #[serde(default)]
    pub(crate) withdrawn: bool,
    pub(crate) project: Option<String>,
    pub(crate) workspace: Option<String>,
    // Markers are path-specific. Only recording metadata belongs in the
    // cursor, which JSONL aliases share by physical file identity.
    #[serde(skip)]
    pub(crate) marker: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct ModelContext {
    pub(crate) switches: BTreeMap<u64, String>,
    // Older checkpoints put even explicitly scoped switches into the
    // file-wide map. Replay those files once to recover their scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sessions: Option<BTreeMap<String, BTreeMap<u64, String>>>,
    pub(crate) last_response: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inferred_through: Option<BTreeMap<String, u64>>,
    #[serde(default)]
    pub(crate) layout_checked: bool,
}

pub(crate) fn old_claude_state(state: &str) -> Option<&str> {
    state
        .strip_prefix("rollout-v4:")
        .or_else(|| state.strip_prefix("claude-v5:"))
}

pub(crate) fn valid_rollout_cursor(source: Source, cursor: &Cursor) -> bool {
    let Some((version, json)) = cursor.state.split_once(':') else {
        return !cursor.state.starts_with("rollout-") && !cursor.state.starts_with("claude-");
    };
    let recognized = match source {
        Source::Codex => matches!(version, "rollout-v5" | "rollout-v6" | "rollout-v7"),
        Source::Claude => matches!(version, "rollout-v4" | "claude-v5" | "claude-v6"),
        _ => false,
    };
    if !recognized {
        // Other legacy cursors only participate in a full replay.
        return true;
    }
    Parser::valid_checkpoint(
        source,
        json,
        cursor.state.starts_with(rollout_cursor_prefix(source)),
    ) && (source != Source::Codex || valid_proof(cursor, json))
}

/// Only the adapter owning the cursor can validate its serialized state.
/// Non-adapter keys belong to library clients of Store::apply_batch.
pub(crate) fn valid_cursor(key: &str, cursor: &Cursor) -> bool {
    let Some((name, _)) = key.split_once(':') else {
        return true;
    };
    let Some(source) = Source::ALL.into_iter().find(|s| s.id() == name) else {
        return true;
    };
    if cursor == &Cursor::default() {
        return true;
    }
    match source {
        Source::Codex | Source::Claude => {
            if source == Source::Codex
                && matches!(
                    cursor.state.as_str(),
                    "rollout-retired:" | "rollout-review:"
                )
            {
                return true;
            }
            if let Some((version, json)) = cursor.state.split_once(':')
                && (version.starts_with("rollout-") || version.starts_with("claude-"))
            {
                let older = matches!(version, "rollout-v1" | "rollout-v2" | "rollout-v3")
                    || (source == Source::Codex && version == "rollout-v4");
                if older {
                    return serde_json::from_str::<serde_json::Value>(json)
                        .is_ok_and(|v| v.is_object());
                }
                if !(cursor.state.starts_with(rollout_cursor_prefix(source))
                    || (source == Source::Claude && old_claude_state(&cursor.state).is_some())
                    || (source == Source::Codex && needs_backfill(cursor)))
                {
                    return false;
                }
                return valid_rollout_cursor(source, cursor);
            }
            cursor.state.is_empty()
                || serde_json::from_str::<serde_json::Value>(&cursor.state)
                    .is_ok_and(|v| v.is_object())
        }
        _ => valid_native(source, cursor),
    }
}

pub(crate) fn rollout_cursor_prefix(source: Source) -> &'static str {
    if source == Source::Codex {
        "rollout-v7:"
    } else {
        "claude-v6:"
    }
}
