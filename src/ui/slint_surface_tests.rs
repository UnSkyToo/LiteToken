//! Offline interaction checks. LITETOKEN_UI_FIXTURES optionally retains the synthetic frames.
use super::tests::{COPIED, OffscreenPlatform, capture_window, press};
use super::*;
use slint::PhysicalSize;
use slint::platform::{Key, WindowEvent, set_platform};
use std::cell::Cell;
use std::rc::Rc;

fn app(width: u32, height: u32) -> Overview {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let app = Overview::new().unwrap();
    let window = app.window();
    window.set_size(PhysicalSize::new(width, height));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    app.set_app_version(env!("CARGO_PKG_VERSION").into());
    let window = app.as_weak();
    app.on_settings(move |page| {
        let app = window.upgrade().unwrap();
        app.set_settings_page(page);
        app.invoke_open_editor(EditorKind::Settings);
    });
    app.set_data(OverviewData {
        activity: "14:32 已检查".into(),
        period: 1,
        range_caption: "2026-12-15  —  2026-12-21".into(),
        status: "最近检查 12-21 14:32 · 数据覆盖 2026-12-15  —  2026-12-21".into(),
        sources: list(vec!["全部工具".into()]),
        models: list(vec!["全部模型".into()]),
        by_model: true,
        summary: UsageSummary {
            total: "124.8".into(),
            total_unit: "万".into(),
            spent: "$12.80".into(),
            records: "28".into(),
            average_cost: "$0.457".into(),
            average_tokens: "4.5万".into(),
            incomplete: false,
            input: "36.2万".into(),
            output: "18.8万".into(),
            cache_read: "63.6万".into(),
            cache_write: "6.2万".into(),
            unestimated: Default::default(),
            cache_rate: "60.0%".into(),
            cache_records: "28".into(),
        },
        ..Default::default()
    });
    app
}

#[test]
fn overview_empty_states_offer_only_the_relevant_action() {
    use crate::app::SyncSummary;
    use crate::ui::ReportLoad;
    let ui = app(1000, 600);
    let w = ui.window();
    let action = Rc::new(Cell::new(0));
    let out = action.clone();
    ui.on_select_source(move |index| out.set(10 + index));
    let out = action.clone();
    ui.on_select_range(move |index| out.set(20 + index));
    let out = action.clone();
    ui.on_retry_report(move || out.set(30));
    let out = action.clone();
    ui.on_sync_details(move || out.set(40));
    let empty = crate::domain::Report::default();
    let mut data = ui.get_data();
    data.summary = usage_summary(Some(&empty.totals));
    data.plot_empty = "当前范围暂无记录".into();
    let healthy = SyncStatus::Finished(SyncSummary {
        found: true,
        files: 2,
        ..Default::default()
    });
    for (name, expected) in [
        ("reading", 0),
        ("filtered", 10),
        ("dates", 23),
        ("failed", 30),
        ("sync-failed", 40),
        ("sources", 0),
    ] {
        let mut surface = Surface::default();
        let sync = match name {
            "reading" => {
                surface.load = ReportLoad::Pending(1);
                &healthy
            }
            "failed" => {
                surface.load = ReportLoad::Failed;
                &healthy
            }
            "sources" => &SyncStatus::Finished(SyncSummary::default()),
            "sync-failed" => &SyncStatus::Failed,
            _ => &healthy,
        };
        data.pending = surface.pending();
        data.hint =
            sync_status::empty_report(&surface, Some(&empty), sync, name == "filtered", false);
        ui.set_data(data.clone());
        capture_window(w, &format!("empty-{name}"));
        assert!(ui.get_empty_report());
        assert!(!ui.get_show_comparison());
        let y = if data.hint.detail.is_empty() {
            438.
        } else {
            450.
        };
        press(w, 500., y);
        assert_eq!(action.replace(0), expected, "{name}");
        assert_eq!(ui.get_editor_open(), name == "sources");
    }
    assert_eq!(ui.get_settings_page(), SettingsPage::Data);
    escape(w);
    assert!(!ui.get_editor_open());
    ui.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "empty-sources-dark");
    for scale_factor in [1., 1.5, 2.] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        w.set_size(PhysicalSize::new(
            (680. * scale_factor) as u32,
            (520. * scale_factor) as u32,
        ));
        w.take_snapshot().unwrap();
        press(w, 340., 469.);
        assert!(
            ui.get_editor_open(),
            "source action at scale {scale_factor}"
        );
        assert_eq!(ui.get_settings_page(), SettingsPage::Data);
        escape(w);
    }
}

#[test]
fn unavailable_metrics_preserve_usage_and_zero_values() {
    use crate::domain::CacheSample;
    let ui = app(1000, 600);
    let w = ui.window();
    let mut data = ui.get_data();
    let mut totals = Totals {
        records: 1,
        total: Some(1220),
        fresh_input: Some(1200),
        output: Some(20),
        ..Default::default()
    };
    data.summary = usage_summary(Some(&totals));
    assert_eq!(data.summary.spent, "—");
    data.metric = Metric::Cache;
    data.plot_empty = t::no_valid_samples().into();
    ui.set_data(data.clone());
    assert_eq!(data.summary.cache_rate, "—");
    capture_window(w, "empty-cache");
    let chosen = Rc::new(Cell::new(None));
    let out = chosen.clone();
    ui.on_select_metric(move |metric| out.set(Some(metric)));
    press(w, 314., 434.);
    assert_eq!(chosen.take(), Some(Metric::Records));
    totals.estimated_usd = Some(0);
    totals.cache_sample = CacheSample {
        records: 1,
        input: 1200,
        read: 0,
    };
    totals.cache_read = Some(0);
    data.summary = usage_summary(Some(&totals));
    assert_eq!(data.summary.spent, "$0.00");
    assert_eq!(data.summary.cache_rate, "0.0%");
    assert_eq!(data.summary.total, "1,220");
    data.stale = true;
    data.plot_empty = "".into();
    ui.set_data(data);
    let retry = Rc::new(Cell::new(false));
    let out = retry.clone();
    ui.on_retry_report(move || out.set(true));
    w.take_snapshot().unwrap();
    press(w, 806., 67.);
    assert!(retry.get());
    let shown = ui.get_data();
    assert_eq!(shown.summary.cache_rate, "0.0%");
    assert_eq!(shown.summary.spent, "$0.00");
}

#[test]
fn usage_cards_highlight_without_covering_the_report_on_hover() {
    use slint::platform::{Platform, WindowAdapter, update_timers_and_animations};

    struct Clock(Rc<Cell<u64>>);
    impl Platform for Clock {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            OffscreenPlatform.create_window_adapter()
        }

        fn duration_since_start(&self) -> Duration {
            Duration::from_millis(self.0.get())
        }
    }
    let time = Rc::new(Cell::new(0));
    set_platform(Box::new(Clock(time.clone()))).unwrap();
    let panel = Overview::new().unwrap();
    let w = panel.window();
    w.set_size(PhysicalSize::new(1120, 664));
    w.dispatch_event(WindowEvent::WindowActiveChanged(true));
    panel.set_data(OverviewData {
        summary: large_summary(),
        ..Default::default()
    });
    let frame = |w: &slint::Window| {
        update_timers_and_animations();
        w.take_snapshot().unwrap()
    };
    let hover = |w: &slint::Window, x, y, selectable, chart_top: usize| {
        let rest = frame(w);
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x, y),
        });
        let hovered = frame(w);
        assert_eq!(hovered.as_bytes() != rest.as_bytes(), selectable);
        time.set(time.get() + 1_000);
        let settled = frame(w);
        let chart = chart_top * rest.width() as usize..;
        assert!(rest.as_slice()[chart.clone()] == settled.as_slice()[chart]);
        assert!(
            hovered.as_bytes() == settled.as_bytes(),
            "hover at {x}, {y}"
        );
        w.dispatch_event(WindowEvent::PointerExited);
        assert!(frame(w).as_bytes() == rest.as_bytes());
    };
    for x in [110., 420., 720., 945.] {
        hover(w, x, 129., true, 186);
    }

    // The tray's two rows stay put even when all four details change.
    let tray = QuickPanel::new().unwrap();
    let w = tray.window();
    w.set_size(PhysicalSize::new(344, 436));
    w.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let mut data = QuickData {
        summary: large_summary(),
        ..Default::default()
    };
    tray.set_data(data.clone());
    let rest = frame(w);
    data.summary.input = "2.0万".into();
    data.summary.average_cost = "$0.009".into();
    data.summary.average_tokens = "1,000".into();
    data.summary.cache_write = "0".into();
    tray.set_data(data.clone());
    assert!(frame(w).as_bytes() == rest.as_bytes());
    for (x, y, selectable) in [
        (60., 132., true),
        (230., 132., true),
        (60., 210., true),
        (230., 210., false),
    ] {
        hover(w, x, y, selectable, 246);
    }
    data.summary.unestimated = "3".into();
    tray.set_data(data);
    assert!(frame(w).as_bytes() != rest.as_bytes());
    hover(w, 193., 109., true, 246);
    capture_window(w, "tray-unpriced");
}

#[test]
fn overview_keeps_all_four_details_in_the_third_row() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut data = ui.get_data();
    let first = w.take_snapshot().unwrap();
    data.summary.input = "1111.5万".into();
    data.summary.average_cost = "$0.600".into();
    data.summary.average_tokens = "5.0万".into();
    data.summary.cache_write = "0".into();
    ui.set_data(data.clone());
    let changed = w.take_snapshot().unwrap();
    let stride = first.width() as usize;
    let changed_row = |left: usize, y: usize| {
        let start = y * stride + left;
        first.as_slice()[start..start + 170] != changed.as_slice()[start..start + 170]
    };
    for left in [28, 300, 570, 790] {
        assert!(!(98..156).any(|y| changed_row(left, y)));
        assert!((158..180).any(|y| changed_row(left, y)));
    }
    data.summary.unestimated = "3".into();
    ui.set_data(data.clone());
    let warning = w.take_snapshot().unwrap();
    data.summary.average_cost = "$1.000".into();
    ui.set_data(data);
    assert!(warning.as_bytes() == w.take_snapshot().unwrap().as_bytes());
    capture_window(w, "overview-unpriced");
}

#[test]
fn dense_cache_columns_use_weighted_inputs_before_rounding() {
    use crate::domain::{CacheSample, Period, Report, Totals};
    use slint::Model;

    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut main = Main::new();
    main.set_metric(Metric::Cache);
    let values = [(0, 100, 90), (1, 900, 0), (59, 10, 10)];
    let series = values
        .into_iter()
        .map(|(offset, input, read)| Period {
            date: start + Days::new(offset),
            totals: Totals {
                records: 1,
                cache_sample: CacheSample {
                    records: 1,
                    input,
                    read,
                },
                ..Default::default()
            },
        })
        .collect();
    main.apply_report(
        Query {
            start: Some(start),
            end: Some(start + Days::new(59)),
            ..Default::default()
        },
        Box::new(Report {
            series,
            ..Default::default()
        }),
        Default::default(),
    );
    let mut view = OverviewData::default();
    fill_plot(&mut view, &main);
    assert_eq!(view.bars.row_count(), 58);
    // The first two days share a column. 90 / 1,000 is 9%, not the mean of 90% and 0%.
    let first = view.bars.row_data(0).unwrap();
    assert!(first.detail.contains("9.0%"));
    assert_eq!(first.amount, "9.0%");
    assert_eq!(view.initial_index, 57);
    assert_eq!(first.ratio, 0.09);
    assert_eq!(first.end_day - first.start_day, 1);
    assert!(view.bars.row_data(57).unwrap().selected);
}

#[test]
fn overview_cache_hours_preserve_missing_samples_and_drill_to_the_right_slot() {
    use crate::domain::{Breakdown, CacheSample, Period, Report, Totals};
    use slint::Model;
    let app = app(1120, 664);
    let w = app.window();
    let day = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
    let point = |count: u64, percent: Option<u64>| {
        let input = 40_000 * count;
        let read = percent.map(|p| input * p / 100);
        Totals {
            records: count,
            estimated_usd: Some(u128::from(count) * crate::pricing::UNITS_PER_USD / 100),
            input: Some(input),
            fresh_input: Some(input - read.unwrap_or_default()),
            cache_read: read,
            cache_write: Some(0),
            output: Some(count * 500),
            total: Some(input + count * 500),
            cache_sample: read
                .map(|read| CacheSample {
                    records: count,
                    input: input.into(),
                    read: read.into(),
                })
                .unwrap_or_default(),
            ..Default::default()
        }
    };
    let weights = [
        0, 0, 5, 0, 0, 0, 0, 24, 41, 72, 54, 86, 64, 37, 90, 125, 186, 87, 53, 29, 18, 0, 0, 0,
    ];
    let rates = [Some(94), Some(73), Some(45), Some(0), None];
    let group = [
        0, 0, 3, 0, 0, 0, 0, 2, 1, 0, 1, 0, 0, 2, 1, 0, 0, 1, 0, 4, 1, 0, 0, 0,
    ];
    let hours: Vec<_> = weights
        .iter()
        .zip(group)
        .map(|(&n, i)| point(n, rates[i]))
        .collect();
    let series: Vec<_> = hours
        .iter()
        .map(|t| Period {
            date: day,
            totals: t.clone(),
        })
        .collect();
    let totals = period_buckets(&series, GroupBy::Day, (Some(day), Some(day)), 1)
        .pop()
        .unwrap()
        .unwrap()
        .totals;
    let models = [
        "gpt-5.4",
        "claude-sonnet-4-6",
        "gemini-3-pro",
        "deepseek-v3.2",
        "local-model",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, name)| Breakdown {
        name: name.into(),
        totals: point(
            weights
                .iter()
                .zip(group)
                .filter(|(_, g)| *g == i)
                .map(|(n, _)| *n)
                .sum(),
            rates[i],
        ),
    })
    .collect();
    let daily = vec![Period {
        date: day,
        totals: totals.clone(),
    }];
    let mut main = Main::new();
    main.apply_report(
        Query {
            start: Some(day),
            end: Some(day),
            ..Default::default()
        },
        Box::new(Report {
            totals,
            daily: daily.clone(),
            series: daily,
            models,
            hourly: hours,
            ..Default::default()
        }),
        Default::default(),
    );
    let mut data = app.get_data();
    data.period = 0;
    data.range_caption = "2026-12-23".into();
    data.status = "最近检查 12-23 20:35 · 数据覆盖 2026-12-23".into();
    data.today_note = "今日截至 20:35".into();
    data.check_label = "20:35".into();
    data.check_minute = 20 * 60 + 35;
    data.summary = usage_summary(main.displayed_report().map(|r| &r.totals));
    data.comparison.scope = Default::default();
    data.comparison.previous = "2026-12-22 00:00  –  2026-12-22 20:35".into();
    data.comparison.current = "2026-12-23 00:00  –  2026-12-23 20:35".into();
    data.comparison.cache = ChangeMetric {
        value: data.summary.cache_rate.clone(),
        baseline: "79.7%".into(),
        summary: "+4.2 个百分点".into(),
        relative: "+4.2 个百分点".into(),
        net: "+4.2 个百分点".into(),
        coverage: t::sample_coverage(942, 971, 850, 889).into(),
        inputs: t::rate_inputs(79700, 100000, 83900, 100000).into(),
        models: list(vec![ChangeItem {
            title: "gpt-5.4".into(),
            key: "gpt-5.4".into(),
            previous: "85.9%".into(),
            current: "94.0%".into(),
            change: "+8.1 个百分点".into(),
            brief: "+8.1 个百分点".into(),
            magnitude: 1.,
            can_browse: true,
            increase: true,
        }]),
        ..Default::default()
    };
    for metric in [Metric::Cost, Metric::Records, Metric::Tokens, Metric::Cache] {
        main.set_metric(metric);
        data.metric = metric;
        data.unit = metric.unit().into();
        fill_plot(&mut data, &main);
        fill_ranking(&mut data, &main, app.get_rank_capacity());
        assert!(data.hourly && data.has_hours);
        assert_eq!(data.bars.row_count(), 24);
        assert!(!data.bars.row_data(0).unwrap().present);
        assert!(
            data.bars
                .row_data(16)
                .unwrap()
                .detail
                .starts_with("16:00 – 17:00")
        );
    }
    assert_eq!(data.axis_labels.row_data(0).unwrap(), "100%");
    assert_eq!(data.axis_labels.row_data(2).unwrap(), "50%");
    assert_eq!(data.ranks.row_data(0).unwrap().primary, "94.0%");
    assert_eq!(data.ranks.row_data(3).unwrap().primary, "0.0%");
    assert_eq!(data.ranks.row_data(4).unwrap().primary, "—");
    assert!(data.bars.row_data(2).unwrap().detail.contains("0.0%"));
    assert!(data.bars.row_data(19).unwrap().unavailable);
    assert!(!data.bars.row_data(2).unwrap().unavailable);
    assert_eq!(data.bars.row_data(19).unwrap().amount, "无有效样本");
    assert_eq!(data.bars.row_data(2).unwrap().amount, "0.0%");
    app.set_data(data.clone());
    let selected = Rc::new(Cell::new(-2));
    let out = selected.clone();
    app.on_drill_hour(move |hour| out.set(hour));
    let out = selected.clone();
    app.on_pin_rank(move |_, _, hour| out.set(hour));
    let out = selected.clone();
    app.on_select_group(move |group| out.set(group));
    capture_window(w, "cache-hours");
    w.set_size(PhysicalSize::new(
        app.get_initial_width() as u32,
        app.get_initial_height() as u32,
    ));
    capture_window(w, "cache-default");
    assert_eq!(app.get_rank_capacity().without_pager, 5);
    w.set_size(PhysicalSize::new(1120, 664));
    w.take_snapshot().unwrap();
    press(w, 945., 642.);
    assert!(app.get_comparison_open());
    capture_window(w, "cache-comparison");
    assert!(!app.invoke_dismiss_dialog());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_comparison_open());
    w.dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(495., 370.),
    });
    capture_window(w, "cache-hour-tip");
    press(w, 495., 370.);
    assert_eq!(selected.replace(-2), 16);
    press(w, 111., 370.);
    assert_eq!(selected.get(), -2);
    for (x, hour) in [(160., 2), (567., 19)] {
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x, 370.),
        });
        w.take_snapshot().unwrap();
        // Moving down across the axis to the reading keeps this slot.
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x, 518.),
        });
        w.take_snapshot().unwrap();
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(619., 605.),
        });
        press(w, 619., 605.);
        assert_eq!(selected.replace(-2), hour);
    }
    press(w, 645., 219.);
    w.take_snapshot().unwrap();
    settings_key(w, Key::DownArrow);
    assert_eq!(selected.replace(-2), 0);
    settings_key(w, Key::UpArrow);
    assert_eq!(selected.replace(-2), -1);
    escape(w);
    main.prefer_hours = false;
    fill_plot(&mut data, &main);
    assert!(!data.hourly);
    assert_eq!(data.bars.row_count(), 1);
    app.set_data(data.clone());
    w.take_snapshot().unwrap();
    let day_selected = Rc::new(Cell::new(None));
    let out = day_selected.clone();
    app.on_drill_usage(move |from, to| out.set(Some((from, to))));
    press(w, 619., 590.);
    assert_eq!(
        day_selected.get(),
        Some((day.num_days_from_ce(), day.num_days_from_ce()))
    );
    assert!(
        data.bars
            .row_data(0)
            .unwrap()
            .detail
            .contains(data.summary.cache_rate.as_str())
    );
    main.prefer_hours = true;
    fill_plot(&mut data, &main);
    w.dispatch_event(WindowEvent::PointerExited);
    app.global::<Appearance>().set_dark(true);
    app.set_data(data.clone());
    capture_window(w, "cache-dark");
    w.set_size(PhysicalSize::new(760, 520));
    w.take_snapshot().unwrap();
    let mut compact = data.clone();
    fill_ranking(&mut compact, &main, app.get_rank_capacity());
    assert!(compact.can_forward);
    assert_eq!(compact.ranks.row_count(), 3);
    app.set_data(compact);
    capture_window(w, "cache-split-small");
    let page = Rc::new(Cell::new(0));
    let out = page.clone();
    app.on_page_step(move |direction| out.set(direction));
    press(w, 716., 483.);
    assert_eq!(page.get(), 1);
    w.set_size(PhysicalSize::new(680, 520));
    app.set_data(data.clone());
    capture_window(w, "cache-narrow");
    data.calendar = true;
    fill_calendar(&mut data, &main);
    assert!(
        data.days
            .row_data(22)
            .unwrap()
            .detail
            .contains(data.summary.cache_rate.as_str())
    );
}

