use super::*;

#[test]
fn long_trends_match_overview_totals_and_each_buckets_detail_range() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(&directory.path().join("litetoken.sqlite3")).unwrap();
    let lower = date(2020, 1, 15);
    let upper = date(2025, 1, 20);
    let fixture = [
        (lower.pred_opt().unwrap(), 500, None),
        (lower, 7, Some(125)),
        (lower.succ_opt().unwrap(), 13, None),
        (date(2020, 2, 29), 11, Some(75)),
        (date(2021, 1, 1), 5, Some(50)),
        (date(2024, 12, 31), 17, None),
        (upper, 19, Some(25)),
        (upper.succ_opt().unwrap(), 200, None),
    ];
    let events = fixture
        .into_iter()
        .enumerate()
        .map(|(index, (day, count, cost))| UsageEvent {
            recorded_cost: cost,
            ..event(
                Source::OpenCode,
                &index.to_string(),
                time(day, 0, 0, 0),
                None,
                count,
            )
        })
        .collect::<Vec<_>>();
    store
        .apply_batch("fixture", &Cursor::default(), &events)
        .unwrap();

    for ((start, end), expected_tokens, first_month_tokens) in [
        ((Some(lower), Some(upper)), 72, 31),
        ((None, None), 772, 531),
    ] {
        for group in [GroupBy::Day, GroupBy::Week, GroupBy::Month] {
            let query = Query {
                start,
                end,
                group,
                source: Some(Source::OpenCode.id().into()),
                ..Query::default()
            };
            let report = store.report_in_timezone(&query, &Utc).unwrap();
            assert_eq!(
                (report.totals.total, report.totals.estimated_usd),
                (Some(expected_tokens), Some(275))
            );
            let buckets = period_buckets(&report.series, group, (start, end), 58);
            assert_eq!(buckets.len(), 58);
            let mut total = Totals::default();
            let mut previous = None;
            for bucket in buckets.iter().flatten() {
                assert!(previous.is_none_or(|date| date < bucket.start));
                previous = Some(bucket.end);
                let drill = Query {
                    start: Some(bucket.start),
                    end: Some(bucket.end),
                    ..query.clone()
                };
                let detail = store.report_in_timezone(&drill, &Utc).unwrap();
                assert_eq!(bucket.totals, detail.totals, "{group:?}, {drill:?}");
                merge_totals(&mut total, &bucket.totals);
            }
            assert_eq!(total, report.totals, "{group:?}");
            if let (Some(start), Some(end)) = (start, end) {
                assert_eq!(buckets[0].as_ref().unwrap().start, start);
                assert_eq!(buckets[57].as_ref().unwrap().end, end);
            }
            if group == GroupBy::Month {
                let first = buckets[0].as_ref().unwrap();
                assert_eq!(first.end, date(2020, 2, 29));
                assert_eq!(first.totals.total, Some(first_month_tokens));
            }
        }
    }
}

#[test]
fn source_coverage_checks_for_actual_records_between_its_first_and_last_dates() {
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let first = date(2026, 1, 31);
    let last = date(2026, 2, 2);
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    store
        .apply_batch(
            "coverage",
            &Cursor::default(),
            &[
                event(
                    Source::Claude,
                    "first",
                    time(first.pred_opt().unwrap(), 20, 0, 0),
                    None,
                    1,
                ),
                event(Source::Claude, "last", time(last, 5, 0, 0), None, 1),
            ],
        )
        .unwrap();
    let for_day = |day| {
        coverage_in_timezone(
            &store.connection,
            &Query {
                start: Some(day),
                end: Some(day),
                ..Query::default()
            },
            &zone,
            || false,
        )
        .unwrap()
        .unwrap()
    };
    let empty_day = for_day(first.succ_opt().unwrap());
    assert_eq!(empty_day[0].dates, Some((first, last)));
    assert!(!empty_day[0].in_range);
    assert_eq!(empty_day[1], SourceCoverage::default());
    assert!(for_day(first)[0].in_range);
    assert!(for_day(last)[0].in_range);
}

