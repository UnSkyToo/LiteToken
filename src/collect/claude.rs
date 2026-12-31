//! Claude messages can span many checkpoints. A changed prefix is reassembled
//! in one transaction, while verified appends keep the normal batch limits.
use super::rollouts::DigestReader;
use super::{
    BufReader, Cursor, File, Fingerprint, Parser, RolloutFile, ScanError, Source, SourceStats,
    Store, change, io, scan_lines, versioned_checkpoint,
};
use crate::store::UsageBatch;

// A missing stamp never authorizes the fast path, even when the saved guard
// is empty (an unsupported filesystem or a partially committed scan).
pub(super) fn verify_prefix(
    reader: &mut BufReader<File>,
    cursor: &Cursor,
    stamp: Option<&str>,
    stats: &mut SourceStats,
) -> io::Result<Option<Fingerprint>> {
    if !stats.verify_contents && stamp.is_some_and(|s| change::reusable(&cursor.guard, s)) {
        return Ok(None);
    }
    let prefix = Fingerprint::default().through(reader, cursor.offset)?;
    #[cfg(test)]
    {
        stats.claude_verified_bytes += prefix.length();
    }
    Ok(Some(prefix))
}

pub(super) struct Log<'a> {
    pub reader: BufReader<File>,
    pub snapshot: super::scan::LogSnapshot<'a>,
    pub complete_size: u64,
    pub rollout: RolloutFile,
    pub file_key: &'a str,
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
                      reader: &DigestReader<'_>,
                      parser: &Parser|
         -> Result<(), ScanError> {
            let mut cursor = versioned_checkpoint(Source::Claude, parser, reader.digest.length());
            // A crash between batches must not mark unread full lines as seen.
            if cursor.offset == self.complete_size
                && let Some(stamp) = &self.snapshot.stamp
            {
                cursor.guard = change::verified(stamp);
            }
            batch.record_rollout(
                self.file_key,
                &self.rollout.name,
                false,
                &self.rollout.identity(reader.digest),
            )?;
            batch.record_claude_prefix(origin, self.file_key)?;
            self.snapshot
                .commit(batch, self.file_key, &cursor, reader.digest)
        };
        let start = fingerprint.length();
        let mut reader = DigestReader {
            inner: &mut self.reader,
            digest: fingerprint,
        };
        // Resolution can match a different file at the same path before
        // consulting moved handles. A known origin read from zero must replay.
        if start == 0 && (self.rollout.known_handle() || store.has_claude_history(origin)?) {
            let batch = store.begin_batch()?;
            let mut changes = 0;
            let mut skipped = 0;
            let (end, parser) = scan_lines(
                &mut reader,
                self.complete_size,
                parser,
                0,
                |_, _, _, events, count| {
                    changes += batch.write_ingested(events, "")?;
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
            if self.snapshot.stamp.is_none()
                || change::stamp(reader.inner.get_ref()) != self.snapshot.stamp
            {
                #[cfg(test)]
                {
                    stats.claude_verified_bytes += end;
                }
                if Fingerprint::default().through(reader.inner, end)? != reader.digest {
                    return Err(ScanError::File);
                }
            }
            changes += batch.finish_claude_replay(origin)?;
            commit(batch, &reader, &parser)?;
            stats.changes += changes;
            stats.skipped += skipped;
        } else {
            let mut saved = start;
            let (end, _) = scan_lines(
                &mut reader,
                self.complete_size,
                parser,
                start,
                |reader, offset, parser, events, count| {
                    // The writer may truncate a once-complete line after
                    // discovery. read_line consumed its tail but the parser
                    // did not accept it. Never checkpoint inside that line.
                    if reader.digest.length() != offset {
                        return Err(ScanError::File);
                    }
                    if saved != offset {
                        let batch = store.begin_batch()?;
                        let changes = batch.write_ingested(events, origin)?;
                        commit(batch, reader, parser)?;
                        saved = offset;
                        stats.changes += changes;
                    }
                    stats.skipped += count;
                    progress(stats);
                    Ok(())
                },
            )?;
            if end != self.complete_size {
                return Err(ScanError::File);
            }
        }
        #[cfg(test)]
        {
            stats.claude_parsed_bytes += reader.digest.length() - start;
        }
        Ok(())
    }
}