fn comparison_sample() -> (Main, ChangeView, ChangeView) {
    use crate::app::{SourceSync, SyncSummary};
    use crate::domain::{Breakdown, ComparisonPeriod, ComparisonStatus, PeriodComparison, Report};
    use crate::pricing::UNITS_PER_USD;

    // Synthetic groups: compare the same raw counts, including a true decrease
    // and zero-cost review traffic. Format amounts only after reconciliation.
    let period = |day, values: &[(u64, u64, u64, u64)]| {
        let start = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        let mut p = ComparisonPeriod {
            start: start.and_hms_opt(0, 0, 0).unwrap(),
            end: (start + chrono::Days::new(6))
                .and_hms_opt(17, 47, 0)
                .unwrap(),
            ..Default::default()
        };
        for ((model, source), &(total, records, cents, permille)) in [
            ("gpt-5.4", "codex"),
            ("claude-sonnet-4-6", "claude"),
            ("gemini-3-pro", "gemini"),
            ("deepseek-v3.2", "opencode"),
            ("codex-auto-review", "codex"),
        ]
        .into_iter()
        .zip(values)
        {
            let mut counts = Totals::default();
            let input = u128::from(total) * 96 / 100;
            let read = input * u128::from(permille) / 1000;
            let index = p
                .sources
                .iter()
                .position(|r| r.name == source)
                .unwrap_or_else(|| {
                    p.sources.push(Breakdown {
                        name: source.into(),
                        totals: Totals::default(),
                    });
                    p.sources.len() - 1
                });
            for t in [&mut counts, &mut p.totals, &mut p.sources[index].totals] {
                t.records += records;
                *t.total.get_or_insert(0) += total;
                *t.estimated_usd.get_or_insert(0) += u128::from(cents) * UNITS_PER_USD / 100;
                t.cache_sample.records += records;
                t.cache_sample.input += input;
                t.cache_sample.read += read;
            }
            p.models.push(Breakdown {
                name: model.into(),
                totals: counts,
            });
        }
        p
    };
    let mut current = period(
        17,
        &[
            (2_980_500_000, 9750, 187620, 984),
            (742_800_000, 2860, 42204, 940),
            (553_700_000, 1890, 12266, 965),
            (289_000_000, 1234, 3859, 898),
            (95_029_757, 990, 0, 925),
        ],
    );
    let previous = period(
        10,
        &[
            (2_589_400_000, 8400, 163550, 976),
            (848_000_000, 2870, 48134, 947),
            (430_000_000, 1580, 9871, 935),
            (265_000_000, 1100, 3170, 857),
            (111_044_527, 774, 0, 930),
        ],
    );
    let sum = &mut current.totals;
    let input = u64::try_from(sum.cache_sample.input).unwrap();
    let read = u64::try_from(sum.cache_sample.read).unwrap();
    sum.input = Some(input);
    sum.cache_read = Some(read);
    sum.cache_write = Some(0);
    sum.fresh_input = Some(input - read);
    sum.output = Some(sum.total.unwrap() - input);
    let mut main = Main::new();
    let report = Report {
        totals: current.totals.clone(),
        fees: crate::domain::FeeDetails {
            reference_usd: current.totals.estimated_usd,
            ..Default::default()
        },
        comparison: Some(Box::new(PeriodComparison {
            current,
            previous,
            status: ComparisonStatus::Ready,
        })),
        ..Default::default()
    };
    main.apply_report(Query::default(), Box::new(report), Default::default());
    let sync = SyncStatus::Finished(SyncSummary::default());
    let checked = |tool, skipped| {
        Some(SourceSync {
            found: true,
            files: 1,
            compressed_files: 0,
            checked_at: 1,
            last_success_at: Some(1),
            paths: vec![],
            skipped: if tool == Source::OpenCode { skipped } else { 0 },
            io_errors: 0,
            conflicts: 0,
        })
    };
    let render = |n| crate::ui::comparison::report_view(&main, &sync, |t| checked(t, n));
    let ok = render(0);
    let partial = render(3);
    (main, ok, partial)
}

#[test]
fn empty_overview_retains_comparison_only_for_history_or_an_issue() {
    let app = app(680, 520);
    let mut data = app.get_data();
    data.summary = usage_summary(Some(&Totals::default()));
    data.hint.title = t::empty_range().into();
    data.hint.action = ReportAction::AllDates;
    app.set_data(data.clone());
    assert!(app.get_empty_report() && !app.get_show_comparison());
    data.comparison.records.baseline = "5".into();
    app.set_data(data.clone());
    assert!(app.get_show_comparison());
    data.comparison.records.baseline = "—".into();
    data.comparison.sync_issue = true;
    app.set_data(data.clone());
    assert!(app.get_show_comparison());
    data.comparison.sync_issue = false;
    data.summary.records = "1".into();
    app.set_data(data);
    assert!(!app.get_empty_report() && app.get_show_comparison());
}

#[test]
fn empty_analysis_returns_to_the_overview_date_filter_by_keyboard() {
    let app = app(680, 520);
    let mut data = app.get_data();
    data.analysis.open = true;
    let weak = app.as_weak();
    app.on_analysis_action(move |action| {
        assert_eq!(action, 2);
        let app = weak.unwrap();
        let mut data = app.get_data();
        data.analysis.open = false;
        app.set_data(data);
    });
    let calendar = Rc::new(Cell::new(false));
    let out = calendar.clone();
    app.on_custom_range(move || out.set(true));
    app.set_data(data);
    let w = app.window();
    capture_window(w, "analysis-no-rows");
    press(w, 340., 376.);
    w.take_snapshot().unwrap();
    assert!(!app.get_data().analysis.open);
    settings_key(w, Key::Return);
    assert!(calendar.get(), "the date selector should have focus");
}

#[test]
fn analysis_retry_is_next_to_the_error_or_the_retained_page() {
    let app = app(680, 520);
    let w = app.window();
    let mut data = app.get_data();
    data.analysis.open = true;
    data.analysis.failed = true;
    data.analysis.scope = "2026-12-21 · Codex CLI".into();
    data.analysis.sort = GroupSort::Cost;
    let calls = Rc::new(Cell::new(0));
    let out = calls.clone();
    app.on_analysis_action(move |action| out.set(action));
    app.set_data(data.clone());
    capture_window(w, "analysis-error");
    press(w, 340., 397.);
    assert_eq!(calls.replace(0), 7);
    data.analysis.rows = list(vec![AnalysisLine {
        title: "Synthetic session".into(),
        enabled: true,
        ..Default::default()
    }]);
    app.global::<Appearance>().set_english(true);
    app.set_data(data);
    capture_window(w, "analysis-stale");
    press(w, 80., 250.);
    assert_eq!(calls.get(), 0);
    press(w, 605., 492.);
    assert_eq!(calls.get(), 7);
    assert_eq!(app.get_data().analysis.sort, GroupSort::Cost);
}

#[test]
fn analysis_tabs_keep_card_header_and_footer_positions_at_each_scale() {
    let (main, comparison, _) = comparison_sample();
    let report = main.displayed_report().unwrap();
    let app = app(1000, 600);
    let w = app.window();
    let mut data = app.get_data();
    data.range_caption = "2026-12-17  —  2026-12-23".into();
    data.metric = Metric::Tokens;
    data.summary = usage_summary(Some(&report.totals));
    data.fees = fee_view(&main, &SyncStatus::Finished(Default::default()));
    assert_eq!(data.summary.records, comparison.records.card_value);
    assert_eq!(data.summary.spent, comparison.cost.card_value);
    assert_eq!(data.summary.cache_rate, comparison.cache.card_value);
    assert_eq!(data.fees.token_value, comparison.tokens.card_value);
    let current = &report.comparison.as_ref().unwrap().current;
    data.comparison = comparison;
    let browser = |directory: bool| {
        let titles = if directory {
            [
                r"C:\项目\LiteToken",
                r"D:\开发\桌面客户端",
                r"C:\项目\数据分析",
                r"D:\开发\工具箱",
                r"C:\项目\日志测试",
            ]
        } else {
            [
                "优化用量统计与增量同步",
                "调整主窗口与托盘",
                "核对缓存命中率",
                "分析来源和费用",
                "补充发布验证",
            ]
        };
        let rows = current
            .models
            .iter()
            .zip(titles)
            .map(|(model, title)| AnalysisLine {
                title: title.into(),
                description: format!(
                    "{} · {} 条",
                    model.name,
                    format_count(Some(model.totals.records))
                )
                .into(),
                first_seen: t::first_seen("2026-12-17 09:16").into(),
                last_date: "2026-12-23".into(),
                last_time: "17:56:24".into(),
                tokens: crate::ui::view::analysis_tokens(model.totals.total).into(),
                cost: usd(model.totals.estimated_usd).into(),
                share: (model.totals.total.unwrap_or(0) as f64
                    / current.totals.total.unwrap_or(1).max(1) as f64)
                    as f32,
                evidence: if directory {
                    "直接确认".into()
                } else {
                    Default::default()
                },
                enabled: true,
                ..Default::default()
            })
            .collect();
        AnalysisView {
            open: true,
            directory,
            scope: data.range_caption.clone(),
            summary: data.summary.clone(),
            token_value: data.fees.token_value.clone(),
            group_note: if directory {
                "5 个目录"
            } else {
                "5 个会话"
            }
            .into(),
            can_infer: directory,
            include_inferred: true,
            include_agents: true,
            review_button: "人工确认".into(),
            coverage: if directory {
                "直接确认 46.61亿 Token".into()
            } else {
                Default::default()
            },
            share: "100.0%".into(),
            share_note: "46.61亿 / 46.61亿".into(),
            page: "5 项".into(),
            rows: list(rows),
            ..Default::default()
        }
    };
    let sessions = browser(false);
    let folders = browser(true);
    data.analysis = sessions.clone();
    let weak = app.as_weak();
    app.on_analysis_action(move |code| {
        let app = weak.unwrap();
        let mut data = app.get_data();
        data.analysis = match code {
            3 => sessions.clone(),
            4 => folders.clone(),
            -6 => AnalysisView {
                sort: GroupSort::Recent,
                ..data.analysis
            },
            _ => panic!("unexpected action {code}"),
        };
        app.set_data(data);
    });
    app.set_data(data);
    for (factor, width, height) in [
        (1., 1000, 600),
        (1., 680, 520),
        (1.5, 1020, 780),
        (2., 2000, 1200),
    ] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: factor,
        });
        w.set_size(PhysicalSize::new(width, height));
        w.take_snapshot().unwrap();
        for (x, y, name) in [
            (52., 205., "sessions"),
            (107., 205., "folders"),
            (110., 68., "parts"),
            (167., 68., "compare"),
        ] {
            if name == "sessions" {
                press(w, 46., 68.);
                w.take_snapshot().unwrap();
            }
            press(w, x, y);
            w.dispatch_event(WindowEvent::PointerExited);
            let frame = w.take_snapshot().unwrap();
            if width == 1000 {
                capture_window(w, &format!("aligned-{name}"));
                if matches!(name, "sessions" | "folders") {
                    press(w, 680., 250.);
                    let first = w.take_snapshot().unwrap();
                    capture_window(w, &format!("first-{name}"));
                    settings_key(w, Key::Return);
                    let hidden = w.take_snapshot().unwrap();
                    assert!(
                        first.as_slice()[1000 * 286..1000 * 320]
                            != hidden.as_slice()[1000 * 286..1000 * 320]
                    );
                    settings_key(w, " ");
                    escape(w);
                    assert!(app.get_data().analysis.open);
                }
            }
            let pixel = |x: f32, y: f32| {
                frame.as_slice()[(y * factor) as usize * width as usize + (x * factor) as usize]
            };
            let canvas = pixel(2., 2.);
            let logical_width = width as f32 / factor;
            for index in 0..4 {
                let col = 36. + index as f32 * ((logical_width - 32. - 30.) / 4. + 10.);
                for y in [92., 180., 185., 225.] {
                    assert_eq!(pixel(col, y), canvas, "{name} {factor} {index} y={y}");
                }
                for y in [96., 175., 191., 218., 236.] {
                    assert_ne!(pixel(col, y), canvas, "{name} {factor} {index} y={y}");
                }
            }
            let h = height as f32 / factor;
            if name == "parts" {
                // Composition now uses the former explanatory footer for data.
                assert_ne!(pixel(43., h - 48.), canvas);
                assert_ne!(pixel(43., h - 18.), canvas);
            } else {
                assert_eq!(pixel(43., h - 48.), canvas, "{name} footer");
            }
            assert_ne!(pixel(43., h - 58.), canvas, "{name} body");
            assert_eq!(app.get_comparison_open(), name == "compare");
            assert_eq!(app.get_composition_open(), name == "parts");
            if name == "folders" || name == "sessions" {
                assert_eq!(app.get_data().analysis.directory, name == "folders");
                let recent = if logical_width < 800. { 423. } else { 684. };
                press(w, recent, 205.);
                assert_eq!(app.get_data().analysis.sort, GroupSort::Recent);
            }
        }
    }
}

