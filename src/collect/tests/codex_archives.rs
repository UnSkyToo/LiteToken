use super::*;

#[test]
fn codex_verification_discards_outdated_prefetch_and_rolls_back_renewals() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("核验.db");
    let mut store = Store::open(&db).unwrap();
    let paths = codex_paths(dir.path(), dir.path());
    let file = |name: &str, kind| RolloutPath::new(Source::Codex, dir.path().join(name), kind);
    let plain = file("活动 记录.jsonl", RolloutKind::Plain);
    let packed = file("归档 记录.jsonl.zst", RolloutKind::Compressed);
    fs::write(&plain.path, format!("{}\n", codex_input(1, 10))).unwrap();
    fs::write(
        &packed.path,
        archive(format!("{}\n", codex_input(2, 20)).as_bytes()),
    )
    .unwrap();
    synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    let mut checks = verification::Group::prepare(&store, &[&plain, &packed]).unwrap();
    // Change both inputs after speculative reads have finished.
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&plain.path)
            .unwrap(),
        "{}",
        codex_input(3, 30)
    )
    .unwrap();
    fs::write(
        &packed.path,
        archive(format!("{}\n{}\n", codex_input(2, 20), codex_input(4, 40)).as_bytes()),
    )
    .unwrap();
    let catalog =
        RolloutCatalog::from([(plain.key.as_str(), &plain), (packed.key.as_str(), &packed)]);
    let mut stats = SourceStats {
        verify_contents: true,
        ..Default::default()
    };
    for source in [&plain, &packed] {
        visit_file(
            Source::Codex,
            source,
            &catalog,
            &mut store,
            &mut stats,
            &mut checks,
            &mut |_| {},
        )
        .unwrap();
    }
    checks.flush(&mut store).unwrap();
    assert_eq!((stats.io_errors, stats.changes), (0, 2));
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (4, Some(100)));
    let one = store.cursor(&plain.key).unwrap().unwrap();
    let two = store.cursor(&packed.key).unwrap().unwrap();
    let inspect = rusqlite::Connection::open(&db).unwrap();
    inspect
        .execute_batch(
            "CREATE TRIGGER fail_second BEFORE UPDATE ON sync_cursors
        WHEN NEW.state='synthetic-failure' BEGIN SELECT RAISE(ABORT,'stop'); END;",
        )
        .unwrap();
    checks
        .renew(&mut store, &plain.key, one.clone(), "synthetic".into())
        .unwrap();
    checks
        .renew(
            &mut store,
            &packed.key,
            two.clone(),
            "synthetic-failure".into(),
        )
        .unwrap();
    assert!(checks.flush(&mut store).is_err());
    assert_eq!(store.cursor(&plain.key).unwrap().unwrap(), one);
    assert_eq!(store.cursor(&packed.key).unwrap().unwrap(), two);
    inspect.execute_batch("DROP TRIGGER fail_second").unwrap();
    let verified = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
    assert_eq!(verified[1].changes, 0);
    assert_eq!(store.report(&Query::default()).unwrap().totals, totals);
    let mut clean = Store::open(Path::new(":memory:")).unwrap();
    synchronize_with_verification(&mut clean, &paths, true, |_, _| {}).unwrap();
    assert_eq!(clean.report(&Query::default()).unwrap().totals, totals);
}

#[test]
fn codex_archive_keeps_plain_event_keys_across_moves_and_materialization() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("Codex 合成日志");
    let sessions = home.join("sessions").join("2026").join("12").join("02");
    let archives = home.join("archived_sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&archives).unwrap();
    let paths = codex_paths(temp.path(), &home);
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let plain = sessions.join("rollout-中文.jsonl");
    let compressed = archives.join("rollout-中文.jsonl.zst");
    let complete = format!("{}\n{{bad}}\n", codex(1, 10));
    fs::write(&plain, &complete).unwrap();
    fs::write(&compressed, archive(complete.as_bytes())).unwrap();
    fs::write(archives.join("history.jsonl.zst"), archive(b"{bad}\n")).unwrap();

    let first = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(first[1].changes, 1);
    assert_eq!(first[1].files, 2);
    assert_eq!(first[1].compressed_files, 1);
    fs::remove_file(&plain).unwrap();
    let moved_dir = archives.join("移动 后");
    fs::create_dir(&moved_dir).unwrap();
    let moved_archive = moved_dir.join("rollout-中文.jsonl.zst");
    fs::rename(&compressed, &moved_archive).unwrap();

    let moved = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(moved[1].changes, 0);
    assert_eq!(moved[1].compressed_files, 1);
    assert_eq!(moved[1].skipped, 1);
    let unchanged = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(unchanged[1].changes, 0);
    assert_eq!(unchanged[1].skipped, 0);
    assert!(unchanged[1].reused_skips);
    assert_eq!(unchanged[1].io_errors, 0);

    let updated = format!("{complete}{}\n", codex(2, 20));
    fs::remove_file(&moved_archive).unwrap();
    fs::write(&plain, updated).unwrap();
    let materialized = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(materialized[1].changes, 1);
    let total = store.report(&Query::default()).unwrap().totals;
    assert_eq!(total.records, 2);
    assert_eq!(total.total, Some(44));
}

