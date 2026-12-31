use super::*;

fn view(main: &Main) -> UsageDetailsView {
    details_view(main, |_| None)
}

#[test]
fn summary_uses_all_matching_totals_and_keeps_unknown_distinct_from_zero() {
    use crate::domain::CacheSample;
    let mut d = Details::default();
    d.open_at(None);
    d.number = 2;
    d.summary_result = Some(Box::new(Totals {
        records: 18,
        estimated_usd: Some(456_600_000_000),
        total: Some(682_139),
        cache_sample: CacheSample {
            input: 400,
            read: 250,
            records: 16,
        },
        ..Default::default()
    }));
    assert!(!d.begin_summary(1));
    assert_eq!(d.number, 2);
    assert_eq!(d.summary().records, "18");
    assert_eq!(d.summary().tokens, "682,139");
    assert_eq!(d.summary().cost, "$0.4566");
    assert_eq!(d.summary().rate, "62.5%");
    d.summary_result = None;
    assert!(d.begin_summary(2));
    assert!(d.apply_summary(
        2,
        Some(&Totals {
            records: 3,
            total: Some(24_334),
            estimated_usd: Some(0),
            incomplete: true,
            ..Default::default()
        })
    ));
    assert_eq!(d.summary().records, "3");
    assert_eq!(d.summary().cost, "$0.00");
    assert_eq!(d.summary().rate, "—");
    assert!(d.summary().incomplete);
    d.summary_result = Some(Box::default());
    assert!(!d.begin_summary(3));
    assert_eq!(d.summary().records, "0");
    assert_eq!(d.summary().cost, "—");
    d.summary_result = Some(Box::new(Totals {
        records: 1,
        estimated_usd: Some(0),
        cache_sample: CacheSample {
            input: 50,
            read: 0,
            records: 1,
        },
        ..Default::default()
    }));
    assert!(!d.begin_summary(4));
    assert_eq!(d.summary().records, "1");
    assert_eq!(d.summary().cost, "$0.00");
    assert_eq!(d.summary().rate, "0.0%");
}

#[test]
fn delayed_summary_never_overwrites_a_closed_or_replaced_filter() {
    let mut d = Details::default();
    d.open_at(None);
    assert!(d.begin_summary(2));
    assert!(!d.begin_summary(3));
    d.close_summary();
    assert!(!d.apply_summary(2, Some(&Totals::default())));
    assert!(d.begin_summary(3));
    d.begin_first(4);
    assert!(d.summary().records.is_empty() && !d.apply_summary(3, None));
    d.apply(4, Some(UsagePage::default()));
    assert!(d.begin_summary(5));
    assert!(d.apply_summary(5, None) && d.summary().failed && !d.failed());
    assert!(d.begin_summary(6));
    assert!(!d.invalidate(5, true));
    assert!(d.invalidate(6, true));
    assert!(d.summary().records.is_empty() && d.waiting_for_sync);
    assert!(!d.apply_summary(6, Some(&Totals::default())));
}

#[test]
fn day_and_hour_summaries_use_the_report_buckets_before_formatting() {
    use crate::domain::{CacheSample, Period, Report};
    let a = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let b = a.succ_opt().unwrap();
    let c = b.succ_opt().unwrap();
    let day = |date, input, read| Period {
        date,
        totals: Totals {
            records: 1,
            total: Some(input),
            cache_sample: CacheSample {
                records: 1,
                input: input.into(),
                read,
            },
            ..Default::default()
        },
    };
    let mut r = Report {
        daily: vec![day(a, 100, 100), day(b, 300, 90), day(c, 500, 10)],
        hourly: vec![Totals::default(); 24],
        ..Default::default()
    };
    r.hourly[14] = day(a, 100, 100).totals;
    let period = r.detail_totals(Some((a, b)), None).unwrap();
    assert_eq!((period.total, period.records), (Some(400), 2));
    assert_eq!(summary_view(&period).rate, "47.5%");
    assert_eq!(
        r.detail_totals(Some((a, a)), Some(14)).unwrap().total,
        Some(100)
    );
    assert!(r.detail_totals(Some((a, a)), Some(24)).is_none());
}

