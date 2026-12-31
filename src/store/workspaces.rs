//! Workspaces are session metadata, not direct observations of an event's cwd.
//! Only the directory browser can opt in to these derived associations.
use std::collections::BTreeMap;

use super::Store;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS gemini_attribution (
    file_key TEXT NOT NULL,
    event_key TEXT NOT NULL,
    session_key TEXT NOT NULL,
    directory_key TEXT,
    PRIMARY KEY(file_key,event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gemini_attribution_event ON gemini_attribution(event_key);
CREATE INDEX IF NOT EXISTS gemini_attribution_session ON gemini_attribution(session_key,directory_key);
CREATE INDEX IF NOT EXISTS gemini_attribution_directory ON gemini_attribution(directory_key)
    WHERE directory_key IS NOT NULL;
CREATE TABLE IF NOT EXISTS gemini_project_markers (
    path_key TEXT PRIMARY KEY,
    project_key TEXT NOT NULL,
    directory_key TEXT NOT NULL
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS retire_gemini_attribution AFTER DELETE ON usage_events
WHEN OLD.source='gemini' BEGIN
    DELETE FROM gemini_attribution WHERE event_key=OLD.event_key;
END;
CREATE TRIGGER IF NOT EXISTS gemini_workspace_added AFTER INSERT ON gemini_attribution
WHEN NEW.directory_key IS NOT NULL BEGIN
    UPDATE report_version SET generation=generation+1 WHERE singleton=1;
END;
CREATE TRIGGER IF NOT EXISTS gemini_workspace_removed AFTER DELETE ON gemini_attribution
WHEN OLD.directory_key IS NOT NULL BEGIN
    UPDATE report_version SET generation=generation+1 WHERE singleton=1;
END;
CREATE TRIGGER IF NOT EXISTS gemini_workspace_changed AFTER UPDATE ON gemini_attribution
WHEN OLD.directory_key IS NOT NEW.directory_key
  OR (OLD.session_key IS NOT NEW.session_key AND NEW.directory_key IS NOT NULL) BEGIN
    UPDATE report_version SET generation=generation+1 WHERE singleton=1;
END;

CREATE TABLE IF NOT EXISTS antigravity_workspaces (
    session_key TEXT PRIMARY KEY,
    directory_key TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS antigravity_sessions ON event_attribution(session_key)
    WHERE source='agy' AND session_key<>'';
CREATE TRIGGER IF NOT EXISTS retire_antigravity_workspace AFTER DELETE ON event_attribution
WHEN OLD.source='agy' AND OLD.session_key<>'' BEGIN
    DELETE FROM antigravity_workspaces WHERE session_key=OLD.session_key AND NOT EXISTS (
        SELECT 1 FROM event_attribution WHERE source='agy' AND session_key<>''
          AND session_key=OLD.session_key);
END;";

// A workspace must be unique across all copies, including those outside the
// current filters. No join can multiply a usage row. A direct conflict wins.
pub(super) const JOIN: &str = "
 LEFT JOIN (
    SELECT 'gemini' AS ws_source,session_key AS ws_session,min(directory_key) AS ws_directory
      FROM gemini_attribution WHERE session_key<>'' AND directory_key IS NOT NULL
      GROUP BY session_key
      HAVING min(directory_key)<>'' AND min(directory_key)=max(directory_key)
    UNION ALL
    SELECT 'agy',session_key,directory_key FROM antigravity_workspaces
 ) workspace ON source=ws_source AND session_key=ws_session AND directory_key IS NULL";

impl Store {
    /// The upstream index can change without a new token event. Reconcile it
    /// separately and invalidate readers once, only if the projection changed.
    pub(crate) fn refresh_antigravity_workspaces(
        &mut self,
        mut candidates: BTreeMap<String, String>,
    ) -> rusqlite::Result<()> {
        let batch = self.begin_batch()?;
        let tx = &batch.0;
        let mut current = tx
            .prepare("SELECT session_key,directory_key FROM antigravity_workspaces")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        let mut changed = false;
        if !candidates.is_empty() {
            let mut active = tx.prepare(
                "SELECT DISTINCT session_key FROM event_attribution WHERE source='agy' AND session_key<>''"
            )?;
            let mut rows = active.query([])?;
            let mut write = tx.prepare(
                "INSERT INTO antigravity_workspaces VALUES(?1,?2)
                 ON CONFLICT(session_key) DO UPDATE SET directory_key=excluded.directory_key",
            )?;
            while let Some(row) = rows.next()? {
                let session = row.get_ref(0)?.as_str()?;
                if let Some(directory) = candidates.remove(session)
                    && !directory.is_empty()
                    && current.remove(session).as_ref() != Some(&directory)
                {
                    write.execute([session, &directory])?;
                    changed = true;
                }
            }
        }
        for session in current.keys() {
            tx.execute(
                "DELETE FROM antigravity_workspaces WHERE session_key=?1",
                [session],
            )?;
            changed = true;
        }
        if changed {
            tx.execute(
                "UPDATE report_version SET generation=generation+1 WHERE singleton=1",
                [],
            )?;
        }
        batch.finish()
    }
}
