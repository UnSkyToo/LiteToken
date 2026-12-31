use super::*;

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
        data.hint = sync_status::empty_report(
            &surface,
            Some(&empty),
            sync,
            name == "filtered",
            false,
            false,
        );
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
        send_key(w, Key::DownArrow);
        assert_eq!(selection.replace(-1), expected);
        escape(w);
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
        resize_at_scale(w, scale_factor, width, height);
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
            key_and_render(w, Key::DownArrow);
            assert_eq!(action.replace(-1), expected);
        }
        key_and_render(w, Key::UpArrow);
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
        key_and_render(w, Key::Tab);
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
    key_and_render(w, Key::DownArrow);
    assert_eq!(app.get_data().group, 1);
    assert_eq!(frame(), (true, true, false));
    key_and_render(w, Key::Tab);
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
        resize_at_scale(w, factor, width, height);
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
    app.set_file_data(ready_exports("2026-12-17 — 2026-12-23"));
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
fn clicking_a_later_cost_page_uses_the_rendered_tool_key() {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let overview = Overview::new().unwrap();
    let window = overview.window();
    window.set_size(PhysicalSize::new(950, 610));
    let mut main = Main::new();
    main.rank = Rank::Sources;
    let report = crate::domain::Report {
        sources: vec![ranked("codex", 20, Some(1)), ranked("claude", 10, Some(2))],
        ..Default::default()
    };
    main.apply_report(Query::default(), Box::new(report), Default::default());
    main.set_metric(Metric::Cost);
    main.rank_page = 1;
    overview.set_data(ranking(&main, 1));
    let clicked = Rc::new(Cell::new(false));
    let result = clicked.clone();
    overview.on_select_rank_row(move |by_model, key| result.set(!by_model && key == "codex"));
    window.take_snapshot().unwrap();
    press(window, 775., 265.);
    assert!(clicked.get());
}
