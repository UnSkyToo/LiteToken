//! Incremental rollout reads and atomic cursor checkpoints.
use super::{
    BufReader, Cursor, File, Fingerprint, Parser, PlainGrowth, READ_BUFFER, RolloutCatalog,
    RolloutFile, RolloutKind, RolloutPath, ScanError, Seek, SeekFrom, Source, SourceStats, Store,
    Verified, archive_decoder, archive_digest, archive_info, archive_stamp, change,
    checked_rollout_cursor, claude, complete_line_end, guard, parser_state, rollouts, scan_lines,
    verification,
};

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
    let file = File::open(path)?;
    let stamp = change::stamp(&file);
    let metadata = file.metadata()?;
    let size = metadata.len();
    let created = metadata.created().ok();
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Plain)?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file);
    let mut cursor = store.cursor(file_key)?.unwrap_or_default();
    let verified = if cursor.offset != 0 {
        checked_rollout_cursor(source, &cursor).map_err(|_| ScanError::File)?
    } else {
        None
    };
    let prior_offset = cursor.offset;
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
                let reusable = stamp.as_deref().filter(|_| cursor.offset == size);
                checked_prefix = claude::verify_prefix(&mut reader, &cursor, reusable, stats)?;
                if checked_prefix.is_none() {
                    return Ok(());
                }
            }
            if checked_prefix.is_none_or(|prefix| !rollout.matches_saved_prefix(prefix)) {
                // Stable-only files have no offset keys to retire on correction.
                reuse_stable_scope =
                    !Parser::new(source, "", parser_state(source, &cursor)).uses_file_namespace();
                cursor = Cursor::default();
            } else if cursor.offset == complete_line_end(&mut reader, cursor.offset, size)? {
                if let Some(stamp) = stamp {
                    cursor.guard = change::verified(&stamp);
                    store.begin_batch()?.commit(file_key, &cursor)?;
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
        if !stats.verify_contents
            && cursor.offset == size
            && let (Some(now), Some(prior)) = (&stamp, &saved.change)
            && change::reusable(prior, now)
            && change::stamp(reader.get_ref()) == stamp
        {
            entry.confirm(now, prefix);
            return Ok(());
        }
        let actual = match checks.digest(path, stamp.as_deref(), cursor.offset) {
            Some(value) => value,
            None => Fingerprint::default().through(&mut reader, cursor.offset)?,
        };
        if actual == prefix
            && (!rollout.has_prefix_at(cursor.offset) || rollout.matches_saved_prefix(actual))
        {
            if cursor.offset == size
                && let Some(now) = &stamp
                && change::stamp(reader.get_ref()) == stamp
                && (stats.verify_contents
                    || !saved
                        .change
                        .as_ref()
                        .is_some_and(|s| change::reusable(s, now)))
            {
                let parser = Parser::new(source, "", parser_state(source, &cursor));
                let state = Verified {
                    change: Some(change::verified(now)),
                    ..saved
                }
                .save(&parser);
                entry.confirm(now, actual);
                checks.renew(store, file_key, cursor, state)?;
                return Ok(());
            }
        } else {
            cursor = Cursor::default();
        }
        checked_prefix = Some(actual);
    }
    let complete_size = complete_line_end(&mut reader, cursor.offset, size)?;
    if cursor.offset == complete_size {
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
            PlainGrowth::Unverified => return Ok(()),
        }
    }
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
            stamp,
            complete_size,
            rollout,
            file_key,
        }
        .scan(store, parser, fingerprint, stats, progress);
    }
    let mut saved_offset = cursor.offset;
    let replay = continuing_replay || (prior_offset != 0 && cursor.offset == 0);
    let origin = rollout.physical_id().unwrap_or(file_key);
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
                    if stamp.is_some() && change::stamp(reader.inner.get_ref()) == stamp {
                        change = stamp.as_deref().map(change::verified);
                    } else if Fingerprint::default().through(reader.inner, offset)? != reader.digest
                    {
                        return Err(ScanError::File);
                    }
                }
                let confirmed = change.is_some();
                let cursor = Cursor {
                    offset,
                    state: Verified {
                        offset,
                        prefix: Some(reader.digest),
                        archive: None,
                        change,
                        replay: replay && offset < complete_size,
                    }
                    .save(parser),
                    guard: guard(reader.inner, offset, created)?,
                };
                let batch = store.begin_batch()?;
                if replay && saved_offset == 0 {
                    batch.invalidate_inference(file_key)?;
                }
                let changes = batch.write_codex_file(events, origin, replay)?;
                if let Some(identity) = identity.as_ref() {
                    batch.record_rollout(file_key, &rollout.name, false, identity)?;
                }
                batch.commit(file_key, &cursor)?;
                if confirmed && let Some(mark) = &stamp {
                    entry.confirm(mark, reader.digest);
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
    let mut rollout = RolloutFile::open(store, &file, file_key, path, RolloutKind::Compressed)?;
    let cursor = store.cursor(file_key)?.unwrap_or_default();
    let saved = checked_rollout_cursor(Source::Codex, &cursor).map_err(|_| ScanError::File)?;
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
    if unchanged && plain.is_none() {
        if change::stamp(&file) != before || (!trusted && archive_stamp(&file)? != stamp) {
            return Err(ScanError::File);
        }
        if let Some(mark) = before.as_ref() {
            entry.confirm(mark, digest);
        }
        if !trusted && let (Some(mut receipt), Some(mark)) = (saved, before.as_deref()) {
            let parser = Parser::new(Source::Codex, "", parser_state(Source::Codex, &cursor));
            receipt.change = Some(change::verified(mark));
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
                rollout.physical_id().unwrap_or(file_key),
                previous.is_some() && !unchanged,
            )?;
            skipped += batch_skipped;
            progress(stats);
            Ok(())
        },
    )?;
    drop(reader);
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
    let cursor = Cursor {
        offset,
        state: Verified {
            offset,
            prefix: None,
            archive: Some(digest),
            change: before.as_deref().map(change::verified),
            replay: false,
        }
        .save(&parser),
        guard: complete_guard,
    };
    batch.commit(file_key, &cursor)?;
    if let Some(mark) = &before {
        entry.confirm(mark, digest);
    }
    stats.changes += changes;
    stats.skipped += skipped;
    Ok(())
}
