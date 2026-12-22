use rusqlite::{OptionalExtension, Row, params};

use crate::domain::{Source, Tokens, UsageEvent};

use super::{Store, UsageBatch, decode_count};

pub(crate) struct RolloutIdentity {
    pub namespace: String,
    pub length: u64,
    pub hash: u64,
    pub physical_id: Option<String>,
    pub prior_scope: Option<String>,
}

pub(crate) struct SavedRollout {
    pub cursor_key: String,
    pub identity: RolloutIdentity,
}

impl Store {
    pub(crate) fn rollout_identity(&self, key: &str) -> rusqlite::Result<Option<RolloutIdentity>> {
        self.connection
            .prepare_cached(
                "SELECT namespace, content_length, content_hash, physical_id, prior_scope
             FROM rollout_files WHERE cursor_key = ?1",
            )?
            .query_row([key], read_identity)
            .optional()
    }

    pub(crate) fn saved_archives_in_scope(
        &self,
        scope: &str,
    ) -> rusqlite::Result<Vec<SavedRollout>> {
        self.connection.prepare_cached(
            "SELECT namespace, content_length, content_hash, physical_id, prior_scope, cursor_key
             FROM rollout_files WHERE namespace = ?1 AND compressed = 1
               ORDER BY content_length DESC",
        )?.query_map([scope], read_saved_rollout)?.collect()
    }

    pub(crate) fn saved_plain_rollouts(&self, name: &str) -> rusqlite::Result<Vec<SavedRollout>> {
        self.connection.prepare_cached(
            "SELECT namespace, content_length, content_hash, physical_id, prior_scope, cursor_key
             FROM rollout_files AS file WHERE name_key = ?1 AND compressed = 0
             UNION ALL
             SELECT namespace, content_length, content_hash, physical_id, prior_scope, ''
             FROM retired_rollout_files WHERE name_key = ?1",
        )?.query_map([name], read_saved_rollout)?.collect()
    }

    pub(crate) fn has_archive_prefix(
        &self,
        namespace: &str,
        length: u64,
        hash: u64,
    ) -> rusqlite::Result<bool> {
        self.connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM rollout_archive_prefixes
                WHERE namespace = ?1 AND byte_offset = ?2 AND content_hash = ?3)",
            )?
            .query_row(
                params![namespace, file_length(length)?, hash as i64],
                |row| row.get(0),
            )
    }

    pub(crate) fn rollout_peers(
        &self,
        name: &str,
        compressed: bool,
        physical_id: Option<&str>,
    ) -> rusqlite::Result<Vec<SavedRollout>> {
        // Matching physical IDs survive moves. Content alone identifies a
        // compressed copy, while independent plain files keep their identities.
        self.connection
            .prepare_cached(
                "SELECT namespace, content_length, content_hash, physical_id, prior_scope, cursor_key FROM (
                    SELECT namespace, content_length, content_hash, physical_id, prior_scope, cursor_key
                    FROM rollout_files AS peer
                    WHERE (physical_id = ?3 OR
                    (name_key = ?1 AND (?2 OR (compressed = 1 AND NOT EXISTS (
                        SELECT 1 FROM rollout_files AS plain
                        WHERE plain.namespace = peer.namespace AND plain.compressed = 0)))))
                    UNION
                    SELECT namespace, content_length, content_hash, physical_id, prior_scope, ''
                    FROM retired_rollout_files
                    WHERE physical_id = ?3
                 ) ORDER BY (physical_id = ?3) DESC, content_length DESC",
            )?
            .query_map(params![name, compressed, physical_id], read_saved_rollout)?
            .collect()
    }
}

