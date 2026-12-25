//! Overlap one OpenCode snapshot with Claude and Codex. Only the sync
//! thread can publish its verified batches and final cursor.
use super::{
    Cursor, Messages, ScanError, SourceStats, Store, WalWatch, database_stamp, databases, file_key,
    is_json, message_root, roots, scan_database, write_batch,
};
use crate::collect::staging::Spool;
use crate::domain::{Source, UsageEvent};
use crate::ingestion::{Attribution, IngestEvent};
use std::path::PathBuf;
use std::thread::{Builder, Scope, ScopedJoinHandle};

pub(in crate::collect) type Prefetch<'s> = ScopedJoinHandle<'s, Option<Prepared>>;

pub(in crate::collect) struct Prepared {
    path: PathBuf,
    stamp: String,
    previous: Cursor,
    batch: Option<(Cursor, Messages)>,
    staged: Option<Spool>,
    watch: Option<WalWatch>,
    stats: SourceStats,
}

fn single_database(configured: &str) -> Option<(PathBuf, PathBuf)> {
    let configured = configured.trim();
    let mut roots = roots(configured);
    let root = roots.pop()?;
    if !roots.is_empty() {
        return None;
    }
    let path = if root.is_file() && !is_json(&root) {
        root.clone()
    } else {
        let mut stats = SourceStats::default();
        let mut files = databases(&root, &mut stats).ok()?;
        if stats.io_errors != 0
            || files.len() != 1
            || message_root(&root, configured, &files).is_dir()
        {
            return None;
        }
        files.pop()?
    };
    Some((root, path))
}

pub(in crate::collect) fn prefetch<'s>(
    scope: &'s Scope<'s, '_>,
    configured: &str,
    store: &Store,
    watch: &mut Option<WalWatch>,
    verify_contents: bool,
) -> rusqlite::Result<Option<Prefetch<'s>>> {
    let Some((root, path)) = single_database(configured) else {
        return Ok(None);
    };
    let Some(previous) = store
        .cursor(&file_key(Source::OpenCode, &path))?
        .filter(|c| c.guard.starts_with("sqlite:"))
    else {
        return Ok(None);
    };
    let mut watch = watch.take();
    // Lack of a thread slot is not a source error.
    Ok(Builder::new()
        .name("litetoken-opencode".into())
        .spawn_scoped(scope, move || {
            #[cfg(feature = "diagnostics")]
            let started = std::time::Instant::now();
            let stamp = database_stamp(&path).ok()?;
            let mut stats = SourceStats {
                verify_contents,
                found: true,
                files: 1,
                ..Default::default()
            };
            stats.record_roots(&[root]);
            let mut batch = None;
            let mut staged = None;
            scan_database(
                &path,
                Some(&previous),
                &mut stats,
                &mut watch,
                &mut |_| {},
                |cursor, events| {
                    if batch.is_some() {
                        return Err(ScanError::File);
                    }
                    // Large incremental changes retain the streaming fallback.
                    // During full verification stage normalized records only.
                    // An empty cursor can also mean the source changed during
                    // the scan. We always require a final verified cursor.
                    if verify_contents && cursor.guard.is_empty() {
                        let chunk: Vec<_> = events
                            .iter()
                            .map(|(record, layout)| (&record.event, &record.attribution, *layout))
                            .collect();
                        return staged
                            .get_or_insert_with(Spool::default)
                            .push(&chunk)
                            .map(|_| 0);
                    }
                    if cursor.guard.is_empty() {
                        return Err(ScanError::File);
                    }
                    batch = Some((cursor.clone(), std::mem::take(events)));
                    Ok(0)
                },
            )
            .ok()?;
            if staged.is_some() && batch.is_none() {
                return None;
            }
            #[cfg(feature = "diagnostics")]
            {
                stats.read_ahead = started.elapsed();
            }
            Some(Prepared {
                path,
                stamp,
                previous,
                batch,
                staged,
                watch,
                stats,
            })
        })
        .ok())
}

impl Prepared {
    pub(in crate::collect) fn apply(
        self,
        configured: &str,
        store: &mut Store,
        stats: &mut SourceStats,
        watch: &mut Option<WalWatch>,
    ) -> rusqlite::Result<bool> {
        let key = file_key(Source::OpenCode, &self.path);
        if single_database(configured).is_none_or(|(_, path)| path != self.path)
            || database_stamp(&self.path).ok().as_ref() != Some(&self.stamp)
            || self.watch.as_ref().is_some_and(|watch| {
                super::version(&watch.db) != Some(watch.version)
                    || super::wal::identity(&self.path).as_ref() != Some(&watch.identity)
            })
            || store.cursor(&key)?.as_ref() != Some(&self.previous)
        {
            return Ok(false);
        }
        let mut result = self.stats;
        if let Some((cursor, events)) = self.batch {
            if let Some(staged) = self.staged {
                let tx = store.begin_batch()?;
                let mut changed = 0;
                let replay = staged.replay(|chunk: Vec<(UsageEvent, Attribution, u8)>| {
                    let messages = chunk
                        .into_iter()
                        .map(|(event, attribution, layout)| {
                            (
                                IngestEvent {
                                    attribution,
                                    ..event.into()
                                },
                                layout,
                            )
                        })
                        .collect::<Messages>();
                    changed += tx.write_opencode(&key, &messages)?;
                    Ok(())
                });
                match replay {
                    Err(ScanError::File) => return Ok(false),
                    Err(ScanError::Database(err)) => return Err(err),
                    Ok(()) => {}
                }
                changed += tx.write_opencode(&key, &events)?;
                tx.commit(&key, &cursor)?;
                result.changes = changed;
            } else {
                result.changes = write_batch(store, &key, &cursor, &events)?;
            }
        }
        // Another replica can be offline while its observations still
        // disagree. Read the committed conflict count just as in sync().
        result.conflicts = store.opencode_conflicts()?;
        *stats = result;
        *watch = self.watch;
        Ok(true)
    }
}
