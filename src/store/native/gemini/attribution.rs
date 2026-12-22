//! A file owns exactly the messages it actually supplied, independent of
//! the shared revision layers. A metadata edit must never promote old counts.
use crate::domain::Source;
use crate::ingestion::Attribution;
use crate::store::{ReportReader, Store, UsageBatch};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;

impl Store {
    pub(crate) fn gemini_marker(
        &self,
        path: &str,
        project: &str,
    ) -> rusqlite::Result<Option<String>> {
        self.connection.prepare_cached(
            "SELECT directory_key FROM gemini_project_markers WHERE path_key=?1 AND project_key=?2"
        )?.query_row(params![path, project], |row| row.get(0)).optional()
    }
}

impl ReportReader {
    pub(crate) fn gemini_label_files(
        &self,
        sessions: &BTreeSet<&str>,
        directories: &BTreeSet<&str>,
    ) -> rusqlite::Result<BTreeSet<String>> {
        let mut files = BTreeSet::new();
        for (column, wanted) in [("session_key", sessions), ("directory_key", directories)] {
            let mut select = self.connection.prepare_cached(&format!(
                "SELECT path_key FROM gemini_locations WHERE file_key IN
                 (SELECT file_key FROM gemini_attribution WHERE {column}=?1)"
            ))?;
            for &key in wanted {
                let mut rows = select.query([key])?;
                while let Some(row) = rows.next()? {
                    files.insert(row.get(0)?);
                }
            }
        }
        Ok(files)
    }
}

// Capture only changed keys in SQLite's temporary storage. RETURNING would
// buffer all affected rows in memory when a large recording is replayed.
const CHANGED: &str = "CREATE TEMP TABLE IF NOT EXISTS gemini_scope_changes (
    event_key TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TEMP TRIGGER IF NOT EXISTS gemini_scope_added AFTER INSERT ON main.gemini_attribution
BEGIN INSERT INTO gemini_scope_changes VALUES (NEW.event_key) ON CONFLICT DO NOTHING; END;
CREATE TEMP TRIGGER IF NOT EXISTS gemini_scope_updated AFTER UPDATE ON main.gemini_attribution
WHEN OLD.session_key IS NOT NEW.session_key
BEGIN INSERT INTO gemini_scope_changes VALUES (NEW.event_key) ON CONFLICT DO NOTHING; END;
CREATE TEMP TRIGGER IF NOT EXISTS gemini_scope_removed AFTER DELETE ON main.gemini_attribution
BEGIN INSERT INTO gemini_scope_changes VALUES (OLD.event_key) ON CONFLICT DO NOTHING; END;";

