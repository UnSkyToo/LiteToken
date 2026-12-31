//! A file timestamp says when to look, never which message to publish.
use rusqlite::{OptionalExtension, Row, params};

use crate::adapters::opencode::{Observation, Observations, Provenance, ZeroRoute};
use crate::domain::{Cursor, Source, UsageEvent};
use crate::ingestion::cursor::{
    MAX_OBSERVATIONS, MessageOrigins, MessageProof, PackedOrigins, PackedRoutes, ReplicaIndexes,
};
use crate::store::{
    Store, UsageBatch, encode_count, rollouts::read_rollout_event, write::EventWriter,
};
use siphasher::sip128::{Hasher128, SipHasher24};
use std::collections::HashMap;
use std::hash::Hash;

impl Store {
    pub(in crate::store) fn valid_opencode_origins(
        db: &rusqlite::Connection,
        key: &str,
        cursor: &Cursor,
    ) -> rusqlite::Result<bool> {
        if let Some(packed) = MessageOrigins::read(cursor).and_then(|o| o.packed) {
            return Ok(unpack(db, key, &packed)?.is_some());
        }
        Ok(true)
    }

    pub(crate) fn opencode_conflicts(&self) -> rusqlite::Result<u64> {
        self.connection
            .query_row("SELECT count(*) FROM opencode_conflicts", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|n| n as u64)
    }
}

fn read(row: &Row<'_>) -> rusqlite::Result<UsageEvent> {
    let mut event = read_rollout_event(Source::OpenCode, row)?;
    event.recorded_cost = row
        .get::<_, Option<String>>(9)?
        .map(|cost| cost.parse().map_err(|_| rusqlite::Error::InvalidQuery))
        .transpose()?;
    event.revision = row.get(10)?;
    Ok(event)
}

// Dense checkpoints are indexed by committed observation order, never by
// source row number. A rewritten, removed or inserted row invalidates the
// mapping unless the count and digest of the entire ordered stream agree.
fn ordered(
    db: &rusqlite::Connection,
    key: &str,
    mut visit: impl FnMut(usize, &UsageEvent, u8) -> Option<Provenance>,
) -> rusqlite::Result<Option<(usize, String)>> {
    let mut stmt = db.prepare_cached(
        "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
        cache_read_tokens,cache_write_tokens,NULL,recorded_cost_units,source_revision,layout
        FROM opencode_observations WHERE origin=?1 ORDER BY event_key",
    )?;
    let mut rows = stmt.query([key])?;
    let mut hash = SipHasher24::new();
    key.hash(&mut hash);
    let mut n = 0;
    while let Some(row) = rows.next()? {
        if n == MAX_OBSERVATIONS {
            return Ok(None);
        }
        let event = read(row)?;
        let layout = row.get(11)?;
        let Some(code) = visit(n, &event, layout) else {
            return Ok(None);
        };
        // Preserve the legacy two-field Provenance hash for all readers.
        (&event, layout, code.reference, &code.secondary).hash(&mut hash);
        n += 1;
    }
    Ok(Some((n, format!("{:032x}", hash.finish128().as_u128()))))
}

fn pack(
    db: &rusqlite::Connection,
    key: &str,
    origins: &MessageOrigins,
) -> rusqlite::Result<Option<PackedOrigins>> {
    let mut codes = Vec::new();
    let mut routes = Vec::new();
    let mut unchecked = Vec::new();
    let mut dictionary = HashMap::new();
    let mut names = Vec::new();
    let Some((count, digest)) = ordered(db, key, |_, event, layout| {
        let provenance = origins.lookup(event, layout);
        if origins.tracks_replay() {
            unchecked.push(u8::from(!origins.checked(event, layout)));
        }
        let index = provenance.secondary.clone().map_or(0, |name| {
            *dictionary.entry(name.clone()).or_insert_with(|| {
                names.push(name);
                names.len() as u32
            })
        });
        routes.push(match provenance.zero_route {
            ZeroRoute::Unspecified => 0,
            ZeroRoute::Foreign => 1,
            ZeroRoute::Free => 2,
            ZeroRoute::Compatible => 3,
        });
        let code = index * 2 + u32::from(provenance.reference);
        codes.extend_from_slice(&code.to_le_bytes());
        Some(provenance)
    })?
    else {
        return Ok(None);
    };
    if count == 0 {
        return Ok(None);
    }
    let codes = zstd::bulk::compress(&codes, 1)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    Ok(Some(PackedOrigins {
        unchecked: PackedRoutes::encode(&digest, &unchecked)
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
        routes: PackedRoutes::encode(&digest, &routes)
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
        count,
        digest,
        names,
        codes,
    }))
}

