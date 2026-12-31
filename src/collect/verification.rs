//! Bounded read-ahead for a full Codex check. Workers only read sources.
//! The sync thread owns all database work and keeps the original file order.
use super::{Cursor, File, Fingerprint, RolloutKind, RolloutPath, Store, change};
use std::{collections::HashMap, path::Path, thread};

pub(super) const GROUP_SIZE: usize = 128;
const RECEIPT_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct Group<'a> {
    pub responses: crate::store::ResponseIndex,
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
