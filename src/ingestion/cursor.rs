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
    /// Digest of the compressed input whose frames were fully decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<Fingerprint>,
    pub change: Option<String>,
    // A rewrite can take several commits. A resumed suffix still has to
    // reconcile each response with its original physical slot.
    #[serde(default)]
    pub replay: bool,
}

impl Verified {
    fn read(cursor: &Cursor, json: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct Checkpoint {
            verified: Verified,
        }
        let saved = serde_json::from_str::<Checkpoint>(json).ok()?.verified;
        (saved.offset == cursor.offset
            && saved.prefix.map_or_else(
                || !saved.replay && cursor.guard.starts_with("zstd:complete:"),
                |p| {
                    saved.archive.is_none()
                        && !cursor.guard.starts_with("zstd:")
                        && p.length() == cursor.offset
                },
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

#[derive(Deserialize, Serialize)]
pub(crate) struct SnapshotState {
    pub(crate) gemini: Scope,
    #[serde(flatten)]
    pub(crate) fingerprint: Fingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) change: Option<String>,
}

pub(crate) const JSONL_V1: &str = "jsonl-v1:";
pub(crate) const ANTIGRAVITY_STATE: &str = "agy-v1:";

pub(crate) const MAX_BLOCKS: usize = 8192;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct MessageProof {
    pub(crate) blocks: Vec<String>,
    pub(crate) change: Option<String>,
}
impl MessageProof {
    pub(crate) fn read(cursor: &Cursor) -> Option<Self> {
        let json = cursor.state.strip_prefix("copies-v1:")?;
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
            "copies-v1:{}",
            serde_json::to_string(self).map_err(std::io::Error::other)?
        ))
    }
}

fn valid_native(source: Source, cursor: &Cursor) -> bool {
    if source == Source::OpenCode {
        if cursor.guard.starts_with("sqlite:") {
            return cursor.offset == 0 && MessageProof::read(cursor).is_some();
        }
        return cursor.guard.starts_with("snapshot:opencode:")
            && serde_json::from_str::<Fingerprint>(&cursor.state)
                .is_ok_and(|prefix| prefix.length() == cursor.offset);
    }
    if !cursor.guard.starts_with("snapshot:") {
        return false;
    }
    let gemini = source == Source::Gemini;
    let prefix = if gemini { JSONL_V1 } else { ANTIGRAVITY_STATE };
    if let Some(json) = cursor.state.strip_prefix(prefix) {
        return serde_json::from_str::<LogState>(json).is_ok_and(|state| {
            state.prefix.length() == cursor.offset && state.gemini.is_some() == gemini
        });
    }
    gemini
        && serde_json::from_str::<SnapshotState>(&cursor.state)
            .is_ok_and(|state| state.fingerprint.length() == cursor.offset)
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct LogState {
    pub(crate) prefix: Fingerprint,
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
    pub(crate) sessions: BTreeMap<String, BTreeMap<u64, String>>,
    pub(crate) last_response: Option<u64>,
    pub(crate) inferred_through: BTreeMap<String, u64>,
    pub(crate) layout_checked: bool,
}

/// Return the checked Codex proof to the scanner so it need not decode
/// the checkpoint a second time. A new file or Claude has no Codex proof.
pub(crate) fn checked_rollout_cursor(
    source: Source,
    cursor: &Cursor,
) -> Result<Option<Verified>, ()> {
    if cursor == &Cursor::default() {
        return Ok(None);
    }
    let json = cursor
        .state
        .strip_prefix(rollout_cursor_prefix(source))
        .ok_or(())?;
    if !Parser::valid_checkpoint(source, json) {
        return Err(());
    }
    match source {
        Source::Codex => Verified::read(cursor, json).map(Some).ok_or(()),
        _ => Ok(None),
    }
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
        Source::Codex | Source::Claude => checked_rollout_cursor(source, cursor).is_ok(),
        _ => valid_native(source, cursor),
    }
}

pub(crate) fn rollout_cursor_prefix(source: Source) -> &'static str {
    if source == Source::Codex {
        "codex-v1:"
    } else {
        "claude-v1:"
    }
}
