use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    HASH_OFFSET, RolloutKind, ScanError, archive_decoder, extend_hash, file_key, hash_bytes,
    rollout_name,
};
use crate::domain::Source;
use crate::store::{RolloutIdentity, SavedRollout, Store, UsageBatch};

pub(super) struct RolloutPath {
    pub key: String,
    pub path: PathBuf,
    pub kind: RolloutKind,
}

impl RolloutPath {
    pub(super) fn new(source: Source, path: PathBuf, kind: RolloutKind) -> Self {
        Self {
            key: file_key(source, &path),
            path,
            kind,
        }
    }
}

pub(super) type RolloutCatalog<'a> = HashMap<&'a str, &'a RolloutPath>;

pub(super) fn audit_rollouts(
    store: &mut Store,
    files: &RolloutCatalog<'_>,
) -> rusqlite::Result<()> {
    let pending = store.rollout_audit_files()?;
    for group in pending.chunk_by(|a, b| a.identity.namespace == b.identity.namespace) {
        if let Some(split) = compare_saved_prefixes(store, group, files)? {
            store.finish_rollout_audit(&group[0].identity.namespace, split)?;
        }
    }
    Ok(())
}

fn compare_saved_prefixes(
    store: &Store,
    group: &[SavedRollout],
    files: &RolloutCatalog<'_>,
) -> rusqlite::Result<Option<bool>> {
    let mut complete = true;
    for (index, longer) in group.iter().enumerate() {
        for shorter in &group[..index] {
            let short = Fingerprint::from_identity(&shorter.identity);
            let long = &longer.identity;
            let same_prefix = if short.length == long.length {
                Some(matches_identity(short, long))
            } else {
                let live = files
                    .get(longer.cursor_key.as_str())
                    .and_then(|file| has_saved_prefix(&file.path, file.kind, short, long));
                if live.is_some() {
                    live
                } else if store.has_archive_prefix(&long.namespace, long.length, long.hash)?
                    && store.has_archive_prefix(&long.namespace, short.length, short.hash)?
                {
                    Some(true)
                } else {
                    None
                }
            };
            match same_prefix {
                Some(false) => {
                    // A mismatch explains the bad grouping, but we need both
                    // inputs to reconstruct the events that were overwritten.
                    return Ok(group
                        .iter()
                        .all(|saved| {
                            files.get(saved.cursor_key.as_str()).is_some_and(|file| {
                                has_saved_prefix(
                                    &file.path,
                                    file.kind,
                                    Fingerprint::from_identity(&saved.identity),
                                    &saved.identity,
                                ) == Some(true)
                            })
                        })
                        .then_some(true));
                }
                None => complete = false,
                Some(true) => {}
            }
        }
    }
    Ok(complete.then_some(false))
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
pub(super) struct Fingerprint {
    length: u64,
    hash: u64,
}

impl Default for Fingerprint {
    fn default() -> Self {
        Self {
            length: 0,
            hash: HASH_OFFSET,
        }
    }
}

impl Fingerprint {
    fn from_identity(identity: &RolloutIdentity) -> Self {
        Self {
            length: identity.length,
            hash: identity.hash,
        }
    }

    pub(super) fn length(self) -> u64 {
        self.length
    }

    pub(super) fn include(&mut self, bytes: &[u8]) {
        self.length += bytes.len() as u64;
        self.hash = extend_hash(self.hash, bytes);
    }

    pub(super) fn read(mut self, mut reader: impl Read) -> io::Result<Self> {
        let mut buffer = [0; 64 * 1024];
        loop {
            let length = reader.read(&mut buffer)?;
            if length == 0 {
                return Ok(self);
            }
            self.include(&buffer[..length]);
        }
    }

    pub(super) fn through(self, reader: &mut (impl Read + Seek), length: u64) -> io::Result<Self> {
        let remaining = length
            .checked_sub(self.length)
            .ok_or(io::ErrorKind::InvalidInput)?;
        reader.seek(SeekFrom::Start(self.length))?;
        let fingerprint = self.read(reader.take(remaining))?;
        if fingerprint.length != length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(fingerprint)
    }
}

// Hash exactly what the parser consumed, including skipped and oversized lines.
// Validation reads go directly to the inner reader so they don't extend the hash.
pub(super) struct DigestReader<'a, R = File> {
    pub inner: &'a mut BufReader<R>,
    pub digest: Fingerprint,
}

