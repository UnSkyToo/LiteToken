use super::*;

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
    let totals =
        litetoken::reporting::period_buckets(&series, GroupBy::Day, (Some(day), Some(day)), 1)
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
    key_and_render(w, Key::DownArrow);
    assert_eq!(selected.replace(-2), 0);
    key_and_render(w, Key::UpArrow);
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

#[test]
fn calendar_skips_blank_days_but_pins_zero_cost_usage() {
    use crate::domain::{Period, Report, Totals};
    use slint::Model;
    let app = active_overview(680, 620);
    let window = app.window();
    let drilled = Rc::new(Cell::new(None));
    let out = drilled.clone();
    app.on_pin_rank(move |a, b, _| out.set(Some((a, b))));
    let start = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap(); // Monday
    let mut main = Main::new();
    main.apply_report(
        Query {
            start: Some(start),
            end: Some(start + Days::new(8)),
            ..Default::default()
        },
        Box::new(Report {
            daily: [(0, Some(0)), (2, Some(0))]
                .into_iter()
                .map(|(n, cost)| Period {
                    date: start + Days::new(n),
                    totals: Totals {
                        records: 1,
                        estimated_usd: cost,
                        ..Default::default()
                    },
                })
                .collect(),
            ..Default::default()
        }),
        Default::default(),
    );
    main.set_metric(Metric::Cost);
    let mut data = OverviewData {
        calendar: true,
        metric: Metric::Cost,
        ..Default::default()
    };
    fill_calendar(&mut data, &main);
    let blank = data.days.row_data(1).unwrap();
    assert!(blank.inside && !blank.has_records && blank.detail.contains("无记录"));
    for pending in [false, true] {
        data.pending = pending;
        app.set_data(data.clone());
        window.take_snapshot().unwrap();
        for (n, x) in [78., 163., 248.].into_iter().enumerate() {
            press(window, x, 455.);
            let day = start.num_days_from_ce() + n as i32;
            assert_eq!(drilled.take(), (!pending && n != 1).then_some((day, day)));
        }
    }
}

#[test]
fn long_trend_bar_uses_the_summed_value_and_full_drill_down_range() {
    use slint::Model;

    use crate::domain::{Period, Report, Totals};
    use crate::pricing::UNITS_PER_USD;

    let app = active_overview(680, 520);
    let window = app.window();
    let drilled = Rc::new(Cell::new(None));
    let out = drilled.clone();
    app.on_pin_rank(move |a, b, _| out.set(Some((a, b))));

    let start = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
    let next = start.succ_opt().unwrap();
    let end = start + Days::new(59);
    let mut main = Main::new();
    main.apply_report(
        Query {
            start: Some(start),
            end: Some(end),
            ..Query::default()
        },
        Box::new(Report {
            series: [
                (start, 3),
                (next, 5),
                (start + Days::new(20), 1),
                (start + Days::new(40), 2),
                (end, 7),
            ]
            .into_iter()
            .map(|(date, count)| Period {
                date,
                totals: Totals {
                    records: count,
                    total: Some(count),
                    estimated_usd: Some(u128::from(count) * UNITS_PER_USD),
                    ..Totals::default()
                },
            })
            .collect(),
            ..Report::default()
        }),
        Default::default(),
    );

    for (metric, value, peak) in [
        (Metric::Tokens, "8 Token", "8"),
        (Metric::Records, "8 条", "8"),
        (Metric::Cost, "$8.00", "$8.00"),
    ] {
        main.metric = metric;
        let mut state = OverviewData::default();
        fill_plot(&mut state, &main);
        assert_eq!(state.bars.row_count(), 58);
        assert_eq!(state.peak_label.as_str(), peak);
        let first = state.bars.row_data(0).unwrap();
        assert_eq!(
            (first.start_day, first.end_day),
            (start.num_days_from_ce(), next.num_days_from_ce())
        );
        assert_eq!(
            first.detail.as_str(),
            format!("2026-10-10 至 2026-10-11 · {value}")
        );
        assert_eq!(first.ratio, 1.0);
        assert!(first.selected);
        assert!(!state.bars.row_data(57).unwrap().selected);
        // Edge tooltips must stay within the plot and leave drilling intact.
        state.metric = metric;
        state.unit = metric.unit().into();
        app.set_data(state);
        window.take_snapshot().unwrap();
        if metric == Metric::Tokens {
            window.dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(320., 362.),
                delta_x: 0.,
                delta_y: -160.,
            });
            window.take_snapshot().unwrap();
        }
        for (x, range, edge) in [
            (108., Some((start, next)), "first"),
            (374., None, "empty"),
            (639., Some((end, end)), "last"),
        ] {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, 320.),
            });
            capture_window(window, &format!("dense-{}-{edge}", metric.unit()));
            if range.is_none() {
                // Scan the date strip independently of the font's exact glyph widths.
                let frame = window.take_snapshot().unwrap();
                for left in [104, 248, 426, 570] {
                    let visible = frame
                        .as_slice()
                        .chunks_exact(frame.width() as usize)
                        .skip(388)
                        .take(19)
                        .any(|row| row[left..left + 74].iter().any(|p| p.r < 175));
                    assert!(visible, "missing date tick near x={left}");
                }
            }
            press(window, x, 320.);
            assert_eq!(
                drilled.take(),
                range.map(|(a, b)| (a.num_days_from_ce(), b.num_days_from_ce()))
            );
        }
    }
}

