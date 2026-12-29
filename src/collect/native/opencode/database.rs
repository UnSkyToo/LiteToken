//! Read both database layouts from a single snapshot and verify reusable rows.
#[cfg(test)]
use super::metrics;
use super::{
    Attribution, BATCH_BYTES, BATCH_EVENTS, BufReader, Connection, Cursor, File, IngestEvent,
    MAX_INSPECTION_BYTES, MAX_MESSAGE_BYTES, Message, Messages, ParseError, Path, Read, ScanError,
    Seek, Source, SourceStats, Tokens, UsageEvent, WalWatch, database_stamp, file_key,
    non_usage_message, open_database, table, version, wal,
};
use crate::collect::native::{MAX_BLOCKS, MessageProof};
use siphasher::sip128::{Hasher128, SipHasher24};
use std::hash::{Hash, Hasher};

// octet_length reads the column size without materializing a long text value.
// Only expose a blob locator for ordinary rowid tables with an unshadowed alias.
fn v1_query(db: &Connection) -> String {
    let has_rowid = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main'
           AND name='message' AND type='table' AND wr=0)
           AND NOT EXISTS(SELECT 1 FROM pragma_table_xinfo('message') WHERE name='_rowid_' COLLATE NOCASE)",
        [], |row| row.get(0),
    ).unwrap_or(false);
    let locator = if has_rowid {
        "CASE WHEN octet_length(data)>?1 AND typeof(data)='text' THEN _rowid_ END"
    } else {
        "NULL"
    };
    format!(
        "SELECT id, session_id, time_created, time_updated, NULL AS kind,
        CASE WHEN octet_length(data)<=?1 THEN data END AS body, 1 AS layout,
        {locator} AS oversized_row FROM message"
    )
}

const V2: &str = "SELECT id, session_id, time_created, time_updated, type AS kind,
    CASE WHEN octet_length(data)<=?1 THEN data END AS body, 2 AS layout, NULL AS oversized_row
    FROM session_message WHERE type IN ('assistant','compaction')";

// Only a completely parsed, non-billable user message can authorize reuse.
// A WAL snapshot can change without changing the source timestamps, so
// always check the actual bytes, including the middle of very large rows.
fn verified_non_usage(
    mut blob: rusqlite::blob::Blob<'_>,
    proof: &mut MessageProof,
    prior: Option<&MessageProof>,
) -> bool {
    let length = blob.len() as u64;
    if length > MAX_INSPECTION_BYTES {
        return false;
    }
    let digest = if proof.blocks.len() < MAX_BLOCKS {
        let mut hash = SipHasher24::new();
        hash.write(b"opencode-non-usage");
        let mut buf = [0; crate::collect::READ_BUFFER];
        loop {
            match blob.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hash.write(&buf[..n]),
                Err(_) => return false,
            }
        }
        let digest = format!("{:032x}", hash.finish128().as_u128());
        if prior.and_then(|p| p.blocks.get(proof.blocks.len())) == Some(&digest) {
            proof.blocks.push(digest);
            return true;
        }
        if blob.rewind().is_err() {
            return false;
        }
        Some(digest)
    } else {
        None
    };
    if !non_usage_message(
        BufReader::with_capacity(crate::collect::READ_BUFFER, blob),
        length,
    ) {
        return false;
    }
    if let Some(digest) = digest {
        proof.blocks.push(digest);
    }
    true
}

// A database stamp includes changes to titles and unrelated tables. Check
// ordered blocks from the same read snapshot, including *all* bytes used by
// the parser. time_updated is not a reliable revision or high-water mark.
#[derive(Hash)]
struct Input {
    id: String,
    session: String,
    created: i64,
    updated: i64,
    kind: Option<String>,
    data: String,
}

impl Input {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            session: row.get(1)?,
            created: row.get(2)?,
            updated: row.get(3)?,
            kind: row.get(4)?,
            data: row.get(5)?,
        })
    }

    fn parse(&self) -> Result<Option<(IngestEvent, u8)>, ParseError> {
        let value: Message<'_> = serde_json::from_str(&self.data).map_err(|_| ParseError::Json)?;
        let Some(event) = value.event(
            self.kind.as_deref(),
            &self.session,
            &self.id,
            self.created,
            self.updated,
            true,
        )?
        else {
            return Ok(None);
        };
        let mut record = IngestEvent::from(event);
        let layout = if self.kind.is_none() {
            record.attribution =
                value.v1_attribution(self.data.as_bytes(), &self.session, &self.id);
            1
        } else {
            record.attribution = Attribution::session(Source::OpenCode, &self.session);
            2
        };
        Ok(Some((record, layout)))
    }
}

