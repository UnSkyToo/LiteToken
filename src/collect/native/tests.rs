mod antigravity_import;
mod cross_source;
mod gemini_import;
mod gemini_policy;
pub(super) mod incremental;
mod opencode_import;
mod opencode_replicas;
mod revisions;

use super::*;
use crate::domain::Query;
use rusqlite::{Connection, params};
use serde_json::json;
use std::io::Write;

fn collect(source: Source, path: &Path, store: &mut Store) -> SourceStats {
    let mut stats = SourceStats::default();
    sync(
        source,
        path.to_str().unwrap(),
        store,
        &mut stats,
        &mut |_| {},
    )
    .unwrap();
    stats
}

fn report(store: &Store, source: Source) -> crate::domain::Report {
    store
        .report(&Query {
            source: Some(source.id().into()),
            ..Query::default()
        })
        .unwrap()
}

fn gemini_message(id: &str, input: u64) -> serde_json::Value {
    json!({
        "id":id, "type":"gemini", "timestamp":"2026-07-04T11:00:00Z",
        "model":"gemini-2.5-flash", "tokens":{"input":input,"output":10}
    })
}

fn write_at(path: &Path, text: &str, seconds: u64) {
    std::fs::write(path, text).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(
            std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_781_000_000 + seconds),
        )
        .unwrap();
}

fn anonymous_step(n: u64) -> String {
    format!(
        "{}\n",
        json!({
            "type":"PLANNER_RESPONSE","status":"DONE","step_index":n,
            "created_at":format!("2026-07-0{n}T11:00:00Z"),"input_tokens":10*n-2,"output_tokens":2,"model":"synthetic"
        })
    )
}

fn check_cache_order(source: Source) {
    let d = tempfile::tempdir().unwrap();
    let mut samples = vec![];
    let filename = if source == Source::OpenCode {
        "message.json"
    } else {
        "transcript_full.jsonl"
    };
    let make = |folder: &str, id: u64, read: Option<u64>, input: u64| {
        let dir = d.path().join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(filename);
        let mut msg = if source == Source::OpenCode {
            json!({"id":format!("message-{id}"),"sessionID":"s","role":"assistant","modelID":"gpt-5.4","time":{"created":1000,"completed":2000},"tokens":{"input":input,"output":1}})
        } else {
            json!({"type":"PLANNER_RESPONSE","status":"DONE","session_id":"s","step_index":id,"created_at":"2026-07-01T11:00:00Z","input_tokens":input,"output_tokens":1,"model":"gpt-5.4"})
        };
        if let Some(read) = read {
            if source == Source::OpenCode {
                msg["tokens"]["cache"] = json!({"read":read});
            } else {
                msg["cache_read_tokens"] = json!(read);
            }
        }
        write_at(&path, &format!("{msg}\n"), 1);
        path
    };
    let hit = make("hit", 1, Some(50), 50);
    let missing = make("omitted", 2, None, 900);
    let explicit = make("zero", 2, Some(0), 900);
    for paths in [[&hit, &missing, &explicit], [&hit, &explicit, &missing]] {
        let mut store = Store::open(":memory:".as_ref()).unwrap();
        for p in paths {
            let st = collect(source, p, &mut store);
            assert_eq!((st.skipped, st.io_errors), (0, 0));
        }
        let total = report(&store, source).totals;
        store.refresh_rollups().unwrap();
        assert_eq!(total, report(&store, source).totals);
        samples.push(total.cache_sample);
        assert_eq!(total.records, 2);
        assert_eq!(total.total, Some(1002));
        assert_eq!(total.estimated_usd, Some(2_417_500_000));
        assert_eq!(
            total.cache_sample,
            crate::domain::CacheSample {
                input: 1000,
                read: 50,
                records: 2
            }
        );
        let another = make("weaker", 2, None, 900);
        assert_eq!(collect(source, &another, &mut store).changes, 0);
        assert_eq!(store.refresh_rollups().unwrap(), 0);
    }
    assert_eq!(samples[0], samples[1]);
}
