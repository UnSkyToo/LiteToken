//! Apply each upgrade exactly once. A failed repair, schema change or index build
//! rolls back the entire upgrade, including its version marker.
use rusqlite::{Connection, TransactionBehavior};

use super::UsageBatch;
use crate::ingestion::{CodexFork, GEMINI_JSONL_PRIORITY};

pub(super) const SCHEMA: &str = include_str!("schema.sql");
pub(super) const VERSION: u32 = 16;

// Match event_usage: use the reported count, otherwise checked_add the two parts.
// Encoded counts x and y represent x + 2^63 and y + 2^63. Their sum fits u64
// iff x <= -1 - y (= ~y). Add 2^63 to the smaller (negative) operand first
// so every intermediate result fits i64 and SQLite never promotes it to REAL.
const ADD_TOKEN_ORDER: &str = "
ALTER TABLE usage_events ADD COLUMN token_order INTEGER GENERATED ALWAYS AS (
    CASE
        WHEN total_tokens IS NOT NULL THEN total_tokens
        WHEN input_tokens <= ~output_tokens THEN
            (min(input_tokens, output_tokens) - (-9223372036854775808))
            + max(input_tokens, output_tokens)
    END
) VIRTUAL;";

const CREATE_TOKEN_INDEX: &str = "
CREATE INDEX IF NOT EXISTS usage_by_tokens
ON usage_events (token_order, timestamp, source, event_key);";

pub(super) fn schema_version(connection: &Connection) -> rusqlite::Result<u32> {
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA),
            Some(format!("Unsupported LiteToken database version {version}")),
        ));
    }
    Ok(version)
}

pub(super) fn initialize(connection: &mut Connection) -> rusqlite::Result<()> {
    // Check before changing journal mode, then re-read under the write lock.
    // Another opener may have completed an upgrade while we waited.
    schema_version(connection)?;
    connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let original = schema_version(&transaction)?;
    // An empty new file has no old cursors or evidence to repair. Keep
    // unversioned files with tables on the explicit legacy import path.
    let fresh = original == 0
        && !transaction
            .prepare("SELECT 1 FROM sqlite_schema LIMIT 1")?
            .exists([])?;
    let version = if fresh { VERSION } else { original };
    transaction.execute_batch(SCHEMA)?;
    if !fresh {
        ensure_event_columns(&transaction)?;
    }
    transaction.execute_batch(super::claude::SCHEMA)?;
    transaction.execute_batch(super::attribution::SCHEMA)?;
    transaction.execute_batch(super::codex_inference::SCHEMA)?;
    transaction.execute_batch(super::codex_lineage::SCHEMA)?;
    if version == 0 {
        upgrade_revisions(&transaction)?;
    }
    if version < 2 {
        upgrade_rollout_identity(&transaction)?;
    }
    if version < 3 {
        schedule_rollout_audits(&transaction)?;
    }
    if version < 4 {
        restore_retired_names(&transaction)?;
    }
    let batch = UsageBatch(transaction);
    if version < 5 {
        review_legacy_cursors(&batch.0)?;
        batch.repair_replay_evidence()?;
        batch.repair_retired_archive_copies()?;
        batch.load_codex_observations()?;
        batch.load_codex_forks()?;
        batch.repair_codex_ordinals()?;
    }
    if !has_column(&batch.0, "usage_events", "token_order")? {
        batch.0.execute_batch(ADD_TOKEN_ORDER)?;
    }
    batch.0.execute_batch(CREATE_TOKEN_INDEX)?;
    if version < 7 {
        super::native::upgrade_gemini(&batch.0)?;
    }
    // These use columns introduced by the early upgrades. Install them
    // once those columns exist, including on the direct creation path.
    batch.0.execute_batch(
        "CREATE INDEX IF NOT EXISTS rollout_by_physical_id ON rollout_files (physical_id)
             WHERE physical_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS retired_rollout_by_name
             ON retired_rollout_files(name_key) WHERE name_key IS NOT NULL;
         CREATE INDEX IF NOT EXISTS gemini_location_layer ON gemini_locations(layer_key);",
    )?;
    if version < 8 {
        super::native::compact_gemini_cursors(&batch.0)?;
        // Replace the v7 generation-only triggers in this same transaction.
        batch.0.execute_batch(
            "DROP TRIGGER IF EXISTS report_event_added;
             DROP TRIGGER IF EXISTS report_event_removed;
             DROP TRIGGER IF EXISTS report_event_changed;",
        )?;
    }
    // Run repairs before enabling the generation counter for new databases.
    let missing_overview = !fresh
        && !batch
            .0
            .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='report_overview'")?
            .exists([])?;
    batch.0.execute_batch(include_str!("report_version.sql"))?;
    if missing_overview {
        batch.0.execute("DELETE FROM report_policy", [])?;
    }
    // Retiring Gemini evidence can advance the report version, even when
    // SQLite is only preparing a legacy repair that deletes other sources.
    batch.0.execute_batch(super::workspaces::SCHEMA)?;
    batch.0.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS report_attribution_added AFTER INSERT ON event_attribution
         BEGIN UPDATE report_version SET generation=generation+1 WHERE singleton=1; END;
         CREATE TRIGGER IF NOT EXISTS report_attribution_removed AFTER DELETE ON event_attribution
         BEGIN UPDATE report_version SET generation=generation+1 WHERE singleton=1; END;
         CREATE TRIGGER IF NOT EXISTS report_attribution_changed AFTER UPDATE ON event_attribution
         WHEN (OLD.source, OLD.event_key, OLD.session_key, OLD.directory_key) IS NOT
              (NEW.source, NEW.event_key, NEW.session_key, NEW.directory_key)
         BEGIN UPDATE report_version SET generation=generation+1 WHERE singleton=1; END;",
    )?;
    if version < 9 {
        // These adapters used zero for both an absent cache read and an
        // explicit miss. Exclude unverifiable zeros until a normal reread.
        // Keep original prices, counts and revision evidence on projection.
        // The event trigger dirties affected hours in this transaction.
        batch.0.execute_batch(
            "UPDATE usage_events SET cache_read_tokens=NULL
             WHERE source IN ('gemini','opencode','agy') AND source_revision IS NOT NULL
               AND cache_write_tokens IS NOT NULL AND cache_read_tokens=-9223372036854775808;
             UPDATE gemini_observations SET cache_read_tokens=NULL
             WHERE cache_write_tokens IS NOT NULL AND cache_read_tokens=-9223372036854775808;",
        )?;
        super::attribution::backfill(&batch)?;
    }
    if version < 15 {
        batch.repair_claude_totals()?;
    }
    if original < VERSION {
        batch.0.pragma_update(None, "user_version", VERSION)?;
    }
    batch.0.commit()
}

