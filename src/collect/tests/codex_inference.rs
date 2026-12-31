use super::*;
use crate::domain::fingerprint;
use crate::store::{
    ReportReader,
    analysis::{Analysis, Bucket, Dimension, Inference, Selection},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

mod lineage;

const A: &str = r"C:\开发 项目\客户端";
const B: &str = r"D:\开发 项目\客户端";

struct Fixture {
    dir: tempfile::TempDir,
    paths: SourcePaths,
    logs: PathBuf,
    state: Connection,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("合成 Codex");
        let logs = home.join("sessions");
        fs::create_dir_all(&logs).unwrap();
        let paths = SourcePaths {
            codex: home.display().to_string(),
            ..absent_sources(dir.path())
        };
        let state = Connection::open(home.join("state_5.sqlite")).unwrap();
        state
            .execute_batch(
                "PRAGMA journal_mode=WAL;
            CREATE TABLE threads(id TEXT PRIMARY KEY,rollout_path TEXT,created_at INTEGER,cwd TEXT);
            CREATE TABLE thread_spawn_edges(child_thread_id TEXT,parent_thread_id TEXT);",
            )
            .unwrap();
        let store = Store::open(&dir.path().join("litetoken.sqlite3")).unwrap();
        Self {
            dir,
            paths,
            logs,
            state,
            store,
        }
    }
    fn file(&self, id: &str) -> PathBuf {
        let log = self.logs.join(format!("{id}.jsonl"));
        self.state
            .execute(
                "INSERT INTO threads VALUES(?1,?2,0,?3)",
                params![id, log.to_string_lossy(), format!(r"\\?\{A}")],
            )
            .unwrap();
        log
    }
    fn db(&self) -> PathBuf {
        self.dir.path().join("litetoken.sqlite3")
    }
    fn sync(&mut self) {
        let stats = synchronize(&mut self.store, &self.paths, |_, _| {}).unwrap();
        assert_eq!(stats[1].io_errors, 0);
    }
    fn load(&self, selection: Selection) -> Analysis {
        let q = Query::default();
        let r = ReportReader::open(&self.db()).unwrap();
        let (version, report) = r
            .report_interruptible(&q, false, || false)
            .unwrap()
            .unwrap();
        let result = r
            .analysis(&q, version, &selection, || false)
            .unwrap()
            .unwrap();
        if selection.directory.is_none() {
            assert_eq!(result.matched, report.totals);
        }
        result
    }
}

fn directories() -> Selection {
    Selection {
        dimension: Dimension::Directory,
        ..Default::default()
    }
}
fn meta(id: &str) -> Value {
    json!({"type":"session_meta","payload":{"id":id,"cwd":A}})
}
fn edge(kind: &str, t: &str, n: u64) -> Value {
    json!({"type":"event_msg","ordinal":n,"payload":{"type":kind,"turn_id":t}})
}
fn ctx(t: &str, cwd: &str, n: u64) -> Value {
    json!({"type":"turn_context","ordinal":n,"payload":{"turn_id":t,"cwd":cwd,"model":"gpt-5.4"}})
}
fn snapshot(n: u64) -> Value {
    json!({"type":"event_msg","ordinal":n,"timestamp":format!("2026-12-02T03:00:{n:02}Z"),"payload":{
        "type":"token_count","info":{"last_token_usage":{"input_tokens":n,"output_tokens":1}}}})
}
fn lines(rows: &[Value]) -> String {
    rows.iter().map(|v| format!("{v}\n")).collect()
}
fn complete(id: &str) -> String {
    lines(&[
        meta(id),
        edge("task_started", "turn", 1),
        ctx("turn", A, 2),
        snapshot(3),
        edge("task_complete", "turn", 4),
    ])
}
fn agent() -> String {
    lines(&[
        json!({"type":"session_meta","payload":{"id":"child","cwd":A,"forked_from_id":"parent"}}),
        meta("parent"),
        json!({"type":"token_usage_record","timestamp":"2026-12-02T03:01:00Z","ordinal":3,
            "payload":{"thread_id":"child","session_id":"parent","response_id":"r","model":"gpt-5.4",
            "usage":{"input_tokens":11,"output_tokens":1}}}),
    ])
}

