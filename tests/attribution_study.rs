//! Keep the original B0 hypothesis separate from production attribution.
//! Both are checked against the same synthetic sync and committed usage.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use litetoken::adapters::Parser;
use litetoken::app::{Backend, SyncStatus, Update};
use litetoken::domain::{Source, SourcePaths};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

const TIME: &str = "2026-06-01T01:02:03Z";
const A: &str = r"C:\中文 示例\api";
const B: &str = r"D:\other\api";
const DB: &str = "LiteToken/litetoken.sqlite3";

fn paths(root: &Path) -> SourcePaths {
    let name = |source: &str| root.join(source).to_str().unwrap().to_owned();
    SourcePaths {
        claude: name("claude"),
        codex: name("codex"),
        opencode: name("opencode"),
        gemini: name("gemini"),
        antigravity: name("agy"),
    }
}

// Backend::open uses LOCALAPPDATA. Set it only for a fresh subprocess, without
// inheriting home directories or tool overrides. Refuse default discovery.
fn sync(root: &Path) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "attribution_study", "--nocapture"])
        .env_clear()
        .env("B0_FIXTURE", root)
        .env("LOCALAPPDATA", root)
        .env("TEMP", root)
        .env("TMP", root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn worker(root: &Path) {
    assert_eq!(std::env::var_os("LOCALAPPDATA").unwrap(), root.as_os_str());
    let backend = Backend::open().unwrap();
    assert_eq!(backend.paths(), paths(root));
    backend.sync(true);
    let start = Instant::now();
    let mut started = false;
    loop {
        assert!(start.elapsed() < Duration::from_secs(30));
        match backend.try_recv() {
            Some(Update::Sync(SyncStatus::Searching(_))) => started = true,
            Some(Update::Sync(SyncStatus::Progress { .. })) => {}
            Some(Update::Sync(SyncStatus::Finished(summary))) if started => {
                assert_eq!(summary.io_errors, 0);
                return;
            }
            Some(Update::Sync(status)) if started => panic!("{status:?}"),
            _ => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn read_only(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn write(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(path).unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
}

fn assistant(id: &str, session: Option<&str>, cwd: Option<&str>, input: u64) -> Value {
    json!({"type":"assistant","timestamp":TIME,"sessionId":session,"cwd":cwd,
           "message":{"id":id,"model":"test","usage":{"input_tokens":input,
              "cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}})
}

fn response(id: &str, ordinal: u64, input: u64) -> Value {
    json!({"type":"token_usage_record","timestamp":TIME,"ordinal":ordinal,
           "payload":{"response_id":id,"usage":{"input_tokens":input,"output_tokens":0}}})
}

fn database(path: &Path, copy: bool) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session(id TEXT PRIMARY KEY, project_id TEXT);"
    ).unwrap();
    let add = |id: &str, session: &str, v2: bool, n: u64| {
        let sql = if v2 {
            "INSERT INTO session_message VALUES (?1,?2,'assistant',1000,2001,?3)"
        } else {
            "INSERT INTO message VALUES (?1,?2,1000,2000,?3)"
        };
        let body = json!({"role":"assistant","time":{"completed":2000},
                         "tokens":{"input":n,"output":0}});
        db.execute(sql, params![id, session, body.to_string()])
            .unwrap();
    };
    if !copy {
        db.execute("INSERT INTO session VALUES ('s1','p1')", [])
            .unwrap();
        add("v1", "s1", false, 40);
        add("v2", "s2", false, 99);
        add("v2", "s2", true, 20);
    }
    db.execute(
        "INSERT INTO session VALUES ('s3',?1)",
        [if copy { "p2" } else { "p1" }],
    )
    .unwrap();
    add("shared", "s3", true, 10);
}

#[derive(Debug, Default, PartialEq)]
struct Evidence {
    format: &'static str,
    sessions: BTreeSet<String>,
    projects: BTreeSet<String>,
}

type Events = BTreeMap<(String, String), Evidence>;

fn observe(
    events: &mut Events,
    source: Source,
    key: String,
    format: &'static str,
    session: Option<&str>,
    project: Option<&str>,
) {
    let event = events.entry((source.id().into(), key)).or_default();
    event.format = format;
    event.sessions.extend(session.map(str::to_owned));
    event.projects.extend(project.map(str::to_owned));
}

fn rollout(events: &mut Events, path: &Path, source: Source, db: &Connection) {
    let mut parser = Parser::new(source, "fixture", None);
    let mut offset = 0;
    let mut thread = None;
    let mut cwd = None;
    for line in fs::read_to_string(path).unwrap().split_inclusive('\n') {
        let parsed = parser.parse_line(offset, line.as_bytes());
        offset += line.len() as u64;
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            assert!(parsed.is_err());
            continue;
        };
        if row["type"] == "session_meta" {
            thread = row["payload"]["id"].as_str().map(str::to_owned);
            cwd = None;
        }
        if row["type"] == "turn_context" {
            cwd = row["payload"]["cwd"].as_str().map(str::to_owned);
        }
        let Some(event) = parsed.unwrap() else {
            continue;
        };
        if source == Source::Claude {
            observe(
                events,
                source,
                event.key,
                "Claude",
                row["sessionId"].as_str(),
                row["cwd"].as_str(),
            );
        } else if row["type"] == "token_usage_record" {
            // The fixture has one parent level and stable response IDs. Check
            // against the writer's final origin instead of inferring it from the file.
            let origin: String = db
                .query_row(
                    "SELECT min(origin) FROM codex_response_observations
                     WHERE event_key=?1 HAVING count(DISTINCT origin)=1",
                    [&event.key],
                    |r| r.get(0),
                )
                .unwrap();
            let local = Some(origin.as_str()) == thread.as_deref();
            observe(
                events,
                source,
                event.key,
                "Codex response",
                Some(&origin),
                if local { cwd.as_deref() } else { None },
            );
        } else {
            observe(
                events,
                source,
                event.key,
                "Codex snapshot",
                thread.as_deref(),
                cwd.as_deref(),
            );
        }
    }
}

fn opencode(events: &mut Events, path: &Path) {
    let db = read_only(path);
    // This schema and the meaning of project_id are hypotheses, not a
    // dependency of production sync. Missing session rows must not drop usage.
    let mut statement = db
        .prepare(
            "WITH messages AS (
               SELECT id,session_id,time_updated,1 AS layout FROM message
               UNION ALL SELECT id,session_id,time_updated,2 FROM session_message
             ), ranked AS (
               SELECT *, row_number() OVER (
                 PARTITION BY id,session_id ORDER BY time_updated DESC,layout DESC
               ) AS position FROM messages
             )
             SELECT m.id,m.session_id,m.layout,s.project_id FROM ranked m
             LEFT JOIN session s ON s.id=m.session_id WHERE m.position=1",
        )
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    while let Some(r) = rows.next().unwrap() {
        let id: String = r.get(0).unwrap();
        let session: String = r.get(1).unwrap();
        let project: Option<String> = r.get(3).unwrap();
        let layout = if r.get::<_, i64>(2).unwrap() == 1 {
            "OpenCode V1"
        } else {
            "OpenCode V2"
        };
        observe(
            events,
            Source::OpenCode,
            format!("message:{}:{session}:{id}", session.len()),
            layout,
            Some(&session),
            project.as_deref(),
        );
    }
}

fn native(root: &Path, events: &mut Events) {
    let main = root.join("opencode/opencode.db");
    let copy = root.join("opencode/opencode-copy.db");
    fs::create_dir_all(main.parent().unwrap()).unwrap();
    database(&main, false);
    database(&copy, true);
    for path in [&main, &copy] {
        opencode(events, path);
    }
    for (id, session, n) in [("m1", Some("s1"), 20), ("m2", None, 10)] {
        let msg = json!({"role":"assistant","id":id,"sessionID":session,
                       "time":{"created":1000,"completed":2000},"tokens":{"input":n,"output":0}});
        write(
            &root.join(format!("opencode/storage/message/old/{id}.json")),
            &[msg],
        );
        let scope = session.unwrap_or("old");
        observe(
            events,
            Source::OpenCode,
            format!("message:{}:{scope}:{id}", scope.len()),
            "OpenCode JSON",
            session,
            None,
        );
    }

    let gemini = |id: &str, n: u64| {
        json!({"type":"gemini","id":id,"timestamp":TIME,
                                        "tokens":{"input":n,"output":0}})
    };
    write(
        &root.join("gemini/session-old.json"),
        &[json!({"sessionId":"old",
          "messages":[gemini("snapshot",30),gemini("checkpoint",20)]})],
    );
    write(
        &root.join("gemini/session-new.jsonl"),
        &[
            json!({"$set":{"sessionId":"new","messages":[gemini("checkpoint",20)]}}),
            gemini("line", 10),
        ],
    );
    for (id, session) in [
        ("snapshot", "old"),
        ("checkpoint", "old"),
        ("checkpoint", "new"),
        ("line", "new"),
    ] {
        // Shared usage is counted once, but both file-level IDs matter.
        observe(
            events,
            Source::Gemini,
            format!("message:{id}"),
            id,
            Some(session),
            None,
        );
    }

    for (folder, session, n) in [
        ("explicit", Some("s1"), 40),
        ("std/.system_generated/logs", None, 20),
        ("flat", None, 10),
    ] {
        let step = json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":1,
                          "created_at":TIME,"session_id":session.unwrap_or_default(),
                          "input_tokens":n,"output_tokens":0});
        write(
            &root.join(format!("agy/{folder}/transcript_full.jsonl")),
            &[step],
        );
        let key = match folder {
            "flat" => "file-step",
            "explicit" => "step:2:s1:1",
            _ => "step:3:std:1",
        };
        observe(
            events,
            Source::Antigravity,
            key.into(),
            folder,
            session,
            None,
        );
    }
}

type Counts = BTreeMap<(String, String), u64>;

fn usage(db: &Connection) -> Counts {
    let mut query = db
        .prepare("SELECT source,event_key,total_tokens FROM usage_events")
        .unwrap();
    let mut result = Counts::new();
    let mut rows = query.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let source: String = row.get(0).unwrap();
        let mut key: String = row.get(1).unwrap();
        // This fixture has exactly one anonymous file. Its scope is physical.
        if key.starts_with("file-step:") {
            key = "file-step".into();
        }
        // Match store::decode_count's unsigned representation.
        let tokens = (row.get::<_, i64>(2).unwrap() as u64) ^ (1 << 63);
        assert!(result.insert((source, key), tokens).is_none());
    }
    result
}

type Stored = BTreeMap<(String, String), [Option<String>; 2]>;

fn stored(db: &Connection) -> Stored {
    let mut query = db
        .prepare(
            "SELECT source,event_key,session_key,directory_key FROM usage_events
         LEFT JOIN event_attribution USING(source,event_key)",
        )
        .unwrap();
    let mut result = Stored::new();
    let mut rows = query.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let mut key: String = row.get(1).unwrap();
        if key.starts_with("file-step:") {
            key = "file-step".into();
        }
        assert!(
            result
                .insert(
                    (row.get(0).unwrap(), key),
                    [row.get(2).unwrap(), row.get(3).unwrap()]
                )
                .is_none()
        );
    }
    result
}

fn production(events: &Events, counts: &Counts, evidence: &Stored) {
    assert_eq!(events.len(), evidence.len());
    let mut totals = [[(0, 0); 3]; 2];
    let mut identifiers = BTreeMap::new();
    let mut values = BTreeMap::new();
    for (key, event) in events {
        for (dimension, candidates) in [&event.sessions, &event.projects].into_iter().enumerate() {
            let supported = dimension == 0
                || matches!(event.format, "Claude" | "Codex response" | "Codex snapshot");
            let status = match evidence[key][dimension].as_deref() {
                None => 0,
                Some("") => 2,
                Some(id) => {
                    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
                    let label = (&key.0, dimension, candidates.first().unwrap());
                    assert_eq!(*identifiers.entry(label).or_insert(id), id);
                    assert_eq!(*values.entry(id).or_insert(label), label);
                    1
                }
            };
            assert_eq!(
                status,
                if supported {
                    candidates.len().min(2)
                } else {
                    0
                },
                "{key:?} dimension {dimension}"
            );
            totals[dimension][status].0 += 1;
            totals[dimension][status].1 += counts[key];
        }
    }
    println!("production (session, directory) {totals:?}");
    assert_eq!(totals[0], [(4, 50), (14, 420), (2, 30)]);
    assert_eq!(totals[1], [(14, 300), (5, 180), (1, 20)]);
}

fn run(reverse: bool, verified_context: bool) -> (Events, Counts, Stored) {
    let dir = tempfile::Builder::new()
        .prefix("合成 B0 ")
        .tempdir()
        .unwrap();
    let root = dir.path();
    write(
        &root.join("LiteToken/settings.json"),
        &[json!({"paths":paths(root)})],
    );
    let mut events = Events::new();
    native(root, &mut events);
    let parent = root.join("codex/sessions/parent.jsonl");
    let child = root.join("codex/archived_sessions/child.jsonl");
    let raw = root.join("claude/first.jsonl");
    let duplicate = root.join("claude/second.jsonl");
    let main = [
        json!({"type":"session_meta","payload":{"id":"s1"}}),
        json!({"type":"turn_context","payload":{"cwd":A}}),
        response("parent", 1, 100),
        json!({"type":"turn_context","payload":{}}),
        json!({"type":"event_msg","timestamp":TIME,"payload":{"type":"token_count","event_id":"snapshot",
               "info":{"last_token_usage":{"input_tokens":30,"output_tokens":0}}}}),
    ];
    let mut branch = [
        json!({"type":"session_meta","payload":{"id":"s2","forked_from_id":"s1","forked_from_ordinal_exclusive":2}}),
        response("parent", 1, 100),
        json!({"type":"turn_context","ordinal":2,"payload":{"cwd":B}}),
        response("child", 2, 20),
    ];
    if !verified_context {
        // The original fixture put this hint before the inherited response
        // without an ordinal. The child cannot claim that directory.
        branch.swap(1, 2);
        branch[1].as_object_mut().unwrap().remove("ordinal");
    }
    let first = [
        assistant("frag", Some("s1"), Some(A), 10),
        assistant("frag", Some("s1"), Some(A), 40),
        assistant("next", Some("s1"), Some(B), 10),
        assistant("dir", Some("s2"), Some(A), 20),
        assistant("sid", Some("s1"), None, 10),
        assistant("anon", None, Some(B), 10),
    ];
    let second = [
        assistant("dir", Some("s2"), Some(B), 20),
        assistant("sid", Some("s3"), None, 10),
    ];
    let mut batches = [
        (&parent, &main[..], &raw, &first[..]),
        (&child, &branch[..], &duplicate, &second[..]),
    ];
    if reverse {
        batches.reverse();
    }
    for (codex, lines, claude, messages) in batches {
        write(codex, lines);
        write(claude, messages);
        sync(root);
    }
    let (before, before_evidence) = {
        let db = read_only(&root.join(DB));
        (usage(&db), stored(&db))
    };
    let mut tail = OpenOptions::new().append(true).open(&raw).unwrap();
    writeln!(tail, "bad\n{}", assistant("offline", Some("s1"), None, 30)).unwrap();
    let moved = root.join("codex/archived_sessions/moved.jsonl");
    fs::rename(&parent, &moved).unwrap();
    fs::rename(root.join("agy/explicit"), root.join("agy/export")).unwrap();
    sync(root);
    drop(tail);
    let db = read_only(&root.join(DB));
    let after = usage(&db);
    let evidence = stored(&db);
    assert!(
        before_evidence
            .iter()
            .all(|(key, pair)| evidence.get(key) == Some(pair))
    );
    assert_eq!(before.len() + 1, after.len());
    assert!(before.iter().all(|(key, n)| after.get(key) == Some(n)));
    for (path, _, _, _) in batches {
        rollout(
            &mut events,
            if path == &parent { &moved } else { &child },
            Source::Codex,
            &db,
        );
    }
    for (_, _, path, _) in batches {
        rollout(&mut events, path, Source::Claude, &db);
    }
    drop(db);
    fs::rename(&raw, root.join("offline")).unwrap();
    write(&raw, &second);
    sync(root);
    let db = read_only(&root.join(DB));
    assert_eq!(after, usage(&db));
    assert_eq!(evidence, stored(&db));
    (events, after, evidence)
}

#[test]
fn attribution_study() {
    if let Some(root) = std::env::var_os("B0_FIXTURE") {
        return worker(Path::new(&root));
    }
    let (events, counts, evidence) = run(false, true);
    let reversed = run(true, true);
    assert_eq!(events, reversed.0);
    assert_eq!(counts, reversed.1);
    assert_eq!(evidence, reversed.2);
    production(&events, &counts, &evidence);
    let (_, original_counts, original_evidence) = run(false, false);
    assert_eq!(counts, original_counts);
    let mut expected = evidence.clone();
    let child = expected
        .get_mut(&("codex".into(), "response:2:s2:child".into()))
        .unwrap();
    assert!(child[1].take().is_some());
    assert_eq!(original_evidence, expected);
    assert_eq!(events.len(), counts.len());
    assert_eq!(
        counts[&("codex".into(), "response:2:s1:parent".into())],
        100
    );
    assert_eq!(counts[&("codex".into(), "response:2:s2:child".into())], 20);
    assert_eq!(counts[&("claude".into(), "message:frag".into())], 40);
    for (id, cwd) in [("frag", A), ("next", B)] {
        let event = &events[&("claude".into(), format!("message:{id}"))];
        assert!(event.sessions.contains("s1"));
        assert_eq!(event.projects, BTreeSet::from([cwd.to_owned()]));
    }

    // Indices 0/1/2 = unknown, unique, conflicting. Tuple = events, tokens.
    let mut sessions = BTreeSet::new();
    let mut totals = [[(0, 0); 3]; 2];
    let mut rows = BTreeMap::new();
    for (key, event) in &events {
        let row = rows
            .entry((&key.0, event.format))
            .or_insert([[(0, 0); 3]; 2]);
        if event.sessions.len() == 1 {
            sessions.insert((&key.0, event.sessions.first().unwrap()));
        }
        for (dimension, set) in [&event.sessions, &event.projects].into_iter().enumerate() {
            let status = set.len().min(2);
            for entry in [&mut totals[dimension][status], &mut row[dimension][status]] {
                entry.0 += 1;
                entry.1 += counts[key];
            }
        }
    }
    for (format, row) in rows {
        println!("{format:?} {row:?}");
    }
    println!("total {totals:?}");
    assert_eq!(
        sessions
            .iter()
            .filter(|(_, id)| id.as_str() == "s1")
            .count(),
        4
    );
    assert_eq!(totals[0], [(4, 50), (14, 420), (2, 30)]);
    assert_eq!(totals[1], [(12, 250), (6, 220), (2, 30)]);
}

// The same five logical events arrive in one pass or through four partial
// lines, a corrected database row, process restarts and duplicate appends.
// Expected counts and fees are independent of the adapter implementations.
#[test]
fn full_and_incremental_import_match_hand_counted_usage_and_fees() {
    use litetoken::{domain::Query, store::Store};
    let run = |split: bool| {
        let dir = tempfile::Builder::new()
            .prefix("合成 悉数核验 ")
            .tempdir()
            .unwrap();
        let root = dir.path();
        write(
            &root.join("LiteToken/settings.json"),
            &[json!({"paths":paths(root)})],
        );
        let logs = [
            (
                "claude/project.jsonl",
                json!({
                    "type":"assistant","timestamp":TIME,"sessionId":"a","cwd":A,
                    "message":{"id":"a","model":"claude-sonnet-4-6","usage":{
                        "input_tokens":10,"cache_read_input_tokens":2,"cache_creation_input_tokens":1,"output_tokens":3}}
                }),
            ),
            (
                "codex/sessions/log.jsonl",
                json!({
                    "type":"token_usage_record","timestamp":TIME,
                    "payload":{"thread_id":"b","response_id":"b","model":"gpt-5.4",
                        "usage":{"input_tokens":20,"cached_input_tokens":4,"output_tokens":2}}
                }),
            ),
            (
                "gemini/session-test.jsonl",
                json!({
                    "type":"gemini","id":"c","timestamp":TIME,"model":"gemini-2.5-flash-lite",
                    "tokens":{"input":30,"cached":5,"output":3,"thoughts":4,"tool":2}
                }),
            ),
            (
                "agy/explicit/transcript_full.jsonl",
                json!({
                    "type":"PLANNER_RESPONSE","status":"DONE","step_index":1,"created_at":TIME,
                    "session_id":"d","model":"gpt-5.4","input_tokens":12,"output_tokens":1
                }),
            ),
        ];
        for (path, row) in &logs {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let line = format!("{row}\n");
            fs::write(
                path,
                &line.as_bytes()[..if split { line.len() / 2 } else { line.len() }],
            )
            .unwrap();
        }
        fs::create_dir(root.join("opencode")).unwrap();
        let db = Connection::open(root.join("opencode/opencode.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
             CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
        ).unwrap();
        let before =
            json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":99,"output":0}});
        db.execute(
            "INSERT INTO message VALUES('m','e',1000,2000,?1)",
            [before.to_string()],
        )
        .unwrap();
        if split {
            sync(root);
            assert_eq!(
                usage(&read_only(&root.join(DB)))
                    .values()
                    .copied()
                    .collect::<Vec<_>>(),
                [99]
            );
            for (path, row) in &logs {
                let line = format!("{row}\n");
                OpenOptions::new()
                    .append(true)
                    .open(root.join(path))
                    .unwrap()
                    .write_all(&line.as_bytes()[line.len() / 2..])
                    .unwrap();
            }
        }
        let after = json!({"role":"assistant","time":{"completed":3000},"cost":0.0001,
            "tokens":{"input":3,"output":4,"reasoning":1,"cache":{"read":1,"write":2}}});
        db.execute(
            "INSERT INTO session_message VALUES('m','e','assistant',1000,3000,?1)",
            [after.to_string()],
        )
        .unwrap();
        sync(root);
        let path = root.join(DB);
        let initial = usage(&read_only(&path));
        for (path, row) in &logs {
            writeln!(
                OpenOptions::new()
                    .append(true)
                    .open(root.join(path))
                    .unwrap(),
                "{row}"
            )
            .unwrap();
        }
        sync(root);
        sync(root);
        assert_eq!(usage(&read_only(&path)), initial);
        let store = Store::open(&path).unwrap();
        for (source, n, cost) in [
            ("claude", 16, 79_350_000),
            ("codex", 22, 71_000_000),
            ("opencode", 11, 100_000_000),
            ("gemini", 39, 5_550_000),
            ("agy", 13, 45_000_000),
        ] {
            let t = store
                .report(&Query {
                    source: Some(source.into()),
                    ..Default::default()
                })
                .unwrap()
                .totals;
            assert_eq!(
                (t.records, t.total, t.estimated_usd),
                (1, Some(n), Some(cost)),
                "{source}"
            );
        }
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total, totals.estimated_usd),
            (5, Some(101), Some(300_900_000))
        );
        assert_eq!(
            (totals.input, totals.output, totals.recorded_cost_records),
            (Some(83), Some(18), 1)
        );
        let sample = totals.cache_sample;
        assert_eq!((sample.records, sample.input, sample.read), (4, 71, 12));
        (initial, totals)
    };
    assert_eq!(run(false), run(true));
}
