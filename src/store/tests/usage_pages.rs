use super::*;

#[test]
fn sorted_page_yields_after_scanning_and_can_be_retried() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("litetoken.sqlite3");
    let mut store = Store::open(&database).unwrap();
    let records: Vec<_> = (1..=260)
        .map(|value| {
            let mut row = event(
                Source::Codex,
                &value.to_string(),
                1_767_225_600,
                Some("gpt-5.4"),
                value,
            );
            row.tokens.cache_read = Some(0);
            row
        })
        .collect();
    store
        .apply_batch("fixture", &Cursor::default(), &records)
        .unwrap();
    let reader = ReportReader::open(&database).unwrap();
    let options = UsageOptions {
        sort: UsageSort::Cost,
        ..UsageOptions::default()
    };
    let mut calls = 0;
    let yielded = reader
        .usage_page_interruptible(
            &Query::default(),
            options,
            &UsagePosition::First,
            false,
            || {
                calls += 1;
                calls > 1
            },
        )
        .unwrap();
    assert!(yielded.is_none());
    assert_eq!(calls, 2);
    let page = reader
        .usage_page(&Query::default(), options, &UsagePosition::First, false)
        .unwrap();
    assert_eq!(page.rows.len(), details::PAGE_SIZE);
    assert_eq!(page.rows[0].totals.total, Some(260));
    assert!(page.has_next);
}

#[test]
fn usage_pages_keep_their_order_across_timestamp_ties_and_reject_stale_cursors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("用量 明细.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let timestamp = time(date(2026, 12, 4), 3, 0, 0);
    let mut events = Vec::new();
    for index in 0..details::PAGE_SIZE + 2 {
        let key = format!("entry-{index:02}");
        events.push(event(
            Source::Codex,
            &key,
            timestamp,
            Some("gpt-6.2-sol"),
            10,
        ));
        events.push(event(
            Source::Claude,
            &key,
            timestamp,
            Some("claude-sonnet-4-6"),
            20,
        ));
    }
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let query = Query::default();
    let page = |position: &UsagePosition| {
        details::page(
            &reader.connection,
            &query,
            &Utc,
            UsageOptions::default(),
            position,
            false,
        )
        .unwrap()
    };
    let first = page(&UsagePosition::First);
    assert!(!first.has_previous && first.has_next);
    assert_eq!(first.rows[0].cursor.source, Source::Codex.id());
    let boundary = UsagePosition::Next(first.rows.last().unwrap().cursor.clone());
    let second = page(&boundary);
    assert!(second.has_previous && second.has_next);
    let third = page(&UsagePosition::Next(
        second.rows.last().unwrap().cursor.clone(),
    ));
    assert!(third.has_previous && !third.has_next);
    let all_keys: BTreeSet<_> = [&first, &second, &third]
        .into_iter()
        .flat_map(|page| &page.rows)
        .map(|row| (&row.cursor.source, &row.cursor.event_key))
        .collect();
    assert_eq!(all_keys.len(), events.len());
    let previous = page(&UsagePosition::Previous(third.rows[0].cursor.clone()));
    assert!(
        previous
            .rows
            .iter()
            .map(|row| &row.cursor)
            .eq(second.rows.iter().map(|row| &row.cursor))
    );

    store
        .apply_batch(
            "append",
            &Cursor::default(),
            &[event(
                Source::Codex,
                "new",
                timestamp + 1,
                Some("gpt-6.2-sol"),
                1,
            )],
        )
        .unwrap();
    let next_after_append = page(&boundary);
    assert!(next_after_append.stale && next_after_append.rows.is_empty());
    let refreshed = page(&UsagePosition::First);
    assert_eq!(refreshed.rows[0].cursor.event_key, "new");
    assert_ne!(
        refreshed.rows[0].cursor.version,
        first.rows[0].cursor.version
    );
    let from_codex = details::page(
        &reader.connection,
        &Query {
            source: Some("codex".into()),
            model: Some("gpt-6.2-sol".into()),
            ..query.clone()
        },
        &Utc,
        UsageOptions::default(),
        &UsagePosition::First,
        false,
    )
    .unwrap();
    assert_eq!(from_codex.rows[0].cursor.event_key, "new");
    assert!(
        from_codex
            .rows
            .iter()
            .all(|row| row.cursor.source == "codex" && row.model == "gpt-6.2-sol")
    );
}

