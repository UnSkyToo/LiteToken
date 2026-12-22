use serde_json::{Value, json};

use super::*;

fn parse(parser: &mut Parser, offset: u64, row: Value) -> Option<UsageEvent> {
    parser
        .parse_line(offset, row.to_string().as_bytes())
        .unwrap()
}

fn assistant(id: &str, model: Option<&str>, usage: Value) -> Value {
    json!({
        "type": "assistant",
        "timestamp": "2026-01-02T08:00:00+08:00",
        "message": { "id": id, "model": model, "usage": usage, "content": ["synthetic text"] }
    })
}

fn snapshot(time: &str, cumulative: Value, last: Value) -> Value {
    json!({
        "timestamp": time, "type": "event_msg", "payload": {
            "type": "token_count", "info": {
                "total_token_usage": cumulative,
                "last_token_usage": last
            }
        }
    })
}

fn counters(input: u64, output: u64, cache_read: u64, cache_write: Option<u64>) -> Value {
    json!({
        "input_tokens": input, "output_tokens": output, "total_tokens": input + output,
        "cached_input_tokens": cache_read, "cache_write_input_tokens": cache_write,
        "reasoning_output_tokens": output / 2
    })
}

#[test]
fn claude_fragments_share_a_key_and_merge_across_checkpoints() {
    let mut parser = Parser::new(Source::Claude, "会话", None);
    let first = parse(
        &mut parser,
        0,
        assistant(
            "msg_a",
            Some("claude-example"),
            json!({
                "input_tokens": 12, "cache_read_input_tokens": 30, "output_tokens": 1
            }),
        ),
    )
    .unwrap();
    assert_eq!(first.timestamp, 1_767_312_000);
    assert_eq!(
        first.tokens,
        Tokens {
            output: Some(1),
            cache_read: Some(30),
            ..Tokens::default()
        }
    );
    let state = parser.checkpoint();
    assert!(!state.contains("synthetic text"));
    let mut parser = Parser::new(Source::Claude, "会话", Some(&state));
    let final_row = assistant(
        "msg_a",
        None,
        json!({
            "cache_creation_input_tokens": 8, "output_tokens": 5,
            "cache_creation": { "ephemeral_5m_input_tokens": 5, "ephemeral_1h_input_tokens": 3 }
        }),
    );
    let last = parse(&mut parser, 200, final_row.clone()).unwrap();
    assert_eq!(last.key, first.key);
    assert_eq!(last.model.as_deref(), Some("claude-example"));
    assert_eq!(
        last.tokens,
        Tokens {
            input: Some(50),
            output: Some(5),
            total: Some(55),
            cache_read: Some(30),
            cache_write: Some(8),
            cache_write_extended: Some(3)
        }
    );
    assert_eq!(parse(&mut parser, 400, final_row), Some(last));
}

#[test]
fn claude_skips_non_usage_and_flags_invalid_signed_counts() {
    let mut parser = Parser::new(Source::Claude, "a", None);
    assert_eq!(parser.parse_line(0, b"\xef\xbb\xbf\r\n"), Ok(None));
    assert_eq!(parser.parse_line(1, b"{bad}\r\n"), Err(ParseError::Json));
    assert_eq!(
        parser.parse_line(8, b"{\"type\":\"user\",\"content\":\"\xff\"}"),
        Err(ParseError::Json)
    );
    assert!(
        parse(
            &mut parser,
            10,
            json!({ "type": "user", "message": "synthetic" })
        )
        .is_none()
    );
    assert!(
        parse(
            &mut parser,
            20,
            assistant(
                "synthetic",
                Some("<synthetic>"),
                json!({
                    "output_tokens": 10
                })
            )
        )
        .is_none()
    );
    let invalid = assistant("invalid", None, json!({ "cache_read_input_tokens": -1 }));
    assert_eq!(
        parser.parse_line(30, invalid.to_string().as_bytes()),
        Err(ParseError::Tokens)
    );
    let overflow = assistant(
        "overflow",
        None,
        json!({
            "input_tokens": i64::MAX, "cache_read_input_tokens": 1, "cache_creation_input_tokens": 0
        }),
    );
    assert_eq!(
        parser.parse_line(40, overflow.to_string().as_bytes()),
        Err(ParseError::Tokens)
    );
    let recovered = parse(&mut parser, 50, assistant("valid", None, json!({
        "input_tokens": 4, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 3
    }))).unwrap();
    assert_eq!(recovered.model, None);
    assert_eq!(recovered.tokens.total, Some(7));
}

