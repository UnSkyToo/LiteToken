//! Incremental rollout reads and atomic cursor checkpoints.
use super::{
    BufReader, Cursor, File, Fingerprint, Parser, PlainGrowth, READ_BUFFER, RolloutCatalog,
    RolloutFile, RolloutKind, RolloutPath, ScanError, Seek, SeekFrom, Source, SourceStats, Store,
    Verified, archive_decoder, archive_digest, archive_info, archive_stamp, change,
    checked_rollout_cursor, claude, complete_line_end, guard, parser_state, rollouts, scan_lines,
    verification,
};
use crate::ingestion::cursor::ResponseProof;

// The parser's handle can still refer to a retired file. Reopen the path at
// publication, comparing the physical identity as well as the change stamp.
pub(super) struct LogSnapshot<'a> {
    path: &'a std::path::Path,
    id: Option<String>,
    metadata: std::fs::Metadata,
    pub stamp: Option<String>,
}

impl LogSnapshot<'_> {
    pub(super) fn commit(
        &self,
        batch: crate::store::UsageBatch<'_>,
        key: &str,
        cursor: &Cursor,
        digest: Fingerprint,
    ) -> Result<(), ScanError> {
        let published = batch.commit_if(key, cursor, || self.current(digest).unwrap_or(false))?;
        if !published {
            return Err(ScanError::Changed);
        }
        Ok(())
    }

    fn current(&self, digest: Fingerprint) -> std::io::Result<bool> {
        let mut file = File::open(self.path)?;
        let metadata = file.metadata()?;
        if rollouts::file_id(&file) != self.id || metadata.len() < digest.length() {
            return Ok(false);
        }
        let unchanged = metadata.len() == self.metadata.len()
            && metadata.modified().ok() == self.metadata.modified().ok()
            && change::stamp(&file) == self.stamp;
        if unchanged && self.stamp.is_some() {
            return Ok(true);
        }
        // Prove short concurrent appends directly. Re-read a larger changed
        // prefix only after dropping the write transaction.
        if digest.length() <= READ_BUFFER as u64 {
            return Ok(Fingerprint::default().through(&mut file, digest.length())? == digest);
        }
        Ok(unchanged)
    }
}

// Legacy cursors prove which bytes were parsed, but not whether any were
// skipped. Check those bytes once without replaying usage or revising totals.
fn legacy_skips(
    reader: &mut impl std::io::BufRead,
    source: Source,
    length: u64,
) -> Result<Option<bool>, ScanError> {
    let mut skipped = false;
    let (end, _) = scan_lines(
        reader,
        length,
        Parser::new(source, "", None),
        0,
        |_, _, _, _, count| {
            skipped |= count != 0;
            Ok(())
        },
    )?;
    Ok((end == length).then_some(skipped))
}