#[test]
fn english_comparison_keeps_the_period_order_and_the_largest_change_visible() {
    Language::English.activate();
    let (main, comparison, _) = comparison_sample();
    assert_eq!(
        comparison.periods,
        "Current 12/17–12/23  ·  Previous 12/10–12/16"
    );
    let ui = app(1000, 600);
    ui.global::<Appearance>().set_english(true);
    let mut data = ui.get_data();
    data.metric = Metric::Tokens;
    data.sources = list(vec![t::all_tools().into()]);
    data.models = list(vec![t::all_models().into()]);
    data.summary = usage_summary(main.displayed_report().map(|r| &r.totals));
    data.comparison = comparison;
    ui.set_data(data.clone());
    capture_window(ui.window(), "comparison-model-en");
    data.by_model = false;
    ui.set_data(data);
    capture_window(ui.window(), "comparison-tool-en");
    ui.window().set_size(PhysicalSize::new(680, 520));
    capture_window(ui.window(), "comparison-tool-en-compact");
    press(ui.window(), 90., 308.);
    assert!(ui.get_comparison_open());
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_card_keeps_report_price_explanation_without_periods() {
    use crate::domain::{ComparisonStatus, PeriodComparison, Report};
    use crate::ui::comparison::report_view;
    let ui = app(1000, 600);
    let w = ui.window();
    let mut main = Main::new();
    main.range = Range::All;
    for (language, tag) in [
        (Language::SimplifiedChinese, "zh"),
        (Language::English, "en"),
    ] {
        language.activate();
        ui.global::<Appearance>()
            .set_english(language == Language::English);
        for (status, scope) in [
            (ComparisonStatus::NotApplicable, "all"),
            (ComparisonStatus::AmbiguousTime, "clock"),
        ] {
            let totals = Totals {
                records: 5,
                recorded_cost_records: 4,
                unestimated_records: 1,
                estimated_usd: Some(0),
                total: Some(500),
                cache_sample: crate::domain::CacheSample {
                    records: 5,
                    read: 100,
                    input: 500,
                },
                ..Default::default()
            };
            let mut data = ui.get_data();
            data.period = 3;
            data.metric = Metric::Cost;
            data.activity = t::checked_time("14:27").into();
            data.range_caption = "2026-12-21 – 2026-12-22".into();
            data.summary = usage_summary(Some(&totals));
            main.apply_report(
                Query::default(),
                Box::new(Report {
                    totals,
                    comparison: Some(Box::new(PeriodComparison {
                        status,
                        ..Default::default()
                    })),
                    ..Default::default()
                }),
                Default::default(),
            );
            data.comparison =
                report_view(&main, &SyncStatus::Finished(Default::default()), |_| None);
            assert_eq!(data.comparison.cost.card_unestimated, "1");
            assert!(data.comparison.cost.coverage.is_empty());
            ui.set_data(data.clone());
            w.set_size(PhysicalSize::new(1000, 600));
            w.take_snapshot().unwrap();
            press(w, 130., 580.);
            assert!(ui.get_comparison_open());
            w.dispatch_event(WindowEvent::PointerExited);
            for (width, height) in [(1000, 600), (680, 520)] {
                w.set_size(PhysicalSize::new(width, height));
                capture_window(w, &format!("price-{scope}-{tag}-{width}"));
                let with = w.take_snapshot().unwrap();
                let mut clean = data.clone();
                clean.comparison.cost.card_unestimated = Default::default();
                ui.set_data(clean);
                let without = w.take_snapshot().unwrap();
                // Only the cost card's previously empty subtitle changes.
                let stride = width as usize;
                let y = 139 * stride..174 * stride;
                assert!(with.as_slice()[y.clone()] != without.as_slice()[y]);
                assert!(with.as_slice()[180 * stride..] == without.as_slice()[180 * stride..]);
                ui.set_data(data.clone());
            }
            escape(w);
        }
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_titles_fit_between_the_short_and_full_widths() {
    // Compare the glyphs up to the gap before the selectors. Every width
    // must render one of the two complete labels, never a clipped prefix.
    fn title(w: &slint::Window) -> Vec<u32> {
        let frame = w.take_snapshot().unwrap();
        let mut result = Vec::new();
        for x in 28..164 {
            let column = (194..216).fold(0u32, |bits, y| {
                let pixel = frame.as_slice()[y * frame.width() as usize + x];
                (bits << 1) | u32::from(pixel.r < 160)
            });
            result.push(column);
            if result.ends_with(&[0; 8]) {
                break;
            }
        }
        result
    }
    let ui = app(1000, 600);
    let w = ui.window();
    for (language, tag) in [
        (Language::English, "en"),
        (Language::SimplifiedChinese, "zh"),
    ] {
        language.activate();
        ui.global::<Appearance>()
            .set_english(language == Language::English);
        let (main, _, partial) = comparison_sample();
        for (metric, kind) in [
            (Metric::Cache, "rate"),
            (Metric::Cost, "cost"),
            (Metric::Records, "records"),
            (Metric::Tokens, "tokens"),
        ] {
            let mut data = ui.get_data();
            data.metric = metric;
            data.activity = t::checked_time("14:32").into();
            data.summary = usage_summary(main.displayed_report().map(|r| &r.totals));
            data.range_caption = "2026-12-17 – 2026-12-23".into();
            data.comparison = partial.clone();
            ui.set_data(data);
            w.set_size(PhysicalSize::new(1000, 600));
            w.take_snapshot().unwrap();
            press(w, 130., 580.);
            assert!(ui.get_comparison_open());
            w.dispatch_event(WindowEvent::PointerExited);
            let wide = title(w);
            capture_window(w, &format!("title-{tag}-{kind}-1000"));
            w.set_size(PhysicalSize::new(680, 520));
            let narrow = title(w);
            capture_window(w, &format!("title-{tag}-{kind}-680"));
            assert!(wide.len() > narrow.len(), "{tag} {kind}");
            for width in [820, 840, 842, 850, 860, 880, 900, 920, 940] {
                w.set_size(PhysicalSize::new(width, 520));
                let actual = title(w);
                capture_window(w, &format!("title-{tag}-{kind}-{width}"));
                assert!(
                    actual == wide || actual == narrow,
                    "{tag} {kind} {width}, glyph widths = {} / {} / {}",
                    narrow.len(),
                    actual.len(),
                    wide.len()
                );
            }
            escape(w);
        }
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_cards_keep_checked_deltas_when_only_source_skips_are_present() {
    use slint::Model;
    let (_, ok, partial) = comparison_sample();
    assert!(ok.partial.is_empty());
    assert!(partial.partial.contains("OpenCode") && partial.partial.contains("跳过 3 条"));
    assert!(!partial.sync_issue);
    assert_eq!(partial.tokens.summary, ok.tokens.summary);
    assert_eq!(partial.tokens.net, "+417,585,230");
    assert_eq!(partial.periods, "本期 12/17–12/23  ·  上期 12/10–12/16");
    assert_eq!(partial.tokens.card_value, "46.61亿");
    assert_eq!(partial.tokens.card_baseline, "42.43亿");
    assert_eq!(partial.tokens.relative, "+9.84%");
    assert_eq!(partial.records.relative, "+13.58%");
    assert_eq!(partial.tokens.models.row_count(), 5);
    assert_eq!(partial.tokens.sources.row_count(), 4);
    assert_eq!(partial.tokens.models.row_data(0).unwrap().magnitude, 1.);
    assert!(partial.cache.relative.ends_with("个百分点"));
    assert_eq!(partial.cost.net, "+$212.24");
    let app = app(1000, 600);
    let w = app.window();
    let mut data = app.get_data();
    data.range_caption = "2026-12-17  —  2026-12-23".into();
    data.metric = Metric::Tokens;
    data.comparison = ok;
    app.set_data(data.clone());
    w.take_snapshot().unwrap();
    press(w, 100., 580.);
    capture_window(w, "cards");
    press(w, 350., 69.);
    capture_window(w, "cards-periods");
    escape(w);
    assert!(
        app.get_comparison_open(),
        "Esc closes only the aligned periods"
    );
    w.take_snapshot().unwrap();
    settings_key(w, Key::Return);
    let reopened = w.take_snapshot().unwrap();
    escape(w);
    assert!(app.get_comparison_open());
    assert!(reopened.as_slice() != w.take_snapshot().unwrap().as_slice());
    settings_key(w, " ");
    escape(w);
    assert!(app.get_comparison_open());
    for (x, name) in [
        (365., "cards-cost"),
        (620., "cards-records"),
        (869., "cards-cache"),
        (125., "cards-token"),
    ] {
        press(w, x, 164.);
        capture_window(w, name);
    }
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    app.on_select_sync_tool(move |n| out.set(n));
    data.comparison = partial;
    app.set_data(data);
    capture_window(w, "cards-partial");
    press(w, 865., 572.);
    assert_eq!(selected.get(), 2);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "cards-narrow");
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(1000, 600));
    capture_window(w, "cards-dark");
}

#[test]
fn comparison_shortcut_reuses_the_overview_and_restores_the_drilled_group() {
    let app = app(1000, 600);
    hook_analysis_navigation(&app);
    let w = app.window();
    let mut data = app.get_data();
    data.metric = Metric::Cost;
    data.by_model = false;
    let change = |key: &str, name: &str, old: &str, new: &str, delta: &str| ChangeItem {
        key: key.into(),
        title: name.into(),
        previous: old.into(),
        current: new.into(),
        change: delta.into(),
        brief: delta.into(),
        increase: delta.starts_with('+'),
        can_browse: true,
        ..Default::default()
    };
    data.comparison = ChangeView {
        scope: Default::default(),
        previous: "2026-12-08 00:00  –  2026-12-14 14:32".into(),
        current: "2026-12-15 00:00  –  2026-12-21 14:32".into(),
        cost: ChangeMetric {
            value: "$12.80".into(),
            baseline: "$10.00".into(),
            summary: "+$2.80  ·  +28.0%".into(),
            sources: list(vec![
                change("codex", "Codex CLI", "$4.00", "$8.20", "+$4.20"),
                change("claude", "Claude Code", "$4.00", "$2.10", "−$1.90"),
                change("gemini", "Gemini CLI", "$2.00", "$2.50", "+$0.50"),
            ]),
            models: list(vec![
                change("gpt-5.4", "gpt-5.4", "$4.00", "$8.20", "+$4.20"),
                change(
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6",
                    "$4.00",
                    "$2.10",
                    "−$1.90",
                ),
                change("gemini-3-pro", "gemini-3-pro", "$2.00", "$2.50", "+$0.50"),
            ]),
            ..Default::default()
        },
        tokens: ChangeMetric {
            value: "1,248,000".into(),
            baseline: "1,040,000".into(),
            summary: "+20.8万  ·  +20.0%".into(),
            models: list(vec![change(
                "gpt-5.4",
                "gpt-5.4",
                "1,040,000",
                "1,248,000",
                "+208,000",
            )]),
            ..Default::default()
        },
        ..Default::default()
    };
    app.set_data(data);
    let selected = Rc::new(Cell::new(None));
    let out = selected.clone();
    let weak = app.as_weak();
    app.on_browse_change(move |model, key, cost| {
        out.set(Some((model, key.to_string(), cost)));
        let app = weak.unwrap();
        let mut data = app.get_data();
        data.analysis = AnalysisView {
            open: true,
            filtered: true,
            scope: "近 7 天 · Codex CLI".into(),
            ..Default::default()
        };
        app.set_data(data);
    });
    w.take_snapshot().unwrap();
    press(w, 402., 580.);
    capture_window(w, "comparison-default");
    assert!(app.get_comparison_open());
    assert!(
        !app.get_data().analysis.open,
        "summary must not request session data"
    );
    press(w, 148., 253.);
    capture_window(w, "comparison-tool-expanded");
    for keyboard in [false, true] {
        press(w, 484., 354.);
        w.take_snapshot().unwrap();
        assert_eq!(selected.take(), Some((false, "codex".into(), true)));
        assert!(app.get_data().analysis.filtered && !app.get_comparison_open());
        if keyboard {
            escape(w);
        } else {
            press(w, 105., 205.);
            w.take_snapshot().unwrap();
            assert!(app.get_data().analysis.directory);
            press(w, 60., 68.);
        }
        w.take_snapshot().unwrap();
        assert!(app.get_comparison_open() && !app.get_data().analysis.open);
    }
    // A refresh changes the order. The expanded action must still belong to Codex.
    let mut refreshed = app.get_data();
    refreshed.comparison.cost.sources = list(vec![
        change("claude", "Claude Code", "$2.00", "$7.20", "+$5.20"),
        change("codex", "Codex CLI", "$6.00", "$3.50", "−$2.50"),
        change("gemini", "Gemini CLI", "$2.00", "$2.10", "+$0.10"),
    ]);
    app.set_data(refreshed);
    capture_window(w, "comparison-reordered");
    press(w, 484., 398.);
    w.take_snapshot().unwrap();
    assert_eq!(selected.take(), Some((false, "codex".into(), true)));
    escape(w);
    w.take_snapshot().unwrap();
    press(w, 143., 205.); // Models
    press(w, 130., 165.); // Token card
    w.take_snapshot().unwrap();
    press(w, 148., 253.);
    w.take_snapshot().unwrap();
    press(w, 484., 354.);
    w.take_snapshot().unwrap();
    assert_eq!(selected.take(), Some((true, "gpt-5.4".into(), false)));
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    assert_eq!(app.get_data().metric, Metric::Cost);
    assert!(!app.get_data().by_model);
    // On the report-only route the user can switch sections before a browser exists.
    press(w, 108., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_composition_open() && !app.get_data().analysis.open);
    press(w, 46., 68.);
    w.take_snapshot().unwrap();
    press(w, 106., 205.);
    w.take_snapshot().unwrap();
    assert!(app.get_data().analysis.open && app.get_data().analysis.directory);
    press(w, 165., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "comparison-narrow");
    press(w, 100., 251.);
    capture_window(w, "comparison-narrow-expanded");
    press(w, 340., 345.);
    w.take_snapshot().unwrap();
    assert_eq!(selected.take(), Some((true, "gpt-5.4".into(), false)));
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_data().analysis.open && !app.get_comparison_open());
}

#[test]
fn missing_period_has_one_reason_and_yields_to_source_errors() {
    use crate::domain::{ComparisonPeriod, ComparisonStatus, PeriodComparison, Report};
    use crate::ui::comparison::report_view;

    let app = app(680, 520);
    let w = app.window();
    let mut main = Main::new();
    let sync = SyncStatus::Finished(Default::default());
    let period = |day| {
        let start = NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        ComparisonPeriod {
            start,
            end: start + chrono::Days::new(7),
            ..Default::default()
        }
    };
    for (status, language, expected, name) in [
        (
            ComparisonStatus::NoPrevious,
            Language::SimplifiedChinese,
            "上期 · 暂无记录",
            "prior",
        ),
        (
            ComparisonStatus::NoCurrent,
            Language::English,
            "Current · No records",
            "current",
        ),
    ] {
        language.activate();
        app.global::<Appearance>()
            .set_english(language == Language::English);
        main.apply_report(
            Query::default(),
            Box::new(Report {
                comparison: Some(Box::new(PeriodComparison {
                    status,
                    previous: period(8),
                    current: period(15),
                })),
                ..Default::default()
            }),
            Default::default(),
        );
        let mut data = app.get_data();
        data.summary = usage_summary(Some(&Totals::default()));
        data.sources = list(vec![t::all_tools().into()]);
        data.models = list(vec![t::all_models().into()]);
        data.comparison = report_view(&main, &sync, |_| None);
        assert!(data.comparison.tokens.summary.is_empty());
        assert_eq!(data.comparison.tokens.reason, expected);
        app.set_data(data.clone());
        capture_window(w, &format!("empty-period-{name}"));
        press(w, 600., 308.);
        assert!(app.get_comparison_open());
        escape(w);
        let failure = report_view(&main, &SyncStatus::ConfigError, |_| None);
        assert!(failure.sync_issue);
        assert_eq!(failure.tokens.reason, t::settings_error());
        assert!(failure.tokens.summary.is_empty());
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_remedies_keep_the_original_comparison_available() {
    let app = app(1120, 664);
    let w = app.window();
    let regular = w.take_snapshot().unwrap();
    let mut data = app.get_data();
    data.status = "最近检查 12-21 14:32 · 跳过 53 条".into();
    data.comparison.sync_issue = true;
    data.comparison.sync_tool = 2;
    data.comparison.tokens = ChangeMetric {
        summary: "暂无法比较".into(),
        reason: "OpenCode · 同步跳过 53 条".into(),
        ..Default::default()
    };
    let opened = Rc::new(Cell::new(false));
    let out = opened.clone();
    app.on_sync_details(move || out.set(true));
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    app.on_select_sync_tool(move |i| out.set(i));
    app.set_data(data.clone());
    capture_window(w, "sync-issue");
    let issue = w.take_snapshot().unwrap();
    let toolbar = 48 * issue.width() as usize;
    assert!(regular.as_slice()[..toolbar] == issue.as_slice()[..toolbar]);
    press(w, 955., 24.);
    assert!(opened.get() && selected.get() == 2);
    assert!(!app.get_comparison_open());
    press(w, 837., 632.);
    assert!(app.get_comparison_open());
    capture_window(w, "comparison-sync-issue");
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_comparison_open());
}

#[test]
fn only_the_active_overview_metric_uses_the_selection_color() {
    let app = app(1000, 600);
    let mut data = app.get_data();
    let samples = [(354, 100), (633, 100), (70, 100), (864, 100)];
    for dark in [false, true] {
        app.global::<Appearance>().set_dark(dark);
        for palette in 0..3 {
            app.global::<Appearance>().set_palette_index(palette);
            let fill = app.global::<Appearance>().get_selection();
            for (active, metric) in [Metric::Cost, Metric::Records, Metric::Tokens, Metric::Cache]
                .into_iter()
                .enumerate()
            {
                data.metric = metric;
                app.set_data(data.clone());
                let frame = app.window().take_snapshot().unwrap();
                for (i, (x, y)) in samples.into_iter().enumerate() {
                    let pixel = frame.as_slice()[y * 1000 + x];
                    assert_eq!(
                        (pixel.r, pixel.g, pixel.b) == (fill.red(), fill.green(), fill.blue()),
                        i == active
                    );
                }
            }
        }
    }
}

#[test]
fn overview_filters_still_open_and_accept_keyboard_selection() {
    let app = app(1120, 664);
    let w = app.window();
    let mut data = app.get_data();
    data.sources = list(vec!["全部工具".into(), "OpenCode".into()]);
    data.models = list(vec!["全部模型".into(), "gpt-5.4".into()]);
    app.set_data(data);
    let selection = Rc::new(Cell::new(-1));
    let out = selection.clone();
    app.on_select_source(move |index| out.set(index));
    let out = selection.clone();
    app.on_select_model(move |index| out.set(10 + index));
    for (x, expected) in [(825., 1), (1060., 11)] {
        w.take_snapshot().unwrap();
        press(w, x, 68.);
        w.take_snapshot().unwrap();
        let text: SharedString = Key::DownArrow.into();
        w.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        w.dispatch_event(WindowEvent::KeyReleased { text });
        assert_eq!(selection.replace(-1), expected);
        escape(w);
    }
}

fn large_summary() -> UsageSummary {
    UsageSummary {
        total: "244.2".into(),
        total_unit: "亿".into(),
        records: "98,124".into(),
        average_cost: "$0.158".into(),
        average_tokens: "24.9万".into(),
        cache_records: "95,400".into(),
        cache_rate: "96.9%".into(),
        spent: "$15,482.16".into(),
        incomplete: false,
        input: "7.5亿".into(),
        output: "6430.0万".into(),
        cache_read: "235.9亿".into(),
        cache_write: "1170.0万".into(),
        unestimated: Default::default(),
    }
}

#[test]
fn overview_actions_and_chart_remain_reachable_across_scales() {
    let app = app(1120, 664);
    let w = app.window();
    let mut data = app.get_data();
    data.summary = large_summary();
    data.unit = "亿 Token".into();
    data.peak_label = "52.0亿".into();
    data.initial_index = 3;
    data.axis_labels = list(["52", "39", "26", "13", "0"].map(Into::into).to_vec());
    data.bars = list(
        [274, 326, 485, 520, 232, 460, 145]
            .into_iter()
            .enumerate()
            .map(|(index, n)| {
                let date = NaiveDate::from_ymd_opt(2026, 12, 15 + index as u32).unwrap();
                PlotBar {
                    present: true,
                    unavailable: false,
                    selected: n == 520,
                    label: period_label(date, GroupBy::Day).into(),
                    detail: format!("{date} · {:.1}亿 Token", n as f32 / 10.).into(),
                    interval: date.to_string().into(),
                    amount: format_count(Some(n as u64 * 10_000_000)).into(),
                    ratio: n as f32 / 520.,
                    start_day: date.num_days_from_ce(),
                    end_day: date.num_days_from_ce(),
                }
            })
            .collect(),
    );
    app.set_data(data.clone());
    let action = Rc::new(Cell::new(-1));
    let out = action.clone();
    app.on_select_range(move |i| out.set(i));
    let out = action.clone();
    app.on_custom_range(move || out.set(4));
    let out = action.clone();
    app.on_select_group(move |i| out.set(5 + i));
    let out = action.clone();
    app.on_select_calendar(move |calendar| out.set(if calendar { 9 } else { 8 }));
    let out = action.clone();
    app.on_select_ranking(move |model| out.set(if model { 10 } else { 11 }));
    let out = action.clone();
    app.on_sync_now(move || out.set(12));
    let out = action.clone();
    app.on_settings(move |page| {
        assert_eq!(page, SettingsPage::General);
        out.set(13)
    });
    let out = action.clone();
    app.on_select_metric(move |metric| {
        out.set(match metric {
            Metric::Cost => 21,
            Metric::Records => 22,
            Metric::Tokens => 23,
            Metric::Cache => 24,
        });
    });
    let out = action.clone();
    app.on_drill_usage(move |a, b| {
        assert_eq!(a, b);
        out.set(NaiveDate::from_num_days_from_ce_opt(a).unwrap().day() as i32);
    });
    let out = action.clone();
    app.on_pin_rank(move |a, b, hour| {
        assert_eq!(a, b);
        assert_eq!(hour, -1);
        out.set(NaiveDate::from_num_days_from_ce_opt(a).unwrap().day() as i32);
    });
    let check = |x, y, expected| {
        press(w, x, y);
        assert_eq!(action.replace(-1), expected, "coordinate {x},{y}");
    };
    for (scale_factor, width, height, name) in [
        (1., 1120, 664, "overview-hover"),
        (1.5, 1680, 996, "overview-150"),
        (2., 2240, 1328, "overview-200"),
    ] {
        // The chart combo should follow a new report at every scale.
        data.status = name.into();
        app.set_data(data.clone());
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        w.set_size(PhysicalSize::new(width, height));
        w.take_snapshot().unwrap();
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(387., 355.),
        });
        capture_window(w, name);
        check(387., 355., 18);
        check(620., 595., 18);
        for (x, y, expected) in [
            (422., 132., 21),
            (725., 132., 22),
            (108., 132., 23),
            (982., 132., 24),
        ] {
            check(x, y, expected);
        }
        for (i, x) in [49., 116., 181., 246.].into_iter().enumerate() {
            check(x, 68., i as i32);
        }
        // Both the calendar icon and range text open the same editor.
        check(308., 68., 4);
        check(396., 68., 4);
        press(w, 633., 218.);
        w.take_snapshot().unwrap();
        for expected in [6, 7, 9] {
            settings_key(w, Key::DownArrow);
            assert_eq!(action.replace(-1), expected);
        }
        settings_key(w, Key::UpArrow);
        assert_eq!(action.replace(-1), 7);
        escape(w);
        check(738., 220., 10);
        check(790., 220., 11);
        check(872., 25., 12);
        check(1070., 24., 13);
        assert!(!app.get_editor_open());
    }
    data.busy = true;
    data.pending = true;
    app.set_data(data);
    w.take_snapshot().unwrap();
    check(872., 25., -1);
    check(387., 355., -1);
    check(620., 595., -1);
}

#[test]
fn grain_has_a_stable_frame_and_a_distinct_keyboard_focus_ring() {
    let app = app(1000, 600);
    let w = app.window();
    let frame = || {
        let image = w.take_snapshot().unwrap();
        let pixels = image.as_slice();
        let accent = app.global::<Appearance>().get_accent();
        let marked = |x: usize, y: usize| {
            let p = pixels[y * image.width() as usize + x];
            (p.r, p.g, p.b) == (accent.red(), accent.green(), accent.blue())
        };
        // Top edges of the grain selector, its focus ring and the tool filter.
        (marked(550, 206), marked(550, 203), marked(710, 52))
    };
    let plain = (true, false, false);
    capture_window(w, "grain-initial");
    assert_eq!(frame(), plain);
    press(w, 550., 220.);
    w.take_snapshot().unwrap();
    escape(w);
    w.dispatch_event(WindowEvent::PointerExited);
    capture_window(w, "grain-after-click");
    assert_eq!(frame(), plain);

    for _ in 0..24 {
        settings_key(w, Key::Tab);
        if frame().1 {
            break;
        }
    }
    assert_eq!(frame(), (true, true, false));
    capture_window(w, "grain-keyboard");
    let weak = app.as_weak();
    app.on_select_group(move |group| {
        let app = weak.unwrap();
        app.set_data(OverviewData {
            group,
            ..app.get_data()
        });
    });
    settings_key(w, Key::DownArrow);
    assert_eq!(app.get_data().group, 1);
    assert_eq!(frame(), (true, true, false));
    settings_key(w, Key::Tab);
    assert_eq!(frame(), plain);
    capture_window(w, "grain-week");
    app.global::<Appearance>().set_dark(true);
    assert_eq!(frame(), plain);
}

#[test]
fn a_taller_split_overview_does_not_reduce_ranking_capacity() {
    let app = app(1000, 520);
    for width in [760, 1000] {
        let mut previous = RankingCapacity::default();
        for height in 520..=780 {
            app.window().set_size(PhysicalSize::new(width, height));
            let current = app.get_rank_capacity();
            assert!(
                current.with_pager >= previous.with_pager,
                "paged at {width} x {height}"
            );
            assert!(
                current.without_pager >= previous.without_pager,
                "unpaged at {width} x {height}"
            );
            if (width, height) == (1000, 600) {
                assert_eq!((current.with_pager, current.without_pager), (4, 5));
            }
            previous = current;
        }
        assert!(previous.without_pager >= 6);
    }
}

#[test]
fn compact_overview_centers_the_footer_and_exports_from_data_settings() {
    let app = app(1000, 600);
    let w = app.window();
    assert_eq!(
        (app.get_initial_width(), app.get_initial_height()),
        (1000, 600)
    );
    let mut data = app.get_data();
    data.comparison.tokens.reason = "暂无法比较".into();
    data.summary = large_summary();
    data.fees.review_enabled = true;
    app.set_data(data);
    let loaded = Rc::new(Cell::new(0));
    let counter = loaded.clone();
    app.on_load_data(move || counter.set(counter.get() + 1));
    let command = Rc::new(Cell::new(None));
    let out = command.clone();
    app.on_data_action(move |kind| out.set(Some(kind)));
    for (factor, width, height) in [
        (1., 1000, 600),
        (1.5, 1500, 900),
        (2., 2000, 1200),
        (1., 1440, 960),
    ] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: factor,
        });
        w.set_size(PhysicalSize::new(width, height));
        let image = w.take_snapshot().unwrap();
        let band = (40. * factor) as usize;
        let rows: Vec<_> = image
            .as_slice()
            .chunks_exact(width as usize)
            .skip(height as usize - band)
            .enumerate()
            .filter_map(|(row, pixels)| {
                pixels
                    .iter()
                    .take((220. * factor) as usize)
                    .any(|p| p.r < 170)
                    .then_some(row)
            })
            .collect();
        let top = *rows.first().expect("footer text");
        let bottom = band - rows.last().unwrap() - 1;
        assert!(
            top.abs_diff(bottom) <= (3. * factor) as usize,
            "footer at {width} x {height}: {top} / {bottom}"
        );
    }
    w.set_size(PhysicalSize::new(1000, 600));
    w.take_snapshot().unwrap();
    assert_eq!(loaded.get(), 0);
    press(w, 950., 24.);
    w.take_snapshot().unwrap();
    assert_eq!(app.get_settings_page(), SettingsPage::General);
    assert_eq!(loaded.get(), 0);
    press(w, 88., 127.);
    w.take_snapshot().unwrap();
    assert!(app.get_data_settings_open());
    assert_eq!(loaded.get(), 1);
    // An unavailable query must not launch either export.
    press(w, 300., 548.);
    press(w, 480., 548.);
    assert_eq!(command.get(), None);
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "2026-12-17 — 2026-12-23".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: Default::default(),
        details: Default::default(),
        shared_scope: true,
        ..Default::default()
    });
    capture_window(w, "export-default");
    press(w, 300., 548.);
    assert_eq!(command.take(), Some(DataAction::ExportSummary));
    press(w, 480., 548.);
    assert_eq!(command.take(), Some(DataAction::ExportDetails));
    app.set_file_data(DataView {
        busy: true,
        ..app.get_file_data()
    });
    capture_window(w, "data-busy");
    press(w, 300., 548.);
    press(w, 480., 548.);
    press(w, 694., 548.);
    press(w, 880., 548.);
    assert_eq!(command.get(), None);
    app.set_file_data(DataView {
        busy: false,
        error: true,
        message: "无法写入 CSV，请检查目录权限和磁盘空间。".into(),
        details_status: ExportStatus::Failed,
        details: Default::default(),
        shared_scope: false,
        ..app.get_file_data()
    });
    capture_window(w, "data-export-error");
    press(w, 480., 548.);
    assert_eq!(command.take(), None);
    press(w, 300., 548.);
    assert_eq!(command.take(), Some(DataAction::ExportSummary));
    escape(w);
    assert!(!app.get_editor_open() && !app.get_data_settings_open());
}

#[test]
fn narrow_cards_keep_comparison_and_metric_targets_separate() {
    let app = app(680, 520);
    let window = app.window();
    let mut data = app.get_data();
    data.summary = large_summary();
    data.metric = Metric::Cost;
    data.plot_empty = "".into();
    data.comparison.cost.reason = "暂无法比较".into();
    app.set_data(data);
    let selected = Rc::new(Cell::new(None));
    let out = selected.clone();
    app.on_select_metric(move |metric| out.set(Some(metric)));
    capture_window(window, "dashboard-narrow-long");
    for (x, y, expected) in [
        (475., 165., Some(Metric::Cost)),
        (74., 248., Some(Metric::Records)),
        (74., 151., Some(Metric::Tokens)),
        (475., 250., Some(Metric::Cache)),
    ] {
        press(window, x, y);
        assert_eq!(selected.take(), expected);
    }
    press(window, 604., 308.);
    assert_eq!(selected.get(), None);
    assert!(app.get_comparison_open());
}

#[test]
fn trend_inspection_returns_to_the_peak_on_exit_or_escape() {
    let app = app(1120, 664);
    let w = app.window();
    let mut data = app.get_data();
    data.hourly = true;
    data.has_hours = true;
    data.initial_index = 11;
    data.peak_label = "150".into();
    data.bars = list(
        (0..24)
            .map(|hour| PlotBar {
                present: matches!(hour, 11 | 14),
                selected: hour == 11,
                interval: hour_label(hour).into(),
                amount: if hour == 11 { "150" } else { "70" }.into(),
                detail: hour_label(hour).into(),
                ratio: if hour == 11 { 1. } else { 0.5 },
                ..Default::default()
            })
            .collect(),
    );
    app.set_data(data);
    let drilled = Rc::new(Cell::new(-1));
    let result = drilled.clone();
    app.on_drill_hour(move |hour| result.set(hour));
    let move_to = |x, y| {
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x, y),
        });
        w.take_snapshot().unwrap()
    };
    let check_peak = || {
        w.take_snapshot().unwrap();
        press(w, 620., 591.);
        assert_eq!(drilled.replace(-1), 11);
    };
    let initial = w.take_snapshot().unwrap();
    let inspected = move_to(447., 370.);
    assert!(initial.as_bytes() != inspected.as_bytes());
    escape(w);
    // Even while the cursor stays on that column, clear its highlight and tip.
    assert!(initial.as_bytes() == w.take_snapshot().unwrap().as_bytes());
    check_peak();
    for (x, y) in [(250., 360.), (480., 128.), (999., 340.)] {
        move_to(447., 370.);
        move_to(x, y);
        check_peak();
    }
    move_to(447., 370.);
    move_to(447., 518.);
    move_to(620., 591.);
    w.dispatch_event(WindowEvent::PointerExited);
    check_peak();
    move_to(447., 370.);
    app.invoke_settings(SettingsPage::Data);
    w.take_snapshot().unwrap();
    escape(w);
    assert!(!app.get_editor_open());
}