fn stable_order(db: &Connection, table: &str) -> bool {
    db.query_row("SELECT count(*)=1 AND min(name)='id' AND min(type)='TEXT' FROM pragma_table_info(?1) WHERE pk>0",[table],|r|r.get(0)).unwrap_or(false)
}

fn marker(path: &Path) -> Option<String> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    // A file marker cannot prove the committed end of a live WAL.
    if Path::new(&wal).try_exists().ok()? {
        return None;
    }
    crate::collect::change::stamp(&File::open(path).ok()?)
}

pub(super) fn scan_database(
    path: &Path,
    saved: Option<&Cursor>,
    stats: &mut SourceStats,
    watch: &mut Option<WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
    mut flush: impl FnMut(&Cursor, &mut Messages) -> Result<usize, ScanError>,
) -> Result<(), ScanError> {
    let stamp = database_stamp(path)?;
    let key = file_key(Source::OpenCode, path);
    let identity = wal::identity(path);
    if let Some(mut old) = watch.take()
        && !stats.verify_contents
        && old.key == key
        && let Some(saved) = saved
        && saved.guard == old.guard
        && let Some(id) = identity.as_ref()
        && old.reusable(path, &stamp, id)
        && wal::identity(path) == identity
    {
        if stamp != saved.guard {
            let cursor = Cursor {
                guard: stamp.clone(),
                ..saved.clone()
            };
            stats.changes += flush(&cursor, &mut Vec::new())?;
        }
        old.guard = stamp;
        old.identity = identity.unwrap();
        *watch = Some(old);
        return Ok(());
    }
    let before = marker(path);
    let prior = saved
        .filter(|cursor| !stats.verify_contents && cursor.guard.starts_with("sqlite:"))
        .and_then(MessageProof::read);
    if !stats.verify_contents
        && saved.as_ref().is_some_and(|c| c.guard == stamp)
        && let (Some(saved), Some(mark)) = (
            prior.as_ref().and_then(|p| p.change.as_deref()),
            before.as_deref(),
        )
        && crate::collect::change::reusable(saved, mark)
        && marker(path) == before
    {
        return Ok(());
    }
    let source_error = |_| ScanError::File;
    #[cfg(test)]
    metrics::STREAMS.set(metrics::STREAMS.get() + 1);
    let boundary = identity.as_ref().and_then(|_| wal::Boundary::read(path));
    let connection = open_database(path, None).map_err(source_error)?;
    let layouts = (
        table(&connection, "message").map_err(source_error)?,
        table(&connection, "session_message").map_err(source_error)?,
    );
    let snapshot = identity.as_ref().and_then(|_| version(&connection));
    let selective = (!layouts.0 || stable_order(&connection, "message"))
        && (!layouts.1 || stable_order(&connection, "session_message"));
    let query = match layouts {
        (true, true) => {
            format!(
                "{} UNION ALL {V2} ORDER BY id, session_id, layout DESC",
                v1_query(&connection)
            )
        }
        (true, false) => format!("{} ORDER BY id", v1_query(&connection)),
        (false, true) => format!("{V2} ORDER BY id"),
        (false, false) => return Err(ScanError::File),
    };
    // The source database already supplies a consistent read transaction.
    // Keep committing independent chunks during a long-running live import.
    let mut events = Vec::with_capacity(BATCH_EVENTS);
    let mut pending: Option<(IngestEvent, u8)> = None;
    let mut buffered_bytes = 0;
    let mut proof = MessageProof::default();
    let skipped_before = stats.skipped;
    {
        let mut statement = connection.prepare(&query).map_err(source_error)?;
        let mut rows = statement
            .query([MAX_MESSAGE_BYTES as i64])
            .map_err(source_error)?;
        let mut block: Vec<Input> = Vec::with_capacity(257);
        let mut carry = None;
        loop {
            let mut bytes = 0;
            loop {
                let full = block.len() >= 256 || bytes >= BATCH_BYTES as usize;
                if full && !(selective && layouts == (true, true)) {
                    break;
                }
                let item = if let Some(next) = carry.take() {
                    next
                } else {
                    let Some(row) = rows.next().map_err(source_error)? else {
                        break;
                    };
                    let Ok(item) = Input::read(row) else {
                        if let Ok(rowid) = row.get::<_, i64>(7)
                            && let Ok(blob) =
                                connection.blob_open("main", "message", "data", rowid, true)
                            && verified_non_usage(blob, &mut proof, prior.as_ref())
                        {
                            continue;
                        }
                        stats.skipped += 1;
                        continue;
                    };
                    item
                };
                // Never split a V1/V2 pair between a skipped block and
                // one being replayed. Both layouts have unique text IDs.
                if full
                    && !block
                        .last()
                        .is_some_and(|prev| prev.id == item.id && prev.session == item.session)
                {
                    carry = Some(item);
                    break;
                }
                bytes += item.id.len()
                    + item.session.len()
                    + item.data.len()
                    + item.kind.as_ref().map_or(0, String::len);
                block.push(item);
            }
            if block.is_empty() {
                break;
            }
            let tracked = selective && proof.blocks.len() < MAX_BLOCKS;
            if tracked {
                let mut hash = SipHasher24::new();
                layouts.hash(&mut hash);
                block.hash(&mut hash);
                let digest = format!("{:032x}", hash.finish128().as_u128());
                let unchanged = prior
                    .as_ref()
                    .and_then(|p| p.blocks.get(proof.blocks.len()))
                    == Some(&digest);
                proof.blocks.push(digest);
                if unchanged {
                    block.clear();
                    progress(stats);
                    continue;
                }
            }
            for item in block.drain(..) {
                #[cfg(test)]
                metrics::PARSED.set(metrics::PARSED.get() + 1);
                let Ok(parsed) = item.parse() else {
                    if tracked && let Some(key) = proof.blocks.last_mut() {
                        key.clear();
                    }
                    stats.skipped += 1;
                    continue;
                };
                if let Some((record, layout)) = parsed {
                    if let Some((prior, prior_layout)) = &mut pending
                        && prior.event.key == record.event.key
                    {
                        if record.event.revision > prior.event.revision {
                            *prior_layout = layout;
                        }
                        merge_layouts(&mut prior.event, record.event);
                        prior.attribution.merge(record.attribution);
                        continue;
                    }
                    if let Some(ready) = pending.replace((record, layout)) {
                        buffered_bytes += ready.0.event.key.len()
                            + ready.0.event.model.as_ref().map_or(0, String::len);
                        events.push(ready);
                        if events.len() >= BATCH_EVENTS || buffered_bytes >= BATCH_BYTES as usize {
                            stats.changes += flush(&Cursor::default(), &mut events)?;
                            events.clear();
                            buffered_bytes = 0;
                            progress(stats);
                        }
                    }
                }
            }
        }
    }
    let kv = wal::KvProof::capture(&connection, path, boundary);
    connection.execute_batch("COMMIT").map_err(source_error)?;
    if let Some(ready) = pending {
        events.push(ready);
    }
    let cursor = if database_stamp(path)? == stamp {
        proof.change = before
            .filter(|_| stats.skipped == skipped_before)
            .filter(|s| marker(path).as_ref() == Some(s))
            .map(|s| crate::collect::change::verified(&s));
        Some(Cursor {
            offset: 0,
            state: proof.save()?,
            guard: stamp,
        })
    } else {
        None
    };
    if !events.is_empty() || (cursor.is_some() && saved != cursor.as_ref()) {
        stats.changes += flush(cursor.as_ref().unwrap_or(&Cursor::default()), &mut events)?;
        progress(stats);
    }
    if let Some(cursor) = cursor
        && stats.skipped == skipped_before
        && connection.is_shared()
        && connection.is_autocommit()
        && let (Some(identity), Some(snapshot)) = (identity, snapshot)
        && version(&connection) == Some(snapshot)
        && wal::identity(path).as_ref() == Some(&identity)
    {
        let _ = connection.release_memory();
        *watch = Some(WalWatch {
            db: connection,
            key,
            identity,
            guard: cursor.guard,
            kv,
            version: snapshot,
        });
    }
    Ok(())
}

// V2 sorts first for ties. Rank complete messages by the same revision
// used across scans, which includes completion as well as time_updated.
fn merge_layouts(best: &mut UsageEvent, other: UsageEvent) {
    let counts = |tokens: Tokens| Tokens {
        cache_read: Some(tokens.cache_read.unwrap_or(0)),
        ..tokens
    };
    if other.revision > best.revision {
        *best = other;
    } else if other.revision == best.revision
        && other.timestamp == best.timestamp
        && counts(other.tokens) == counts(best.tokens)
    {
        best.tokens.cache_read = best.tokens.cache_read.or(other.tokens.cache_read);
        best.recorded_cost = best.recorded_cost.or(other.recorded_cost);
    }
}