fn unpack(
    db: &rusqlite::Connection,
    key: &str,
    packed: &PackedOrigins,
) -> rusqlite::Result<Option<MessageOrigins>> {
    let Some(data) = packed.decode() else {
        return Ok(None);
    };
    let mut origins = MessageOrigins::default();
    let unchecked = if let Some(mask) = &packed.unchecked {
        let Some(flags) = mask.decode(&packed.digest, packed.count) else {
            return Ok(None);
        };
        origins.require_replay();
        Some(flags)
    } else {
        None
    };
    let routes = match &packed.routes {
        None => None,
        Some(index) => match index.decode(&packed.digest, packed.count) {
            Some(flags) => Some(flags),
            None => return Ok(None),
        },
    };
    let result = ordered(db, key, |n, event, layout| {
        let code = u32::from_le_bytes(data.get(4 * n..4 * n + 4)?.try_into().ok()?);
        let id = (code >> 1) as usize;
        let source = Provenance {
            zero_route: match routes.as_ref().map_or(0, |r| r[n]) {
                0 => ZeroRoute::Unspecified,
                1 => ZeroRoute::Foreign,
                2 => ZeroRoute::Free,
                3 => ZeroRoute::Compatible,
                _ => return None,
            },
            reference: code & 1 != 0,
            secondary: id.checked_sub(1).map(|index| packed.names[index].clone()),
        };
        if unchecked.as_ref().is_none_or(|flags| flags[n] == 0) {
            origins.record(event, layout, &source);
        }
        Some(source)
    })?;
    Ok(result
        .filter(|(count, digest)| *count == packed.count && *digest == packed.digest)
        .map(|_| origins))
}