fn escape(window: &slint::Window) {
    let text: SharedString = Key::Escape.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn details() -> UsageDetailsView {
    let rows = (0..12)
        .map(|i| {
            let (model, tool, price, basis) = [
                ("gpt-5.4", "Codex CLI", "$0.0148", "估算"),
                ("claude-sonnet-4-6", "Claude Code", "$0.0182", "估算"),
                ("gemini-3-pro", "Gemini CLI", "$0.0122", "估算"),
                ("custom-model", "OpenCode", "$0.0000", "估算"),
                ("deepseek-v3.2", "OpenCode", "$0.0091", "日志金额"),
                ("codex-auto-review", "Codex CLI", "$0.0000", "估算"),
            ][i % 6];
            UsageDetailView {
                date: "2026-12-21".into(),
                time: format!("14:{:02}:38", 52 - i * 4).into(),
                tool: tool.into(),
                model: model.into(),
                session: if tool == "OpenCode" {
                    "测试项目 · 修复增量导入".into()
                } else {
                    Default::default()
                },
                total: format!("{},200", 9 - i % 6).into(),
                cost: price.into(),
                cost_source: basis.into(),
                counts: RecordCounts {
                    input: "1,200".into(),
                    output: "800".into(),
                    cache_read: format!("{},000", 7 - i % 6).into(),
                    cache_write: "200".into(),
                },
            }
        })
        .collect();
    UsageDetailsView {
        open: true,
        scope: "2026-12-21".into(),
        has_period: true,
        has_sessions: true,
        filters: Default::default(),
        rows: list(rows),
        can_next: true,
        page: "第 1 页".into(),
        ..Default::default()
    }
}

#[test]
fn refresh_messages_stay_out_of_the_table_and_only_appear_once() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut data = ui.get_data();
    data.analysis.open = true;
    ui.set_data(data.clone());
    let empty = w.take_snapshot().unwrap();
    data.analysis.refreshing = true;
    ui.set_data(data.clone());
    let refreshing = w.take_snapshot().unwrap();
    capture_window(w, "analysis-refresh");
    let body = 1000 * 232..1000 * 500;
    let bottom = 1000 * 500;
    assert!(empty.as_slice()[body.clone()] != refreshing.as_slice()[body]);
    assert!(empty.as_slice()[bottom..] == refreshing.as_slice()[bottom..]);

    data.analysis.refreshing = false;
    data.analysis.rows = list(vec![AnalysisLine {
        title: "测试会话".into(),
        ..Default::default()
    }]);
    data.analysis.page = "第 1 / 3 页  ·  30 项".into();
    data.analysis.share_note = "46.61亿 / 46.61亿".into();
    data.analysis.can_next = true;
    data.analysis.notice = "".into();
    ui.set_data(data.clone());
    let before = w.take_snapshot().unwrap();
    data.analysis.notice = "范围、用量或计价已更新，返回首页。".into();
    ui.set_data(data);
    let after = w.take_snapshot().unwrap();
    let footer = 1000 * 556;
    assert!(before.as_slice()[..footer] == after.as_slice()[..footer]);
    assert!(before.as_slice()[footer..] != after.as_slice()[footer..]);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "analysis-notice-narrow");
    let mut data = ui.get_data();
    data.analysis.reviewing = true;
    data.analysis.deciding = true;
    data.analysis.notice = "".into();
    ui.set_data(data.clone());
    let deciding = w.take_snapshot().unwrap();
    data.analysis.notice = "保存失败，请稍后重试。".into();
    ui.set_data(data);
    let failed = w.take_snapshot().unwrap();
    let banner = 680 * 448..680 * 475;
    assert!(deciding.as_slice()[banner.clone()] != failed.as_slice()[banner]);
    assert!(deciding.as_slice()[680 * 476..] == failed.as_slice()[680 * 476..]);
}

#[test]
fn detail_footer_waits_for_a_result_but_keeps_a_completed_empty_summary() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut report = ui.get_data();
    report.busy = true;
    ui.set_data(report.clone());
    let opened = Rc::new(Cell::new(false));
    let out = opened.clone();
    ui.on_retry_usage_summary(move || out.set(true));
    let mut page = details();
    page.rows = Default::default();
    page.can_next = false;
    page.pending = true;
    page.notice = "用量正在变化，同步完成后会刷新首页。".into();
    ui.set_usage_details(page.clone());
    let footer_visible = || {
        let frame = w.take_snapshot().unwrap();
        let pixels = frame.as_slice();
        let start = ((frame.height() - 44) * frame.width()) as usize;
        pixels[start..].iter().any(|p| *p != pixels[start])
    };
    capture_window(w, "detail-waiting-for-sync");
    assert!(!footer_visible());
    press(w, 914., 140.);
    assert!(!opened.get());

    page.pending = false;
    page.notice = "".into();
    report.pending = true;
    ui.set_data(report.clone());
    ui.set_usage_details(page);
    assert!(!footer_visible());
    report.pending = false;
    ui.set_data(report);
    assert!(footer_visible());
    press(w, 914., 140.);
    assert!(!opened.get());

    // Paging can keep the previous rows on screen while the next page loads.
    let mut next = details();
    next.pending = true;
    ui.set_usage_details(next);
    assert!(footer_visible());
    press(w, 914., 140.);
    assert!(!opened.get());
}

#[test]
fn page_count_is_hidden_only_for_a_matching_ready_single_page() {
    let app = app(680, 520);
    let w = app.window();
    let mut d = details();
    d.can_next = false;
    d.has_period = false;
    d.summary.records = "12".into();
    d.summary.tokens = "1,234".into();
    d.summary_covers_page = true;
    let has_count = |page: &UsageDetailsView| {
        app.set_usage_details(page.clone());
        let frame = w.take_snapshot().unwrap();
        frame.as_slice().as_chunks::<680>().0[481..504]
            .iter()
            .any(|row| row[16..165].iter().any(|p| *p != row[0]))
    };
    assert!(!has_count(&d));
    capture_window(w, "details-one-page");
    d.summary.pending = true;
    assert!(has_count(&d));
    d.summary.pending = false;
    d.summary.failed = true;
    assert!(has_count(&d));
    d.summary.failed = false;
    d.can_next = true;
    assert!(has_count(&d));
    d.can_next = false;
    d.summary_covers_page = false;
    d.summary.records = "13".into();
    assert!(has_count(&d));
}

#[test]
fn english_detail_counts_and_both_page_actions_fit_a_narrow_footer() {
    let app = app(680, 520);
    let w = app.window();
    app.global::<Appearance>().set_english(true);
    Language::English.activate();
    let step = Rc::new(Cell::new(0));
    let out = step.clone();
    app.on_usage_page_step(move |direction| out.set(direction));
    let mut page = details();
    page.can_previous = true;
    page.page = t::page_number(2).into();
    page.filters = t::all_tools().into();
    for count in [1, 2] {
        page.rows = list(vec![UsageDetailView::default(); count]);
        app.set_usage_details(page.clone());
        capture_window(w, &format!("details-en-page-{count}"));
        press(w, 470., 492.);
        assert_eq!(step.replace(0), -1);
        press(w, 600., 492.);
        assert_eq!(step.replace(0), 1);
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn detail_notices_counts_and_page_numbers_keep_action_targets_in_place() {
    let ui = app(1000, 600);
    let w = ui.window();
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    ui.on_open_record_fee(move |i| out.set(i));
    let out = selected.clone();
    ui.on_retry_usage_summary(move || out.set(21));
    for (width, height) in [(1000, 600), (680, 520)] {
        w.set_size(PhysicalSize::new(width, height));
        let mut d = details();
        ui.set_usage_details(d.clone());
        let table = w.take_snapshot().unwrap();
        d.notice = "用量或计价已更新，明细已返回首页。".into();
        ui.set_usage_details(d.clone());
        let shown = w.take_snapshot().unwrap();
        let end = ((height - 44) * width) as usize;
        assert!(table.as_slice()[..end] == shown.as_slice()[..end]);
        assert!(table.as_slice()[end..] != shown.as_slice()[end..]);
        for page in [1, 2, 1000] {
            if page > 1 {
                d.notice = "".into();
            }
            d.page = format!("第 {page} 页").into();
            ui.set_usage_details(d.clone());
            w.take_snapshot().unwrap();
            if page == 1 {
                capture_window(w, &format!("detail-notice-{width}"));
            }
            press(w, 60., 240.);
            assert_eq!(selected.replace(-1), 0);
            press(w, 220., 142.);
            assert_eq!(selected.replace(-1), -1);
        }
    }
}

#[test]
fn detail_summary_stays_visible_and_retries_independently_of_rows() {
    use crate::domain::CacheSample;
    use crate::ui::usage_details::summary_view;
    use slint::Model;
    let app = app(1000, 600);
    let w = app.window();
    let mut data = details();
    data.has_period = false;
    data.summary = summary_view(&Totals {
        records: 18,
        total: Some(120_600),
        estimated_usd: Some(162_900_000_000),
        cache_sample: CacheSample {
            records: 16,
            input: 106_200,
            read: 81_000,
        },
        ..Default::default()
    });
    app.set_usage_details(data.clone());
    capture_window(w, "detail-summary");
    let shown = app.get_usage_details();
    assert_eq!(shown.rows.row_count(), 12);
    assert_eq!(shown.summary.records, "18");
    assert_eq!(shown.summary.tokens, "120,600");
    assert_eq!(shown.summary.cost, "$0.1629");
    assert_eq!(shown.summary.rate, "76.3%");
    assert!(shown.summary.sample_note.contains("16"));
    assert!(shown.summary.unestimated.is_empty());
    assert!(!app.invoke_dismiss_dialog());
    data.page = "第 2 页".into();
    data.can_previous = true;
    data.can_next = false;
    data.rows = list(data.rows.iter().take(6).collect());
    app.set_usage_details(data.clone());
    capture_window(w, "detail-summary-next");
    assert_eq!(app.get_usage_details().summary.records, "18");
    data.summary = summary_view(&Totals {
        records: 18,
        total: Some(18_000),
        estimated_usd: Some(0),
        unestimated_records: 18,
        cache_sample: CacheSample {
            records: 18,
            input: 18_000,
            read: 9_000,
        },
        ..Default::default()
    });
    data.rows = list(
        (0..6)
            .map(|index| UsageDetailView {
                model: "custom-model".into(),
                tool: "OpenCode".into(),
                cost: "$0.0000".into(),
                cost_source: t::estimate().into(),
                total: "1,000".into(),
                date: "2026-12-21".into(),
                time: format!("14:0{}:12", 5 - index).into(),
                counts: RecordCounts {
                    input: "500".into(),
                    output: "0".into(),
                    cache_read: "500".into(),
                    cache_write: "0".into(),
                },
                ..Default::default()
            })
            .collect(),
    );
    let current = data.summary.clone();
    data.has_period = true;
    data.grouped = true;
    data.scope = "2026-12-21  14:00 – 15:00".into();
    data.filters = "OpenCode · custom-model".into();
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    app.set_usage_details(data.clone());
    capture_window(w, "detail-hour-dark");
    let button = Rc::new(Cell::new(false));
    let retries = button.clone();
    let weak = app.as_weak();
    app.on_retry_usage_summary(move || {
        retries.set(true);
        let app = weak.unwrap();
        let mut d = app.get_usage_details();
        d.summary = current.clone();
        app.set_usage_details(d);
    });
    let picked = Rc::new(Cell::new(-1));
    let pressed = picked.clone();
    app.on_open_record_fee(move |idx| pressed.set(idx));
    data.summary = FilterSummaryView {
        pending: true,
        ..Default::default()
    };
    app.set_usage_details(data.clone());
    capture_window(w, "detail-loading");
    let loading = w.take_snapshot().unwrap();
    data.summary.pending = false;
    data.summary.failed = true;
    app.set_usage_details(data);
    capture_window(w, "detail-error");
    press(w, 200., 240.);
    assert_eq!(picked.get(), 0);
    press(w, 600., 147.);
    assert!(button.get() && !app.get_usage_details().summary.failed);
    capture_window(w, "detail-reloaded");
    let ready = w.take_snapshot().unwrap();
    assert!(loading.as_slice()[..680 * 120] == ready.as_slice()[..680 * 120]);
    assert_eq!(app.get_usage_details().page, "第 2 页");
    assert!(app.get_usage_details().grouped);
}

#[test]
fn failed_details_retry_in_place_without_clearing_filters_or_stale_rows() {
    let app = app(680, 520);
    let w = app.window();
    let retries = Rc::new(Cell::new(0));
    let calls = retries.clone();
    app.on_reload_usage_details(move || calls.set(calls.get() + 1));
    app.on_clear_usage_period(|| panic!("retry must keep the selected period"));
    for (english, lang) in [(false, "zh"), (true, "en")] {
        app.global::<Appearance>().set_english(english);
        let mut page = details();
        page.failed = true;
        page.filters = "Codex CLI".into();
        page.rows = list(vec![]);
        app.set_usage_details(page.clone());
        capture_window(w, &format!("details-empty-error-{lang}"));
        press(w, 595., 492.);
        assert_eq!(retries.get(), 0);
        press(w, 340., 363.);
        assert_eq!(retries.replace(0), 1);
        page.pending = true;
        app.set_usage_details(page.clone());
        capture_window(w, &format!("details-loading-{lang}"));
        press(w, 340., 363.);
        assert_eq!(retries.get(), 0);

        page.pending = false;
        page.rows = list(vec![UsageDetailView {
            model: "gpt-5.4".into(),
            ..Default::default()
        }]);
        app.set_usage_details(page);
        capture_window(w, &format!("details-stale-error-{lang}"));
        press(w, 595., 492.);
        assert_eq!(retries.replace(0), 1);
        assert!(app.get_usage_details().has_period);
    }
}

#[test]
fn tab_navigation_cannot_escape_the_active_dialog() {
    let app = app(680, 520);
    let w = app.window();
    for tabs in -6i32..9 {
        app.invoke_settings(SettingsPage::Data);
        w.take_snapshot().unwrap();
        for _ in 0..tabs.abs() {
            let text: SharedString = if tabs < 0 { Key::Backtab } else { Key::Tab }.into();
            w.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            w.dispatch_event(WindowEvent::KeyReleased { text });
        }
        escape(w);
        assert!(!app.get_editor_open(), "Escape after {tabs} tabs");
        w.take_snapshot().unwrap();
    }
}

#[test]
fn escape_during_directory_load_goes_back_one_level() {
    let app = app(680, 520);
    let action = Rc::new(Cell::new(-1));
    let out = action.clone();
    app.on_analysis_action(move |code| out.set(code));
    let mut data = app.get_data();
    data.analysis = AnalysisView {
        open: true,
        can_back: true,
        busy: true,
        ..Default::default()
    };
    app.set_data(data);
    app.window().take_snapshot().unwrap();
    escape(app.window());
    assert_eq!(action.get(), 1);
}

#[test]
fn sticky_table_keeps_columns_rows_and_navigation_in_sync() {
    let app = app(1120, 664);
    let w = app.window();
    app.set_usage_details(details());
    let action = Rc::new(Cell::new(-1));
    let out = action.clone();
    app.on_sort_usage(move |index| out.set(index));
    let out = action.clone();
    app.on_open_record_fee(move |index| out.set(10 + index));
    let out = action.clone();
    app.on_usage_page_step(move |step| out.set(20 + step));
    let out = action.clone();
    app.on_close_usage(move || out.set(30));
    let out = action.clone();
    app.on_clear_usage_period(move || out.set(31));
    capture_window(w, "details");
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "details-narrow");
    press(w, 61., 180.);
    assert_eq!(action.get(), 0);
    press(w, 586., 180.);
    assert_eq!(action.get(), 1);
    press(w, 348., 180.);
    assert_eq!(action.get(), 2);
    press(w, 166., 240.);
    assert_eq!(action.get(), 10);
    press(w, 616., 489.);
    assert_eq!(action.get(), 21);
    press(w, 610., 105.);
    assert_eq!(action.get(), 31);
    let mut data = details();
    data.can_next = false;
    data.rows = Default::default();
    app.set_usage_details(data);
    capture_window(w, "details-empty");
    action.set(-1);
    press(w, 340., 374.);
    assert_eq!(action.get(), 31);
    escape(w);
    assert_eq!(action.get(), 30);
}

#[test]
fn about_tray_and_startup_use_the_app_icon_across_themes() {
    let main = app(950, 610);
    main.set_settings_page(SettingsPage::About);
    main.invoke_open_editor(EditorKind::Settings);
    let tray = QuickPanel::new().unwrap();
    tray.window().set_size(PhysicalSize::new(344, 436));
    let startup = StartupError::new().unwrap();
    startup.window().set_size(PhysicalSize::new(460, 226));

    // Sample the opaque middle of each bar in the frame extracted from LiteToken.ico.
    let icon = slint::Image::load_from_data(
        include_bytes!(concat!(env!("OUT_DIR"), "/LiteToken-24.png")),
        Some("png"),
    )
    .unwrap()
    .to_rgba8()
    .unwrap();
    let colors = [4, 12, 19].map(|x| icon.as_slice()[18 * 24 + x]);
    // Probe the three bars in each header, away from rounded edges and chart colors.
    for (window, appearance, xs, y) in [
        (
            main.window(),
            main.global::<Appearance>(),
            [236, 244, 251],
            154,
        ),
        (tray.window(), tray.global::<Appearance>(), [19, 26, 32], 29),
        (
            startup.window(),
            startup.global::<Appearance>(),
            [24, 32, 39],
            40,
        ),
    ] {
        let size = window.size();
        let sample = || {
            let frame = window.take_snapshot().unwrap();
            let px = |v: u32| (v as f32 * window.scale_factor()) as usize;
            xs.map(|x| frame.as_slice()[px(y) * frame.width() as usize + px(x)])
        };
        for (dark, palette, scale_factor) in [(false, 0, 1.), (true, 1, 1.5), (false, 2, 2.)] {
            window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            window.set_size(PhysicalSize::new(
                (size.width as f32 * scale_factor) as u32,
                (size.height as f32 * scale_factor) as u32,
            ));
            appearance.set_dark(dark);
            appearance.set_palette_index(palette);
            assert_eq!(sample(), colors, "{size:?} at {scale_factor}x");
        }
        appearance.set_system_palette(SystemPalette {
            ink: Color::from_rgb_u8(255, 255, 0),
            ..Default::default()
        });
        appearance.set_high_contrast(true);
        for p in sample() {
            assert_eq!((p.r, p.g, p.b), (255, 255, 0));
        }
    }
}

#[test]
fn single_fee_closes_when_its_detail_or_session_page_is_invalidated() {
    let app = app(950, 610);
    let w = app.window();
    for details_open in [true, false] {
        let mut data = app.get_data();
        data.busy = false;
        if details_open {
            app.set_usage_details(details());
        } else {
            app.set_usage_details(UsageDetailsView::default());
            data.analysis = AnalysisView {
                open: true,
                events: true,
                rows: list(vec![AnalysisLine::default()]),
                ..Default::default()
            };
        }
        app.set_data(data.clone());
        w.take_snapshot().unwrap();
        app.invoke_show_record_fee(
            0,
            RecordFeeView {
                total: "$1.23".into(),
                ..Default::default()
            },
        );
        data.busy = true;
        app.set_data(data.clone());
        w.take_snapshot().unwrap();
        assert!(
            app.get_record_fee_open(),
            "progress alone keeps the same snapshot"
        );
        if details_open {
            app.set_usage_details(UsageDetailsView {
                open: true,
                pending: true,
                ..Default::default()
            });
        } else {
            data.analysis.busy = true;
            data.analysis.rows = list(Vec::new());
            app.set_data(data);
        }
        w.take_snapshot().unwrap();
        assert!(
            !app.get_record_fee_open(),
            "an obsolete price must not cover a replacement page"
        );
        app.invoke_close_record_fee();
    }
}

fn inline_charge_sample() -> RecordFeeView {
    RecordFeeView {
        model: "claude-sonnet-4-6".into(),
        note: t::api_estimate().into(),
        counts: RecordCounts {
            input: "1,200".into(),
            output: "800".into(),
            cache_read: "6,000".into(),
            cache_write: "200".into(),
        },
        total: "$0.01815".into(),
        parts: list(
            [
                ("新增输入", "1,200", "$3", "$0.0036"),
                ("输出", "800", "$15", "$0.012"),
                ("缓存读取", "6,000", "$0.30", "$0.0018"),
                ("常规缓存写入", "200", "$3.75", "$0.00075"),
            ]
            .map(|(label, count, rate, subtotal)| RecordFeePart {
                label: label.into(),
                count: count.into(),
                rate: rate.into(),
                subtotal: subtotal.into(),
            })
            .to_vec(),
        ),
        ..Default::default()
    }
}

#[test]
fn detail_focus_outline_survives_clipping_dividers_and_the_hovered_scrollbar() {
    use slint::Model;
    let app = app(1012, 620);
    let w = app.window();
    let mut page = details();
    page.has_period = false;
    page.summary = crate::ui::usage_details::summary_view(&Totals {
        records: 24,
        total: Some(160_800),
        estimated_usd: Some(208_800_000_000),
        cache_sample: crate::domain::CacheSample {
            records: 24,
            input: 141_600,
            read: 108_000,
        },
        ..Default::default()
    });
    let mut records = page.rows.iter().collect::<Vec<_>>();
    let mut first = records[1].clone();
    first.time = records[0].time.clone();
    first.session = "合成会话 · 核对长名称、缓存记录和各分项费用".into();
    records[0] = first.clone();
    page.rows = list(records);
    let window = app.as_weak();
    app.on_open_record_fee(move |index| {
        let mut fee = inline_charge_sample();
        fee.context = format!("{} · {} {}", first.tool, first.date, first.time).into();
        fee.session = first.session.clone();
        window.unwrap().invoke_show_record_fee(index, fee);
    });
    app.set_usage_details(page);
    let appearance = app.global::<Appearance>();
    appearance.set_system_palette(SystemPalette {
        canvas: Color::from_rgb_u8(0, 0, 0),
        ink: Color::from_rgb_u8(255, 255, 255),
        selection: Color::from_rgb_u8(255, 255, 0),
        selected_ink: Color::from_rgb_u8(0, 0, 0),
    });
    for (scale, width, height, theme) in [
        (1.0_f32, 1012, 620, "wide"),
        (1., 680, 520, "narrow"),
        (1.5, 680, 520, "dark-150"),
        (2., 680, 520, "contrast-200"),
    ] {
        let px = |n: f32| (n * scale).round() as usize;
        appearance.set_dark(theme == "dark-150");
        appearance.set_high_contrast(theme == "contrast-200");
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        w.set_size(PhysicalSize::new(
            px(width as f32) as u32,
            px(height as f32) as u32,
        ));
        w.take_snapshot().unwrap();
        press(w, 65., 200.);
        w.dispatch_event(WindowEvent::PointerExited);
        capture_window(w, &format!("outline-{theme}"));
        assert_eq!(app.get_inline_row(), 0);
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(width as f32 - 21., 224.),
        });
        capture_window(w, &format!("outline-hover-{theme}"));
        let frame = w.take_snapshot().unwrap();
        let stride = frame.width() as usize;
        let color = appearance.get_accent();
        let marked = |x: usize, y: usize| {
            let p = frame.as_slice()[y * stride + x];
            p.r.abs_diff(color.red()) <= 15
                && p.g.abs_diff(color.green()) <= 15
                && p.b.abs_diff(color.blue()) <= 15
        };
        // The header and outer frame can also be white in high contrast.
        // Only the focus outline leaves a gap before the scrollbar track.
        let edges = (px(163.)..px(245.))
            .filter(|&y| {
                !marked(stride - px(32.), y) && (px(30.)..stride - px(44.)).all(|x| marked(x, y))
            })
            .collect::<Vec<_>>();
        let top = *edges
            .first()
            .unwrap_or_else(|| panic!("missing focus frame at {theme}"));
        let bottom = *edges.last().unwrap();
        assert!(
            bottom - top >= px(if width == 680 { 40. } else { 34. }),
            "missing bottom edge at {theme}: {edges:?}"
        );
        for y in top + px(9.)..bottom - px(9.) {
            assert!(
                (px(19.)..px(23.)).any(|x| marked(x, y)),
                "left edge at {theme}, y={y}"
            );
            assert!(
                (stride - px(37.)..stride - px(33.)).any(|x| marked(x, y)),
                "right edge at {theme}, y={y}"
            );
        }
        escape(w);
        assert!(!app.get_record_fee_open());
    }
}

