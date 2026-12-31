//! Bounded read-ahead for a full Codex check. Workers only read sources.
//! The sync thread owns all database work and keeps the original file order.
use super::{Cursor, File, Fingerprint, RolloutKind, RolloutPath, Store, change};
use std::{collections::HashMap, path::Path, thread};

pub(super) const GROUP_SIZE: usize = 128;
const RECEIPT_BYTES: usize = 1024 * 1024;

// A small projection of already decoded, fully priced checkpoints. Used
// only by the two unchanged-file branches. No parser or pricing state is
// retained and the original expiry time is never renewed by a cache hit.
struct Checked {
    position: Cursor,
    digest: Fingerprint,
    verified: String,
}

#[derive(Default)]
pub(super) struct Checkpoints {
    epoch: u64,
    version: i64,
    entries: HashMap<String, Checked>,
    pub peers: Option<std::collections::HashSet<u64>>,
    #[cfg(test)]
    pub hits: usize,
}

impl Checkpoints {
    pub fn begin(&mut self, store: &Store, version: i64, full: bool) {
        if full || self.epoch != store.cursor_epoch() || self.version != version {
            self.entries.clear();
            self.peers = None;
        }
        self.version = version;
    }

    pub fn finish(&mut self, store: &Store, catalog: &super::RolloutCatalog<'_>) {
        self.epoch = store.cursor_epoch();
        self.entries.retain(|k, _| catalog.contains_key(k.as_str()));
    }

    pub fn remember(&mut self, key: &str, cursor: &Cursor, digest: Fingerprint, verified: &str) {
        if self.entries.len() < 8192 && cursor.guard.len() + verified.len() <= 320 {
            self.entries.insert(
                key.to_owned(),
                Checked {
                    position: Cursor {
                        offset: cursor.offset,
                        guard: cursor.guard.clone(),
                        ..Cursor::default()
                    },
                    digest,
                    verified: verified.to_owned(),
                },
            );
        }
    }

    pub fn reuse(
        &mut self,
        store: &Store,
        entry: &RolloutPath,
        stamp: Option<&str>,
        validate: impl FnOnce(&Cursor) -> std::io::Result<bool>,
    ) -> Result<bool, super::ScanError> {
        let Some(saved) = self.entries.get(&entry.key) else {
            return Ok(false);
        };
        if let Some(mark) = stamp
            && change::reusable(&saved.verified, mark)
            && store.data_version()? == self.version
            && validate(&saved.position)?
        {
            entry.confirm(mark, saved.digest, &saved.position);
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return Ok(true);
        }
        self.entries.remove(&entry.key);
        Ok(false)
    }
}

#[derive(Default)]
pub(super) struct Group<'a> {
    pub responses: crate::store::ResponseIndex,
    pub checkpoints: Checkpoints,
    checks: HashMap<&'a Path, (String, Fingerprint)>,
    renewals: Vec<(String, Cursor, String)>,
    bytes: usize,
}

impl<'a> Group<'a> {
    pub fn prepare(store: &Store, files: &[&'a RolloutPath]) -> rusqlite::Result<Self> {
        // First imports already hash while parsing. For an append the
        // uncommitted tail is deliberately excluded from the prefix hash.
        let mut paths = Vec::with_capacity(files.len());
        for file in files {
            if let Some(offset) = store.committed_offset(&file.key)? {
                let prefix = (file.kind == RolloutKind::Plain).then_some(offset);
                paths.push((file.path.as_path(), prefix));
            }
        }
        let workers = thread::available_parallelism()
            .map_or(1, usize::from)
            .saturating_sub(1)
            .min(4)
            .min(paths.len());
        if workers < 2 {
            return Ok(Self::default());
        }
        let checks = thread::scope(|scope| {
            let mut jobs = Vec::new();
            for lane in 0..workers {
                let paths = &paths;
                if let Ok(job) = thread::Builder::new()
                    .name("litetoken-verify".into())
                    .spawn_scoped(scope, move || {
                        paths
                            .iter()
                            .skip(lane)
                            .step_by(workers)
                            .filter_map(|&(path, prefix)| {
                                check(path, prefix).map(|proof| (path, proof))
                            })
                            .collect::<Vec<_>>()
                    })
                {
                    jobs.push(job);
                }
            }
            jobs.into_iter()
                .flat_map(|j| j.join().unwrap_or_default())
                .collect()
        });
        Ok(Self {
            checks,
            ..Self::default()
        })
    }

    // The writer reopens the path and verifies the stamp on both sides of
    // the normal scan. A replacement, append, missing stamp or short read
    // falls back to hashing the exact committed prefix on that handle.
    pub fn digest(&self, path: &Path, stamp: Option<&str>, length: u64) -> Option<Fingerprint> {
        let (mark, digest) = self.checks.get(path)?;
        (stamp? == mark && digest.length() == length).then_some(*digest)
    }

    // Only renew the time of an already verified, unchanged cursor.
    // New usage, revised events and advancing offsets never enter this list.
    pub fn renew(
        &mut self,
        store: &mut Store,
        key: &str,
        prior: Cursor,
        state: String,
    ) -> rusqlite::Result<()> {
        self.bytes += key.len() + prior.state.len() + prior.guard.len() + state.len();
        self.renewals.push((key.to_owned(), prior, state));
        if self.bytes >= RECEIPT_BYTES || self.renewals.len() >= GROUP_SIZE {
            self.flush(store)?;
        }
        Ok(())
    }

    pub fn flush(&mut self, store: &mut Store) -> rusqlite::Result<()> {
        if !self.renewals.is_empty() {
            store.renew_codex_cursors(&self.renewals)?;
            self.renewals.clear();
            self.bytes = 0;
        }
        Ok(())
    }
}

fn check(path: &Path, prefix: Option<u64>) -> Option<(String, Fingerprint)> {
    let mut file = File::open(path).ok()?;
    let before = change::stamp(&file)?;
    let len = prefix.unwrap_or(file.metadata().ok()?.len());
    let digest = Fingerprint::default().through(&mut file, len).ok()?;
    (change::stamp(&file).as_ref() == Some(&before)).then_some((before, digest))
}
