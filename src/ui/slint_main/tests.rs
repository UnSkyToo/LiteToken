use super::*;

pub(super) fn ranked(name: &str, tokens: u64, amount: Option<u128>) -> crate::domain::Breakdown {
    crate::domain::Breakdown {
        name: name.into(),
        totals: crate::domain::Totals {
            total: Some(tokens),
            estimated_usd: amount,
            records: 1,
            ..Default::default()
        },
    }
}

pub(super) fn ranking(main: &Main, size: i32) -> OverviewData {
    let mut state = OverviewData {
        by_model: main.rank == Rank::Models,
        metric: main.metric,
        ..OverviewData::default()
    };
    fill_ranking(
        &mut state,
        main,
        RankingCapacity {
            with_pager: size,
            without_pager: size,
        },
    );
    state
}

#[test]
fn ranking_switches_metric_without_changing_filters_or_rescaling_later_pages() {
    use crate::pricing::UNITS_PER_USD;
    use slint::Model;

    let mut main = Main::new();
    main.range = Range::Month;
    main.source = Some("codex".into());
    main.model = Some("A".into());
    let query = main.query();
    let mut b = ranked("B", 100_000, Some(8 * UNITS_PER_USD));
    b.totals.records = 4;
    let report = crate::domain::Report {
        models: vec![ranked("A", 1_000_000, Some(2 * UNITS_PER_USD)), b],
        ..Default::default()
    };
    main.apply_report(query.clone(), Box::new(report), Default::default());
    let first = |main: &Main| ranking(main, 1).ranks.row_data(0).unwrap();
    let a = first(&main);
    assert_eq!(a.key, "A");
    assert_eq!(a.primary, "100.0万");
    assert_eq!(a.secondary, "$2.00");
    main.rank_page = 1;
    assert_eq!(first(&main).ratio, 0.1);
    assert!(main.set_metric(Metric::Cost));
    assert_eq!(main.query(), query);
    let b = first(&main);
    assert_eq!(b.key, "B");
    assert_eq!(b.primary, "$8.00");
    assert_eq!(b.secondary, "10.0万");
    assert_eq!(b.note, "4 条");
    assert_eq!(b.ratio, 1.0);
    main.rank_page = 1;
    assert!(!main.set_metric(Metric::Cost));
    assert_eq!(first(&main).key, "A");
    assert_eq!(first(&main).ratio, 0.25);
    assert!(main.set_metric(Metric::Records));
    let b = first(&main);
    assert_eq!(b.key, "B");
    assert_eq!(b.primary, "4 条");
    assert_eq!(b.secondary, "$8.00");
    assert_eq!(b.note, "10.0万 Token");
    main.rank_page = 1;
    assert_eq!(first(&main).ratio, 0.25);
    assert!(main.set_metric(Metric::Tokens));
    assert_eq!(first(&main).key, "A");
    assert_eq!(main.query(), query);
}

#[test]
fn ranking_orders_exact_amounts_then_names_and_keeps_zero_ahead_of_unknown() {
    use slint::Model;

    let mut main = Main::new();
    let report = crate::domain::Report {
        models: vec![
            ranked("A", 15, None),
            ranked("C", 14, Some(1)),
            ranked("B", 13, Some(1)),
            ranked("D", 12, Some(2)),
            ranked("E", 11, Some(0)),
        ],
        ..Default::default()
    };
    main.apply_report(Query::default(), Box::new(report), Default::default());
    main.set_metric(Metric::Cost);
    let rows: Vec<_> = ranking(&main, 5).ranks.iter().collect();
    let keys: Vec<_> = rows.iter().map(|row| row.key.as_str()).collect();
    assert_eq!(keys, ["D", "B", "C", "E", "A"]);
    assert_eq!(rows[0].primary, rows[1].primary);
    assert_eq!(rows[1].ratio, 0.5);
    assert_eq!(rows[3].primary, "$0.00");
    assert_eq!(rows[4].primary, "—");
    assert_eq!((rows[3].ratio, rows[4].ratio), (0.0, 0.0));
}