#[test]
fn unknown_counts_and_models_remain_queryable_with_observed_zeroes() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut unknown = event(Source::Claude, "a", 1, Some(""), 0);
    unknown.tokens.output = None;
    unknown.tokens.total = None;
    unknown.tokens.cache_read = Some(0);
    let events = [
        unknown,
        event(Source::Claude, "b", 2, Some("other-claude"), 50),
        event(Source::Claude, "c", 3, None, 20),
        event(Source::Codex, "d", 4, Some("only-codex"), 100),
    ];
    store
        .apply_batch("file", &Cursor::default(), &events)
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE usage_events SET model = '' WHERE event_key = 'a'",
            [],
        )
        .unwrap();

    let query = Query {
        source: Some(Source::Claude.id().into()),
        model: Some(String::new()),
        ..Query::default()
    };
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(
        report.totals,
        Totals {
            input: Some(20),
            fresh_input: Some(0),
            output: Some(0),
            total: Some(20),
            cache_read: Some(0),
            cache_write: None,
            records: 2,
            unestimated_records: 2,
            estimated_usd: Some(0),
            incomplete: true,
            ..Totals::default()
        }
    );
    assert_eq!(report.model_names, ["", "other-claude"]);
    assert_eq!(report.models[0].name, "");
    assert_eq!(report.models[0].totals, report.totals);
    assert_eq!(report.sources[0].name, Source::Claude.id());

    let report = store
        .report_in_timezone(
            &Query {
                start: Some(date(1970, 1, 2)),
                ..query
            },
            &Utc,
        )
        .unwrap();
    assert_eq!(report.totals, Totals::default());
    assert!(report.daily.is_empty());
    assert_eq!(report.model_names, ["", "other-claude"]);
}

#[test]
fn estimates_cached_logs_by_date_source_and_model_with_zero_fallback() {
    use crate::pricing::usd;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("litetoken.sqlite3");
    let monday = date(2026, 1, 5);
    let tuesday = monday.succ_opt().unwrap();
    let mut codex = event(
        Source::Codex,
        "codex",
        time(monday, 12, 0, 0),
        Some("gpt-6.2-sol"),
        600_000,
    );
    codex.tokens.output = Some(50_000);
    codex.tokens.total = Some(650_000);
    codex.tokens.cache_read = Some(500_000);
    let mut claude = event(
        Source::Claude,
        "claude",
        time(tuesday, 12, 0, 0),
        Some("claude-sonnet-4-6"),
        1_000_000,
    );
    claude.tokens.output = Some(100_000);
    claude.tokens.total = Some(1_100_000);
    claude.tokens.cache_read = Some(200_000);
    claude.tokens.cache_write = Some(200_000);
    let unknown = event(
        Source::Claude,
        "unknown",
        time(tuesday, 13, 0, 0),
        Some("custom-model"),
        500,
    );
    let cursor = Cursor {
        offset: 128,
        ..Cursor::default()
    };
    Store::open(&path)
        .unwrap()
        .apply_batch("persisted", &cursor, &[codex, claude, unknown])
        .unwrap();

    let store = Store::open(&path).unwrap();
    let query = Query {
        group: GroupBy::Week,
        ..Query::default()
    };
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(store.cursor("persisted").unwrap(), Some(cursor));
    assert_eq!(report.totals.records, 3);
    assert_eq!(report.totals.records, 3);
    assert_eq!(usd(report.totals.estimated_usd), "$4.86");
    assert_eq!(usd(report.daily[0].totals.estimated_usd), "$0.75");
    assert_eq!(usd(report.daily[1].totals.estimated_usd), "$4.11");
    assert_eq!(
        report.series[0].totals.estimated_usd,
        report.totals.estimated_usd
    );
    let fallback = report
        .models
        .iter()
        .find(|model| model.name == "custom-model")
        .unwrap();
    assert_eq!(fallback.totals.estimated_usd, Some(0));
    assert_eq!(fallback.totals.records, 1);

    let codex = store
        .report_in_timezone(
            &Query {
                source: Some(Source::Codex.id().into()),
                ..query
            },
            &Utc,
        )
        .unwrap();
    assert_eq!(usd(codex.totals.estimated_usd), "$0.75");
}

