use super::*;

#[test]
fn antigravity_switches_are_scoped_to_their_session_across_appends() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("多会话 增量.jsonl");
    let database = work.path().join("usage.db");
    let switch = |session, model| {
        json!({"type":"USER_INPUT","step_index":1,
            "session_id":session,"content":format!(
            "</USER_REQUEST><USER_SETTINGS_CHANGE>System changed setting \u{60}Model Selection\u{60} from None to {model}.</USER_SETTINGS_CHANGE>"
        )})
    };
    let step = |session| {
        json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":2,
        "session_id":session,"created_at":"2026-07-04T11:00:00Z","input_tokens":10,"output_tokens":2})
    };
    let prefix = format!("{}\n{}\n", switch("a", "gpt-5.4"), step("a"));
    write_at(&path, &prefix, 1);
    collect(
        Source::Antigravity,
        &path,
        &mut Store::open(&database).unwrap(),
    );
    let input = format!(
        "{prefix}{}\n{}\n{}\n",
        step("b"),
        step("c"),
        switch("b", "gemini-2.5-flash-lite")
    );
    write_at(&path, &input, 2);
    for db in [database, work.path().join("fresh.db")] {
        let mut store = Store::open(&db).unwrap();
        collect(Source::Antigravity, &path, &mut store);
        let summary = report(&store, Source::Antigravity);
        assert_eq!(summary.models.len(), 3);
        assert_eq!(summary.totals.total, Some(36));
        assert_eq!(summary.totals.estimated_usd, Some(56_800_000));
        assert_eq!(summary.totals.records, 3);
        assert_eq!(
            summary
                .models
                .iter()
                .find(|m| m.name.is_empty())
                .unwrap()
                .totals
                .estimated_usd,
            Some(0)
        );
        assert_eq!(collect(Source::Antigravity, &path, &mut store).changes, 0);
    }
}

#[test]
fn antigravity_keeps_finished_steps_and_uses_explicit_model_switches() {
    let work = tempfile::tempdir().unwrap();
    let folder = work
        .path()
        .join("Antigravity 合成/session-id/.system_generated/logs");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("transcript_full.jsonl");
    let stale = json!({"type":"PLANNER_RESPONSE","status":"DONE","step_index":5,
        "created_at":"2026-07-04T11:00:00Z","input_tokens":100,"output_tokens":18,"cache_read_tokens":20});
    let switch = json!({"type":"USER_INPUT","step_index":1,
        "content":"<USER_REQUEST>synthetic</USER_REQUEST><USER_SETTINGS_CHANGE>System changed setting \u{60}Model Selection\u{60} from None to Gemini 3.8 Flash (High).</USER_SETTINGS_CHANGE>"});
    let mut final_row = stale.clone();
    final_row["input_tokens"] = 80.into();
    final_row["cache_write_tokens"] = 12.into();
    let mut pending = final_row.clone();
    pending["status"] = "RUNNING".into();
    pending["step_index"] = 6.into();
    std::fs::write(
        &path,
        format!("{stale}\n{switch}\n{final_row}\n{pending}\n"),
    )
    .unwrap();
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let result = collect(Source::Antigravity, &path, &mut store);
    assert_eq!((result.files, result.io_errors, result.skipped), (1, 0, 0));
    let usage = report(&store, Source::Antigravity);
    assert_eq!(
        (
            usage.totals.records,
            usage.totals.fresh_input,
            usage.totals.total
        ),
        (1, Some(80), Some(130))
    );
    assert_eq!(usage.models[0].name, "gemini-3.8-flash-high");
    assert_eq!(collect(Source::Antigravity, &path, &mut store).changes, 0);
}

#[test]
fn antigravity_appends_one_row_and_reevaluates_a_late_model_switch() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("transcript_full.jsonl");
    let database = work.path().join("litetoken.sqlite3");
    let row = |step| {
        json!({
            "type":"PLANNER_RESPONSE","status":"DONE","step_index":step,"session_id":"sample",
            "created_at":"2026-07-04T11:00:00Z","input_tokens":10,"output_tokens":2
        })
    };
    let switch = |step, model| {
        json!({
            "type":"USER_INPUT","step_index":step,"content":format!(
                "<USER_REQUEST>synthetic</USER_REQUEST><USER_SETTINGS_CHANGE>System changed setting \u{60}Model Selection\u{60} from None to {model}.</USER_SETTINGS_CHANGE>"
            )
        })
    };
    let mut data = format!("{}\ninvalid\n", switch(1, "Gemini 3.8 Flash (High)"));
    for step in 2..=1025 {
        data.push_str(&format!("{}\n", row(step)));
    }
    std::fs::write(&path, data).unwrap();
    {
        let mut store = Store::open(&database).unwrap();
        let stats = collect(Source::Antigravity, &path, &mut store);
        assert_eq!((stats.changes, stats.skipped), (1024, 1));
    }
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(append, "{}", row(1026)).unwrap();
    append.flush().unwrap();
    let mut store = Store::open(&database).unwrap();
    let stats = collect(Source::Antigravity, &path, &mut store);
    assert_eq!((stats.changes, stats.skipped), (1, 0));
    let usage = report(&store, Source::Antigravity);
    assert_eq!(usage.models[0].name, "gemini-3.8-flash-high");
    writeln!(append, "{}", switch(1024, "Gemini 3.8 Pro (High)")).unwrap();
    drop(append);
    collect(Source::Antigravity, &path, &mut store);
    let usage = report(&store, Source::Antigravity);
    assert_eq!(
        (usage.totals.records, usage.totals.total),
        (1025, Some(12_300))
    );
    assert_eq!(
        usage
            .models
            .iter()
            .find(|model| model.name == "gemini-3.8-pro-high")
            .unwrap()
            .totals
            .records,
        3
    );
}

