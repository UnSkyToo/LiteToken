//! Workspaces are session metadata, not direct observations of an event's cwd.
//! Only the directory browser can opt in to these derived associations.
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
