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

pub(super) enum Evidence {
    Missing,
    Suspended,
    Ready(Box<Index>, HashMap<String, Header>),
}

// One short state snapshot supplies both passes. Never follow a registry
// path. A candidate must also have a committed and verifiable local header.
pub(super) fn indexes(
    store: &Store,
    configured: &str,
    files: &[RolloutPath],
    cache: &mut LineageCache,
) -> rusqlite::Result<(Option<Registry>, Evidence)> {
    let old_headers = std::mem::take(&mut cache.headers);
    let Some(home) = codex_home(configured) else {
        return Ok((None, Evidence::Missing));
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
        Err(e) => return Ok((None, unavailable(e))),
    };
    let registry = Registry::read(&state, files.iter().map(|f| f.path.as_path())).ok();
    if matches!(home.join("thread_history_1.sqlite").try_exists(), Ok(false)) {
        return Ok((registry, Evidence::Missing));
    }
    let mut headers = HashMap::new();
    let mut logical = HashSet::new();
    let mut physical = HashSet::new();
    let mut possible = false;
    let mut budget = 3 * 1024 * 1024usize;
    for file in files {
        if let Some((sid, rid)) = ids(&file.path) {
            logical.insert(sid);
            physical.insert(rid);
            if let Some(cursor) = store.read_cursor(&file.key)?
                && let Ok((h, receipt)) = header(file, &cursor, sid, old_headers.get(&file.key))
            {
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
            }
        }
    }
    // Without even one matching event, no supplemental inference can be
    // published. Still open both indexes to distinguish loss from lockout.
    if !possible {
        headers.clear();
    }
    let evidence = match Index::read(&home, &state, &logical, &headers, &physical) {
        Ok(index) => Evidence::Ready(Box::new(index), headers),
        Err(e) => unavailable(e),
    };
    Ok((registry, evidence))
}

pub(super) fn sync(
    store: &mut Store,
    evidence: Evidence,
    files: &[RolloutPath],
    cache: &mut LineageCache,
    mut progress: impl FnMut(),
) -> rusqlite::Result<()> {
    let prior = cache.receipt.take();
    let mut out = Recovery::default();
    let (index, headers) = match evidence {
        Evidence::Missing => return store.replace_recovery(out),
        Evidence::Suspended => return store.suspend_recovery(),
        Evidence::Ready(i, h) => (i, h),
    };
    let key = recovery_key(&index, files, &headers, cache);
    let versioned = |input: &str, (db, version): (i64, i64)| format!("{input}:{db}:{version}");
    if let (Some(old), Some(key)) = (&prior, &key)
        && change::reusable(old, &versioned(key, store.recovery_version()?))
    {
        cache.receipt = prior;
        return Ok(());
    }
    let mut previous = std::mem::take(&mut cache.segments);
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
    let mut pending = Vec::new();
    let mut segments = HashMap::new();
    for (rid, sid, header, witness) in selected {
        if witness {
            witnesses.observe(header, &index, &gaps);
        }
        if header.inherited() && index.relevant(sid, &gaps) {
            heads.push(rid.to_owned());
            pending.push(rid.to_owned());
        }
    }
    let mut seen = HashSet::new();
    let mut budget = 4 * 1024 * 1024usize;
    while let Some(rid) = pending.pop() {
        if !seen.insert(rid.clone()) {
            continue;
        }
        let Some(&Some((_, file))) = catalog.get(rid.as_str()) else {
            continue;
        };
        let Some(cursor) = store.read_cursor(&file.key)? else {
            continue;
        };
        let saved = previous.remove(&rid).and_then(|part| {
            let mark = change::stamp(&File::open(&file.path).ok()?)?;
            let signature = Segment::signature(&index, &file.proof(&mark)?, &cursor, &rid)?;
            if !change::reusable(&part.stamp, &signature) {
                return None;
            }
            let restored = part.restore(headers.get(&rid)?)?;
            Some((restored, Some(part)))
        });
        if let Some((part, packed)) = saved.or_else(|| {
            let mut part = scan(file, &cursor, &index, &mut progress).ok()?;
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
    store.replace_recovery(out)?;
    if seen.len() == segments.len()
        && let Some(key) = key
    {
        cache.receipt = Some(change::verified(&versioned(
            &key,
            store.recovery_version()?,
        )));
    }
    Ok(())
}

fn header(
    entry: &RolloutPath,
    cursor: &Cursor,
    id: &str,
    previous: Option<&(String, Header)>,
) -> Result<(Header, Option<String>), ScanError> {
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
        return Ok((cached.clone(), Some(receipt.clone())));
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
    let header = Header::parse(&bytes, id).ok_or(ScanError::File)?;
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