#[test]
fn cache_ratio_uses_paired_counts_and_shows_coverage_of_all_records() {
    use crate::domain::{CacheSample, Report, Totals};

    let mut main = Main::new();
    let report = Report {
        totals: Totals {
            records: 5,
            input: Some(1_000),
            cache_read: Some(300),
            cache_sample: CacheSample {
                input: 400,
                read: 250,
                records: 2,
            },
            ..Default::default()
        },
        ..Default::default()
    };
    main.apply_report(Query::default(), Box::new(report), Default::default());
    let summary = usage_summary(main.displayed_report().map(|report| &report.totals));
    assert_eq!(summary.cache_rate, "62.5%");
    assert_eq!(summary.cache_records, "2");
    assert_eq!(summary.records, "5");
    main.apply_report(Query::default(), Box::default(), Default::default());
    let summary = usage_summary(main.displayed_report().map(|report| &report.totals));
    assert_eq!(summary.cache_rate, "—");
}

#[test]
fn token_composition_reconciles_without_double_counting_or_filling_missing_data() {
    use slint::Model;
    let mut totals = Totals {
        records: 1,
        input: Some(90),
        fresh_input: Some(30),
        cache_read: Some(50),
        cache_write: Some(10),
        output: Some(10),
        total: Some(100),
        ..Default::default()
    };
    let (parts, note) = token_parts_view(&totals);
    assert!(note.is_empty());
    let thirds = Totals {
        records: 1,
        total: Some(3),
        input: Some(2),
        fresh_input: Some(1),
        output: Some(1),
        cache_read: Some(1),
        cache_write: Some(0),
        ..Default::default()
    };
    assert_eq!(
        token_parts_view(&thirds).0.row_data(0).unwrap().share,
        "33.3%"
    );
    let shares: Vec<_> = parts.iter().map(|p| p.share.to_string()).collect();
    assert_eq!(shares, ["30.0%", "50.0%", "10.0%", "10.0%"]);
    assert_eq!(parts.row_data(1).unwrap().value, "50");
    totals.total = Some(101);
    let (parts, note) = token_parts_view(&totals);
    assert!(!note.is_empty() && parts.iter().all(|p| p.share == "—"));
    totals.total = Some(100);
    totals.cache_read = None;
    let (parts, note) = token_parts_view(&totals);
    assert!(!note.is_empty());
    assert_eq!(parts.row_data(1).unwrap().value, "—");
    totals.cache_read = Some(0);
    totals.fresh_input = Some(80);
    assert_eq!(
        token_parts_view(&totals).0.row_data(1).unwrap().share,
        "0.0%"
    );
    totals.input = Some(u64::MAX);
    totals.fresh_input = Some(u64::MAX);
    assert!(!token_parts_view(&totals).1.is_empty());
}

#[test]
fn composition_omits_duplicate_dates_and_preserves_small_shares() {
    use crate::domain::{Period, Report};
    use slint::Model;
    let date = super::super::today();
    let totals = Totals {
        total: Some(10000),
        input: Some(9999),
        fresh_input: Some(9998),
        output: Some(1),
        cache_read: Some(1),
        cache_write: Some(0),
        records: 1,
        estimated_usd: Some(0),
        ..Default::default()
    };
    let mut main = Main::new();
    main.range = Range::Today;
    let report = Report {
        daily: vec![Period {
            date,
            totals: totals.clone(),
        }],
        totals,
        ..Default::default()
    };
    main.apply_report(main.query(), Box::new(report), Default::default());
    let view = fee_view(&main, &SyncStatus::Finished(Default::default()));
    assert!(view.data_range.is_empty());
    assert_eq!(view.parts.row_data(1).unwrap().share, "<0.1%");
}

#[test]
fn composition_rejects_stale_pricing_and_explains_unreadable_settings() {
    let mut main = Main::new();
    let mut previous = crate::domain::Report::default();
    previous.totals.estimated_usd = Some(crate::pricing::UNITS_PER_USD);
    previous.fees.reference_usd = previous.totals.estimated_usd;
    main.apply_report(Query::default(), Box::new(previous), Default::default());
    let broken = fee_view(&main, &SyncStatus::ConfigError);
    assert!(broken.available && !broken.review_enabled);
    assert_eq!(broken.error.as_str(), sync_status::settings_problem());
    let sync = SyncStatus::Finished(crate::app::SyncSummary::default());
    main.surface.load = crate::ui::ReportLoad::Pending(1);
    let updating = fee_view(&main, &sync);
    assert!(updating.review_enabled);
    assert_eq!(updating.reference, broken.reference);
    main.surface.load = crate::ui::ReportLoad::Failed;
    let failed = fee_view(&main, &sync);
    assert!(!failed.review_enabled);
    assert_eq!(failed.reference, broken.reference);
    assert!(failed.error.as_str().contains("上次结果"));
}