impl UsageBatch<'_> {
    // A marker belongs to a location, unlike the session's own directories
    // and project hash. Keep only independently verified matches for the
    // current project. A missing marker on another hard link has no vote.
    pub(crate) fn resolve_gemini_marker(
        &self,
        file: &str,
        path: &str,
        project: Option<&str>,
        marker: Option<&str>,
        append: bool,
    ) -> rusqlite::Result<Option<String>> {
        if !append {
            // A verified directories entry supersedes all marker evidence.
            // Clearing those markers also ensures a later alias displacement
            // cannot withdraw a directory proven by the recording itself.
            self.0
                .prepare_cached(
                    "DELETE FROM gemini_project_markers WHERE path_key IN
                    (SELECT path_key FROM gemini_locations WHERE file_key=?1)
                 AND project_key IS NOT ?2",
                )?
                .execute(params![file, project])?;
        }
        let Some(project) = project else {
            return Ok(None);
        };
        let changed = if let Some(marker) = marker {
            self.0.prepare_cached(
                "INSERT INTO gemini_project_markers(path_key,project_key,directory_key)
                 VALUES (?1,?2,?3) ON CONFLICT(path_key) DO UPDATE SET
                   project_key=excluded.project_key, directory_key=excluded.directory_key
                 WHERE project_key IS NOT excluded.project_key OR directory_key IS NOT excluded.directory_key"
            )?.execute(params![path,project,marker])?
        } else {
            self.remove_marker(path)?
        };
        self.merge_markers(file, append && changed > 0)
    }

    fn remove_marker(&self, path: &str) -> rusqlite::Result<usize> {
        self.0
            .prepare_cached("DELETE FROM gemini_project_markers WHERE path_key=?1")?
            .execute([path])
    }

    fn merge_markers(&self, file: &str, refresh: bool) -> rusqlite::Result<Option<String>> {
        let directory = self
            .0
            .prepare_cached(
                "SELECT CASE WHEN min(directory_key)=max(directory_key) THEN min(directory_key) END
             FROM gemini_locations JOIN gemini_project_markers USING(path_key) WHERE file_key=?1",
            )?
            .query_row([file], |row| row.get(0))?;
        if refresh {
            // Appends otherwise publish only the suffix. On a full replay
            // the normal projection already covers all messages.
            self.0
                .prepare_cached(
                    "UPDATE gemini_attribution SET directory_key=?2
                 WHERE file_key=?1 AND session_key<>'' AND directory_key IS NOT ?2",
                )?
                .execute(params![file, directory])?;
        }
        Ok(directory)
    }

    // Keep offline files. Superseding a location retires the former
    // binding only after the last alias is gone. When it returns without
    // a cursor it will supply fresh attribution alongside its own head.
    pub(super) fn retire_detached_gemini(&self, file: &str, path: &str) -> rusqlite::Result<()> {
        self.0.execute_batch(CHANGED)?;
        self.0
            .prepare_cached(
                "DELETE FROM gemini_attribution WHERE file_key=?1 AND NOT EXISTS
                (SELECT 1 FROM gemini_locations WHERE file_key=?1)",
            )?
            .execute([file])?;
        if self.remove_marker(path)? > 0 {
            self.merge_markers(file, true)?;
        }
        Ok(())
    }

    pub(super) fn publish_gemini_attribution(
        &self,
        file: &str,
        scope: &Attribution,
        append: bool,
    ) -> rusqlite::Result<()> {
        self.0.execute_batch(CHANGED)?;
        if !append {
            self.0
                .prepare_cached(
                    "DELETE FROM gemini_attribution WHERE file_key=?1 AND
                 (?2 IS NULL OR event_key NOT IN (SELECT event_key FROM temp.gemini_pending))",
                )?
                .execute(params![file, scope.session])?;
        }
        if let Some(session) = &scope.session {
            self.0.prepare_cached(
                "INSERT INTO gemini_attribution(file_key,event_key,session_key,directory_key)
                 SELECT ?1,event_key,?2,?3 FROM temp.gemini_pending WHERE true
                 ON CONFLICT(file_key,event_key) DO UPDATE SET
                     session_key=excluded.session_key, directory_key=excluded.directory_key
                 WHERE session_key IS NOT excluded.session_key OR directory_key IS NOT excluded.directory_key"
            )?.execute(params![file, session, scope.directory])?;
        }

        // Re-evaluate every affected message after all withdrawals and
        // additions, even when usage reconciliation made no changes.
        let mut changes = self.0.prepare_cached(
            "SELECT c.event_key, CASE WHEN min(a.session_key) IS max(a.session_key)
                 THEN min(a.session_key) ELSE '' END
             FROM temp.gemini_scope_changes c LEFT JOIN gemini_attribution a USING(event_key)
             GROUP BY c.event_key",
        )?;
        let mut rows = changes.query([])?;
        while let Some(row) = rows.next()? {
            self.project_attribution(
                Source::Gemini,
                row.get_ref(0)?.as_str()?,
                &Attribution {
                    session: row.get(1)?,
                    directory: None,
                },
            )?;
        }
        self.0
            .execute("DELETE FROM temp.gemini_scope_changes", [])?;
        Ok(())
    }
}
