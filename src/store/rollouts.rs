use rusqlite::{OptionalExtension, Row, params};

use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::scoped_key;

use super::{Store, UsageBatch, decode_count, encode_count};

pub(crate) struct RolloutIdentity {
    pub namespace: String,
    pub length: u64,
    pub hash: u64,
    pub physical_id: Option<String>,
    pub prior_scope: Option<String>,
}

pub(crate) struct LegacyCodexCursor {
    pub cursor_key: String,
    pub length: u64,
    pub guard: String,
    pub scope: Option<String>,
    pub review: bool,
}

pub(crate) struct SavedRollout {
    pub cursor_key: String,
    pub identity: RolloutIdentity,
}

impl Store {
    pub(crate) fn legacy_codex_cursors(
        &self,
        created: u128,
        length: u64,
    ) -> rusqlite::Result<Vec<LegacyCodexCursor>> {
        self.connection
            .prepare_cached(
                "SELECT cursor_key, byte_offset, guard, scope, state = 'rollout-review:' FROM sync_cursors
             LEFT JOIN legacy_rollout_bindings USING (cursor_key)
             WHERE cursor_key GLOB 'codex:*' AND byte_offset > 0
                 AND (state NOT GLOB 'rollout-*' OR state = 'rollout-review:')
                 AND guard GLOB ?1 AND byte_offset <= ?2",
            )?
            .query_map(
                params![format!("{created:x}:*"), file_length(length)?],
                read_legacy_cursor,
            )?
            .collect()
    }