#[test]
fn inline_charges_are_scoped_to_one_record_and_its_page() {
    let app = app(1000, 600);
    let w = app.window();
    let mut page = details();
    page.has_period = false;
    page.summary = FilterSummaryView {
        records: "28".into(),
        tokens: "124.8万".into(),
        cost: "$12.80".into(),
        ..Default::default()
    };
    app.set_usage_details(page.clone());
    let original = inline_charge_sample();
    let show = app.as_weak();
    let charge = original.clone();
    app.on_open_record_fee(move |index| {
        assert!(matches!(index, 1 | 8));
        show.unwrap().invoke_show_record_fee(index, charge.clone());
    });
    capture_window(w, "inline-list");
    press(w, 401., 221.);
    capture_window(w, "inline-fee");
    assert_eq!(app.get_inline_row(), 1);
    let mut variant = original.clone();
    variant.counts.input = "9,876,543".into();
    let wide = w.take_snapshot().unwrap();
    app.invoke_show_record_fee(1, variant);
    assert!(wide.as_slice() != w.take_snapshot().unwrap().as_slice());
    w.set_size(PhysicalSize::new(680, 520));
    let narrow = w.take_snapshot().unwrap();
    app.invoke_show_record_fee(1, original);
    assert!(narrow.as_slice() != w.take_snapshot().unwrap().as_slice());
    capture_window(w, "inline-fee-narrow");
    w.set_size(PhysicalSize::new(1000, 600));
    w.take_snapshot().unwrap();
    // The first activation already shows all rates. Escape returns to the
    // original row and Return can immediately reopen its disclosure.
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_record_fee_open());
    settings_key(w, Key::Return);
    w.take_snapshot().unwrap();
    assert_eq!(app.get_inline_row(), 1);
    escape(w);
    w.take_snapshot().unwrap();
    press(w, 401., 509.);
    w.take_snapshot().unwrap();
    assert_eq!(app.get_inline_row(), 8);
    page.pending = true;
    app.set_usage_details(page);
    w.take_snapshot().unwrap();
    assert!(!app.get_record_fee_open());
}

#[test]
fn record_and_about_close_without_losing_details() {
    let app = app(950, 610);
    let w = app.window();
    use slint::Model;
    let mut page = details();
    let title = "测试项目 · 修复增量导入并核对同一会话在不同日期范围内的用量";
    let mut row = page.rows.row_data(1).unwrap();
    row.session = title.into();
    page.has_period = false;
    page.rows = list(vec![row]);
    page.can_next = false;
    page.summary_covers_page = true;
    page.summary = crate::ui::usage_details::summary_view(&Totals {
        records: 1,
        total: Some(8_200),
        estimated_usd: Some(18_150_000_000),
        cache_sample: crate::domain::CacheSample {
            records: 1,
            input: 7_400,
            read: 6_000,
        },
        ..Default::default()
    });
    app.set_usage_details(page);
    app.invoke_show_record_fee(
        0,
        RecordFeeView {
            model: "claude-sonnet-4-6".into(),
            context: "Claude Code · 2026-12-21 14:48:38".into(),
            session: title.into(),
            note: t::api_estimate().into(),
            total: "$0.01815".into(),
            parts: list(
                [
                    ("新增输入", "1,200", "$3", "$0.0036"),
                    ("输出", "800", "$15", "$0.012"),
                    ("缓存读取", "6,000", "$0.30", "$0.0018"),
                    ("常规缓存写入", "200", "$3.75", "$0.00075"),
                ]
                .map(|(label, count, rate, subtotal)| RecordFeePart {
                    label: label.into(),
                    count: count.into(),
                    rate: rate.into(),
                    subtotal: subtotal.into(),
                })
                .to_vec(),
            ),
            counts: RecordCounts {
                input: "1,200".into(),
                output: "800".into(),
                cache_read: "6,000".into(),
                cache_write: "200".into(),
            },
        },
    );
    capture_window(w, "record");
    w.set_size(PhysicalSize::new(680, 520));
    app.global::<Appearance>().set_english(true);
    Language::English.activate();
    let mut english = details();
    english.page = t::page_number(1).into();
    english.filters = format!("{} · {}", t::all_tools(), t::all_models()).into();
    english.rows = list(vec![UsageDetailView {
        model: "claude-sonnet-4-6".into(),
        time: "14:48:38".into(),
        date: "2026-12-21".into(),
        tool: "OpenCode".into(),
        cost_source: t::estimate().into(),
        ..Default::default()
    }]);
    english.can_next = false;
    app.set_usage_details(english);
    app.invoke_show_record_fee(
        0,
        RecordFeeView {
            model: "claude-sonnet-4-6".into(),
            context: "OpenCode · 2026-12-21 14:48:38".into(),
            note: t::api_estimate().into(),
            total: "$0.00075".into(),
            parts: list(vec![RecordFeePart {
                label: t::extended_write().into(),
                count: "200".into(),
                rate: "$3.75".into(),
                subtotal: "$0.00075".into(),
            }]),
            ..Default::default()
        },
    );
    capture_window(w, "record-en");
    app.set_usage_details(details());
    app.global::<Appearance>().set_english(false);
    Language::SimplifiedChinese.activate();
    w.set_size(PhysicalSize::new(950, 610));
    escape(w);
    assert!(!app.get_record_fee_open());
    assert!(app.get_usage_details().open);
    w.take_snapshot().unwrap();
    press(w, 901., 27.);
    w.take_snapshot().unwrap();
    press(w, 855., 296.);
    assert_eq!(app.get_settings_page(), SettingsPage::About);
    capture_window(w, "about");
    assert!(app.get_editor_open());
    escape(w);
    assert!(!app.get_editor_open());
    assert!(app.get_usage_details().open);
}

fn hook_analysis_navigation(app: &Overview) {
    let weak = app.as_weak();
    app.on_analysis_action(move |code| {
        let app = weak.unwrap();
        let mut data = app.get_data();
        match code {
            0 => {
                data.analysis = AnalysisView {
                    open: true,
                    scope: "近 7 天".into(),
                    ..Default::default()
                }
            }
            2 => data.analysis = AnalysisView::default(),
            3 | 4 => {
                data.analysis.open = true;
                data.analysis.directory = code == 4;
            }
            _ => panic!("unexpected analysis action {code}"),
        }
        app.set_data(data);
    });
}

fn open_composition(app: &Overview) {
    let w = app.window();
    w.take_snapshot().unwrap();
    press(w, 117., 24.);
    w.take_snapshot().unwrap();
    assert!(app.get_data().analysis.open && !app.get_composition_open());
    press(w, 105., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_composition_open());
}

#[test]
fn compact_report_actions_keep_their_targets_and_return_path_at_high_dpi() {
    let app = app(680, 520);
    let w = app.window();
    hook_analysis_navigation(&app);
    let mut data = app.get_data();
    data.fees.available = true;
    data.fees.review_enabled = true;
    app.set_data(data);
    let action = Rc::new(Cell::new(None));
    let out = action.clone();
    app.on_data_action(move |kind| out.set(Some(kind)));
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "2026-12-17  —  2026-12-23".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: Default::default(),
        details: Default::default(),
        shared_scope: true,
        ..Default::default()
    });
    let saved = Rc::new(Cell::new(false));
    let out = saved.clone();
    app.on_save_settings(move |_, _, _, _| out.set(true));
    for (scale_factor, width, height, name) in [
        (1.5, 1020, 780, "pricing-150"),
        (2., 1360, 1040, "pricing-200"),
    ] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        w.set_size(PhysicalSize::new(width, height));
        w.take_snapshot().unwrap();
        open_data_settings(&app, 680.);
        press(w, 234., 472.);
        assert_eq!(action.take(), Some(DataAction::ExportSummary));
        press(w, 344., 472.);
        assert_eq!(action.take(), Some(DataAction::ExportDetails));
        press(w, 486., 472.);
        assert_eq!(action.take(), Some(DataAction::Backup));
        press(w, 593., 472.);
        assert_eq!(action.take(), Some(DataAction::Restore));
        escape(w);
        assert!(!app.get_editor_open());
        open_composition(&app);
        press(w, 602., 205.);
        assert!(app.get_editor_open());
        assert_eq!(app.get_settings_page(), SettingsPage::Data);
        capture_window(w, name);
        press(w, 213., 305.);
        assert!(app.get_settings_dirty());
        escape(w);
        assert!(app.get_editor_open() && app.get_confirming_settings());
        w.take_snapshot().unwrap();
        press(w, 373., 298.); // Discard, returning to the original composition.
        assert!(!saved.get() && app.get_composition_open() && !app.get_editor_open());
        w.take_snapshot().unwrap();
        escape(w);
        w.take_snapshot().unwrap();
        assert!(!app.get_data().analysis.open && !app.get_composition_open());
    }
}

#[test]
fn language_previews_immediately_and_tracks_the_saved_choice_across_retries() {
    let app = app(680, 520);
    slint_dialogs::hook_controls(&app);
    let w = app.window();
    let submitted = Rc::new(Cell::new(None));
    let out = submitted.clone();
    app.on_save_settings(move |_, _, _, english| out.set(Some(english)));
    app.invoke_settings(SettingsPage::General);
    capture_window(w, "language-zh");
    press(w, 588., 99.);
    assert!(app.global::<Appearance>().get_english());
    assert_eq!(t::all_tools(), "All tools");
    capture_window(w, "language-draft");
    assert!(app.get_settings_dirty() && submitted.get().is_none());
    press(w, 480., 99.);
    w.take_snapshot().unwrap();
    assert!(!app.global::<Appearance>().get_english());
    assert_eq!(t::all_tools(), "全部工具");
    assert!(!app.get_settings_dirty());
    press(w, 588., 99.);
    w.take_snapshot().unwrap();
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_confirming_settings());
    settings_key(w, Key::Backtab);
    settings_key(w, Key::Return);
    assert!(!app.get_editor_open() && submitted.get().is_none());
    assert!(!app.global::<Appearance>().get_english());
    assert_eq!(Language::current(), Language::SimplifiedChinese);

    app.invoke_settings(SettingsPage::General);
    w.take_snapshot().unwrap();
    assert!(!app.get_settings_dirty());
    press(w, 588., 99.);
    app.set_settings_page(SettingsPage::Data);
    w.take_snapshot().unwrap();
    press(w, 596., 35.);
    assert_eq!(submitted.take(), Some(true));
    app.invoke_finish_settings_save(false);
    assert!(app.get_settings_dirty() && app.get_save_failed());
    assert!(app.global::<Appearance>().get_english());
    assert_eq!(Language::current(), Language::English);
    w.take_snapshot().unwrap();
    press(w, 596., 35.);
    assert_eq!(submitted.take(), Some(true));
    app.invoke_finish_settings_save(true);
    assert_eq!(Language::current(), Language::English);
    apply_appearance(app.global::<Appearance>());
    assert!(app.global::<Appearance>().get_english());
    let mut data = app.get_data();
    data.sources = list(vec![t::all_tools().into()]);
    data.models = list(vec![t::all_models().into()]);
    data.summary = usage_summary(Some(&Totals {
        records: 12,
        total: Some(1_234_567),
        fresh_input: Some(8_000),
        output: Some(3_000),
        estimated_usd: Some(12_300_000_000_000),
        ..Default::default()
    }));
    data.activity = t::checked_time("14:32").into();
    data.status = label_value(t::last_check(), "14:32").into();
    data.has_hours = true;
    data.hint.title = t::reading().into();
    data.unit = Metric::Tokens.unit().into();
    app.set_data(data.clone());
    capture_window(w, "language-en-overview");
    app.set_usage_details(UsageDetailsView {
        open: true,
        ..Default::default()
    });
    capture_window(w, "language-en-details");
    app.set_usage_details(UsageDetailsView::default());
    data.analysis.open = true;
    data.analysis.summary = data.summary.clone();
    data.analysis.scope = data.range_caption.clone();
    app.set_data(data.clone());
    capture_window(w, "language-en-analysis");
    data.analysis.directory = true;
    data.analysis.coverage = format!("{} 1.2M", t::direct()).into();
    data.analysis.can_infer = true;
    data.analysis.review_button = format!("{} (12)", t::manual_review()).into();
    app.set_data(data.clone());
    capture_window(w, "language-en-folders");
    press(w, 144., 70.);
    capture_window(w, "language-en-breakdown");
    press(w, 244., 70.);
    assert!(app.get_comparison_open());
    capture_window(w, "language-en-comparison");
    app.invoke_reset_analysis();
    data.analysis.open = false;
    app.set_data(data.clone());
    app.set_sync_tools(list(
        Source::ALL
            .iter()
            .map(|source| source.label().into())
            .collect(),
    ));
    app.set_sync_details_view(SyncDetailsView {
        open: true,
        scope: t::scope_dates(&data.range_caption).into(),
        last_success: t::none_yet().into(),
        next_full: t::due().into(),
        paths: t::auto_detect().into(),
        ..Default::default()
    });
    capture_window(w, "language-en-sync");
    app.set_sync_details_view(SyncDetailsView::default());
    let tray = QuickPanel::new().unwrap();
    tray.window().set_size(PhysicalSize::new(344, 436));
    apply_appearance(tray.global::<Appearance>());
    assert!(tray.global::<Appearance>().get_english());
    tray.set_data(QuickData {
        summary: data.summary.clone(),
        activity: t::checked_time("14:32").into(),
        empty: t::reading().into(),
        ..Default::default()
    });
    capture_window(tray.window(), "language-en-tray");
    tray.window().set_size(PhysicalSize::new(250, 350));
    capture_window(tray.window(), "language-en-tray-narrow");
    data.fees.review_enabled = true;
    app.set_data(data);
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "2026-12-15 — 2026-12-21".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: "All".into(),
        details: "Codex CLI · gpt-5.4".into(),
        ..Default::default()
    });
    app.invoke_settings(SettingsPage::Data);
    capture_window(w, "language-en-data");
    press(w, 245., 305.);
    assert!(app.get_settings_dirty());
    capture_window(w, "language-en-data-checked");
    press(w, 245., 305.);
    assert!(!app.get_settings_dirty());
    assert!(app.get_data_settings_open());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_editor_open());

    app.invoke_settings(SettingsPage::General);
    capture_window(w, "language-en-appearance");
    assert!(!app.get_settings_dirty());
    press(w, 480., 99.);
    w.take_snapshot().unwrap();
    assert!(app.get_settings_dirty());
    assert!(!app.global::<Appearance>().get_english());
    assert_eq!(Language::current(), Language::SimplifiedChinese);
    press(w, 596., 35.);
    assert_eq!(submitted.take(), Some(false));
    app.invoke_finish_settings_save(true);
    apply_appearance(app.global::<Appearance>());
    assert!(!app.global::<Appearance>().get_english());
    assert!(!app.get_editor_open());
}

#[test]
fn metric_guide_expands_in_data_settings_without_changing_the_draft() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut data = ui.get_data();
    data.fees.review_enabled = true;
    ui.set_data(data);
    ui.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "2026-12-15  —  2026-12-21".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        shared_scope: true,
        ..Default::default()
    });
    ui.on_save_settings(|_, _, _, _| panic!("reading the guide must not save settings"));
    for (width, height, y, english) in [
        (1000, 600, 340., false),
        (680, 520, 305., false),
        (680, 520, 305., true),
    ] {
        w.set_size(PhysicalSize::new(width, height));
        ui.global::<Appearance>().set_english(english);
        ui.invoke_settings(SettingsPage::Data);
        let label = if english { "en" } else { "zh" };
        let stride = width as usize;
        // Compare the definitions, excluding the toggle, scroll bar and file panels.
        let definitions = || {
            w.dispatch_event(WindowEvent::PointerExited);
            let frame = w.take_snapshot().unwrap();
            frame
                .as_slice()
                .chunks_exact(stride)
                .skip(y as usize + 32)
                .take(76)
                .flat_map(|row| row[202..stride - 40].iter().copied())
                .collect::<Vec<_>>()
        };
        let collapsed = definitions();
        capture_window(w, &format!("guide-{label}-{width}-closed"));
        let toggle = || press(w, width as f32 - 80., y);
        toggle();
        let expanded = definitions();
        assert!(collapsed != expanded);
        assert!(!ui.get_settings_dirty());
        capture_window(w, &format!("guide-{label}-{width}-open"));
        toggle(); // The button must stay under the pointer as the guide opens.
        assert!(collapsed == definitions());
        // Find the guide's focus ring without depending on the number of path controls.
        let title = (y as usize - 12) * stride + stride - 100;
        let before = w.take_snapshot().unwrap();
        assert!((0..20).any(|_| {
            settings_key(w, Key::Tab);
            let focused = w.take_snapshot().unwrap();
            focused.as_slice()[title..title + 45] != before.as_slice()[title..title + 45]
        }));
        settings_key(w, " ");
        assert!(!ui.get_settings_dirty());
        assert!(expanded == definitions(), "{label} {width}");
        settings_key(w, Key::Return);
        assert!(collapsed == definitions());
        toggle();
        w.take_snapshot().unwrap();
        escape(w);
        assert!(!ui.get_editor_open());
        w.take_snapshot().unwrap();
        ui.invoke_settings(SettingsPage::Data);
        assert!(collapsed == definitions());
        escape(w);
        w.take_snapshot().unwrap();
    }
}

#[test]
fn narrow_data_settings_keep_file_actions_reachable_below_the_guide() {
    let ui = app(680, 520);
    let w = ui.window();
    ui.global::<Appearance>().set_dark(true);
    let action = Rc::new(Cell::new(None));
    let out = action.clone();
    ui.on_data_action(move |kind| out.set(Some(kind)));
    for scale_factor in [1., 1.5, 2.] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        w.set_size(PhysicalSize::new(
            (680. * scale_factor) as u32,
            (520. * scale_factor) as u32,
        ));
        ui.invoke_settings(SettingsPage::Data);
        w.take_snapshot().unwrap();
        press(w, 600., 305.);
        capture_window(w, &format!("guide-dark-{scale_factor}"));
        w.dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(340., 395.),
            delta_x: 0.,
            delta_y: -500.,
        });
        capture_window(w, &format!("guide-files-{scale_factor}"));
        press(w, 480., 474.);
        assert_eq!(action.take(), Some(DataAction::Backup));
        assert!(!ui.get_settings_dirty());
        escape(w);
        w.take_snapshot().unwrap();
    }
}

#[test]
fn review_pricing_shares_the_sources_draft_but_survives_path_reset() {
    let app = app(680, 520);
    let w = app.window();
    let mut data = app.get_data();
    data.fees.review_enabled = true;
    app.set_data(data);
    let original = SourceInputs {
        claude: "C:/合成 样本/Claude".into(),
        codex: "C:/合成 样本/Codex".into(),
        opencode: "C:/合成 样本/OpenCode".into(),
        gemini: "C:/合成 样本/Gemini".into(),
        antigravity: "C:/合成 样本/Antigravity".into(),
    };
    app.set_source_inputs(original.clone());
    let submitted = Rc::new(Cell::new(None));
    let out = submitted.clone();
    app.on_save_settings(move |paths, _, review, _| out.set(Some((paths, review))));
    app.invoke_settings(SettingsPage::Data);
    w.take_snapshot().unwrap();
    press(w, 235., 305.);
    assert!(app.get_settings_dirty());
    capture_window(w, "settings-sources-checked");
    press(w, 80., 84.);
    w.take_snapshot().unwrap();
    press(w, 80., 127.);
    w.take_snapshot().unwrap();
    press(w, 235., 305.);
    assert!(!app.get_settings_dirty());
    press(w, 235., 305.);
    press(w, 580., 163.);
    assert_eq!(app.get_source_inputs(), original);
    escape(w);
    capture_window(w, "settings-sources-confirm");
    assert!(app.get_confirming_settings() && submitted.take().is_none());
    escape(w);
    w.take_snapshot().unwrap();
    press(w, 600., 35.);
    let (paths, review) = submitted.take().unwrap();
    assert!(review);
    assert_eq!(
        paths,
        SourceInputs {
            codex: Default::default(),
            ..original
        }
    );
    app.invoke_finish_settings_save(true);
    app.set_settings_review_luna(true);
    app.invoke_settings(SettingsPage::Data);
    w.take_snapshot().unwrap();
    assert!(!app.get_settings_dirty());
    press(w, 235., 305.);
    w.take_snapshot().unwrap();
    press(w, 600., 35.);
    assert!(!submitted.take().unwrap().1);
    app.invoke_finish_settings_save(true);
}