pub(super) fn plain(
    source: Source,
    entry: &RolloutPath,
    catalog: &RolloutCatalog<'_>,
    store: &mut Store,
    stats: &mut SourceStats,
    checks: &mut verification::Group<'_>,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let path = &entry.path;
    let file_key = entry.key.as_str();
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    let created = metadata.created().ok();
    let snapshot = LogSnapshot {
        path,
        id: rollouts::file_id(&file),
        metadata,
        stamp: change::stamp(&file),
    };
    let stamp = &snapshot.stamp;
    if source == Source::Codex
        && !stats.verify_contents
        && checks
            .checkpoints
            .reuse(store, entry, stamp.as_deref(), |saved| {
                Ok(saved.offset == size
                    && guard(&mut file, size, created)? == saved.guard
                    && change::stamp(&file) == *stamp)
            })?
    {
        return Ok(());
    }
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Plain)?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file);
    let mut cursor = store.cursor(file_key)?.unwrap_or_default();
    let (mut verified, mut skipped) = if cursor.offset != 0 {
        checked_rollout_cursor(source, &cursor).map_err(|_| ScanError::File)?
    } else {
        (None, None)
    };
    // A legacy Codex file without response evidence already gets a full
    // parse below, including its skipped-line state.
    if skipped.is_none()
        && verified.as_ref().is_none_or(|v| v.responses.is_some())
        && cursor.offset != 0
        && cursor.offset <= size
        && rollout.cursor_matches_handle()
    {
        let mut input = rollouts::DigestReader {
            inner: &mut reader,
            digest: Fingerprint::default(),
        };
        if let Some(bad) = legacy_skips(&mut input, source, cursor.offset)?
            && verified.as_ref().map_or_else(
                || rollout.matches_saved_prefix(input.digest),
                |proof| proof.prefix == Some(input.digest),
            )
        {
            let mut parser = Parser::new(source, "", parser_state(source, &cursor));
            parser.set_prefix_skipped(bad);
            cursor.state = match &verified {
                Some(proof) => proof.save(&parser),
                None => super::versioned_checkpoint(source, &parser, cursor.offset).state,
            };
            snapshot.commit(store.begin_batch()?, file_key, &cursor, input.digest)?;
            skipped = Some(bad);
        }
    }
    let reused_skips = skipped.unwrap_or(true);
    let prior_offset = cursor.offset;
    let mut responses = verified.as_mut().and_then(|saved| saved.responses.take());
    let legacy = source == Source::Codex && prior_offset != 0 && responses.is_none();
    let need_prices = responses.as_ref().is_none_or(|p| p.pricing.is_none());
    let mut pricing_prefix = None;
    let mut continuing_replay = false;
    let mut checked_prefix = None;
    let mut reuse_stable_scope = false;
    if source == Source::Claude {
        let origin = rollout.physical_id().unwrap_or(file_key);
        if cursor.offset == 0
            || !rollout.cursor_matches_handle()
            || !rollout.has_prefix_at(cursor.offset)
            || cursor.offset > size
        {
            cursor = Cursor::default();
        } else {
            if store.claude_prefix_matches(origin, file_key)? {
                // The latest prefix can belong to another path after a move.
                let reusable = stamp
                    .as_deref()
                    .filter(|_| cursor.offset == size && skipped.is_some());
                checked_prefix = claude::verify_prefix(&mut reader, &cursor, reusable, stats)?;
                if checked_prefix.is_none() {
                    stats.reused_skips |= reused_skips;
                    return Ok(());
                }
            }
            if checked_prefix.is_none_or(|prefix| !rollout.matches_saved_prefix(prefix)) {
                // Stable-only files have no offset keys to retire on correction.
                reuse_stable_scope =
                    !Parser::new(source, "", parser_state(source, &cursor)).uses_file_namespace();
                cursor = Cursor::default();
            } else if cursor.offset == complete_line_end(&mut reader, cursor.offset, size)? {
                stats.reused_skips |= reused_skips;
                if let (Some(stamp), Some(prefix)) = (stamp, checked_prefix) {
                    cursor.guard = change::verified(stamp);
                    snapshot.commit(store.begin_batch()?, file_key, &cursor, prefix)?;
                }
                return Ok(());
            }
        }
    } else if !rollout.cursor_matches_handle()
        || cursor.offset > size
        || (cursor.offset != 0 && guard(&mut reader, cursor.offset, created)? != cursor.guard)
    {
        cursor = Cursor::default();
    } else if cursor.offset != 0 {
        let saved = verified.ok_or(ScanError::File)?;
        let prefix = saved.prefix.ok_or(ScanError::File)?;
        continuing_replay = saved.replay;
        let mut negative_review = false;
        let review = if let Some(proof) = &mut responses
            && !proof.pricing_checked
            && !proof.unverified_history
            && !need_prices
            && !saved.replay
            && proof.origin == rollout.physical_id().unwrap_or(file_key)
        {
            let review = store.codex_price_review(proof, &mut checks.responses)?;
            // Remember negative checks too, including when the change stamp
            // is still fresh or the log has only an incomplete tail.
            negative_review = review.is_none();
            proof.pricing_checked = negative_review;
            review
        } else {
            None
        };
        if !need_prices
            && review.is_none()
            && !stats.verify_contents
            && skipped.is_some()
            && cursor.offset == size
            && let (Some(now), Some(prior)) = (stamp, &saved.change)
            && change::reusable(prior, now)
            && change::stamp(reader.get_ref()) == *stamp
        {
            entry.confirm(now, prefix, &cursor);
            if !reused_skips
                && !saved.replay
                && rollout.untracked()
                && responses.as_ref().is_some_and(|p| p.pricing_checked)
                && !negative_review
            {
                checks
                    .checkpoints
                    .remember(file_key, &cursor, prefix, prior);
            }
            if negative_review {
                let parser = Parser::new(source, "", parser_state(source, &cursor));
                let state = Verified { responses, ..saved }.save(&parser);
                checks.renew(store, file_key, cursor, state)?;
            }
            stats.reused_skips |= reused_skips;
            return Ok(());
        }
        let actual = match checks.digest(path, stamp.as_deref(), cursor.offset) {
            Some(value) => value,
            None => Fingerprint::default().through(&mut reader, cursor.offset)?,
        };
        if actual == prefix
            && (!rollout.has_prefix_at(cursor.offset) || rollout.matches_saved_prefix(actual))
        {
            if need_prices {
                // Only a byte-identical old prefix can establish that the
                // previously stored name really came from a fallback.
                pricing_prefix = Some(cursor.offset);
                cursor = Cursor::default();
            } else if let Some(mut review) = review {
                // Re-read exactly the committed bytes. An append belongs to
                // the ordinary incremental pass, even on the first upgrade.
                reader.seek(SeekFrom::Start(0))?;
                let mut input = rollouts::DigestReader {
                    inner: &mut reader,
                    digest: Fingerprint::default(),
                };
                let (end, _) = scan_lines(
                    &mut input,
                    cursor.offset,
                    Parser::new(source, &rollout.namespace, None),
                    0,
                    |_, _, _, records, _| {
                        review.observe(records);
                        Ok(())
                    },
                )?;
                let stable = stamp.is_some() && change::stamp(input.inner.get_ref()) == *stamp;
                if end != cursor.offset
                    || input.digest != prefix
                    || (!stable
                        && Fingerprint::default().through(&mut reader, cursor.offset)? != prefix)
                {
                    return Err(ScanError::File);
                }
                #[cfg(test)]
                {
                    stats.codex_price_checks += 1;
                }
                let parser = Parser::new(source, "", parser_state(source, &cursor));
                let mut receipt = Verified { responses, ..saved };
                let batch = store.begin_batch()?;
                let changes = review.publish(
                    &batch,
                    file_key,
                    &cursor,
                    receipt.responses.as_mut().unwrap(),
                    &mut checks.responses,
                )?;
                cursor.state = receipt.save(&parser);
                snapshot.commit(batch, file_key, &cursor, actual)?;
                responses = receipt.responses;
                checks
                    .responses
                    .committed(file_key, responses.as_ref().unwrap());
                stats.changes += changes;
                if stable
                    && cursor.offset == size
                    && let Some(now) = stamp
                {
                    entry.confirm(now, actual, &cursor);
                }
            } else if cursor.offset == size
                && let Some(now) = stamp
                && change::stamp(reader.get_ref()) == *stamp
                && (stats.verify_contents
                    || !saved
                        .change
                        .as_ref()
                        .is_some_and(|s| change::reusable(s, now)))
            {
                let parser = Parser::new(source, "", parser_state(source, &cursor));
                let state = Verified {
                    change: Some(change::verified(now)),
                    responses,
                    ..saved
                }
                .save(&parser);
                entry.confirm(now, actual, &cursor);
                checks.renew(store, file_key, cursor, state)?;
                stats.reused_skips |= reused_skips;
                return Ok(());
            } else if negative_review
                && cursor.offset == complete_line_end(&mut reader, cursor.offset, size)?
            {
                let parser = Parser::new(source, "", parser_state(source, &cursor));
                let state = Verified { responses, ..saved }.save(&parser);
                checks.renew(store, file_key, cursor, state)?;
                stats.reused_skips |= reused_skips;
                return Ok(());
            }
        } else {
            cursor = Cursor::default();
        }
        checked_prefix = Some(actual);
    }
    let complete_size = complete_line_end(&mut reader, cursor.offset, size)?;
    if cursor.offset == complete_size {
        stats.reused_skips |= cursor.offset != 0 && reused_skips;
        return Ok(());
    }
    rollout.resolve(
        store,
        entry,
        catalog,
        cursor.offset != 0 || reuse_stable_scope,
        |requested| {
            let length = requested.unwrap_or(complete_size);
            if length > complete_size {
                return Ok(None);
            }
            if let Some(prefix) = checked_prefix
                && prefix.length() == length
            {
                return Ok(Some(prefix));
            }
            checked_prefix = Some(Fingerprint::default().through(&mut reader, length)?);
            #[cfg(test)]
            if source == Source::Claude {
                stats.claude_verified_bytes += length;
            }
            Ok(checked_prefix)
        },
    )?;
    if source == Source::Codex {
        let verified_prefix = rollout.verified_prefix(cursor.offset);
        match rollout.verify_plain_growth(
            store,
            entry,
            catalog,
            complete_size,
            cursor.offset,
            |length| verified_prefix.through(&mut reader, length),
        )? {
            PlainGrowth::Compatible => {}
            PlainGrowth::Separate => cursor = Cursor::default(),
            PlainGrowth::Unverified => {
                stats.reused_skips |= cursor.offset != 0 && reused_skips;
                return Ok(());
            }
        }
    }
    stats.reused_skips |= cursor.offset != 0 && reused_skips;
    let fingerprint = match checked_prefix.filter(|p| p.length() == cursor.offset) {
        Some(prefix) => prefix,
        None if source == Source::Codex && !rollout.has_prefix_at(cursor.offset) => {
            Fingerprint::default().through(&mut reader, cursor.offset)?
        }
        None => rollout.verified_prefix(cursor.offset),
    };
    reader.seek(SeekFrom::Start(cursor.offset))?;
    let parser = Parser::new(source, &rollout.namespace, parser_state(source, &cursor))
        .with_previous_scope(rollout.previous_scope());
    if source == Source::Claude {
        return claude::Log {
            reader,
            snapshot,
            complete_size,
            rollout,
            file_key,
        }
        .scan(store, parser, fingerprint, stats, progress);
    }
    let mut saved_offset = cursor.offset;
    let replay = continuing_replay || (prior_offset != 0 && cursor.offset == 0);
    let origin = rollout.physical_id().unwrap_or(file_key);
    let mut responses = ResponseProof::resume(responses, origin, legacy);
    responses.unverified_history |= prior_offset != 0 && need_prices && pricing_prefix.is_none();
    responses.pricing_checked |= cursor.offset == 0;
    responses.start_pricing(cursor.offset == 0, pricing_prefix);
    if replay {
        responses.prior_end = Some(prior_offset.max(responses.prior_end.unwrap_or(0)));
    }
    let mut reader = rollouts::DigestReader {
        inner: &mut reader,
        digest: fingerprint,
    };
    scan_lines(
        &mut reader,
        complete_size,
        parser,
        cursor.offset,
        |reader, offset, parser, events, skipped| {
            if reader.digest.length() != offset {
                return Err(ScanError::File);
            }
            if offset != saved_offset {
                let identity = parser
                    .uses_file_namespace()
                    .then(|| rollout.identity(reader.digest));
                let mut change = None;
                if offset == complete_size {
                    if stamp.is_some() && change::stamp(reader.inner.get_ref()) == *stamp {
                        change = stamp.as_deref().map(change::verified);
                    } else if Fingerprint::default().through(reader.inner, offset)? != reader.digest
                    {
                        return Err(ScanError::File);
                    }
                }
                let confirmed = change.is_some();
                let guard = guard(reader.inner, offset, created)?;
                let batch = store.begin_batch()?;
                if replay && saved_offset == 0 {
                    batch.invalidate_inference(file_key)?;
                }
                responses.unverified_history |= responses.pricing_prefix.is_some() && skipped != 0;
                let changes = batch.write_codex_file(
                    events,
                    file_key,
                    &mut responses,
                    &mut checks.responses,
                    replay,
                    replay && offset == complete_size,
                )?;
                if replay && offset == complete_size {
                    responses.finish(offset);
                }
                let receipt = Verified {
                    offset,
                    prefix: Some(reader.digest),
                    archive: None,
                    change,
                    replay: replay && offset < complete_size,
                    responses: Some(std::mem::take(&mut responses)),
                };
                let cursor = Cursor {
                    offset,
                    state: receipt.save(parser),
                    guard,
                };
                responses = receipt.responses.unwrap();
                if let Some(identity) = identity.as_ref() {
                    batch.record_rollout(file_key, &rollout.name, false, identity)?;
                }
                snapshot.commit(batch, file_key, &cursor, reader.digest)?;
                checks.responses.committed(file_key, &responses);
                if confirmed && let Some(mark) = stamp {
                    entry.confirm(mark, reader.digest, &cursor);
                }
                stats.changes += changes;
                saved_offset = offset;
            }
            stats.skipped += skipped;
            progress(stats);
            Ok(())
        },
    )?;
    Ok(())
}

