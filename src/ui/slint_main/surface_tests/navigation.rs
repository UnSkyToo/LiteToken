use super::*;

#[test]
fn dashboard_and_tray_share_metrics_and_keep_navigation_actions() {
    use crate::domain::{CacheSample, Period, Report, Totals};
    use crate::pricing::UNITS_PER_USD;
    use crate::ui::{Quick, slint_quick};
    use slint::Model;

    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let app = Overview::new().unwrap();
    let tray = QuickPanel::new().unwrap();
    let window = app.window();
    window.set_size(PhysicalSize::new(1120, 664));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let volumes = [148, 205, 127, 316, 174, 96, 182];
    let start = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let mut main = Main::new();
    let daily: Vec<_> = volumes
        .iter()
        .enumerate()
        .map(|(i, n)| Period {
            date: start + Days::new(i as u64),
            totals: Totals {
                records: [4, 5, 2, 7, 4, 2, 4][i],
                total: Some(n * 1_000),
                ..Default::default()
            },
        })
        .collect();
    let report = Report {
        totals: Totals {
            total: Some(1_248_000),
            records: 28,
            estimated_usd: Some(1280 * UNITS_PER_USD / 100),
            input: Some(1_060_600),
            fresh_input: Some(362_300),
            output: Some(187_400),
            cache_read: Some(636_300),
            cache_write: Some(62_000),
            cache_sample: CacheSample {
                records: 28,
                input: 1_060_600,
                read: 636_300,
            },
            ..Default::default()
        },
        series: daily.clone(),
        daily,
        fees: crate::domain::FeeDetails {
            reference_usd: Some(1_280 * UNITS_PER_USD / 100),
            ..Default::default()
        },
        models: [
            ("gpt-5.4", 532, 420, 8),
            ("claude-sonnet-4-6", 382, 660, 10),
            ("gemini-3-pro", 226, 170, 6),
            ("deepseek-v3.2", 108, 30, 4),
        ]
        .map(|(model, tokens, cents, count)| {
            let mut row = ranked(model, tokens * 1000, Some(cents * UNITS_PER_USD / 100));
            row.totals.records = count;
            row
        })
        .to_vec(),
        ..Default::default()
    };
    main.apply_report(
        Query {
            start: Some(start),
            end: Some(start + Days::new(6)),
            ..Default::default()
        },
        Box::new(report),
        Default::default(),
    );
    let mut data = OverviewData {
        by_model: true,
        period: 1,
        range_caption: "2026-12-15  —  2026-12-21".into(),
        unit: "Token".into(),
        status: "最近检查 12-21 14:32 · 数据覆盖 2026-12-15  —  2026-12-21".into(),
        summary: usage_summary(main.displayed_report().map(|report| &report.totals)),
        sources: list(vec!["全部工具".into()]),
        models: list(vec!["全部模型".into()]),
        comparison: ChangeView {
            tokens: ChangeMetric {
                summary: "+20.8万  ·  +20.0%".into(),
                models: list(vec![ChangeItem {
                    title: "gpt-5.4".into(),
                    brief: "+16.4万".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            records: ChangeMetric {
                summary: "+8  ·  +40.0%".into(),
                models: list(vec![ChangeItem {
                    title: "claude-sonnet-4-6".into(),
                    brief: "+6".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            cost: ChangeMetric {
                summary: "+$2.40  ·  +23.1%".into(),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    data.fees = fee_view(&main, &SyncStatus::Finished(Default::default()));
    fill_plot(&mut data, &main);
    fill_ranking(&mut data, &main, app.get_rank_capacity());
    app.set_data(data.clone());
    let metric = Rc::new(Cell::new(None));
    let target = metric.clone();
    app.on_select_metric(move |value| target.set(Some(value)));
    let target = metric.clone();
    tray.on_select_metric(move |value| target.set(Some(value)));
    capture_window(window, "dashboard");
    window.set_size(PhysicalSize::new(
        app.get_initial_width() as u32,
        app.get_initial_height() as u32,
    ));
    capture_window(window, "dashboard-default");
    if std::env::var_os("LITETOKEN_UI_FIXTURES").is_some() {
        use crate::app::{SyncCompletion, SyncMode, SyncRun, SyncStep, SyncSummary};
        let started = std::time::Instant::now();
        let run = SyncRun {
            mode: SyncMode::Manual,
            full: true,
            started,
            previous: Some(Duration::from_secs(10)),
        };
        let progress = |step, changes, run| SyncStatus::Progress { run, step, changes };
        let files = SyncStep::Reading {
            source: Source::Codex,
            files: 324,
            total: Some(512),
        };
        let mut scan = data.clone();
        scan.busy = true;
        scan.status = "".into();
        app.set_data(scan);
        for (name, stage, seconds) in [
            ("sync-manual", progress(files, 18, run), 4),
            (
                "sync-auto",
                progress(
                    SyncStep::Reading {
                        source: Source::OpenCode,
                        files: 0,
                        total: None,
                    },
                    24,
                    SyncRun {
                        mode: SyncMode::Automatic,
                        full: false,
                        ..run
                    },
                ),
                6,
            ),
            ("sync-rollup", progress(SyncStep::Rollups, 36, run), 9),
        ] {
            app.set_sync_feedback(
                sync_status::feedback(&stage, started + Duration::from_secs(seconds), false).0,
            );
            capture_window(window, name);
        }
        app.set_data(data.clone());
        let ended = started + Duration::from_secs(11);
        let result = SyncStatus::Finished(SyncSummary {
            completion: Some(SyncCompletion {
                run,
                ended,
                changes: 36,
            }),
            found: true,
            files: 512,
            ..Default::default()
        });
        app.set_sync_feedback(sync_status::feedback(&result, ended, false).0);
        capture_window(window, "sync-receipt");
        app.set_sync_feedback(SyncFeedback::default());
    }
    window.set_size(PhysicalSize::new(1120, 664));
    window.take_snapshot().unwrap();
    for (x, y, expected) in [
        (425., 130., Some(Metric::Cost)),
        (729., 130., Some(Metric::Records)),
        (110., 130., Some(Metric::Tokens)),
        (966., 130., Some(Metric::Cache)),
    ] {
        press(window, x, y);
        assert_eq!(metric.take(), expected);
    }
    press(window, 100., 643.);
    assert!(app.get_comparison_open());
    app.invoke_reset_analysis();
    let navigated = Rc::new(Cell::new(-1));
    let target = navigated.clone();
    app.on_analysis_action(move |action| target.set(action));
    let target = navigated.clone();
    app.on_show_usage(move || target.set(1));
    press(window, 117., 24.);
    assert_eq!(navigated.get(), 0);
    press(window, 184., 24.);
    assert_eq!(navigated.get(), 1);
    window.dispatch_event(WindowEvent::PointerExited);
    main.set_metric(Metric::Records);
    let mut records = OverviewData {
        metric: main.metric,
        unit: main.metric.unit().into(),
        ..data.clone()
    };
    fill_plot(&mut records, &main);
    fill_ranking(&mut records, &main, app.get_rank_capacity());
    assert_eq!(records.peak_label, "7");
    assert_eq!(records.ranks.row_data(0).unwrap().primary, "10 条");
    main.calendar_month = Some(start);
    fill_calendar(&mut records, &main);
    assert_eq!(
        records.days.row_data(17).unwrap().detail,
        "2026-12-18 · 7 条"
    );
    app.set_data(records);
    capture_window(window, "dashboard-records");
    app.set_data(data.clone());
    app.global::<Appearance>().set_dark(true);
    capture_window(window, "dashboard-dark");
    window.set_size(PhysicalSize::new(680, 520));
    capture_window(window, "dashboard-narrow");
    data.comparison.tokens.reason = "部分日期没有记录，无法确认数据覆盖".into();
    data.comparison.tokens.summary = "暂无法比较".into();
    data.metric = Metric::Cost;
    data.comparison.cost.summary = "暂无法比较".into();
    data.calendar = true;
    data.unit = "USD".into();
    main.set_metric(Metric::Cost);
    main.calendar_month = Some(start);
    fill_calendar(&mut data, &main);
    app.set_data(data.clone());
    capture_window(window, "calendar-narrow");

    let quick = tray.window();
    quick.set_size(PhysicalSize::new(344, 436));
    quick.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let mut panel = slint_quick::report_view(&Quick {
        surface: Surface::default(),
        range: Range::Week,
        metric: Metric::Tokens,
        report: main.report.take(),
    });
    assert_eq!(panel.summary, data.summary);
    assert_eq!(panel.summary.cache_rate, "60.0%");
    panel.activity = "14:32 已检查".into();
    tray.set_data(panel);
    capture_window(quick, "tray");
    for (x, y, expected) in [
        (251., 121., Metric::Cost),
        (70., 181., Metric::Records),
        (80., 121., Metric::Tokens),
    ] {
        press(quick, x, y);
        assert_eq!(metric.take(), Some(expected));
    }
    quick.dispatch_event(WindowEvent::PointerExited);
    tray.global::<Appearance>().set_dark(true);
    capture_window(quick, "tray-dark");
    quick.set_size(PhysicalSize::new(250, 250));
    capture_window(quick, "tray-small");
}

#[test]
fn comparison_and_analysis_pages_support_drill_down_and_keyboard_exit() {
    let app = active_overview(950, 610);
    let window = app.window();
    let capture = |name: &str| capture_window(window, name);
    let entry = ChangeItem {
        title: "Claude Sonnet".into(),
        key: "claude-sonnet-4-6".into(),
        can_browse: true,
        brief: "+$8.00".into(),
        previous: "$4.00".into(),
        current: "$12.00".into(),
        change: "+$8.00".into(),
        increase: true,
        magnitude: 1.,
    };
    let metric = ChangeMetric {
        summary: "+$6.00  ·  +100.0%".into(),
        relative: "+100.0%".into(),
        net: "+$6.00".into(),
        value: "$12.00".into(),
        baseline: "$6.00".into(),
        models: list(vec![
            entry,
            ChangeItem {
                title: "GPT".into(),
                previous: "$2.00".into(),
                current: "$0.00".into(),
                change: "−$2.00".into(),
                magnitude: 0.25,
                ..Default::default()
            },
        ]),
        ..Default::default()
    };
    let mut data = OverviewData {
        metric: Metric::Cost,
        summary: UsageSummary {
            total: "100.0".into(),
            total_unit: "万".into(),
            spent: "$12.00".into(),
            records: "120".into(),
            cache_records: "110".into(),
            cache_rate: "75.0%".into(),
            input: "23.0万".into(),
            output: "4.0万".into(),
            cache_read: "69.0万".into(),
            cache_write: "4.0万".into(),
            ..Default::default()
        },
        range_caption: "2026-12-09  —  2026-12-15".into(),
        by_model: true,
        comparison: ChangeView {
            scope: Default::default(),
            current: "2026-12-09 00:00  –  2026-12-15 14:00".into(),
            previous: "2026-12-02 00:00  –  2026-12-08 14:00".into(),
            tokens: ChangeMetric {
                summary: "+20.0万 Token  ·  +25.0%".into(),
                ..Default::default()
            },
            cost: metric,
            ..Default::default()
        },
        ..Default::default()
    };
    app.set_data(data.clone());
    capture("overview");
    press(window, 390., 590.);
    capture("comparison");
    assert!(app.get_comparison_open());
    let browsed = Rc::new(Cell::new(false));
    let target = browsed.clone();
    app.on_browse_change(move |model, key, cost| {
        target.set(model && key == "claude-sonnet-4-6" && cost);
    });
    press(window, 210., 253.);
    capture("change-expanded");
    press(window, 420., 354.);
    assert!(browsed.get());
    escape(window);
    assert!(!app.get_comparison_open());
    app.set_file_data(DataView {
        size: "12.45 MiB".into(),
        ..ready_exports("近 7 天")
    });
    app.set_settings_page(SettingsPage::Data);
    app.invoke_open_editor(EditorKind::Settings);
    let export = Rc::new(Cell::new(None));
    let pressed = export.clone();
    app.on_data_action(move |kind| pressed.set(Some(kind)));
    capture("files");
    press(window, 306., 556.);
    assert_eq!(export.get(), Some(DataAction::ExportSummary));
    escape(window);
    assert!(!app.get_editor_open());
    let action = Rc::new(Cell::new(-1));
    let pressed = action.clone();
    app.on_analysis_action(move |index| pressed.set(index));
    data.analysis = AnalysisView {
        open: true,
        scope: "2026-12-09 — 2026-12-15".into(),
        summary: UsageSummary {
            total: "100.0万".into(),
            spent: "$12.00".into(),
            records: "70".into(),
            cache_rate: "85.7%".into(),
            cache_records: "70".into(),
            ..Default::default()
        },
        group_note: "7 个会话".into(),
        share: "72.0%".into(),
        share_note: "72.0万 / 100.0万".into(),
        rows: list(
            (1..=7)
                .map(|i| AnalysisLine {
                    title: match i {
                        1 => {
                            "优化 Token 统计性能和 Windows 含中文路径下的会话导入与历史用量归属核对"
                                .into()
                        }
                        2 | 3 => "按周对比费用".into(),
                        _ => format!("会话 · 12ab34c{i}").into(),
                    },
                    short_id: if i <= 3 {
                        format!("12ab34c{i}").into()
                    } else {
                        Default::default()
                    },
                    description: "Claude Code · 10 条".into(),
                    first_seen: t::first_seen("2026-12-10 11:35").into(),
                    last_date: "2026-12-15".into(),
                    last_time: format!("14:35:0{}", 7 - i).into(),
                    tokens: "10.0万".into(),
                    cost: "$1.00".into(),
                    enabled: true,
                    ..Default::default()
                })
                .collect(),
        ),
        page: "7 项".into(),
        ..Default::default()
    };
    app.set_data(data.clone());
    capture("analysis");
    press(window, 220., 280.);
    assert_eq!(action.get(), 10);
    escape(window);
    assert_eq!(action.get(), 2);
    window.set_size(PhysicalSize::new(680, 520));
    capture("analysis-narrow");
    press(window, 422., 205.);
    assert_eq!(action.get(), -6);
    let long = r"C:\开发工作区\桌面应用\内部工具\统计与计费\带有空格的 Windows 路径\历史数据\导入测试\示例项目\客户端";
    let mut dirs = data.clone();
    dirs.analysis.directory = true;
    dirs.analysis.group_note = "6 个目录".into();
    dirs.analysis.summary.records = "60".into();
    dirs.analysis.summary.cache_records = "60".into();
    dirs.analysis.can_infer = true;
    dirs.analysis.include_inferred = true;
    dirs.analysis.include_agents = true;
    dirs.analysis.review_button = "人工确认 (2)".into();
    dirs.analysis.share = "90.0%".into();
    dirs.analysis.share_note = "90.0万 / 100.0万".into();
    dirs.analysis.coverage =
        "直接确认 55.0万  ·  按会话推断 10.0万  ·  按轮次推断 15.0万  ·  子代理启动目录推断 10.0万 Token".into();
    dirs.analysis.rows = list(
        [
            r"C:\开发工作区\工具箱",
            r"D:\项目归档\工具箱",
            long,
            r"\\storage\开发\服务端",
            "工作目录 · 81735c41",
            "未归属",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| AnalysisLine {
            title: name.into(),
            inferred: matches!(i, 0 | 2 | 3),
            evidence: match i {
                0 => "推断 · 会话 3",
                2 => "按轮次推断",
                3 => "子代理启动目录推断",
                5 => "",
                _ => "直接确认",
            }
            .into(),
            description: "Codex CLI · 10 条".into(),
            first_seen: t::first_seen("2026-12-10 11:35").into(),
            last_date: "2026-12-15".into(),
            last_time: "14:35:00".into(),
            tokens: ["40.0万", "20.0万", "15.0万", "10.0万", "5.0万", "10.0万"][i].into(),
            cost: ["$4.80", "$2.40", "$1.80", "$1.20", "$0.60", "$1.20"][i].into(),
            enabled: true,
            ..Default::default()
        })
        .collect(),
    );
    dirs.analysis.page = "6 项".into();
    app.set_data(dirs.clone());
    capture("directories");
    action.set(0);
    press(window, 422., 205.);
    assert_eq!(action.get(), -6);
    press(window, 114., 492.);
    assert_eq!(action.get(), -2);
    action.set(0);
    press(window, 28., 492.);
    assert_eq!(action.get(), -1);
    press(window, 180., 252.);
    assert_eq!(action.get(), 10);
    dirs.analysis.extra_coverage =
        "历史继承推断 6.0万  ·  父子目录一致推断 2.0万  ·  人工确认 2.0万 Token".into();
    dirs.analysis.coverage = "直接确认 45.0万  ·  按会话推断 10.0万  ·  按轮次推断 15.0万  ·  子代理启动目录推断 10.0万 Token".into();
    app.set_data(dirs.clone());
    capture("lineage");
    press(window, 210., 205.);
    assert_eq!(action.get(), -3);
    dirs.analysis = AnalysisView {
        open: true,
        reviewing: true,
        directory: true,
        can_back: true,
        parent_title: "人工确认工作目录".into(),
        scope: "Codex · 全部历史和模型 · 按父会话核对，不受主窗口筛选影响".into(),
        review_title: "2 个会话待确认 · 共 3 个会话".into(),
        coverage: "原始日志缺失。子代理启动目录仅供参考，请确认父会话全程使用了此目录。".into(),
        rows: list(
            [long, r"C:\开发 目录\客户端", r"D:\项目归档\工具箱"]
                .iter()
                .enumerate()
                .map(|(i, path)| AnalysisLine {
                    title: (*path).into(),
                    description: format!(
                        "会话 · abcdef0{i}  ·  2026-12-02 15:00 至 2026-12-03 12:00"
                    )
                    .into(),
                    tokens: "12 条".into(),
                    cost: "2 个子代理".into(),
                    enabled: true,
                    evidence: if i == 2 { "已确认" } else { "待核对" }.into(),
                    inferred: i != 2,
                    ..Default::default()
                })
                .collect(),
        ),
        page: "3 项".into(),
        ..Default::default()
    };
    app.set_data(dirs.clone());
    capture("review-list");
    press(window, 180., 272.);
    assert_eq!(action.get(), 10);
    dirs.analysis.deciding = true;
    dirs.analysis.decision = "确认此目录".into();
    dirs.analysis.directory_path = long.into();
    dirs.analysis.review_title = "12 条历史用量  ·  2 个子代理提供线索".into();
    dirs.analysis.page = Default::default();
    dirs.analysis.rows = list(vec![AnalysisLine {
        title: long.into(),
        description: "会话 · abcdef00  ·  2026-12-02 15:00 至 2026-12-03 12:00".into(),
        tokens: "12 条".into(),
        cost: "2 个子代理".into(),
        evidence: "待核对".into(),
        inferred: true,
        ..Default::default()
    }]);
    app.set_data(dirs);
    capture("review-detail");
    press(window, 605., 476.);
    assert_eq!(action.get(), -4);
    press(window, 510., 476.);
    assert_eq!(action.get(), -5);
    data.analysis.sort = GroupSort::Recent;
    data.analysis.can_back = true;
    data.analysis.can_name = true;
    data.analysis.parent_title = "客户端".into();
    data.analysis.directory_path = long.into();
    data.analysis.summary.total = "15.0万".into();
    data.analysis.summary.spent = "$1.80".into();
    data.analysis.summary.records = "10".into();
    data.analysis.summary.cache_records = "10".into();
    data.analysis.group_note = "1 个会话".into();
    data.analysis.share = "".into();
    data.analysis.share_note = "".into();
    data.analysis.coverage = "直接确认 0  ·  按轮次推断 15.0万 Token".into();
    data.analysis.rows = list(vec![AnalysisLine {
        title: "核对导入结果".into(),
        share: 1.,
        description: "Codex CLI · 10 条".into(),
        first_seen: t::first_seen("2026-12-10 11:35").into(),
        last_date: "2026-12-15".into(),
        last_time: "14:35:00".into(),
        tokens: "15.0万".into(),
        cost: "$1.80".into(),
        evidence: "按轮次推断".into(),
        inferred: true,
        enabled: true,
        short_id: "12ab34c1".into(),
    }]);
    data.analysis.page = "1 项".into();
    app.set_data(data);
    capture("directory-sessions");
    press(window, 422., 275.);
    assert_eq!(action.get(), -6);
    press(window, 614., 232.);
    assert_eq!(COPIED.take(), long);
    press(window, 59., 76.);
    assert_eq!(action.get(), 1);
}