    pub(crate) fn legacy_archive_cursor(
        &self,
        guard: &str,
    ) -> rusqlite::Result<Option<LegacyCodexCursor>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT cursor_key, byte_offset, guard, scope, state = 'rollout-review:' FROM sync_cursors
             LEFT JOIN legacy_rollout_bindings USING (cursor_key)
             WHERE cursor_key GLOB 'codex:*' AND byte_offset > 0
                 AND (state NOT GLOB 'rollout-*' OR state = 'rollout-review:')
                 AND guard = ?1 LIMIT 2",
        )?;
        let mut rows = statement.query([guard])?;
        let candidate = rows.next()?.map(read_legacy_cursor).transpose()?;
        Ok(if rows.next()?.is_none() {
            candidate
        } else {
            None
        })
    }

    pub(crate) fn legacy_repair_cursors(&self) -> rusqlite::Result<Vec<LegacyCodexCursor>> {
        let review_pending: bool = self
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM sync_cursors WHERE cursor_key GLOB 'codex:*'
                            AND byte_offset > 0 AND state = 'rollout-review:')",
            )?
            .query_row([], |row| row.get(0))?;
        if !review_pending {
            return Ok(Vec::new());
        }
        self.connection.prepare_cached(
            "SELECT cursor_key, byte_offset, guard, scope, state = 'rollout-review:' FROM sync_cursors
             LEFT JOIN legacy_rollout_bindings USING (cursor_key)
             WHERE cursor_key GLOB 'codex:*' AND byte_offset > 0 AND guard <> ''
                AND (state NOT GLOB 'rollout-*' OR state IN ('rollout-review:', 'rollout-retired:'))",
        )?.query_map([], read_legacy_cursor)?.collect()
    }

    pub(crate) fn remember_legacy_scopes(
        &mut self,
        proofs: &[(String, String)],
    ) -> rusqlite::Result<()> {
        if proofs.is_empty() {
            return Ok(());
        }
        let batch = self.begin_batch()?;
        for (key, scope) in proofs {
            batch.bind_legacy_scope(key, scope)?;
        }
        batch.0.commit()
    }

    pub(crate) fn legacy_event_scopes(
        &self,
        event: &UsageEvent,
        legacy_key: &str,
    ) -> rusqlite::Result<Vec<String>> {
        let Some((kind, scoped)) = legacy_key.split_once(":16:") else {
            return Ok(Vec::new());
        };
        let Some(suffix) = scoped.get(16..) else {
            return Ok(Vec::new());
        };
        self.connection
            .prepare_cached(
                "SELECT substr(event_key, length(?9) + 1, 16) FROM usage_events
             WHERE source = 'codex' AND timestamp = ?1 AND model IS ?2
                AND input_tokens IS ?3 AND output_tokens IS ?4 AND total_tokens IS ?5
                AND cache_read_tokens IS ?6 AND cache_write_tokens IS ?7
                AND cache_write_extended_tokens IS ?8
                AND substr(event_key, 1, length(?9)) = ?9
                AND substr(event_key, length(?9) + 1, 16) NOT GLOB '*[^0-9a-f]*'
                AND substr(event_key, length(?9) + 17) = ?10",
            )?
            .query_map(
                params![
                    event.timestamp,
                    event.model,
                    encode_count(event.tokens.input),
                    encode_count(event.tokens.output),
                    encode_count(event.tokens.total),
                    encode_count(event.tokens.cache_read),
                    encode_count(event.tokens.cache_write),
                    encode_count(event.tokens.cache_write_extended),
                    format!("{kind}:16:"),
                    suffix,
                ],
                |row| row.get(0),
            )?
            .collect()
    }

    pub(crate) fn rollout_identity(&self, key: &str) -> rusqlite::Result<Option<RolloutIdentity>> {
        self.connection
            .prepare_cached(
                "SELECT namespace, content_length, content_hash, physical_id, prior_scope
             FROM rollout_files WHERE cursor_key = ?1",
            )?
            .query_row([key], read_identity)
            .optional()
    }

    pub(crate) fn rollout_audit_files(&self) -> rusqlite::Result<Vec<SavedRollout>> {
        self.connection.prepare_cached(
            "SELECT file.namespace, content_length, content_hash, physical_id, prior_scope, cursor_key
             FROM rollout_audits JOIN rollout_files AS file USING (namespace)
             ORDER BY file.namespace, content_length, cursor_key",
        )?.query_map([], read_saved_rollout)?.collect()
    }

    pub(crate) fn finish_rollout_audit(
        &mut self,
        scope: &str,
        split: bool,
    ) -> rusqlite::Result<()> {
        let transaction = self.connection.transaction()?;
        if split {
            transaction.execute(
                "UPDATE rollout_files SET prior_scope = namespace WHERE namespace = ?1",
                [scope],
            )?;
        }
        transaction.execute("DELETE FROM rollout_audits WHERE namespace = ?1", [scope])?;
        transaction.commit()
    }

    pub(crate) fn rollout_audit_pending(&self, scope: &str) -> rusqlite::Result<bool> {
        self.connection
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM rollout_audits WHERE namespace = ?1)")?
            .query_row([scope], |row| row.get(0))
    }

    pub(crate) fn saved_archives_in_scope(
        &self,
        scope: &str,
    ) -> rusqlite::Result<Vec<SavedRollout>> {
        self.connection.prepare_cached(
            "SELECT namespace, content_length, content_hash, physical_id, prior_scope, cursor_key
             FROM rollout_files WHERE namespace = ?1 AND compressed = 1
               AND prior_scope IS NOT namespace ORDER BY content_length DESC",
        )?.query_map([scope], read_saved_rollout)?.collect()
    }

    pub(crate) fn saved_plain_rollouts(&self, name: &str) -> rusqlite::Result<Vec<SavedRollout>> {
        self.connection.prepare_cached(
            "SELECT namespace, content_length, content_hash, physical_id, prior_scope, cursor_key
             FROM rollout_files AS file WHERE name_key = ?1 AND compressed = 0 AND prior_scope IS NOT namespace
                 AND NOT EXISTS(SELECT 1 FROM rollout_audits WHERE namespace = file.namespace)
             UNION ALL
             SELECT namespace, content_length, content_hash, physical_id, prior_scope, ''
             FROM retired_rollout_files WHERE name_key = ?1 AND prior_scope IS NOT namespace",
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
                    WHERE prior_scope IS NOT namespace AND (physical_id = ?3 OR
                    (name_key = ?1 AND NOT EXISTS(SELECT 1 FROM rollout_audits WHERE namespace = peer.namespace)
                     AND (?2 OR (compressed = 1 AND NOT EXISTS (
                        SELECT 1 FROM rollout_files AS plain
                        WHERE plain.namespace = peer.namespace AND plain.compressed = 0)))))
                    UNION
                    SELECT namespace, content_length, content_hash, physical_id, prior_scope, ''
                    FROM retired_rollout_files
                    WHERE physical_id = ?3 AND prior_scope IS NOT namespace
                 ) ORDER BY (physical_id = ?3) DESC, content_length DESC",
            )?
            .query_map(params![name, compressed, physical_id], read_saved_rollout)?
            .collect()
    }
}