#[test]
fn codex_keeps_last_request_and_subtracts_cumulative_after_resume() {
    let mut parser = Parser::new(Source::Codex, "rollout-1", None);
    assert!(
        parse(
            &mut parser,
            0,
            json!({
                "type": "session_meta", "payload": { "id": "thread-1", "model_provider": "openai" }
            })
        )
        .is_none()
    );
    assert!(
        parse(
            &mut parser,
            20,
            json!({
                "type": "turn_context", "payload": { "model": "first-model" }
            })
        )
        .is_none()
    );
    let first = snapshot(
        "2026-01-02T00:00:01Z",
        counters(90, 15, 60, None),
        counters(20, 5, 10, None),
    );
    let first = parse(&mut parser, 30, first).unwrap();
    assert_eq!(first.model.as_deref(), Some("first-model"));
    assert_eq!(
        first.tokens,
        Tokens {
            input: Some(20),
            output: Some(5),
            total: Some(25),
            cache_read: Some(10),
            cache_write: None,
            cache_write_extended: None
        }
    );

    let mut parser = Parser::new(Source::Codex, "rollout-1", Some(&parser.checkpoint()));
    let unchanged = snapshot(
        "2026-01-02T00:00:02Z",
        counters(90, 15, 60, None),
        counters(20, 5, 10, None),
    );
    assert!(parse(&mut parser, 40, unchanged).is_none());
    assert!(parse(&mut parser, 50, json!({
        "type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_settings": { "model": "second-model" }
        }
    })).is_none());

    let delta = snapshot(
        "2026-01-02T00:00:03Z",
        counters(100, 18, 65, Some(1)),
        Value::Null,
    );
    let delta = parse(&mut parser, 60, delta).unwrap();
    assert_eq!(delta.model.as_deref(), Some("second-model"));
    assert_eq!(
        delta.tokens,
        Tokens {
            input: Some(10),
            output: Some(3),
            total: Some(13),
            cache_read: Some(5),
            cache_write: None,
            cache_write_extended: None
        }
    );

    let rewind = snapshot(
        "2026-01-02T00:00:04Z",
        counters(6, 1, 0, Some(0)),
        Value::Null,
    );
    assert!(parse(&mut parser, 70, rewind).is_none());
    let recovered = snapshot(
        "2026-01-02T00:00:05Z",
        counters(107, 20, 65, Some(1)),
        Value::Null,
    );
    let recovered = parse(&mut parser, 80, recovered).unwrap();
    assert_eq!(recovered.tokens.total, Some(9));
    assert_ne!(recovered.key, delta.key);
}

#[test]
fn codex_foreign_response_does_not_borrow_model_or_hide_local_snapshot() {
    let mut parser = Parser::new(Source::Codex, "log", None);
    parse(
        &mut parser,
        0,
        json!({"type":"session_meta","payload":{"id":"parent","model":"gpt-5.4"}}),
    );
    let usage = counters(10, 2, 0, None);
    let child = parse(
        &mut parser,
        20,
        json!({
            "type":"token_usage_record","timestamp":"2026-12-21T12:00:00Z",
            "payload":{"thread_id":"child","response_id":"abc","usage":usage}
        }),
    )
    .unwrap();
    assert!(child.model.is_none());
    let mut parser = Parser::new(Source::Codex, "log", Some(&parser.checkpoint()));
    let local = parse(
        &mut parser,
        30,
        snapshot("2026-12-21T12:00:01Z", usage.clone(), usage),
    )
    .unwrap();
    assert_eq!(local.tokens.total, Some(12));
    assert_eq!(local.model.as_deref(), Some("gpt-5.4"));
}

