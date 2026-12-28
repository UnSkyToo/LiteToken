//! Stream session partitions in a single snapshot for short ranges. For
//! large clean ranges, readers of the same usage generation can decode
//! disjoint UTC hours concurrently. Only the caller owns groups and ranks.
use super::{Analysis, Groups, MAX_RANGES, Outcome, Scan, read, rollups};
use crate::domain::Totals;
use chrono::Local;
use rusqlite::{Connection, OptionalExtension, Result};
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

#[cfg(test)]
mod tests;

const MAX_READERS: usize = 4;
const BATCH_SIZE: usize = 256;
const MAX_KEY_BYTES: usize = 32 * 1024;

// A batch shares one string buffer instead of allocating two strings per row.
// None and an empty range represent different buckets (unknown/conflict).
struct Part<T> {
    source: T,
    session: Option<T>,
    first: i64,
    last: i64,
    totals: Totals,
}

struct Batch {
    keys: String,
    parts: Vec<Part<Range<usize>>>,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            keys: String::with_capacity(BATCH_SIZE * 40),
            parts: Vec::with_capacity(BATCH_SIZE),
        }
    }
}

impl Batch {
    fn push(&mut self, row: Part<&str>) {
        let mut store = |key: &str| {
            let start = self.keys.len();
            self.keys.push_str(key);
            start..self.keys.len()
        };
        self.parts.push(Part {
            source: store(row.source),
            session: row.session.map(store),
            first: row.first,
            last: row.last,
            totals: row.totals,
        });
    }

    fn merge(self, add: &mut impl FnMut(Part<&str>) -> Result<()>) -> Result<()> {
        for part in self.parts {
            add(Part {
                source: &self.keys[part.source],
                session: part.session.map(|key| &self.keys[key]),
                first: part.first,
                last: part.last,
                totals: part.totals,
            })?;
        }
        Ok(())
    }
}

