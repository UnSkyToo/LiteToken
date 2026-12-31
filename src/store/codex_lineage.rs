//! Rebuildable directory overlay. Never move an event, rewrite its sources,
//! change its session attribution or feed a hint back into the importer.
use super::{
    Store, UsageBatch,
    analysis::{Analysis, Bucket, DirectoryReview, EXTRA_DIRECTORIES, PAGE_SIZE, SINGLE_DIRECTORY},
    read,
    rollouts::read_rollout_event,
};
use crate::domain::{ReportVersion, Source, fingerprint};
use crate::ingestion::lineage::{Gaps, Hint, Recovery};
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
    pub(crate) fn recovery_version(&self) -> rusqlite::Result<(i64, i64)> {
        self.connection.query_row(
            "SELECT database_id,generation FROM report_version WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }

    pub(crate) fn codex_scope_exists(&self, id: &str) -> rusqlite::Result<bool> {
        let mut exists=self.connection.prepare_cached(
            "SELECT 1 FROM usage_events WHERE source='codex' AND event_key>?1 AND event_key<?2 LIMIT 1")?;
        for kind in ["response", "snapshot"] {
            if exists.exists([format!("{kind}:36:{id}:"), format!("{kind}:36:{id};")])? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Build only a private key set, never copies of the historical events.
    // Prefix intervals are disjoint and use the (source,event_key) primary key.
    pub(crate) fn codex_gaps(
        &self,
        ids: &std::collections::HashSet<&str>,
    ) -> rusqlite::Result<Gaps> {
        let mut gaps = Gaps::default();
        if ids.is_empty() {
            return Ok(gaps);
        }
        let tx = self.connection.unchecked_transaction()?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS temp.lineage_keys;
             CREATE TEMP TABLE lineage_keys(sid TEXT,k TEXT,PRIMARY KEY(sid,k)) WITHOUT ROWID;
             CREATE TEMP TABLE lineage_ranges(scope TEXT,sid TEXT,lo TEXT,hi TEXT);
             CREATE TEMP TABLE lineage_sessions(sid TEXT PRIMARY KEY) WITHOUT ROWID;",
        )?;
        for id in ids {
            let sid = fingerprint(Source::Codex, "session", id);
            tx.prepare_cached("INSERT OR IGNORE INTO lineage_sessions VALUES(?)")?
                .execute([&sid])?;
            for kind in ["response", "snapshot"] {
                let prefix = format!("{kind}:36:{id}");
                tx.prepare_cached("INSERT INTO lineage_ranges VALUES(?,?,?,?)")?
                    .execute(params![id, sid, format!("{prefix}:"), format!("{prefix};")])?;
            }
        }
        let mut stmt=tx.prepare(&format!("SELECT scope,sid,event_key,timestamp,session_key
            FROM lineage_ranges CROSS JOIN usage_events LEFT JOIN event_attribution USING(source,event_key)
            {SINGLE_DIRECTORY} {EXTRA_DIRECTORIES}
            WHERE source='codex' AND event_key>lo AND event_key<hi AND directory_key IS NULL AND sole_directory IS NULL AND hint_directory IS NULL"))?;
        let mut rows = stmt.query([])?;
        let mut insert = tx.prepare("INSERT INTO lineage_keys VALUES(?1,?2)")?;
        while let Some(row) = rows.next()? {
            let scope = row.get_ref(0)?.as_str()?;
            let session = row.get_ref(1)?.as_str()?;
            if row
                .get_ref(4)?
                .as_str_or_null()?
                .is_some_and(|s| s != session)
            {
                gaps.directories.insert(session.to_owned(), String::new());
                continue;
            }
            let timestamp = row.get::<_, i64>(3)?;
            if let Some((first, last)) = gaps.events.get_mut(scope) {
                *first = (*first).min(timestamp);
                *last = (*last).max(timestamp);
            } else {
                gaps.events.insert(scope.to_owned(), (timestamp, timestamp));
            }
            insert.execute([session, row.get_ref(2)?.as_str()?])?;
        }
        drop(rows);
        drop(stmt);
        drop(insert);
        {
            let mut stmt=tx.prepare("SELECT session_key,min(directory_key),max(directory_key) FROM (
              SELECT session_key,directory_key FROM codex_directory_context WHERE session_key IN lineage_sessions
              UNION ALL SELECT session_key,directory_key FROM codex_turn_context WHERE session_key IN lineage_sessions
              UNION ALL SELECT session_key,directory_key FROM event_attribution
              WHERE source='codex' AND session_key<>'' AND directory_key IS NOT NULL AND session_key IN lineage_sessions
            ) GROUP BY session_key")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let directory: String = r.get(1)?;
                gaps.directories.entry(r.get(0)?).or_insert(
                    if r.get_ref(2)?.as_str()? == directory {
                        directory
                    } else {
                        String::new()
                    },
                );
            }
        }
        tx.execute_batch("DROP TABLE temp.lineage_ranges; DROP TABLE temp.lineage_sessions;")?;
        tx.commit()?;
        Ok(gaps)
    }

    // A report generation also changes for unrelated usage. Verify every
    // input to gap_matcher and matches_codex_response, plus the published
    // overlay itself (a trigger can have retired it during a rewrite).
    pub(crate) fn gap_proof(&self, gaps: &Gaps) -> rusqlite::Result<u128> {
        use siphasher::sip128::{Hasher128, SipHasher24};
        use std::{collections::BTreeMap, hash::Hash};
        let mut hash = SipHasher24::new();
        gaps.events
            .iter()
            .collect::<BTreeMap<_, _>>()
            .hash(&mut hash);
        gaps.directories
            .iter()
            .collect::<BTreeMap<_, _>>()
            .hash(&mut hash);
        if !gaps.events.is_empty() {
            crate::sqlite_proof::rows(&self.connection,
                "SELECT k.sid,u.event_key,u.timestamp,u.model,u.input_tokens,u.output_tokens,
                        u.total_tokens,u.cache_read_tokens,u.cache_write_tokens,u.cache_write_extended_tokens,o.*
                 FROM temp.lineage_keys k CROSS JOIN usage_events u
                 LEFT JOIN codex_response_observations o ON o.event_key=k.k AND o.explicit_thread=1
                 WHERE u.source='codex' AND u.event_key=k.k",
                &mut hash)?;
        }
        Ok(hash.finish128().as_u128())
    }

    pub(crate) fn overlay_proof(&self) -> rusqlite::Result<u128> {
        use siphasher::sip128::{Hasher128, SipHasher24};
        let mut hash = SipHasher24::new();
        for sql in [
            "SELECT * FROM codex_recovery",
            "SELECT * FROM codex_review",
            "SELECT * FROM codex_suspended_reviews",
        ] {
            crate::sqlite_proof::rows(&self.connection, sql, &mut hash)?;
        }
        Ok(hash.finish128().as_u128())
    }

    pub(crate) fn release_gaps(&self) -> rusqlite::Result<()> {
        self.connection
            .execute_batch("DROP TABLE IF EXISTS temp.lineage_keys")
    }

    // Most hints do not belong to a gap. Load only the unresolved rows,
    // once per pass, and compare the same session key and complete event as
    // the SQL fallback. Keep large histories on the bounded lookup path.
    pub(crate) fn gap_matcher(
        &self,
    ) -> rusqlite::Result<impl Fn(&Hint) -> rusqlite::Result<bool> + '_> {
        use std::collections::HashMap;
        const MAX_ROWS: usize = 8192;
        const MAX_BYTES: usize = 3 * 1024 * 1024;
        let mut entries = HashMap::new();
        let mut budget = MAX_BYTES;
        let mut rows = self.connection.prepare(
            "SELECT u.event_key,u.timestamp,u.model,u.input_tokens,u.output_tokens,u.total_tokens,
                    u.cache_read_tokens,u.cache_write_tokens,u.cache_write_extended_tokens,k.sid
             FROM temp.lineage_keys k CROSS JOIN usage_events u
             WHERE u.source='codex' AND u.event_key=k.k LIMIT ?1",
        )?;
        let mut cursor = rows.query([MAX_ROWS as i64 + 1])?;
        let mut complete = true;
        while let Some(row) = cursor.next()? {
            let event = read_rollout_event(Source::Codex, row)?;
            let sid: String = row.get(9)?;
            let cost = size_of_val(&event)
                + 96
                + 2 * event.key.len()
                + event.model.as_ref().map_or(0, String::len)
                + sid.len();
            if entries.len() >= MAX_ROWS
                || cost > budget
                || entries.insert(event.key.clone(), (sid, event)).is_some()
            {
                complete = false;
                break;
            }
            budget -= cost;
        }
        let index = complete.then_some(entries);
        Ok(move |hint: &Hint| match &index {
            Some(index) => Ok(index.get(&hint.event.key).is_some_and(|(sid, e)| {
                sid == &hint.session
                    && crate::ingestion::matches_projection(e, &hint.event, hint.response.as_ref())
            })),
            None => self.matches_gap(hint),
        })
    }

    fn matches_gap(&self, hint: &Hint) -> rusqlite::Result<bool> {
        let event = self
            .connection
            .prepare_cached(
                "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
             cache_read_tokens,cache_write_tokens,cache_write_extended_tokens
             FROM usage_events WHERE source='codex' AND event_key=?1
             AND EXISTS(SELECT 1 FROM lineage_keys WHERE sid=?2 AND k=?1)",
            )?
            .query_row([&hint.event.key, &hint.session], |r| {
                read_rollout_event(Source::Codex, r)
            })
            .optional()?;
        Ok(event.as_ref().is_some_and(|e| {
            crate::ingestion::matches_projection(e, &hint.event, hint.response.as_ref())
        }))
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

    // Check after BEGIN IMMEDIATE, before publishing any hints. An external
    // cursor withdrawal can race even the last segment read.
    pub(crate) fn codex_evidence_batch(
        &mut self,
        epoch: i64,
    ) -> rusqlite::Result<Option<UsageBatch<'_>>> {
        let batch = self.begin_batch()?;
        Ok((super::cursor::version(&batch.0)? == epoch).then_some(batch))
    }

    // Reuse replaces a normal recovery commit. Keep its cancellation gate
    // even when the only SQL work left is releasing temporary gap keys.
    pub(crate) fn reuse_recovery(&mut self, epoch: i64) -> rusqlite::Result<bool> {
        let Some(batch) = self.codex_evidence_batch(epoch)? else {
            return Ok(false);
        };
        batch
            .0
            .execute_batch("DROP TABLE IF EXISTS temp.lineage_keys")?;
        batch.finish()?;
        Ok(true)
    }

    pub(crate) fn replace_recovery(
        &mut self,
        recovery: Recovery,
        epoch: i64,
    ) -> rusqlite::Result<bool> {
        let Some(batch) = self.codex_evidence_batch(epoch)? else {
            return Ok(false);
        };
        let tx = &batch.0;
        tx.execute_batch(
            "CREATE TEMP TABLE next_recovery AS SELECT * FROM codex_recovery LIMIT 0;
            CREATE TEMP TABLE next_reviews AS SELECT * FROM codex_review LIMIT 0;",
        )?;
        for (key, hint) in recovery.events {
            if let Some(r) = &hint.response
                && !batch.matches_codex_response(r, &hint.event)?
            {
                continue;
            }
            tx.prepare_cached("INSERT INTO next_recovery VALUES(?1,?2,?3,?4)")?
                .execute(params![key, hint.session, hint.directory, hint.kind])?;
        }
        for (session, review) in recovery.reviews {
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM lineage_keys WHERE sid=?1",
                [&session],
                |r| r.get(0),
            )?;
            let mut stmt =
                tx.prepare_cached("SELECT k FROM lineage_keys WHERE sid=?1 ORDER BY k")?;
            let mut rows = stmt.query([&session])?;
            // Exactly the original byte framing and sorted order. Stream even
            // a very large parent receipt without retaining its event keys.
            let mut complete = Ok(());
            let proof = crate::domain::fingerprint_parts(
                Source::Codex,
                "review",
                review.witnesses.len() as u64 + count as u64 * 32,
                |hash| {
                    hash.write(review.witnesses.as_bytes());
                    complete = (|| -> rusqlite::Result<()> {
                        while let Some(row) = rows.next()? {
                            hash.write(
                                fingerprint(
                                    Source::Codex,
                                    "review-event",
                                    row.get_ref(0)?.as_str()?,
                                )
                                .as_bytes(),
                            );
                        }
                        Ok(())
                    })();
                },
            );
            complete?;
            tx.prepare_cached(
                "INSERT INTO next_recovery SELECT k,sid,?2,6 FROM lineage_keys WHERE sid=?1",
            )?
            .execute([&session, &review.directory])?;
            // Approval is scoped to exactly this set of events and witnesses.
            tx.prepare_cached(
                "INSERT INTO next_reviews SELECT ?1,?2,?3,?4,EXISTS(
                SELECT 1 FROM codex_review WHERE session_key=?1 AND directory_key=?2
                  AND proof=?3 AND children=?4 AND confirmed=1
                UNION ALL SELECT 1 FROM codex_suspended_reviews WHERE session_key=?1
                  AND directory_key=?2 AND proof=?3 AND children=?4)",
            )?
            .execute(params![session, review.directory, proof, review.children])?;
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
            DROP TABLE temp.next_recovery; DROP TABLE temp.next_reviews; DROP TABLE IF EXISTS temp.lineage_keys;",
        )?;
        batch.commit_inference(None, changed)?;
        Ok(true)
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
