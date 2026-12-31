//! Remember the basis of a read/modify/write, not a second copy of parser
//! state. Blind writes have no expected cursor, including legitimate rewinds.
use crate::domain::Cursor;
use rusqlite::{Connection, OptionalExtension};
use siphasher::sip128::{Hasher128, SipHasher24};
use std::{cell::RefCell, collections::HashMap, hash::Hasher};

pub(super) fn version(db: &Connection) -> rusqlite::Result<i64> {
    db.prepare_cached("PRAGMA main.data_version")?
        .query_row([], |r| r.get(0))
}

pub(crate) fn stale_snapshot() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY_SNAPSHOT),
        None,
    )
}

fn signature(offset: u64, state: &str, guard: &str) -> u128 {
    let mut hash = SipHasher24::new();
    hash.write_u64(offset);
    hash.write_usize(state.len());
    hash.write(state.as_bytes());
    hash.write(guard.as_bytes());
    hash.finish128().as_u128()
}

struct Observation {
    version: i64,
    signature: Option<u128>,
}

#[derive(Default)]
pub(super) struct Reads {
    rows: RefCell<HashMap<String, Observation>>,
    epoch: std::cell::Cell<u64>,
}

impl Reads {
    pub(super) fn clear(&self) {
        self.rows.take();
    }

    // PRAGMA data_version covers other connections only. Never carry an
    // observation across a reopen or a cursor write by this connection.
    pub(super) fn epoch(&self) -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if self.epoch.get() == 0 {
            self.epoch.set(NEXT.fetch_add(1, Ordering::Relaxed));
        }
        self.epoch.get()
    }

    pub(super) fn invalidate(&self) {
        self.epoch.set(0);
    }

    pub(super) fn record(&self, key: &str, version: i64, value: Option<&Cursor>) {
        let signature = value.map(|c| signature(c.offset, &c.state, &c.guard));
        self.rows
            .borrow_mut()
            .insert(key.into(), Observation { version, signature });
    }

    // BEGIN IMMEDIATE already excludes competing commits. A different
    // connection may have changed an unrelated row. Only in that case do
    // we need to inspect this key again. Borrow SQLite's bytes in place.
    pub(super) fn check(&self, db: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
        let reads = self.rows.borrow();
        let Some(prior) = reads.get(key) else {
            return Ok(None);
        };
        let current = version(db)?;
        if current != prior.version {
            let actual = db
                .prepare_cached(
                    "SELECT byte_offset,state,guard FROM sync_cursors WHERE cursor_key=?1",
                )?
                .query_row([key], |r| {
                    Ok(signature(
                        r.get::<_, i64>(0)? as u64,
                        r.get_ref(1)?.as_str()?,
                        r.get_ref(2)?.as_str()?,
                    ))
                })
                .optional()?;
            if actual != prior.signature {
                return Err(stale_snapshot());
            }
        }
        Ok(Some(current))
    }

    pub(super) fn committed(&self, key: &str, version: i64, offset: u64, state: &str, guard: &str) {
        self.invalidate();
        if let Some(prior) = self.rows.borrow_mut().get_mut(key) {
            prior.version = version;
            prior.signature = Some(signature(offset, state, guard));
        }
    }
}
