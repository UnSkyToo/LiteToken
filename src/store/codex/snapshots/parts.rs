//! Evidence for peers that did not fit in the decoded cursor cache.
//! One pass over a peer supplies just the requested keys. Keep the directory
//! of offsets on the spool too, so adding peers costs one position each.
use super::{ResponseProof, identity};
use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use tempfile::SpooledTempFile;

#[derive(Default)]
pub(super) struct Parts {
    keys: Vec<String>,
    reserved: usize,
    peers: HashMap<String, u64>,
    spool: Option<SpooledTempFile>,
}

fn failure(e: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(e))
}

impl Parts {
    pub fn new<'a>(requested: impl Iterator<Item = &'a str>) -> Self {
        let mut keys = Vec::new();
        for key in requested {
            if key.starts_with("response:") {
                keys.push(identity(key));
            } else if !key.starts_with("explicit:") && !key.starts_with("observed:") {
                continue;
            }
            keys.push(key.to_owned());
        }
        keys.sort_unstable();
        keys.dedup();
        Self {
            keys,
            ..Self::default()
        }
    }

    pub fn covers(&self, key: &str) -> bool {
        self.keys.binary_search_by(|k| k.as_str().cmp(key)).is_ok()
    }

    #[cfg(test)]
    pub fn disk_bytes(&mut self) -> u64 {
        self.spool
            .as_mut()
            .filter(|spool| spool.is_rolled())
            .map_or(0, |spool| spool.seek(SeekFrom::End(0)).unwrap())
    }

    pub fn reserved(&self) -> usize {
        self.reserved
    }

    pub fn put(
        &mut self,
        file: &str,
        mut proof: ResponseProof,
        available: usize,
    ) -> rusqlite::Result<()> {
        let spool = self.spool.get_or_insert_with(|| {
            self.reserved = available.min(1024 * 1024);
            tempfile::spooled_tempfile(self.reserved)
        });
        let base = spool.seek(SeekFrom::End(0)).map_err(failure)?;
        // Consecutive start positions delimit each JSON value. An empty
        // range is a negative lookup, including for sparse snapshot slots.
        let mut offsets = vec![0; 8 * (self.keys.len() + 1)];
        let mut writer = BufWriter::new(&mut *spool);
        writer.write_all(&offsets).map_err(failure)?;
        let mut positions = offsets.as_chunks_mut::<8>().0.iter_mut();
        for key in &self.keys {
            positions
                .next()
                .unwrap()
                .copy_from_slice(&writer.stream_position().map_err(failure)?.to_le_bytes());
            let mut part = ResponseProof::default();
            if let Some(item) = proof.pricing.as_mut().and_then(|m| m.remove_entry(key)) {
                part.pricing.get_or_insert_default().extend([item]);
            }
            if let Some(item) = proof.ordinal_models.remove_entry(key) {
                part.ordinal_models.extend([item]);
            }
            if let Some(item) = proof.shared.remove_entry(key) {
                part.shared.extend([item]);
            }
            if let Some(item) = proof.provisional.remove_entry(key) {
                part.provisional.extend([item]);
            }
            if let Some(item) = proof.snapshots.remove_entry(key) {
                part.snapshots.extend([item]);
            }
            if let Some(id) = proof.foreign.take(key) {
                part.foreign.insert(id);
            }
            if part.pricing.is_some()
                || !part.ordinal_models.is_empty()
                || part.ids().next().is_some()
            {
                part.origin.clone_from(&proof.origin);
                serde_json::to_writer(&mut writer, &part).map_err(failure)?;
            }
        }
        positions
            .next()
            .unwrap()
            .copy_from_slice(&writer.stream_position().map_err(failure)?.to_le_bytes());
        writer.seek(SeekFrom::Start(base)).map_err(failure)?;
        writer.write_all(&offsets).map_err(failure)?;
        writer.flush().map_err(failure)?;
        self.peers.insert(file.to_owned(), base);
        Ok(())
    }

    pub fn get(&mut self, file: &str, key: &str) -> rusqlite::Result<Option<ResponseProof>> {
        let Some(&base) = self.peers.get(file) else {
            return Ok(None);
        };
        let Ok(slot) = self.keys.binary_search_by(|k| k.as_str().cmp(key)) else {
            // An origin-wide lookup for withdrawals must see all carried keys.
            return Ok(None);
        };
        let spool = self.spool.as_mut().unwrap();
        spool
            .seek(SeekFrom::Start(base + 8 * slot as u64))
            .map_err(failure)?;
        let mut bytes = [0; 16];
        spool.read_exact(&mut bytes).map_err(failure)?;
        let start = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let end = u64::from_le_bytes(bytes[8..].try_into().unwrap());
        if end == start {
            return Ok(Some(ResponseProof::default()));
        }
        let len = end
            .checked_sub(start)
            .ok_or_else(|| failure(io::Error::from(io::ErrorKind::InvalidData)))?;
        spool.seek(SeekFrom::Start(start)).map_err(failure)?;
        serde_json::from_reader(BufReader::new(spool.take(len)))
            .map(Some)
            .map_err(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Tokens;
    use crate::ingestion::cursor::{ProvisionalSnapshots, SharedResponse, SnapshotSlot};

    #[test]
    fn overflow_preserves_snapshot_roles_per_peer_and_fails_on_truncation() {
        let key = "response:4:root:r";
        let other = "response:4:root:s";
        let id = identity(key);
        let second = identity(other);
        for budget in [0, 4096] {
            let mut parts = Parts::new([key, other].into_iter());
            for file in ["codex:a", "codex:b"] {
                let mut proof = ResponseProof {
                    origin: file.to_owned(),
                    ..Default::default()
                };
                proof.foreign.insert(id.clone());
                proof.shared.insert(id.clone(), SharedResponse::Snapshot);
                proof.provisional.insert(
                    id.clone(),
                    ProvisionalSnapshots {
                        first_offset: Some(7),
                        implicit_only: true,
                        timestamp: 100,
                        tokens: Tokens {
                            input: Some(10),
                            ..Default::default()
                        },
                    },
                );
                proof.snapshots.insert(
                    second.clone(),
                    SnapshotSlot {
                        offset: 23,
                        implicit_thread: false,
                    },
                );
                parts.put(file, proof, budget).unwrap();
            }
            assert_eq!(parts.disk_bytes() > 0, budget == 0);
            for file in ["codex:b", "codex:a"] {
                let first = parts.get(file, &id).unwrap().unwrap();
                assert_eq!(first.origin, file);
                assert!(first.foreign.contains(&id));
                assert!(first.shared[&id] == SharedResponse::Snapshot);
                assert_eq!(first.provisional[&id].tokens.input, Some(10));
                assert!(first.snapshots.is_empty());
                let next = parts.get(file, &second).unwrap().unwrap();
                assert_eq!(next.origin, file);
                assert_eq!(next.snapshots[&second].offset, 23);
                assert!(parts.get(file, key).unwrap().unwrap().pricing.is_none());
            }
            parts.spool.as_mut().unwrap().set_len(1).unwrap();
            assert!(parts.get("codex:a", &id).is_err());
        }
    }
}
