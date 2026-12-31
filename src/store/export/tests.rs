use std::fs;

use super::*;
use crate::{
    domain::{Cursor, Source, Tokens, UsageEvent},
    pricing::CODEX_AUTO_REVIEW_MODEL,
    store::Store,
};
use chrono::Utc;
use tempfile::tempdir;

fn event(index: i64) -> UsageEvent {
    UsageEvent {
        source: Source::Codex,
        key: format!("private-{index}"),
        timestamp: index,
        model: Some("样本".into()),
        tokens: Tokens {
            input: Some(10),
            output: Some(2),
            cache_read: Some(3),
            cache_write: Some(2),
            cache_write_extended: Some(1),
            ..Tokens::default()
        },
        recorded_cost: Some(UNITS_PER_USD + 1),
        revision: None,
    }
}

fn write(store: &mut Store, events: &[UsageEvent]) {
    store
        .apply_batch("private-path", &Cursor::default(), events)
        .unwrap();
}

#[test]
fn export_translates_labels_without_changing_columns_or_model_names() {
    use crate::i18n::Language;
    let work = tempdir().unwrap();
    let db = work.path().join("统计 库.db");
    let mut store = Store::open(&db).unwrap();
    write(&mut store, &[event(1)]);
    let version = read::snapshot_version(&store.connection, false).unwrap();
    let export = |language: Language, filename: &str| {
        language.activate();
        let path = work.path().join(filename);
        assert_eq!(
            csv(&db, &path, &Query::default(), version, ExportKind::Details).unwrap(),
            1
        );
        fs::read_to_string(path).unwrap()
    };
    let english = export(Language::English, "English.csv");
    let chinese = export(Language::SimplifiedChinese, "简体中文.csv");
    assert!(english.starts_with("\u{feff}Range start,Range end,Type,"));
    for (csv, tail) in [
        (
            &english,
            "Incomplete usage,Sample input,Sample cache read,Sample records",
        ),
        (
            &chinese,
            "用量不完整,缓存样本输入,缓存样本读取,缓存样本记录数",
        ),
    ] {
        assert!(csv.lines().next().unwrap().ends_with(tail));
        assert!(csv.lines().all(|line| line.split(',').count() == 25));
    }
    let row = |s: &str| {
        s.lines()
            .nth(1)
            .unwrap()
            .split(',')
            .skip(3)
            .collect::<Vec<_>>()
            .join(",")
    };
    assert_eq!(row(&english), row(&chinese));
    assert!(english.contains("样本"));
    assert!(english.contains("\r\nAny,Any,Details,"));
}

#[test]
fn details_span_pages_and_preserve_text_and_precision_without_identifiers() {
    let work = tempdir().unwrap();
    let db = work.path().join("统计 库.db");
    let dest = work.path().join("使用 明细.CSV");
    let mut store = Store::open(&db).unwrap();
    let mut events: Vec<_> = (1..=28).map(event).collect();
    events[0].source = Source::Claude;
    events[1].model = Some(" \t=中文,\"引号\"\r\n下一行".into());
    events[2].recorded_cost = None;
    events[2].model = None;
    events[4].recorded_cost = None;
    events[4].model = Some("unlisted".into());
    events[3].tokens = Tokens::default();
    events[3].recorded_cost = Some(u128::MAX);
    events[27].tokens.input = Some(99);
    write(&mut store, &events);
    let expected = read::snapshot_version(&store.connection, false).unwrap();
    let query = Query {
        source: Some("codex".into()),
        ..Query::default()
    };
    assert_eq!(
        csv(&db, &dest, &query, expected, ExportKind::Details).unwrap(),
        27
    );
    let result = fs::read_to_string(&dest).unwrap();
    assert!(result.starts_with("\u{feff}范围开始,范围结束"));
    assert!(
        result
            .lines()
            .nth(1)
            .unwrap()
            .contains(",1,99,94,2,101,3,2,1,1.000000000001,1.000000000001,")
    );
    assert!(!result.contains("private"));
    assert!(result.contains("\"' \t=中文,\"\"引号\"\"\r\n下一行\""));
    assert!(result.contains("340282366920938463463374607.431768211455"));
    let zero: Vec<_> = result
        .lines()
        .find(|line| line.split(',').nth(7) == Some("\"\""))
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(zero[16], "0.000000000000");
    assert_eq!(zero[18], "0.000000000000");
    assert_eq!(&zero[21..], &["0", "10", "3", "1"]);
    assert!(csv(&db, &dest, &query, expected, ExportKind::Daily).is_err());
    assert_eq!(fs::read_to_string(dest).unwrap(), result);
    let cols: Vec<_> = result
        .lines()
        .find(|r| r.contains("unlisted"))
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(
        cols.len(),
        result.lines().next().unwrap().split(',').count()
    );
    assert_eq!(cols[7], "\"unlisted\"");
    assert_eq!(
        &cols[16..21],
        &["0.000000000000", "", "0.000000000000", "", ""]
    );
    assert_eq!(&cols[21..], &["0", "10", "3", "1"]);
}

