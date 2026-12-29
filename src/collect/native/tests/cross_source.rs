use super::*;

#[test]
fn missing_core_token_counts_stay_unknown_and_logged_amounts_are_kept() {
    let work = tempfile::tempdir().unwrap();
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let created = 1_781_000_000_000_i64;
    let fixtures = [
        (
            Source::OpenCode,
            "message.json",
            json!({
                "id":"sample", "sessionID":"sample", "role":"assistant", "modelID":"gpt-5.4",
                "time":{"created":created,"completed":created + 1},
                "tokens":{"output":10}, "cost":0.025
            }),
            Some(25_000_000_000),
        ),
        (
            Source::Gemini,
            "session-sample.jsonl",
            json!({
                "id":"sample", "type":"gemini", "timestamp":"2026-07-04T11:00:00Z",
                "model":"gemini-3.8-flash", "tokens":{"output":10}
            }),
            None,
        ),
        (
            Source::Antigravity,
            "transcript_full.jsonl",
            json!({
                "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":1, "session_id":"sample",
                "created_at":"2026-07-04T11:00:00Z", "model":"gpt-5.4", "output_tokens":10
            }),
            None,
        ),
    ];
    for (source, name, json, cost) in fixtures {
        let path = work.path().join(name);
        std::fs::write(&path, format!("{json}\n")).unwrap();
        assert_eq!(collect(source, &path, &mut store).changes, 1);
        let totals = report(&store, source).totals;
        assert_eq!(totals.records, 1);
        assert_eq!(
            (totals.input, totals.output, totals.total),
            (None, Some(10), None)
        );
        assert!(totals.incomplete);
        assert_eq!(totals.estimated_usd, Some(cost.unwrap_or_default()));
    }
}

#[test]
fn cache_sample_requires_an_explicit_read_in_each_native_format() {
    use crate::domain::CacheSample;
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("缓存 样例.db");
    let mut store = Store::open(&db).unwrap();
    let path = root.path().join("session-test.jsonl");
    let gemini = |id: &str, input| {
        json!({
            "id":id, "type":"gemini", "timestamp":"2026-07-04T11:00:00Z",
            "model":"gemini-3.8-flash", "tokens":{"input":input,"output":1}
        })
    };
    let mut hit = gemini("hit", 100);
    hit["tokens"]["cached"] = json!(50);
    let unknown = gemini("unknown", 900);
    write_at(&path, &format!("{hit}\n{unknown}\n"), 1);
    collect(Source::Gemini, &path, &mut store);
    let raw = store.report(&Query::default()).unwrap();
    let totals = &raw.totals;
    assert_eq!(
        totals.cache_sample,
        CacheSample {
            input: 100,
            read: 50,
            records: 1
        }
    );
    assert_eq!(
        (totals.total, totals.fresh_input, totals.estimated_usd),
        (Some(1002), Some(950), Some(723_750_000))
    );
    store.refresh_rollups().unwrap();
    assert_eq!(store.report(&Query::default()).unwrap(), raw);
    let mut miss = gemini("miss", 100);
    miss["tokens"]["cached"] = json!(0);
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(append, "{miss}").unwrap();
    assert_eq!(collect(Source::Gemini, &path, &mut store).changes, 1);
    assert_eq!(
        report(&store, Source::Gemini).totals.cache_sample,
        CacheSample {
            input: 200,
            read: 50,
            records: 2
        }
    );

    let mut steps = String::new();
    for i in 1..=2 {
        let mut step = json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":i,
            "created_at":"2026-07-04T11:00:00Z","input_tokens":100*i,"output_tokens":1});
        let mut message = json!({"role":"assistant","id":i.to_string(),"sessionID":"s",
            "time":{"created":1000,"completed":2000},"tokens":{"input":100*i,"output":1}});
        if i == 1 {
            step["cache_read_tokens"] = json!(0);
            message["tokens"]["cache"] = json!({"read":0});
        }
        steps.push_str(&format!("{step}\n"));
        let json = root.path().join(format!("{i}.json"));
        write_at(&json, &message.to_string(), 1);
        collect(Source::OpenCode, &json, &mut store);
    }
    let log = root.path().join("transcript_full.jsonl");
    write_at(&log, &steps, 1);
    collect(Source::Antigravity, &log, &mut store);
    for source in [Source::OpenCode, Source::Antigravity] {
        let t = report(&store, source).totals;
        assert_eq!(
            t.cache_sample,
            CacheSample {
                input: 100,
                read: 0,
                records: 1
            }
        );
        assert_eq!(
            (t.records, t.total, t.fresh_input),
            (2, Some(302), Some(300))
        );
    }
    let dirty = store.report(&Query::default()).unwrap();
    store.refresh_rollups().unwrap();
    assert_eq!(store.report(&Query::default()).unwrap(), dirty);
    let reader = crate::store::ReportReader::open(&db).unwrap();
    for source in [Source::Gemini, Source::OpenCode, Source::Antigravity] {
        let page = reader
            .usage_page(
                &Query {
                    source: Some(source.id().into()),
                    ..Query::default()
                },
                Default::default(),
                &Default::default(),
                false,
            )
            .unwrap();
        let mut reads: Vec<_> = page.rows.iter().map(|row| row.totals.cache_read).collect();
        reads.sort();
        assert_eq!(&reads[..2], &[None, Some(0)]);
    }
}

