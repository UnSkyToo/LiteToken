//! Shared, storage-independent checkpoint formats. Importers and restore
//! validation must agree on the exact version, identity and prefix evidence.
use crate::adapters::Parser;
use crate::adapters::opencode::{Provenance, ZeroRoute};
use crate::domain::{Cursor, Source, Tokens, UsageEvent};
use serde::{Deserialize, Serialize};
use siphasher::sip::SipHasher24;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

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
    // Absent on older checkpoints. Extra evidence for snapshot ownership
    // and pricing is kept with its verified source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses: Option<ResponseProof>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ResponseProof {
    pub origin: String,
    // A partial rewrite still needs the old slots beyond this batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_end: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shared: BTreeMap<String, SharedResponse>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provisional: BTreeMap<String, ProvisionalSnapshots>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub snapshots: BTreeMap<String, SnapshotSlot>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub foreign: BTreeSet<String>,
    // None predates model provenance. A verified prefix is revisited once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<BTreeMap<String, ModelProof>>,
    // Earlier pricing checkpoints could carry a withdrawn report as local
    // evidence or omit an anonymous observation attached to a named response.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pricing_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_prefix: Option<u64>,
    // A replaced or unreadable legacy prefix cannot exclude an offline
    // contributor to a shared response.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified_history: bool,
    // Keep the original response-only pricing key space readable by
    // older versions. These keys identify actual ordinal observations.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ordinal_models: BTreeMap<String, ModelProof>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum ModelSource {
    Reported,
    Snapshot {
        implicit: bool,
    },
    Context,
    Provider,
    BeforeSnapshot {
        context: bool,
        model: Option<String>,
    },
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ModelBasis {
    pub source: ModelSource,
    pub nanos: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inconsistent: bool,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ModelClaim {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_legacy_prefix: bool,
    pub basis: ModelBasis,
    pub timestamp: i64,
    pub tokens: Tokens,
    pub model: Option<String>,
    // A formerly unique report needs separate evidence only when a second
    // writer appears. The original writer's next verified report replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ModelProof {
    pub claims: Vec<ModelClaim>,
    // A verified weak copy does not own an unexplained shared legacy price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattributed_model: Option<String>,
    // A report or a verified legacy reference explains the old model.
    // Keep that fact even when a later replay withdraws its evidence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_confirmed: bool,
    // A complete replay of the original writer no longer contains the
    // primary report carried by another file. Absence offline is not proof.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withdrawn: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disputed: bool,
}

impl ModelProof {
    fn valid_ordinal(&self, key: &str, replay: bool) -> bool {
        let Some((kind, scoped)) = key.split_once(':') else {
            return false;
        };
        let Some(suffix) = scoped
            .split_once(':')
            .and_then(|(n, s)| s.get(n.parse::<usize>().ok()?..))
            .and_then(|s| s.strip_prefix(':'))
        else {
            return false;
        };
        matches!(kind, "explicit" | "observed")
            && suffix
                .strip_suffix(':')
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| n <= i64::MAX as u64)
            && self.valid(replay)
            && !self.claims.is_empty()
            && self.claims.iter().all(|c| {
                c.carried_from.is_none() && !matches!(c.basis.source, ModelSource::Snapshot { .. })
            })
    }

    fn valid(&self, replay: bool) -> bool {
        (!self.stale || replay)
            && self
                .unattributed_model
                .as_ref()
                .is_none_or(|m| !m.trim().is_empty())
            && self.claims.iter().all(|c| {
                (!c.from_legacy_prefix
                    || (c.carried_from.is_none()
                        && !matches!(c.basis.source, ModelSource::Snapshot { .. })))
                    && (!self.withdrawn
                        || c.carried_from.is_some()
                        || matches!(c.basis.source, ModelSource::Snapshot { .. }))
                    && c.basis.nanos < 2_000_000_000
                    && super::has_usage(c.tokens)
                    && c.model.as_ref().is_none_or(|s| !s.trim().is_empty())
                    && (c.model.is_some() || c.basis.source == ModelSource::Provider)
                    && match &c.basis.source {
                        ModelSource::Snapshot { .. } => {
                            c.tokens.input.is_some() && c.tokens.output.is_some()
                        }
                        ModelSource::BeforeSnapshot { context, model } => {
                            (!*context || model.is_some())
                                && model.as_ref().is_none_or(|m| !m.trim().is_empty())
                        }
                        _ => true,
                    }
                    && c.carried_from.as_ref().is_none_or(|origin| {
                        origin.starts_with("codex:")
                            && origin.len() > 6
                            && c.basis.source == ModelSource::Reported
                    })
            })
    }
}