impl UsageBatch<'_> {
    // A changed amount or revision also changes the observation digest.
    // Rebuild from the rows that actually survived this scan, including
    // untouched history. Keep the previous index intact on partial commits.
    pub(crate) fn compact_opencode_models(
        &self,
        key: &str,
        indexes: &mut ReplicaIndexes,
    ) -> rusqlite::Result<()> {
        let Some(current) = indexes
            .current
            .as_ref()
            .filter(|index| index.secondary_limited)
        else {
            return Ok(());
        };
        let mut retained = MessageOrigins::default();
        if current.tracks_replay() {
            retained.require_replay();
        }
        if ordered(&self.0, key, |_, event, layout| {
            let evidence = current.lookup(event, layout);
            if current.checked(event, layout) {
                retained.record(event, layout, &evidence);
            }
            Some(evidence)
        })?
        .is_some()
        {
            retained.limited |= current.limited;
            retained.routes_verified = current.routes_verified;
            indexes.current = Some(retained);
        }
        Ok(())
    }

    pub(crate) fn opencode_origins(&self, key: &str) -> rusqlite::Result<Option<MessageOrigins>> {
        let cursor = self
            .0
            .prepare_cached("SELECT byte_offset,state,guard FROM sync_cursors WHERE cursor_key=?1")?
            .query_row([key], |row| {
                Ok(Cursor {
                    offset: row.get::<_, i64>(0)? as u64,
                    state: row.get(1)?,
                    guard: row.get(2)?,
                })
            })
            .optional()?;
        let Some(mut origins) = cursor.as_ref().and_then(MessageOrigins::read) else {
            return Ok(None);
        };
        if let Some(packed) = origins.packed.take() {
            return Ok(unpack(&self.0, key, &packed)?.map(|mut saved| {
                saved.routes_verified = origins.routes_verified;
                saved.limited = origins.limited;
                saved.secondary_limited |= origins.secondary_limited;
                saved
            }));
        }
        Ok(Some(origins))
    }

    pub(crate) fn commit_opencode(
        self,
        key: &str,
        cursor: &Cursor,
        indexes: &mut ReplicaIndexes,
    ) -> rusqlite::Result<()> {
        self.commit_opencode_if(key, cursor, indexes, || true)
            .map(|_| ())
    }

    fn initial_origins(&self, key: &str, sqlite: bool) -> rusqlite::Result<(MessageOrigins, bool)> {
        if let Some(prior) = self.opencode_origins(key)?.filter(|index| !index.limited) {
            let verified = prior.routes_verified;
            return Ok((prior, verified));
        }
        let mut index = MessageOrigins::default();
        // Check before the first write. A legacy file may still exist but
        // contain none of the previously imported rows. Never grant its
        // receipt to rows that were deleted, skipped or superseded.
        if sqlite
            && self.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM opencode_observations WHERE origin=?1)",
                [key],
                |row| row.get::<_, bool>(0),
            )?
        {
            index.require_replay();
        }
        Ok((index, false))
    }

    pub(crate) fn commit_opencode_if(
        self,
        key: &str,
        cursor: &Cursor,
        indexes: &mut ReplicaIndexes,
        current: impl FnOnce() -> bool,
    ) -> rusqlite::Result<bool> {
        let partial = cursor.guard.is_empty();
        if partial
            && indexes
                .current
                .as_ref()
                .is_none_or(MessageOrigins::is_empty)
        {
            return self.commit_if(key, cursor, current);
        }
        // Both an intermediate flush and a changed final stamp need to
        // retain the evidence belonging to the newly committed rows. Never
        // retain the old snapshot's reusable content proof in either case.
        let mut proof = if partial {
            MessageProof::default()
        } else {
            MessageProof::read(cursor).ok_or(rusqlite::Error::InvalidQuery)?
        };
        // A source can become empty. Its historical rows remain live.
        if indexes.current.is_none() {
            indexes.current = Some(self.initial_origins(key, true)?.0);
        }
        indexes.current.as_mut().unwrap().routes_verified = true;
        let origins = indexes.current.as_ref().unwrap();
        if origins.needs_packing() {
            let mut dense = MessageOrigins::default();
            dense.packed = pack(&self.0, key, origins)?;
            dense.limited = origins.limited || dense.packed.is_none();
            dense.routes_verified = origins.routes_verified;
            dense.secondary_limited = origins.secondary_limited;
            proof.origins = Some(dense);
        } else {
            proof.origins = indexes.current.take();
        }
        let state = proof
            .save()
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        if indexes.current.is_none() {
            indexes.current = proof.origins.take();
        }
        self.commit_if(
            key,
            &Cursor {
                state,
                guard: if partial {
                    MessageProof::PARTIAL.into()
                } else {
                    cursor.guard.clone()
                },
                offset: 0,
            },
            current,
        )
    }

    pub(crate) fn write_opencode(
        &self,
        origin: &str,
        records: &[Observation],
        indexes: &mut ReplicaIndexes,
    ) -> rusqlite::Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        if indexes.current.is_none() {
            let (current, verified) = self.initial_origins(origin, records[0].layout != 0)?;
            indexes.verified = verified;
            indexes.current = Some(current);
        }
        let current = indexes.current.as_mut().unwrap();
        let mut writer = EventWriter::new(&self.0)?;
        let mut live = self.0.prepare_cached(
            "SELECT source_revision FROM usage_events WHERE source='opencode' AND event_key=?1",
        )?;
        let mut save = self.0.prepare_cached(
            "INSERT INTO opencode_observations VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT(event_key,origin) DO UPDATE SET
                source_revision=?3, layout=?4, timestamp=?5, model=?6, input_tokens=?7,
                output_tokens=?8, total_tokens=?9, cache_read_tokens=?10,
                cache_write_tokens=?11, recorded_cost_units=?12
             WHERE ?3>=source_revision AND (source_revision,layout,timestamp,model,input_tokens,
                output_tokens,total_tokens,cache_read_tokens,cache_write_tokens,recorded_cost_units)
                IS NOT (?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        let mut peers = self.0.prepare_cached(
            "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                    cache_read_tokens,cache_write_tokens,NULL,recorded_cost_units,source_revision,layout,origin
             FROM opencode_observations WHERE event_key=?1 AND source_revision=?2 AND origin<>?3")?;
        // Reuse verified peer indexes across streaming and staged batches.
        let cache = &mut indexes.peers;
        let mut observation = |row: &Row<'_>| -> rusqlite::Result<Observation> {
            let event = read(row)?;
            let layout = row.get(11)?;
            let key: String = row.get(12)?;
            if cache.len() >= 4 && !cache.contains_key(&key) {
                cache.clear();
            }
            let origins = match cache.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let origins = self.opencode_origins(entry.key())?;
                    entry.insert(origins)
                }
            };
            let provenance = origins
                .as_ref()
                .map(|index| index.lookup(&event, layout))
                .unwrap_or_default();
            Ok(Observation {
                rank_only_cost: false,
                unverified_model: origins
                    .as_ref()
                    .is_none_or(|index| index.limited || !index.checked(&event, layout))
                    && !provenance.reference,
                provenance,
                event,
                layout,
                attribution: Default::default(),
            })
        };
        let mut changes = 0;
        for item in records {
            let e = &item.event;
            let previous: Option<i64> =
                live.query_row([&e.key], |r| r.get(0)).optional()?.flatten();
            if item.attribution.session.is_some() {
                self.merge_attribution(Source::OpenCode, &e.key, &item.attribution)?;
            }
            if previous > e.revision {
                continue;
            }
            let tokens = e.tokens;
            let saved = save.execute(params![
                e.key,
                origin,
                e.revision,
                item.layout,
                e.timestamp,
                e.model,
                encode_count(tokens.input),
                encode_count(tokens.output),
                encode_count(tokens.total),
                encode_count(tokens.cache_read),
                encode_count(tokens.cache_write),
                e.recorded_cost.map(|n| n.to_string())
            ])?;
            // Identical stored values can have changed provenance (e.g.
            // an explicit Luna ID replacing a provider-only fallback).
            if saved == 0
                && !(item.layout == 2 && e.recorded_cost.is_some())
                && indexes.verified
                && current.checked(e, item.layout)
                && current.lookup(e, item.layout) == item.provenance
            {
                continue;
            }
            current.record(e, item.layout, &item.provenance);
            let mut incoming = item.clone();
            incoming.provenance = current.lookup(e, item.layout);
            incoming.unverified_model = current.limited && !incoming.provenance.reference;
            let mut rows = peers.query(params![e.key, e.revision, origin])?;
            let mut candidates = Observations::new(incoming.clone());
            while let Some(row) = rows.next()? {
                candidates.observe(observation(row)?);
            }
            drop(rows);
            if candidates.needs_recheck() {
                candidates.corroborate(&incoming);
                let mut rows = peers.query(params![e.key, e.revision, origin])?;
                while let Some(row) = rows.next()? {
                    candidates.corroborate(&observation(row)?);
                }
            }
            let published = if candidates.needs_published_fields() && previous == e.revision {
                self.0.prepare_cached(
                    "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                     cache_read_tokens,cache_write_tokens,cache_write_extended_tokens,recorded_cost_units,source_revision
                     FROM usage_events WHERE source='opencode' AND event_key=?1"
                )?.query_row([&e.key], read).optional()?
            } else {
                None
            };
            let (winner, conflict) = candidates.finish(published.as_ref());
            if conflict {
                self.0
                    .prepare_cached("INSERT OR IGNORE INTO opencode_conflicts VALUES (?1)")?
                    .execute([&e.key])?;
            } else {
                self.0
                    .prepare_cached("DELETE FROM opencode_conflicts WHERE event_key=?1")?
                    .execute([&e.key])?;
            }
            changes += writer.save_projection(&winner, true)?;
        }
        Ok(changes)
    }
}