impl UsageBatch<'_> {
    pub(crate) fn bind_legacy_scope(&self, key: &str, scope: &str) -> rusqlite::Result<()> {
        let saved: String = self
            .0
            .prepare_cached(
                "INSERT INTO legacy_rollout_bindings VALUES (?1, ?2)
             ON CONFLICT(cursor_key) DO UPDATE SET scope = legacy_rollout_bindings.scope
             RETURNING scope",
            )?
            .query_row(params![key, scope], |row| row.get(0))?;
        if saved != scope {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }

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

    pub(crate) fn retire_legacy_cursor(&self, key: &str) -> rusqlite::Result<()> {
        self.0
            .prepare_cached(
                "UPDATE sync_cursors SET state = 'rollout-retired:'
             WHERE cursor_key = ?1 AND (state NOT GLOB 'rollout-*' OR state = 'rollout-review:')",
            )?
            .execute([key])?;
        Ok(())
    }

    pub(super) fn replay_inherited_response(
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
        self.0
            .prepare_cached("DELETE FROM codex_response_origins WHERE event_key = ?1")?
            .execute([old_key])?;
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

    pub(super) fn replay_legacy_offset(
        &self,
        event: &UsageEvent,
        legacy: &str,
    ) -> rusqlite::Result<Option<usize>> {
        let source = event.source;
        let Some(old) = self.legacy_event(source, legacy)? else {
            return Ok(None);
        };

        // The former stem-based key could contain the minimum timestamp and
        // maximum counters of several files. Keep its projection until readable
        // logs account for it, then insert their separate events atomically.
        let changed = if may_explain_legacy(&old, event) {
            self.0.prepare_cached(
            "INSERT INTO rollout_replay_evidence VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(source, legacy_key, event_key) DO UPDATE SET
                 timestamp = excluded.timestamp, model = excluded.model,
                 input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
                 total_tokens = excluded.total_tokens, cache_read_tokens = excluded.cache_read_tokens,
                 cache_write_tokens = excluded.cache_write_tokens,
                 cache_write_extended_tokens = excluded.cache_write_extended_tokens",
        )?.execute(params![
            source.id(), legacy, event.key, event.timestamp, event.model,
            encode_count(event.tokens.input), encode_count(event.tokens.output),
            encode_count(event.tokens.total), encode_count(event.tokens.cache_read),
            encode_count(event.tokens.cache_write), encode_count(event.tokens.cache_write_extended),
        ])?;
            0
        } else {
            // Larger counters (or an earlier timestamp) could not have been
            // folded into the old maximum. This event belongs on its own.
            self.remove_evidence(source, legacy, &event.key)?;
            self.write(std::slice::from_ref(event))?
        };
        Ok(Some(
            changed + self.settle_evidence(source, legacy, Some(&old))?,
        ))
    }

    pub(super) fn repair_replay_evidence(&self) -> rusqlite::Result<()> {
        let mut after = (String::new(), String::new());
        loop {
            let groups = self
                .0
                .prepare_cached(
                    "SELECT DISTINCT source, legacy_key FROM rollout_replay_evidence
                 WHERE (source, legacy_key) > (?1, ?2) ORDER BY source, legacy_key LIMIT 256",
                )?
                .query_map(params![after.0, after.1], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let Some(last) = groups.last() else {
                return Ok(());
            };
            after = last.clone();
            for (source, legacy) in groups {
                let source = match source.as_str() {
                    "codex" => Source::Codex,
                    "claude" => Source::Claude,
                    _ => continue,
                };
                let old = self.legacy_event(source, &legacy)?;
                self.settle_evidence(source, &legacy, old.as_ref())?;
            }
        }
    }

    pub(super) fn repair_retired_archive_copies(&self) -> rusqlite::Result<()> {
        // Exact stored digests also prove a copy when the files are offline.
        // Require one original and a scope made solely of equivalent archives.
        let candidates = self.0.prepare_cached(
            "WITH verified AS (
                SELECT archive.namespace AS duplicate_scope, min(old.namespace) AS original_scope
                FROM rollout_files AS archive JOIN retired_rollout_files AS old
                 ON old.name_key = archive.name_key AND old.content_length = archive.content_length
                 AND old.content_hash = archive.content_hash
                WHERE archive.compressed = 1 AND archive.cursor_key GLOB 'codex:*'
                  AND archive.prior_scope IS NULL AND old.prior_scope IS NOT old.namespace
                  AND NOT EXISTS(SELECT 1 FROM rollout_files AS sibling
                      WHERE sibling.namespace = archive.namespace
                        AND (sibling.compressed = 0 OR sibling.prior_scope IS NOT NULL
                             OR sibling.content_length <> archive.content_length
                             OR sibling.content_hash <> archive.content_hash))
                  AND NOT EXISTS(SELECT 1 FROM retired_rollout_files AS variant
                      WHERE variant.namespace = archive.namespace
                        AND (variant.content_length <> archive.content_length
                             OR variant.content_hash <> archive.content_hash))
                GROUP BY archive.namespace HAVING count(DISTINCT old.namespace) = 1
            ) SELECT duplicate_scope, original_scope FROM verified WHERE duplicate_scope <> original_scope",
        )?.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (duplicate, original) in candidates {
            self.rekey_saved_archive(&duplicate, &original)?;
        }
        Ok(())
    }

    fn rekey_saved_archive(&self, duplicate: &str, original: &str) -> rusqlite::Result<()> {
        let ranges = ["offset", "event", "snapshot", "response"].map(|kind| {
            let start = scoped_key(kind, duplicate, "");
            let mut end = start.clone();
            end.pop();
            end.push(';');
            (kind, start, end)
        });
        for (_, start, end) in &ranges {
            let pending: bool = self.0.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM rollout_replay_evidence WHERE source = 'codex'
                  AND ((legacy_key >= ?1 AND legacy_key < ?2) OR (event_key >= ?1 AND event_key < ?2)))",
            )?.query_row(params![start, end], |row| row.get(0))?;
            if pending {
                return Ok(());
            }
        }
        for (kind, start, end) in ranges {
            loop {
                let entries = self.0.prepare_cached(
                    "SELECT event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                            cache_read_tokens, cache_write_tokens, cache_write_extended_tokens
                     FROM usage_events WHERE source = 'codex' AND event_key >= ?1 AND event_key < ?2
                     ORDER BY event_key LIMIT 256",
                )?.query_map(params![start, end], |row| read_rollout_event(Source::Codex, row))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if entries.is_empty() {
                    break;
                }
                for mut event in entries {
                    let key = scoped_key(kind, original, &event.key[start.len()..]);
                    let old = std::mem::replace(&mut event.key, key);
                    self.write(&[event])?;
                    self.0
                        .prepare_cached(
                            "DELETE FROM usage_events WHERE source='codex' AND event_key=?1",
                        )?
                        .execute([old])?;
                }
            }
        }
        self.0
            .prepare_cached(
                "UPDATE rollout_files SET namespace = ?2, prior_scope = ?1 WHERE namespace = ?1",
            )?
            .execute(params![duplicate, original])?;
        Ok(())
    }

    fn legacy_event(&self, source: Source, key: &str) -> rusqlite::Result<Option<UsageEvent>> {
        self.0
            .prepare_cached(
                "SELECT event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                    cache_read_tokens, cache_write_tokens, cache_write_extended_tokens
             FROM usage_events WHERE source = ?1 AND event_key = ?2",
            )?
            .query_row(params![source.id(), key], |row| {
                read_rollout_event(source, row)
            })
            .optional()
    }

    fn settle_evidence(
        &self,
        source: Source,
        legacy: &str,
        old: Option<&UsageEvent>,
    ) -> rusqlite::Result<usize> {
        let mut changes = self.publish_evidence(source, legacy, |event| {
            old.is_none_or(|old| !may_explain_legacy(old, event))
        })?;
        if old.is_none() {
            return Ok(changes);
        }
        let matches: bool = self.0.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM usage_events AS old
             WHERE source = ?1 AND event_key = ?2 AND (
                old.timestamp, old.input_tokens, old.output_tokens, old.total_tokens,
                old.cache_read_tokens, old.cache_write_tokens, old.cache_write_extended_tokens
             ) IS (
                SELECT MIN(timestamp), MAX(input_tokens), MAX(output_tokens), MAX(total_tokens),
                       MAX(cache_read_tokens), MAX(cache_write_tokens), MAX(cache_write_extended_tokens)
                FROM rollout_replay_evidence WHERE source = ?1 AND legacy_key = ?2
             )
             AND (
                (old.model IS NULL AND NOT EXISTS (SELECT 1 FROM rollout_replay_evidence
                     WHERE source = ?1 AND legacy_key = ?2 AND model IS NOT NULL))
                OR EXISTS (SELECT 1 FROM rollout_replay_evidence
                     WHERE source = ?1 AND legacy_key = ?2 AND model = old.model)
             ))",
        )?.query_row(params![source.id(), legacy], |row| row.get(0))?;
        if matches {
            changes += self.publish_evidence(source, legacy, |_| true)?;
            changes += self
                .0
                .prepare_cached("DELETE FROM usage_events WHERE source = ?1 AND event_key = ?2")?
                .execute(params![source.id(), legacy])?;
        }
        Ok(changes)
    }

    fn publish_evidence(
        &self,
        source: Source,
        legacy: &str,
        mut include: impl FnMut(&UsageEvent) -> bool,
    ) -> rusqlite::Result<usize> {
        let mut changes = 0;
        let mut last = String::new();
        loop {
            let events = self
                .0
                .prepare_cached(
                    "SELECT event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
                        cache_read_tokens, cache_write_tokens, cache_write_extended_tokens
                 FROM rollout_replay_evidence WHERE source = ?1 AND legacy_key = ?2
                 AND event_key > ?3 ORDER BY event_key LIMIT 256",
                )?
                .query_map(params![source.id(), legacy, last], |row| {
                    read_rollout_event(source, row)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let Some(end) = events.last() else {
                return Ok(changes);
            };
            last = end.key.clone();
            for event in events.iter().filter(|event| include(event)) {
                changes += self.write(std::slice::from_ref(event))?;
                self.remove_evidence(source, legacy, &event.key)?;
            }
        }
    }

    fn remove_evidence(&self, source: Source, legacy: &str, key: &str) -> rusqlite::Result<()> {
        self.0.prepare_cached(
            "DELETE FROM rollout_replay_evidence WHERE source = ?1 AND legacy_key = ?2 AND event_key = ?3",
        )?.execute(params![source.id(), legacy, key])?;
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

fn read_legacy_cursor(row: &Row<'_>) -> rusqlite::Result<LegacyCodexCursor> {
    Ok(LegacyCodexCursor {
        cursor_key: row.get(0)?,
        length: row.get::<_, i64>(1)? as u64,
        guard: row.get(2)?,
        scope: row.get(3)?,
        review: row.get(4)?,
    })
}

fn may_explain_legacy(old: &UsageEvent, event: &UsageEvent) -> bool {
    let counters = |tokens: Tokens| {
        [
            tokens.input,
            tokens.output,
            tokens.total,
            tokens.cache_read,
            tokens.cache_write,
            tokens.cache_write_extended,
        ]
    };
    event.timestamp >= old.timestamp
        && (old.model.is_some() || event.model.is_none())
        && counters(event.tokens)
            .into_iter()
            .zip(counters(old.tokens))
            .all(|(known, maximum)| known <= maximum)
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