#[test]
fn fallback_and_subtotals_follow_the_filter_and_codex_review_pricing() {
    use crate::pricing::UNITS_PER_USD;

    let first = date(2026, 12, 1);
    let next = date(2026, 12, 2);
    let model = Some(CODEX_AUTO_REVIEW_MODEL);
    let mut logged = event(Source::Codex, "logged", time(first, 3, 0, 0), model, 30);
    logged.recorded_cost = Some(2 * UNITS_PER_USD);
    let mut kimi = event(
        Source::OpenCode,
        "kimi",
        time(first, 3, 0, 0),
        Some("kimi-k3"),
        1_000_000,
    );
    kimi.tokens.cache_read = Some(0);
    let mut first_review = event(
        Source::Codex,
        "first",
        time(first, 2, 0, 0),
        model,
        1_000_000,
    );
    first_review.tokens.cache_read = Some(0);
    let mut next_review = event(Source::Codex, "next", time(next, 2, 0, 0), model, 1_000_000);
    next_review.tokens.cache_read = Some(200_000);
    next_review.tokens.output = Some(100_000);
    next_review.tokens.total = Some(1_100_000);
    let entries = [
        first_review,
        next_review,
        event(
            Source::OpenCode,
            "other-tool",
            time(first, 2, 0, 0),
            model,
            8,
        ),
        logged,
        kimi,
    ];

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("litetoken.sqlite3");
    let mut store = Store::open(&path).unwrap();
    store
        .apply_batch("fee-fixture", &Cursor::default(), &entries)
        .unwrap();
    let reader = ReportReader::open(&path).unwrap();
    let report = |query: &Query, enabled| {
        report_in_timezone(&reader.connection, query, &Utc, enabled).unwrap()
    };
    let all = Query::default();
    let original = report(&all, false);
    assert_eq!(original.totals.records, 5);
    assert_eq!(original.fees.review_usd, Some(0));
    assert_eq!(original.fees.review_records, 2);

    let updated = report(&all, true);
    assert_eq!(updated.totals.records, 5);
    assert_eq!(updated.fees.review_records, 2);
    assert_eq!(updated.fees.review_usd, Some(484_000_000_000));
    assert_eq!(updated.fees.recorded_usd, Some(2 * UNITS_PER_USD));
    assert_eq!(updated.fees.reference_usd, Some(3 * UNITS_PER_USD));
    assert_eq!(
        updated.totals.estimated_usd,
        Some(5 * UNITS_PER_USD + 484_000_000_000)
    );
    assert_eq!(original.totals.total, updated.totals.total);

    let query = Query {
        start: Some(next),
        end: Some(next),
        source: Some(Source::Codex.id().into()),
        model: Some(CODEX_AUTO_REVIEW_MODEL.into()),
        ..Query::default()
    };
    let page = details::page(
        &reader.connection,
        &query,
        &Utc,
        UsageOptions::default(),
        &UsagePosition::First,
        true,
    )
    .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].cursor.event_key, "next");
    assert_eq!(page.rows[0].totals.fresh_input, Some(800_000));
    assert_eq!(page.rows[0].totals, report(&query, true).totals);
    let page = details::page(
        &reader.connection,
        &all,
        &Utc,
        UsageOptions::default(),
        &UsagePosition::First,
        true,
    )
    .unwrap();
    let logged = page
        .rows
        .iter()
        .find(|row| row.cursor.event_key == "logged")
        .unwrap();
    assert_eq!(logged.totals.estimated_usd, Some(2 * UNITS_PER_USD));
    assert_eq!(logged.totals.recorded_cost_records, 1);
    let fallback = page
        .rows
        .iter()
        .find(|row| row.cursor.event_key == "other-tool")
        .unwrap();
    assert_eq!(fallback.totals.estimated_usd, Some(0));

    let filtered = report(
        &Query {
            start: Some(first),
            end: Some(first),
            source: Some(Source::Codex.id().into()),
            ..all.clone()
        },
        true,
    );
    assert_eq!(filtered.totals.records, 2);
    assert_eq!(filtered.fees.review_records, 1);
    assert_eq!(filtered.fees.review_usd, Some(200_000_000_000));
    assert_eq!(filtered.fees.recorded_usd, Some(2 * UNITS_PER_USD));
    assert_eq!(report(&all, false), original);
}