#[test]
fn settings_sections_keep_drafts_across_exports_and_backup_actions() {
    let app = app(950, 610);
    let w = app.window();
    let mut data = app.get_data();
    data.fees.review_enabled = true;
    app.set_data(data);
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "近 7 天".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: Default::default(),
        details: Default::default(),
        shared_scope: true,
        ..Default::default()
    });
    let storage = Rc::new(Cell::new(None));
    let out = storage.clone();
    app.on_data_action(move |kind| out.set(Some(kind)));
    let loaded = Rc::new(Cell::new(0));
    let out = loaded.clone();
    app.on_load_data(move || out.set(out.get() + 1));
    let saved = Rc::new(Cell::new(None));
    let out = saved.clone();
    app.on_save_settings(move |paths, theme, review, _| out.set(Some((paths, theme, review))));
    press(w, 901., 27.);
    assert!(app.get_editor_open());
    w.take_snapshot().unwrap();
    press(w, 536., 188.);
    press(w, 82., 127.);
    capture_window(w, "settings-data");
    assert_eq!(app.get_settings_page(), SettingsPage::Data);
    press(w, 240., 340.);
    capture_window(w, "settings-data-draft");
    assert!(app.get_data_settings_open());
    assert_eq!(loaded.get(), 1);
    press(w, 665., 556.);
    assert_eq!(storage.take(), Some(DataAction::Backup));
    press(w, 845., 556.);
    assert_eq!(storage.take(), Some(DataAction::Restore));
    app.set_file_data(DataView {
        pending: true,
        ..app.get_file_data()
    });
    w.take_snapshot().unwrap();
    press(w, 845., 556.);
    assert_eq!(storage.take(), Some(DataAction::CancelRestore));
    press(w, 866., 476.);
    assert_eq!(storage.take(), Some(DataAction::OpenFolder));
    // Export uses saved preferences without submitting the pending draft.
    press(w, 306., 556.);
    assert_eq!(storage.take(), Some(DataAction::ExportSummary));
    press(w, 476., 556.);
    assert_eq!(storage.take(), Some(DataAction::ExportDetails));
    assert_eq!(loaded.get(), 1);
    assert!(app.get_data_settings_open() && app.get_settings_dirty());
    capture_window(w, "settings-isolated-draft");
    assert!(saved.take().is_none());
    press(w, 870., 36.);
    assert!(app.get_saving_settings() && app.get_editor_open());
    app.invoke_finish_settings_save(true);
    let (_, theme, review) = saved.take().unwrap();
    assert_eq!(theme, 1);
    assert!(review);
    assert!(!app.get_editor_open());
}

fn settings_key(w: &slint::Window, text: impl Into<SharedString>) {
    let text = text.into();
    w.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.dispatch_event(WindowEvent::KeyReleased { text });
    w.take_snapshot().unwrap();
}

#[test]
fn settings_back_and_native_close_protect_drafts_until_save_succeeds() {
    let app = app(950, 610);
    let w = app.window();
    app.set_usage_details(details());
    app.set_source_inputs(SourceInputs {
        claude: r"C:\合成 数据\Claude".into(),
        ..Default::default()
    });
    let mut data = app.get_data();
    data.fees.review_enabled = true;
    app.set_data(data);
    let submits = Rc::new(Cell::new(0));
    let out = submits.clone();
    app.on_save_settings(move |paths, theme, review, _| {
        assert_eq!(theme, 1);
        assert!(paths.claude.is_empty() && review);
        out.set(out.get() + 1);
    });
    app.invoke_settings(SettingsPage::General);
    w.take_snapshot().unwrap();
    assert!(!app.get_settings_dirty());
    press(w, 545., 184.);
    assert!(app.get_settings_dirty());
    press(w, 299., 184.);
    assert!(!app.get_settings_dirty());
    press(w, 545., 184.);
    press(w, 87., 127.);
    w.take_snapshot().unwrap();
    press(w, 880., 130.);
    press(w, 240., 340.);
    press(w, 88., 84.);
    w.take_snapshot().unwrap();
    press(w, 852., 296.);
    capture_window(w, "settings-three-changes");
    assert!(app.invoke_dismiss_dialog());
    capture_window(w, "settings-unsaved");
    assert!(app.get_confirming_settings() && app.get_settings_dirty());
    // The dialog consumes clicks that would otherwise change the visible section.
    press(w, 87., 127.);
    w.take_snapshot().unwrap();
    assert!(!app.get_confirming_settings());
    assert_eq!(app.get_settings_page(), SettingsPage::About);
    press(w, 80., 36.);
    w.take_snapshot().unwrap();
    assert!(app.get_confirming_settings());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_editor_open() && !app.get_confirming_settings());
    assert!(app.get_settings_dirty());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_confirming_settings());
    assert!(app.invoke_dismiss_dialog());
    w.take_snapshot().unwrap();
    assert!(!app.get_confirming_settings() && app.get_settings_dirty());
    press(w, 74., 36.);
    w.take_snapshot().unwrap();
    press(w, 400., 342.);
    capture_window(w, "settings-saving");
    assert_eq!(submits.get(), 1);
    assert!(app.get_editor_open() && app.get_saving_settings());
    press(w, 870., 36.);
    press(w, 82., 125.);
    assert_eq!(app.get_settings_page(), SettingsPage::About);
    assert!(app.invoke_dismiss_dialog());
    assert!(app.get_editor_open() && !app.get_confirming_settings());
    assert_eq!(submits.get(), 1);
    app.invoke_finish_settings_save(false);
    capture_window(w, "settings-save-failed");
    assert!(app.get_editor_open() && app.get_save_failed() && app.get_settings_dirty());
    assert!(!app.get_saving_settings());
    press(w, 870., 36.);
    assert_eq!(submits.get(), 2);
    app.invoke_finish_settings_save(true);
    assert!(!app.get_editor_open() && app.get_usage_details().open);
    assert!(!app.get_save_failed() && !app.get_settings_dirty());
}

#[test]
fn restoring_original_values_after_a_rejected_save_clears_the_notice() {
    let app = app(950, 610);
    let w = app.window();
    app.invoke_settings(SettingsPage::General);
    w.take_snapshot().unwrap();
    press(w, 545., 184.);
    w.take_snapshot().unwrap();
    press(w, 870., 36.);
    assert!(app.get_saving_settings());
    app.invoke_finish_settings_save(false);
    w.take_snapshot().unwrap();
    assert!(app.get_save_failed());
    press(w, 299., 184.);
    w.take_snapshot().unwrap();
    assert!(!app.get_settings_dirty() && !app.get_save_failed());
    press(w, 78., 36.);
    assert!(!app.get_editor_open());
}

#[test]
fn unsaved_confirmation_keeps_focus_and_defaults_to_continue() {
    let app = app(680, 520);
    let w = app.window();
    let count = Rc::new(Cell::new(0));
    let out = count.clone();
    app.on_save_settings(move |_, _, _, _| out.set(out.get() + 1));
    app.global::<Appearance>().set_dark(true);
    app.invoke_settings(SettingsPage::General);
    w.take_snapshot().unwrap();
    press(w, 412., 194.);
    capture_window(w, "settings-edited-narrow");
    assert!(app.get_settings_dirty());
    for tabs in [-6_i32, 0, 6] {
        escape(w);
        w.take_snapshot().unwrap();
        assert!(app.get_confirming_settings());
        for _ in 0..tabs.abs() {
            settings_key(w, if tabs > 0 { Key::Tab } else { Key::Backtab });
        }
        capture_window(w, "settings-confirm-narrow");
        settings_key(w, Key::Return);
        assert!(
            !app.get_confirming_settings() && app.get_editor_open() && app.get_settings_dirty()
        );
        assert_eq!(count.get(), 0);
    }
    escape(w);
    w.take_snapshot().unwrap();
    settings_key(w, Key::Backtab);
    settings_key(w, Key::Return);
    assert!(!app.get_editor_open());
    assert_eq!(count.get(), 0);
}

#[test]
fn settings_paths_submit_by_keyboard_and_recover_an_unreadable_configuration() {
    let app = app(950, 610);
    let w = app.window();
    let submit = Rc::new(Cell::new(None));
    let out = submit.clone();
    app.on_save_settings(move |p, _, _, _| out.set(Some(p)));
    app.invoke_settings(SettingsPage::Data);
    w.take_snapshot().unwrap();
    press(w, 875., 36.);
    assert!(!app.get_settings_dirty() && !app.get_saving_settings());
    assert!(submit.take().is_none());
    press(w, 453., 130.);
    settings_key(w, r"C:\合成 路径");
    assert!(app.get_settings_dirty());
    press(w, 85., 83.);
    w.take_snapshot().unwrap();
    press(w, 85., 127.);
    capture_window(w, "settings-edited-path");
    press(w, 452., 130.);
    settings_key(w, Key::Return);
    assert_eq!(submit.take().unwrap().claude, r"C:\合成 路径");
    app.invoke_finish_settings_save(true);
    let mut data = app.get_data();
    data.config_error = true;
    app.set_data(data);
    app.invoke_settings(SettingsPage::Data);
    capture_window(w, "settings-repair");
    assert!(!app.get_settings_dirty());
    press(w, 876., 36.);
    assert!(app.get_saving_settings());
    assert!(submit.take().unwrap().claude.is_empty());
    app.invoke_finish_settings_save(true);
    assert!(!app.get_editor_open());
}

fn open_data_settings(app: &Overview, width: f32) {
    let w = app.window();
    press(w, width - 50., 24.);
    w.take_snapshot().unwrap();
    assert!(app.get_editor_open());
    assert_eq!(app.get_settings_page(), SettingsPage::General);
    press(w, 80., 127.);
    w.take_snapshot().unwrap();
    assert!(app.get_data_settings_open());
}

#[test]
fn export_date_editor_stays_in_settings_and_preserves_the_main_range_and_draft() {
    let app = app(1000, 600);
    let w = app.window();
    slint_dialogs::hook_controls(&app);
    let mut data = app.get_data();
    data.fees.review_enabled = true;
    app.set_data(data);
    let main_range = app.get_data().range_caption;
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "2026-12-30  —  2027-01-02".into(),
        start: "2026-12-30".into(),
        end: "2027-01-02".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: Default::default(),
        details: Default::default(),
        shared_scope: true,
        ..Default::default()
    });
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    app.on_select_export_range(move |index| out.set(index));
    app.on_select_range(|_| panic!("export must not update the overview"));
    app.on_save_settings(|_, _, _, _| panic!("export dates are not a settings save"));
    open_data_settings(&app, 1000.);
    capture_window(w, "export-independent");
    press(w, 330., 480.);
    capture_window(w, "export-date-editor");
    assert!(app.get_export_dates_open());
    press(w, 455., 328.);
    capture_window(w, "export-calendar");
    assert!(app.get_editor_calendar().title.contains("12"));
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_data_settings_open() && !app.get_export_dates_open());
    assert!(!app.get_settings_dirty());
    press(w, 245., 340.);
    assert!(app.get_settings_dirty());
    for (index, x) in [360., 469., 578., 687.].into_iter().enumerate() {
        w.take_snapshot().unwrap();
        press(w, 330., 480.);
        w.take_snapshot().unwrap();
        assert!(app.get_export_dates_open());
        press(w, x, 263.);
        assert_eq!(selected.replace(-1), index as i32);
        assert!(!app.get_export_dates_open() && app.get_settings_dirty());
    }
    w.take_snapshot().unwrap();
    press(w, 330., 480.);
    w.take_snapshot().unwrap();
    app.invoke_apply_date_range("2027-02-29".into(), "2027-01-01".into());
    assert!(app.get_export_dates_open() && !app.get_date_error().is_empty());
    app.invoke_apply_date_range("2027-01-02".into(), "2027-01-01".into());
    assert!(app.get_export_dates_open() && !app.get_date_error().is_empty());
    app.invoke_apply_date_range("2026-12-31".into(), "2027-01-01".into());
    assert!(app.get_data_settings_open() && !app.get_export_dates_open());
    assert!(app.get_settings_dirty() && !app.get_confirming_settings());
    assert_eq!(app.get_data().range_caption, main_range);
    w.take_snapshot().unwrap();
    press(w, 330., 480.);
    assert!(app.invoke_dismiss_dialog());
    assert!(!app.get_export_dates_open() && app.get_settings_dirty());
    assert!(!app.get_confirming_settings());
}

#[test]
fn data_settings_preserve_detail_and_analysis_export_scope() {
    let app = app(680, 520);
    let w = app.window();
    let action = Rc::new(Cell::new(None));
    let out = action.clone();
    app.on_data_action(move |kind| out.set(Some(kind)));
    app.set_usage_details(details());
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        period: "近 7 天".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: "全部".into(),
        details: "Codex CLI · gpt-5.4".into(),
        ..Default::default()
    });
    w.take_snapshot().unwrap();
    open_data_settings(&app, 680.);
    capture_window(w, "export-filtered");
    press(w, 344., 472.);
    assert_eq!(action.take(), Some(DataAction::ExportDetails));
    escape(w);
    assert!(!app.get_editor_open() && app.get_usage_details().open);
    app.set_usage_details(Default::default());
    let mut data = app.get_data();
    data.analysis.open = true;
    app.set_data(data);
    w.take_snapshot().unwrap();
    app.set_file_data(DataView {
        shared_scope: true,
        summary: Default::default(),
        details: Default::default(),
        ..app.get_file_data()
    });
    open_data_settings(&app, 680.);
    capture_window(w, "export-analysis");
    press(w, 234., 472.);
    assert_eq!(action.take(), Some(DataAction::ExportSummary));
    press(w, 344., 472.);
    assert_eq!(action.take(), Some(DataAction::ExportDetails));
    escape(w);
    assert!(app.get_data().analysis.open);
}

#[test]
fn settings_clear_only_the_selected_source_and_keep_palette() {
    let app = app(950, 610);
    let w = app.window();
    let paths = SourceInputs {
        claude: r"C:\合成样本\Claude 项目".into(),
        codex: r"D:\测试 用户\Codex\sessions".into(),
        ..Default::default()
    };
    app.set_source_inputs(paths.clone());
    let result = Rc::new(Cell::new(None));
    let out = result.clone();
    app.on_save_settings(move |paths, theme, review, _| out.set(Some((paths, theme, review))));
    app.set_settings_page(SettingsPage::Data);
    app.invoke_open_editor(EditorKind::Settings);
    capture_window(w, "settings-paths");
    press(w, 880., 130.);
    press(w, 99., 83.);
    w.take_snapshot().unwrap();
    press(w, 550., 199.);
    press(w, 876., 36.);
    assert!(app.get_saving_settings() && app.get_editor_open());
    app.invoke_finish_settings_save(true);
    let (saved, theme, review) = result.take().unwrap();
    assert!(!review);
    assert_eq!(theme, 1);
    assert!(saved.claude.is_empty());
    assert_eq!(saved.codex, paths.codex);
    assert!(!app.get_editor_open());
    app.set_settings_page(SettingsPage::Data);
    app.invoke_open_editor(EditorKind::Settings);
    w.take_snapshot().unwrap();
    press(w, 839., 92.);
    assert!(!app.get_settings_dirty(), "the heading has no bulk reset");
    press(w, 880., 130.);
    press(w, 880., 171.);
    press(w, 876., 36.);
    assert!(app.get_saving_settings() && app.get_editor_open());
    app.invoke_finish_settings_save(true);
    let (reset, _, _) = result.take().unwrap();
    assert!(reset.claude.is_empty() && reset.codex.is_empty());
    app.invoke_open_editor(EditorKind::Settings);
    w.take_snapshot().unwrap();
    escape(w);
    assert!(!app.get_editor_open());
    assert!(result.take().is_none());
}

#[test]
fn all_and_custom_dates_remain_reachable_by_keyboard_and_in_narrow_windows() {
    let app = app(1000, 600);
    let w = app.window();
    let picked = Rc::new(Cell::new(-1));
    let out = picked.clone();
    app.on_select_range(move |period| out.set(period));
    let weak = app.as_weak();
    app.on_custom_range(move || {
        let app = weak.unwrap();
        app.set_start_date("2026-12-15".into());
        app.set_end_date("2026-12-21".into());
        app.invoke_open_editor(EditorKind::Dates);
    });
    let mut data = app.get_data();
    data.period = 3;
    app.set_data(data.clone());
    capture_window(w, "filter-all");
    // The focus outline on the All preset is the last stop before the date.
    let all_focused = || {
        let frame = w.take_snapshot().unwrap();
        let pixel = frame.as_slice()[55 * frame.width() as usize + 246];
        let ink = app.global::<Appearance>().get_accent();
        (pixel.r, pixel.g, pixel.b) == (ink.red(), ink.green(), ink.blue())
    };
    for _ in 0..18 {
        if all_focused() {
            break;
        }
        settings_key(w, Key::Tab);
    }
    assert!(all_focused());
    settings_key(w, " ");
    assert_eq!(picked.replace(-1), 3);
    settings_key(w, Key::Tab);
    settings_key(w, Key::Return);
    assert!(app.get_editor_open());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_editor_open());
    assert_eq!(app.get_data().period, 3);
    settings_key(w, " ");
    assert!(
        app.get_editor_open(),
        "focus returns to the date after Escape"
    );
    escape(w);
    data.period = -1;
    data.range_caption = "2025-12-31  —  2026-01-02".into();
    app.set_data(data);
    capture_window(w, "filter-custom");
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "filter-custom-narrow");
    press(w, 223., 68.);
    assert_eq!(picked.take(), 3);
    press(w, 125., 98.);
    assert!(app.get_editor_open());
    escape(w);
}

#[test]
fn main_date_presets_apply_immediately_without_changing_export_dates() {
    let app = app(1000, 600);
    let w = app.window();
    let picked = Rc::new(Cell::new(None));
    let out = picked.clone();
    app.on_select_range(move |index| out.set(Some(Range::PRESETS[index as usize])));
    app.on_select_export_range(|_| panic!("A main date choice must not affect exports"));
    app.on_apply_date_range(|_, _| panic!("Presets must not apply the typed dates"));
    app.set_file_data(DataView {
        period: "2025-12-30  —  2026-01-02".into(),
        ..Default::default()
    });
    app.set_start_date("2026-12-15".into());
    app.set_end_date("2026-12-21".into());
    for (scale_factor, width, height, english) in [
        (1., 1000, 600, false),
        (1.5, 1020, 780, false),
        (2., 1360, 1040, true),
    ] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        w.set_size(PhysicalSize::new(width, height));
        app.global::<Appearance>().set_english(english);
        let center = (
            width as f32 / scale_factor / 2.,
            height as f32 / scale_factor / 2.,
        );
        for (offset, range) in [
            (-125., Range::Today),
            (-20., Range::Week),
            (86., Range::Month),
            (187., Range::All),
        ] {
            app.invoke_open_editor(EditorKind::Dates);
            w.take_snapshot().unwrap();
            if range == Range::Today {
                capture_window(w, &format!("custom-presets-{width}"));
            }
            press(w, center.0 + offset, center.1 - 37.);
            assert!(!app.get_editor_open());
            assert_eq!(picked.take(), Some(range));
            assert_eq!(app.get_file_data().period, "2025-12-30  —  2026-01-02");
        }
    }
}

#[test]
fn dates_can_be_chosen_and_edited_without_stale_errors() {
    let app = app(950, 610);
    let w = app.window();
    slint_dialogs::hook_controls(&app);
    app.set_start_date("2026-12-15".into());
    app.set_end_date("2026-12-21".into());
    app.invoke_open_editor(EditorKind::Dates);
    capture_window(w, "dates");
    press(w, 440., 334.);
    capture_window(w, "calendar");
    assert!(app.get_editor_calendar().title.contains("12"));
    press(w, 330., 357.);
    capture_window(w, "dates-chosen");
    press(w, 658., 374.);
    assert!(!app.get_date_error().is_empty());
    assert!(app.get_editor_open());
    press(w, 440., 334.);
    w.take_snapshot().unwrap();
    press(w, 333., 342.);
    w.take_snapshot().unwrap();
    assert!(app.get_date_error().is_empty());
    escape(w);
    assert!(!app.get_editor_open());
}

#[test]
fn sync_icons_keep_their_anchor_across_hover_status_and_elapsed_time() {
    let ui = app(1000, 600);
    let tray = QuickPanel::new().unwrap();
    let w = tray.window();
    w.dispatch_event(WindowEvent::WindowActiveChanged(true));
    // The first dark stroke inside each action belongs to its sync glyph.
    let icon = |window: &slint::Window, start: usize, end: usize, scale: f32| {
        let frame = window.take_snapshot().unwrap();
        let px = |v: usize| (v as f32 * scale) as usize;
        (px(start)..px(end))
            .find(|&x| {
                (px(14)..px(34)).any(|y| {
                    let p = frame.as_slice()[y * frame.width() as usize + x];
                    p.r < 150 && p.g < 165
                })
            })
            .expect("visible sync icon")
    };
    for (width, scale) in [(344, 1.), (250, 1.), (344, 1.5), (344, 2.)] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        w.set_size(PhysicalSize::new(
            (width as f32 * scale) as u32,
            (436. * scale) as u32,
        ));
        let position = || icon(w, if width < 295 { 82 } else { 114 }, width - 50, scale);
        let anchor = position();
        for (activity, busy) in [
            ("14:39 已检查", false),
            ("部分记录已跳过", false),
            ("同步中…", true),
            ("用量库格式不兼容\n报表读取失败", false),
        ] {
            tray.set_data(QuickData {
                activity: activity.into(),
                busy,
                ..Default::default()
            });
            assert_eq!(position(), anchor, "{activity} at {width} × {scale}");
            w.dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(width as f32 - 75., 24.),
            });
            assert_eq!(position(), anchor, "hover over {activity}");
            w.dispatch_event(WindowEvent::PointerExited);
            assert_eq!(position(), anchor, "leave {activity}");
        }
        if scale == 1. {
            capture_window(w, &format!("tray-long-status-{width}"));
        }
    }
    // Keyboard traversal reaches settings first, then the same sync target.
    let activated = Rc::new(Cell::new(false));
    let out = activated.clone();
    tray.on_sync_now(move || out.set(true));
    let anchor = icon(w, 154, 290, 2.);
    for key in [Key::Tab, Key::Tab, Key::Return] {
        w.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        w.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        assert_eq!(icon(w, 154, 290, 2.), anchor);
    }
    assert!(activated.get());
    let main = ui.window();
    let mut data = ui.get_data();
    for width in [680, 1000] {
        main.set_size(PhysicalSize::new(width, 600));
        let start = if width == 680 { 418 } else { 730 };
        let position = || icon(main, start, start + 45, 1.);
        let anchor = position();
        for text in [
            "同步中…",
            "同步中 9 秒",
            "同步中 10 秒",
            "同步中 59:59",
            "已用 1:00:00",
            "",
        ] {
            data.busy = !text.is_empty();
            ui.set_data(data.clone());
            ui.set_sync_feedback(SyncFeedback {
                button: text.into(),
                ..Default::default()
            });
            assert_eq!(position(), anchor, "{text} at {width}");
        }
    }
}

