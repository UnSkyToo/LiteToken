//! Connection-private, disposable ranking for lists larger than the in-memory
//! budget. Only opaque group selectors and aggregates enter the temp database.
use super::{
    Analysis, Bucket, CachedList, Entry, Groups, PAGE_SIZE, Selection, Sort, merge_totals,
};
use rusqlite::{Connection, Result, params};

pub(in crate::store) fn clear(db: &Connection) -> Result<()> {
    db.execute_batch(
        "DROP TABLE IF EXISTS temp.list_rank;
        DROP TABLE IF EXISTS temp.list_values;
        DROP TABLE IF EXISTS temp.list_parts;",
    )
}

fn encode<'a>(entry: &Entry, buffer: &'a mut Vec<u8>) -> Result<&'a [u8]> {
    buffer.clear();
    serde_json::to_writer(&mut *buffer, entry)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    Ok(buffer)
}
fn decode(row: &rusqlite::Row<'_>) -> Result<Entry> {
    serde_json::from_slice(row.get_ref(0)?.as_blob()?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(e))
    })
}

// This is Bucket's derived Ord, with binary UTF-8 order within Known.
fn key(bucket: &Bucket) -> (i64, &str) {
    match bucket {
        Bucket::Known(s) => (0, s),
        Bucket::Unknown => (1, ""),
        Bucket::Conflict => (2, ""),
    }
}

fn append(db: &Connection, entry: &Entry, buffer: &mut Vec<u8>) -> Result<()> {
    let (kind, name) = key(&entry.key);
    db.prepare_cached("INSERT INTO temp.list_parts VALUES(?,?,?)")?
        .execute(params![kind, name, encode(entry, buffer)?])?;
    Ok(())
}

impl Groups {
    // Keep the first bounded set resident throughout the scan. Crossing the
    // budget by one group should cost only the overflow and a single ranking.
    pub(super) fn spill(
        &mut self,
        db: &Connection,
        bucket: Bucket,
        source: &str,
    ) -> Result<&mut Entry> {
        if let Some(last) = &self.overflow {
            if last.key == bucket {
                return Ok(self.overflow.as_mut().unwrap());
            }
            append(db, last, &mut self.spill_buffer)?;
        } else {
            db.execute_batch("CREATE TEMP TABLE list_parts(kind INTEGER,name TEXT,data BLOB)")?;
        }
        Ok(self.overflow.insert(Entry::new(bucket, source)))
    }

    pub(super) fn finish_spill(
        self,
        db: &Connection,
        result: &mut Analysis,
        sort: Sort,
        should_yield: &mut impl FnMut() -> bool,
    ) -> Result<bool> {
        // No more lookups. Release the index before creating ranked values.
        drop(self.indices);
        let mut buffer = self.spill_buffer;
        append(db, &self.overflow.unwrap(), &mut buffer)?;
        db.execute_batch("CREATE TEMP TABLE list_values(kind INTEGER,name TEXT,amount BLOB,tokens BLOB,last_at INTEGER,data BLOB);
            CREATE TEMP TABLE list_rank(position INTEGER PRIMARY KEY,id INTEGER NOT NULL)")?;
        {
            let mut insert = db.prepare("INSERT INTO temp.list_values VALUES(?,?,?,?,?,?)")?;
            let hot = std::mem::take(&mut result.rows);
            let mut save = |entry: Entry| -> Result<()> {
                Self::count(&entry, result);
                let (kind, name) = key(&entry.key);
                let amount = entry.totals.estimated_usd.map(u128::to_be_bytes);
                let tokens = entry.totals.total.map(u64::to_be_bytes);
                insert.execute(params![
                    kind,
                    name,
                    amount,
                    tokens,
                    entry.last,
                    encode(&entry, &mut buffer)?
                ])?;
                Ok(())
            };
            for (n, entry) in hot.into_iter().enumerate() {
                if n.is_multiple_of(128) && should_yield() {
                    return Ok(false);
                }
                save(entry)?;
            }
            let mut query =
                db.prepare("SELECT data FROM temp.list_parts ORDER BY kind,name,rowid")?;
            let mut current: Option<Entry> = None;
            for (n, row) in query.query_map([], decode)?.enumerate() {
                if n.is_multiple_of(128) && should_yield() {
                    return Ok(false);
                }
                let row = row?;
                if let Some(prior) = &mut current
                    && prior.key == row.key
                {
                    if prior.source != row.source {
                        prior.source = None;
                    }
                    if let Some(start) = row.first {
                        prior.first = Some(prior.first.map_or(start, |old| old.min(start)))
                    }
                    prior.last = prior.last.max(row.last);
                    prior.inferred_records += row.inferred_records;
                    for (old, add) in prior.inference_counts.iter_mut().zip(row.inference_counts) {
                        *old += add;
                    }
                    merge_totals(&mut prior.totals, &row.totals);
                } else if let Some(entry) = current.replace(row) {
                    save(entry)?;
                }
            }
            if let Some(entry) = current {
                save(entry)?;
            }
        }
        db.execute_batch("DROP TABLE temp.list_parts;")?;
        rank(db, sort, should_yield)
    }
}

pub(super) fn rank(
    db: &Connection,
    sort: Sort,
    should_yield: &mut impl FnMut() -> bool,
) -> Result<bool> {
    db.execute("DELETE FROM temp.list_rank", [])?;
    let field = match sort {
        Sort::Tokens => "tokens",
        Sort::Cost => "amount",
        Sort::Recent => "last_at",
    };
    let mut query = db.prepare(&format!(
        "SELECT rowid FROM temp.list_values ORDER BY {field} DESC,kind,name"
    ))?;
    let mut insert = db.prepare("INSERT INTO temp.list_rank(id) VALUES(?)")?;
    for (n, id) in query.query_map([], |r| r.get::<_, i64>(0))?.enumerate() {
        if n.is_multiple_of(128) && should_yield() {
            return Ok(false);
        }
        insert.execute([id?])?;
    }
    Ok(true)
}

impl CachedList {
    pub(super) fn disk_page(&self, db: &Connection, selection: &Selection) -> Result<Analysis> {
        let start = selection
            .page
            .saturating_mul(PAGE_SIZE)
            .min(self.data.group_count) as i64;
        let rows = db
            .prepare_cached(
                "SELECT v.data FROM temp.list_rank r CROSS JOIN temp.list_values v ON v.rowid=r.id
            WHERE r.position>?1 ORDER BY r.position LIMIT ?2",
            )?
            .query_map([start, PAGE_SIZE as i64], decode)?
            .collect::<Result<Vec<_>>>()?;
        Ok(self.with_rows(selection, rows))
    }
}