#[test]
fn usage_ranking_pages_keep_exact_values_ties_and_fallback_zeroes() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let timestamp = time(date(2026, 12, 1), 16, 0, 0);
    let mut events = Vec::new();
    let mut expected = Vec::new();
    for index in 0..38 {
        let source = if index % 2 == 0 {
            Source::OpenCode
        } else {
            Source::Codex
        };
        let key = format!("event-{index:02}");
        let (model, log_cost, cost) = match index % 5 {
            0 => ("unknown", None, None),
            1 => ("unknown", Some(0), Some(0)),
            2 => (
                "gpt-6.2-sol",
                None,
                Some(2_000_000 * (index % 3 + 1) as u128),
            ),
            3 => ("unknown", Some(1 << 75), Some(1 << 75)),
            _ => ("gpt-6.2-sol", None, None),
        };
        let count = (index % 3 + 1) as u64;
        let mut row = event(source, &key, timestamp, Some(model), count);
        row.tokens.cache_read = (index % 5 != 4).then_some(0);
        row.recorded_cost = log_cost;
        row.revision = Some(timestamp);
        events.push(row);
        expected.push((source.id(), key, cost, u128::from(count)));
    }
    events.push(event(
        Source::OpenCode,
        "outside-day",
        timestamp - 1,
        None,
        u64::MAX,
    ));
    let mut missing = event(Source::OpenCode, "missing-total", timestamp, None, 1);
    missing.tokens = Tokens::default();
    events.push(missing);
    expected.push((
        Source::OpenCode.id(),
        "missing-total".to_owned(),
        Some(0),
        0,
    ));
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();

    let date = date(2026, 12, 2);
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let query = Query {
        start: Some(date),
        end: Some(date),
        ..Query::default()
    };
    for sort in [UsageSort::Cost, UsageSort::Tokens] {
        {
            let options = UsageOptions {
                local_hour: None,
                sort,
            };
            let read = |position: &UsagePosition| {
                details::page(&store.connection, &query, &zone, options, position, false).unwrap()
            };
            let mut want: Vec<_> = expected
                .iter()
                .map(|(source, key, cost, count)| {
                    let value = if sort == UsageSort::Cost {
                        Some(cost.unwrap_or_default())
                    } else {
                        (*count != 0).then_some(*count)
                    };
                    (value, *source, key.as_str())
                })
                .collect();
            want.sort_unstable_by(|a, b| b.cmp(a));
            let mut page = read(&UsagePosition::First);
            assert!(!page.has_previous);
            let mut seen = 0;
            loop {
                let got: Vec<_> = page
                    .rows
                    .iter()
                    .map(|row| {
                        (
                            row.cursor.value,
                            row.cursor.source.as_str(),
                            row.cursor.event_key.as_str(),
                        )
                    })
                    .collect();
                assert_eq!(got, want[seen..seen + got.len()]);
                seen += got.len();
                if !page.has_next {
                    break;
                }
                let next = read(&UsagePosition::Next(
                    page.rows.last().unwrap().cursor.clone(),
                ));
                assert!(next.has_previous);
                let previous = read(&UsagePosition::Previous(next.rows[0].cursor.clone()));
                assert!(
                    previous
                        .rows
                        .iter()
                        .map(|row| &row.cursor)
                        .eq(page.rows.iter().map(|row| &row.cursor))
                );
                page = next;
            }
            assert_eq!(seen, want.len());
        }
    }

    let only_open_code = details::page(
        &store.connection,
        &Query {
            source: Some(Source::OpenCode.id().into()),
            model: Some("unknown".into()),
            ..query
        },
        &zone,
        UsageOptions {
            local_hour: None,
            sort: UsageSort::Time,
        },
        &UsagePosition::First,
        false,
    )
    .unwrap();
    assert!(!only_open_code.has_next);
    assert_eq!(
        only_open_code
            .rows
            .iter()
            .filter(|r| r.price.amount == 0)
            .count(),
        8
    );
    assert_eq!(only_open_code.rows.len(), 11);
    assert!(only_open_code.rows.iter().all(|row| {
        row.cursor.source == Source::OpenCode.id()
            && row.model == "unknown"
            && row.totals.estimated_usd == Some(row.price.amount)
    }));
}