#[test]
fn escape_formula_prefixes_even_after_whitespace_or_byte_order_mark() {
    for value in [
        "=x",
        "+x",
        "-x",
        "@x",
        "  \t＝1",
        "\rname",
        "\nt",
        "\t",
        "\u{feff}@x",
        "　＋1",
    ] {
        assert_eq!(text(value), format!("\"'{value}\""));
    }
    assert_eq!(text(" 中文, \"字\" "), "\" 中文, \"\"字\"\" \"");
}

#[test]
fn export_includes_the_whole_day_even_when_detail_pages_filter_an_hour() {
    use crate::domain::{UsageOptions, UsagePosition, UsageSort};
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let zone = FixedOffset::west_opt(3 * 3600 + 1800).unwrap();
    let start = zone.with_ymd_and_hms(2024, 2, 29, 23, 0, 0).unwrap();
    let day = start.date_naive();
    let q = Query {
        start: Some(day),
        end: Some(day),
        ..Default::default()
    };
    let samples: Vec<_> = [
        -1, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 1800, 3599, 3600, 86400,
    ]
    .into_iter()
    .map(|offset| event(start.timestamp() + offset))
    .collect();
    write(&mut store, &samples);
    store.refresh_rollups().unwrap();
    for sort in [UsageSort::Time, UsageSort::Tokens, UsageSort::Cost] {
        let options = UsageOptions {
            local_hour: Some(23),
            sort,
        };
        let page = |position| {
            crate::store::details::page(&store.connection, &q, &zone, options, &position, false)
                .unwrap()
        };
        let first = page(UsagePosition::First);
        assert!(first.has_next);
        let second = page(UsagePosition::Next(
            first.rows.last().unwrap().cursor.clone(),
        ));
        assert!(!second.has_next && second.has_previous);
        let back = page(UsagePosition::Previous(second.rows[0].cursor.clone()));
        assert_eq!(back.rows[0].cursor, first.rows[0].cursor);
        let mut stamps: Vec<_> = first
            .rows
            .iter()
            .chain(&second.rows)
            .map(|r| r.cursor.timestamp)
            .collect();
        stamps.sort_unstable();
        assert_eq!(
            stamps,
            samples[1..16]
                .iter()
                .map(|e| e.timestamp)
                .collect::<Vec<_>>()
        );
    }
    let mut buf = Vec::new();
    assert_eq!(
        stream(
            &store.connection,
            &q,
            false,
            ExportKind::Details,
            &zone,
            &mut buf
        )
        .unwrap(),
        16
    );
    let csv = String::from_utf8(buf).unwrap();
    let times: Vec<_> = csv
        .lines()
        .skip(1)
        .map(|r| r.split(',').nth(4).unwrap())
        .collect();
    assert!(times[..15].iter().all(|t| t.starts_with("23:")));
    assert_eq!(times[15], "22:59:59");
}