#[test]
fn sync_timer_preserves_filters_chart_footer_and_the_details_button() {
    use crate::app::{SyncMode, SyncRun, SyncStep};
    use std::time::Instant;

    let app = app(1000, 600);
    let w = app.window();
    let started = Instant::now();
    let run = SyncRun {
        mode: SyncMode::Automatic,
        full: false,
        started,
        previous: Some(Duration::from_secs(77)),
    };
    let update = |seconds| {
        let status = SyncStatus::Progress {
            run,
            step: SyncStep::Reading {
                source: Source::Claude,
                files: 5234,
                total: Some(16004),
            },
            changes: 10325,
        };
        app.set_sync_feedback(
            sync_status::feedback(&status, started + Duration::from_secs(seconds)).0,
        );
        w.take_snapshot().unwrap()
    };
    let mut data = app.get_data();
    data.comparison.current = "2026-12-15 — 2026-12-21".into();
    data.comparison.tokens.summary = "+20.0%".into();
    data.status = "".into();
    app.set_data(data.clone());
    let before = w.take_snapshot().unwrap();
    data.busy = true;
    data.comparison.tokens.reason = "暂无法比较".into();
    data.comparison.tokens.reason = "正在同步，完成后再比较".into();
    app.set_data(data.clone());
    let short = update(0);
    assert!(short.as_slice()[560000..] == before.as_slice()[560000..]);
    let busy = update(1);
    assert!(busy.as_slice()[560000..] != short.as_slice()[560000..]);
    let tick = update(2);
    assert!(tick.as_slice()[48000..] == busy.as_slice()[48000..]);
    assert!(tick.as_slice()[..48000] != busy.as_slice()[..48000]);
    let clicks = Rc::new(Cell::new(0));
    let count = clicks.clone();
    app.on_sync_now(move || count.set(count.get() + 1));
    let opened = Rc::new(Cell::new(false));
    let out = opened.clone();
    app.on_sync_details(move || out.set(true));
    press(w, 752., 24.);
    assert_eq!(clicks.get(), 0);
    press(w, 834., 24.);
    assert!(opened.get());
    press(w, 876., 579.);
    assert!(app.get_comparison_open());
    app.invoke_reset_analysis();
    w.set_size(PhysicalSize::new(680, 520));
    update(3599);
    capture_window(w, "sync-narrow");
    app.global::<Appearance>().set_dark(true);
    update(3723);
    capture_window(w, "sync-dark");
    press(w, 600., 308.);
    assert!(app.get_comparison_open());
    app.invoke_reset_analysis();
    w.set_size(PhysicalSize::new(1000, 600));
    data.busy = false;
    app.set_sync_feedback(SyncFeedback::default());
    app.set_data(data);
    w.take_snapshot().unwrap();
    press(w, 752., 24.);
    assert_eq!(clicks.get(), 1);
}

#[test]
fn sync_tool_switch_and_copy_use_the_displayed_source() {
    let app = app(950, 610);
    let w = app.window();
    app.set_sync_tools(list(Source::ALL.iter().map(|s| s.label().into()).collect()));
    let path = r"D:\合成 数据\Codex\sessions";
    app.set_sync_details_view(SyncDetailsView {
        open: true,
        tool_index: 1,
        tool_status: list(
            [
                "检查完成",
                "检查完成",
                "检查完成",
                "未找到日志",
                "未找到日志",
            ]
            .map(Into::into)
            .to_vec(),
        ),
        tool_warning: list(vec![false; 5]),
        tool_success: list(
            [
                "2026-12-21 14:32:07",
                "2026-12-21 14:32:07",
                "2026-12-21 14:32:07",
                "",
                "",
            ]
            .map(Into::into)
            .to_vec(),
        ),
        scope: "主窗口日期 · 2026-12-15 — 2026-12-21".into(),
        status: "检查完成".into(),
        counts: "检查 267 个文件（85 个压缩）".into(),
        checked: "2026-12-21 14:32:07".into(),
        last_success: "2026-12-21 14:32:07".into(),
        coverage: "2026-10-01 — 2026-12-21".into(),
        date_hint: "所选日期范围内有记录".into(),
        paths: path.into(),
        ..Default::default()
    });
    let tool = Rc::new(Cell::new(-1));
    let out = tool.clone();
    app.on_select_sync_tool(move |index| out.set(index));
    capture_window(w, "sync");
    let checked = app.get_sync_details_view();
    let data = app.get_data();
    app.set_data(OverviewData {
        status: "".into(),
        ..data.clone()
    });
    app.set_sync_details_view(SyncDetailsView {
        counts: "".into(),
        status: "尚无检查结果".into(),
        ..checked.clone()
    });
    w.take_snapshot().unwrap();
    press(w, 580., 206.); // Select Codex and disclose its path.
    w.take_snapshot().unwrap();
    press(w, 529., 360.);
    capture_window(w, "sync-path");
    press(w, 843., 410.);
    assert_eq!(COPIED.take(), path);
    app.set_data(data);
    app.set_sync_details_view(checked);
    w.take_snapshot().unwrap();
    press(w, 843., 410.);
    assert_eq!(COPIED.take(), path);
    press(w, 552., 168.);
    assert_eq!(tool.get(), 0);
    press(w, 715., 549.);
    w.take_snapshot().unwrap();
    assert!(app.get_editor_open());
    assert_eq!(app.get_settings_page(), SettingsPage::Data);
    escape(w);
    assert!(!app.get_editor_open() && app.get_sync_details_view().open);
    app.set_sync_details_view(SyncDetailsView {
        checked: Default::default(),
        incremental: "12-21 14:32 · 423 毫秒".into(),
        full: "12-21 08:15 · 12.7 秒".into(),
        next_full: "2026-12-22 08:15:03".into(),
        ..app.get_sync_details_view()
    });
    press(w, 535., 549.);
    w.take_snapshot().unwrap();
    capture_window(w, "sync-history");
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "sync-history-narrow");
}

#[test]
fn composition_uses_the_overview_report_and_separate_denominators() {
    use crate::domain::{CacheSample, FeeDetails, Report};
    use slint::Model;
    let app = app(1000, 600);
    hook_analysis_navigation(&app);
    let w = app.window();
    let totals = Totals {
        records: 100_000,
        input: Some(15_600_000),
        fresh_input: Some(13_500_000),
        cache_read: Some(2_000_000),
        cache_write: Some(100_000),
        output: Some(1_400_000),
        total: Some(17_000_000),
        cache_sample: CacheSample {
            records: 100_000,
            input: 15_600_000,
            read: 2_000_000,
        },
        estimated_usd: Some(58_150_000_000_000),
        ..Default::default()
    };
    let mut data = app.get_data();
    data.summary = usage_summary(Some(&totals));
    let report = Report {
        totals,
        fees: FeeDetails {
            reference_usd: Some(58_150_000_000_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut main = Main::new();
    main.apply_report(Query::default(), Box::new(report), Default::default());
    data.fees = fee_view(&main, &SyncStatus::Finished(Default::default()));
    assert_eq!(data.summary.cache_rate, "12.8%");
    assert_eq!(data.fees.parts.row_data(1).unwrap().share, "11.8%");
    assert_eq!(data.fees.reference, data.summary.spent);
    app.set_data(data);
    open_composition(&app);
    capture_window(w, "composition-priced");
    assert_eq!(app.get_data().fees.token_value, "1700.00万");
    // A comparison opens a filtered session browser, not the whole report.
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_composition_open());
    press(w, 117., 24.);
    w.take_snapshot().unwrap();
    press(w, 166., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    let mut scoped = app.get_data();
    scoped.analysis = AnalysisView {
        open: true,
        filtered: true,
        scope: "近 7 天 · Codex CLI · gpt-5.4".into(),
        ..Default::default()
    };
    app.set_data(scoped);
    capture_window(w, "analysis-from-comparison");
    // The scoped browser has its own Back action instead of report tabs.
    assert!(!app.get_composition_open());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open() && !app.get_data().analysis.open);
}

#[test]
fn composition_preserves_the_route_to_settings_and_ranking() {
    let app = app(1000, 600);
    hook_analysis_navigation(&app);
    let w = app.window();
    let mut data = app.get_data();
    data.summary.cache_records = "18".into();
    data.fees = FeeView {
        available: true,
        parts: token_parts_view(&Totals {
            records: 28,
            input: Some(1_060_000),
            fresh_input: Some(362_000),
            cache_read: Some(636_000),
            cache_write: Some(62_000),
            output: Some(188_000),
            total: Some(1_248_000),
            ..Default::default()
        })
        .0,
        data_range: "数据覆盖 2026-12-15 — 2026-12-21".into(),
        recorded: "$2.40".into(),
        reference: "$10.40".into(),
        review_enabled: true,
        review_amount: "$0.00 · 3 条".into(),
        ..Default::default()
    };
    app.set_data(data);
    open_composition(&app);
    capture_window(w, "composition");
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "composition-narrow");
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(1000, 600));
    capture_window(w, "composition-dark");
    app.global::<Appearance>().set_dark(false);
    w.take_snapshot().unwrap();
    press(w, 917., 205.);
    w.take_snapshot().unwrap();
    assert!(app.get_editor_open());
    assert_eq!(app.get_settings_page(), SettingsPage::Data);
    escape(w);
    assert!(!app.get_editor_open() && app.get_composition_open());
    press(w, 51., 68.);
    w.take_snapshot().unwrap();
    press(w, 108., 205.);
    w.take_snapshot().unwrap();
    assert!(app.get_data().analysis.directory && !app.get_composition_open());
    press(w, 108., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_composition_open());
    press(w, 50., 68.);
    w.take_snapshot().unwrap();
    press(w, 45., 205.);
    w.take_snapshot().unwrap();
    assert!(!app.get_data().analysis.directory && !app.get_composition_open());
}

#[test]
fn narrow_dialogs_keep_their_contents_and_close_only_the_top_layer() {
    let app = app(680, 520);
    let w = app.window();
    app.global::<Appearance>().set_dark(true);
    app.invoke_settings(SettingsPage::Data);
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        pending: true,
        period: "近 30 天".into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        summary: "全部".into(),
        details: "Codex CLI · gpt-5.4".into(),
        ..Default::default()
    });
    capture_window(w, "data-narrow");
    assert!(app.invoke_dismiss_dialog());
    assert!(!app.get_editor_open());
    app.invoke_settings(SettingsPage::General);
    capture_window(w, "settings-narrow");
    press(w, 91., 127.);
    capture_window(w, "settings-data-narrow");
    assert!(app.get_data_settings_open());
    assert_eq!(app.get_settings_page(), SettingsPage::Data);
    press(w, 90., 83.);
    w.take_snapshot().unwrap();
    press(w, 592., 295.);
    capture_window(w, "about-narrow");
    assert!(app.invoke_dismiss_dialog());
    assert!(!app.get_editor_open());
    assert!(!app.invoke_dismiss_dialog());
}

#[test]
fn workspace_directory_filter_keeps_the_inference_checkbox_without_agent_actions() {
    let app = app(1120, 664);
    let mut data = app.get_data();
    data.analysis = AnalysisView {
        open: true,
        directory: true,
        can_infer: true,
        include_inferred: true,
        scope: "近 7 天 · Gemini CLI".into(),
        ..Default::default()
    };
    let action = Rc::new(Cell::new(0));
    let out = action.clone();
    app.on_analysis_action(move |code| out.set(code));
    app.set_data(data);
    app.window().take_snapshot().unwrap();
    press(app.window(), 28., 635.);
    assert_eq!(action.get(), -1);
    press(app.window(), 790., 205.);
    assert_eq!(action.get(), -6);
}

#[test]
fn attribution_counts_are_available_on_hover_and_keyboard_focus_without_breaking_sort() {
    let app = app(680, 520);
    let w = app.window();
    let mut data = app.get_data();
    data.analysis = AnalysisView {
        open: true,
        sort: GroupSort::Cost,
        share: "75.0%".into(),
        share_note: "93.60万 / 124.80万".into(),
        summary: data.summary.clone(),
        ..Default::default()
    };
    let action = Rc::new(Cell::new(-1));
    let out = action.clone();
    app.on_analysis_action(move |code| out.set(code));
    app.set_data(data);
    let note = || {
        let frame = w.take_snapshot().unwrap();
        frame.as_slice().as_chunks::<680>().0[148..173]
            .iter()
            .flat_map(|row| row[29..158].iter().copied())
            .collect::<Vec<_>>()
    };
    let normal = note();
    w.dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(72., 135.),
    });
    let hovered = note();
    assert!(hovered != normal);
    capture_window(w, "attribution-hover");
    w.dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(320., 330.),
    });
    assert!(note() == normal);
    assert!(
        (0..30).any(|_| {
            settings_key(w, Key::Tab);
            note() == hovered
        }),
        "the token card should reveal the same counts on focus"
    );
    capture_window(w, "attribution-focus");
    assert_eq!(action.get(), -1);
    settings_key(w, Key::Return);
    assert_eq!(action.get(), 5);
}

#[test]
fn directory_sort_evidence_and_back_use_distinct_actions() {
    let app = app(1120, 664);
    let w = app.window();
    let mut data = app.get_data();
    data.analysis = AnalysisView {
        open: true,
        directory: true,
        can_infer: true,
        include_inferred: true,
        include_agents: true,
        scope: "近 7 天".into(),
        summary: UsageSummary {
            total: "124.8万".into(),
            spent: "$12.80".into(),
            records: "28".into(),
            cache_rate: "60.0%".into(),
            cache_records: "28".into(),
            ..Default::default()
        },
        group_note: "4 个目录".into(),
        share: "90.0%".into(),
        share_note: "112.3万 / 124.8万".into(),
        coverage: "直接确认 92.3万  ·  按会话推断 12.0万  ·  按轮次推断 8.0万 Token".into(),
        page: t::item_count(4).into(),
        review_button: "人工确认 (2)".into(),
        rows: list(
            [
                (
                    r"C:\开发工作区\LiteToken",
                    "Codex CLI",
                    "54.3万",
                    "$5.75",
                    "直接确认",
                ),
                (
                    r"D:\工作目录\桌面客户端",
                    "Claude Code",
                    "38.0万",
                    "$4.05",
                    "直接确认",
                ),
                (
                    r"C:\开发工作区\工具箱",
                    "Codex CLI",
                    "20.0万",
                    "$2.20",
                    "推断 · 会话 4 / 轮次 2",
                ),
                ("未归属", "多来源", "12.5万", "$0.80", ""),
            ]
            .map(|(title, tool, tokens, cost, evidence)| AnalysisLine {
                title: title.into(),
                tokens: tokens.into(),
                cost: cost.into(),
                evidence: evidence.into(),
                inferred: evidence.starts_with("推断"),
                enabled: true,
                description: format!("{tool}  ·  7 条").into(),
                first_seen: t::first_seen("2026-12-15 11:35").into(),
                last_date: "2026-12-21".into(),
                last_time: "14:30:00".into(),
                ..Default::default()
            })
            .to_vec(),
        ),
        ..Default::default()
    };
    let action = Rc::new(Cell::new(-9));
    let out = action.clone();
    app.on_analysis_action(move |code| out.set(code));
    app.set_data(data.clone());
    capture_window(w, "directory-wide");
    press(w, 165., 205.);
    capture_window(w, "directory-evidence");
    escape(w);
    assert_eq!(action.get(), -9, "Esc closes the evidence only");
    press(w, 390., 131.);
    assert_eq!(action.replace(-9), 6, "cost card sorts the list");
    press(w, 685., 131.);
    press(w, 914., 131.);
    assert_eq!(action.get(), -9, "records and cache cards are read-only");
    press(w, 1006., 205.);
    assert_eq!(action.get(), 6);
    press(w, 805., 205.);
    assert_eq!(action.get(), -6);
    data.analysis.sort = GroupSort::Recent;
    app.set_data(data.clone());
    w.dispatch_event(WindowEvent::PointerExited);
    capture_window(w, "directory-recent");
    press(w, 145., 131.);
    assert_eq!(action.get(), 5, "Token card can leave recent sorting");
    press(w, 410., 131.);
    assert_eq!(action.get(), 6, "cost card can leave recent sorting");
    press(w, 896., 205.);
    assert_eq!(action.get(), 5);
    data.analysis.can_back = true;
    data.analysis.can_infer = false;
    data.analysis.directory = false;
    data.analysis.can_name = true;
    data.analysis.parent_title = "LiteToken".into();
    data.analysis.directory_path = r"C:\开发工作区\LiteToken".into();
    data.analysis.share = "4".into();
    data.analysis.share_note = "".into();
    app.set_data(data);
    w.take_snapshot().unwrap();
    press(w, 1030., 68.);
    w.take_snapshot().unwrap();
    escape(w);
    assert_eq!(action.get(), 5, "first Escape cancels naming");
    w.take_snapshot().unwrap();
    escape(w);
    assert_eq!(action.get(), 1);
}

#[test]
fn detail_headers_and_paging_survive_scale_changes() {
    let app = app(680, 520);
    let window = app.window();
    let sort = Rc::new(Cell::new(-1));
    let out = sort.clone();
    app.on_sort_usage(move |i| out.set(i));
    let page = Rc::new(Cell::new(0));
    let out = page.clone();
    app.on_usage_page_step(move |direction| out.set(direction));
    app.set_usage_details(details());
    for (factor, width, height, name) in [
        (1.5, 1020, 780, "details-150"),
        (2., 1360, 1040, "details-200"),
    ] {
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: factor,
        });
        window.set_size(PhysicalSize::new(width, height));
        capture_window(window, name);
        press(window, 588., 180.);
        assert_eq!(sort.replace(-1), 1);
        press(window, 616., 489.);
        assert_eq!(page.replace(0), 1);
    }
}

#[test]
fn startup_error_remains_dismissible_without_a_dashboard() {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let dialog = StartupError::new().unwrap();
    let window = dialog.window();
    window.set_size(PhysicalSize::new(460, 226));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    dialog.set_message("无法打开本地用量库，请检查目录是否可写。".into());
    let dismissed = Rc::new(Cell::new(false));
    let out = dismissed.clone();
    dialog.on_dismiss(move || out.set(true));
    capture_window(window, "startup-error");
    escape(window);
    assert!(dismissed.get());
}

#[test]
fn tray_empty_hints_preserve_period_and_main_window_actions() {
    use crate::app::SyncSummary;
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let tray = QuickPanel::new().unwrap();
    let w = tray.window();
    let actions = Rc::new(Cell::new(-1));
    let out = actions.clone();
    tray.on_select_range(move |index| out.set(index));
    let out = actions.clone();
    tray.on_open_main(move || out.set(4));
    let empty = crate::domain::Report::default();
    let surface = Surface::default();
    let status = SyncStatus::Finished(SyncSummary::default());
    tray.set_data(QuickData {
        hint: sync_status::empty_report(&surface, Some(&empty), &status, false, false),
        activity: t::sources_missing().into(),
        summary: usage_summary(Some(&empty.totals)),
        empty: "当前范围暂无记录".into(),
        ..Default::default()
    });
    for (width, height, scale) in [(344, 460, 1.), (250, 350, 1.), (250, 350, 2.)] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        w.set_size(PhysicalSize::new(
            (width as f32 * scale) as u32,
            (height as f32 * scale) as u32,
        ));
        capture_window(w, &format!("tray-empty-{width}-{scale}"));
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(width as f32 - 85., 18.),
        });
        capture_window(w, &format!("tray-source-hover-{width}-{scale}"));
        press(w, width as f32 - 42., 60.);
        assert_eq!(actions.replace(-1), 3);
        press(w, 55., height as f32 - 22.);
        assert_eq!(actions.replace(-1), 4);
    }
}

#[test]
fn tray_today_keeps_the_cache_summary_when_switching_trends() {
    use crate::domain::{CacheSample, Period, Report, Totals};
    use crate::pricing::UNITS_PER_USD;
    use crate::ui::{DisplayedReport, Quick, slint_quick};
    use slint::Model;

    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let tray = QuickPanel::new().unwrap();
    let window = tray.window();
    window.set_size(PhysicalSize::new(344, 436));
    let date = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
    let weights = [
        0, 0, 2, 0, 0, 0, 0, 0, 3, 0, 26, 125, 166, 12, 74, 141, 232, 79, 110, 30, 0, 0, 0, 0,
    ];
    let counts = |n: u64| Totals {
        records: 5 * n,
        estimated_usd: Some(84 * UNITS_PER_USD / 100 * u128::from(n)),
        fresh_input: Some(14_400 * n),
        cache_write: Some(1_700 * n),
        cache_read: Some(1_650_000 * n),
        input: Some(1_666_100 * n),
        output: Some(2_400 * n),
        total: Some(1_668_500 * n),
        cache_sample: CacheSample {
            records: 5 * n,
            input: 1_666_100 * u128::from(n),
            read: 1_650_000 * u128::from(n),
        },
        ..Default::default()
    };
    let totals = counts(weights.iter().sum());
    let report = Report {
        series: vec![Period {
            date,
            totals: totals.clone(),
        }],
        totals,
        hourly: weights.map(counts).to_vec(),
        ..Default::default()
    };
    let mut quick = Quick {
        surface: Surface::default(),
        range: Range::Today,
        metric: Metric::Tokens,
        report: Some(DisplayedReport {
            query: Query {
                start: Some(date),
                end: Some(date),
                ..Default::default()
            },
            data: Box::new(report),
            version: Default::default(),
        }),
    };
    for (metric, name, tooltip) in [
        (Metric::Tokens, "tray-today", "3.9亿 Token"),
        (Metric::Records, "tray-records", "1,160 条"),
        (Metric::Cost, "tray-cost", "$194.88"),
    ] {
        quick.metric = metric;
        let mut data = slint_quick::report_view(&quick);
        data.activity = "19:30 已检查".into();
        assert_eq!(data.summary.cache_rate, "99.0%");
        assert_eq!(data.summary.cache_records, "5,000");
        assert_eq!(data.bars.row_data(16).unwrap().value, tooltip);
        tray.set_data(data);
        capture_window(window, name);
        press(window, 243., 324.);
        window.take_snapshot().unwrap();
        let point = slint_quick::selected_period(&tray).expect("pinned tray hour");
        assert_eq!((point.start, point.end), (date, date));
        assert_eq!(point.hour, Some(16));
    }
}