#[test]
fn native_cache_zero_reopen_preserves_prices_revisions_conflicts_and_cursors() {
    use crate::domain::{UsageOptions, UsagePosition};
    use crate::store::ReportReader;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("usage.db");
    let mut store = Store::open(&path).unwrap();
    let file = root.path().join("session-snapshot.jsonl");
    let mut row = gemini_message("shared", 100);
    row["tokens"]["cached"] = json!(0);
    write_at(&file, &format!("{row}\n"), 1);
    collect(Source::Gemini, &file, &mut store);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision)
         SELECT 'opencode',event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision FROM usage_events WHERE source='gemini';
         INSERT INTO usage_events(source,event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision)
         SELECT 'agy',event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
         cache_read_tokens,cache_write_tokens,source_revision FROM usage_events WHERE source='gemini';
         INSERT INTO usage_events(source,event_key,timestamp,recorded_cost_units) VALUES('opencode','cost',1,'7');"
    ).unwrap();
    let details = || {
        ReportReader::open(&path)
            .unwrap()
            .usage_page(
                &Query::default(),
                UsageOptions::default(),
                &UsagePosition::First,
                false,
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.tokens, r.price))
            .collect::<Vec<_>>()
    };
    let evidence = || {
        let cursor = db
            .query_row(
                "SELECT byte_offset,state,guard FROM sync_cursors",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        let revision = db
            .query_row(
                "SELECT projection,revision,model_revision FROM gemini_observations",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .unwrap();
        (cursor, revision)
    };
    let original = evidence();
    let prices = details();
    assert_eq!(prices.last().unwrap().0, Tokens::default());
    let expected = store.report(&Query::default()).unwrap().totals;
    assert_eq!(expected.cache_sample.records, 3);
    assert_eq!(expected.cache_read, Some(0));
    store.refresh_rollups().unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(evidence(), original);
    assert_eq!(details(), prices);
    assert_eq!(store.report(&Query::default()).unwrap().totals, expected);
    assert_eq!(store.refresh_rollups().unwrap(), 0);
    assert_eq!(store.report(&Query::default()).unwrap().totals, expected);
    assert_eq!(collect(Source::Gemini, &file, &mut store).changes, 0);
    // Repeating the same row must preserve the explicit zero and its revision.
    write_at(&file, &format!("{row}\n{row}\n"), 2);
    collect(Source::Gemini, &file, &mut store);
    assert_eq!(evidence().1, original.1);
    assert_eq!(
        report(&store, Source::Gemini).totals.cache_sample.records,
        1
    );
    let duplicate = root.path().join("session-copy.jsonl");
    write_at(
        &duplicate,
        &format!("{}\n", gemini_message("shared", 100)),
        1,
    );
    collect(Source::Gemini, &duplicate, &mut store);
    assert_eq!(store.gemini_conflicts().unwrap(), 0);
    assert_eq!(
        report(&store, Source::Gemini).totals.cache_sample.records,
        1
    );
    assert_eq!(details(), prices);
}

#[test]
fn native_attribution_uses_database_sessions_and_explicit_steps_only_after_moves() {
    use crate::domain::fingerprint;
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("same/.system_generated/logs");
    std::fs::create_dir_all(&folder).unwrap();
    let transcript = folder.join("transcript_full.jsonl");
    let explicit = anonymous_step(2).replacen('{', "{\"session_id\":\"same\",", 1);
    write_at(&transcript, &format!("{}{explicit}", anonymous_step(1)), 1);
    let db = root.path().join("上游 数据.db");
    let input = Connection::open(&db).unwrap();
    input.execute_batch(
        "CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
         CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);"
    ).unwrap();
    let body =
        json!({"role":"assistant","time":{"completed":2000},"tokens":{"input":20,"output":10}})
            .to_string();
    input
        .execute(
            "INSERT INTO message VALUES('v1','same',1000,2000,?1)",
            [&body],
        )
        .unwrap();
    input
        .execute(
            "INSERT INTO session_message VALUES('v2','same','assistant',1000,2000,?1)",
            [&body],
        )
        .unwrap();
    drop(input);
    let old_json = root.path().join("old.json");
    let old = json!({"role":"assistant","id":"old","time":{"created":1000,"completed":2000},
        "tokens":{"input":10,"output":0}});
    std::fs::write(&old_json, old.to_string()).unwrap();
    let database = root.path().join("litetoken.sqlite3");
    {
        let mut store = Store::open(&database).unwrap();
        collect(Source::Antigravity, &transcript, &mut store);
        collect(Source::OpenCode, &db, &mut store);
        collect(Source::OpenCode, &old_json, &mut store);
    }
    let moved = root.path().join("transcript_full.jsonl");
    std::fs::rename(&transcript, &moved).unwrap();
    let mut store = Store::open(&database).unwrap();
    collect(Source::Antigravity, &moved, &mut store);
    collect(Source::OpenCode, &db, &mut store);
    let reader =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    for (source, expected, known) in [(Source::Antigravity, 2, 1), (Source::OpenCode, 3, 2)] {
        let totals = reader.query_row(
            "SELECT count(*),count(session_key),count(directory_key),count(*) FILTER(WHERE session_key=?2)
             FROM usage_events LEFT JOIN event_attribution USING(source,event_key) WHERE source=?1",
            params![source.id(),fingerprint(source,"session","same")], |row|
                Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?))
        ).unwrap();
        assert_eq!(totals, (expected, known, 0, known));
    }
}

