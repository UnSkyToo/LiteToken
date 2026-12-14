//! Evidence for pre-versioned and retired rollout cursors.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, Read, Seek};
use std::path::Path;
use std::time::SystemTime;

use super::{
    RolloutKind, RolloutPath, ScanError, archive_stamp, guard, namespace, path_key, scan_lines,
    time_stamp,
};
use crate::adapters::Parser;
use crate::domain::Source;
use crate::ingestion::{IngestRecord, PriorEvent};
use crate::store::{LegacyCodexCursor, Store, UsageBatch};

pub(super) fn infer_legacy_scope(
    store: &Store,
    reader: &mut impl BufRead,
    old: &LegacyCodexCursor,
    generation_known: bool,
    namespace: &str,
    stem: &str,
) -> Result<Option<String>, ScanError> {
    let mut excluded = BTreeSet::new();
    if old.review {
        // The earlier importer already copied at least part of this file.
        // A residual row could belong to another file whose own rows were
        // removed. Account for those original scopes before repairing it.
        if !generation_known {
            return Ok(None);
        }
        for cursor in store.legacy_repair_cursors()? {
            if cursor.cursor_key != old.cursor_key {
                let Some(scope) = cursor.scope else {
                    return Ok(None);
                };
                excluded.insert(scope);
            }
        }
    }
    let parser = Parser::new(Source::Codex, namespace, None).with_legacy_namespace(stem.to_owned());
    let mut candidates: Option<BTreeSet<String>> = None;
    let mut file_scoped = false;
    let (read, _) = scan_lines(reader, old.length, parser, 0, |_, _, _, records, _| {
        for record in records {
            if let IngestRecord::Usage(record) = record
                && let Some(PriorEvent::File(key)) = &record.prior_event
            {
                file_scoped = true;
                let scopes: BTreeSet<_> = store
                    .legacy_event_scopes(&record.event, key)?
                    .into_iter()
                    .filter(|scope| !excluded.contains(scope))
                    .collect();
                if !scopes.is_empty() {
                    if let Some(candidates) = &mut candidates {
                        candidates.retain(|scope| scopes.contains(scope));
                    } else {
                        candidates = Some(scopes);
                    }
                }
            }
        }
        Ok(())
    })?;
    if read != old.length {
        return Err(ScanError::File);
    }
    if !file_scoped {
        return Ok(Some(stem.to_owned()));
    }
    Ok(candidates
        .filter(|scopes| scopes.len() == 1)
        .and_then(|mut scopes| scopes.pop_first()))
}

pub(super) fn recognize_unrenamed_legacy_scopes(
    store: &mut Store,
    files: &[RolloutPath],
) -> rusqlite::Result<()> {
    let old = store.legacy_repair_cursors()?;
    if old.is_empty() {
        return Ok(());
    }
    let by_old_path: std::collections::HashMap<_, _> = files
        .iter()
        .map(|entry| (path_key(Source::Codex, &entry.path), entry))
        .collect();
    let proofs: Vec<_> = old
        .into_iter()
        .filter_map(|cursor| {
            if cursor.scope.is_some() {
                return None;
            }
            let entry = by_old_path.get(&cursor.cursor_key)?;
            let mut file = File::open(&entry.path).ok()?;
            let scope = match entry.kind {
                RolloutKind::Plain => {
                    let metadata = file.metadata().ok()?;
                    if cursor.length > metadata.len()
                        || guard(&mut file, cursor.length, metadata.created().ok()).ok()?
                            != cursor.guard
                    {
                        return None;
                    }
                    namespace(&entry.path)
                }
                RolloutKind::Compressed => {
                    if format!("zstd:complete:{}", archive_stamp(&file).ok()?) != cursor.guard {
                        return None;
                    }
                    namespace(Path::new(entry.path.file_stem()?))
                }
            };
            Some((cursor.cursor_key, scope))
        })
        .collect();
    store.remember_legacy_scopes(&proofs)
}

pub(super) fn finish_legacy_prefix(
    batch: &UsageBatch<'_>,
    old: Option<&LegacyCodexCursor>,
    scope: Option<&str>,
    before: u64,
    after: u64,
) -> rusqlite::Result<()> {
    if let (Some(old), Some(scope)) = (old, scope) {
        if before == 0 && old.scope.is_none() {
            batch.bind_legacy_scope(&old.cursor_key, scope)?;
        }
        if after >= old.length {
            batch.retire_legacy_cursor(&old.cursor_key)?;
        }
    }
    Ok(())
}

pub(super) fn verified_legacy_cursor(
    store: &Store,
    reader: &mut (impl Read + Seek),
    size: u64,
    created: Option<SystemTime>,
) -> Result<Option<LegacyCodexCursor>, ScanError> {
    let creation_stamp = time_stamp(created);
    if creation_stamp == 0 {
        return Ok(None);
    }
    let mut matched = None;
    for candidate in store.legacy_codex_cursors(creation_stamp, size)? {
        if guard(reader, candidate.length, created)? == candidate.guard
            && matched.replace(candidate).is_some()
        {
            return Ok(None);
        }
    }
    Ok(matched)
}
