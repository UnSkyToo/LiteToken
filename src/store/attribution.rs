//! Attribution is a projection. Evidence stays attached to individual Claude
//! fragments and Codex observations so that re-keying, replay and withdrawal
//! can change it without changing usage or invalidating a no-op replay.
use rusqlite::{OptionalExtension, params};

use super::UsageBatch;
use crate::domain::{Source, UsageEvent};
use crate::ingestion::Attribution;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS event_attribution (
    source TEXT NOT NULL,
    event_key TEXT NOT NULL,
    session_key TEXT,
    directory_key TEXT,
    PRIMARY KEY (source, event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS codex_directory_gaps ON event_attribution(session_key)
    WHERE source='codex' AND session_key<>'' AND directory_key IS NULL;
CREATE TRIGGER IF NOT EXISTS retire_attribution AFTER DELETE ON usage_events
BEGIN
    DELETE FROM event_attribution WHERE source=OLD.source AND event_key=OLD.event_key;
END;

CREATE TABLE IF NOT EXISTS claude_attribution (
    event_key TEXT NOT NULL,
    origin TEXT NOT NULL,
    pending INTEGER NOT NULL,
    session_key TEXT,
    directory_key TEXT,
    PRIMARY KEY (event_key, origin, pending)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS retire_claude_pending AFTER DELETE ON claude_pending
BEGIN
    DELETE FROM claude_attribution WHERE event_key=OLD.event_key AND origin=OLD.origin AND pending=1;
END;
CREATE TRIGGER IF NOT EXISTS retire_claude_observation AFTER DELETE ON claude_observations
BEGIN
    DELETE FROM claude_attribution WHERE event_key=OLD.event_key AND origin=OLD.origin AND pending=0;
END;

CREATE TABLE IF NOT EXISTS codex_attribution (
    observation_key TEXT PRIMARY KEY,
    session_key TEXT NOT NULL,
    directory_key TEXT
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS retire_codex_observation AFTER DELETE ON codex_response_observations
BEGIN
    DELETE FROM codex_attribution WHERE observation_key=OLD.observation_key;
END;

CREATE TABLE IF NOT EXISTS codex_directory_context (
    session_key TEXT PRIMARY KEY,
    directory_key TEXT NOT NULL
) WITHOUT ROWID;";

impl UsageBatch<'_> {
    pub(super) fn project_attribution(
        &self,
        source: Source,
        key: &str,
        attribution: &Attribution,
    ) -> rusqlite::Result<()> {
        if attribution.session.is_none() && attribution.directory.is_none() {
            self.0
                .prepare_cached("DELETE FROM event_attribution WHERE source=?1 AND event_key=?2")?
                .execute(params![source.id(), key])?;
        } else {
            self.0.prepare_cached(
                "INSERT INTO event_attribution(source, event_key, session_key, directory_key)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(source, event_key) DO UPDATE SET
                     session_key=excluded.session_key, directory_key=excluded.directory_key
                 WHERE session_key IS NOT excluded.session_key OR directory_key IS NOT excluded.directory_key"
            )?.execute(params![source.id(), key, attribution.session, attribution.directory])?;
        }
        Ok(())
    }

    // The adapter checks the explicit ID or the product layout, UUID
    // and retained file scope. A loose folder hint is only a dedup key.
    pub(crate) fn record_step_session(
        &self,
        event: &UsageEvent,
        session: &str,
    ) -> rusqlite::Result<()> {
        let attribution = Attribution::session(event.source, session);
        if attribution.session.is_some() {
            self.project_attribution(event.source, &event.key, &attribution)?;
        }
        Ok(())
    }

    // A committed prefix can cover several append revisions. The session is
    // encoded in the step key, but another copy may own the winning usage.
    pub(crate) fn backfill_step_session(
        &self,
        key: &str,
        session_key: &str,
    ) -> rusqlite::Result<()> {
        self.0
            .prepare_cached(
                "INSERT INTO event_attribution(source,event_key,session_key)
             SELECT source,event_key,?2 FROM usage_events WHERE source='agy' AND event_key=?1
             ON CONFLICT(source,event_key) DO NOTHING",
            )?
            .execute(params![key, session_key])?;
        Ok(())
    }

    pub(super) fn codex_evidence(&self, key: &str) -> rusqlite::Result<Attribution> {
        self.0
            .prepare_cached(
                "SELECT session_key, directory_key FROM codex_attribution WHERE observation_key=?1",
            )?
            .query_row([key], |row| {
                Ok(Attribution {
                    session: row.get(0)?,
                    directory: row.get(1)?,
                })
            })
            .optional()
            .map(Option::unwrap_or_default)
    }

    // 'observed:' / 'explicit:' are per-ordinal observations. A direct
    // 'response:' (e.g. a token_count snapshot) may share the final event
    // with a later ordinal, but must never move to a different thread.
    pub(super) fn record_codex_evidence(
        &self,
        key: &str,
        attribution: &Attribution,
    ) -> rusqlite::Result<()> {
        if attribution.session.is_some() {
            self.0.prepare_cached(
                "INSERT INTO codex_attribution VALUES (?1, ?2, ?3)
                 ON CONFLICT(observation_key) DO UPDATE SET
                     directory_key=CASE WHEN directory_key IS NULL THEN excluded.directory_key ELSE '' END
                 WHERE excluded.directory_key IS NOT NULL AND directory_key IS NOT excluded.directory_key
                     AND directory_key IS NOT ''"
            )?.execute(params![key, attribution.session, attribution.directory])?;
        }
        Ok(())
    }

    pub(super) fn attribute_direct_codex(
        &self,
        event: &UsageEvent,
        attribution: &Attribution,
    ) -> rusqlite::Result<()> {
        if attribution.session.is_none() {
            return Ok(());
        }
        if event.key.starts_with("response:") {
            self.record_codex_evidence(&event.key, attribution)?;
        }
        self.merge_codex_attribution(&event.key, attribution)
    }

    pub(super) fn merge_codex_attribution(
        &self,
        key: &str,
        attribution: &Attribution,
    ) -> rusqlite::Result<()> {
        self.merge_attribution(Source::Codex, key, attribution)
    }

    // Evidence from different OpenCode layouts and copies can corroborate
    // a directory or contradict it. An absent field has no vote.
    pub(super) fn merge_attribution(
        &self,
        source: Source,
        key: &str,
        attribution: &Attribution,
    ) -> rusqlite::Result<()> {
        let mut combined = self.0.prepare_cached(
            "SELECT session_key, directory_key FROM event_attribution WHERE source=?1 AND event_key=?2"
        )?.query_row([source.id(), key], |row| Ok(Attribution {
            session: row.get(0)?,
            directory: row.get(1)?,
        })).optional()?.unwrap_or_default();
        combined.merge(attribution.clone());
        self.project_attribution(source, key, &combined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::Parser;
    use crate::domain::{Cursor, fingerprint};
    use crate::ingestion::{IngestRecord, scoped_key};
    use crate::store::Store;
    use serde_json::{Value, json};

    const TIME: &str = "2026-12-01T10:00:00Z";
    const A: &str = r"C:\中文 示例\api";
    const B: &str = r"D:\other\api";

    fn claude(id: &str, session: &str, directory: &str, n: u64) -> Value {
        json!({"type":"assistant","timestamp":TIME,"sessionId":session,"cwd":directory,
            "message":{"id":id,"content":"excluded text","usage":{"input_tokens":n,
                "output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}})
    }

    fn parse(source: Source, rows: &[Value]) -> Vec<IngestRecord> {
        let mut parser = Parser::new(source, "physical", None);
        let events = rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                parser
                    .parse_ingest_line(i as u64, row.to_string().as_bytes())
                    .unwrap()
            })
            .collect();
        let cursor = parser.checkpoint();
        for private in ["中文 示例", "other", "excluded text"] {
            assert!(!cursor.contains(private));
        }
        events
    }

    fn save(store: &mut Store, source: Source, origin: &str, rows: &[Value]) {
        let batch = store.begin_batch().unwrap();
        batch.write_ingested(&parse(source, rows), origin).unwrap();
        batch.commit(origin, &Cursor::default()).unwrap();
    }

    fn get(store: &Store, source: Source, key: &str) -> Attribution {
        store
            .connection
            .query_row(
                "SELECT session_key,directory_key FROM usage_events LEFT JOIN event_attribution
             USING(source,event_key) WHERE source=?1 AND event_key=?2",
                params![source.id(), key],
                |row| {
                    Ok(Attribution {
                        session: row.get(0)?,
                        directory: row.get(1)?,
                    })
                },
            )
            .unwrap()
    }

    fn generation(store: &Store) -> i64 {
        store
            .connection
            .query_row("SELECT generation FROM report_version", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_zero_claude_copy_does_not_fill_in_an_unreported_cache_read() {
        let source = Source::Claude;
        for zero_first in [false, true] {
            let mut store = Store::open(":memory:".as_ref()).unwrap();
            let mut live = claude("partial", "s1", A, 10);
            live["message"]["model"] = json!("claude-sonnet-4-6");
            live["message"]["usage"]
                .as_object_mut()
                .unwrap()
                .remove("cache_read_input_tokens");
            let empty = claude("partial", "s2", B, 0);
            let mut entries = [("one", live), ("two", empty)];
            if zero_first {
                entries.reverse();
            }
            for (origin, row) in entries {
                save(&mut store, source, origin, &[row]);
            }
            let raw = store.report(&Default::default()).unwrap().totals;
            assert_eq!(
                (raw.records, raw.input, raw.total, raw.cache_read),
                (1, None, None, None)
            );
            assert_eq!((raw.cache_sample.records, raw.estimated_usd), (0, Some(0)));
            store.refresh_rollups().unwrap();
            assert_eq!(store.report(&Default::default()).unwrap().totals, raw);
            let mut fragment = claude("partial", "s1", A, 0);
            fragment["message"]["usage"] = json!({"cache_read_input_tokens":0});
            save(&mut store, source, "one", &[fragment]);
            let complete = store.report(&Default::default()).unwrap().totals;
            assert_eq!(
                (
                    complete.total,
                    complete.cache_sample.records,
                    complete.estimated_usd
                ),
                (Some(10), 1, Some(30_000_000))
            );
        }
    }

    #[test]
    fn empty_claude_copy_cannot_move_or_reprice_a_live_response() {
        for zero_first in [false, true] {
            let mut store = Store::open(":memory:".as_ref()).unwrap();
            let mut live = claude("a", "s1", A, 10);
            live["message"]["model"] = json!("claude-sonnet-4-6");
            let mut empty = claude("a", "s2", B, 0);
            empty["message"]["model"] = json!("placeholder");
            empty["message"]["usage"]["total_tokens"] = json!(0);
            empty["timestamp"] = json!("2026-11-28T10:00:00Z");
            let mut entries = [("one", live), ("two", empty)];
            if zero_first {
                entries.reverse();
            }
            for (origin, row) in entries {
                save(&mut store, Source::Claude, origin, &[row]);
            }
            let report = store.report(&Default::default()).unwrap();
            assert_eq!(report.models[0].name, "claude-sonnet-4-6");
            assert_eq!(report.totals.total, Some(10));
            assert_eq!(report.totals.estimated_usd, Some(30_000_000));
            let timestamp: i64 = store
                .connection
                .query_row("SELECT timestamp FROM usage_events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                timestamp,
                chrono::DateTime::parse_from_rfc3339(TIME)
                    .unwrap()
                    .timestamp()
            );
        }
    }

    #[test]
    fn zero_copy_never_disputes_live_usage_but_its_fragments_can_later_supply_usage() {
        let source = Source::Claude;
        for zero_first in [false, true] {
            let mut store = Store::open(":memory:".as_ref()).unwrap();
            let live = claude("a", "s1", A, 10);
            let empty = claude("a", "s2", B, 0);
            let mut entries = [("one", &live), ("two", &empty)];
            if zero_first {
                entries.reverse();
            }
            for (origin, row) in entries {
                save(&mut store, source, origin, std::slice::from_ref(row));
            }
            let expected = Attribution {
                session: Some(fingerprint(source, "session", "s1")),
                directory: Some(fingerprint(source, "directory", A)),
            };
            assert_eq!(get(&store, source, "message:a"), expected);
            let before = generation(&store);
            let batch = store.begin_batch().unwrap();
            batch.write_ingested(&parse(source, &[empty]), "").unwrap();
            batch.finish_claude_replay("two").unwrap();
            batch.commit("two", &Cursor::default()).unwrap();
            assert_eq!(get(&store, source, "message:a"), expected);
            assert_eq!(generation(&store), before);
            // The later fragment has no metadata. Only the zero placeholder
            // in this same physical log identifies the second copy.
            save(&mut store, source, "two", &[claude("a", "", "", 20)]);
            assert_eq!(
                get(&store, source, "message:a"),
                Attribution {
                    session: Some(String::new()),
                    directory: Some(String::new()),
                }
            );
            assert_eq!(
                store.report(&Default::default()).unwrap().totals.total,
                Some(20)
            );
        }
    }

    fn usage(parser: &mut Parser, line: &str) -> crate::ingestion::IngestEvent {
        let Some(IngestRecord::Usage(record)) =
            parser.parse_ingest_line(200, line.as_bytes()).unwrap()
        else {
            panic!("expected usage")
        };
        record
    }

    #[test]
    fn duplicate_cwd_is_unknown_without_dropping_usage_or_thread_context() {
        let mut parser = Parser::new(Source::Claude, "one", None);
        let line = r#"{"type":"assistant","timestamp":"2026-12-01T10:00:00Z","sessionId":"s1","cwd":"/a","cwd":"/b","message":{"id":"a","usage":{"input_tokens":10,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        let parsed = usage(&mut parser, line);
        assert_eq!(parsed.event.tokens.total, Some(10));
        assert_eq!(
            parsed.attribution,
            Attribution::session(Source::Claude, "s1")
        );

        let mut parser = Parser::new(Source::Codex, "two", None);
        for line in [
            r#"{"type":"session_meta","payload":{"id":"s2"}}"#,
            r#"{"type":"turn_context","payload":{"cwd":"/before"}}"#,
            r#"{"type":"turn_context","payload":{"model":"m","cwd":"/a","cwd":"/b"}}"#,
        ] {
            parser.parse_ingest_line(0, line.as_bytes()).unwrap();
        }
        let line = r#"{"type":"token_usage_record","timestamp":"2026-12-01T10:00:00Z","ordinal":1,"payload":{"cwd":"/c","cwd":"/d","usage":{"input_tokens":10,"output_tokens":0}}}"#;
        let parsed = usage(&mut parser, line);
        assert_eq!(parsed.event.tokens.total, Some(10));
        assert_eq!(parsed.event.model.as_deref(), Some("m"));
        assert_eq!(
            parsed.attribution,
            Attribution::session(Source::Codex, "s2")
        );
    }

    #[test]
    fn inherited_turn_context_cannot_supply_the_childs_own_directory() {
        let source = Source::Codex;
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        save(
            &mut store,
            source,
            "child",
            &[
                json!({"type":"session_meta","payload":{"id":"child","forked_from_id":"parent","forked_from_ordinal_exclusive":2}}),
                json!({"type":"turn_context","ordinal":1,"payload":{"cwd":A}}),
                response("b", 2, 20),
            ],
        );
        assert_eq!(
            get(&store, source, &scoped_key("response", "child", "b")),
            Attribution::session(source, "child")
        );
    }

    #[test]
    fn missing_thread_or_ambiguous_fork_remains_unproven_on_resume() {
        let source = Source::Codex;
        for meta in [
            json!({"type":"session_meta","payload":{"id":"child","forked_from_id":"parent"}}),
            json!({"type":"session_meta","payload":{}}),
        ] {
            let mut full = Parser::new(source, "one", None);
            let valid = json!({"type":"session_meta","payload":{"id":"child"}});
            for row in [&valid, &meta] {
                full.parse_ingest_line(0, row.to_string().as_bytes())
                    .unwrap();
            }
            let mut resumed_parser = Parser::new(source, "one", Some(&full.checkpoint()));
            let line = response("a", 1, 10).to_string();
            let expected = usage(&mut full, &line);
            let resumed = usage(&mut resumed_parser, &line);
            assert_eq!(resumed.event, expected.event);
            assert_eq!(resumed.attribution, Attribution::default());
            assert_eq!(resumed.attribution, expected.attribution);
            let mut explicit = response("b", 2, 20);
            explicit["payload"]["thread_id"] = json!("parent");
            assert_eq!(
                usage(&mut resumed_parser, &explicit.to_string()).attribution,
                Attribution::session(source, "parent")
            );
            resumed_parser
                .parse_ingest_line(300, valid.to_string().as_bytes())
                .unwrap();
            assert_eq!(
                usage(&mut resumed_parser, &line).attribution,
                Attribution::session(source, "child")
            );
        }
    }

    #[test]
    fn fragments_disagree_independently_and_replay_replaces_only_one_copy() {
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        let source = Source::Claude;
        let original = [claude("a", "s1", A, 10), claude("b", "s1", B, 20)];
        let duplicate = [claude("a", "s2", A, 10), claude("b", "s1", A, 20)];
        save(&mut store, source, "one", &original);
        let first = generation(&store);
        save(&mut store, source, "two", &duplicate);
        let disputed = generation(&store);
        assert!(disputed > first);
        assert_eq!(
            get(&store, source, "message:a"),
            Attribution {
                session: Some(String::new()),
                directory: Some(fingerprint(source, "directory", A))
            }
        );
        assert_eq!(
            get(&store, source, "message:b"),
            Attribution {
                session: Some(fingerprint(source, "session", "s1")),
                directory: Some(String::new())
            }
        );
        save(&mut store, source, "moved", &original);
        assert_eq!(generation(&store), disputed);
        let batch = store.begin_batch().unwrap();
        batch
            .write_ingested(
                &parse(source, &[claude("a", "s2", A, 0), original[1].clone()]),
                "",
            )
            .unwrap();
        batch.finish_claude_replay("two").unwrap();
        batch.commit("two", &Cursor::default()).unwrap();
        assert_eq!(
            get(&store, source, "message:a").session,
            Some(fingerprint(source, "session", "s1"))
        );
        assert_eq!(
            get(&store, source, "message:b").directory,
            Some(fingerprint(source, "directory", B))
        );
    }

    fn response(id: &str, ordinal: u64, n: u64) -> Value {
        json!({"type":"token_usage_record","timestamp":TIME,"ordinal":ordinal,
            "payload":{"response_id":id,"usage":{"input_tokens":n,"output_tokens":0}}})
    }

    #[test]
    fn codex_directory_survives_checkpoint_and_conflicts_across_copies() {
        let source = Source::Codex;
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        let mut parser = Parser::new(source, "one", None);
        for row in [
            json!({"type":"session_meta","payload":{"id":"s"}}),
            json!({"type":"turn_context","payload":{"cwd":A}}),
        ] {
            parser
                .parse_ingest_line(0, row.to_string().as_bytes())
                .unwrap();
        }
        let checkpoint = parser.checkpoint();
        assert!(!checkpoint.contains("中文 示例"));
        let mut parser = Parser::new(source, "one", Some(&checkpoint));
        let event = parser
            .parse_ingest_line(500, response("a", 1, 10).to_string().as_bytes())
            .unwrap()
            .unwrap();
        let batch = store.begin_batch().unwrap();
        batch.write_ingested(&[event], "one").unwrap();
        batch.commit("one", &Cursor::default()).unwrap();
        let key = scoped_key("response", "s", "a");
        assert_eq!(
            get(&store, source, &key).directory,
            Some(fingerprint(source, "directory", A))
        );
        let duplicate = [
            json!({"type":"session_meta","payload":{"id":"s"}}),
            json!({"type":"turn_context","payload":{"cwd":B}}),
            response("a", 1, 10),
        ];
        save(&mut store, source, "two", &duplicate);
        assert_eq!(
            get(&store, source, &key),
            Attribution {
                session: Some(fingerprint(source, "session", "s")),
                directory: Some(String::new())
            }
        );
        let before = generation(&store);
        save(&mut store, source, "two", &duplicate);
        assert_eq!(generation(&store), before);
    }

    #[test]
    fn late_fork_reassigns_origin_but_never_supplies_child_directory_to_parent() {
        let source = Source::Codex;
        let parent = [
            json!({"type":"session_meta","payload":{"id":"parent"}}),
            json!({"type":"turn_context","payload":{"cwd":A}}),
            response("a", 1, 100),
        ];
        let child = [
            json!({"type":"session_meta","payload":{"id":"child"}}),
            json!({"type":"turn_context","payload":{"cwd":B}}),
            response("a", 1, 100),
            response("b", 2, 20),
        ];
        let fork = [json!({"type":"session_meta","payload":{"id":"child",
            "forked_from_id":"parent","forked_from_ordinal_exclusive":2}})];
        for parent_first in [false, true] {
            let mut store = Store::open(":memory:".as_ref()).unwrap();
            let parent_key = scoped_key("response", "parent", "a");
            let child_key = scoped_key("response", "child", "b");
            if parent_first {
                save(&mut store, source, "parent", &parent);
            }
            save(&mut store, source, "child", &child);
            save(&mut store, source, "fork", &fork);
            if !parent_first {
                assert_eq!(
                    get(&store, source, &parent_key),
                    Attribution::session(source, "parent")
                );
                save(&mut store, source, "parent", &parent);
            }
            assert_eq!(
                get(&store, source, &parent_key),
                Attribution {
                    session: Some(fingerprint(source, "session", "parent")),
                    directory: Some(fingerprint(source, "directory", A)),
                }
            );
            assert_eq!(
                get(&store, source, &child_key),
                Attribution {
                    session: Some(fingerprint(source, "session", "child")),
                    directory: Some(fingerprint(source, "directory", B)),
                }
            );
            let old = generation(&store);
            save(&mut store, source, "archive", &child);
            assert_eq!(generation(&store), old);
            assert_eq!(
                store
                    .connection
                    .query_row("SELECT count(*) FROM event_attribution", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                2
            );
            assert_eq!(
                store.report(&Default::default()).unwrap().totals.total,
                Some(120)
            );
        }
    }

    #[test]
    fn file_scopes_missing_sessions_and_invalid_directories_stay_unknown() {
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        let source = Source::Claude;
        let mut malformed = claude("a", "s", A, 10);
        malformed["cwd"] = json!({"note":"ignored"});
        save(
            &mut store,
            source,
            "one",
            &[
                malformed,
                claude("b", " ", "relative", 20),
                claude("", "s", A, 30),
            ],
        );
        assert_eq!(
            get(&store, source, "message:a"),
            Attribution::session(source, "s")
        );
        assert_eq!(get(&store, source, "message:b"), Attribution::default());
        let source = Source::Codex;
        save(
            &mut store,
            source,
            "two",
            &[
                response("a", 1, 10),
                json!({"type":"session_meta","payload":{"id":"s"}}),
                json!({"type":"turn_context","payload":{"cwd":A}}),
                json!({"type":"turn_context","payload":{}}),
                json!({"type":"event_msg","timestamp":TIME,"payload":{"type":"token_count",
                "event_id":"snapshot","info":{"last_token_usage":{"input_tokens":30,"output_tokens":0}}}}),
            ],
        );
        assert_eq!(
            get(&store, source, &scoped_key("response", "physical", "a")),
            Attribution::default()
        );
        assert_eq!(
            get(&store, source, &scoped_key("event", "s", "snapshot")),
            Attribution::session(source, "s")
        );
        assert_eq!(
            store
                .connection
                .query_row("SELECT count(*) FROM event_attribution", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn claude_request_and_entry_identifiers_survive_file_moves() {
        let source = Source::Claude;
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        for (field, key) in [("requestId", "request:k"), ("uuid", "entry:k")] {
            let mut row = claude("", "s", A, 10);
            row[field] = json!("k");
            for origin in ["first", "moved"] {
                save(&mut store, source, origin, std::slice::from_ref(&row));
                assert_eq!(
                    get(&store, source, key),
                    Attribution {
                        session: Some(fingerprint(source, "session", "s")),
                        directory: Some(fingerprint(source, "directory", A))
                    }
                );
            }
        }
        assert_eq!(
            store.report(&Default::default()).unwrap().totals.total,
            Some(20)
        );
    }

    #[test]
    fn a_failed_commit_rolls_back_new_events_and_attribution_together() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("归属 事务.sqlite3");
        let source = Source::Claude;
        let row = claude("a", "s", A, 10);
        let mut unattributed = row.clone();
        unattributed.as_object_mut().unwrap().remove("sessionId");
        unattributed.as_object_mut().unwrap().remove("cwd");
        let cursor = Cursor {
            offset: 100,
            ..Default::default()
        };
        {
            let mut store = Store::open(&path).unwrap();
            let batch = store.begin_batch().unwrap();
            batch
                .write_ingested(&parse(source, &[unattributed]), "one")
                .unwrap();
            batch.commit("one", &cursor).unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.cursor("one").unwrap().unwrap().offset, 100);
        assert_eq!(get(&store, source, "message:a"), Attribution::default());
        let version = generation(&store);
        let batch = store.begin_batch().unwrap();
        batch
            .write_ingested(
                &parse(source, &[row.clone(), claude("b", "s", B, 20)]),
                "one",
            )
            .unwrap();
        assert!(
            batch
                .commit(
                    "one",
                    &Cursor {
                        offset: u64::MAX,
                        ..Default::default()
                    }
                )
                .is_err()
        );
        assert_eq!(store.cursor("one").unwrap().unwrap().offset, 100);
        assert_eq!(generation(&store), version);
        assert_eq!(store.report(&Default::default()).unwrap().totals.records, 1);
        assert_eq!(get(&store, source, "message:a"), Attribution::default());
        save(&mut store, source, "one", &[row]);
        assert_eq!(
            get(&store, source, "message:a").session,
            Some(fingerprint(source, "session", "s"))
        );
        assert!(generation(&store) > version);
    }

    fn directory_for(rows: &[Value]) -> Option<String> {
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        save(&mut store, Source::Codex, "one", rows);
        let attribution = get(&store, Source::Codex, &scoped_key("response", "child", "r"));
        assert_eq!(
            attribution.session,
            Some(fingerprint(Source::Codex, "session", "child"))
        );
        assert_eq!(
            store.report(&Default::default()).unwrap().totals.total,
            Some(110)
        );
        attribution.directory
    }

    fn tagged_response() -> Value {
        let mut row = response("r", 2, 110);
        row["payload"]["turn_id"] = json!("T");
        row
    }

    fn meta() -> Value {
        json!({"type":"session_meta","payload":{"id":"child"}})
    }

    fn turn(id: &str) -> Value {
        json!({"type":"turn_context","payload":{"cwd":A,"turn_id":id}})
    }

    #[test]
    fn different_turn_must_not_claim_response() {
        assert_eq!(
            directory_for(&[meta(), turn("other-turn"), tagged_response()]),
            None
        );
        let mismatched =
            json!({"type":"event_msg","payload":{"type":"user_message","turn_id":"next"}});
        assert_eq!(
            directory_for(&[meta(), turn("T"), mismatched, tagged_response()]),
            None
        );
        assert_eq!(
            directory_for(&[meta(), turn("T"), response("r", 2, 110)]),
            None
        );
        let mut wrong_thread = turn("T");
        // The thread ID belongs in the checkpoint. Keep it distinct from
        // the private directory fragment checked by parse().
        wrong_thread["payload"]["thread_id"] = json!("sibling");
        assert_eq!(
            directory_for(&[meta(), wrong_thread, tagged_response()]),
            None
        );
    }

    #[test]
    fn unnumbered_fork_context_is_unproven() {
        let fork = json!({"type":"session_meta","payload":{"id":"child","forked_from_id":"parent","forked_from_ordinal_exclusive":2}});
        for ordinal in [None, Some(1), Some(2)] {
            let mut context = turn("T");
            context["ordinal"] = json!(ordinal);
            let directory = directory_for(&[fork.clone(), context, tagged_response()]);
            assert_eq!(
                directory,
                (ordinal == Some(2)).then(|| fingerprint(Source::Codex, "directory", A))
            );
        }
    }

    #[test]
    fn same_turn_message_is_not_a_new_turn() {
        let expected = Some(fingerprint(Source::Codex, "directory", A));
        assert_eq!(
            directory_for(&[meta(), turn("T"), tagged_response()]),
            expected
        );
        let msg = json!({"type":"event_msg","payload":{"type":"user_message","turn_id":"T"}});
        assert_eq!(
            directory_for(&[meta(), turn("T"), msg, tagged_response()]),
            expected
        );
    }

    #[test]
    fn checkpoint_preserves_scoped_turn_evidence() {
        let mut parser = Parser::new(Source::Codex, "file", None);
        for row in [meta(), turn("private-turn")] {
            parser
                .parse_ingest_line(0, row.to_string().as_bytes())
                .unwrap();
        }
        let saved = parser.checkpoint();
        assert!(!saved.contains("private-turn") && !saved.contains("中文 示例"));
        let snapshot = |id: &str| {
            json!({"type":"event_msg","timestamp":TIME,"payload":{
                "type":"token_count","turn_id":id,"event_id":"snap",
                "info":{"last_token_usage":{"input_tokens":30,"output_tokens":1}}
            }})
            .to_string()
        };
        let read = |state: &str, id: &str| {
            let mut resumed = Parser::new(Source::Codex, "file", Some(state));
            usage(&mut resumed, &snapshot(id)).attribution.directory
        };
        assert_eq!(
            read(&saved, "private-turn"),
            Some(fingerprint(Source::Codex, "directory", A))
        );
        assert_eq!(read(&saved, "other"), None);
        let mut malformed = tagged_response();
        malformed["payload"]["turn_id"] = json!({"bad":"not an identifier"});
        assert_eq!(directory_for(&[meta(), turn("T"), malformed]), None);
    }
}