impl<R: Read> Read for DigestReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.digest.include(&buf[..count]);
        Ok(count)
    }
}

impl<R: Read> BufRead for DigestReader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.digest.include(&self.inner.buffer()[..amount]);
        self.inner.consume(amount);
    }
}

pub(super) struct RolloutFile {
    pub namespace: String,
    pub name: String,
    stored: Option<RolloutIdentity>,
    compressed: bool,
    physical_id: Option<String>,
    known_handle: bool,
    prior_scope: Option<String>,
    known_generation: bool,
    probe: Option<Fingerprint>,
}

impl RolloutFile {
    pub(super) fn name_key(source: &str, path: &Path, kind: RolloutKind) -> String {
        let mut name = format!(
            "{:016x}",
            hash_bytes(rollout_name(path, kind).as_encoded_bytes())
        );
        if source == "claude" {
            name.insert_str(0, "claude:");
        }
        name
    }

    pub(super) fn open(
        store: &Store,
        file: &File,
        key: &str,
        path: &Path,
        kind: RolloutKind,
    ) -> Result<Self, ScanError> {
        let source = key.split_once(':').map_or(key, |(source, _)| source);
        Ok(Self {
            namespace: format!("file-{key}"),
            name: Self::name_key(source, path, kind),
            stored: store.rollout_identity(key)?,
            compressed: matches!(kind, RolloutKind::Compressed),
            physical_id: file_id(file).map(|id| format!("{source}:{id}")),
            known_handle: false,
            prior_scope: None,
            known_generation: false,
            probe: None,
        })
    }

    pub(super) fn cursor_matches_handle(&self) -> bool {
        self.stored.as_ref().is_none_or(|saved| {
            saved.prior_scope.as_deref() != Some(saved.namespace.as_str())
                && saved
                    .physical_id
                    .as_ref()
                    .is_none_or(|old| self.physical_id.as_ref() == Some(old))
        })
    }

    pub(super) fn has_known_generation(&self) -> bool {
        self.known_generation
    }

    pub(super) fn physical_id(&self) -> Option<&str> {
        self.physical_id.as_deref()
    }

    pub(super) fn known_handle(&self) -> bool {
        self.known_handle || (self.stored.is_some() && self.cursor_matches_handle())
    }

    pub(super) fn matches_saved_prefix(&self, fingerprint: Fingerprint) -> bool {
        self.stored
            .as_ref()
            .is_some_and(|identity| matches_identity(fingerprint, identity))
    }

    pub(super) fn has_prefix_at(&self, length: u64) -> bool {
        self.stored
            .as_ref()
            .is_some_and(|identity| identity.length == length)
    }

