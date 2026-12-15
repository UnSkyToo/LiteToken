//! Claude messages can span many checkpoints. A changed prefix is reassembled
//! in one transaction, while verified appends keep the normal batch limits.
use super::{
    BufRead, BufReader, File, Fingerprint, Parser, RolloutFile, ScanError, Source, SourceStats,
    Store, fs, guard, io, scan_lines, time_stamp, versioned_checkpoint,
};
use crate::store::UsageBatch;

pub(super) const PENDING: &str = "pending:";

pub(super) fn stamp(
    reader: &mut BufReader<File>,
    offset: u64,
    metadata: &fs::Metadata,
) -> io::Result<String> {
    let physical = guard(reader, offset, metadata.created().ok())?;
    let modified = time_stamp(metadata.modified().ok());
    Ok(format!("{physical}:{:x}:{modified:x}", metadata.len()))
}

pub(super) struct Log<'a> {
    pub reader: BufReader<File>,
    pub metadata: fs::Metadata,
    pub complete_size: u64,
    pub rollout: RolloutFile,
    pub file_key: &'a str,
    pub upgrading: bool,
}

impl Log<'_> {
    pub(super) fn scan(
        mut self,
        store: &mut Store,
        parser: Parser,
        fingerprint: Fingerprint,
        stats: &mut SourceStats,
        progress: &mut impl FnMut(&SourceStats),
    ) -> Result<(), ScanError> {
        let origin = self.rollout.physical_id().unwrap_or(self.file_key);
        let commit = |batch: UsageBatch<'_>,
                      reader: &mut DigestReader<'_>,
                      parser: &Parser,
                      pending: bool|
         -> Result<(), ScanError> {
            let mut cursor = versioned_checkpoint(Source::Claude, parser, reader.digest.length());
            cursor.guard = stamp(reader.inner, cursor.offset, &self.metadata)?;
            if pending {
                cursor.guard.insert_str(0, PENDING);
            }
            batch.record_rollout(
                self.file_key,
                &self.rollout.name,
                false,
                &self.rollout.identity(reader.digest),
            )?;
            batch.commit(self.file_key, &cursor)?;
            Ok(())
        };
        let start = fingerprint.length();
        let mut reader = DigestReader {
            inner: &mut self.reader,
            digest: fingerprint,
        };
        if start == 0 && (self.rollout.known_handle() || self.upgrading) {
            let batch = store.begin_batch()?;
            let mut changes = 0;
            let mut skipped = 0;
            let (end, parser) = scan_lines(
                &mut reader,
                self.complete_size,
                parser,
                0,
                |_, _, _, events, count| {
                    changes += batch.write_ingested(events, Some(""))?;
                    skipped += count;
                    progress(stats);
                    Ok(())
                },
            )?;
            if end != self.complete_size {
                return Err(ScanError::File);
            }
            // A writer may have appended while the replay was in flight. Only
            // publish the snapshot if the bytes we consumed still match.
            let latest = reader.inner.get_ref().metadata()?;
            if (latest.len() != self.metadata.len()
                || latest.modified().ok() != self.metadata.modified().ok()
                || latest.modified().is_err())
                && Fingerprint::default().through(reader.inner, end)? != reader.digest
            {
                return Err(ScanError::File);
            }
            let (published, pending) = batch.finish_claude_replay(origin, self.upgrading)?;
            changes += published;
            commit(batch, &mut reader, &parser, pending)?;
            stats.changes += changes;
            stats.skipped += skipped;
        } else {
            let mut saved = start;
            scan_lines(
                &mut reader,
                self.complete_size,
                parser,
                start,
                |reader, offset, parser, events, count| {
                    if saved != offset {
                        let batch = store.begin_batch()?;
                        let changes = batch.write_ingested(events, Some(origin))?;
                        commit(batch, reader, parser, false)?;
                        saved = offset;
                        stats.changes += changes;
                    }
                    stats.skipped += count;
                    progress(stats);
                    Ok(())
                },
            )?;
        }
        Ok(())
    }
}

// Hash exactly what the parser consumed, including skipped and oversized lines.
// Checkpoint reads go directly to the inner reader so they don't extend the hash.
struct DigestReader<'a> {
    inner: &'a mut BufReader<File>,
    digest: Fingerprint,
}

impl io::Read for DigestReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.digest.include(&buf[..count]);
        Ok(count)
    }
}

impl BufRead for DigestReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.digest.include(&self.inner.buffer()[..amount]);
        self.inner.consume(amount);
    }
}
