//! UTC hours are disposable projections, never an independent usage source.
//! Dirty markers are written by the event triggers. A reader can use the
//! original records before, during or after maintenance on the single writer.
use std::collections::BTreeMap;

use rusqlite::{Connection, Row, TransactionBehavior, params};

use super::read::{EVENT_COLUMNS, event_usage};
use super::{Store, decode_count, encode_count};
use crate::domain::{CacheSample, PriceBasis, Totals, UnpricedCounts};
use crate::pricing::PRICE_TABLE_DATE;
use crate::reporting::merge_totals;

mod scan;
pub(super) use scan::Read;

#[cfg(test)]
mod tests;

const RAW: i64 = -1;
const REFERENCE: i64 = 0;
const RECORDED: i64 = 1;
const REVIEW_FREE: i64 = 2;
const REVIEW_LUNA: i64 = 3;
// Partition rows with a known cache denominator from incomplete rows so a
// missing read count never biases the ratio. Older builds reject policy 2.
const CACHE_SAMPLE: i64 = 4;

// The rate table has a published date. Advance the format tag when changing
// calculation semantics independently of a rate update.
fn policy() -> String {
    format!("2:{PRICE_TABLE_DATE}")
}

fn current(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT EXISTS(SELECT 1 FROM report_policy WHERE singleton=1 AND policy=?1)")?
        .query_row([policy()], |r| r.get(0))
}

fn limits(hour: i64) -> (i64, i64) {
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
                "DELETE FROM report_hourly;
                 INSERT OR IGNORE INTO report_dirty
                   SELECT timestamp/3600 - (timestamp%3600 < 0) FROM usage_events;
                 DELETE FROM report_policy;",
            )?;
            tx.execute("INSERT INTO report_policy VALUES (1,?1)", [policy()])?;
            tx.commit()?;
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
            refreshed += hours.len();
        }
    }
}

fn rebuild(db: &Connection, hour: i64) -> rusqlite::Result<()> {
    let (lo, hi) = limits(hour);
    let mut groups = BTreeMap::<(String, String, i64), Totals>::new();
    let mut select = db.prepare_cached(&format!(
        "SELECT {EVENT_COLUMNS} FROM usage_events INDEXED BY usage_by_timestamp
         WHERE timestamp BETWEEN ?1 AND ?2"
    ))?;
    let mut rows = select.query([lo, hi])?;
    let mut key_bytes = 0usize;
    while let Some(row) = rows.next()? {
        let source = row.get_ref(1)?.as_str()?;
        let model = row.get_ref(2)?.as_str_or_null()?;
        let (totals, _, price) = event_usage(row, source, model, true)?;
        let mut oversized = false;
        let mut add = |basis, usage: &Totals| {
            let basis = if usage.cache_sample.records != 0 {
                basis | CACHE_SAMPLE
            } else {
                basis
            };
            let key = (
                source.to_owned(),
                model.unwrap_or_default().to_owned(),
                basis,
            );
            let group = groups.entry(key).or_insert_with_key(|(source, model, _)| {
                key_bytes += source.len() + model.len();
                Totals::default()
            });
            merge_totals(group, usage);
            // The persisted input column is u64. Re-read exceptional hours
            // from the raw rows rather than losing the exact denominator.
            oversized |= group.cache_sample.input > u128::from(u64::MAX);
        };
        match price.basis {
            PriceBasis::Reference => add(REFERENCE, &totals),
            PriceBasis::Recorded => add(RECORDED, &totals),
            PriceBasis::ReviewLuna | PriceBasis::ReviewZero => {
                add(REVIEW_LUNA, &totals);
                add(REVIEW_FREE, &event_usage(row, source, model, false)?.0);
            }
        }
        // Do not grow a second event table for a log that uses one long or
        // distinct model name per entry. Fall back for this hour only.
        if oversized || groups.len() > 2048 || key_bytes > 512 * 1024 {
            groups.clear();
            groups.insert((String::new(), String::new(), RAW), Totals::default());
            break;
        }
    }
    drop(rows);
    db.prepare_cached("DELETE FROM report_hourly WHERE hour=?1")?
        .execute([hour])?;
    let mut insert = db.prepare_cached(
        "INSERT INTO report_hourly (
            hour,source,model,basis,records,priced,input_tokens,fresh_input,output_tokens,
            total_tokens,cache_read,cache_write,cost_units,unknown_model,missing_counts,
            invalid_counts,missing_rate,incomplete)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
    )?;
    // Record counts are bounded by the SQLite row count. Token counts are not.
    for ((source, model, basis), t) in groups {
        insert.execute(params![
            hour,
            source,
            model,
            basis,
            t.records as i64,
            t.priced_records as i64,
            encode_count(t.input),
            encode_count(t.fresh_input),
            encode_count(t.output),
            encode_count(t.total),
            encode_count(t.cache_read),
            encode_count(t.cache_write),
            t.estimated_usd.map(|v| v.to_string()),
            t.unpriced.unknown_model as i64,
            t.unpriced.missing_counts as i64,
            t.unpriced.invalid_counts as i64,
            t.unpriced.missing_rate as i64,
            t.incomplete
        ])?;
    }
    db.prepare_cached("DELETE FROM report_dirty WHERE hour=?1")?
        .execute([hour])?;
    Ok(())
}

fn totals(row: &Row<'_>, basis: i64) -> rusqlite::Result<Totals> {
    let records = row.get::<_, i64>(4)? as u64;
    let cost = row.get_ref(12)?.as_str_or_null()?;
    let input = decode_count(row.get(6)?);
    let read = decode_count(row.get(10)?);
    let cache_sample = if row.get::<_, i64>(3)? & CACHE_SAMPLE != 0 {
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
        priced_records: row.get::<_, i64>(5)? as u64,
        recorded_cost_records: if basis == RECORDED { records } else { 0 },
        input,
        fresh_input: decode_count(row.get(7)?),
        output: decode_count(row.get(8)?),
        total: decode_count(row.get(9)?),
        cache_read: read,
        cache_write: decode_count(row.get(11)?),
        estimated_usd: cost
            .map(|v| {
                v.parse().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        12,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            })
            .transpose()?,
        unpriced: UnpricedCounts {
            unknown_model: row.get::<_, i64>(13)? as u64,
            missing_counts: row.get::<_, i64>(14)? as u64,
            invalid_counts: row.get::<_, i64>(15)? as u64,
            missing_rate: row.get::<_, i64>(16)? as u64,
        },
        incomplete: row.get(17)?,
        ..Totals::default()
    })
}
