//! Rebuildable, file-scoped evidence. Neither the session rule nor the
//! direct attribution writer reads these rows as confirmed usage.
use super::{Store, UsageBatch, rollouts::read_rollout_event};
use crate::domain::{Source, UsageEvent};
use crate::ingestion::CodexResponse;
use crate::ingestion::lineage::Proof;
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS codex_inference_files (
    cursor_key TEXT PRIMARY KEY, stamp TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_turn_context (
    session_key TEXT NOT NULL, turn_key TEXT NOT NULL, directory_key TEXT NOT NULL,
    PRIMARY KEY(session_key,turn_key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_inference_events (
    cursor_key TEXT NOT NULL, event_key TEXT NOT NULL, session_key TEXT NOT NULL,
    kind INTEGER NOT NULL, link_key TEXT NOT NULL, directory_key TEXT NOT NULL,
    PRIMARY KEY(cursor_key,event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS codex_inference_by_event ON codex_inference_events(event_key);
CREATE TRIGGER IF NOT EXISTS retire_codex_hint AFTER DELETE ON usage_events
WHEN OLD.source='codex' BEGIN
    DELETE FROM codex_inference_events WHERE event_key=OLD.event_key;
END;
CREATE TRIGGER IF NOT EXISTS revise_codex_hint AFTER UPDATE ON usage_events
WHEN OLD.source='codex' BEGIN
    DELETE FROM codex_inference_events WHERE event_key=OLD.event_key;
END;";

impl Store {
    pub(crate) fn codex_inference_files(&self) -> rusqlite::Result<HashMap<String, String>> {
        self.connection
            .prepare("SELECT cursor_key,stamp FROM codex_inference_files")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }
}

impl UsageBatch<'_> {
    // A verified replay may have changed only the middle of a log. Even
    // if its metadata and edge guard survived, retire the old evidence in
    // the same transaction as the first corrected usage batch.
    pub(crate) fn invalidate_inference(&self, file: &str) -> rusqlite::Result<()> {
        if self.clear_inference_file(file)? {
            self.0.execute(
                "UPDATE report_version SET generation=generation+1 WHERE singleton=1",
                [],
            )?;
        }
        Ok(())
    }

    pub(crate) fn clear_inference_file(&self, file: &str) -> rusqlite::Result<bool> {
        self.0
            .prepare_cached("DELETE FROM codex_inference_files WHERE cursor_key=?1")?
            .execute([file])?;
        Ok(self
            .0
            .prepare_cached("DELETE FROM codex_inference_events WHERE cursor_key=?1")?
            .execute([file])?
            != 0)
    }

    pub(crate) fn commit_inference(
        self,
        stamp: Option<(&str, &str)>,
        mut changed: bool,
    ) -> rusqlite::Result<()> {
        if let Some((file, stamp)) = stamp {
            // The empty cursor is private to this transaction. An appended
            // half-line or a timestamp-only change must not reset pagination.
            let different:bool=self.0.prepare_cached(
                "SELECT EXISTS(
                    SELECT event_key,session_key,kind,link_key,directory_key FROM codex_inference_events WHERE cursor_key=''
                    EXCEPT SELECT event_key,session_key,kind,link_key,directory_key FROM codex_inference_events WHERE cursor_key=?1)
                 OR EXISTS(
                    SELECT event_key,session_key,kind,link_key,directory_key FROM codex_inference_events WHERE cursor_key=?1
                    EXCEPT SELECT event_key,session_key,kind,link_key,directory_key FROM codex_inference_events WHERE cursor_key='')"
            )?.query_row([file], |r|r.get(0))?;
            if different {
                self.clear_inference_file(file)?;
                self.0
                    .prepare_cached(
                        "UPDATE codex_inference_events SET cursor_key=?1 WHERE cursor_key=''",
                    )?
                    .execute([file])?;
                changed = true;
            } else {
                self.0
                    .execute("DELETE FROM codex_inference_events WHERE cursor_key=''", [])?;
            }
            self.0
                .prepare_cached("INSERT OR REPLACE INTO codex_inference_files VALUES (?1,?2)")?
                .execute(params![file, stamp])?;
        }
        if changed {
            self.0.execute(
                "UPDATE report_version SET generation=generation+1 WHERE singleton=1",
                [],
            )?;
        }
        self.0.commit()
    }

    pub(crate) fn reject_staged_agents(&self) -> rusqlite::Result<()> {
        self.0.execute(
            "DELETE FROM codex_inference_events WHERE cursor_key='' AND kind=3",
            [],
        )?;
        Ok(())
    }

    pub(crate) fn codex_proof(&self, proof: Proof) -> rusqlite::Result<bool> {
        match proof {
            Proof::Context {
                session,
                turn,
                directory,
            } => {
                let changed = self
                    .0
                    .prepare_cached(
                        "INSERT INTO codex_turn_context VALUES (?1,?2,?3)
                     ON CONFLICT(session_key,turn_key) DO UPDATE SET directory_key=''
                     WHERE directory_key<>'' AND directory_key<>excluded.directory_key",
                    )?
                    .execute(params![session, turn, directory])?;
                Ok(changed != 0)
            }
            Proof::Closed {
                session,
                turn,
                directory,
                snapshots,
            } => {
                for event in snapshots {
                    self.codex_hint(&event, &session, &directory, &turn, None)?;
                }
                Ok(false)
            }
            Proof::Agent {
                session,
                parent,
                directory,
                event,
                response,
            } => {
                self.codex_hint(&event, &session, &directory, &parent, Some(&response))?;
                Ok(false)
            }
        }
    }

    fn codex_hint(
        &self,
        event: &UsageEvent,
        session: &str,
        directory: &str,
        link: &str,
        response: Option<&CodexResponse>,
    ) -> rusqlite::Result<()> {
        let stored = self
            .0
            .prepare_cached(
                "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                cache_read_tokens,cache_write_tokens,cache_write_extended_tokens
             FROM usage_events JOIN event_attribution USING(source,event_key)
             WHERE source='codex' AND event_key=?1 AND session_key=?2 AND directory_key IS NULL",
            )?
            .query_row(params![event.key, session], |row| {
                read_rollout_event(Source::Codex, row)
            })
            .optional()?;
        if stored.as_ref() != Some(event) {
            return Ok(());
        }
        if let Some(r) = response {
            let observed = self
                .0
                .prepare_cached(
                    "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                        cache_read_tokens,cache_write_tokens,cache_write_extended_tokens
                 FROM codex_response_observations
                 WHERE observation_key=?1 AND origin=?2 AND ordinal=?3 AND response_id=?4
                   AND explicit_thread=1",
                )?
                .query_row(
                    params![r.observation_key(), r.thread, r.ordinal as i64, r.id],
                    |row| read_rollout_event(Source::Codex, row),
                )
                .optional()?;
            if observed.as_ref() != Some(event) {
                return Ok(());
            }
        }
        let kind = if response.is_some() { 3 } else { 2 };
        self.0
            .prepare_cached(
                "INSERT INTO codex_inference_events VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(cursor_key,event_key) DO UPDATE SET directory_key=''
             WHERE (kind,session_key,link_key,directory_key) IS NOT
                   (excluded.kind,excluded.session_key,excluded.link_key,excluded.directory_key)",
            )?
            .execute(params!["", event.key, session, kind, link, directory])?;
        Ok(())
    }
}