#[test]
fn turn_waits_for_complete_end_and_retracts_only_conflicting_turn_even_across_files() {
    let mut f = Fixture::new();
    let file = f.file("t");
    let rows = complete("t");
    fs::write(&file, &rows[..rows.len() - 1]).unwrap();
    f.sync();
    let initial = f.load(directories());
    assert_eq!(initial.matched.total, Some(4));
    assert_eq!(initial.inferred.records, 0);
    let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
    writeln!(writer).unwrap();
    f.sync();
    let group = f.load(directories());
    assert_eq!(
        group.inference_totals[Inference::Turn as usize].total,
        Some(4)
    );
    assert_eq!(group.direct.records, 0);
    let db = Connection::open(f.db()).unwrap();
    let sequence = || {
        db.query_row("SELECT generation FROM report_version", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let old = sequence();
    let next = lines(&[
        edge("turn_started", "other", 5),
        ctx("other", B, 6),
        snapshot(7),
        edge("turn_aborted", "other", 8),
    ]);
    writer.write_all(&next.as_bytes()[..12]).unwrap();
    f.sync();
    assert_eq!(sequence(), old);
    writer.write_all(&next.as_bytes()[12..]).unwrap();
    f.sync();
    let split = f.load(directories());
    assert_eq!((split.group_count, split.inferred.total), (2, Some(12)));
    assert!(split.rows[0].key.matches_directory(B));
    let mut visible = split;
    let reader = ReportReader::open(&f.db()).unwrap();
    titles::load(&reader, &f.paths, &directories(), &mut visible, || false);
    assert_eq!(visible.directory_paths[&visible.rows[0].key], B);
    assert_eq!(visible.directory_paths[&visible.rows[1].key], A);
    let new = sequence();
    fs::write(
        f.logs.join("额外 副本.jsonl"),
        lines(&[meta("t"), ctx("turn", B, 9)]),
    )
    .unwrap();
    f.sync();
    assert!(sequence() > new);
    let revoked = f.load(directories());
    assert_eq!(revoked.matched, visible.matched);
    assert_eq!(revoked.inferred.total, Some(8));
    assert_eq!(revoked.rows[1].key, Bucket::Unknown);
    assert_eq!(
        db.query_row(
            "SELECT count(directory_key) FROM event_attribution",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn agent_directory_still_matches_the_raw_report_after_snapshot_pricing() {
    let mut f = Fixture::new();
    let child = f.file("child");
    f.file("parent");
    f.state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES('child','parent')",
            [],
        )
        .unwrap();
    let mut records: Vec<Value> = agent()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    records[2]["payload"]["model"] = Value::Null;
    records.push(
        json!({"type":"event_msg","timestamp":"2026-12-02T03:01:00Z","ordinal":4,
        "payload":{"type":"token_count","thread_id":"child","response_id":"r",
            "info":{"model":"gpt-5.4","last_token_usage":{"input_tokens":11,"output_tokens":1}}}}),
    );
    fs::write(&child, lines(&records)).unwrap();
    f.sync();
    let model: Option<String> = Connection::open(f.db())
        .unwrap()
        .query_row("SELECT model FROM usage_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(model.as_deref(), Some("gpt-5.4"));
    let result = f.load(directories());
    assert_eq!(
        result.inference_totals[Inference::Agent as usize].total,
        Some(12)
    );
}

#[test]
fn startup_requires_child_launch_parent_edge_and_registry_agreement_and_revokes_on_change() {
    let mut f = Fixture::new();
    let child = f.file("child");
    f.file("parent");
    fs::write(&child, agent()).unwrap();
    f.sync();
    assert_eq!(f.load(directories()).inferred.records, 0);
    f.state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES('child','parent')",
            [],
        )
        .unwrap();
    f.sync();
    let result = f.load(directories());
    assert_eq!(
        result.inference_totals[Inference::Agent as usize].total,
        Some(12)
    );
    assert!(result.rows[0].key.matches_directory(A));
    f.state
        .execute("UPDATE threads SET cwd=?1 WHERE id='parent'", [B])
        .unwrap();
    f.sync();
    let changed = f.load(directories());
    assert_eq!(changed.matched, result.matched);
    assert_eq!(changed.inferred.records, 0);
    f.state
        .execute("UPDATE threads SET cwd=?1 WHERE id='parent'", [A])
        .unwrap();
    f.sync();
    assert_eq!(f.load(directories()).inferred.records, 1);
    let mut writer = fs::OpenOptions::new().append(true).open(&child).unwrap();
    writer
        .write_all(lines(&[meta("child"), ctx("moved", B, 6)]).as_bytes())
        .unwrap();
    f.sync();
    assert_eq!(f.load(directories()).inferred.records, 0);
    assert_eq!(f.load(directories()).matched, result.matched);
}

#[test]
fn disabled_and_mixed_inferences_reconcile_across_drilldown_and_archive_rebuild() {
    let mut f = Fixture::new();
    let raw = f.file("t");
    let compressed = raw.with_extension("jsonl.zst");
    fs::write(&compressed, archive(complete("t").as_bytes())).unwrap();
    fs::write(f.file("child"), agent()).unwrap();
    f.file("parent");
    f.state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES('child','parent')",
            [],
        )
        .unwrap();
    let mut direct = snapshot(9);
    direct["payload"]["turn_id"] = json!("turn");
    fs::write(
        f.file("single"),
        complete("single") + &lines(&[ctx("turn", A, 8), direct]),
    )
    .unwrap();
    f.sync();
    let before = f.load(directories());
    assert_eq!(before.group_count, 1);
    assert_eq!(before.matched.total, Some(30));
    assert_eq!(before.direct.total, Some(10));
    assert_eq!(
        before.inference_totals.each_ref().map(|t| t.total),
        [Some(4), Some(4), Some(12), None, None, None, None]
    );
    assert_eq!(before.rows[0].inference_counts, [1, 1, 1, 0, 0, 0, 0]);
    let without_agents = f.load(Selection {
        exclude_agents: true,
        ..directories()
    });
    assert_eq!(without_agents.identified.total, Some(18));
    let strict = f.load(Selection {
        confirmed_only: true,
        ..directories()
    });
    assert_eq!(strict.identified.total, Some(10));
    assert_eq!(strict.matched, before.matched);
    assert_eq!(without_agents.matched, before.matched);
    let filter = Selection {
        directory: Some(before.rows[0].key.clone()),
        ..Default::default()
    };
    let sessions = f.load(filter.clone());
    assert_eq!(sessions.matched, before.identified);
    assert_eq!(sessions.inferred, before.inferred);
    for (id, method) in [
        ("t", Inference::Turn),
        ("child", Inference::Agent),
        ("single", Inference::Session),
    ] {
        let session = Bucket::Known(format!(
            "{}:codex",
            fingerprint(Source::Codex, "session", id)
        ));
        let detail = f.load(Selection {
            session: Some(session),
            ..filter.clone()
        });
        assert_eq!(
            detail.inferred_events.values().copied().collect::<Vec<_>>(),
            vec![method]
        );
    }
    let db = Connection::open(f.db()).unwrap();
    db.execute_batch("DELETE FROM codex_inference_files; DELETE FROM codex_inference_events;
        DELETE FROM codex_turn_context;
        CREATE TRIGGER no_usage BEFORE UPDATE ON usage_events BEGIN SELECT RAISE(ABORT,'rewritten'); END;
        CREATE TRIGGER no_cursor BEFORE UPDATE ON sync_cursors BEGIN SELECT RAISE(ABORT,'replayed'); END;").unwrap();
    f.sync();
    let version = || {
        db.query_row("SELECT generation FROM report_version", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let saved = version();
    f.sync();
    assert_eq!(version(), saved);
    db.execute_batch("DROP TRIGGER no_usage; DROP TRIGGER no_cursor;")
        .unwrap();
    let rebuilt = f.load(directories());
    assert_eq!(rebuilt.inference_totals, before.inference_totals);
    assert_eq!(rebuilt.matched, before.matched);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM codex_inference_events WHERE cursor_key=''",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn no_turn_inference_for_wrong_owner_replay_malformed_input_or_ambiguous_boundaries() {
    let mut f = Fixture::new();
    fs::write(f.file("wrong"), complete("other")).unwrap();
    for (id, boundary) in [
        ("broken", "{bad}\n".to_string()),
        ("mismatch", lines(&[ctx("other", A, 4)])),
        ("new", lines(&[edge("task_started", "replacement", 4)])),
        ("order", lines(&[ctx("turn", A, 2)])),
        ("conflict", lines(&[ctx("turn", B, 4)])),
        ("cross", lines(&[meta("another")])),
    ] {
        fs::write(
            f.file(id),
            lines(&[
                meta(id),
                edge("task_started", "turn", 1),
                ctx("turn", A, 2),
                snapshot(3),
            ]) + &boundary
                + &lines(&[edge("task_complete", "turn", 5)]),
        )
        .unwrap();
    }
    fs::write(f.file("late"), complete("late")).unwrap();
    f.state
        .execute(
            "UPDATE threads SET created_at=2100000000 WHERE id='late'",
            [],
        )
        .unwrap();
    f.sync();
    let result = f.load(directories());
    assert_eq!(result.matched.records, 8);
    assert_eq!(result.inferred.records, 0);
    assert_eq!(result.rows[0].key, Bucket::Unknown);
}
