//! Follow only registered heads with unresolved usage and their dependencies.
//! Paths supplied by outside databases or metadata are never opened.
use super::{
    BufReader, File, READ_BUFFER, Read, RolloutKind, RolloutPath, ScanError, Store,
    archive_decoder, archive_stamp, change, codex_inference::stamp, guard, read_line,
    titles::codex_home,
};
use crate::adapters::{
    Parser,
    codex::{
        inference::Registry,
        lineage::{CachedSegment, Header, Index, Segment, Witnesses, ids, uuid},
        open_state,
    },
};
use crate::domain::{Cursor, Source};
use crate::ingestion::lineage::Recovery;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct LineageCache {
    headers: HashMap<String, (String, Header)>,
    pub(super) segments: HashMap<String, CachedSegment>,
    pub(crate) receipt: Option<String>,
    // Valid only in this worker, following a successfully published pass.
    ready: Option<Ready>,
    // Only the evidence actually consulted by resolve and the review pass.
    resolved: Option<String>,
    #[cfg(test)]
    pub(crate) hits: usize,
    #[cfg(test)]
    pub(crate) resolved_hits: usize,
}

impl LineageCache {
    pub(super) fn invalidate(&mut self) {
        self.receipt = None;
        self.ready = None;
        self.resolved = None;
    }
}

// Hash the inputs used by the two directory passes, not the database files.
// The read transactions also cover the slow path, including uncheckpointed
// WAL frames. The key is never persisted and never substitutes for a full check.
fn input_proof(
    files: &[RolloutPath],
    state: &rusqlite::Connection,
    history: &rusqlite::Connection,
    turns: bool,
) -> Option<String> {
    use siphasher::sip128::{Hasher128, SipHasher24};
    use std::hash::Hash;
    if files.is_empty() {
        return None;
    }
    let mut hash = SipHasher24::new();
    for file in files {
        let (stamp, digest) = file.verified.get()?;
        (&file.path, &file.key, stamp, digest.length, digest.hash).hash(&mut hash);
    }
    Index::hash_inputs(state, history, turns, &mut hash).ok()?;
    Some(format!("{:032x}", hash.finish128().as_u128()))
}

struct Ready {
    proof: String,
    turns: bool,
    database: (i64, i64),
    data_version: i64,
    cursor_epoch: u64,
}

pub(super) fn maintain(
    store: &mut Store,
    configured: &str,
    files: &mut [RolloutPath],
    usage_version: i64,
    cache: &mut LineageCache,
    progress: &mut impl FnMut(),
) -> rusqlite::Result<()> {
    // Positions and verified bytes belong to one writer snapshot. A second
    // connection can commit after the usage barrier, even during inference.
    // Allow a retry at each write boundary (inference and recovery), but
    // bound contention. Never repeat the already committed usage batches.
    for attempt in 0..3 {
        let epoch = store.data_version()?;
        if epoch != usage_version || attempt != 0 {
            for file in files.iter_mut() {
                file.forget_position();
            }
            cache.invalidate();
        }
        let mut proof = None;
        let Some((registry, evidence)) = indexes(store, configured, files, cache, &mut proof)?
        else {
            #[cfg(test)]
            {
                cache.hits += 1;
            }
            return Ok(());
        };
        cache.ready = None;
        let turns = matches!(&evidence, Evidence::Ready(index, _) if index.consulted_turns);
        let complete = super::codex_inference::sync(store, registry, files, epoch, &mut *progress)?;
        if store.data_version()? != epoch
            || !sync(store, evidence, files, cache, epoch, &mut *progress)?
            || store.data_version()? != epoch
        {
            cache.invalidate();
            store.release_gaps()?;
            continue;
        }
        if !complete && (attempt != 0 || epoch != usage_version) {
            // A missing position may have removed even the last head.
            // That empty result cannot certify the former catalog.
            cache.invalidate();
        } else if complete
            && let Some((when, _)) = cache.receipt.as_deref().and_then(|v| v.split_once('@'))
            && let Some(key) = proof
        {
            cache.ready = Some(Ready {
                proof: format!("{when}@{key}"),
                turns,
                database: store.recovery_version()?,
                data_version: epoch,
                cursor_epoch: store.cursor_epoch(),
            });
        }
        return Ok(());
    }
    Err(crate::store::stale_snapshot())
}

