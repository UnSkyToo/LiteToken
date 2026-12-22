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
        lineage::{Header, Index, Segment, Witnesses, ids, uuid},
        open_state,
    },
};
use crate::domain::{Cursor, Source};
use crate::ingestion::lineage::Recovery;
use std::collections::{HashMap, HashSet};

pub(crate) type LineageCache = HashMap<String, Segment>;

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
) -> rusqlite::Result<(Option<Registry>, Evidence)> {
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
    for file in files {
        if let Some((sid, rid)) = ids(&file.path) {
            logical.insert(sid);
            physical.insert(rid);
            if let Some(cursor) = store.cursor(&file.key)?
                && let Ok(h) = header(file, &cursor, sid)
            {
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
    let mut previous = std::mem::take(cache);
    let mut out = Recovery::default();
    let (index, headers) = match evidence {
        Evidence::Missing => return store.replace_recovery(out),
        Evidence::Suspended => return store.suspend_recovery(),
        Evidence::Ready(i, h) => (i, h),
    };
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
    while let Some(rid) = pending.pop() {
        if !seen.insert(rid.clone()) {
            continue;
        }
        let Some(&Some((_, file))) = catalog.get(rid.as_str()) else {
            continue;
        };
        let Some(cursor) = store.cursor(&file.key)? else {
            continue;
        };
        let saved = previous.remove(&rid).filter(|part| {
            let Some(saved) = &part.stamp else {
                return false;
            };
            let Some(mark) = File::open(&file.path).ok().as_ref().and_then(change::stamp) else {
                return false;
            };
            part.signature(&index, &mark, &cursor, &rid)
                .is_some_and(|s| change::reusable(saved, &s))
        });
        if let Some(part) = saved.or_else(|| scan(file, &cursor, &index, &mut progress).ok()) {
            if let Some(base) = part.base() {
                pending.push(base.to_owned())
            }
            segments.insert(rid, part);
        }
        progress();
    }
    index.resolve(&heads, &segments, &gaps, &mut out, |hint| {
        store.matches_gap(hint)
    })?;
    witnesses.finish(&mut out);
    store.replace_recovery(out)?;
    // Bound the worker's idle cache. Dropping any part only costs a reread.
    let mut budget = 4 * 1024 * 1024usize;
    for (key, mut part) in segments {
        if part.stamp.is_some()
            && let Some(remaining) = budget.checked_sub(part.cache_bytes())
        {
            budget = remaining;
            cache.insert(key, part);
        }
    }
    Ok(())
}

fn header(entry: &RolloutPath, cursor: &Cursor, id: &str) -> Result<Header, ScanError> {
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
    Header::parse(&bytes, id).ok_or(ScanError::File)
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
    if change::stamp(&file).as_ref() == Some(&before) {
        part.stamp = part
            .signature(index, &before, cursor, rid)
            .map(|s| change::verified(&s));
    }
    Ok(part)
}