#[test]
fn codex_reads_archives_written_by_the_full_zstd_encoder() {
    // Four synthetic frames made by unmodified Zstd 1.6 at levels 1, 3, 15
    // and 19. Generating these with the cache encoder would only exercise fast.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout 多帧.jsonl.zst");
    fs::write(
        &path,
        include_bytes!("../../../tests/fixtures/codex-multiframe.jsonl.zst"),
    )
    .unwrap();
    let paths = codex_paths(temp.path(), &path);
    let mut store = Store::open(&temp.path().join("usage.db")).unwrap();
    for expected in [1024, 0] {
        let stats = synchronize_with_verification(&mut store, &paths, true, |_, _| {}).unwrap();
        let codex = &stats[1];
        assert_eq!(
            (codex.changes, codex.skipped, codex.io_errors),
            (expected, 0, 0)
        );
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!((totals.records, totals.total), (1024, Some(1024 * 220)));
    }
}

#[test]
fn codex_archive_retries_truncated_frames_without_committing_their_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout 合成.jsonl.zst");
    let paths = codex_paths(temp.path(), &path);
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let complete = format!("{}\n", codex(1, 10)).repeat(BATCH_EVENTS + 1);
    // The final checksum is missing, after enough newline-terminated events
    // to otherwise commit a batch. A separate valid frame precedes this one.
    let mut contents = archive(complete.as_bytes());
    contents.extend(archive(b"{bad}\n"));
    fs::write(&path, &contents[..contents.len() - 1]).unwrap();
    for _ in 0..2 {
        let invalid = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(invalid[1].compressed_files, 1);
        assert_eq!(invalid[1].io_errors, 1);
        assert_eq!(invalid[1].changes, 0);
        assert!(
            store
                .cursor(&file_key(Source::Codex, &path))
                .unwrap()
                .is_none()
        );
        assert_eq!(store.report(&Query::default()).unwrap().totals.records, 0);
    }

    fs::write(&path, contents).unwrap();
    let recovered = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(recovered[1].changes, BATCH_EVENTS + 1);
    assert_eq!(recovered[1].skipped, 1);
    assert_eq!(recovered[1].io_errors, 0);
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(17 * (BATCH_EVENTS as u64 + 1))
    );
    let rescanned = synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(rescanned[1].changes, 0);
    assert_eq!(rescanned[1].skipped, 0);
}

#[test]
fn codex_archive_and_appended_plain_copy_count_the_prefix_once_in_every_order() {
    for first_source in ["archive", "plain", "both"] {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("litetoken.sqlite3");
        let compressed = temp.path().join("archived/usage.jsonl.zst");
        let plain = temp.path().join("sessions/usage.jsonl");
        fs::create_dir(compressed.parent().unwrap()).unwrap();
        fs::create_dir(plain.parent().unwrap()).unwrap();
        let first = format!("{}\n", codex_input(1, 10));
        fs::write(&compressed, archive(first.as_bytes())).unwrap();
        fs::write(&plain, format!("{first}{}\n", codex_input(2, 20))).unwrap();
        let mut store = Store::open(&database).unwrap();
        let mut paths = absent_sources(temp.path());
        if let Some(first) = match first_source {
            "archive" => Some(&compressed),
            "plain" => Some(&plain),
            _ => None,
        } {
            paths.codex = first.display().to_string();
            synchronize(&mut store, &paths, |_, _| {}).unwrap();
        }
        paths.codex = temp.path().display().to_string();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        drop(store);
        let mut store = Store::open(&database).unwrap();
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (2, Some(30)),
            "{first_source}"
        );
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn codex_repairs_an_already_counted_archive_when_its_plain_prefix_is_proven() {
    use rusqlite::Connection;

    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("litetoken.sqlite3");
    let compressed = temp.path().join("usage.jsonl.zst");
    let plain = temp.path().join("usage.jsonl");
    let first = format!("{}\n", codex_input(1, 10));
    fs::write(&compressed, archive(first.as_bytes())).unwrap();
    fs::write(&plain, format!("{first}{}\n", codex_input(2, 20))).unwrap();
    let mut paths = codex_paths(temp.path(), &plain);
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();

    let fixture = Connection::open(&database).unwrap();
    let name = format!(
        "{:016x}",
        hash_bytes(rollout_name(&plain, RolloutKind::Plain).as_encoded_bytes())
    );
    fixture
        .execute(
            "UPDATE rollout_files SET name_key = 'hidden-from-the-old-importer'",
            [],
        )
        .unwrap();
    paths.codex = compressed.display().to_string();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    fixture
        .execute("UPDATE rollout_files SET name_key = ?1", [&name])
        .unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(40)));
    drop(fixture);
    drop(store);

    paths.codex = temp.path().display().to_string();
    let mut store = Store::open(&database).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    assert_eq!(
        synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
        0
    );
}

