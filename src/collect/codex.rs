//! Reconstruct missing session and directory evidence from committed v5/v6 logs.
//! The usage writer and fork reconciliation must not run for a verified prefix.
use std::fs::File;
use std::io::{BufReader, Read, Seek};

use super::{
    Cursor, Fingerprint, Parser, READ_BUFFER, RolloutFile, ScanError, Source, Store,
    archive_decoder, archive_stamp, change, guard, read_line, rollout_cursor_prefix,
    rollouts::DigestReader, scan_lines,
};
use crate::store::UsageBatch;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub(super) struct Verified {
    pub offset: u64,
    pub prefix: Option<Fingerprint>,
    pub change: Option<String>,
}

impl Verified {
    pub(super) fn read(cursor: &Cursor) -> Option<Self> {
        #[derive(Deserialize)]
        struct Checkpoint {
            verified: Verified,
        }
        let json = cursor.state.split_once(':')?.1;
        let saved = serde_json::from_str::<Checkpoint>(json).ok()?.verified;
        (saved.offset == cursor.offset
            && saved.prefix.map_or_else(
                || cursor.guard.starts_with("zstd:"),
                |p| !cursor.guard.starts_with("zstd:") && p.length() == cursor.offset,
            ))
        .then_some(saved)
    }

    pub(super) fn save(&self, parser: &Parser) -> String {
        format!(
            "{}{}",
            rollout_cursor_prefix(Source::Codex),
            parser.verified_checkpoint(self)
        )
    }
}

pub(super) fn valid_proof(cursor: &Cursor, json: &str) -> bool {
    #[derive(Deserialize)]
    struct Saved {
        #[serde(default)]
        verified: Option<Verified>,
    }
    serde_json::from_str::<Saved>(json)
        .is_ok_and(|s| s.verified.is_none() || Verified::read(cursor).is_some())
}

pub(super) fn needs_backfill(cursor: &Cursor) -> bool {
    cursor.state.starts_with("rollout-v5:") || cursor.state.starts_with("rollout-v6:")
}

fn replay(
    batch: &UsageBatch<'_>,
    reader: &mut BufReader<impl Read>,
    rollout: &RolloutFile,
    offset: u64,
    mut progress: impl FnMut(),
) -> Result<Fingerprint, ScanError> {
    let mut reader = DigestReader {
        inner: reader,
        digest: Fingerprint::default(),
    };
    let (end, _) = scan_lines(
        &mut reader,
        offset,
        Parser::new(Source::Codex, &rollout.namespace, None),
        0,
        |_, _, _, records, _| {
            batch.backfill_codex_attribution(records)?;
            progress();
            Ok(())
        },
    )?;
    if end != offset
        || reader.digest.length() != offset
        || (rollout.has_prefix_at(offset) && !rollout.matches_saved_prefix(reader.digest))
    {
        return Err(ScanError::File);
    }
    Ok(reader.digest)
}

fn commit(batch: UsageBatch<'_>, file_key: &str, cursor: &mut Cursor) -> Result<(), ScanError> {
    // Preserve the original parser state, especially snapshot baselines and
    // file namespace flags. A failed commit leaves the old marker retryable.
    let prefix = cursor.state.find(':').ok_or(ScanError::File)?;
    cursor
        .state
        .replace_range(..=prefix, rollout_cursor_prefix(Source::Codex));
    batch.commit(file_key, cursor)?;
    Ok(())
}

pub(super) fn plain(
    store: &mut Store,
    reader: &mut BufReader<File>,
    rollout: &RolloutFile,
    file_key: &str,
    cursor: &mut Cursor,
    progress: impl FnMut(),
) -> Result<(), ScanError> {
    let stamp = change::stamp(reader.get_ref());
    reader.rewind()?;
    let batch = store.begin_batch()?;
    let digest = replay(&batch, reader, rollout, cursor.offset, progress)?;
    let created = reader.get_ref().metadata()?.created().ok();
    if guard(reader, cursor.offset, created)? != cursor.guard
        || ((stamp.is_none() || change::stamp(reader.get_ref()) != stamp)
            && Fingerprint::default().through(reader, cursor.offset)? != digest)
    {
        return Err(ScanError::File);
    }
    commit(batch, file_key, cursor)
}

pub(super) fn archive(
    store: &mut Store,
    file: &File,
    rollout: &RolloutFile,
    file_key: &str,
    cursor: &mut Cursor,
    progress: impl FnMut(),
) -> Result<(), ScanError> {
    let decoder = archive_decoder(file, file.metadata()?.len())?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, decoder);
    let batch = store.begin_batch()?;
    replay(&batch, &mut reader, rollout, cursor.offset, progress)?;
    // Drain the decoder through the final checksum. Only a partial last
    // line may follow an already completed archive checkpoint.
    if read_line(&mut reader, &mut Vec::new(), u64::MAX)?.is_some() {
        return Err(ScanError::File);
    }
    drop(reader);
    if format!("zstd:complete:{}", archive_stamp(file)?) != cursor.guard {
        return Err(ScanError::File);
    }
    commit(batch, file_key, cursor)
}