#[test]
fn review_charges_explain_the_rule_and_distinguish_failed_quotes() {
    use crate::domain::{Tokens, UsageCursor, UsagePrice};
    use crate::pricing::{CODEX_AUTO_REVIEW_LUNA_MODEL, CODEX_AUTO_REVIEW_MODEL, model_rates};
    use slint::Model;
    let tokens = Tokens {
        input: Some(1_000_000),
        cache_read: Some(0),
        output: Some(0),
        total: Some(1_000_000),
        ..Default::default()
    };
    let rates = model_rates(CODEX_AUTO_REVIEW_LUNA_MODEL).unwrap();
    for (basis, amount, rates, short, exact) in [
        (PriceBasis::ReviewZero, 0, None, "$0.0000", "$0.00"),
        (
            PriceBasis::ReviewLuna,
            200_000_000_000,
            Some(rates),
            "$0.2000",
            "$0.20",
        ),
        (PriceBasis::Reference, 0, None, "$0.0000", "$0.00"),
    ] {
        let mut main = Main::new();
        main.usage_details.open_at(None);
        main.usage_details.page.rows.push(UsageDetail {
            cursor: UsageCursor {
                source: "codex".into(),
                event_key: "review".into(),
                timestamp: 1_781_000_000,
                version: Default::default(),
                value: None,
            },
            session: None,
            model: CODEX_AUTO_REVIEW_MODEL.into(),
            totals: Totals {
                estimated_usd: Some(amount),
                total: tokens.total,
                ..Default::default()
            },
            tokens,
            price: UsagePrice {
                basis,
                amount,
                rates,
            },
        });
        let row = view(&main).rows.row_data(0).unwrap();
        let fee = record_fee(&main.usage_details.page.rows[0], |_| None);
        assert_eq!(row.cost, short);
        assert_eq!(fee.total, exact);
        assert_eq!(row.cost_source, t::estimate());
        match basis {
            PriceBasis::ReviewZero => assert_eq!(fee.note, t::zero_policy()),
            PriceBasis::ReviewLuna => assert_eq!(fee.note, t::luna_estimate()),
            _ => assert!(fee.note.contains(t::zero_failed())),
        }
        assert_eq!(fee.parts.row_count() > 0, rates.is_some());
    }
}

fn opencode_record() -> UsageDetail {
    use crate::domain::{UsageCursor, UsagePrice, UsageSession};
    UsageDetail {
        cursor: UsageCursor {
            source: "opencode".into(),
            event_key: "message:1:s:m".into(),
            timestamp: 1_781_000_000,
            version: Default::default(),
            value: None,
        },
        session: Some(UsageSession {
            fingerprint: "abcd1234ef".into(),
            title: Some("上游名称".into()),
        }),
        model: "model".into(),
        totals: Totals {
            total: Some(18_000),
            fresh_input: Some(13_464),
            output: Some(2_700),
            cache_read: None,
            cache_write: Some(1_836),
            ..Default::default()
        },
        tokens: Default::default(),
        price: UsagePrice {
            basis: PriceBasis::Recorded,
            amount: 0,
            rates: None,
        },
    }
}

#[test]
fn retry_uses_the_failed_boundary_and_page_until_the_scope_changes() {
    for (from, direction, to) in [(2, -1, 1), (4, -1, 3), (2, 1, 3)] {
        let mut details = Details::default();
        details.open_at(None);
        details.number = from;
        details.options.sort = UsageSort::Tokens;
        details.page.has_previous = true;
        details.page.has_next = true;
        let mut first = opencode_record();
        first.cursor.value = Some(100);
        let mut last = opencode_record();
        last.cursor.value = Some(10);
        let expected = if direction < 0 {
            UsagePosition::Previous(first.cursor.clone())
        } else {
            UsagePosition::Next(last.cursor.clone())
        };
        details.page.rows = vec![first, last];
        for id in 1..=2 {
            details.begin(id, to);
            assert!(!details.apply(id - 1, Some(UsagePage::default())));
            assert!(details.apply(id, (id == 2).then(UsagePage::default)));
            assert_eq!(details.number, from);
            assert_eq!(
                details.reload_target(),
                (expected.clone(), to),
                "from {from} to {to}"
            );
        }
        details.begin_first(3);
        assert!(!details.apply(2, None));
        assert!(details.apply(3, None));
        assert_eq!(details.reload_target(), (UsagePosition::First, 1));
    }
}