#[test]
fn codex_state_reader_observes_committed_wal_and_leaves_closed_database_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("索引 %23 #.sqlite");
    let source = rusqlite::Connection::open(&path).unwrap();
    source
        .execute_batch(
            "PRAGMA journal_mode=WAL;
        CREATE TABLE threads(id TEXT PRIMARY KEY,name TEXT);
        INSERT INTO threads VALUES ('one','synthetic');
        BEGIN IMMEDIATE; INSERT INTO threads VALUES ('two','pending');",
        )
        .unwrap();
    let names = || {
        let mut ids = Vec::new();
        codex::state_names(&path, |id, _| {
            ids.push(id.to_owned());
            true
        })
        .unwrap();
        ids.sort();
        ids
    };
    assert_eq!(names(), ["one"]);
    source.execute_batch("COMMIT").unwrap();
    assert_eq!(names(), ["one", "two"]);
    drop(source);
    assert_eq!(names(), ["one", "two"]);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn codex_foreign_snapshots_and_settings_keep_separate_baselines_across_restarts() {
    let mut parser = Parser::new(Source::Codex, "log", None);
    parse(
        &mut parser,
        0,
        json!({"type":"session_meta","payload":{"id":"parent","model":"gpt-5"}}),
    );
    let sample = |thread: &str, input| {
        let mut row = snapshot(
            "2026-12-02T03:00:00Z",
            counters(input, 0, 0, None),
            Value::Null,
        );
        row["payload"]["thread_id"] = json!(thread);
        row
    };
    assert_eq!(
        parse(&mut parser, 1, sample("parent", 100))
            .unwrap()
            .tokens
            .total,
        Some(100)
    );
    parse(
        &mut parser,
        2,
        json!({"type":"event_msg","payload":{"type":"thread_settings_applied",
        "thread_id":"child","thread_settings":{"model":"gpt-5-mini"}}}),
    );
    assert!(parse(&mut parser, 3, sample("child", 300)).is_none());
    let mut parser = Parser::new(Source::Codex, "log", Some(&parser.checkpoint()));
    let child = parse(&mut parser, 4, sample("child", 310)).unwrap();
    assert!(child.key.starts_with("snapshot:5:child:"));
    assert_eq!(
        (child.tokens.total, child.model.as_deref()),
        (Some(10), Some("gpt-5-mini"))
    );
    let parent = parse(&mut parser, 5, sample("parent", 120)).unwrap();
    assert_eq!(
        (parent.tokens.total, parent.model.as_deref()),
        (Some(20), Some("gpt-5"))
    );
    assert!(parse(&mut parser, 6, sample("child", 310)).is_none());
}

#[test]
fn codex_explicit_matching_response_id_still_identifies_a_child_replay() {
    let mut parser = Parser::new(Source::Codex, "log", None);
    parse(
        &mut parser,
        0,
        json!({"type":"session_meta","payload":{"id":"parent"}}),
    );
    let usage = counters(10, 2, 0, None);
    parse(
        &mut parser,
        20,
        json!({"type":"token_usage_record","timestamp":"2026-12-21T12:00:00Z",
            "payload":{"thread_id":"child","response_id":"abc","usage":usage}
        }),
    )
    .unwrap();
    let mut copy = snapshot("2026-12-21T12:00:01Z", usage.clone(), usage);
    copy["payload"]["response_id"] = json!("abc");
    assert!(parse(&mut parser, 30, copy).is_none());
}

#[test]
fn codex_response_preserves_exact_usage_and_suppresses_legacy_copy() {
    let response = json!({
        "timestamp": "2026-01-02T00:00:00Z", "type": "token_usage_record", "payload": {
            "thread_id": "thread-modern", "session_id": "session-modern", "turn_id": "turn-a",
            "root_turn_id": "turn-a", "response_id": "resp_a", "model": "request-model",
            "usage": counters(36, 3, 30, Some(4)), "thread_token_usage": counters(78, 9, 55, Some(6))
        }
    });
    let mut parser = Parser::new(Source::Codex, "plain", None);
    let primary = parse(&mut parser, 200, response.clone()).unwrap();
    assert_eq!(primary.model.as_deref(), Some("request-model"));
    assert_eq!(
        primary.tokens,
        Tokens {
            input: Some(36),
            output: Some(3),
            total: Some(39),
            cache_read: Some(30),
            cache_write: Some(4),
            cache_write_extended: None
        }
    );
    let mut parser = Parser::new(Source::Codex, "plain", Some(&parser.checkpoint()));
    let legacy_copy = snapshot(
        "2026-01-02T00:00:01Z",
        counters(78, 9, 55, Some(6)),
        counters(36, 3, 30, Some(4)),
    );
    assert!(parse(&mut parser, 300, legacy_copy).is_none());
    let context_size = snapshot(
        "2026-01-02T00:00:02Z",
        counters(78, 9, 55, Some(6)),
        json!({
            "input_tokens": 0, "output_tokens": 0, "total_tokens": 128_000
        }),
    );
    assert!(parse(&mut parser, 400, context_size).is_none());

    let next = snapshot(
        "2026-01-02T00:00:03Z",
        counters(90, 10, 60, Some(6)),
        Value::Null,
    );
    assert_eq!(
        parse(&mut parser, 500, next).unwrap().tokens.total,
        Some(13)
    );

    let mut archive = Parser::new(Source::Codex, "fork-with-copied-history", None);
    assert_eq!(parse(&mut archive, 10, response).unwrap().key, primary.key);
}