    pub(super) fn matching_plain_copy(
        &mut self,
        store: &Store,
        path: &Path,
        files: &RolloutCatalog<'_>,
        unchanged: bool,
        mut read: impl FnMut(Option<u64>) -> Result<Option<Fingerprint>, ScanError>,
    ) -> Result<Option<RolloutIdentity>, ScanError> {
        if unchanged && self.stored.is_none() {
            return Ok(None);
        }
        let plain = store.saved_plain_rollouts(&self.name)?;
        if plain.is_empty()
            || (unchanged
                && self.stored.as_ref().is_none_or(|saved| {
                    plain
                        .iter()
                        .any(|file| file.identity.namespace == saved.namespace)
                }))
        {
            return Ok(None);
        }
        let digest = match &self.stored {
            Some(saved) if unchanged => Fingerprint::from_identity(saved),
            _ => read(None)?.ok_or(ScanError::File)?,
        };
        self.probe = Some(digest);
        let sibling = path.with_extension("");
        let sibling_key = file_key(Source::Codex, &sibling);
        let mut matched: Option<RolloutIdentity> = None;
        let mut ambiguous = false;
        for file in plain {
            let identity = file.identity;
            let is_sibling = file.cursor_key == sibling_key;
            let same_prefix = if digest.length == identity.length {
                matches_identity(digest, &identity)
            } else if digest.length < identity.length {
                let candidate = files
                    .get(file.cursor_key.as_str())
                    .map(|entry| entry.path.as_path())
                    .or_else(|| is_sibling.then_some(sibling.as_path()));
                candidate
                    .and_then(|path| has_saved_prefix(path, RolloutKind::Plain, digest, &identity))
                    == Some(true)
            } else {
                read(Some(identity.length))?
                    .is_some_and(|prefix| matches_identity(prefix, &identity))
            };
            if same_prefix {
                if is_sibling {
                    return Ok(Some(identity));
                }
                if let Some(other) = &matched {
                    ambiguous |= other.namespace != identity.namespace;
                } else {
                    matched = Some(identity);
                }
            }
        }
        Ok(matched.filter(|_| !ambiguous))
    }

    pub(super) fn use_verified_copy(&mut self, peer: &RolloutIdentity) {
        if self.namespace == peer.namespace {
            return;
        }
        if self.known_generation {
            // Replaying a previously counted archive also repairs its old rows.
            self.prior_scope = Some(self.namespace.clone());
        } else if self.prior_scope.is_none() {
            self.prior_scope.clone_from(&peer.prior_scope);
        }
        self.namespace.clone_from(&peer.namespace);
    }