// Reuse the already published overlay only after reading both upstream
// indexes and checking every file again. Missing headers, weak file stamps,
// an incomplete scan or a different local database force reconstruction.
fn recovery_key(
    index: &Index,
    files: &[RolloutPath],
    headers: &HashMap<String, Header>,
    cache: &LineageCache,
) -> Option<String> {
    use siphasher::sip128::{Hasher128, SipHasher24};
    use std::hash::Hash;
    let mut inputs = Vec::new();
    for file in files {
        if let Some((sid, rid)) = ids(&file.path) {
            let proof = if headers.contains_key(rid) {
                Some(cache.headers.get(&file.key)?.0.split_once('@')?.1)
            } else {
                None
            };
            inputs.push((sid, rid, &file.key, proof));
        }
    }
    inputs.sort_unstable();
    let mut hash = SipHasher24::new();
    inputs.hash(&mut hash);
    index.hash_evidence(&mut hash);
    Some(format!("v1:{:032x}", hash.finish128().as_u128()))
}

enum Evidence {
    Missing,
    Suspended,
    Ready(Box<Index>, HashMap<String, Header>),
}

// One short state snapshot supplies both passes. Never follow a registry
// path. A candidate must also have a committed and verifiable local header.
fn indexes(
    store: &Store,
    configured: &str,
    files: &[RolloutPath],
    cache: &mut LineageCache,
    proof: &mut Option<String>,
) -> rusqlite::Result<Option<(Option<Registry>, Evidence)>> {
    let Some(home) = codex_home(configured) else {
        return Ok(Some((None, Evidence::Missing)));
    };
    let unavailable = |e: rusqlite::Error| {
        let missing = ["state_5.sqlite", "thread_history_1.sqlite"]
            .iter()
            .any(|name| matches!(home.join(name).try_exists(), Ok(false)));
        if missing || matches!(e, rusqlite::Error::InvalidQuery) {
            Evidence::Missing
        } else {
            Evidence::Suspended
        }
    };
    let state = match open_state(&home.join("state_5.sqlite")).and_then(|db| {
        db.execute_batch("BEGIN")?;
        Ok(db)
    }) {
        Ok(db) => db,
        Err(e) => return Ok(Some((None, unavailable(e)))),
    };
    let history = open_state(&home.join("thread_history_1.sqlite")).and_then(|db| {
        db.execute_batch("BEGIN")?;
        Ok(db)
    });
    let mut checked = None;
    if let Ok(history) = &history
        && let Some(prior) = &cache.ready
    {
        checked = Some(prior.turns);
        *proof = input_proof(files, &state, history, prior.turns);
        if cache.receipt.is_some()
            && let Some(current) = proof.as_deref()
            && change::reusable(&prior.proof, current)
            && prior.database == store.recovery_version()?
            && prior.data_version == store.data_version()?
            && prior.cursor_epoch == store.cursor_epoch()
        {
            return Ok(None);
        }
    }
    let registry = Registry::read(&state, files.iter().map(|f| f.path.as_path())).ok();
    let history = match history {
        Ok(db) => db,
        Err(e) => return Ok(Some((registry, unavailable(e)))),
    };
    let old_headers = std::mem::take(&mut cache.headers);
    let mut headers = HashMap::new();
    let mut logical = HashSet::new();
    let mut physical = HashSet::new();
    let mut possible = false;
    let mut complete = true;
    let mut budget = 3 * 1024 * 1024usize;
    for file in files {
        if let Some((sid, rid)) = ids(&file.path) {
            logical.insert(sid);
            physical.insert(rid);
            if let Some(cursor) = file.link_cursor(store)?
                && let Ok((parsed, receipt)) = header(file, cursor, sid, old_headers.get(&file.key))
            {
                let Some(h) = parsed else { continue };
                if let Some(receipt) = receipt
                    && let Some(left) =
                        budget.checked_sub(h.cache_bytes() + file.key.len() + receipt.len() + 64)
                {
                    budget = left;
                    cache.headers.insert(file.key.clone(), (receipt, h.clone()));
                }
                if !possible && (h.inherited() || h.parent().is_some()) {
                    possible = store.codex_scope_exists(sid)?;
                    if !possible && let Some(parent) = h.parent().filter(|p| uuid(p)) {
                        possible = store.codex_scope_exists(parent)?;
                    }
                }
                headers.insert(rid.to_owned(), h);
            } else {
                complete = false;
            }
        }
    }
    // Without even one matching event, no supplemental inference can be
    // published. Still open both indexes to distinguish loss from lockout.
    if !possible {
        headers.clear();
    }
    let evidence = match Index::read(&history, &state, &logical, &headers, &physical) {
        Ok(index) => {
            if !complete {
                *proof = None;
            } else if checked != Some(index.consulted_turns) {
                *proof = input_proof(files, &state, &history, index.consulted_turns);
            }
            Evidence::Ready(Box::new(index), headers)
        }
        Err(e) => unavailable(e),
    };
    Ok(Some((registry, evidence)))
}