#[test]
fn tray_switches_period_and_metric_and_keeps_all_actions_reachable() {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let tray = QuickPanel::new().unwrap();
    let window = tray.window();
    let (width, height) = crate::ui::slint_quick::POPUP_SIZE;
    window.set_size(PhysicalSize::new(width as u32, height as u32));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let pressed = Rc::new(Cell::new(-1));
    let out = pressed.clone();
    tray.on_select_range(move |i| out.set(i));
    let out = pressed.clone();
    tray.on_select_metric(move |metric| {
        out.set(match metric {
            Metric::Tokens => 4,
            Metric::Records => 5,
            Metric::Cost => 6,
            Metric::Cache => panic!("tray cache card must remain read-only"),
        })
    });
    let out = pressed.clone();
    tray.on_sync_now(move || out.set(7));
    let out = pressed.clone();
    tray.on_open_main(move || out.set(8));
    let out = pressed.clone();
    tray.on_quit(move || out.set(9));
    let out = pressed.clone();
    tray.on_settings(move || out.set(10));
    let check = |x, y, expected| {
        press(window, x, y);
        assert_eq!(pressed.replace(-1), expected, "coordinate {x},{y}");
    };
    let amounts = [
        0, 1, 2, 3, 1, 0, 0, 1, 0, 2, 1, 0, 1, 0, 0, 0, 2, 3, 6, 42, 45, 19, 70, 37, 210, 72, 124,
        520, 356, 182, 331, 411,
    ];
    let mut data = QuickData {
        period: 3,
        activity: "14:32 已检查".into(),
        summary: large_summary(),
        peak: "52.0亿".into(),
        peak_index: 27,
        middle: "26.0亿".into(),
        zero: "0".into(),
        labels: list(["3/24", "6/23", "9/22", "12/22"].map(Into::into).to_vec()),
        bars: list(
            amounts
                .into_iter()
                .enumerate()
                .map(|(i, n)| {
                    let first = NaiveDate::from_ymd_opt(2026, 3, 24).unwrap();
                    let edge = |slot: usize| first + Days::new((slot * 274).div_ceil(32) as u64);
                    let (date, value) = TrendBar {
                        start: edge(i),
                        end: edge(i + 1).pred_opt().unwrap(),
                        value: Some(n as u128 * 10_000_000),
                    }
                    .tooltip(Metric::Tokens);
                    QuickBar {
                        ratio: n as f32 / 520.0,
                        present: n > 0,
                        date: date.into(),
                        interval: format!(
                            "{}–{}",
                            super::super::view::short_date(edge(i)),
                            super::super::view::short_date(edge(i + 1).pred_opt().unwrap())
                        )
                        .into(),
                        value: value.into(),
                        start_day: edge(i).num_days_from_ce(),
                        end_day: edge(i + 1).pred_opt().unwrap().num_days_from_ce(),
                    }
                })
                .collect(),
        ),
        ..Default::default()
    };
    tray.set_data(data.clone());
    capture_window(window, "tray-all");
    let plain = window.take_snapshot().unwrap();
    let point = slint::LogicalPosition::new(278., 322.);
    window.dispatch_event(WindowEvent::PointerMoved { position: point });
    capture_window(window, "tray-hover");
    assert!(plain.as_bytes() != window.take_snapshot().unwrap().as_bytes());
    press(window, point.x, point.y);
    window.dispatch_event(WindowEvent::PointerExited);
    assert!(plain.as_bytes() != window.take_snapshot().unwrap().as_bytes());
    let point_range = crate::ui::slint_quick::selected_period(&tray).unwrap();
    assert!(point_range.end > point_range.start && point_range.hour.is_none());
    press(window, point.x, point.y);
    window.dispatch_event(WindowEvent::PointerExited);
    assert!(plain.as_bytes() == window.take_snapshot().unwrap().as_bytes());
    assert!(crate::ui::slint_quick::selected_period(&tray).is_none());
    for (index, x) in [52., 130., 208., 288.].into_iter().enumerate() {
        check(x, 63., index as i32);
    }
    for (x, y, action) in [
        (55., 132., 4),
        (255., 132., 6),
        (62., 210., 5),
        (248., 210., -1),
        (165., 25., 7),
        (61., 413., 8),
        (294., 413., 9),
        (319., 25., 10),
    ] {
        check(x, y, action);
    }
    for (scale_factor, w, h, name) in [
        (1.5, 516, 654, "tray-150"),
        (2., 688, 872, "tray-200"),
        (1., 344, 436, "tray-100"),
    ] {
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        window.set_size(PhysicalSize::new(w, h));
        window.dispatch_event(WindowEvent::PointerExited);
        capture_window(window, name);
        check(52., 63., 0);
        check(65., 133., 4);
        check(65., 211., 5);
        check(244., 211., -1);
        check(253., 133., 6);
        check(165., 25., 7);
        check(294., 412., 9);
        check(319., 25., 10);
    }
    data.busy = true;
    data.activity = "同步中…".into();
    tray.set_data(data.clone());
    window.dispatch_event(WindowEvent::PointerExited);
    tray.global::<Appearance>().set_dark(true);
    capture_window(window, "tray-all-dark");
    check(165., 23., -1);
    data.busy = false;
    data.activity = "日志读取异常".into();
    tray.set_data(data);
    window.set_size(PhysicalSize::new(250, 350));
    capture_window(window, "tray-compact");
    check(94., 16., 7);
    check(44., 329., 8);
    check(211., 329., 9);
    check(233., 16., 10);
}

#[test]
fn comparison_explains_disjoint_and_reweighted_groups_in_both_languages() {
    use crate::domain::{
        Breakdown, CacheSample, ComparisonPeriod, ComparisonStatus, PeriodComparison, Report,
    };
    use crate::ui::comparison::report_view;
    let app = app(1000, 600);
    let w = app.window();
    let period = |day, groups: &[(&str, u128, u128)]| {
        let start = NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let mut p = ComparisonPeriod {
            start,
            end: start + chrono::Days::new(1),
            ..Default::default()
        };
        for &(name, read, input) in groups {
            let total = input as u64;
            let totals = Totals {
                records: 1,
                total: Some(total),
                estimated_usd: Some(0),
                cache_sample: CacheSample {
                    records: 1,
                    input,
                    read,
                },
                ..Default::default()
            };
            p.totals.records += 1;
            *p.totals.total.get_or_insert(0) += total;
            p.totals.estimated_usd = Some(0);
            p.totals.cache_sample.input += input;
            p.totals.cache_sample.read += read;
            p.totals.cache_sample.records += 1;
            p.models.push(Breakdown {
                name: name.into(),
                totals,
            });
        }
        p.sources = p.models.clone();
        p
    };
    let mut main = Main::new();
    for (english, tag) in [(false, "zh"), (true, "en")] {
        app.global::<Appearance>().set_english(english);
        if english {
            Language::English
        } else {
            Language::SimplifiedChinese
        }
        .activate();
        for (kind, previous, current) in [
            (
                "disjoint",
                period(21, &[("A", 80, 100)]),
                period(22, &[("B", 20, 100)]),
            ),
            (
                "weighted",
                period(21, &[("A", 810, 900), ("B", 30, 100)]),
                period(22, &[("A", 90, 100), ("B", 270, 900)]),
            ),
            (
                "offset",
                period(21, &[("A", 80, 100), ("B", 20, 100)]),
                period(22, &[("A", 20, 100), ("B", 80, 100)]),
            ),
        ] {
            let mut data = app.get_data();
            data.metric = Metric::Cache;
            data.by_model = true;
            data.sources = list(vec![t::all_tools().into()]);
            data.models = list(vec![t::all_models().into()]);
            data.range_caption = "2026-12-22".into();
            data.summary = usage_summary(Some(&current.totals));
            main.apply_report(
                Query::default(),
                Box::new(Report {
                    totals: current.totals.clone(),
                    comparison: Some(Box::new(PeriodComparison {
                        current,
                        previous,
                        status: ComparisonStatus::Ready,
                    })),
                    ..Default::default()
                }),
                Default::default(),
            );
            data.comparison =
                report_view(&main, &SyncStatus::Finished(Default::default()), |_| None);
            app.set_data(data);
            w.set_size(PhysicalSize::new(1000, 600));
            capture_window(w, &format!("rate-{tag}-{kind}-overview"));
            press(w, 130., 580.);
            assert!(app.get_comparison_open());
            w.dispatch_event(WindowEvent::PointerExited);
            capture_window(w, &format!("rate-{tag}-{kind}"));
            w.set_size(PhysicalSize::new(680, 520));
            capture_window(w, &format!("rate-{tag}-{kind}-small"));
            if kind == "weighted" {
                press(w, 405., 68.);
                capture_window(w, &format!("rate-{tag}-inputs"));
                escape(w);
                w.take_snapshot().unwrap();
            }
            escape(w);
            assert!(!app.get_comparison_open());
        }
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn session_charge_keeps_the_original_row_after_scrolling_and_escape() {
    let app = app(1000, 600);
    let w = app.window();
    let mut data = app.get_data();
    data.analysis = AnalysisView {
        open: true,
        events: true,
        can_back: true,
        parent_title: "合成会话".into(),
        scope: "2026-12-21".into(),
        summary: usage_summary(Some(&Totals {
            total: Some(14_400),
            records: 12,
            estimated_usd: Some(36_000_000_000),
            cache_sample: crate::domain::CacheSample {
                records: 12,
                input: 14_400,
                read: 0,
            },
            ..Default::default()
        })),
        rows: list(
            (0..12)
                .map(|i| AnalysisLine {
                    title: format!("gpt-5.4 · {i}").into(),
                    description: format!("Codex CLI · 2026-12-21 14:{i:02}:30").into(),
                    tokens: "1,200".into(),
                    cost: "$0.003".into(),
                    enabled: true,
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    };
    app.set_data(data);
    let weak = app.as_weak();
    let selected = Rc::new(Cell::new(None));
    let index = selected.clone();
    app.on_analysis_action(move |code| {
        assert!(code >= 10);
        index.set(Some(code - 10));
        weak.unwrap().invoke_show_record_fee(
            code - 10,
            RecordFeeView {
                model: "gpt-5.4".into(),
                context: format!("Codex CLI · 2026-12-21 14:{:02}:30", code - 10).into(),
                session: "合成会话 · 回归核对长名称、日期、计数和各分项费用 "
                    .repeat(5)
                    .into(),
                note: t::api_estimate().into(),
                total: "$0.003".into(),
                counts: RecordCounts {
                    input: "1,200".into(),
                    output: "0".into(),
                    cache_write: "0".into(),
                    cache_read: "0".into(),
                },
                parts: list(
                    [
                        (t::fresh_input(), "1,200", "$2.5", "$0.003"),
                        (t::output(), "0", "$15", "$0.00"),
                        (t::cache_read(), "0", "$0.25", "$0.00"),
                        (t::regular_write(), "0", "—", "$0.00"),
                    ]
                    .map(|(label, count, rate, subtotal)| RecordFeePart {
                        label: label.into(),
                        count: count.into(),
                        rate: rate.into(),
                        subtotal: subtotal.into(),
                    })
                    .to_vec(),
                ),
            },
        );
    });
    for (width, height, y) in [(1000, 600, 495.), (680, 520, 415.)] {
        w.set_size(PhysicalSize::new(width, height));
        w.take_snapshot().unwrap();
        press(w, 200., y);
        let first = selected.take().unwrap();
        assert_eq!(app.get_inline_row(), first);
        capture_window(w, &format!("session-fee-{width}"));
        settings_key(w, Key::DownArrow);
        capture_window(w, &format!("session-fee-scroll-{width}"));
        escape(w);
        w.take_snapshot().unwrap();
        assert!(!app.get_record_fee_open());
        settings_key(w, Key::Return);
        assert_eq!(selected.take(), Some(first));
        escape(w);
        w.take_snapshot().unwrap();
        press(w, 200., y);
        assert_eq!(selected.take(), Some(first));
        escape(w);
        w.take_snapshot().unwrap();
    }
}

#[test]
fn source_issues_keep_repair_in_context_with_the_last_result() {
    let app = app(680, 520);
    let w = app.window();
    app.set_sync_tools(list(Source::ALL.iter().map(|s| s.label().into()).collect()));
    for (language, tag) in [
        (Language::English, "en"),
        (Language::SimplifiedChinese, "zh"),
    ] {
        language.activate();
        app.global::<Appearance>()
            .set_english(language == Language::English);
        let mut data = app.get_data();
        data.activity = t::checked_time("14:32").into();
        data.status = t::sync_stale().into();
        app.set_data(data);
        app.set_sync_details_view(SyncDetailsView {
            open: true,
            tool_index: 1,
            tool_status: list(
                [
                    t::checked(),
                    t::logs_error(),
                    t::conflicts(),
                    t::no_logs(),
                    t::unavailable_path(),
                ]
                .map(Into::into)
                .to_vec(),
            ),
            tool_warning: list(vec![false, true, true, false, true]),
            tool_success: list(
                ["2026-12-21 14:32:07", "", "", "", ""]
                    .map(Into::into)
                    .to_vec(),
            ),
            status: t::logs_error().into(),
            recovery: t::fix_source_read().into(),
            warning: true,
            scope: t::scope_dates("2026-12-15 — 2026-12-21").into(),
            checked: "2026-12-21 14:32:07".into(),
            last_success: "2026-12-20 10:24:19".into(),
            counts: format!("{} · {}", t::files_checked(7), t::read_errors(2)).into(),
            coverage: "2026-10-01 — 2026-12-20".into(),
            paths: "D:/合成 数据/Codex".into(),
            ..Default::default()
        });
        w.take_snapshot().unwrap();
        capture_window(w, &format!("sync-repair-{tag}"));
        app.set_sync_details_view(SyncDetailsView::default());
        w.take_snapshot().unwrap();
    }
}

#[test]
fn exact_zero_explanations_and_the_one_failed_quote_are_visible_without_a_second_action() {
    use crate::domain::{PriceBasis, Tokens, UsageCursor, UsageDetail, UsagePrice, UsageSession};
    use crate::pricing::model_rates;
    use crate::ui::usage_details::{record_fee, summary_view};
    let app = app(1000, 600);
    let w = app.window();
    for (language, tag) in [
        (Language::SimplifiedChinese, "zh"),
        (Language::English, "en"),
    ] {
        language.activate();
        app.global::<Appearance>()
            .set_english(language == Language::English);
        let mut page = details();
        page.has_period = false;
        page.can_next = false;
        page.page = t::page_number(1).into();
        page.summary_covers_page = true;
        let mut all = Totals::default();
        let mut fees = Vec::new();
        let mut rows = Vec::new();
        for (index, (basis, model, source, amount, expected)) in [
            (
                PriceBasis::Recorded,
                "free-channel",
                "opencode",
                0,
                t::zero_logged(),
            ),
            (
                PriceBasis::Reference,
                "gpt-5.4",
                "codex",
                0,
                t::zero_quoted(),
            ),
            (
                PriceBasis::ReviewZero,
                "codex-auto-review",
                "codex",
                0,
                t::zero_policy(),
            ),
            (
                PriceBasis::Reference,
                "custom-model",
                "opencode",
                0,
                t::zero_failed(),
            ),
            (
                PriceBasis::Recorded,
                "custom-model",
                "opencode",
                1,
                t::logged_cost(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let n = if index == 1 { 0 } else { 1000 };
            let tokens = Tokens {
                input: Some(n),
                cache_read: Some(n / 2),
                cache_write: Some(0),
                output: Some(0),
                total: Some(n),
                ..Default::default()
            };
            let totals = Totals {
                records: 1,
                input: tokens.input,
                fresh_input: Some(n / 2),
                output: tokens.output,
                cache_read: tokens.cache_read,
                cache_write: tokens.cache_write,
                total: tokens.total,
                estimated_usd: Some(amount),
                unestimated_records: u64::from(index == 3),
                ..Default::default()
            };
            all.records += 1;
            all.unestimated_records += totals.unestimated_records;
            *all.total.get_or_insert(0) += n;
            *all.estimated_usd.get_or_insert(0) += amount;
            if n > 0 {
                all.cache_sample.records += 1;
                all.cache_sample.input += u128::from(n);
                all.cache_sample.read += u128::from(n / 2);
            }
            let date = NaiveDate::from_ymd_opt(2026, 12, 21)
                .unwrap()
                .and_hms_opt(14, 52 - index as u32, 38)
                .unwrap();
            let record = UsageDetail {
                model: model.into(),
                tokens,
                totals,
                cursor: UsageCursor {
                    source: source.into(),
                    event_key: index.to_string(),
                    timestamp: date
                        .and_local_timezone(chrono::Local)
                        .single()
                        .unwrap()
                        .timestamp(),
                    version: Default::default(),
                    value: None,
                },
                price: UsagePrice {
                    basis,
                    amount,
                    rates: model_rates(model),
                },
                session: Some(UsageSession {
                    fingerprint: "test-abc123".into(),
                    title: Some(
                        if tag == "zh" {
                            "合成项目 · 用量核对"
                        } else {
                            "Synthetic project · Usage review"
                        }
                        .into(),
                    ),
                }),
            };
            let fee = record_fee(&record, |_| None);
            assert!(fee.note.contains(expected));
            assert_eq!(
                fee.total,
                if index == 4 {
                    "$0.000000000001"
                } else {
                    "$0.00"
                }
            );
            rows.push(UsageDetailView {
                date: "2026-12-21".into(),
                time: date.format("%H:%M:%S").to_string().into(),
                tool: crate::domain::app_label(source).into(),
                session: fee.session.clone(),
                model: model.into(),
                counts: fee.counts.clone(),
                total: format_count(Some(n)).into(),
                cost: if amount == 0 { "$0.0000" } else { "<$0.0001" }.into(),
                cost_source: if basis == PriceBasis::Recorded {
                    t::logged_cost()
                } else {
                    t::estimate()
                }
                .into(),
            });
            fees.push(fee);
        }
        page.summary = summary_view(&all);
        assert_eq!(page.summary.unestimated, t::unestimated_count("1"));
        page.rows = list(rows);
        let mut data = app.get_data();
        data.sources = list(vec![t::all_tools().into()]);
        data.models = list(vec![t::all_models().into()]);
        data.activity = t::checked_time("14:32").into();
        data.summary = usage_summary(Some(&all));
        assert_eq!(data.summary.unestimated, "1");
        app.set_data(data);
        app.set_usage_details(page);
        let weak = app.as_weak();
        app.on_open_record_fee(move |index| {
            weak.unwrap()
                .invoke_show_record_fee(index, fees[index as usize].clone())
        });
        w.set_size(PhysicalSize::new(1000, 600));
        w.take_snapshot().unwrap();
        for (i, kind) in ["logged", "quoted", "policy", "failed", "tiny"]
            .iter()
            .enumerate()
        {
            press(w, 230., 202. + i as f32 * 42.);
            w.take_snapshot().unwrap();
            assert_eq!(app.get_inline_row(), i as i32);
            capture_window(w, &format!("zero-{tag}-{kind}"));
            if i == 3 {
                w.set_size(PhysicalSize::new(680, 520));
                capture_window(w, &format!("zero-{tag}-narrow"));
                let appearance = app.global::<Appearance>();
                appearance.set_system_palette(SystemPalette {
                    canvas: Color::from_rgb_u8(0, 0, 0),
                    ink: Color::from_rgb_u8(255, 255, 255),
                    selection: Color::from_rgb_u8(255, 255, 0),
                    selected_ink: Color::from_rgb_u8(0, 0, 0),
                });
                appearance.set_high_contrast(true);
                capture_window(w, &format!("zero-{tag}-contrast"));
                appearance.set_high_contrast(false);
                w.set_size(PhysicalSize::new(1000, 600));
            }
            escape(w);
            w.take_snapshot().unwrap();
            assert!(!app.get_record_fee_open());
        }
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn existing_destination_is_readable_to_the_end_in_narrow_data_settings() {
    let app = app(680, 520);
    let w = app.window();
    let path = format!("C:/{}target.csv", "合成 数据/".repeat(55));
    let message = t::exists(&path);
    app.set_file_data(DataView {
        error: true,
        message: message.clone().into(),
        ..Default::default()
    });
    app.invoke_settings(SettingsPage::Data);
    capture_window(w, "file-exists-long");
    assert_eq!(app.get_file_data().message, message);
    let initial = w.take_snapshot().unwrap();
    let mut scrolled = false;
    for _ in 0..12 {
        settings_key(w, Key::Tab);
        let before = w.take_snapshot().unwrap();
        settings_key(w, Key::End);
        let after = w.take_snapshot().unwrap();
        if before.as_slice().as_chunks::<680>().0[200..420]
            .iter()
            .zip(&after.as_slice().as_chunks::<680>().0[200..420])
            .any(|(a, b)| a[24..140] != b[24..140])
        {
            scrolled = true;
            capture_window(w, "file-exists-end");
            settings_key(w, Key::Home);
            break;
        }
    }
    assert!(scrolled);
    assert_eq!(initial.width(), 680);
    assert!(!app.get_settings_dirty());
}