#[test]
fn codex_missing_timestamp_does_not_reattribute_usage_to_next_day() {
    let mut parser = Parser::new(Source::Codex, "rollout", None);
    let invalid_time = snapshot("", counters(20, 10, 0, None), Value::Null);
    assert_eq!(
        parser.parse_line(0, invalid_time.to_string().as_bytes()),
        Err(ParseError::Timestamp)
    );
    let valid = snapshot(
        "2026-01-03T00:00:00Z",
        counters(30, 15, 0, None),
        Value::Null,
    );
    let event = parse(&mut parser, 10, valid).unwrap();
    assert_eq!(event.tokens.total, Some(15));
    assert_eq!(event.model, None);
}

#[test]
fn explicit_codex_response_identifiers_distinguish_identical_usage() {
    let mut parser = Parser::new(Source::Codex, "rollout", None);
    let primary = parse(
        &mut parser,
        0,
        json!({
            "timestamp": "2026-01-02T00:00:00Z", "type": "token_usage_record", "payload": {
                "response_id": "resp_one", "usage": counters(10, 5, 1, None)
            }
        }),
    )
    .unwrap();
    let mut legacy = snapshot(
        "2026-01-02T00:00:01Z",
        Value::Null,
        counters(10, 5, 1, None),
    );
    legacy["payload"]["response_id"] = "resp_two".into();
    let next = parse(&mut parser, 10, legacy).unwrap();
    assert_eq!(primary.tokens, next.tokens);
    assert_ne!(primary.key, next.key);
}

#[test]
fn codex_does_not_pair_distant_or_inconsistent_legacy_snapshots() {
    let response = json!({
        "timestamp": "2026-01-02T00:00:00Z", "type": "token_usage_record", "payload": {
            "response_id": "resp_one", "usage": counters(10, 5, 1, None),
            "thread_token_usage": counters(100, 50, 10, None)
        }
    });
    for (time, cumulative) in [
        ("2026-01-02T00:00:01Z", counters(110, 55, 11, None)),
        ("2026-01-02T00:10:00Z", counters(100, 50, 10, None)),
    ] {
        let mut parser = Parser::new(Source::Codex, "rollout", None);
        assert!(parse(&mut parser, 0, response.clone()).is_some());
        let same_usage = snapshot(time, cumulative, counters(10, 5, 1, None));
        let event = parse(&mut parser, 100, same_usage).unwrap();
        assert_eq!(event.tokens.total, Some(15));
    }

    let mut parser = Parser::new(Source::Codex, "rollout", None);
    let prior = snapshot(
        "2026-01-01T23:59:59Z",
        counters(90, 30, 10, None),
        Value::Null,
    );
    assert!(parse(&mut parser, 0, prior).is_some());
    assert!(parse(&mut parser, 100, response).is_some());
    let shadow = snapshot(
        "2026-01-02T00:00:01Z",
        counters(100, 35, 11, None),
        counters(10, 5, 1, None),
    );
    assert!(parse(&mut parser, 200, shadow).is_none());
}

#[test]
fn codex_distinguishes_new_exact_usage_from_rate_limit_repeats() {
    let mut parser = Parser::new(Source::Codex, "rollout", None);
    let total = counters(40, 10, 2, None);
    let mut first = snapshot(
        "2026-01-02T00:00:00Z",
        total.clone(),
        counters(10, 5, 1, None),
    );
    first["payload"]["rate_limits"]["limit_id"] = "priority".into();
    assert!(parse(&mut parser, 0, first.clone()).is_some());
    assert!(parse(&mut parser, 100, first.clone()).is_none());
    let mut changed = snapshot("2026-01-02T00:00:01Z", total, counters(11, 6, 2, None));
    changed["payload"]["rate_limits"]["limit_id"] = "standard".into();
    assert_eq!(
        parse(&mut parser, 200, changed).unwrap().tokens.total,
        Some(17)
    );
    let mut parser = Parser::new(Source::Codex, "rollout", Some(&parser.checkpoint()));
    first["timestamp"] = "2026-01-02T00:00:02Z".into();
    assert!(parse(&mut parser, 300, first).is_none());
}

