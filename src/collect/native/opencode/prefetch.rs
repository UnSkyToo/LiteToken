//! Overlap the single-database incremental read with Claude and Codex.
//! The reader owns no usage connection. Publish at most one complete
//! normalized batch on the original writer, or fall back to streaming.
use super::{
    Cursor, Messages, ScanError, SourceStats, Store, WalWatch, database_stamp, databases, file_key,
    is_json, message_root, roots, scan_database, write_batch,
};
use crate::domain::Source;
use std::path::PathBuf;
use std::thread::{Builder, Scope, ScopedJoinHandle};

pub(in crate::collect) type Prefetch<'s> = ScopedJoinHandle<'s, Option<Prepared>>;

pub(in crate::collect) struct Prepared {
    path: PathBuf,
    stamp: String,
    previous: Cursor,
    batch: Option<(Cursor, Messages)>,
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
                found: true,
                files: 1,
                ..Default::default()
            };
            stats.record_roots(&[root]);
            let mut batch = None;
            scan_database(
                &path,
                Some(&previous),
                &mut stats,
                &mut watch,
                &mut |_| {},
                |cursor, events| {
                    // An empty cursor means more batches follow, or the source
                    // changed mid-read. No part of this speculative read is saved.
                    if cursor.guard.is_empty() || batch.is_some() {
                        return Err(ScanError::File);
                    }
                    batch = Some((cursor.clone(), std::mem::take(events)));
                    Ok(0)
                },
            )
            .ok()?;
            #[cfg(feature = "diagnostics")]
            {
                stats.read_ahead = started.elapsed();
            }
            Some(Prepared {
                path,
                stamp,
                previous,
                batch,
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
        *stats = self.stats;
        if let Some((cursor, events)) = self.batch {
            stats.changes = write_batch(store, &key, &cursor, &events)?;
        }
        *watch = self.watch;
        Ok(true)
    }
}
