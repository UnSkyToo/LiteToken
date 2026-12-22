//! Create the complete first-release schema atomically and check it on open.
use rusqlite::{Connection, TransactionBehavior};
use std::{collections::BTreeSet, sync::OnceLock};

pub(super) const VERSION: i32 = 1;
// An unrelated SQLite file can also have user_version=1.
const APPLICATION_ID: i32 = i32::from_be_bytes(*b"LTKN");

fn incompatible() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA),
        Some("Unsupported LiteToken database format".into()),
    )
}

fn is_new(db: &Connection) -> rusqlite::Result<bool> {
    let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let app: i32 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    match (app, version) {
        (APPLICATION_ID, VERSION) => Ok(false),
        (0, 0)
            if !db
                .prepare("SELECT 1 FROM sqlite_schema LIMIT 1")?
                .exists([])? =>
        {
            Ok(true)
        }
        _ => Err(incompatible()),
    }
}

pub(super) fn require_current(db: &Connection) -> rusqlite::Result<()> {
    if is_new(db)? {
        return Err(incompatible());
    }
    Ok(())
}

// Compare columns, keys and generated-column flags using SQLite's own parser.
type SchemaObject = (String, String, String);

fn objects(db: &Connection) -> rusqlite::Result<BTreeSet<SchemaObject>> {
    db.prepare(
        "SELECT type, name,
            CASE WHEN type='table' THEN (
                SELECT group_concat(printf('%s:%s:%d:%d:%d',name,type,[notnull],pk,hidden), ',' ORDER BY cid)
                FROM pragma_table_xinfo(s.name)
            ) WHEN type='index' THEN (
                SELECT group_concat(printf('%s:%d:%s',name,desc,coll), ',' ORDER BY seqno)
                FROM pragma_index_xinfo(s.name) WHERE key=1
            ) || ':' || tbl_name || ':' || (
                SELECT printf('%d:%d',[unique],partial) FROM pragma_index_list(s.tbl_name) WHERE name=s.name
            ) ELSE replace(sql,char(13),'') END
         FROM sqlite_schema s WHERE name NOT GLOB 'sqlite_*'"
    )?.query_map([], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?.collect()
}

// Use the same definitions as new databases. Even during development the
// version can stay at 1 while the table layout changes. Never adopt a partial
// schema, and do not create missing tables on top of existing data.
pub(super) fn require_layout(db: &Connection) -> rusqlite::Result<()> {
    static EXPECTED: OnceLock<BTreeSet<SchemaObject>> = OnceLock::new();
    if EXPECTED.get().is_none() {
        let template = Connection::open_in_memory()?;
        create(&template)?;
        let _ = EXPECTED.set(objects(&template)?);
    }
    if EXPECTED.get() != Some(&objects(db)?) {
        return Err(incompatible());
    }
    Ok(())
}

fn create(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(include_str!("schema.sql"))?;
    db.execute_batch(super::claude::SCHEMA)?;
    db.execute_batch(super::attribution::SCHEMA)?;
    db.execute_batch(super::codex_inference::SCHEMA)?;
    db.execute_batch(super::codex_lineage::SCHEMA)?;
    db.execute_batch(include_str!("report_version.sql"))?;
    db.execute_batch(super::workspaces::SCHEMA)?;
    db.pragma_update(None, "application_id", APPLICATION_ID)?;
    db.pragma_update(None, "user_version", VERSION)
}

pub(super) fn initialize(db: &mut Connection) -> rusqlite::Result<()> {
    // Reject incompatible files before changing journal mode. Recheck an
    // empty file under the writer lock in case another opener initialized it.
    let fresh = {
        let snapshot = db.transaction()?;
        let fresh = is_new(&snapshot)?;
        if !fresh {
            require_layout(&snapshot)?;
        }
        snapshot.commit()?;
        fresh
    };
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    if fresh {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if is_new(&tx)? {
            create(&tx)?;
        } else {
            require_layout(&tx)?;
        }
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(db: &Connection) -> i32 {
        db.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn fresh_database_starts_at_one_and_reopens_without_recreating_objects() {
        let mut db = Connection::open_in_memory().unwrap();
        assert!(require_current(&db).is_err());
        initialize(&mut db).unwrap();
        assert_eq!(version(&db), 1);
        require_current(&db).unwrap();
        let identity = |db: &Connection| {
            db.query_row(
                "SELECT database_id, generation FROM report_version",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        db.execute_batch(
            "INSERT INTO usage_events(source,event_key,timestamp) VALUES('codex','a',1)",
        )
        .unwrap();
        let initial = identity(&db);
        assert_eq!(initial.1, 1);
        initialize(&mut db).unwrap();
        assert_eq!(identity(&db), initial);
        assert_eq!(version(&db), 1);
    }

    #[test]
    fn missing_index_blocks_open_and_restore_without_changing_the_file() {
        use crate::store::{ReportReader, Store, backup};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("索引 缺失.sqlite3");
        let store = Store::open(&db).unwrap();
        store
            .connection
            .execute_batch("DROP INDEX usage_by_tokens")
            .unwrap();
        drop(store);
        let bytes = std::fs::read(&db).unwrap();
        assert!(Store::open(&db).is_err());
        assert!(ReportReader::open(&db).is_err());
        let live = dir.path().join("current.sqlite3");
        assert!(backup::stage_restore(&live, &db).is_err());
        assert!(!backup::pending(&live));
        assert_eq!(std::fs::read(&db).unwrap(), bytes);
    }

    #[test]
    fn failed_creation_rolls_back_schema_and_format_markers() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA max_page_count=4").unwrap();
        assert!(initialize(&mut db).is_err());
        assert!(is_new(&db).unwrap());
        db.execute_batch("PRAGMA max_page_count=10000").unwrap();
        initialize(&mut db).unwrap();
        require_current(&db).unwrap();
    }

    #[test]
    fn report_readers_stop_if_the_database_loses_its_application_id() {
        use crate::domain::{Query, UsageOptions, UsagePosition};
        use crate::store::{ReportReader, Store};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("标识 校验.sqlite3");
        let writer = Store::open(&path).unwrap();
        let reader = ReportReader::open(&path).unwrap();
        let query = Query::default();
        reader.report(&query, false).unwrap();
        writer
            .connection
            .pragma_update(None, "application_id", 0)
            .unwrap();
        drop(writer);
        assert!(Store::open(&path).is_err());
        assert!(ReportReader::open(&path).is_err());
        assert!(reader.report(&query, false).is_err());
        assert!(reader.coverage(&query).is_err());
        assert!(
            reader
                .usage_page(
                    &query,
                    UsageOptions::default(),
                    &UsagePosition::First,
                    false
                )
                .is_err()
        );
    }
}