fn has_column(db: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    // table_xinfo includes generated columns, unlike table_info.
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )
}

fn ensure_event_columns(transaction: &Connection) -> rusqlite::Result<()> {
    if !has_column(transaction, "usage_events", "cache_write_extended_tokens")? {
        transaction.execute_batch(
            "ALTER TABLE usage_events ADD COLUMN cache_write_extended_tokens INTEGER;
             UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
             WHERE cursor_key LIKE 'claude:%';",
        )?;
    }
    if !has_column(transaction, "usage_events", "recorded_cost_units")? {
        transaction
            .execute_batch("ALTER TABLE usage_events ADD COLUMN recorded_cost_units TEXT;")?;
    }
    if !has_column(transaction, "usage_events", "source_revision")? {
        transaction
            .execute_batch("ALTER TABLE usage_events ADD COLUMN source_revision INTEGER;")?;
    }
    Ok(())
}

fn upgrade_revisions(transaction: &Connection) -> rusqlite::Result<()> {
    // Old Gemini revisions encoded the format only in their low bit.
    // Keep the stored provenance even if the original JSONL is gone.
    transaction.execute(
        "UPDATE usage_events SET source_revision = MIN(source_revision / 2, ?1 - 1)
            + CASE WHEN source_revision % 2 = 1 THEN ?1 ELSE 0 END
         WHERE source = 'gemini' AND source_revision IS NOT NULL",
        [GEMINI_JSONL_PRIORITY],
    )?;
    // Antigravity v2 forces a rescan on its own. Preserve the previous
    // cursor so an anonymous step can still be attributed to the old file.
    transaction.execute_batch(
        "UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
         WHERE cursor_key GLOB 'claude:*' OR cursor_key GLOB 'opencode:*'
            OR cursor_key GLOB 'gemini:*';",
    )?;
    Ok(())
}

