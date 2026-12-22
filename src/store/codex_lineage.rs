//! Rebuildable directory overlay. Never move an event, rewrite its sources,
//! change its session attribution or feed a hint back into the importer.
use super::{
    Store,
    analysis::{Analysis, Bucket, DirectoryReview, EXTRA_DIRECTORIES, PAGE_SIZE, SINGLE_DIRECTORY},
    read,
    rollouts::read_rollout_event,
};
use crate::adapters::codex::lineage::{Gaps, Recovery, session_scope};
use crate::domain::{ReportVersion, Source, fingerprint};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS codex_recovery (
    event_key TEXT PRIMARY KEY, session_key TEXT NOT NULL,
    directory_key TEXT NOT NULL, kind INTEGER NOT NULL CHECK(kind IN (4,5,6))
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_review (
    session_key TEXT PRIMARY KEY, directory_key TEXT NOT NULL, proof TEXT NOT NULL,
    children INTEGER NOT NULL CHECK(children>0), confirmed INTEGER NOT NULL CHECK(confirmed IN (0,1))
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_suspended_reviews (
    session_key TEXT PRIMARY KEY, directory_key TEXT NOT NULL,
    proof TEXT NOT NULL, children INTEGER NOT NULL CHECK(children>0)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS retire_codex_recovery AFTER DELETE ON usage_events
WHEN OLD.source='codex' BEGIN
    DELETE FROM codex_review WHERE session_key IN
        (SELECT session_key FROM codex_recovery WHERE event_key=OLD.event_key AND kind=6);
    DELETE FROM codex_recovery WHERE event_key=OLD.event_key;
END;
CREATE TRIGGER IF NOT EXISTS revise_codex_recovery AFTER UPDATE ON usage_events
WHEN OLD.source='codex' BEGIN
    DELETE FROM codex_review WHERE session_key IN
        (SELECT session_key FROM codex_recovery WHERE event_key=OLD.event_key AND kind=6);
    DELETE FROM codex_recovery WHERE event_key=OLD.event_key;
END;";

pub(super) const DIRECTORIES: &str = "
 LEFT JOIN (
    SELECT h.event_key AS recovered_event,h.session_key AS recovered_session,
           h.directory_key AS recovered_directory,h.kind AS recovered_kind
    FROM codex_recovery h
    WHERE h.kind IN (4,5) OR EXISTS (
        SELECT 1 FROM codex_review r WHERE r.session_key=h.session_key
        AND r.directory_key=h.directory_key AND r.confirmed=1)
 ) recovery ON source='codex' AND directory_key IS NULL AND sole_directory IS NULL
    AND hint_directory IS NULL AND event_key=recovered_event
    AND (session_key IS NULL OR session_key=recovered_session)";

impl Store {
    pub(crate) fn codex_gaps(&self) -> rusqlite::Result<Gaps> {
        let mut gaps = Gaps::default();
        let mut stmt=self.connection.prepare(&format!(
            "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                cache_read_tokens,cache_write_tokens,cache_write_extended_tokens,session_key
             FROM usage_events LEFT JOIN event_attribution USING(source,event_key)
             {SINGLE_DIRECTORY} {EXTRA_DIRECTORIES}
             WHERE source='codex' AND directory_key IS NULL AND sole_directory IS NULL AND hint_directory IS NULL"))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let Some(scope) = session_scope(r.get_ref(0)?.as_str()?) else {
                continue;
            };
            let session = fingerprint(Source::Codex, "session", scope);
            if r.get_ref(9)?
                .as_str_or_null()?
                .is_some_and(|s| s != session)
            {
                gaps.directories.insert(session, String::new());
                continue;
            }
            let event = read_rollout_event(Source::Codex, r)?;
            gaps.events
                .entry(scope.to_owned())
                .or_default()
                .insert(event.key.clone(), event);
        }
        let mut stmt = self.connection.prepare(
            "SELECT session_key,directory_key FROM codex_directory_context
             UNION SELECT session_key,directory_key FROM codex_turn_context
             UNION SELECT session_key,directory_key FROM event_attribution
              WHERE source='codex' AND session_key<>'' AND directory_key IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let dir = r.get_ref(1)?.as_str()?;
            let old = gaps
                .directories
                .entry(r.get(0)?)
                .or_insert_with(|| dir.to_owned());
            if old != dir {
                old.clear()
            }
        }
        Ok(gaps)
    }

    // An unreadable index cannot prove a directory, nor can it contradict
    // one. Keep just the confirmation receipt while withdrawing all hints.
    pub(crate) fn suspend_recovery(&mut self) -> rusqlite::Result<()> {
        let batch = self.begin_batch()?;
        batch.0.execute_batch(
            "INSERT OR REPLACE INTO codex_suspended_reviews
             SELECT session_key,directory_key,proof,children FROM codex_review WHERE confirmed=1;
             DELETE FROM codex_review;",
        )?;
        let changed = batch.0.execute("DELETE FROM codex_recovery", [])? != 0;
        batch.commit_inference(None, changed)
    }

    pub(crate) fn replace_recovery(&mut self, recovery: Recovery) -> rusqlite::Result<()> {
        let batch = self.begin_batch()?;
        let tx = &batch.0;
        tx.execute_batch(
            "CREATE TEMP TABLE next_recovery AS SELECT * FROM codex_recovery LIMIT 0;
            CREATE TEMP TABLE next_reviews AS SELECT * FROM codex_review LIMIT 0;",
        )?;
        for (key, hint) in recovery.events {
            if let Some(r) = hint.response {
                let observed = tx
                    .prepare_cached(
                        "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                        cache_read_tokens,cache_write_tokens,cache_write_extended_tokens
                     FROM codex_response_observations
                     WHERE observation_key=?1 AND origin=?2 AND ordinal=?3 AND response_id=?4
                        AND explicit_thread=1 AND legacy=0",
                    )?
                    .query_row(
                        params![r.observation_key(), r.thread, r.ordinal as i64, r.id],
                        |row| read_rollout_event(Source::Codex, row),
                    )
                    .optional()?;
                if observed.as_ref() != Some(&hint.event) {
                    continue;
                }
            }
            tx.prepare_cached("INSERT INTO next_recovery VALUES(?1,?2,?3,?4)")?
                .execute(params![key, hint.session, hint.directory, hint.kind])?;
        }
        for (session, review) in recovery.reviews {
            // Approval is scoped to exactly this set of events and witnesses.
            tx.prepare_cached(
                "INSERT INTO next_reviews SELECT ?1,?2,?3,?4,EXISTS(
                SELECT 1 FROM codex_review WHERE session_key=?1 AND directory_key=?2
                  AND proof=?3 AND children=?4 AND confirmed=1
                UNION ALL SELECT 1 FROM codex_suspended_reviews WHERE session_key=?1
                  AND directory_key=?2 AND proof=?3 AND children=?4)",
            )?
            .execute(params![
                session,
                review.directory,
                review.proof,
                review.children
            ])?;
        }
        let changed: bool = tx.query_row(
            "SELECT
            EXISTS(SELECT * FROM next_recovery EXCEPT SELECT * FROM codex_recovery)
            OR EXISTS(SELECT * FROM codex_recovery EXCEPT SELECT * FROM next_recovery)
            OR EXISTS(SELECT * FROM next_reviews EXCEPT SELECT * FROM codex_review)
            OR EXISTS(SELECT * FROM codex_review EXCEPT SELECT * FROM next_reviews)",
            [],
            |r| r.get(0),
        )?;
        if changed {
            tx.execute_batch(
                "DELETE FROM codex_recovery;
                DELETE FROM codex_review;
                INSERT INTO codex_recovery SELECT * FROM next_recovery;
                INSERT INTO codex_review SELECT * FROM next_reviews;",
            )?;
        }
        tx.execute_batch(
            "DELETE FROM codex_suspended_reviews;
            DROP TABLE temp.next_recovery; DROP TABLE temp.next_reviews;",
        )?;
        batch.commit_inference(None, changed)
    }

    pub(crate) fn review_directory(
        &mut self,
        version: ReportVersion,
        review: &DirectoryReview,
    ) -> rusqlite::Result<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read::snapshot_version(&tx, version.review_luna)? != version {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE codex_review SET confirmed=1-confirmed WHERE session_key=?1
             AND directory_key=?2 AND proof=?3 AND confirmed=?4 AND children=?5",
            params![
                review.session.key_for(Source::Codex),
                review.directory.key_for(Source::Codex),
                review.proof,
                review.confirmed,
                review.children
            ],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE report_version SET generation=generation+1 WHERE singleton=1",
            [],
        )?;
        tx.commit()?;
        Ok(true)
    }
}

// Always show the complete affected history, even when the dashboard has
// date/model filters. The review action applies to the entire group.
pub(super) fn reviews(db: &Connection, page: usize, out: &mut Analysis) -> rusqlite::Result<()> {
    let mut stmt = db.prepare(
        "SELECT r.session_key,r.directory_key,r.proof,r.children,r.confirmed,
            min(u.timestamp),max(u.timestamp),count(*)
         FROM codex_review r JOIN codex_recovery h USING(session_key,directory_key)
         JOIN usage_events u ON u.source='codex' AND u.event_key=h.event_key
         WHERE h.kind=6 GROUP BY r.session_key ORDER BY min(u.timestamp),r.session_key",
    )?;
    let mut rows = stmt.query([])?;
    out.page = page;
    while let Some(r) = rows.next()? {
        let confirmed: bool = r.get(4)?;
        if !confirmed {
            out.pending_reviews += 1
        }
        if out.group_count / PAGE_SIZE == page {
            out.reviews.push(DirectoryReview {
                session: Bucket::from_key(Some(r.get_ref(0)?.as_str()?), "codex"),
                directory: Bucket::from_key(Some(r.get_ref(1)?.as_str()?), "codex"),
                proof: r.get(2)?,
                children: r.get(3)?,
                confirmed,
                first: r.get(5)?,
                last: r.get(6)?,
                records: r.get(7)?,
            });
        }
        out.group_count += 1;
    }
    out.has_next = out.group_count > page.saturating_add(1).saturating_mul(PAGE_SIZE);
    Ok(())
}
