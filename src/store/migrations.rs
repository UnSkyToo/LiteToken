use super::UsageBatch;
use crate::ingestion::{CodexFork, GEMINI_JSONL_PRIORITY};
use rusqlite::Connection;
pub(super) const SCHEMA: &str = include_str!("schema.sql");
const USAGE_SCHEMA_VERSION: u32 = 5;
pub(super) fn initialize(connection: &mut Connection) -> rusqlite::Result<()> {
    connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    connection.execute_batch(SCHEMA)?;
    let has_extended = usage_column_exists(connection, "cache_write_extended_tokens")?;
    let has_cost = usage_column_exists(connection, "recorded_cost_units")?;
    let has_revision = usage_column_exists(connection, "source_revision")?;
    let schema: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !has_extended || !has_cost || !has_revision || schema < USAGE_SCHEMA_VERSION {
        let transaction = connection.transaction()?;
        if !has_extended {
            transaction.execute_batch(
                "ALTER TABLE usage_events ADD COLUMN cache_write_extended_tokens INTEGER;
                 UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
                 WHERE cursor_key LIKE 'claude:%';",
            )?;
        }
        if !has_cost {
            transaction
                .execute_batch("ALTER TABLE usage_events ADD COLUMN recorded_cost_units TEXT;")?;
        }
        if !has_revision {
            transaction
                .execute_batch("ALTER TABLE usage_events ADD COLUMN source_revision INTEGER;")?;
        }
        if schema == 0 {
            // Old Gemini revisions encoded the format only in their low bit.
            // Keep the stored provenance even if the original JSONL is gone.
            transaction.execute(
                "UPDATE usage_events SET source_revision = MIN(source_revision / 2, ?1 - 1)
                    + CASE WHEN source_revision % 2 = 1 THEN ?1 ELSE 0 END
                 WHERE source = 'gemini' AND source_revision IS NOT NULL",
                [GEMINI_JSONL_PRIORITY],
            )?;
            transaction.execute_batch(
                "UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
                 WHERE cursor_key GLOB 'claude:*' OR cursor_key GLOB 'opencode:*'
                    OR cursor_key GLOB 'gemini:*' OR cursor_key GLOB 'agy:*';",
            )?;
        }
        if schema < 2 {
            let has_model: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('claude_fragments') WHERE name = 'model')",
                [], |row| row.get(0),
            )?;
            if !has_model {
                transaction.execute_batch("ALTER TABLE claude_fragments ADD COLUMN model TEXT;")?;
            }
            let has_file_id: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('rollout_files') WHERE name = 'physical_id')",
                [], |row| row.get(0),
            )?;
            if !has_file_id {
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
                "CREATE INDEX IF NOT EXISTS rollout_by_physical_id ON rollout_files (physical_id)
                 WHERE physical_id IS NOT NULL;",
            )?;
            transaction.execute_batch(
                "INSERT OR IGNORE INTO rollout_replay_evidence SELECT 'codex', * FROM codex_replay_evidence;
                 DELETE FROM codex_replay_evidence;
                 UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
                 WHERE cursor_key GLOB 'claude:*' OR cursor_key GLOB 'opencode:*';",
            )?;
        }
        if schema < 3 {
            transaction.execute_batch(
                "INSERT OR IGNORE INTO rollout_audits
                 SELECT file.namespace FROM rollout_files AS file
                 WHERE file.cursor_key GLOB 'codex:*' AND file.prior_scope IS NOT file.namespace
                 AND EXISTS (SELECT 1 FROM rollout_files AS peer
                     WHERE peer.namespace = file.namespace
                     AND (peer.content_length <> file.content_length
                          OR peer.content_hash <> file.content_hash));",
            )?;
        }
        if schema < 4 {
            let has_retired_name: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('retired_rollout_files') WHERE name = 'name_key')",
                [], |row| row.get(0),
            )?;
            if !has_retired_name {
                transaction
                    .execute_batch("ALTER TABLE retired_rollout_files ADD COLUMN name_key TEXT;")?;
            }
            // The origin is recoverable when the old namespace explicitly
            // contains a still-known path key. Other names remain unknown.
            transaction.execute_batch(
                "UPDATE retired_rollout_files AS old SET name_key = (
                     SELECT file.name_key FROM rollout_files AS file
                     WHERE file.cursor_key = substr(old.namespace, 6, 22) AND file.compressed = 0
                       AND (old.namespace = 'file-' || file.cursor_key
                            OR substr(old.namespace, 1, 28) = 'file-' || file.cursor_key || '-')
                 ) WHERE old.name_key IS NULL AND old.namespace GLOB 'file-codex:*';
                 CREATE INDEX IF NOT EXISTS retired_rollout_by_name
                 ON retired_rollout_files(name_key) WHERE name_key IS NOT NULL;",
            )?;
        }
        if schema < 5 {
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
        }
        if schema < USAGE_SCHEMA_VERSION {
            transaction.pragma_update(None, "user_version", USAGE_SCHEMA_VERSION)?;
            let batch = UsageBatch(transaction);
            batch.repair_replay_evidence()?;
            batch.repair_retired_archive_copies()?;
            batch.load_codex_observations()?;
            batch.load_codex_forks()?;
            batch.repair_codex_ordinals()?;
            batch.0.commit()?;
        } else {
            transaction.commit()?;
        }
    }
    Ok(())
}

fn usage_column_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('usage_events') WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )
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