fn upgrade_rollout_identity(transaction: &Connection) -> rusqlite::Result<()> {
    if !has_column(transaction, "claude_fragments", "model")? {
        transaction.execute_batch("ALTER TABLE claude_fragments ADD COLUMN model TEXT;")?;
    }
    if !has_column(transaction, "rollout_files", "physical_id")? {
        transaction.execute_batch(
            "ALTER TABLE rollout_files ADD COLUMN physical_id TEXT;
             ALTER TABLE rollout_files ADD COLUMN prior_scope TEXT;
             UPDATE rollout_files AS file SET prior_scope = namespace
             WHERE EXISTS(SELECT 1 FROM rollout_files AS peer
                WHERE peer.namespace = file.namespace
                AND peer.content_length = file.content_length
                AND peer.content_hash <> file.content_hash);",
        )?;
    }
    transaction.execute_batch(
        "INSERT OR IGNORE INTO rollout_replay_evidence SELECT 'codex', * FROM codex_replay_evidence;
         DELETE FROM codex_replay_evidence;
         UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
         WHERE cursor_key GLOB 'claude:*' OR cursor_key GLOB 'opencode:*';",
    )?;
    Ok(())
}

fn schedule_rollout_audits(transaction: &Connection) -> rusqlite::Result<()> {
    transaction.execute_batch(
        "INSERT OR IGNORE INTO rollout_audits
         SELECT file.namespace FROM rollout_files AS file
         WHERE file.cursor_key GLOB 'codex:*' AND file.prior_scope IS NOT file.namespace
         AND EXISTS (SELECT 1 FROM rollout_files AS peer
             WHERE peer.namespace = file.namespace
             AND (peer.content_length <> file.content_length
                  OR peer.content_hash <> file.content_hash));",
    )?;
    Ok(())
}

fn restore_retired_names(transaction: &Connection) -> rusqlite::Result<()> {
    if !has_column(transaction, "retired_rollout_files", "name_key")? {
        transaction.execute_batch("ALTER TABLE retired_rollout_files ADD COLUMN name_key TEXT;")?;
    }
    // The origin is recoverable when the old namespace explicitly
    // contains a still-known path key. Other names remain unknown.
    transaction.execute_batch(
        "UPDATE retired_rollout_files AS old SET name_key = (
             SELECT file.name_key FROM rollout_files AS file
             WHERE file.cursor_key = substr(old.namespace, 6, 22) AND file.compressed = 0
               AND (old.namespace = 'file-' || file.cursor_key
                    OR substr(old.namespace, 1, 28) = 'file-' || file.cursor_key || '-')
         ) WHERE old.name_key IS NULL AND old.namespace GLOB 'file-codex:*';",
    )?;
    Ok(())
}

fn review_legacy_cursors(transaction: &Connection) -> rusqlite::Result<()> {
    transaction.execute_batch(
        "DROP INDEX IF EXISTS codex_legacy_guard;
         CREATE INDEX codex_legacy_guard ON sync_cursors(guard)
             WHERE cursor_key GLOB 'codex:*' AND byte_offset > 0
             AND (state NOT GLOB 'rollout-*' OR state = 'rollout-review:');
         UPDATE sync_cursors AS old SET state = 'rollout-review:'
             WHERE old.cursor_key GLOB 'codex:*' AND old.state = 'rollout-retired:'
               AND NOT EXISTS(SELECT 1 FROM legacy_rollout_bindings AS bound
                              WHERE bound.cursor_key = old.cursor_key)
               AND EXISTS(SELECT 1 FROM usage_events WHERE source = 'codex'
                       AND (event_key GLOB 'offset:16:*' OR event_key GLOB 'event:16:*'
                         OR event_key GLOB 'snapshot:16:*' OR event_key GLOB 'response:16:*'));
         INSERT OR IGNORE INTO rollout_audits
            SELECT archive.namespace FROM rollout_files AS archive
            JOIN rollout_files AS plain USING (namespace)
            WHERE archive.cursor_key GLOB 'codex:*'
              AND archive.compressed = 1 AND plain.compressed = 0
              AND archive.prior_scope IS NOT archive.namespace
              AND plain.prior_scope IS NOT plain.namespace
              AND (archive.content_length <> plain.content_length
                OR archive.content_hash <> plain.content_hash);",
    )?;
    Ok(())
}

// Decode only the three fields present in the v2 cursor. Future parser changes
// must not invalidate evidence stored by previous releases.
fn fork_from_checkpoint(checkpoint: &str) -> Option<CodexFork> {
    #[derive(serde::Deserialize)]
    struct Checkpoint {
        codex: Ancestry,
    }
    #[derive(serde::Deserialize)]
    struct Ancestry {
        thread: String,
        inherited_thread: String,
        inherited_before: u64,
    }
    let saved = serde_json::from_str::<Checkpoint>(checkpoint.strip_prefix("rollout-v2:")?)
        .ok()?
        .codex;
    Some(CodexFork {
        thread: saved.thread,
        parent: saved.inherited_thread,
        cutoff: saved.inherited_before,
    })
}