#[test]
fn total_can_be_derived_from_response_fragments_without_replacing_a_reported_total() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut first = event(Source::Claude, "fragments", 1, None, 12);
    first.tokens.output = None;
    first.tokens.total = None;
    store
        .apply_batch("file", &Cursor::default(), &[first])
        .unwrap();
    let initial = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(initial.totals.total, None);
    assert!(initial.totals.incomplete);

    let mut second = event(Source::Claude, "fragments", 2, None, 0);
    second.tokens.input = None;
    second.tokens.output = Some(7);
    second.tokens.total = None;
    store
        .apply_batch("file", &Cursor::default(), std::slice::from_ref(&second))
        .unwrap();
    let combined = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(combined.totals.total, Some(19));
    assert!(!combined.totals.incomplete);

    second.tokens.total = Some(20);
    store
        .apply_batch("file", &Cursor::default(), &[second])
        .unwrap();
    let reported = store.report_in_timezone(&Query::default(), &Utc).unwrap();
    assert_eq!(reported.totals.total, Some(20));
    assert!(!reported.totals.incomplete);
}

#[test]
fn local_midnight_monday_and_month_boundaries_share_the_same_daily_totals() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let sunday = date(2025, 8, 31);
    let monday = date(2025, 9, 1);
    let tuesday = date(2025, 9, 2);
    let timezone = FixedOffset::east_opt(8 * 3600).unwrap();
    let events = [
        event(Source::Codex, "a", time(sunday, 15, 59, 59), None, 2),
        event(Source::Codex, "b", time(sunday, 16, 0, 0), None, 3),
        event(Source::Codex, "c", time(monday, 15, 59, 59), None, 5),
        event(Source::Codex, "d", time(monday, 16, 0, 0), None, 7),
    ];
    store
        .apply_batch("file", &Cursor::default(), &events)
        .unwrap();

    let mut query = Query {
        start: Some(sunday),
        end: Some(tuesday),
        group: GroupBy::Week,
        ..Query::default()
    };
    let weekly = store.report_in_timezone(&query, &timezone).unwrap();
    let values = |periods: &[Period]| {
        periods
            .iter()
            .map(|p| (p.date, p.totals.total))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values(&weekly.daily),
        [(sunday, Some(2)), (monday, Some(8)), (tuesday, Some(7))]
    );
    assert_eq!(
        values(&weekly.series),
        [(date(2025, 8, 25), Some(2)), (monday, Some(15))]
    );

    query.group = GroupBy::Month;
    let monthly = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(monthly.daily, weekly.daily);
    assert_eq!(
        values(&monthly.series),
        [(date(2025, 8, 1), Some(2)), (monday, Some(15))]
    );

    query.group = GroupBy::Day;
    query.start = Some(monday);
    query.end = Some(monday);
    let daily = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(daily.daily, daily.series);
    assert_eq!(values(&daily.series), [(monday, Some(8))]);

    query.end = None;
    let since_monday = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(
        values(&since_monday.series),
        [(monday, Some(8)), (tuesday, Some(7))]
    );
    query.start = None;
    query.end = Some(monday);
    let through_monday = store.report_in_timezone(&query, &timezone).unwrap();
    assert_eq!(
        values(&through_monday.series),
        [(sunday, Some(2)), (monday, Some(8))]
    );
}

#[test]
fn token_counts_support_the_unsigned_range_and_flag_overflow() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let cursor = Cursor::default();
    let mut huge = event(Source::Claude, "a", 1, None, i64::MAX as u64);
    store
        .apply_batch("file", &cursor, std::slice::from_ref(&huge))
        .unwrap();
    let huge_count = u64::MAX - 3;
    huge.tokens.input = Some(huge_count);
    huge.tokens.total = Some(huge_count);
    assert_eq!(store.apply_batch("file", &cursor, &[huge]).unwrap(), 1);

    let query = Query::default();
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(report.totals.total, Some(huge_count));
    assert!(!report.totals.incomplete);

    let extra = event(Source::Claude, "b", 2, None, 3);
    store.apply_batch("file", &cursor, &[extra]).unwrap();
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(report.totals.total, Some(u64::MAX));
    assert!(!report.totals.incomplete);

    let overflow = event(Source::Claude, "c", 3, None, 1);
    store.apply_batch("file", &cursor, &[overflow]).unwrap();
    let report = store.report_in_timezone(&query, &Utc).unwrap();
    assert_eq!(report.totals.total, Some(u64::MAX));
    assert!(report.totals.incomplete);
}