fn sync(
    store: &mut Store,
    evidence: Evidence,
    files: &[RolloutPath],
    cache: &mut LineageCache,
    epoch: i64,
    mut progress: impl FnMut(),
) -> rusqlite::Result<bool> {
    let prior = cache.receipt.take();
    let resolved = cache.resolved.take();
    let mut out = Recovery::default();
    let (index, headers) = match evidence {
        Evidence::Missing => return store.replace_recovery(out, epoch),
        Evidence::Suspended => return store.suspend_recovery().map(|_| true),
        Evidence::Ready(i, h) => (i, h),
    };
    let key = recovery_key(&index, files, &headers, cache);
    let versioned = |input: &str, (db, version): (i64, i64)| format!("{input}:{db}:{version}");
    let version = store.recovery_version()?;
    let restored = matches!((&prior, &key),
        (Some(old), Some(k)) if change::reusable(old, &versioned(k, version)));
    // A persisted receipt only covers this report generation. On restart
    // there is no evidence of what was used to compute the old overlay.
    if restored && resolved.is_none() {
        cache.receipt = prior;
        return Ok(true);
    }
    let mut catalog = HashMap::new();
    let mut logical = HashSet::new();
    for file in files {
        if let Some((sid, rid)) = ids(&file.path) {
            logical.insert(sid);
            catalog
                .entry(rid)
                .and_modify(|e| *e = None)
                .or_insert(Some((sid, file)));
        }
    }
    let mut candidates = HashSet::new();
    let mut selected = Vec::new();
    for (&rid, &entry) in &catalog {
        let (Some((sid, file)), Some(header)) = (entry, headers.get(rid)) else {
            continue;
        };
        if !index.current(sid, &file.path) {
            continue;
        }
        let witness = index.possible_witness(sid)
            && header
                .parent()
                .is_some_and(|p| uuid(p) && index.missing(p) && !logical.contains(p));
        if !witness && (!header.inherited() || index.projection(rid).is_none()) {
            continue;
        }
        candidates.insert(sid);
        if let Some(parent) = header.parent().filter(|p| uuid(p)) {
            candidates.insert(parent);
        }
        selected.push((rid, sid, header, witness));
    }
    // Dependencies may contain a different parent than the latest head.
    if selected.iter().any(|(_, _, h, _)| h.inherited()) {
        for h in headers.values() {
            if let Some(p) = h.parent().filter(|p| uuid(p)) {
                candidates.insert(p);
            }
        }
    }
    let gaps = store.codex_gaps(&candidates)?;
    let mut witnesses = Witnesses::default();
    let mut heads = Vec::new();
    for (rid, sid, header, witness) in selected {
        if witness {
            witnesses.observe(header, &index, &gaps);
        }
        if header.inherited() && index.relevant(sid, &gaps) {
            heads.push(rid.to_owned());
        }
    }
    // A plain append can advance the report generation without changing
    // any historical gap. Follow only the selected heads and ancestors.
    // Every referenced physical file must be unambiguous and verified.
    let mut dependency_files = Vec::new();
    let dependencies = (|| {
        use siphasher::sip128::{Hasher128, SipHasher24};
        use std::hash::Hash;
        let mut hash = SipHasher24::new();
        version.0.hash(&mut hash);
        witnesses.hash(&mut hash);
        let mut pending: Vec<_> = heads.iter().map(String::as_str).collect();
        pending.sort_unstable();
        pending.hash(&mut hash);
        let mut seen = HashSet::new();
        while let Some(rid) = pending.pop() {
            if !seen.insert(rid) {
                continue;
            }
            let (_, file) = catalog.get(rid).copied().flatten()?;
            let h = headers.get(rid)?;
            let (_, content) = cache.headers.get(&file.key)?.0.split_once('@')?;
            dependency_files.push(file);
            (rid, &file.key, content).hash(&mut hash);
            index.hash_dependency(rid, h, &mut hash);
            if let Some(base) = h.base() {
                pending.push(base);
            }
        }
        store.gap_proof(&gaps).ok()?.hash(&mut hash);
        Some(hash.finish128().as_u128())
    })();
    let current = |store: &Store| -> Option<String> {
        Some(format!(
            "{:032x}:{:032x}",
            dependencies?,
            store.overlay_proof().ok()?
        ))
    };
    // Only a completed resolution may create this proof. A raw observation
    // can change without changing the merged event or report generation.
    let reusable =
        resolved.filter(|old| current(store).is_some_and(|now| change::reusable(old, &now)));
    if restored {
        cache.receipt = prior;
        cache.resolved = reusable;
        store.release_gaps()?;
        return Ok(true);
    }
    // The usage pass can precede this decision by several seconds. Reopen
    // only the selected heads and their bases, just like segment restoration.
    // A strong stamp binds the file identity to the digest in the proof.
    let files_current = reusable.is_none()
        || dependency_files.iter().all(|file| {
            File::open(&file.path)
                .ok()
                .and_then(|f| change::stamp(&f))
                .is_some_and(|mark| file.proof(&mark).is_some())
        });
    if files_current
        && let Some(old) = &reusable
        && let Some((when, _)) = old.split_once('@')
    {
        if !store.reuse_recovery(epoch)? {
            return Ok(false);
        }
        #[cfg(test)]
        {
            cache.resolved_hits += 1;
        }
        cache.receipt = key.map(|k| format!("{when}@{}", versioned(&k, version)));
        cache.resolved = reusable;
        return Ok(true);
    }
    let mut pending = heads.clone();
    let mut segments = HashMap::new();
    let mut previous = std::mem::take(&mut cache.segments);
    let mut seen = HashSet::new();
    let mut budget = 4 * 1024 * 1024usize;
    while let Some(rid) = pending.pop() {
        if !seen.insert(rid.clone()) {
            continue;
        }
        let Some(&Some((_, file))) = catalog.get(rid.as_str()) else {
            continue;
        };
        let Some(cursor) = file.link_cursor(store)? else {
            continue;
        };
        let saved = previous.remove(&rid).and_then(|part| {
            let mark = change::stamp(&File::open(&file.path).ok()?)?;
            let signature = Segment::signature(&index, &file.proof(&mark)?, cursor, &rid)?;
            if !change::reusable(&part.stamp, &signature) {
                return None;
            }
            let restored = part.restore(headers.get(&rid)?)?;
            Some((restored, Some(part)))
        });
        if let Some((part, packed)) = saved.or_else(|| {
            let mut part = scan(file, cursor, &index, &mut progress).ok()?;
            let packed = part.pack();
            Some((part, packed))
        }) {
            if let Some(packed) = packed
                && let Some(left) = budget.checked_sub(packed.size() + rid.len() + 32)
            {
                budget = left;
                cache.segments.insert(rid.clone(), packed);
            }
            if let Some(base) = part.base() {
                pending.push(base.to_owned())
            }
            segments.insert(rid, part);
        }
        progress();
    }
    if !heads.is_empty() {
        index.resolve(&heads, &segments, &gaps, &mut out, store.gap_matcher()?)?;
    }
    witnesses.finish(&mut out);
    if !store.replace_recovery(out, epoch)? {
        return Ok(false);
    }
    if files_current && seen.len() == segments.len() {
        cache.resolved = current(store).map(|s| change::verified(&s));
        if let Some(key) = key {
            cache.receipt = Some(change::verified(&versioned(
                &key,
                store.recovery_version()?,
            )));
        }
    }
    Ok(true)
}