#[test]
fn summary_uses_local_day_boundaries_and_expected_review_policy() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let zone = FixedOffset::east_opt(5 * 3600 + 45 * 60).unwrap();
    let start = zone.with_ymd_and_hms(2024, 3, 1, 0, 0, 0).unwrap();
    let t = start.timestamp();
    let mut batch = [event(t - 1), event(t), event(t + 86399), event(t + 86400)];
    for e in &mut batch {
        e.model = Some(CODEX_AUTO_REVIEW_MODEL.into());
    }
    batch[1].recorded_cost = None;
    write(&mut store, &batch);
    store.refresh_rollups().unwrap();
    let day = start.date_naive();
    let query = Query {
        start: Some(day),
        end: Some(day),
        ..Query::default()
    };
    for luna in [false, true] {
        let mut buf = Vec::new();
        assert_eq!(
            stream(
                &store.connection,
                &query,
                luna,
                ExportKind::Daily,
                &zone,
                &mut buf
            )
            .unwrap(),
            1
        );
        let result = String::from_utf8(buf).unwrap();
        let line = result.lines().nth(1).unwrap();
        assert!(line.starts_with("2024-03-01,2024-03-01,本地汇总,2024-03-01,,UTC+05:45,"));
        let cols: Vec<_> = line.split(',').collect();
        assert_eq!(cols.len(), 25);
        assert_eq!(&cols[8..16], &["2", "20", "10", "4", "24", "6", "4", "2"]);
        // 5 fresh, 2 output, 3 cached, 1 standard and 1 extended write.
        let fee = if luna { 4_210_000 } else { 0 };
        let amount = read::report_in_timezone(&store.connection, &query, &zone, luna)
            .unwrap()
            .totals
            .estimated_usd;
        assert_eq!(amount, Some(UNITS_PER_USD + 1 + fee));
        assert_eq!(cols[16], format!("1.{:012}", fee + 1));
        assert_eq!(cols[17], "1.000000000001");
        assert_eq!(cols[if luna { 20 } else { 19 }], format!("0.{fee:012}"));
    }
    let mut buf = Vec::new();
    assert_eq!(
        stream(
            &store.connection,
            &Query::default(),
            false,
            ExportKind::Daily,
            &zone,
            &mut buf
        )
        .unwrap(),
        3
    );
}

#[test]
fn mixed_prices_keep_zero_fallback_distinct_from_incomplete_tokens() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut events = [event(1), event(2), event(3)];
    for event in &mut events {
        event.model = Some("gpt-5.6".into());
        event.timestamp = 0;
    }
    events[0].recorded_cost = Some(0);
    events[1].recorded_cost = None;
    events[2].recorded_cost = None;
    events[2].tokens = Tokens::default();
    write(&mut store, &events);
    let query = Query {
        model: Some("gpt-5.6".into()),
        ..Query::default()
    };
    let mut buf = Vec::new();
    assert_eq!(
        stream(
            &store.connection,
            &query,
            false,
            ExportKind::Daily,
            &Utc,
            &mut buf
        )
        .unwrap(),
        1
    );
    let output = String::from_utf8(buf).unwrap();
    let cols: Vec<_> = output.lines().nth(1).unwrap().split(',').collect();
    // 5 * 5 + 2 * 30 + 3 * 0.5 + 6.25 + 12.5 = 105.25 microdollars.
    assert_eq!(
        &cols[16..19],
        &["0.000105250000", "0.000000000000", "0.000105250000"]
    );
    assert_eq!(&cols[21..], &["1", "20", "6", "2"]);
    let mut buf = Vec::new();
    assert_eq!(
        stream(
            &store.connection,
            &query,
            false,
            ExportKind::Details,
            &Utc,
            &mut buf
        )
        .unwrap(),
        3
    );
    let output = String::from_utf8(buf).unwrap();
    let amounts = output
        .lines()
        .skip(1)
        .map(|line| line.split(',').nth(16).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        amounts,
        ["0.000000000000", "0.000105250000", "0.000000000000"]
    );
}