#[test]
fn antigravity_anonymous_steps_follow_the_file_across_moves() {
    use std::fs;

    let work = tempfile::tempdir().unwrap();
    let database = work.path().join("litetoken.sqlite3");
    let root = work.path().join("合成 报表");
    let mut store = Store::open(&database).unwrap();
    let mut files = Vec::new();
    for i in 1..=2 {
        let folder = root.join(format!("session-{i}"));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("transcript_full.jsonl");
        let step = json!({
            "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":5,
            "created_at": format!("2026-07-0{i}T11:00:00Z"),
            "input_tokens": i * 10 - 2, "output_tokens": 2, "model":format!("test-{i}")
        });
        fs::write(&path, format!("{step}\n")).unwrap();
        files.push(path);
    }
    collect(Source::Antigravity, &root, &mut store);
    assert_eq!(collect(Source::Antigravity, &root, &mut store).changes, 0);
    let totals = report(&store, Source::Antigravity).totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));

    if file_id(&File::open(&files[0]).unwrap()).is_some() {
        fs::rename(&files[0], root.join("transcript_full.jsonl")).unwrap();
        collect(Source::Antigravity, &root, &mut store);
        assert_eq!(report(&store, Source::Antigravity).totals.total, Some(30));
        fs::copy(&files[1], &files[0]).unwrap();
        collect(Source::Antigravity, &root, &mut store);
        let totals = report(&store, Source::Antigravity).totals;
        assert_eq!((totals.records, totals.total), (3, Some(50)));
    }
}

#[test]
fn antigravity_preserves_a_matching_explicit_session_from_another_revision() {
    let work = tempfile::tempdir().unwrap();
    let mut store = Store::open(&work.path().join("litetoken.sqlite3")).unwrap();
    let source = Source::Antigravity;
    let path = work.path().join("transcript_full.jsonl");
    let explicit = work.path().join("explicit.jsonl");
    let mut step = json!({
        "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":5,
        "created_at":"2026-07-04T11:00:00Z", "input_tokens":8, "output_tokens":2
    });
    std::fs::write(&path, format!("{step}\n")).unwrap();
    let file = File::open(&path).unwrap();
    step["session_id"] = json!("transcript_full");
    std::fs::write(&explicit, format!("{step}\n")).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&explicit)
        .unwrap()
        .set_modified(
            file.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(5),
        )
        .unwrap();
    collect(source, &explicit, &mut store);
    collect(source, &path, &mut store);
    let totals = report(&store, source).totals;
    assert_eq!((totals.records, totals.total), (2, Some(20)));
}

#[test]
fn antigravity_step_scope_survives_moves_into_and_out_of_the_standard_layout() {
    for into_standard in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("litetoken.sqlite3");
        let folder = root.path().join("合成 会话/.system_generated/logs");
        std::fs::create_dir_all(&folder).unwrap();
        let standard = folder.join("transcript_full.jsonl");
        let flat = root.path().join("transcript_full.jsonl");
        let (first, second) = if into_standard {
            (flat, standard)
        } else {
            (standard, flat)
        };
        write_at(&first, &anonymous_step(1), 1);
        if file_id(&File::open(&first).unwrap()).is_none() {
            return;
        }
        {
            let mut store = Store::open(&database).unwrap();
            collect(Source::Antigravity, &first, &mut store);
        }
        std::fs::rename(&first, &second).unwrap();
        write_at(
            &second,
            &format!("{}{}", anonymous_step(1), anonymous_step(2)),
            2,
        );
        let mut store = Store::open(&database).unwrap();
        collect(Source::Antigravity, &second, &mut store);
        let totals = report(&store, Source::Antigravity).totals;
        assert_eq!((totals.records, totals.total), (2, Some(30)));
        // A prefix rewrite must not cause a session vocabulary change either.
        write_at(
            &second,
            &format!("\n{}{}", anonymous_step(1), anonymous_step(2)),
            3,
        );
        collect(Source::Antigravity, &second, &mut store);
        assert_eq!(report(&store, Source::Antigravity).totals.total, Some(30));
    }
}

#[test]
fn antigravity_keeps_folder_case_and_explicit_session_spelling() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("sample/.SYSTEM_GENERATED/logs");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("transcript_full.jsonl");
    assert_eq!(antigravity::folder_session(&file), None);
    assert_eq!(
        antigravity::folder_session(Path::new(
            "sample/.system_generated/logs/transcript_full.jsonl"
        )),
        Some("sample")
    );
    let explicit = anonymous_step(1).replacen('{', "{\"session_id\":\" \",", 1);
    write_at(&file, &explicit, 1);
    let db = root.path().join("litetoken.sqlite3");
    let mut store = Store::open(&db).unwrap();
    collect(Source::Antigravity, &file, &mut store);
    let conn = Connection::open(&db).unwrap();
    let key: String = conn
        .query_row("SELECT event_key FROM usage_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(key, "step:1: :1");
}

#[test]
fn antigravity_equal_revision_preserves_explicit_misses() {
    check_cache_order(Source::Antigravity);
}
