//! Per-message Gemini evidence. File replacement shares a frozen layer.
//! Either file can later diverge by writing only its changed messages.
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::Attribution;
use crate::ingestion::gemini::{Decision, Observation, projection};
use crate::store::{Store, UsageBatch, decode_count, encode_count};

mod attribution;
mod migration;
pub(in crate::store) use migration::upgrade_gemini;

impl Store {
    // A displaced JSONL can return without a cursor. Its own history must
    // then take precedence over any legacy cursor at the destination. An
    // empty shell left by a path-key migration has no history to preserve.
    pub(crate) fn has_gemini_head(&self, file: &str) -> rusqlite::Result<bool> {
        self.connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM gemini_heads h WHERE h.file_key=?1 AND (
                 EXISTS(SELECT 1 FROM gemini_observations WHERE cursor_key=h.layer_key)
              OR EXISTS(SELECT 1 FROM gemini_parents p WHERE p.layer_key=h.layer_key)))",
            )?
            .query_row([file], |row| row.get(0))
    }

    pub(crate) fn gemini_conflicts(&self) -> rusqlite::Result<u64> {
        self.connection
            .query_row("SELECT count(*) FROM gemini_conflicts", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|n| n as u64)
    }
}

// The prefix is a read accelerator, never the revision authority for v7+
// JSONL. Keep the physical head and its ancestors so replay after a move
// cannot date unchanged observations by the file's new mtime. A path can
// have aliases, and legacy guard-only cursors still carry revision evidence.
fn discard_detached_cursor(db: &Connection, file: &str) -> rusqlite::Result<()> {
    db.prepare_cached(
        "DELETE FROM sync_cursors WHERE cursor_key=?1 AND cursor_key GLOB 'gemini:file:*'
         AND state GLOB 'jsonl-v1:*'
         AND EXISTS(SELECT 1 FROM gemini_heads WHERE file_key=?1)
         AND NOT EXISTS(SELECT 1 FROM gemini_locations WHERE file_key=?1)",
    )?
    .execute([file])?;
    Ok(())
}

pub(in crate::store) fn compact_gemini_cursors(db: &Connection) -> rusqlite::Result<()> {
    let mut files =
        db.prepare("SELECT file_key FROM gemini_heads WHERE file_key GLOB 'gemini:file:*'")?;
    let mut rows = files.query([])?;
    while let Some(row) = rows.next()? {
        discard_detached_cursor(db, &row.get::<_, String>(0)?)?;
    }
    Ok(())
}

fn head(db: &Connection, file: &str) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT layer_key FROM gemini_heads WHERE file_key=?1")?
        .query_row([file], |row| row.get(0))
        .optional()
}

fn set_head(db: &Connection, file: &str, layer: &str) -> rusqlite::Result<()> {
    db.prepare_cached(
        "INSERT INTO gemini_heads VALUES(?1,?2)
        ON CONFLICT(file_key) DO UPDATE SET layer_key=excluded.layer_key",
    )?
    .execute(params![file, layer])?;
    Ok(())
}

fn writable_layer(
    db: &Connection,
    file: &str,
    path: &str,
    layer: &str,
) -> rusqlite::Result<String> {
    // A head with children is also immutable, even after its last direct
    // reference moves. No references or messages are copied on a fork.
    let shared: bool = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM gemini_heads WHERE layer_key=?1 AND file_key<>?2)
             OR EXISTS(SELECT 1 FROM gemini_locations WHERE layer_key=?1 AND path_key<>?3)
             OR EXISTS(SELECT 1 FROM gemini_parents WHERE parent_key=?1)",
        )?
        .query_row(params![layer, file, path], |row| row.get(0))?;
    if !shared {
        return Ok(layer.to_owned());
    }
    let child: String = db.query_row(
        "INSERT INTO gemini_parents VALUES ('layer:'||hex(randomblob(16)),?1) RETURNING layer_key",
        [layer],
        |row| row.get(0),
    )?;
    set_head(db, file, &child)?;
    db.execute(
        "UPDATE gemini_locations SET layer_key=?2 WHERE path_key=?1",
        params![path, child],
    )?;
    Ok(child)
}

const PREPARE_RECHECK: &str = "CREATE TEMP TABLE IF NOT EXISTS gemini_recheck (
    event_key TEXT PRIMARY KEY
) WITHOUT ROWID;";