// A role alone does not prove which counts contributed to a shared slot.
// Only the writer that verified the transition from a unique snapshot can
// attest to the first offset. Other writers summarize their own updates.
#[derive(Deserialize, Serialize)]
pub(crate) struct ProvisionalSnapshots {
    pub first_offset: Option<u64>,
    pub implicit_only: bool,
    pub timestamp: i64,
    pub tokens: Tokens,
}

// A primary stops increases from snapshots, even across files.
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum SharedResponse {
    Snapshot,
    Primary,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SnapshotSlot {
    pub offset: u64,
    pub implicit_thread: bool,
}

impl ResponseProof {
    pub fn start_pricing(&mut self, rewrite: bool, prefix: Option<u64>) {
        let pricing = self.pricing.get_or_insert_default();
        if rewrite {
            self.unverified_history |= self.pricing_prefix.is_some();
            self.pricing_prefix = prefix;
            for proof in pricing.values_mut().chain(self.ordinal_models.values_mut()) {
                proof.stale = true;
            }
        }
    }

    pub fn ids(&self) -> impl Iterator<Item = &String> {
        self.snapshots
            .keys()
            .chain(&self.foreign)
            .chain(self.shared.keys())
    }

    pub fn resume(saved: Option<Self>, origin: &str, legacy: bool) -> Self {
        saved
            .filter(|proof| proof.origin == origin)
            .unwrap_or_else(|| Self {
                origin: origin.to_owned(),
                legacy,
                ..Default::default()
            })
    }

    pub fn finish(&mut self, end: u64) {
        self.pricing_prefix = None;
        self.prior_end = None;
        self.legacy = false;
        self.snapshots.retain(|_, slot| slot.offset < end);
    }

    fn valid(&self, end: u64, replay: bool) -> bool {
        self.origin.starts_with("codex:")
            && self
                .pricing_prefix
                .is_none_or(|n| replay && self.prior_end.is_some_and(|end| n <= end))
            && self.pricing.as_ref().is_none_or(|prices| {
                prices.iter().all(|(key, proof)| {
                    key.strip_prefix("response:")
                        .and_then(|s| s.split_once(':'))
                        .and_then(|(n, s)| s.get(n.parse::<usize>().ok()?..))
                        .is_some_and(|s| s.starts_with(':') && s.len() > 1)
                        && proof.valid(replay)
                })
            })
            && self.provisional.iter().all(|(id, group)| {
                self.shared.get(id) == Some(&SharedResponse::Snapshot)
                    && group.first_offset.is_none_or(|n| n <= i64::MAX as u64)
                    && super::has_usage(group.tokens)
            })
            && self
                .ordinal_models
                .iter()
                .all(|(key, proof)| proof.valid_ordinal(key, replay))
            && self.origin.len() > 6
            && (!self.legacy || replay)
            && self
                .prior_end
                .is_none_or(|prior| replay && prior <= i64::MAX as u64)
            && self
                .snapshots
                .values()
                .all(|slot| slot.offset < end.max(self.prior_end.unwrap_or(0)))
            && self
                .ids()
                .all(|key| key.len() == 32 && key.bytes().all(|c| c.is_ascii_hexdigit()))
    }
}

impl Verified {
    fn read(cursor: &Cursor, json: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct Checkpoint {
            verified: Verified,
        }
        let saved = serde_json::from_str::<Checkpoint>(json).ok()?.verified;
        (saved.offset == cursor.offset
            && saved
                .responses
                .as_ref()
                .is_none_or(|proof| proof.valid(cursor.offset, saved.replay))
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
    pub(crate) prefix_skipped: Option<bool>,
    pub(crate) gemini: Scope,
    #[serde(flatten)]
    pub(crate) fingerprint: Fingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) change: Option<String>,
}

pub(crate) const JSONL_V1: &str = "jsonl-v1:";
pub(crate) const ANTIGRAVITY_STATE: &str = "agy-v1:";

pub(crate) const MAX_BLOCKS: usize = 8192;

// Only exceptions to a directly reported model need storage. Small indexes
// are sparse. Larger ones use dictionary codes in committed observation order.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct MessageOrigins {
    // Older model indexes attest to every row except their listed
    // exceptions. An upgrade without an index can only attest to rows
    // actually accepted during replay, even after a complete file scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checked: Option<BTreeSet<u64>>,
    #[serde(default)]
    pub(crate) routes_verified: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    routes: BTreeMap<u64, ZeroRoute>,
    references: BTreeSet<u64>,
    secondary: BTreeMap<u64, String>,
    pub(crate) limited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) packed: Option<PackedOrigins>,
    #[serde(skip)]
    secondary_bytes: usize,
    #[serde(skip)]
    dictionary: BTreeMap<String, usize>,
    #[serde(skip)]
    dictionary_bytes: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) secondary_limited: bool,
}

