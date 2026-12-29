//! UTC hours are disposable projections, never an independent usage source.
//! Dirty markers are written by the event triggers. A reader can use the
//! original records before, during or after maintenance on the single writer.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, Row, TransactionBehavior, params};

use super::read::{EVENT_COLUMNS, event_usage};
use super::{Store, decode_count, encode_count};
use crate::domain::{CacheSample, PriceBasis, Totals};
use crate::pricing::PRICE_TABLE_DATE;
use crate::reporting::merge_totals;

mod scan;
pub(super) use scan::{Read, whole_day};

#[cfg(test)]
mod tests;

pub(super) const RAW: i64 = -1;
const REFERENCE: i64 = 0;
const RECORDED: i64 = 1;
const REVIEW_FREE: i64 = 2;
const REVIEW_LUNA: i64 = 3;
// Partition rows with a known cache denominator from incomplete rows so a
// missing read count never biases the ratio.
const CACHE_SAMPLE: i64 = 4;
// Isolate failed quotes from real zeroes without a new column or event flag.
const UNESTIMATED: i64 = 8;
// Two price bits, sample and failed-quote flags, then ownership. Partition
// zero remains available for explicitly late links to unassigned events.
pub(super) const PART_SHIFT: u32 = 4;

// Keep the first release at policy 1. Rate changes invalidate summaries
// independently through the price table date.
fn policy() -> String {
    format!("1:{PRICE_TABLE_DATE}:3")
}

pub(super) fn current(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT EXISTS(SELECT 1 FROM report_policy WHERE singleton=1 AND policy=?1)")?
        .query_row([policy()], |r| r.get(0))
}

// Probe one extra dirty hour to decide when scanning the events is cheaper.
pub(super) const MAX_RANGES: usize = 256;

pub(super) fn hour_bounds((start, end): (i64, i64)) -> [i64; 2] {
    [start.div_euclid(3600), end.div_euclid(3600)]
}

pub(super) fn dirty_hours(
    db: &Connection,
    hours: [i64; 2],
) -> rusqlite::Result<Option<BTreeSet<i64>>> {
    if !current(db)? {
        return Ok(None);
    }
    let raw = db
        .prepare_cached("SELECT hour FROM report_dirty WHERE hour BETWEEN ?1 AND ?2 LIMIT ?3")?
        .query_map(params![hours[0], hours[1], MAX_RANGES as i64 + 1], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    Ok((raw.len() <= MAX_RANGES).then_some(raw))
}

pub(super) fn limits(hour: i64) -> (i64, i64) {
    let start = i128::from(hour) * 3600;
    (
        start.max(i128::from(i64::MIN)) as i64,
        (start + 3599).min(i128::from(i64::MAX)) as i64,
    )
}

impl Store {
    /// A maintenance transaction publishes complete hours, including
    /// deletions. A crash leaves the remaining dirty hours for the next sync.
    pub fn refresh_rollups(&mut self) -> rusqlite::Result<usize> {
        if !current(&self.connection)? {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "DELETE FROM report_hourly; DELETE FROM report_overview;
                 DELETE FROM report_price_ranges;
                 DELETE FROM report_owners;
                 INSERT OR IGNORE INTO report_dirty
                   SELECT timestamp/3600 - (timestamp%3600 < 0) FROM usage_events;
                 DELETE FROM report_policy;",
            )?;
            tx.execute("INSERT INTO report_policy VALUES (1,?1)", [policy()])?;
            tx.commit()?;
        } else {
            // A late batch can fill just part of an unlinked partition,
            // or attach several different keys. Split it on the next sync.
            self.connection.execute(
                "INSERT OR IGNORE INTO report_dirty SELECT DISTINCT hour FROM report_owners
                 WHERE part=0 AND (mixed_session OR mixed_directory OR (linked<>0 AND linked<>events))",
                [],
            )?;
        }
        let mut refreshed = 0;
        loop {
            let hours = self
                .connection
                .prepare_cached("SELECT hour FROM report_dirty ORDER BY hour LIMIT 128")?
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if hours.is_empty() {
                return Ok(refreshed);
            }
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for &hour in &hours {
                rebuild(&tx, hour)?;
            }
            tx.commit()?;
            #[cfg(feature = "diagnostics")]
            crate::diagnostics::maintained(&hours);
            refreshed += hours.len();
        }
    }
}

// Only populated hours are written. Zero is a valid lower and upper bound.
struct PriceRange {
    low: u128,
    high: u128,
}

impl PriceRange {
    fn empty() -> Self {
        Self {
            low: u128::MAX,
            high: 0,
        }
    }