#[test]
fn csv_preserves_cache_absence_and_reconciles_effective_samples() {
    let d = tempfile::tempdir().unwrap();
    let usage = d.path().join("litetoken.sqlite3");
    let path = d.path().join("log.jsonl");
    let mut store = Store::open(&usage).unwrap();
    let row = |id: &str, counts: serde_json::Value| {
        json!({"type":"gemini","id":id,"model":"gemini-3.8-flash","timestamp":"2026-12-08T20:00:01Z","tokens":counts}).to_string()
    };
    let text = format!(
        "{}\n{}\n{}\n",
        row("a", json!({"input":100,"output":1,"cached":50})),
        row("b", json!({"input":900,"output":1})),
        row("c", json!({"input":10,"output":1,"cached":0}))
    );
    write_at(&path, &text, 1);
    let stats = collect(Source::Gemini, &path, &mut store);
    assert_eq!(stats.skipped, 0);
    store.refresh_rollups().unwrap();
    let q = Query::default();
    let reader = crate::store::ReportReader::open(&usage).unwrap();
    let (version, report) = reader
        .report_interruptible(&q, false, || false)
        .unwrap()
        .unwrap();
    assert_eq!(report.totals.cache_sample.input, 110);
    let csv = d.path().join("out.csv");
    crate::store::export::csv(
        &usage,
        &csv,
        &q,
        version,
        crate::domain::ExportKind::Details,
    )
    .unwrap();
    let body = std::fs::read_to_string(csv).unwrap();
    let mut cells = std::collections::BTreeMap::new();
    for line in body.lines().skip(1) {
        let fields = line.split(',').collect::<Vec<_>>();
        cells.insert(fields[9], fields[13]);
    }
    assert_eq!(cells["100"], "50");
    assert_eq!(cells["10"], "0");
    assert_eq!(
        cells["900"], "",
        "an unreported count must remain distinguishable from explicit zero"
    );
    let path = d.path().join("汇总 导出.csv");
    assert_eq!(
        crate::store::export::csv(&usage, &path, &q, version, crate::domain::ExportKind::Daily)
            .unwrap(),
        1
    );
    let summary = std::fs::read_to_string(path).unwrap();
    let columns = summary
        .lines()
        .nth(1)
        .unwrap()
        .split(',')
        .collect::<Vec<_>>();
    // The raw aggregate contains 1,010 input tokens but only 110 have a
    // measured read count. Both known hits and explicit misses contribute.
    assert_eq!(columns[9], "1010");
    assert_eq!(&columns[22..], &["110", "50", "2"]);
    assert_eq!(report.totals.cache_sample.read, 50);
    assert_eq!(report.totals.cache_sample.records, 2);
}