#[test]
fn concurrent_commit_never_changes_pinned_data_or_publishes_a_partial_file() {
    let work = tempdir().unwrap();
    let db = work.path().join("live.db");
    let dest = work.path().join("report.csv");
    let mut store = Store::open(&db).unwrap();
    write(&mut store, &[event(0)]);
    let expected = read::snapshot_version(&store.connection, false).unwrap();
    let reader = ReportReader::open(&db).unwrap();
    let tx = reader.connection.unchecked_transaction().unwrap();
    check_version(&tx, expected).unwrap();
    write(&mut store, &[event(1)]);
    let mut file = NamedTempFile::new_in(work.path()).unwrap();
    let path = file.path().to_owned();
    let query = Query::default();
    assert_eq!(
        stream(&tx, &query, false, ExportKind::Details, &Utc, &mut file).unwrap(),
        1
    );
    tx.commit().unwrap();
    assert_eq!(
        publish(file, &db, &dest, expected, || Ok(())).unwrap_err(),
        t::export_stale()
    );
    assert!(!path.exists());
    assert_eq!(
        csv(&db, &dest, &query, expected, ExportKind::Daily).unwrap_err(),
        t::export_stale()
    );
    let current = read::snapshot_version(&store.connection, false).unwrap();
    let other = ReportVersion {
        database: !current.database,
        ..current
    };
    assert_eq!(
        csv(&db, &dest, &query, other, ExportKind::Daily).unwrap_err(),
        t::export_stale()
    );
    assert!(!dest.exists());
    for file in ["backup.db", "live.db", "live.db:extra.csv", "live.db-wal"] {
        assert!(
            csv(
                &db,
                &work.path().join(file),
                &query,
                current,
                ExportKind::Daily
            )
            .is_err()
        );
    }
    assert_eq!(
        csv(&db, &dest, &query, current, ExportKind::Details).unwrap(),
        2
    );
}

#[test]
fn publication_excludes_a_second_writer_but_preserves_readers_and_database_bytes() {
    let work = tempdir().unwrap();
    let db = work.path().join("live.db");
    let mut writer = Store::open(&db).unwrap();
    write(&mut writer, &[event(1)]);
    let other = &writer.connection;
    other.busy_timeout(Duration::ZERO).unwrap();
    let version = read::snapshot_version(other, false).unwrap();
    let bytes = || {
        (
            fs::read(&db).unwrap(),
            fs::read(work.path().join("live.db-wal")).unwrap(),
        )
    };
    let before = bytes();
    let pricing = std::sync::Mutex::new(());
    publish_current(
        &db,
        version,
        || Ok(pricing.try_lock().unwrap()),
        || {
            assert!(pricing.try_lock().is_err());
            assert_eq!(read::snapshot_version(other, false).unwrap(), version);
            let error = other.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
        },
    )
    .unwrap();
    assert_eq!(bytes(), before);
    assert!(pricing.try_lock().is_ok());
    write(&mut writer, &[event(2)]);
}

#[test]
fn busy_publication_releases_pricing_between_attempts_and_cleans_up_on_timeout() {
    let work = tempdir().unwrap();
    let db = work.path().join("live.db");
    let output = tempdir().unwrap();
    let dest = output.path().join("report.csv");
    let writer = Store::open(&db).unwrap();
    let version = read::snapshot_version(&writer.connection, false).unwrap();
    let query = Query::default();
    writer.connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        csv(&db, &dest, &query, version, ExportKind::Daily).unwrap_err(),
        t::database_error()
    );
    assert_eq!(fs::read_dir(output.path()).unwrap().count(), 0);

    let pricing = std::sync::Mutex::new(());
    writer.connection.execute_batch("ROLLBACK").unwrap();
    for changed in [false, true] {
        let dest = output.path().join(format!("changed-{changed}.csv"));
        writer.connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut attempts = 0;
        let result = csv_with_publish_guard(&db, &dest, &query, version, ExportKind::Daily, || {
            let guard = pricing.try_lock().unwrap();
            attempts += 1;
            if attempts == 2 {
                if changed {
                    writer.connection.execute_batch(
                        "INSERT INTO usage_events(source,event_key,timestamp) VALUES('codex','new',1)"
                    ).unwrap();
                }
                writer.connection.execute_batch("COMMIT").unwrap();
            }
            Ok(guard)
        });
        assert_eq!(attempts, 2, "changed={changed}");
        if changed {
            assert_eq!(result.unwrap_err(), t::export_stale());
        } else {
            assert_eq!(result.unwrap(), 0);
        }
        assert_eq!(dest.exists(), !changed);
    }
}