#[test]
fn previous_cursor_to_page_one_keeps_the_summary_and_has_no_scope_reset() {
    let mut main = Main::new();
    let d = &mut main.usage_details;
    d.open_at(None);
    d.number = 2;
    d.page.has_previous = true;
    d.page.rows.push(opencode_record());
    d.summary_result = Some(Box::new(Totals {
        records: 13,
        ..Default::default()
    }));
    let (cursor, target) = d.step(-1).unwrap();
    assert!(matches!(cursor, UsagePosition::Previous(_)));
    assert_eq!(target, 1);
    d.begin(1, target);
    assert_eq!(d.number, 2);
    assert_eq!(d.summary().records, "13");
    assert!(d.step(-1).is_none());
    assert!(d.apply(1, None));
    assert!(d.failed() && d.number == 2 && d.page.rows.len() == 1);
    d.begin(2, target);
    assert!(d.apply(
        2,
        Some(UsagePage {
            rows: (0..12).map(|_| opencode_record()).collect(),
            has_next: true,
            ..Default::default()
        })
    ));
    assert_eq!(d.number, 1);
    assert_eq!(d.summary().records, "13");
    assert!(view(&main).notice.is_empty());
}

#[test]
fn opencode_row_and_fee_share_alias_title_and_short_id_fallback() {
    use slint::Model;
    let mut main = Main::new();
    main.usage_details.open_at(None);
    main.usage_details.page.rows.push(opencode_record());
    let check = |main: &Main, alias: Option<&str>, expected: &str| {
        let lookup = |key: &str| {
            assert_eq!(key, "abcd1234ef:opencode");
            alias.map(String::from)
        };
        let details = details_view(main, lookup);
        assert_eq!(details.has_sessions, !expected.is_empty());
        let row = details.rows.row_data(0).unwrap();
        let fee = record_fee(&main.usage_details.page.rows[0], lookup);
        assert_eq!(row.session.as_str(), expected);
        assert_eq!(fee.session, row.session);
        assert_eq!(fee.note, t::zero_logged());
        assert_eq!(row.counts, fee.counts);
        assert_eq!(row.counts.input, "13,464");
        assert_eq!(row.counts.output, "2,700");
        assert_eq!(row.counts.cache_read, "—");
        assert_eq!(row.counts.cache_write, "1,836");
        assert_eq!(row.total, "18,000");
    };
    check(&main, Some("本机别名"), "本机别名");
    check(&main, None, "上游名称");
    main.usage_details.page.rows[0]
        .session
        .as_mut()
        .unwrap()
        .title = None;
    check(&main, None, "会话 · abcd1234");
    main.usage_details.page.rows[0].session = None;
    check(&main, None, "");
}

#[test]
fn unchanged_refresh_keeps_page_and_rejects_obsolete_labels() {
    let mut main = Main::new();
    let query = main.query();
    main.apply_report(query.clone(), Box::default(), Default::default());
    main.usage_details.open_at(None);
    main.usage_details.number = 3;
    main.usage_details.page_labels.request = Some(7);
    assert!(main.retains_page(&query, Default::default()));
    main.apply_report(query.clone(), Box::default(), Default::default());
    assert_eq!(main.usage_details.number, 3);
    assert!(!main.retains_page(&Query { end: None, ..query }, Default::default()));
    let labels = litetoken::app::Labels::default();
    assert!(main.usage_details.labels(7, &labels));
    main.usage_details.begin(8, 4);
    assert!(!main.usage_details.labels(7, &labels));
}

#[test]
fn switching_filter_discards_old_rows_and_rejects_late_pages() {
    let mut details = Details::default();
    details.open_at(None);
    details.number = 2;
    details.page.has_previous = true;
    details.begin(11, 3);
    details.begin_first(12);
    assert!(!details.page.has_previous);
    assert!(!details.apply(11, None));
    assert!(details.selected_query(&Query::default()).is_none());
    assert!(details.apply(12, Some(UsagePage::default())));
    assert_eq!(
        details.selected_query(&Query::default()),
        Some(Query::default())
    );
}

#[test]
fn csv_overrides_a_pinned_hour_without_changing_the_live_detail_summary() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
    let mut main = Main::new();
    main.apply_report(Query::default(), Box::default(), Default::default());
    main.usage_details.open_at(Some((day, day)));
    main.usage_details.options.local_hour = Some(10);
    main.usage_details.group = Some((true, "synthetic".into()));
    let (query, _) =
        crate::ui::data::file_query(&main, crate::domain::ExportKind::Details, (None, None))
            .unwrap();
    assert_eq!((query.start, query.end), (None, None));
    assert_eq!(query.model.as_deref(), Some("synthetic"));
    assert_eq!(main.usage_details.options.local_hour, Some(10));
    assert_eq!(main.usage_details.period, Some((day, day)));
}

