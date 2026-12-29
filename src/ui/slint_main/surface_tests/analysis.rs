use super::*;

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
    key_and_render(w, Key::Return);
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
        resize_at_scale(w, factor, width, height);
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
                    key_and_render(w, Key::Return);
                    let hidden = w.take_snapshot().unwrap();
                    assert!(
                        first.as_slice()[1000 * 286..1000 * 320]
                            != hidden.as_slice()[1000 * 286..1000 * 320]
                    );
                    key_and_render(w, " ");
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
            key_and_render(w, Key::Tab);
            note() == hovered
        }),
        "the token card should reveal the same counts on focus"
    );
    capture_window(w, "attribution-focus");
    assert_eq!(action.get(), -1);
    key_and_render(w, Key::Return);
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
