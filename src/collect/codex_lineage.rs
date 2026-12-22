//! Follow only registered heads with unresolved usage and their dependencies.
//! Paths supplied by outside databases or metadata are never opened.
use super::{
    BufReader, File, READ_BUFFER, Read, RolloutKind, RolloutPath, ScanError, Store,
    archive_decoder, archive_stamp, change, codex_inference::stamp, guard, read_line,
    titles::codex_home,
};
use crate::adapters::{
    Parser,
    codex::lineage::{Gaps, Header, Index, Recovery, Segment, Witnesses, ids},
};
use crate::domain::{Cursor, Source};
use std::collections::{HashMap, HashSet};

pub(crate) type LineageCache = HashMap<String, Segment>;

pub(super) fn sync(
    store: &mut Store,
    configured: &str,
    files: &[RolloutPath],
    cache: &mut LineageCache,
    mut progress: impl FnMut(),
) -> rusqlite::Result<()> {
    let mut previous = std::mem::take(cache);
    let mut out = Recovery::default();
    let Some(home) = codex_home(configured) else {
        return store.replace_recovery(out);
    };
    let index = match Index::read(&home) {
        Ok(index) => index,
        Err(error) => {
            let missing = ["state_5.sqlite", "thread_history_1.sqlite"]
                .iter()
                .any(|name| matches!(home.join(name).try_exists(), Ok(false)));
            if missing || matches!(error, rusqlite::Error::InvalidQuery) {
                return store.replace_recovery(out);
            }
            return store.suspend_recovery();
        }
    };
    let gaps = store.codex_gaps()?;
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
    let missing: HashSet<_> = gaps
        .events
        .keys()
        .map(String::as_str)
        .filter(|s| index.missing(s) && !logical.contains(s))
        .collect();
    let mut witnesses = Witnesses::default();
    let mut heads = Vec::new();
    let mut pending = Vec::new();
    let mut segments = HashMap::new();
    for (&rid, &entry) in &catalog {
        let Some((sid, file)) = entry else { continue };
        if !index.current(sid, &file.path) {
            continue;
        }
        let candidate = index.relevant(sid, &gaps);
        // A later child with a different path can veto an old suggestion
        // even when its creation falls outside the original date range.
        let witness = !missing.is_empty() && index.possible_witness(sid);
        if !candidate && !witness {
            continue;
        }
        progress();
        let Some(cursor) = store.cursor(&file.key)? else {
            continue;
        };
        let Ok(header) = header(file, &cursor, sid) else {
            continue;
        };
        if witness && header.parent().is_some_and(|p| missing.contains(p)) {
            witnesses.observe(&header, &index, &gaps);
        }
        if candidate && header.inherited() {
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
            part.signature(&index, &gaps, &mark, &cursor, &rid)
                .is_some_and(|s| change::reusable(saved, &s))
        });
        if let Some(part) = saved.or_else(|| scan(file, &cursor, &index, &gaps, &mut progress).ok())
        {
            if let Some(base) = part.base() {
                pending.push(base.to_owned())
            }
            segments.insert(rid, part);
        }
        progress();
    }
    index.resolve(&heads, &segments, &gaps, &mut out);
    witnesses.finish(&gaps, &mut out);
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
    gaps: &Gaps,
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
            part.observe(&mut parser, &bytes, from, offset, projection, gaps)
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
            .signature(index, gaps, &before, cursor, rid)
            .map(|s| change::verified(&s));
    }
    Ok(part)
}