// Walk the branch once per file, not once per replayed message. The event
// index then probes only versions of that ID, and depth selects the nearest
// ancestor, even when an older layer has a higher revision. Unbranched
// histories can go directly to the observation primary key.
fn prepare_ancestry(db: &Connection, layer: &str) -> rusqlite::Result<bool> {
    db.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS gemini_chain (
            layer TEXT PRIMARY KEY, depth INTEGER NOT NULL
         ) WITHOUT ROWID;
         DELETE FROM temp.gemini_chain;",
    )?;
    let layers = db
        .prepare_cached(
            "WITH RECURSIVE chain(layer,depth) AS (
            VALUES(?1,0)
            UNION ALL SELECT parent_key,depth+1 FROM gemini_parents JOIN chain ON layer_key=layer
         ) INSERT INTO temp.gemini_chain SELECT * FROM chain",
        )?
        .execute([layer])?;
    Ok(layers > 1)
}

// A move back and forth can leave a chain of empty, unreferenced layers.
// Once its last observation was unreachable, the layer can be bypassed.
fn bypass_empty_layer(db: &Connection, layer: &str) -> rusqlite::Result<()> {
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM gemini_observations WHERE cursor_key=?1)",
        [layer],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    let parent: Option<String> = db
        .query_row(
            "DELETE FROM gemini_parents WHERE layer_key=?1 RETURNING parent_key",
            [layer],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(parent) = parent {
        db.execute(
            "UPDATE gemini_parents SET parent_key=?2 WHERE parent_key=?1",
            params![layer, parent],
        )?;
    } else {
        db.execute("DELETE FROM gemini_parents WHERE parent_key=?1", [layer])?;
    }
    Ok(())
}