// Avoid the cost of opening more connections for small or in-memory lists.
// Check the threshold with a bounded index walk, not a full COUNT(*).
fn split_hours(db: &Connection, hours: [i64; 2]) -> Result<Vec<[i64; 2]>> {
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .saturating_sub(1)
        .min(MAX_READERS);
    if workers < 2 || !db.is_readonly(rusqlite::MAIN_DB)? {
        return Ok(Vec::new());
    }
    let mut probe = db.prepare_cached(
        "SELECT (SELECT min(hour) FROM report_hourly WHERE hour BETWEEN ?1 AND ?2),
                (SELECT max(hour) FROM report_hourly WHERE hour BETWEEN ?1 AND ?2)
          WHERE EXISTS(SELECT 1 FROM report_hourly WHERE hour BETWEEN ?1 AND ?2 LIMIT 1 OFFSET 65535)"
    )?;
    let bounds: Option<(i64, i64)> = probe
        .query_row(hours, |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((lo, hi)) = bounds else {
        return Ok(Vec::new());
    };
    let span = i128::from(hi) - i128::from(lo) + 1;
    if span < workers as i128 {
        return Ok(Vec::new());
    }
    let boundary = |i: usize| i128::from(lo) + i as i128 * span / workers as i128;
    Ok((0..workers)
        .map(|i| [boundary(i) as i64, (boundary(i + 1) - 1) as i64])
        .collect())
}

impl Scan<'_> {
    pub(super) fn sessions(
        &self,
        db: &Connection,
        result: &mut Analysis,
        groups: &mut Groups,
        raw: BTreeSet<i64>,
        hours: [i64; 2],
        should_yield: &mut impl FnMut() -> bool,
    ) -> Result<Outcome> {
        let mut add = |part: Part<&str>| {
            let entry = groups.entry(db, &mut result.rows, part.session, part.source)?;
            entry.include(part.source, part.first, &part.totals);
            entry.last = Some(entry.last.unwrap_or(part.last).max(part.last));
            Ok(())
        };
        if raw.is_empty()
            && let Some(path) = db.path().filter(|p| !p.is_empty())
        {
            let ranges = split_hours(db, hours)?;
            if !ranges.is_empty() {
                return self.parallel_sessions(path, &ranges, &mut add, should_yield);
            }
        }
        self.session_parts(db, raw, hours, should_yield, |part| {
            add(part)?;
            Ok(true)
        })
    }

    fn parallel_sessions(
        &self,
        path: &str,
        ranges: &[[i64; 2]],
        add: &mut impl FnMut(Part<&str>) -> Result<()>,
        should_yield: &mut impl FnMut() -> bool,
    ) -> Result<Outcome> {
        let stop = &AtomicBool::new(false);
        thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel::<Batch>(2);
            let mut jobs = Vec::with_capacity(ranges.len());
            for &range in ranges {
                let send = tx.clone();
                match thread::Builder::new()
                    .name("litetoken-sessions".into())
                    .spawn_scoped(scope, move || {
                        let result = self.read_sessions(path, range, &send, stop);
                        if !matches!(result, Ok(Outcome::Complete(_))) {
                            stop.store(true, Ordering::Relaxed);
                        }
                        result
                    }) {
                    Ok(job) => jobs.push(job),
                    Err(_) => {
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
            drop(tx);
            // Incoming batches only contribute exact sums, min/max timestamps
            // and source agreement. Ranking still uses the final full keys.
            loop {
                let received = rx.recv_timeout(Duration::from_millis(8));
                if should_yield() {
                    stop.store(true, Ordering::Relaxed);
                    return Ok(Outcome::Cancelled);
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match received {
                    Ok(batch) => batch.merge(add)?,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            // Unblock senders before joining if any worker failed.
            drop(rx);
            let mut raw = BTreeSet::new();
            for job in jobs {
                if let Ok(Ok(Outcome::Complete(hours))) = job.join() {
                    raw.extend(hours);
                } else {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            // The caller discards the entire prefix (including temporary
            // tables) before falling back to events in its original snapshot.
            if stop.load(Ordering::Relaxed) || raw.len() > MAX_RANGES {
                Ok(Outcome::Events)
            } else {
                Ok(Outcome::Complete(raw))
            }
        })
    }

    fn read_sessions(
        &self,
        path: &str,
        hours: [i64; 2],
        send: &SyncSender<Batch>,
        stop: &AtomicBool,
    ) -> Result<Outcome> {
        let db = read::open_read_only(std::path::Path::new(path))?;
        db.busy_timeout(Duration::ZERO)?;
        db.pragma_update(None, "cache_size", -128)?;
        let tx = db.unchecked_transaction()?;
        // Events and attribution links advance the generation transactionally.
        // Maintenance alone can change availability but not the usage totals.
        if read::snapshot_version(&tx, self.version.review_luna)? != self.version
            || !rollups::current(&tx)?
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM report_dirty WHERE hour BETWEEN ?1 AND ?2)",
                hours,
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(Outcome::Events);
        }
        crate::store::schema::require_layout(&tx)?;
        let mut batch = Batch::default();
        let result = self.session_parts(
            &tx,
            BTreeSet::new(),
            hours,
            &mut || stop.load(Ordering::Relaxed),
            |part| {
                batch.push(part);
                Ok(
                    (batch.parts.len() < BATCH_SIZE && batch.keys.len() < MAX_KEY_BYTES)
                        || send.send(std::mem::take(&mut batch)).is_ok(),
                )
            },
        )?;
        if !batch.parts.is_empty() && send.send(batch).is_err() {
            return Ok(Outcome::Cancelled);
        }
        Ok(result)
    }

    // Top-level sessions don't need directory evidence. The two primary keys
    // have the same ordering after stripping price and sample bits. An owner
    // can supply several adjacent rows (including the two review policies).
    fn session_parts(
        &self,
        db: &Connection,
        mut raw: BTreeSet<i64>,
        hours: [i64; 2],
        should_yield: &mut impl FnMut() -> bool,
        mut emit: impl FnMut(Part<&str>) -> Result<bool>,
    ) -> Result<Outcome> {
        let mut usage = db.prepare_cached(
            "SELECT * FROM report_hourly WHERE hour BETWEEN ?1 AND ?2
             ORDER BY hour,source,model,basis",
        )?;
        let mut partitions = db.prepare_cached(
            "SELECT hour,source,model,part,first,last,session_key,
                    mixed_session OR (linked<>0 AND linked<>events)
             FROM report_owners WHERE hour BETWEEN ?1 AND ?2
             ORDER BY hour,source,model,part",
        )?;
        let mut rows = usage.query(hours)?;
        let mut owners = partitions.query(hours)?;
        let interior = super::super::interior(read::timestamp_bounds(self.query));
        let mut checked = None;
        let mut include = false;
        // Borrow owner columns until the partition changes. Compare the full
        // key: partition 0 can recur for each tool/model in the same hour.
        let mut current = None;
        let mut scanned = 0usize;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(Outcome::Cancelled);
            }
            let hour = row.get::<_, i64>(0)?;
            let flags = row.get::<_, i64>(3)?;
            if checked != Some(hour) {
                checked = Some(hour);
                let (lo, hi) = rollups::limits(hour);
                include = if raw.contains(&hour) || flags == rollups::RAW {
                    raw.insert(hour);
                    false
                } else if interior.contains(&lo) && interior.contains(&hi) {
                    true
                } else if let Some(day) = rollups::whole_day(&Local, hour) {
                    read::in_range(self.query, day)
                } else {
                    raw.insert(hour);
                    false
                };
                if raw.len() > MAX_RANGES {
                    return Ok(Outcome::Events);
                }
            }
            if !include {
                continue;
            }
            let source = row.get_ref(1)?.as_str()?;
            let model = row.get_ref(2)?.as_str()?;
            let key = (
                hour,
                flags >> rollups::PART_SHIFT,
                source.as_bytes(),
                model.as_bytes(),
            );
            let (session, first, last) = match current {
                Some((id, values)) if id == key => values,
                _ => loop {
                    let Some(owner) = owners.next()? else {
                        return Ok(Outcome::Events);
                    };
                    let at = owner.get::<_, i64>(0)?;
                    if at < hour {
                        // A dirty or excluded hour can still have old owners.
                        scanned += 1;
                        if scanned.is_multiple_of(128) && should_yield() {
                            return Ok(Outcome::Cancelled);
                        }
                        continue;
                    }
                    let id = (
                        at,
                        owner.get::<_, i64>(3)?,
                        owner.get_ref(1)?.as_bytes()?,
                        owner.get_ref(2)?.as_bytes()?,
                    );
                    if id != key || owner.get::<_, bool>(7)? {
                        return Ok(Outcome::Events);
                    }
                    let values = (
                        owner.get_ref(6)?.as_str_or_null()?,
                        owner.get::<_, i64>(4)?,
                        owner.get::<_, i64>(5)?,
                    );
                    current = Some((id, values));
                    break values;
                },
            };
            if self.query.source.as_deref().is_some_and(|s| s != source)
                || self.query.model.as_deref().is_some_and(|m| m != model)
            {
                continue;
            }
            let Some((totals, _)) = rollups::usage_for_basis(row, flags, self.version.review_luna)?
            else {
                continue;
            };
            if !emit(Part {
                source,
                session,
                first,
                last,
                totals,
            })? {
                return Ok(Outcome::Cancelled);
            }
        }
        Ok(Outcome::Complete(raw))
    }
}
