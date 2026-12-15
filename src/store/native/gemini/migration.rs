use super::observation;
use crate::ingestion::{GeminiFormat, gemini::projection};
use rusqlite::{Connection, params};

pub(in crate::store) fn upgrade_gemini(db: &Connection) -> rusqlite::Result<()> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('gemini_locations') WHERE name='layer_key')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        db.execute_batch(
            "ALTER TABLE gemini_locations ADD COLUMN layer_key TEXT NOT NULL DEFAULT '';
             UPDATE gemini_locations SET layer_key=file_key;",
        )?;
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS gemini_location_layer ON gemini_locations(layer_key);",
    )?;
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('gemini_observations') WHERE name='revision')",
        [], |row| row.get::<_, bool>(0),
    )? {
        db.execute_batch(
            "ALTER TABLE gemini_observations ADD COLUMN revision INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN timestamp INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN model TEXT;
             ALTER TABLE gemini_observations ADD COLUMN model_revision INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN input_tokens INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN output_tokens INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN total_tokens INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN cache_read_tokens INTEGER;
             ALTER TABLE gemini_observations ADD COLUMN cache_write_tokens INTEGER;",
        )?;
    }

    // v6 stored only JSONL raw digests. On first replay use the last saved
    // stamp for unchanged rows, never the mtime of a subsequent touch.
    let mut cursors = db.prepare(
        "SELECT cursor_key,guard FROM sync_cursors WHERE cursor_key GLOB 'gemini:*'
         AND EXISTS(SELECT 1 FROM gemini_observations o
           WHERE o.cursor_key=sync_cursors.cursor_key AND o.timestamp IS NULL)",
    )?;
    let mut rows = cursors.query([])?;
    let mut restore = db.prepare(
        "UPDATE gemini_observations SET revision=?2 WHERE cursor_key=?1 AND timestamp IS NULL",
    )?;
    while let Some(row) = rows.next()? {
        let guard: String = row.get(1)?;
        let micros = guard
            .strip_prefix("snapshot:")
            .and_then(|stamp| stamp.split(':').nth(1))
            .and_then(|value| u128::from_str_radix(value, 16).ok())
            .and_then(|nanos| i64::try_from(nanos / 1000).ok())
            .unwrap_or(0);
        restore.execute(params![
            row.get::<_, String>(0)?,
            GeminiFormat::JsonLines.revision(micros)
        ])?;
    }
    restore_message_revisions(db)?;
    // Preserve the published winner until its real evidence is recovered.
    // In particular an offline JSONL must continue to outrank old JSON.
    db.execute_batch(
        "INSERT OR IGNORE INTO gemini_heads SELECT DISTINCT cursor_key,cursor_key FROM gemini_observations;
         UPDATE sync_cursors SET state='gemini-replay-v6:' WHERE cursor_key IN
            (SELECT cursor_key FROM gemini_observations WHERE timestamp IS NULL);
         INSERT OR IGNORE INTO gemini_observations
         SELECT 'legacy',event_key,0,source_revision,timestamp,model,
            CASE WHEN model IS NOT NULL THEN coalesce(source_revision,-1) END,
            input_tokens,output_tokens,total_tokens,cache_read_tokens,cache_write_tokens
         FROM usage_events AS u WHERE source='gemini'
           AND NOT EXISTS(SELECT 1 FROM gemini_observations o
                          WHERE o.event_key=u.event_key AND o.timestamp IS NOT NULL);
         INSERT OR IGNORE INTO gemini_heads SELECT 'legacy','legacy'
           WHERE EXISTS(SELECT 1 FROM gemini_observations WHERE cursor_key='legacy');",
    )
}

// A v6 cursor can be newer than the winning message because the file was
// touched or other IDs were appended. Its mtime is then only an upper bound.
// The old raw digest can prove a match with either the published row or the
// same row with no explicit model. A different projection already lost before
// the upgrade, so keep it below the winner until that message really changes.
fn restore_message_revisions(db: &Connection) -> rusqlite::Result<()> {
    let mut published = db.prepare(
        "SELECT event_key,0,source_revision,timestamp,model,NULL,
           input_tokens,output_tokens,total_tokens,cache_read_tokens,cache_write_tokens
         FROM usage_events u WHERE source='gemini' AND EXISTS(
            SELECT 1 FROM gemini_observations o WHERE o.event_key=u.event_key
              AND o.timestamp IS NULL AND o.revision>u.source_revision)",
    )?;
    let mut correct = db.prepare(
        "UPDATE gemini_observations SET revision=CASE WHEN projection IN (?3,?4) THEN ?2 ELSE ?2-1 END
         WHERE event_key=?1 AND timestamp IS NULL AND revision>?2",
    )?;
    let mut rows = published.query([])?;
    while let Some(row) = rows.next()? {
        let mut event = observation(row)?.event;
        let known = projection(&event);
        event.model = None;
        correct.execute(params![
            event.key,
            event.revision,
            known,
            projection(&event)
        ])?;
    }
    Ok(())
}