#[test]
fn rank_drill_restricts_the_live_detail_summary_without_overwriting_the_parent_filters() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
    let parent = Query {
        source: Some("codex".into()),
        ..Default::default()
    };
    let mut details = Details::default();
    details.open_at(Some((day, day)));
    details.options.local_hour = Some(10);
    details.group = Some((true, "synthetic".into()));
    let scope = details.selected_query(&parent).unwrap();
    assert_eq!(scope.source, parent.source);
    assert_eq!(scope.model.as_deref(), Some("synthetic"));
    assert_eq!(details.options.local_hour, Some(10));
    assert_eq!((scope.start, scope.end), (Some(day), Some(day)));
    details.fail_grouped();
    assert!(details.failed() && details.selected_query(&parent).is_none());
    assert_eq!(details.reload_target(), (UsagePosition::First, 1));
    details.begin_first(1);
    assert!(details.apply(1, Some(UsagePage::default())));
    details.clear_period();
    assert_eq!(details.selected_query(&parent), Some(parent.clone()));
    details.group = Some((false, "claude".into()));
    assert_eq!(
        details.query(&Query::default()).source.as_deref(),
        Some("claude")
    );
    details.leave();
    assert_eq!(details.query(&parent), parent);
}

#[test]
fn hour_survives_refresh_and_sort_but_is_cleared_on_leave() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
    let q = Query::default();
    let mut details = Details::default();
    details.open_at(Some((day, day)));
    details.options.local_hour = Some(23);
    details.options.sort = UsageSort::Cost;
    details.cancel();
    let selected = details.selected_query(&q).unwrap();
    assert_eq!(details.options.local_hour, Some(23));
    assert_eq!(
        period_text((selected.start, selected.end), details.options.local_hour),
        "2026-12-23  23:00 – 24:00"
    );
    details.clear_period();
    assert_eq!(details.options.local_hour, None);
    details.options.local_hour = Some(1);
    details.leave();
    assert_eq!(details.options.sort, UsageSort::Cost);
    assert_eq!(details.options.local_hour, None);
}

#[test]
fn obsolete_page_waits_at_most_one_sync_and_keeps_the_period() {
    let mut main = Main::new();
    let day = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
    main.usage_details.open_at(Some((day, day)));
    main.usage_details.pending = Some((7, 2));
    main.usage_details.number = 1;
    main.usage_details.page.has_next = true;
    assert!(!main.usage_details.invalidate(6, true));
    assert!(main.usage_details.invalidate(7, true));
    let waiting = view(&main);
    assert!(waiting.pending && !waiting.can_next && !waiting.failed);
    assert!(waiting.notice.as_str().contains("同步完成"));
    assert!(!main.usage_details.apply(7, Some(UsagePage::default())));
    main.usage_details.cancel();
    main.usage_details.pending = Some((8, 1));
    assert!(main.usage_details.apply(8, Some(UsagePage::default())));
    let refreshed = view(&main);
    assert!(refreshed.has_period && !refreshed.pending);
    assert!(refreshed.notice.is_empty(), "page two never arrived");
    main.usage_details.number = 2;
    main.usage_details.pending = Some((9, 3));
    assert!(main.usage_details.invalidate(9, false));
    main.usage_details.begin_first(10);
    main.usage_details.apply(10, Some(UsagePage::default()));
    assert_eq!(view(&main).notice, t::scope_reset());
    main.usage_details.begin_first(11);
    main.usage_details.apply(11, Some(UsagePage::default()));
    assert!(view(&main).notice.is_empty());
    main.usage_details.leave();
    assert!(!main.usage_details.invalidate(8, false));
}

#[test]
fn failed_filter_change_keeps_details_on_the_shown_scope_until_retry() {
    let mut main = Main::new();
    let old = Query {
        source: Some("claude".into()),
        model: Some("model-a".into()),
        ..Query::default()
    };
    main.apply_report(old, Box::default(), Default::default());
    main.usage_details.open_at(None);
    main.usage_details.page.has_next = true;
    main.source = Some("codex".into());
    main.model = Some("model-b".into());
    main.usage_details.cancel();
    main.surface.load = ReportLoad::Pending(42);
    assert_eq!(view(&main).filters.as_str(), "Claude Code · model-a");
    main.surface.load = ReportLoad::Failed;
    let failed = view(&main);
    assert!(failed.failed && !failed.can_next && !failed.can_previous);
    assert!(needs_report(&main));
    assert_eq!(failed.filters.as_str(), "Claude Code · model-a");
    main.apply_report(main.query(), Box::default(), Default::default());
    assert!(!needs_report(&main));
    assert_eq!(view(&main).filters.as_str(), "Codex CLI · model-b");
}