fn header(
    entry: &RolloutPath,
    cursor: &Cursor,
    id: &str,
    previous: Option<&(String, Header)>,
) -> Result<(Option<Header>, Option<String>), ScanError> {
    let proof = |before: &str| {
        crate::domain::fingerprint(
            Source::Codex,
            "header",
            &format!("{id}:{}:{}:{before}", cursor.offset, cursor.guard),
        )
    };
    if let Some((receipt, cached)) = previous
        && let Some((mark, _)) = entry.verified.get()
        && let Some(content) = entry.proof(mark)
        && change::reusable(receipt, &proof(&content))
    {
        return Ok((Some(cached.clone()), Some(receipt.clone())));
    }
    let file = File::open(&entry.path)?;
    let before = stamp(&file)?;
    let mut bytes = Vec::new();
    let len = file.metadata()?.len();
    let first = match entry.kind {
        RolloutKind::Plain => {
            let mut reader = BufReader::with_capacity(READ_BUFFER, &file);
            let first = read_line(&mut reader, &mut bytes, cursor.offset)?;
            if guard(&mut reader, cursor.offset, file.metadata()?.created().ok())? != cursor.guard {
                return Err(ScanError::File);
            }
            first
        }
        RolloutKind::Compressed => {
            if format!("zstd:complete:{}", archive_stamp(&file)?) != cursor.guard {
                return Err(ScanError::File);
            }
            let mut reader = BufReader::with_capacity(READ_BUFFER, archive_decoder(&file, len)?);
            read_line(&mut reader, &mut bytes, cursor.offset)?
        }
    };
    if !matches!(first, Some((_, false))) || stamp(&file)? != before {
        return Err(ScanError::File);
    }
    let header = Header::parse(&bytes, id);
    let receipt = entry
        .proof(&before)
        .filter(|_| change::stamp(&file).as_ref() == Some(&before))
        .map(|content| change::verified(&proof(&content)));
    Ok((header, receipt))
}

