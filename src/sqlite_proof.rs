//! Transient input fingerprints. Hash typed values in query order, without
//! retaining any row contents. A change in order may cause a safe cache miss.
use rusqlite::{Connection, types::ValueRef};
use std::hash::{Hash, Hasher};

pub(crate) fn rows(db: &Connection, sql: &str, hash: &mut impl Hasher) -> rusqlite::Result<()> {
    let mut query = db.prepare(sql)?;
    let width = query.column_count();
    let mut rows = query.query([])?;
    let mut count = 0u64;
    while let Some(row) = rows.next()? {
        for column in 0..width {
            let value = row.get_ref(column)?;
            std::mem::discriminant(&value).hash(hash);
            match value {
                ValueRef::Null => {}
                ValueRef::Integer(n) => n.hash(hash),
                ValueRef::Real(n) => n.to_bits().hash(hash),
                ValueRef::Text(s) | ValueRef::Blob(s) => s.hash(hash),
            }
        }
        count += 1;
    }
    count.hash(hash);
    Ok(())
}