impl UsageBatch<'_> {
    fn load_codex_forks(&self) -> rusqlite::Result<()> {
        let mut statement = self.0.prepare_cached(
            "SELECT state FROM sync_cursors WHERE cursor_key GLOB 'codex:*' AND state LIKE 'rollout-v2:%'",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(fork) = fork_from_checkpoint(row.get_ref(0)?.as_str().unwrap_or_default()) {
                self.record_codex_fork(&fork)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(db: &Connection) -> u32 {
        db.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn v4_replay_repairs_run_before_workspace_version_triggers() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "PRAGMA user_version=4;
             INSERT INTO usage_events(source,event_key,timestamp,input_tokens) VALUES ('codex','old',1,5);
             INSERT INTO rollout_replay_evidence(source,legacy_key,event_key,timestamp,input_tokens)
             VALUES ('codex','old','new',1,5);"
        ).unwrap();
        initialize(&mut db).unwrap();
        assert_eq!(version(&db), VERSION);
        assert!(has_column(&db, "gemini_attribution", "session_key").unwrap());
    }

    #[test]
    fn failed_index_creation_rolls_back_all_repairs_and_retries() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO sync_cursors VALUES ('claude:test', 9, 'old', 'old');
             INSERT INTO sync_cursors VALUES ('agy:test', 17, 'old', 'snapshot:proof');
             INSERT INTO usage_events (source,event_key,timestamp,source_revision)
                 VALUES ('gemini','shared',12,21);
             CREATE TABLE usage_by_tokens (name TEXT);",
        )
        .unwrap();
        let revision = |db: &Connection| {
            db.query_row(
                "SELECT source_revision FROM usage_events WHERE source='gemini'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        let cursor = |db: &Connection, key: &str| {
            db.query_row(
                "SELECT byte_offset,guard FROM sync_cursors WHERE cursor_key = ?1",
                [key],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap()
        };
        assert!(initialize(&mut db).is_err());
        assert!(!has_column(&db, "usage_events", "token_order").unwrap());
        assert_eq!(version(&db), 0);
        assert_eq!(revision(&db), 21);
        assert_eq!(cursor(&db, "claude:test"), (9, "old".into()));
        db.execute_batch("DROP TABLE usage_by_tokens").unwrap();
        for _ in 0..2 {
            initialize(&mut db).unwrap();
            assert!(has_column(&db, "usage_events", "token_order").unwrap());
            assert_eq!(version(&db), VERSION);
            assert_eq!(revision(&db), GEMINI_JSONL_PRIORITY + 10);
            assert_eq!(cursor(&db, "claude:test"), (0, String::new()));
            assert_eq!(cursor(&db, "agy:test"), (17, "snapshot:proof".into()));
        }
    }

    #[test]
    fn newer_database_is_not_changed_by_an_older_writer() {
        let mut db = Connection::open_in_memory().unwrap();
        db.pragma_update(None, "user_version", VERSION + 1).unwrap();
        assert!(initialize(&mut db).is_err());
        assert_eq!(version(&db), VERSION + 1);
        assert!(!has_column(&db, "usage_events", "source").unwrap());
    }

    #[test]
    fn newer_schema_is_rejected_by_new_and_existing_report_readers() {
        use crate::domain::{Query, UsageOptions, UsagePosition};
        use crate::store::{ReportReader, Store};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("高版本 数据库.sqlite3");
        let writer = Store::open(&path).unwrap();
        let reader = ReportReader::open(&path).unwrap();
        let query = Query::default();
        let before = reader.report(&query, false).unwrap();
        writer
            .connection
            .pragma_update(None, "user_version", VERSION + 1)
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
        let db = Connection::open(&path).unwrap();
        assert_eq!(version(&db), VERSION + 1);
        db.pragma_update(None, "user_version", VERSION).unwrap();
        assert_eq!(reader.report(&query, false).unwrap(), before);
    }

    #[test]
    fn legacy_fork_reader_does_not_require_current_parser_state() {
        let value = r#"rollout-v2:{"codex":{"thread":"child","inherited_thread":"parent","inherited_before":4}}"#;
        let fork = fork_from_checkpoint(value).unwrap();
        assert_eq!(
            (fork.thread.as_str(), fork.parent.as_str(), fork.cutoff),
            ("child", "parent", 4)
        );
        assert!(fork_from_checkpoint(r#"rollout-v2:{"codex":{"thread":"child"}}"#).is_none());
        assert!(fork_from_checkpoint(&value.replace("v2", "v5")).is_none());
    }
}