#[test]
fn codex_fork_skips_proven_inherited_ordinals_and_establishes_baseline() {
    let mut parser = Parser::new(Source::Codex, "child-file", None);
    parse(
        &mut parser,
        0,
        json!({
            "type": "session_meta", "ordinal": 82, "payload": {
                "id": "child", "forked_from_id": "parent",
                "forked_from_ordinal_exclusive": 82,
                "history_base": { "thread_id": "parent", "end_ordinal_exclusive": 82 }
            }
        }),
    );
    let checkpoint = parser.checkpoint();
    let mut parser = Parser::new(Source::Codex, "child-file", Some(&checkpoint));
    let mut inherited = snapshot(
        "2026-01-02T00:00:01Z",
        counters(90, 15, 60, None),
        counters(20, 5, 10, None),
    );
    inherited["ordinal"] = 81.into();
    assert!(parse(&mut parser, 100, inherited).is_none());
    let mut child = snapshot(
        "2026-01-02T00:00:02Z",
        counters(92, 16, 60, None),
        Value::Null,
    );
    child["ordinal"] = 83.into();
    let event = parse(&mut parser, 200, child.clone()).unwrap();
    assert!(event.key.starts_with("snapshot:5:child:"));
    assert_eq!(event.tokens.total, Some(3));

    let mut untethered = Parser::new(Source::Codex, "child-file", Some(&checkpoint));
    assert!(parse(&mut untethered, 200, child).is_none());
    let last = snapshot(
        "2026-01-02T00:00:03Z",
        counters(97, 18, 60, None),
        Value::Null,
    );
    assert_eq!(
        parse(&mut untethered, 300, last).unwrap().tokens.total,
        Some(7)
    );
}

#[test]
fn previous_claude_and_codex_checkpoints_deserialize() {
    let checkpoint = r#"{
        "claude":{"key":"message:msg_a","model":"retained-model",
            "usage":{"input":4,"output":1,"total":null,"cache_read":2,"cache_write":0}},
        "codex":{"thread":"saved-thread","modern":{"id":"saved-response",
            "usage":{"input":4,"output":1,"total":5,"cache_read":2,"cache_write":null}}}
    }"#;
    let mut claude = Parser::new(Source::Claude, "rollout", Some(checkpoint));
    let event = parse(
        &mut claude,
        100,
        assistant("msg_a", None, json!({"output_tokens":3})),
    )
    .unwrap();
    assert_eq!(event.model.as_deref(), Some("retained-model"));
    assert_eq!(event.tokens.total, Some(9));
    assert_eq!(event.tokens.cache_write_extended, None);

    let mut codex = Parser::new(Source::Codex, "rollout", Some(checkpoint));
    let mut duplicate = snapshot("2026-01-02T00:00:01Z", Value::Null, counters(4, 1, 2, None));
    duplicate["payload"]["response_id"] = "saved-response".into();
    assert!(parse(&mut codex, 100, duplicate).is_none());
}

#[test]
fn large_transcript_content_is_ignored_while_usage_is_parsed() {
    let content = r#"{"usage":{"input_tokens":"ignored"},"parts":[0,1,2]},"#.repeat(24_000);
    let claude = format!(
        r#"{{"type":"assistant","timestamp":"2026-01-02T00:00:00Z","message":{{"content":[{content}null],"id":"msg_large","usage":{{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":3,"cache_read_input_tokens":4}}}}}}"#,
    );
    let mut parser = Parser::new(Source::Claude, "large", None);
    let event = parser.parse_line(0, claude.as_bytes()).unwrap().unwrap();
    assert_eq!(event.tokens.total, Some(22));
    assert!(!parser.checkpoint().contains("ignored"));

    let codex = format!(
        r#"{{"type":"response_item","payload":{{"type":"message","content":[{content}null]}}}}"#,
    );
    let mut parser = Parser::new(Source::Codex, "large", None);
    assert_eq!(parser.parse_line(0, codex.as_bytes()), Ok(None));
}
