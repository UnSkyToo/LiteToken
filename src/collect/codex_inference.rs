//! Optional evidence pass. It can only annotate events already committed by
//! the normal importer. Never advance or rewind the usage cursor here.
use super::staging::Spool;
use super::{
    BufReader, File, READ_BUFFER, Read, RolloutKind, RolloutPath, ScanError, SourceStats,
    archive_decoder, archive_stamp, change, guard, read_line, time_stamp,
};
use crate::adapters::{
    Parser,
    codex::inference::{Owner, Registry, Tracker},
};
use crate::domain::{Cursor, Source, fingerprint};
use crate::ingestion::lineage::Proof;
use crate::store::Store;

pub(super) fn sync(
    store: &mut Store,
    registry: Option<Registry>,
    files: &[RolloutPath],
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    let mut cached = store.codex_inference_files()?;
    if registry.is_none() && cached.is_empty() {
        return Ok(());
    }
    for entry in files {
        let Some(registry) = &registry else {
            break;
        };
        let owner = registry.owner(&entry.path);
        let Some(cursor) = store.cursor(&entry.key)? else {
            continue;
        };
        match refresh(
            store,
            entry,
            owner,
            &cursor,
            cached.get(&entry.key).map(String::as_str),
            || progress(stats),
        ) {
            Ok(()) => {
                cached.remove(&entry.key);
            }
            Err(ScanError::Database(e)) => return Err(e),
            Err(ScanError::File) => {
                // A rotated, unreadable or invalid prefix cannot continue
                // supplying hints from a previous copy at the same path.
            }
        }
        progress(stats);
    }
    if !cached.is_empty() {
        let batch = store.begin_batch()?;
        let mut changed = false;
        for key in cached.keys() {
            changed |= batch.clear_inference_file(key)?;
        }
        batch.commit_inference(None, changed)?;
    }
    Ok(())
}

pub(super) fn stamp(file: &File) -> std::io::Result<String> {
    let m = file.metadata()?;
    Ok(change::stamp(file).unwrap_or_else(|| {
        format!(
            "{}:{}:{}",
            m.len(),
            time_stamp(m.modified().ok()),
            time_stamp(m.created().ok())
        )
    }))
}

fn refresh(
    store: &mut Store,
    entry: &RolloutPath,
    owner: Option<&Owner>,
    cursor: &Cursor,
    previous: Option<&str>,
    progress: impl FnMut(),
) -> Result<(), ScanError> {
    let signature = |before: &str| {
        fingerprint(
            Source::Codex,
            "inference",
            &format!(
                "{}:{}:{}:{before}",
                owner.map(Owner::signature).unwrap_or_default(),
                cursor.offset,
                cursor.guard
            ),
        )
    };
    if let (Some(previous), Some(checked)) = (previous, entry.verified.get())
        && previous == signature(checked)
    {
        return Ok(());
    }
    let file = File::open(&entry.path)?;
    let before = stamp(&file)?;
    let signature = signature(&before);
    if previous == Some(&signature) {
        return Ok(());
    }
    let meta = file.metadata()?;
    let mut staged = Spool::default();
    let verified = match entry.kind {
        RolloutKind::Plain => {
            let mut reader = BufReader::with_capacity(READ_BUFFER, &file);
            let verified = scan(&mut staged, entry, owner, cursor, &mut reader, progress)?;
            if guard(&mut reader, cursor.offset, meta.created().ok())? != cursor.guard {
                return Err(ScanError::File);
            }
            verified
        }
        RolloutKind::Compressed => {
            let decoder = archive_decoder(&file, meta.len())?;
            let mut reader = BufReader::with_capacity(READ_BUFFER, decoder);
            let verified = scan(&mut staged, entry, owner, cursor, &mut reader, progress)?;
            if read_line(&mut reader, &mut Vec::new(), u64::MAX)?.is_some()
                || format!("zstd:complete:{}", archive_stamp(&file)?) != cursor.guard
            {
                return Err(ScanError::File);
            }
            verified
        }
    };
    if stamp(&file)? != before {
        return Err(ScanError::File);
    }
    let batch = store.begin_batch()?;
    let mut added = false;
    staged.replay(|proof: Proof| {
        added |= batch.codex_proof(proof)?;
        Ok(())
    })?;
    if !verified {
        batch.reject_staged_agents()?;
    }
    batch.commit_inference(Some((&entry.key, &signature)), added)?;
    Ok(())
}

fn scan(
    staged: &mut Spool,
    entry: &RolloutPath,
    owner: Option<&Owner>,
    cursor: &Cursor,
    reader: &mut BufReader<impl Read>,
    mut progress: impl FnMut(),
) -> Result<bool, ScanError> {
    let mut parser = Parser::new(Source::Codex, &entry.key, None);
    let mut tracker = Tracker::default();
    let mut line = Vec::new();
    let mut offset = 0;
    let mut last = 0;
    while let Some((len, oversized)) = read_line(reader, &mut line, cursor.offset - offset)? {
        let at = offset;
        offset += len;
        if offset - last >= super::BATCH_BYTES {
            progress();
            last = offset;
        }
        if oversized {
            tracker.interrupt();
            continue;
        }
        let Ok(item) = parser.parse_ingest_line(at, &line) else {
            tracker.interrupt();
            continue;
        };
        let bytes = if at == 0 {
            line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
        } else {
            &line
        };
        if let Some(proof) = tracker.observe(&parser, owner, bytes, item) {
            staged.push(&proof)?;
        }
    }
    if offset != cursor.offset {
        return Err(ScanError::File);
    }
    Ok(tracker.agent_verified())
}