pub(crate) const MAX_OBSERVATIONS: usize = MAX_BLOCKS * 256;
const MAX_SECONDARY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct PackedOrigins {
    pub(crate) count: usize,
    pub(crate) digest: String,
    pub(crate) names: Vec<String>,
    pub(crate) codes: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) routes: Option<PackedRoutes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unchecked: Option<PackedRoutes>,
}

// Older readers validate every index and the ordered model digest. Bind
// the separate route evidence to that digest without changing either.
#[derive(Serialize, Deserialize)]
pub(crate) struct PackedRoutes {
    digest: u64,
    bytes: Vec<u8>,
}

impl PackedRoutes {
    fn checksum(models: &str, flags: &[u8]) -> u64 {
        let mut hash = SipHasher24::new();
        (models, flags).hash(&mut hash);
        hash.finish()
    }
    pub(crate) fn encode(models: &str, flags: &[u8]) -> std::io::Result<Option<Self>> {
        if flags.iter().all(|&flag| flag == 0) {
            return Ok(None);
        }
        Ok(Some(Self {
            digest: Self::checksum(models, flags),
            bytes: zstd::bulk::compress(flags, 1)?,
        }))
    }
    pub(crate) fn decode(&self, models: &str, count: usize) -> Option<Vec<u8>> {
        let flags = zstd::bulk::decompress(&self.bytes, count).ok()?;
        (flags.len() == count
            && flags.iter().all(|&flag| flag <= 3)
            && self.digest == Self::checksum(models, &flags))
        .then_some(flags)
    }
}

impl PackedOrigins {
    pub(crate) fn decode(&self) -> Option<Vec<u8>> {
        if self.count == 0
            || self.count > MAX_OBSERVATIONS
            || self.names.len() > self.count
            || self.names.iter().any(String::is_empty)
            || self.digest.len() != 32
            || !self.digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let data = zstd::bulk::decompress(&self.codes, self.count * 4).ok()?;
        if data.len() != self.count * 4 {
            return None;
        }
        let mut bytes = 0;
        for chunk in data.as_chunks::<4>().0 {
            let id = u32::from_le_bytes(*chunk) as usize >> 1;
            if id != 0 {
                bytes += self.names.get(id - 1)?.len();
                if bytes > MAX_SECONDARY_BYTES {
                    return None;
                }
            }
        }
        Some(data)
    }
}

impl MessageOrigins {
    pub(crate) fn require_replay(&mut self) {
        self.checked.get_or_insert_default();
    }

    pub(crate) fn tracks_replay(&self) -> bool {
        self.checked.is_some()
    }