#[test]
fn codex_physical_move_and_replaced_filename_keep_their_own_usage() {
    let temp = tempfile::tempdir().unwrap();
    let original = temp.path().join("usage.jsonl");
    let moved = temp.path().join("移动 后/renamed.jsonl");
    let archived = temp.path().join("usage.jsonl.zst");
    let first = format!("{}\n", codex_input(1, 10));
    fs::write(&original, &first).unwrap();
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let paths = codex_paths(temp.path(), temp.path());
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    fs::write(&archived, archive(first.as_bytes())).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    fs::create_dir(moved.parent().unwrap()).unwrap();
    fs::rename(&original, &moved).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    assert_eq!(
        store.report(&Query::default()).unwrap().totals.total,
        Some(10)
    );
    fs::write(&original, format!("{}\n", codex_input(2, 20))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(30)));
    fs::write(&original, format!("{}\n", codex_input(3, 30))).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(60)));
}

#[test]
fn codex_rename_and_replace_together_keep_the_same_total_in_both_orders() {
    for moved_first in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("litetoken.sqlite3");
        let active = temp.path().join("usage.jsonl");
        let moved = temp.path().join("轮换 后.jsonl");
        fs::write(&active, format!("{}\n", codex_input(1, 10))).unwrap();
        let mut store = Store::open(&database).unwrap();
        let paths = codex_paths(temp.path(), temp.path());
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        fs::rename(&active, &moved).unwrap();
        fs::write(&active, format!("{}\n", codex_input(2, 20))).unwrap();
        let order = if moved_first {
            [&moved, &active]
        } else {
            [&active, &moved]
        };
        for path in order {
            let file = RolloutPath::new(Source::Codex, path.clone(), RolloutKind::Plain);
            visit_file(
                Source::Codex,
                &file,
                &RolloutCatalog::new(),
                &mut store,
                &mut SourceStats::default(),
                &mut verification::Group::default(),
                &mut |_| {},
            )
            .unwrap();
        }
        drop(store);
        let mut store = Store::open(&database).unwrap();
        let totals = store.report(&Query::default()).unwrap().totals;
        assert_eq!(
            (totals.records, totals.total),
            (2, Some(30)),
            "{moved_first:?}"
        );
        assert_eq!(
            synchronize(&mut store, &paths, |_, _| {}).unwrap()[1].changes,
            0
        );
    }
}

#[test]
fn codex_only_reuses_one_plain_identity_per_verified_archive() {
    let temp = tempfile::tempdir().unwrap();
    let archive_path = temp.path().join("usage.jsonl.zst");
    let contents = format!("{}\n", codex(1, 10));
    fs::write(&archive_path, archive(contents.as_bytes())).unwrap();
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    let paths = codex_paths(temp.path(), temp.path());
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    for dir in ["first", "second"] {
        let dir = temp.path().join(dir);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("usage.jsonl"), &contents).unwrap();
    }
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (2, Some(34)));
}

#[test]
fn codex_verifies_sibling_copies_without_hiding_other_same_named_archives() {
    let temp = tempfile::tempdir().unwrap();
    for dir in ["first", "second", "third"] {
        fs::create_dir(temp.path().join(dir)).unwrap();
    }
    let shared = format!("{}\n", codex(1, 10));
    let other = format!("{}\n", codex(2, 20));
    for dir in ["first", "second"] {
        fs::write(temp.path().join(dir).join("usage.jsonl"), &shared).unwrap();
    }
    fs::write(
        temp.path().join("first/usage.jsonl.zst"),
        archive(shared.as_bytes()),
    )
    .unwrap();
    fs::write(
        temp.path().join("third/usage.jsonl.zst"),
        archive(other.as_bytes()),
    )
    .unwrap();
    let paths = codex_paths(temp.path(), temp.path());
    let mut store = Store::open(&temp.path().join("litetoken.sqlite3")).unwrap();
    synchronize(&mut store, &paths, |_, _| {}).unwrap();
    let totals = store.report(&Query::default()).unwrap().totals;
    assert_eq!((totals.records, totals.total), (3, Some(61)));
}