    pub(super) fn resolve(
        &mut self,
        store: &Store,
        entry: &RolloutPath,
        files: &RolloutCatalog<'_>,
        verified_cursor: bool,
        recheck_saved_copies: bool,
        mut probe: impl FnMut(Option<u64>) -> Result<Option<Fingerprint>, ScanError>,
    ) -> Result<(), ScanError> {
        if let Some(saved) = &self.stored {
            let split = saved.prior_scope.as_deref() == Some(saved.namespace.as_str());
            let prefix_matches = verified_cursor
                || probe(Some(saved.length))?
                    .is_some_and(|fingerprint| matches_identity(fingerprint, saved));
            if prefix_matches {
                self.prior_scope = saved.prior_scope.clone();
                if !split {
                    self.namespace.clone_from(&saved.namespace);
                    self.known_generation = true;
                    if !recheck_saved_copies || store.rollout_audit_pending(&self.namespace)? {
                        return Ok(());
                    }
                } else {
                    // The preceding version put two proven different files
                    // under this key. Replay their original records separately.
                    self.namespace
                        .push_str(&format!("-{:016x}-{:x}", saved.hash, saved.length));
                    return Ok(());
                }
            }
        }

        let peers =
            store.rollout_peers(&self.name, self.compressed, self.physical_id.as_deref())?;
        let file_peers = peers.partition_point(|peer| {
            self.physical_id.is_some() && self.physical_id == peer.identity.physical_id
        });
        self.known_handle = file_peers != 0;
        if !self.known_generation {
            for peer in peers[..file_peers].iter().map(|peer| &peer.identity) {
                if probe(Some(peer.length))?
                    .is_some_and(|fingerprint| matches_identity(fingerprint, peer))
                {
                    self.namespace.clone_from(&peer.namespace);
                    self.prior_scope.clone_from(&peer.prior_scope);
                    self.known_generation = true;
                    return Ok(());
                }
            }
        }
        let copies = &peers[file_peers..];
        if !copies.is_empty() {
            if self.compressed && self.probe.is_none() {
                self.probe = probe(None)?;
            }
            let mut matched: Option<(&RolloutIdentity, u64)> = None;
            let mut ambiguous = false;
            let mut last_probe = None;
            for saved in copies {
                let peer = &saved.identity;
                let fingerprint = if self.compressed {
                    self.probe
                } else {
                    match last_probe {
                        Some((length, fingerprint)) if length == peer.length => fingerprint,
                        _ => {
                            let fingerprint = probe(Some(peer.length))?;
                            last_probe = Some((peer.length, fingerprint));
                            fingerprint
                        }
                    }
                };
                let verified_length =
                    if fingerprint.is_some_and(|value| matches_identity(value, peer)) {
                        Some(peer.length)
                    } else if !self.compressed && fingerprint.is_none() {
                        if self.probe.is_none() {
                            self.probe = probe(None)?;
                        }
                        match self.probe {
                            Some(short)
                                if self.archive_matches_prefix(
                                    store, entry, files, saved, short,
                                )? == Some(true) =>
                            {
                                Some(short.length)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                if let Some(length) = verified_length {
                    if matched.is_none_or(|(_, previous)| length > previous) {
                        matched = Some((peer, length));
                        ambiguous = false;
                    } else if let Some((previous, previous_length)) = matched {
                        ambiguous |=
                            length == previous_length && previous.namespace != peer.namespace;
                    }
                }
            }
            if let Some((peer, _)) = matched.filter(|_| !ambiguous) {
                self.use_verified_copy(peer);
                return Ok(());
            }
        }
        if self.stored.is_some() && !self.known_generation {
            // A replaced path must not overwrite the retired generation's offsets.
            let fingerprint = match self.probe {
                Some(fingerprint) => fingerprint,
                None => probe(None)?.ok_or(ScanError::File)?,
            };
            self.namespace.push_str(&format!(
                "-{:016x}-{:x}",
                fingerprint.hash, fingerprint.length
            ));
            self.probe = Some(fingerprint);
        }
        Ok(())
    }

    fn archive_matches_prefix(
        &self,
        store: &Store,
        entry: &RolloutPath,
        files: &RolloutCatalog<'_>,
        saved: &SavedRollout,
        short: Fingerprint,
    ) -> rusqlite::Result<Option<bool>> {
        let archive = &saved.identity;
        if short.length >= archive.length {
            return Ok(Some(matches_identity(short, archive)));
        }
        if store.has_archive_prefix(&archive.namespace, short.length, short.hash)? {
            return Ok(Some(true));
        }
        // Old databases did not keep intermediate digests. Confirm the entire
        // saved archive before trusting a prefix cut out of the live file.
        let mut sibling = entry.path.as_os_str().to_owned();
        sibling.push(".zst");
        let sibling = PathBuf::from(sibling);
        let path = files
            .get(saved.cursor_key.as_str())
            .map(|entry| entry.path.as_path())
            .or_else(|| {
                (file_key(Source::Codex, &sibling) == saved.cursor_key).then_some(sibling.as_path())
            });
        if let Some(result) =
            path.and_then(|path| has_saved_prefix(path, RolloutKind::Compressed, short, archive))
        {
            return Ok(Some(result));
        }
        // The final digest is present only if we indexed every complete line.
        Ok(store
            .has_archive_prefix(&archive.namespace, archive.length, archive.hash)?
            .then_some(false))
    }

    pub(super) fn verify_plain_growth(
        &mut self,
        store: &Store,
        entry: &RolloutPath,
        files: &RolloutCatalog<'_>,
        complete_length: u64,
        verified_offset: u64,
        mut probe: impl FnMut(u64) -> io::Result<Fingerprint>,
    ) -> Result<PlainGrowth, ScanError> {
        let archives = store.saved_archives_in_scope(&self.namespace)?;
        if archives.is_empty() {
            return Ok(PlainGrowth::Compatible);
        }
        let mut unverified = false;
        for saved in archives {
            if saved.identity.length <= verified_offset {
                continue;
            }
            let size = complete_length.min(saved.identity.length);
            let prefix = probe(size)?;
            match self.archive_matches_prefix(store, entry, files, &saved, prefix)? {
                Some(true) => {}
                None => unverified = true,
                Some(false) => {
                    let complete = if complete_length == size {
                        prefix
                    } else {
                        probe(complete_length)?
                    };
                    // The existing projection remains valid for the archive.
                    // Start a new file scope instead of replaying the old usage.
                    self.namespace = format!(
                        "file-{}-{:016x}-{:x}",
                        entry.key, complete.hash, complete.length
                    );
                    self.prior_scope = None;
                    return Ok(PlainGrowth::Separate);
                }
            }
        }
        Ok(if unverified {
            PlainGrowth::Unverified
        } else {
            PlainGrowth::Compatible
        })
    }

    pub(super) fn replay_scope(&self, stem: String) -> String {
        self.prior_scope.clone().unwrap_or(stem)
    }

    pub(super) fn verified_prefix(&self, length: u64) -> Fingerprint {
        self.stored
            .as_ref()
            .filter(|saved| saved.length == length && saved.namespace == self.namespace)
            .map_or_else(Fingerprint::default, |saved| Fingerprint {
                length: saved.length,
                hash: saved.hash,
            })
    }

    pub(super) fn identity(&self, fingerprint: Fingerprint) -> RolloutIdentity {
        RolloutIdentity {
            namespace: self.namespace.clone(),
            length: fingerprint.length,
            hash: fingerprint.hash,
            physical_id: self.physical_id.clone(),
            prior_scope: self.prior_scope.clone(),
        }
    }

    pub(super) fn record_archive(
        &self,
        batch: &UsageBatch<'_>,
        reader: impl Read,
        length: u64,
    ) -> Result<Fingerprint, ScanError> {
        let mut reader = reader.take(length);
        let mut buffer = [0; 64 * 1024];
        let mut fingerprint = Fingerprint::default();
        let mut checkpoints = Vec::with_capacity(256);
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let mut start = 0;
            for newline in memchr::memchr_iter(b'\n', &buffer[..count]) {
                fingerprint.include(&buffer[start..=newline]);
                checkpoints.push((fingerprint.length, fingerprint.hash));
                if checkpoints.len() == 256 {
                    batch.record_archive_prefixes(&self.namespace, &checkpoints)?;
                    checkpoints.clear();
                }
                start = newline + 1;
            }
            fingerprint.include(&buffer[start..count]);
        }
        if fingerprint.length != length {
            return Err(ScanError::File);
        }
        batch.record_archive_prefixes(&self.namespace, &checkpoints)?;
        Ok(fingerprint)
    }
}

pub(super) enum PlainGrowth {
    Compatible,
    Separate,
    Unverified,
}

fn has_saved_prefix(
    path: &Path,
    kind: RolloutKind,
    shorter: Fingerprint,
    longer: &RolloutIdentity,
) -> Option<bool> {
    fn check(
        mut reader: impl Read,
        shorter: Fingerprint,
        longer: &RolloutIdentity,
    ) -> Option<bool> {
        let prefix = Fingerprint::default()
            .read((&mut reader).take(shorter.length))
            .ok()?;
        let whole = prefix
            .read(reader.take(longer.length - prefix.length))
            .ok()?;
        matches_identity(whole, longer).then_some(prefix == shorter)
    }
    let file = File::open(path).ok()?;
    if kind == RolloutKind::Plain {
        check(file, shorter, longer)
    } else {
        let decoder = archive_decoder(&file, file.metadata().ok()?.len()).ok()?;
        check(decoder, shorter, longer)
    }
}

fn matches_identity(fingerprint: Fingerprint, identity: &RolloutIdentity) -> bool {
    fingerprint.length == identity.length && fingerprint.hash == identity.hash
}

#[cfg(windows)]
pub(crate) fn file_id(file: &File) -> Option<String> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The open file owns the live handle, and the call initializes info on success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return None;
        }
        info.assume_init()
    };
    Some(format!(
        "{:08x}:{:08x}{:08x}:{:08x}{:08x}",
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
        info.ftCreationTime.dwHighDateTime,
        info.ftCreationTime.dwLowDateTime
    ))
}

#[cfg(unix)]
pub(crate) fn file_id(file: &File) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().ok()?;
    Some(format!("{:x}:{:x}", metadata.dev(), metadata.ino()))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_id(_: &File) -> Option<String> {
    None
}