pub(super) fn archive(
    entry: &RolloutPath,
    catalog: &RolloutCatalog<'_>,
    store: &mut Store,
    stats: &mut SourceStats,
    checks: &mut verification::Group<'_>,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let path = &entry.path;
    let file_key = entry.key.as_str();
    let file = File::open(path)?;
    let before = change::stamp(&file);
    let (size, stamp) = archive_info(&file)?;
    let complete_guard = format!("zstd:complete:{stamp}");
    if !stats.verify_contents
        && checks
            .checkpoints
            .reuse(store, entry, before.as_deref(), |saved| {
                Ok(saved.guard == complete_guard && change::stamp(&file) == before)
            })?
    {
        return Ok(());
    }
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Compressed)?;
    let cursor = store.cursor(file_key)?.unwrap_or_default();
    let (saved, skipped) =
        checked_rollout_cursor(Source::Codex, &cursor).map_err(|_| ScanError::File)?;
    let previous = saved.as_ref().and_then(|v| v.archive);
    let trusted = !stats.verify_contents
        && previous.is_some()
        && before.as_deref().is_some_and(|mark| {
            saved
                .as_ref()
                .and_then(|v| v.change.as_deref())
                .is_some_and(|old| change::reusable(old, mark))
        });
    let matching = rollout.cursor_matches_handle() && cursor.guard == complete_guard;
    // Head/tail bytes alone cannot certify a compressed stream. Hash the
    // entire archive on full checks and when its change marker is uncertain.
    let digest = match previous {
        Some(prior) if matching && trusted => prior,
        _ => match checks.digest(path, before.as_deref(), size) {
            Some(value) => value,
            None => Fingerprint::default().through(&mut &file, size)?,
        },
    };
    let unchanged = matching && previous == Some(digest);
    let plain = rollout.matching_plain_copy(store, path, catalog, unchanged, |requested| {
        archive_digest(&file, size, requested)
    })?;
    let legacy = saved.as_ref().is_some_and(|s| s.responses.is_none());
    if unchanged
        && plain.is_none()
        && saved
            .as_ref()
            .and_then(|s| s.responses.as_ref())
            .is_some_and(|p| p.pricing.is_some())
    {
        let bad = match skipped {
            Some(bad) => bad,
            None => legacy_skips(
                &mut BufReader::with_capacity(READ_BUFFER, archive_decoder(&file, size)?),
                Source::Codex,
                cursor.offset,
            )?
            .ok_or(ScanError::File)?,
        };
        stats.reused_skips |= bad;
        if change::stamp(&file) != before || (!trusted && archive_stamp(&file)? != stamp) {
            return Err(ScanError::File);
        }
        if let Some(mark) = before.as_ref() {
            entry.confirm(mark, digest, &cursor);
        }
        if trusted
            && skipped == Some(false)
            && rollout.untracked()
            && let Some(prior) = saved.as_ref().and_then(|s| s.change.as_deref())
        {
            checks
                .checkpoints
                .remember(file_key, &cursor, digest, prior);
        }
        if (skipped.is_none() || (!trusted && before.is_some()))
            && let Some(mut receipt) = saved
        {
            let mut parser = Parser::new(Source::Codex, "", parser_state(Source::Codex, &cursor));
            parser.set_prefix_skipped(bad);
            receipt.change = before.as_deref().map(change::verified);
            checks.renew(store, file_key, cursor, receipt.save(&parser))?;
        }
        return Ok(());
    }

    rollout.resolve(store, entry, catalog, unchanged, |requested| {
        archive_digest(&file, size, requested)
    })?;
    if let Some(plain) = &plain {
        rollout.use_verified_copy(plain);
    }
    let decoder = archive_decoder(&file, size)?;
    let parser = Parser::new(Source::Codex, &rollout.namespace, None)
        .with_previous_scope(rollout.previous_scope());

    // Keep the archive's batches in one transaction until its final frame is verified.
    let batch = store.begin_batch()?;
    if previous.is_some_and(|prior| prior != digest) {
        batch.invalidate_inference(file_key)?;
    }
    let mut responses = ResponseProof::resume(
        saved.and_then(|receipt| receipt.responses),
        rollout.physical_id().unwrap_or(file_key),
        legacy,
    );
    let upgrade = unchanged && responses.pricing.is_none();
    responses.unverified_history |= cursor.offset != 0 && !unchanged && responses.pricing.is_none();
    responses.start_pricing(true, upgrade.then_some(cursor.offset));
    let mut changes = 0;
    let mut skipped = 0;
    let mut reader = BufReader::with_capacity(READ_BUFFER, decoder);
    let (offset, parser) = scan_lines(
        &mut reader,
        u64::MAX,
        parser,
        0,
        |_, _, _, events, batch_skipped| {
            changes += batch.write_codex_file(
                events,
                file_key,
                &mut responses,
                &mut checks.responses,
                previous.is_some() && !unchanged,
                false,
            )?;
            skipped += batch_skipped;
            progress(stats);
            Ok(())
        },
    )?;
    drop(reader);
    responses.unverified_history |= upgrade && skipped != 0;
    changes += batch.retire_models(file_key, &mut responses, &mut checks.responses)?;
    responses.finish(offset);
    if parser.uses_file_namespace() {
        let fingerprint = rollout.record_archive(&batch, archive_decoder(&file, size)?, offset)?;
        batch.record_rollout(
            file_key,
            &rollout.name,
            true,
            &rollout.identity(fingerprint),
        )?;
    }
    if archive_stamp(&file)? != stamp
        || change::stamp(&file) != before
        || (before.is_none() && Fingerprint::default().through(&mut &file, size)? != digest)
    {
        return Err(ScanError::File);
    }
    let receipt = Verified {
        offset,
        prefix: None,
        archive: Some(digest),
        change: before.as_deref().map(change::verified),
        replay: false,
        responses: Some(responses),
    };
    let cursor = Cursor {
        offset,
        state: receipt.save(&parser),
        guard: complete_guard,
    };
    batch.commit(file_key, &cursor)?;
    checks
        .responses
        .committed(file_key, receipt.responses.as_ref().unwrap());
    if let Some(mark) = &before {
        entry.confirm(mark, digest, &cursor);
    }
    stats.changes += changes;
    stats.skipped += skipped;
    Ok(())
}