#[test]
fn hourly_scale_and_sync_marker_preserve_all_slots_and_navigation() {
    use crate::domain::{CacheSample, Period, Report};
    use slint::Model;

    let app = active_overview(1120, 664);
    let window = app.window();
    let date = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
    let mut hours = vec![Totals::default(); 24];
    for (h, value) in [
        (1, 2375),
        (9, 7682),
        (10, 89862),
        (11, 104640),
        (12, 99420),
        (13, 1860),
        (14, 3674),
    ] {
        hours[h].total = Some(value * 1000);
        hours[h].records = 1;
    }
    let totals = Totals {
        total: Some(309_513_000),
        records: 1377,
        fresh_input: Some(7_412_000),
        output: Some(466_000),
        input: Some(309_047_000),
        cache_read: Some(301_635_000),
        cache_write: Some(0),
        cache_sample: CacheSample {
            records: 1377,
            input: 309_047_000,
            read: 301_635_000,
        },
        estimated_usd: Some(174_148_000_000_000),
        ..Default::default()
    };
    assert_eq!(
        hours.iter().filter_map(|h| h.total).sum::<u64>(),
        totals.total.unwrap()
    );
    let report = Report {
        series: vec![Period {
            date,
            totals: totals.clone(),
        }],
        totals: totals.clone(),
        hourly: hours,
        models: vec![
            ranked("gpt-6.3-astra", 296_000_000, Some(173_864_000_000_000)),
            ranked("gpt-5.6-luna", 10_703_000, Some(284_000_000_000)),
            ranked("codex-auto-review", 2_810_000, Some(0)),
        ],
        ..Default::default()
    };
    let mut main = Main::new();
    main.apply_report(
        Query {
            start: Some(date),
            end: Some(date),
            ..Default::default()
        },
        Box::new(report),
        Default::default(),
    );
    let mut data = OverviewData {
        by_model: true,
        summary: usage_summary(Some(&totals)),
        range_caption: date.to_string().into(),
        sources: list(vec!["全部工具".into()]),
        models: list(vec!["全部模型".into()]),
        check_label: "14:35".into(),
        check_minute: 14 * 60 + 35,
        status: "最近检查 12-23 14:35 · 跳过 53 条".into(),
        comparison: ChangeView {
            sync_issue: true,
            sync_tool: 2,
            tokens: ChangeMetric {
                summary: "暂无法比较".into(),
                reason: "OpenCode · 同步跳过 53 条".into(),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    fill_plot(&mut data, &main);
    fill_ranking(&mut data, &main, app.get_rank_capacity());
    assert_eq!(data.bars.row_count(), 24);
    assert!(data.bars.row_data(11).unwrap().selected);
    assert_eq!(data.bars.row_data(11).unwrap().ratio, 0.872);
    assert_eq!(data.initial_index, 11);
    assert_eq!(data.bars.row_data(11).unwrap().amount, "104,640,000");
    assert_eq!(data.summary.cache_rate, "97.6%");
    assert_eq!(data.summary.spent, "$174.15");
    assert_eq!(data.summary.total, "3.1");
    app.set_data(data);
    let clicked = Rc::new(Cell::new(-1));
    let output = clicked.clone();
    app.on_drill_hour(move |h| output.set(h));
    let output = clicked.clone();
    app.on_pin_rank(move |_, _, hour| output.set(hour));
    capture_window(window, "today");
    window.set_size(PhysicalSize::new(
        app.get_initial_width() as u32,
        app.get_initial_height() as u32,
    ));
    capture_window(window, "today-default");
    window.set_size(PhysicalSize::new(1120, 664));
    window.take_snapshot().unwrap();
    press(window, 618., 591.);
    assert_eq!(clicked.replace(-1), 11);
    press(window, 375., 395.);
    assert_eq!(clicked.replace(-1), 11);
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(447., 398.),
    });
    window.take_snapshot().unwrap();
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(618., 591.),
    });
    capture_window(window, "today-reading");
    press(window, 618., 591.);
    assert_eq!(clicked.replace(-1), 14);
    press(window, 447., 403.);
    assert_eq!(clicked.replace(-1), 14);
    window.dispatch_event(WindowEvent::PointerExited);
    window.set_size(PhysicalSize::new(760, 520));
    capture_window(window, "today-split-small");
    assert_eq!(app.get_rank_capacity().without_pager, 4);
    window.set_size(PhysicalSize::new(680, 520));
    capture_window(window, "today-compact");
}