fn scan(
    entry: &RolloutPath,
    cursor: &Cursor,
    index: &Index,
    progress: &mut impl FnMut(),
) -> Result<Segment, ScanError> {
    let (sid, rid) = ids(&entry.path).ok_or(ScanError::File)?;
    let projection = index.projection(rid).ok_or(ScanError::File)?;
    let file = File::open(&entry.path)?;
    let before = stamp(&file)?;
    let meta = file.metadata()?;
    let mut parser = Parser::new(Source::Codex, &entry.key, None);
    let mut reader = BufReader::with_capacity(
        READ_BUFFER,
        match entry.kind {
            RolloutKind::Plain => Box::new(&file) as Box<dyn Read>,
            RolloutKind::Compressed => Box::new(archive_decoder(&file, meta.len())?),
        },
    );
    let mut bytes = Vec::new();
    let mut offset = 0;
    let mut last = 0;
    let mut part = None;
    while let Some((len, oversized)) = read_line(&mut reader, &mut bytes, cursor.offset - offset)? {
        let from = offset;
        offset += len;
        if from == 0 {
            let header = Header::parse(&bytes, sid).ok_or(ScanError::File)?;
            part = Some(Segment::new(header));
        }
        let part = part.as_mut().ok_or(ScanError::File)?;
        if oversized {
            part.oversized()
        } else {
            part.observe(&mut parser, &bytes, from, offset, index, rid)?
        }
        if offset - last >= super::BATCH_BYTES {
            progress();
            last = offset
        }
    }
    let mut part = part.ok_or(ScanError::File)?;
    if offset != cursor.offset || !part.complete(projection, offset) {
        return Err(ScanError::File);
    }
    let verified = match entry.kind {
        RolloutKind::Plain => guard(&mut &file, offset, meta.created().ok())? == cursor.guard,
        RolloutKind::Compressed => {
            read_line(&mut reader, &mut bytes, u64::MAX)?.is_none()
                && format!("zstd:complete:{}", archive_stamp(&file)?) == cursor.guard
        }
    };
    if !verified || stamp(&file)? != before {
        return Err(ScanError::File);
    }
    if let Some(content) = entry.proof(&before)
        && change::stamp(&file).as_ref() == Some(&before)
    {
        part.stamp = Segment::signature(index, &content, cursor, rid).map(|s| change::verified(&s));
    }
    Ok(part)
}
