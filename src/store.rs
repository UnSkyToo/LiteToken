//! SQLite entry points. Readers see one committed snapshot per query.
use chrono::Local;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::path::Path;

use crate::domain::{Cursor, Query, Report, UsageEvent};

pub mod analysis;
mod attribution;
pub mod backup;
mod claude;
mod codex;
mod codex_inference;
mod codex_lineage;
mod comparison;
mod details;
pub mod export;
mod native;
mod queries;
mod read;
mod rollouts;
mod rollups;
mod schema;
mod workspaces;
mod write;

pub(crate) use queries::ReportView;
use read::report_in_timezone;
pub(crate) use rollouts::{RolloutIdentity, SavedRollout};

pub struct Store {
    connection: Connection,
}

pub(crate) struct ReportReader {
    connection: Connection,
    analysis_spill: std::cell::RefCell<Option<analysis::CachedList>>,
    analysis_cache: std::cell::RefCell<Option<analysis::CachedList>>,
}

pub(crate) struct UsageBatch<'a>(Transaction<'a>);

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let mut connection = Connection::open(path)?;
        schema::initialize(&mut connection)?;
        Ok(Self { connection })
    }

    /// A sync can fill both the main and temporary page caches. The writer
    /// normally sleeps for 15 minutes, so release them once the file is committed.
    pub(crate) fn release_cache(&self) {
        self.connection.flush_prepared_statement_cache();
        let _ = self.connection.release_memory();
    }

    pub(crate) fn committed_offset(&self, key: &str) -> rusqlite::Result<Option<u64>> {
        self.connection
            .prepare_cached(
                "SELECT byte_offset FROM sync_cursors WHERE cursor_key=?1 AND byte_offset>0",
            )?
            .query_row([key], |row| row.get::<_, i64>(0).map(|n| n as u64))
            .optional()
    }

    pub fn cursor(&self, key: &str) -> rusqlite::Result<Option<Cursor>> {
        self.connection
            .prepare_cached(
                "SELECT byte_offset, state, guard FROM sync_cursors WHERE cursor_key = ?1",
            )?
            .query_row([key], |row| {
                let byte_offset: i64 = row.get(0)?;
                Ok(Cursor {
                    offset: u64::try_from(byte_offset)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, byte_offset))?,
                    state: row.get(1)?,
                    guard: row.get(2)?,
                })
            })
            .optional()
    }

    pub fn apply_batch(
        &mut self,
        key: &str,
        cursor: &Cursor,
        events: &[UsageEvent],
    ) -> rusqlite::Result<usize> {
        let batch = self.begin_batch()?;
        let changed = batch.write(events)?;
        batch.commit(key, cursor)?;
        Ok(changed)
    }

    pub(crate) fn begin_batch(&mut self) -> rusqlite::Result<UsageBatch<'_>> {
        // Fragment and replay batches inspect existing rows before updating
        // them. Acquire the writer role before taking a WAL read snapshot.
        Ok(UsageBatch(self.connection.transaction_with_behavior(
            TransactionBehavior::Immediate,
        )?))
    }

    pub fn report(&self, query: &Query) -> rusqlite::Result<Report> {
        report_in_timezone(&self.connection, query, &Local, false)
    }

    #[cfg(test)]
    fn report_in_timezone(
        &self,
        query: &Query,
        timezone: &impl chrono::TimeZone,
    ) -> rusqlite::Result<Report> {
        report_in_timezone(&self.connection, query, timezone, false)
    }
}

// Shifting the sign bit preserves unsigned ordering in SQLite's signed integers.
const COUNT_SIGN_BIT: u64 = 1 << 63;

fn encode_count(count: Option<u64>) -> Option<i64> {
    count.map(|count| (count ^ COUNT_SIGN_BIT) as i64)
}

fn decode_count(count: Option<i64>) -> Option<u64> {
    count.map(|count| (count as u64) ^ COUNT_SIGN_BIT)
}

#[cfg(test)]
mod benchmarks;
#[cfg(test)]
mod tests;