#[test]
fn publication_does_not_create_missing_databases_or_accept_replacements() {
    let work = tempdir().unwrap();
    let db = work.path().join("live.db");
    let writer = Store::open(&db).unwrap();
    let version = read::snapshot_version(&writer.connection, false).unwrap();
    drop(writer);
    fs::rename(&db, work.path().join("moved.db")).unwrap();
    let attempt = || publish_current(&db, version, || Ok(()), || panic!("invalid publication"));
    assert_eq!(attempt().unwrap_err(), t::database_error());
    assert!(!db.exists());
    let _replacement = Store::open(&db).unwrap();
    assert_eq!(attempt().unwrap_err(), t::export_stale());
}

#[cfg(windows)]
#[test]
fn read_only_publication_requires_protection_from_existing_write_handles() {
    let work = tempdir().unwrap();
    let db = work.path().join("只读 库.db");
    let mut writer = Store::open(&db).unwrap();
    write(&mut writer, &[event(1)]);
    let version = read::snapshot_version(&writer.connection, false).unwrap();
    drop(writer);
    let original = fs::read(&db).unwrap();
    let handle = fs::File::options().write(true).open(&db).unwrap();
    let saved = fs::metadata(&db).unwrap().permissions();
    let mut readonly = saved.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&db, readonly).unwrap();
    let dest = work.path().join("明细.csv");
    let export = || csv(&db, &dest, &Query::default(), version, ExportKind::Details);
    let blocked = export();
    drop(handle);
    let retry = export();
    fs::set_permissions(&db, saved).unwrap();
    assert_eq!(blocked.unwrap_err(), t::database_error());
    assert_eq!(retry.unwrap(), 1);
    assert_eq!(fs::read(&db).unwrap(), original);
    assert!(dest.is_file());
}

#[test]
fn export_counts_and_both_collision_checks_preserve_the_entire_path() {
    use crate::i18n::Language;
    let work = tempdir().unwrap();
    let db = work.path().join("live.db");
    let store = Store::open(&db).unwrap();
    let version = read::snapshot_version(&store.connection, false).unwrap();
    let dir = work
        .path()
        .join("合成 导出".repeat(26))
        .join("费用 详情".repeat(26));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("long name.csv");
    std::fs::write(&dest, b"keep").unwrap();
    for language in [Language::English, Language::SimplifiedChinese] {
        language.activate();
        for (n, english) in [("0", "0 rows"), ("1", "1 row"), ("11", "11 rows")] {
            let saved = t::exported(t::export_rows(n), dest.display());
            if language == Language::English {
                assert_eq!(saved, format!("Saved {english} to {}", dest.display()));
            } else {
                assert_eq!(saved, format!("已导出 {n} 行至 {}", dest.display()));
            }
        }
        let short = work
            .path()
            .join(format!("{}.csv", language == Language::English));
        for dest in [&dest, &short] {
            let message = t::exists(dest.display());
            assert!(message.contains(dest.to_str().unwrap()));
            let mut file = NamedTempFile::new_in(dest.parent().unwrap()).unwrap();
            stream(
                &store.connection,
                &Query::default(),
                false,
                ExportKind::Details,
                &Utc,
                &mut file,
            )
            .unwrap();
            if dest == &short {
                std::fs::write(dest, b"keep").unwrap();
            }
            assert_eq!(
                publish(file, &db, dest, version, || Ok(())).unwrap_err(),
                message
            );
            assert_eq!(
                csv(&db, dest, &Query::default(), version, ExportKind::Details).unwrap_err(),
                message
            );
            assert_eq!(std::fs::read(dest).unwrap(), b"keep");
        }
    }
    Language::SimplifiedChinese.activate();
}