impl UsageBatch<'_> {
    pub(crate) fn bind_gemini_location(
        &self,
        path: &str,
        key: &str,
        inherit: Option<&str>,
    ) -> rusqlite::Result<()> {
        let db = &self.0;
        let binding: Option<(String, String)> = db
            .query_row(
                "SELECT file_key,layer_key FROM gemini_locations WHERE path_key=?1",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (displaced, frozen) = binding.unzip();
        if let Some(layer) = &frozen
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM gemini_heads WHERE layer_key=?1)",
                [layer],
                |r| r.get::<_, bool>(0),
            )?
        {
            // This path was the only kind of reference keeping a former
            // version alive. Rebinding may revive it or release the last pin.
            db.execute_batch(PREPARE_RECHECK)?;
            db.execute(
                "WITH RECURSIVE chain(layer) AS (
                    VALUES(?1) UNION ALL SELECT parent_key FROM gemini_parents JOIN chain ON layer_key=layer
                 ) INSERT OR IGNORE INTO temp.gemini_recheck
                   SELECT event_key FROM chain JOIN gemini_observations ON cursor_key=layer
                   WHERE timestamp IS NOT NULL",
                [layer],
            )?;
        }
        // Physical identity wins on a move. A newly arrived file inherits
        // the layer last *seen here*, never the old file's mutable head.
        let mut layer = head(db, key)?;
        if frozen.is_none()
            && inherit == Some(path)
            && path != key
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM gemini_observations WHERE cursor_key=?1)",
                [path],
                |r| r.get::<_, bool>(0),
            )?
        {
            // Upgrade a legacy path-based cursor with no physical binding.
            layer = Some(path.to_owned());
        }
        let layer = layer.or(frozen).unwrap_or_else(|| key.to_owned());
        set_head(db, key, &layer)?;
        db.execute(
            "INSERT INTO gemini_locations(path_key,file_key,layer_key) VALUES (?1,?2,?3)
             ON CONFLICT(path_key) DO UPDATE SET file_key=excluded.file_key,layer_key=excluded.layer_key",
            params![path, key,layer],
        )?;
        if let Some(old) = displaced
            && old != key
        {
            discard_detached_cursor(db, &old)?;
            self.retire_detached_gemini(&old, path)?;
        }
        Ok(())
    }

    pub(crate) fn stage_gemini(&self, events: &[UsageEvent]) -> rusqlite::Result<()> {
        self.0.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS gemini_pending (
                event_key TEXT PRIMARY KEY, projection INTEGER, revision INTEGER,
                timestamp INTEGER, model TEXT, model_revision INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, total_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, explicit_model INTEGER
            ) WITHOUT ROWID;",
        )?;
        let mut stage = self.0.prepare_cached(
            "INSERT INTO temp.gemini_pending VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?5 IS NOT NULL)
             ON CONFLICT(event_key) DO UPDATE SET
                explicit_model=excluded.explicit_model,
                timestamp=excluded.timestamp, model=coalesce(excluded.model,gemini_pending.model),
                model_revision=coalesce(excluded.model_revision,gemini_pending.model_revision),
                input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens,
                total_tokens=excluded.total_tokens, cache_read_tokens=excluded.cache_read_tokens,
                cache_write_tokens=excluded.cache_write_tokens, revision=excluded.revision,
                projection=excluded.projection",
        )?;
        for event in events {
            let tokens = event.tokens;
            stage.execute(params![
                event.key,
                projection(event),
                event.revision,
                event.timestamp,
                event.model,
                event.model.as_ref().and(event.revision),
                encode_count(tokens.input),
                encode_count(tokens.output),
                encode_count(tokens.total),
                encode_count(tokens.cache_read),
                encode_count(tokens.cache_write),
            ])?;
        }
        Ok(())
    }

    pub(crate) fn publish_gemini(
        &self,
        file: &str,
        path: &str,
        scope: &Attribution,
        append: bool,
    ) -> rusqlite::Result<usize> {
        let db = &self.0;
        db.execute_batch(PREPARE_RECHECK)?;
        let layer = head(db, file)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let branched = prepare_ancestry(db, &layer)?;
        let direct = (!branched).then_some(&layer);
        let mut messages = db.prepare_cached("SELECT * FROM temp.gemini_pending")?;
        let mut prior = db.prepare_cached(
            "SELECT event_key,projection,revision,timestamp,model,model_revision,
                 input_tokens,output_tokens,total_tokens,cache_read_tokens,cache_write_tokens
             FROM gemini_observations WHERE event_key=?2 AND cursor_key=coalesce(?1,(
                 SELECT cursor_key FROM gemini_observations CROSS JOIN temp.gemini_chain
                 WHERE event_key=?2 AND cursor_key=layer ORDER BY depth LIMIT 1
             ))",
        )?;
        let mut observe = db.prepare_cached(
            "INSERT OR REPLACE INTO gemini_observations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        let mut changed = 0;
        let mut rows = messages.query([])?;
        let mut writable = None;
        while let Some(row) = rows.next()? {
            let mut next = observation(row)?;
            let mut previous = prior.query(params![direct, next.event.key])?;
            if let Some(old) = previous.next()? {
                if old.get::<_, Option<i64>>(3)?.is_none() {
                    if old.get::<_, i64>(1)? == next.raw {
                        next.event.revision = old.get(2)?;
                        next.model_revision = next.event.model.as_ref().and(next.event.revision);
                    }
                } else if !next.reconcile(&observation(old)?, row.get(11)?) {
                    continue;
                }
            }
            drop(previous);
            if writable.is_none() {
                writable = Some(writable_layer(db, file, path, &layer)?);
            }
            let event = &next.event;
            let t = event.tokens;
            observe.execute(params![
                writable,
                event.key,
                next.raw,
                event.revision,
                event.timestamp,
                event.model,
                next.model_revision,
                encode_count(t.input),
                encode_count(t.output),
                encode_count(t.total),
                encode_count(t.cache_read),
                encode_count(t.cache_write),
            ])?;
            db.prepare_cached(
                "DELETE FROM gemini_observations WHERE cursor_key='legacy' AND event_key=?1
                 AND (revision IS NULL OR revision<?2 OR
                      (revision=?2 AND (timestamp,input_tokens,output_tokens,total_tokens,
                         coalesce(cache_read_tokens,?9)) IS (?4,?5,?6,?7,coalesce(?8,?9))))
                 AND (model IS NULL OR model_revision<=?3)",
            )?
            .execute(params![
                event.key,
                event.revision,
                next.model_revision,
                event.timestamp,
                encode_count(t.input),
                encode_count(t.output),
                encode_count(t.total),
                encode_count(t.cache_read),
                encode_count(Some(0))
            ])?;
            db.prepare_cached("INSERT OR IGNORE INTO temp.gemini_recheck VALUES (?1)")?
                .execute([&event.key])?;
        }
        let mut recheck = db.prepare_cached("SELECT event_key FROM temp.gemini_recheck")?;
        let mut rows = recheck.query([])?;
        while let Some(row) = rows.next()? {
            changed += self.resolve_gemini(&row.get::<_, String>(0)?)?;
        }
        db.execute("DELETE FROM temp.gemini_recheck", [])?;
        self.publish_gemini_attribution(file, scope, append)?;
        db.execute("DELETE FROM temp.gemini_pending", [])?;
        Ok(changed)
    }

    fn resolve_gemini(&self, key: &str) -> rusqlite::Result<usize> {
        // Offline files retain heads. A base row is disposable only after
        // every branch has replaced this message, even if the file moved.
        let mut prune=self.0.prepare_cached(
            "DELETE FROM gemini_observations AS o WHERE event_key=?1 AND NOT EXISTS (
                WITH RECURSIVE visible(layer) AS (
                    SELECT o.cursor_key
                    UNION ALL SELECT layer_key FROM gemini_parents JOIN visible ON parent_key=layer
                    WHERE NOT EXISTS (SELECT 1 FROM gemini_observations WHERE cursor_key=layer_key AND event_key=?1)
                ) SELECT 1 FROM visible
                  WHERE EXISTS(SELECT 1 FROM gemini_heads WHERE layer_key=layer)
                     OR EXISTS(SELECT 1 FROM gemini_locations WHERE layer_key=layer)
             ) RETURNING cursor_key",
        )?;
        let mut discarded = prune.query([key])?;
        while let Some(row) = discarded.next()? {
            bypass_empty_layer(&self.0, &row.get::<_, String>(0)?)?;
        }
        // Frozen paths are comparison baselines. Only observations still
        // visible through a physical file may participate in the decision.
        let mut statement = self.0.prepare_cached(
            "SELECT event_key,projection,revision,timestamp,model,model_revision,
                input_tokens,output_tokens,total_tokens,cache_read_tokens,cache_write_tokens
             FROM gemini_observations o WHERE event_key=?1 AND timestamp IS NOT NULL
             AND EXISTS (
                WITH RECURSIVE visible(layer) AS (
                    SELECT o.cursor_key
                    UNION ALL SELECT layer_key FROM gemini_parents JOIN visible ON parent_key=layer
                    WHERE NOT EXISTS (SELECT 1 FROM gemini_observations WHERE cursor_key=layer_key AND event_key=?1)
                ) SELECT 1 FROM visible JOIN gemini_heads ON layer_key=layer
             )",
        )?;
        let mut decision = Decision::default();
        let mut rows = statement.query([key])?;
        while let Some(row) = rows.next()? {
            decision.consider(observation(row)?);
        }
        let (event, conflict) = decision
            .finish()
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        self.0
            .prepare_cached(if conflict {
                "INSERT OR IGNORE INTO gemini_conflicts VALUES (?1)"
            } else {
                "DELETE FROM gemini_conflicts WHERE event_key=?1"
            })?
            .execute([key])?;
        // The evidence already selected both values. Reapplying the generic
        // max-revision gate would keep an obsolete winner after clock rollback.
        let t = event.tokens;
        self.0
            .prepare_cached(
                "INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,
                output_tokens,total_tokens,cache_read_tokens,cache_write_tokens,source_revision)
             VALUES('gemini',?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(source,event_key) DO UPDATE SET
                (timestamp,model,input_tokens,output_tokens,total_tokens,cache_read_tokens,
                 cache_write_tokens,source_revision) = (?2,?3,?4,?5,?6,?7,?8,?9)
             WHERE (timestamp,model,input_tokens,output_tokens,total_tokens,cache_read_tokens,
                 cache_write_tokens,source_revision) IS NOT (?2,?3,?4,?5,?6,?7,?8,?9)",
            )?
            .execute(params![
                event.key,
                event.timestamp,
                event.model,
                encode_count(t.input),
                encode_count(t.output),
                encode_count(t.total),
                encode_count(t.cache_read),
                encode_count(t.cache_write),
                event.revision
            ])
    }
}

fn observation(row: &Row<'_>) -> rusqlite::Result<Observation> {
    Ok(Observation {
        raw: row.get(1)?,
        model_revision: row.get(5)?,
        event: UsageEvent {
            source: Source::Gemini,
            key: row.get(0)?,
            revision: row.get(2)?,
            timestamp: row.get(3)?,
            model: row.get(4)?,
            tokens: Tokens {
                input: decode_count(row.get(6)?),
                output: decode_count(row.get(7)?),
                total: decode_count(row.get(8)?),
                cache_read: decode_count(row.get(9)?),
                cache_write: decode_count(row.get(10)?),
                ..Tokens::default()
            },
            recorded_cost: None,
        },
    })
}