impl UsageBatch<'_> {
    pub(crate) fn record_archive_prefixes(
        &self,
        namespace: &str,
        prefixes: &[(u64, u64)],
    ) -> rusqlite::Result<()> {
        let mut statement = self
            .0
            .prepare_cached("INSERT OR IGNORE INTO rollout_archive_prefixes VALUES (?1, ?2, ?3)")?;
        for &(offset, hash) in prefixes {
            statement.execute(params![namespace, file_length(offset)?, hash as i64])?;
        }
        Ok(())
    }

    pub(super) fn merge_verified_archive_copy(
        &self,
        old_key: &str,
        key: &str,
    ) -> rusqlite::Result<usize> {
        if old_key == key {
            return Ok(0);
        }
        let observed: bool = self
            .0
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM codex_response_observations WHERE event_key = ?1)",
            )?
            .query_row([old_key], |row| row.get(0))?;
        if observed {
            return Ok(0);
        }
        let previous = self
            .0
            .prepare_cached(
                "SELECT event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                    cache_read_tokens, cache_write_tokens, cache_write_extended_tokens
             FROM usage_events WHERE source = 'codex' AND event_key = ?1",
            )?
            .query_row([old_key], |row| read_rollout_event(Source::Codex, row))
            .optional()?;
        let Some(mut previous) = previous else {
            return Ok(0);
        };
        // Preserve counters that were imported from a fuller copy of the response.
        previous.key = key.to_owned();
        let changed = self.write(&[previous])?;
        Ok(changed
            + self
                .0
                .prepare_cached(
                    "DELETE FROM usage_events WHERE source = 'codex' AND event_key = ?1",
                )?
                .execute([old_key])?)
    }

    pub(crate) fn record_rollout(
        &self,
        key: &str,
        name: &str,
        compressed: bool,
        identity: &RolloutIdentity,
    ) -> rusqlite::Result<()> {
        // Keep the old handle discoverable if a moved file is visited after its replacement.
        self.0
            .prepare_cached(
                "INSERT INTO retired_rollout_files
                (physical_id, namespace, content_length, content_hash, prior_scope, name_key)
             SELECT physical_id, namespace, content_length, content_hash, prior_scope,
                    CASE WHEN compressed = 0 THEN name_key END
             FROM rollout_files WHERE cursor_key = ?1 AND physical_id IS NOT NULL
                 AND (physical_id IS NOT ?2 OR (namespace <> ?3 AND namespace IS NOT ?4
                     AND (content_length <> ?5 OR content_hash <> ?6)))
             ON CONFLICT (physical_id, namespace) DO UPDATE SET
                 content_length = excluded.content_length,
                 content_hash = excluded.content_hash,
                 prior_scope = excluded.prior_scope,
                 name_key = excluded.name_key
             WHERE excluded.content_length >= retired_rollout_files.content_length",
            )?
            .execute(params![
                key,
                identity.physical_id,
                identity.namespace,
                identity.prior_scope,
                file_length(identity.length)?,
                identity.hash as i64,
            ])?;
        self.0
            .prepare_cached(
                "INSERT INTO rollout_files
                  (cursor_key, name_key, namespace, compressed, content_length, content_hash,
                   physical_id, prior_scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(cursor_key) DO UPDATE SET
                namespace = excluded.namespace,
                content_length = excluded.content_length,
                content_hash = excluded.content_hash,
                physical_id = excluded.physical_id,
                prior_scope = excluded.prior_scope",
            )?
            .execute(params![
                key,
                name,
                identity.namespace,
                compressed,
                file_length(identity.length)?,
                identity.hash as i64,
                identity.physical_id,
                identity.prior_scope,
            ])?;
        Ok(())
    }
}

fn read_identity(row: &Row<'_>) -> rusqlite::Result<RolloutIdentity> {
    let length: i64 = row.get(1)?;
    Ok(RolloutIdentity {
        namespace: row.get(0)?,
        length: u64::try_from(length)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, length))?,
        hash: row.get::<_, i64>(2)? as u64,
        physical_id: row.get(3)?,
        prior_scope: row.get(4)?,
    })
}

fn read_saved_rollout(row: &Row<'_>) -> rusqlite::Result<SavedRollout> {
    Ok(SavedRollout {
        identity: read_identity(row)?,
        cursor_key: row.get(5)?,
    })
}

pub(super) fn read_rollout_event(source: Source, row: &Row<'_>) -> rusqlite::Result<UsageEvent> {
    Ok(UsageEvent {
        source,
        key: row.get(0)?,
        timestamp: row.get(1)?,
        model: row.get(2)?,
        tokens: Tokens {
            input: decode_count(row.get(3)?),
            output: decode_count(row.get(4)?),
            total: decode_count(row.get(5)?),
            cache_read: decode_count(row.get(6)?),
            cache_write: decode_count(row.get(7)?),
            cache_write_extended: decode_count(row.get(8)?),
        },
        recorded_cost: None,
        revision: None,
    })
}

fn file_length(length: u64) -> rusqlite::Result<i64> {
    i64::try_from(length).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}