    fn add(&mut self, price: u128) {
        self.low = self.low.min(price);
        self.high = self.high.max(price);
    }
}

struct Slice {
    part: i64,
    first: i64,
    last: i64,
    events: i64,
    totals: BTreeMap<i64, Totals>,
}

fn rebuild(db: &Connection, hour: i64) -> rusqlite::Result<()> {
    let (lo, hi) = limits(hour);
    let mut slices = BTreeMap::new();
    let mut groups = 0;
    let mut overview = BTreeMap::<(String, String, i64), Totals>::new();
    let mut overview_bytes = 0;
    let mut raw_owners = false;
    let mut select = db.prepare_cached(&format!(
        "SELECT {EVENT_COLUMNS},a.event_key IS NOT NULL,a.session_key,a.directory_key
         FROM usage_events INDEXED BY usage_by_timestamp
         LEFT JOIN event_attribution a USING(source,event_key)
         WHERE timestamp BETWEEN ?1 AND ?2"
    ))?;
    let mut rows = select.query([lo, hi])?;
    let mut key_bytes = 0usize;
    let mut free = PriceRange::empty();
    let mut luna = PriceRange::empty();
    while let Some(row) = rows.next()? {
        let source = row.get_ref(1)?.as_str()?;
        let model = row.get_ref(2)?.as_str_or_null()?;
        let (totals, _, price) = event_usage(row, source, model, true)?;
        let timestamp = row.get::<_, i64>(0)?;
        let linked = row.get::<_, bool>(10)?;
        let key = (
            source.to_owned(),
            model.unwrap_or_default().to_owned(),
            linked,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<String>>(12)?,
        );
        let part = if linked { slices.len() as i64 + 1 } else { 0 };
        let mut slice = (!raw_owners).then(|| {
            slices
                .entry(key)
                .or_insert_with_key(|(source, model, _, session, dir)| {
                    key_bytes += source.len()
                        + model.len()
                        + session.as_ref().map_or(0, String::len)
                        + dir.as_ref().map_or(0, String::len);
                    Slice {
                        part,
                        first: timestamp,
                        last: timestamp,
                        events: 0,
                        totals: BTreeMap::new(),
                    }
                })
        });
        if let Some(slice) = &mut slice {
            slice.events += 1;
            slice.first = slice.first.min(timestamp);
            slice.last = slice.last.max(timestamp);
        }
        let mut oversized = false;
        let mut add = |basis, usage: &Totals| {
            let basis = if usage.cache_sample.records != 0 {
                basis | CACHE_SAMPLE
            } else {
                basis
            };
            let basis = if usage.unestimated_records != 0 {
                basis | UNESTIMATED
            } else {
                basis
            };
            if let Some(slice) = slice.as_mut() {
                let group = slice.totals.entry(basis).or_insert_with(|| {
                    groups += 1;
                    Totals::default()
                });
                merge_totals(group, usage);
            }
            let compact = overview
                .entry((
                    source.to_owned(),
                    model.unwrap_or_default().to_owned(),
                    basis,
                ))
                .or_insert_with_key(|(tool, model, _)| {
                    overview_bytes += tool.len() + model.len();
                    Totals::default()
                });
            merge_totals(compact, usage);
            oversized |= compact.cache_sample.input > u128::from(u64::MAX);
        };
        luna.add(price.amount);
        if !price.basis.is_review() {
            free.add(price.amount);
        }
        match price.basis {
            PriceBasis::Reference => add(REFERENCE, &totals),
            PriceBasis::Recorded => add(RECORDED, &totals),
            PriceBasis::ReviewLuna | PriceBasis::ReviewZero => {
                add(REVIEW_LUNA, &totals);
                let (standard, _, free_price) = event_usage(row, source, model, false)?;
                free.add(free_price.amount);
                add(REVIEW_FREE, &standard);
            }
        }
        // Do not grow a second event table for a log that uses one long or
        // distinct model name per entry. Fall back for this hour only.
        let raw_overview = oversized || overview.len() > 2048 || overview_bytes > 512 * 1024;
        if raw_overview || (!raw_owners && (groups > 2048 || key_bytes > 512 * 1024)) {
            raw_owners = true;
            slices.clear();
            slices.insert(
                (String::new(), String::new(), false, None, None),
                Slice {
                    part: 0,
                    first: 0,
                    last: 0,
                    events: 0,
                    totals: BTreeMap::from([(RAW, Totals::default())]),
                },
            );
            if raw_overview {
                // An unvisited tail could contain any price.
                for range in [&mut free, &mut luna] {
                    range.add(0);
                    range.add(u128::MAX);
                }
                overview.clear();
                overview.insert((String::new(), String::new(), RAW), Totals::default());
                break;
            }
        }
    }
    drop(rows);
    db.prepare_cached("DELETE FROM report_owners WHERE hour=?1")?
        .execute([hour])?;
    if slices.is_empty() {
        db.prepare_cached("DELETE FROM report_price_ranges WHERE hour=?1")?
            .execute([hour])?;
    } else {
        db.prepare_cached("INSERT OR REPLACE INTO report_price_ranges VALUES (?1,?2,?3,?4,?5)")?
            .execute(params![
                hour,
                free.low.to_be_bytes(),
                free.high.to_be_bytes(),
                luna.low.to_be_bytes(),
                luna.high.to_be_bytes()
            ])?;
    }
    db.prepare_cached("DELETE FROM report_hourly WHERE hour=?1")?
        .execute([hour])?;
    db.prepare_cached("DELETE FROM report_overview WHERE hour=?1")?
        .execute([hour])?;
    let mut insert =
        db.prepare_cached("INSERT INTO report_hourly VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
    let mut compact =
        db.prepare_cached("INSERT INTO report_overview VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
    for ((source, model, basis), t) in overview {
        insert_totals(&mut compact, hour, &source, &model, basis, &t)?;
    }
    // Record counts are bounded by the SQLite row count. Token counts are not.
    let mut insert_owner =
        db.prepare_cached("INSERT INTO report_owners VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,0)")?;
    for ((source, model, linked, session, directory), slice) in slices {
        if slice.events > 0 {
            insert_owner.execute(params![
                hour,
                source,
                model,
                slice.part,
                slice.first,
                slice.last,
                slice.events,
                if linked { slice.events } else { 0 },
                session,
                directory
            ])?;
        }
        for (basis, t) in slice.totals {
            let basis = basis | (slice.part << PART_SHIFT);
            insert_totals(&mut insert, hour, &source, &model, basis, &t)?;
        }
    }
    db.prepare_cached("DELETE FROM report_dirty WHERE hour=?1")?
        .execute([hour])?;
    Ok(())
}

fn insert_totals(
    insert: &mut rusqlite::Statement<'_>,
    hour: i64,
    source: &str,
    model: &str,
    basis: i64,
    t: &Totals,
) -> rusqlite::Result<()> {
    insert.execute(params![
        hour,
        source,
        model,
        basis,
        t.records as i64,
        encode_count(t.input),
        encode_count(t.fresh_input),
        encode_count(t.output),
        encode_count(t.total),
        encode_count(t.cache_read),
        encode_count(t.cache_write),
        t.estimated_usd.map(|v| v.to_string()),
        t.incomplete
    ])?;
    Ok(())
}

pub(super) fn hour_usage(row: &Row<'_>, luna: bool) -> rusqlite::Result<Option<(Totals, bool)>> {
    usage_for_basis(row, row.get(3)?, luna)
}

pub(super) fn usage_for_basis(
    row: &Row<'_>,
    flags: i64,
    luna: bool,
) -> rusqlite::Result<Option<(Totals, bool)>> {
    let basis = flags & (CACHE_SAMPLE - 1);
    if matches!((basis, luna), (REVIEW_FREE, true) | (REVIEW_LUNA, false)) {
        return Ok(None);
    }
    Ok(Some((
        totals(row, flags, basis)?,
        matches!(basis, REVIEW_FREE | REVIEW_LUNA),
    )))
}

fn totals(row: &Row<'_>, flags: i64, basis: i64) -> rusqlite::Result<Totals> {
    let records = row.get::<_, i64>(4)? as u64;
    let cost = row.get_ref(11)?.as_str_or_null()?;
    let input = decode_count(row.get(5)?);
    let read = decode_count(row.get(9)?);
    let cache_sample = if flags & CACHE_SAMPLE != 0 {
        CacheSample {
            input: input.unwrap_or_default().into(),
            read: read.unwrap_or_default().into(),
            records,
        }
    } else {
        CacheSample::default()
    };
    Ok(Totals {
        cache_sample,
        records,
        recorded_cost_records: if basis == RECORDED { records } else { 0 },
        unestimated_records: if flags & UNESTIMATED != 0 { records } else { 0 },
        input,
        fresh_input: decode_count(row.get(6)?),
        output: decode_count(row.get(7)?),
        total: decode_count(row.get(8)?),
        cache_read: read,
        cache_write: decode_count(row.get(10)?),
        estimated_usd: cost
            .map(|v| {
                v.parse().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        11,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            })
            .transpose()?,
        incomplete: row.get(12)?,
    })
}