    pub(crate) fn checked(&self, event: &UsageEvent, layout: u8) -> bool {
        self.checked
            .as_ref()
            .is_none_or(|rows| rows.contains(&Self::digest(event, layout)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.checked.is_none()
            && self.routes.is_empty()
            && self.references.is_empty()
            && self.secondary.is_empty()
            && self.packed.is_none()
            && !self.limited
            && !self.secondary_limited
    }

    fn digest(event: &UsageEvent, layout: u8) -> u64 {
        let mut hash = SipHasher24::new();
        (event, layout).hash(&mut hash);
        hash.finish()
    }

    fn name_bytes(name: &str) -> usize {
        serde_json::to_string(name)
            .expect("serializing a string")
            .len()
            + 1
    }

    fn add_name(&mut self, name: &str) {
        let count = self.dictionary.entry(name.to_owned()).or_default();
        if *count == 0 {
            self.dictionary_bytes += Self::name_bytes(name);
        }
        *count += 1;
        self.secondary_bytes += name.len();
    }

    pub(crate) fn record(&mut self, event: &UsageEvent, layout: u8, source: &Provenance) {
        self.routes_verified = true;
        if let Some(rows) = &mut self.checked {
            if rows.len() < MAX_OBSERVATIONS {
                rows.insert(Self::digest(event, layout));
            } else {
                self.limited = true;
            }
        }
        if source == &Provenance::default()
            && self.routes.is_empty()
            && self.references.is_empty()
            && self.secondary.is_empty()
        {
            return;
        }
        let key = Self::digest(event, layout);
        self.routes.remove(&key);
        if source.zero_route != ZeroRoute::Unspecified {
            if self.routes.len() == MAX_OBSERVATIONS {
                self.limited = true;
            } else {
                self.routes.insert(key, source.zero_route);
            }
        }
        self.references.remove(&key);
        if let Some(previous) = self.secondary.remove(&key) {
            self.secondary_bytes -= previous.len();
            if let Some(count) = self.dictionary.get_mut(&previous) {
                *count -= 1;
                if *count == 0 {
                    self.dictionary.remove(&previous);
                    self.dictionary_bytes -= Self::name_bytes(&previous);
                }
            }
        }
        if source.reference {
            if self.references.len() == MAX_OBSERVATIONS {
                self.limited = true;
            } else {
                self.references.insert(key);
            }
        }
        if let Some(name) = &source.secondary {
            // Reserve room for the ordered codes independently of the name
            // dictionary. Only publish a supplement we can retain on replay.
            if self.secondary.len() == MAX_OBSERVATIONS
                || self.secondary_bytes + name.len() > MAX_SECONDARY_BYTES
                || (!self.dictionary.contains_key(name)
                    && self.dictionary_bytes + Self::name_bytes(name) > MAX_BLOCKS * 24)
            {
                self.secondary_limited = true;
            } else {
                self.add_name(name);
                self.secondary.insert(key, name.clone());
            }
        }
    }

    pub(crate) fn needs_packing(&self) -> bool {
        self.checked.as_ref().map_or(0, BTreeSet::len) * 21
            + self.routes.len() * 34
            + self.references.len() * 21
            + self.secondary.len() * 26
            + self.secondary_bytes * 6
            > MAX_BLOCKS * 35
    }

    pub(crate) fn lookup(&self, event: &UsageEvent, layout: u8) -> Provenance {
        if self.references.is_empty() && self.secondary.is_empty() && self.routes.is_empty() {
            return Provenance::default();
        }
        let key = Self::digest(event, layout);
        Provenance {
            zero_route: self.routes.get(&key).copied().unwrap_or_default(),
            reference: self.references.contains(&key),
            secondary: self.secondary.get(&key).cloned(),
        }
    }

    pub(crate) fn read(cursor: &Cursor) -> Option<Self> {
        if cursor.guard.starts_with("sqlite:") && cursor.offset == 0 {
            MessageProof::read(cursor)?.origins
        } else if cursor.guard.starts_with("snapshot:opencode:") && cursor.state.len() <= 1024 {
            let snapshot: MessageSnapshot = serde_json::from_str(&cursor.state).ok()?;
            (snapshot.fingerprint.length == cursor.offset && snapshot.origins.packed.is_none())
                .then_some(snapshot.origins)
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(crate) struct ReplicaIndexes {
    pub(crate) current: Option<MessageOrigins>,
    pub(crate) verified: bool,
    // Missing evidence is distinct from a verified index with no exceptions.
    pub(crate) peers: std::collections::HashMap<String, Option<MessageOrigins>>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct MessageSnapshot {
    #[serde(flatten)]
    pub(crate) fingerprint: Fingerprint,
    pub(crate) origins: MessageOrigins,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct MessageProof {
    pub(crate) blocks: Vec<String>,
    pub(crate) change: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origins: Option<MessageOrigins>,
}
impl MessageProof {
    // No database stamp, block digest or file marker can authorize reuse
    // while a streaming import has only committed a prefix of its snapshot.
    pub(crate) const PARTIAL: &'static str = "sqlite:partial";

    pub(crate) fn has_stamp(cursor: &Cursor) -> bool {
        cursor.guard.starts_with("sqlite:") && cursor.guard != Self::PARTIAL
    }

    pub(crate) fn read(cursor: &Cursor) -> Option<Self> {
        let json = cursor.state.strip_prefix("copies-v1:")?;
        if json.len() > MAX_BLOCKS * 36 + 1024 {
            return None;
        }
        let mut proof: Self = serde_json::from_str(json).ok()?;
        if cursor.guard == Self::PARTIAL
            && (!proof.blocks.is_empty()
                || proof.change.is_some()
                || proof.origins.as_ref().is_none_or(MessageOrigins::is_empty))
        {
            return None;
        }
        if let Some(origins) = &mut proof.origins {
            for name in origins.secondary.values().cloned().collect::<Vec<_>>() {
                origins.add_name(&name);
            }
            if let Some(packed) = &origins.packed {
                if !origins.references.is_empty()
                    || !origins.secondary.is_empty()
                    || !origins.routes.is_empty()
                    || origins.checked.is_some()
                {
                    return None;
                }
                packed.decode()?;
                if let Some(routes) = &packed.routes {
                    routes.decode(&packed.digest, packed.count)?;
                }
                if let Some(unchecked) = &packed.unchecked {
                    let flags = unchecked.decode(&packed.digest, packed.count)?;
                    if flags.iter().any(|&flag| flag > 1) {
                        return None;
                    }
                }
            }
        }
        (proof.blocks.len() <= MAX_BLOCKS
            && proof.blocks.iter().all(|b| {
                b.is_empty() || (b.len() == 32 && b.bytes().all(|c| c.is_ascii_hexdigit()))
            }))
        .then_some(proof)
    }
    pub(crate) fn save(&mut self) -> std::io::Result<String> {
        // Block hashes are optional performance hints. Untracked tails
        // will be decoded on the next changed-file scan.
        let mut json = serde_json::to_string(self).map_err(std::io::Error::other)?;
        let limit = MAX_BLOCKS * 36 + 1024;
        if json.len() > limit {
            self.blocks.clear();
            json = serde_json::to_string(self).map_err(std::io::Error::other)?;
            if json.len() > limit {
                self.origins = Some(MessageOrigins {
                    limited: true,
                    ..Default::default()
                });
                self.change = None;
                json = serde_json::to_string(self).map_err(std::io::Error::other)?;
            }
        }
        Ok(format!("copies-v1:{json}"))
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
    pub(crate) prefix_skipped: Option<bool>,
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
) -> Result<(Option<Verified>, Option<bool>), ()> {
    if cursor == &Cursor::default() {
        return Ok((None, None));
    }
    let json = cursor
        .state
        .strip_prefix(rollout_cursor_prefix(source))
        .ok_or(())?;
    let skipped = Parser::checkpoint_skips(source, json)?;
    let verified = match source {
        Source::Codex => Some(Verified::read(cursor, json).ok_or(())?),
        _ => None,
    };
    Ok((verified, skipped))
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
