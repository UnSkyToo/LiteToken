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
    app.set_data(OverviewData {
        period: 1,
        range_caption: "2026-12-15  —  2026-12-21".into(),
        status: "最近检查 12-21 14:32 · 数据覆盖 2026-12-15  —  2026-12-21".into(),
        sources: list(vec!["全部工具".into()]),
        models: list(vec!["全部模型".into()]),
        total: "124.8".into(),
        total_unit: "万".into(),
        spent: "$12.80".into(),
        by_model: true,
        records: "28 条用量记录".into(),
        price_note: "3 条未计价".into(),
        ..Default::default()
    });
    app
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
                ("custom-model", "OpenCode", "未计价", ""),
                ("deepseek-v3.2", "OpenCode", "$0.0091", "日志金额"),
                ("codex-auto-review", "Codex CLI", "$0.0000", "零价估算"),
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
                input: "1,200".into(),
                output: "800".into(),
                cache_read: format!("{},000", 7 - i % 6).into(),
                cache_write: "200".into(),
                cost: price.into(),
                cost_source: basis.into(),
            }
        })
        .collect();
    UsageDetailsView {
        open: true,
        scope: "2026-12-21".into(),
        has_period: true,
        has_sessions: true,
        filters: "全部工具 · 全部模型".into(),
        rows: list(rows),
        can_next: true,
        page: "第 1 页".into(),
        ..Default::default()
    }
}

#[test]
fn tab_navigation_cannot_escape_the_active_dialog() {
    let app = app(680, 520);
    let w = app.window();
    for tabs in -6i32..9 {
        app.set_manage_open(true);
        w.take_snapshot().unwrap();
        for _ in 0..tabs.abs() {
            let text: SharedString = if tabs < 0 { Key::Backtab } else { Key::Tab }.into();
            w.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            w.dispatch_event(WindowEvent::KeyReleased { text });
        }
        escape(w);
        assert!(!app.get_manage_open(), "Escape after {tabs} tabs");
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
    let out = action.clone();
    app.on_filter_unpriced(move |on| out.set(if on { 32 } else { 33 }));
    capture_window(w, "details");
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "details-narrow");
    press(w, 80., 166.);
    assert_eq!(action.get(), 0);
    press(w, 558., 166.);
    assert_eq!(action.get(), 1);
    press(w, 355., 166.);
    assert_eq!(action.get(), 2);
    press(w, 166., 214.);
    assert_eq!(action.get(), 10);
    press(w, 604., 440.);
    assert_eq!(action.get(), 21);
    press(w, 272., 96.);
    assert_eq!(action.get(), 31);
    press(w, 556., 96.);
    assert_eq!(action.get(), 32);
    let mut data = details();
    data.unpriced_only = true;
    data.can_next = false;
    data.rows = Default::default();
    app.set_usage_details(data);
    capture_window(w, "details-empty");
    press(w, 340., 340.);
    assert_eq!(action.get(), 33);
    escape(w);
    assert_eq!(action.get(), 30);
}

#[test]
fn record_and_about_close_without_losing_details() {
    let app = app(950, 610);
    let w = app.window();
    app.set_usage_details(details());
    app.invoke_show_record_fee(RecordFeeView {
        model: "claude-sonnet-4-6".into(),
        context: "OpenCode · 2026-12-21 14:48:38".into(),
        session: "测试项目 · 修复增量导入并核对同一会话在两种数据库格式下的用量".into(),
        note: "按内置 API 参考单价估算。".into(),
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
    });
    capture_window(w, "record");
    escape(w);
    assert!(!app.get_record_fee_open());
    assert!(app.get_usage_details().open);
    w.take_snapshot().unwrap();
    press(w, 914., 592.);
    capture_window(w, "about");
    assert!(app.get_about_open());
    escape(w);
    assert!(!app.get_about_open());
    assert!(app.get_usage_details().open);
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
    app.on_save_settings(move |paths, theme| out.set(Some((paths, theme))));
    app.invoke_open_editor(true);
    capture_window(w, "settings-paths");
    press(w, 730., 274.);
    press(w, 467., 176.);
    press(w, 710., 495.);
    let (saved, theme) = result.take().unwrap();
    assert_eq!(theme, 1);
    assert!(saved.claude.is_empty());
    assert_eq!(saved.codex, paths.codex);
    assert!(!app.get_editor_open());
    app.invoke_open_editor(true);
    w.take_snapshot().unwrap();
    press(w, 235., 497.);
    press(w, 710., 495.);
    let (reset, _) = result.take().unwrap();
    assert!(reset.claude.is_empty() && reset.codex.is_empty());
    app.invoke_open_editor(true);
    w.take_snapshot().unwrap();
    escape(w);
    assert!(!app.get_editor_open());
    assert!(result.take().is_none());
}

#[test]
fn dates_can_be_chosen_and_edited_without_stale_errors() {
    let app = app(950, 610);
    let w = app.window();
    slint_dialogs::hook_controls(&app);
    app.set_start_date("2026-12-15".into());
    app.set_end_date("2026-12-21".into());
    app.invoke_open_editor(false);
    capture_window(w, "dates");
    press(w, 440., 297.);
    capture_window(w, "calendar");
    assert!(app.get_editor_calendar().title.contains("12"));
    press(w, 330., 341.);
    capture_window(w, "dates-chosen");
    press(w, 658., 364.);
    assert!(!app.get_date_error().is_empty());
    assert!(app.get_editor_open());
    press(w, 440., 297.);
    w.take_snapshot().unwrap();
    press(w, 333., 326.);
    w.take_snapshot().unwrap();
    assert!(app.get_date_error().is_empty());
    escape(w);
    assert!(!app.get_editor_open());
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
        scope: "主窗口日期 · 2026-12-15 — 2026-12-21".into(),
        status: "检查完成".into(),
        counts: "检查 267 个文件（85 个压缩） · 跳过 0 条 · 读取异常 0".into(),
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
    press(w, 740., 380.);
    assert_eq!(COPIED.take(), path);
    press(w, 212., 175.);
    assert_eq!(tool.get(), 0);
}

#[test]
fn fees_show_explanations_and_open_only_unpriced_rows() {
    let app = app(950, 610);
    let w = app.window();
    let mut data = app.get_data();
    data.fees = FeeView {
        available: true,
        scope: "近 7 天 · 全部工具 · 全部模型".into(),
        data_range: "2026-12-15 — 2026-12-21".into(),
        coverage: "89.3%".into(),
        priced_note: "25 / 28 条逐条记录".into(),
        total: "$12.80".into(),
        recorded: "$2.40".into(),
        reference: "$10.40".into(),
        cache_ratio: "59.8%".into(),
        cache_coverage: "有效 18 / 28 条".into(),
        unpriced: "3".into(),
        has_unpriced_details: true,
        review_enabled: true,
        review_amount: "$0.00 · 3 条".into(),
        review_range: "2026-12-15 — 2026-12-21".into(),
        gaps: list(vec![FeeGapRow {
            title: "custom-model".into(),
            reason: "OpenCode · 模型未收录单价 3 条".into(),
            count: "3 条".into(),
        }]),
        ..Default::default()
    };
    app.set_data(data);
    let only = Rc::new(Cell::new(false));
    let out = only.clone();
    app.on_show_usage(move |flag| out.set(flag));
    w.take_snapshot().unwrap();
    press(w, 840., 594.);
    capture_window(w, "fees");
    assert!(app.get_fees_open());
    press(w, 692., 442.);
    assert!(only.get());
    assert!(!app.get_fees_open());
}

#[test]
fn narrow_dialogs_keep_their_contents_and_close_only_the_top_layer() {
    let app = app(680, 520);
    let w = app.window();
    app.global::<Appearance>().set_dark(true);
    app.set_manage_open(true);
    app.set_file_data(DataView {
        size: "42.91 MiB".into(),
        pending: true,
        summary: "近 30 天 · 全部工具 · 全部模型".into(),
        details: "2026-12-17  —  2026-12-21 · Codex CLI · gpt-5.4 · 只看未计价".into(),
        ..Default::default()
    });
    capture_window(w, "data-narrow");
    assert!(app.invoke_dismiss_dialog());
    assert!(!app.get_manage_open());
    app.invoke_open_editor(true);
    capture_window(w, "settings-narrow");
    assert!(app.invoke_dismiss_dialog());
    assert!(!app.get_editor_open());
    assert!(!app.invoke_dismiss_dialog());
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
        scope: "近 7 天 · 全部工具 · 全部模型".into(),
        total: "124.8万".into(),
        amount: "$12.80".into(),
        share: "90.0%".into(),
        share_note: "112.3万 / 124.8万".into(),
        coverage: "直接确认 92.3万  ·  按会话推断 12.0万  ·  按轮次推断 8.0万 Token".into(),
        page: "第 1 / 1 页  ·  4 项".into(),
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
                description: format!("{tool}  ·  7 条  ·  2026-12-15 11:35 至 2026-12-21 14:30")
                    .into(),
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
    press(w, 1006., 248.);
    assert_eq!(action.get(), 6);
    press(w, 896., 248.);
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
    press(w, 906., 99.);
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
        press(window, 558., 166.);
        assert_eq!(sort.replace(-1), 1);
        press(window, 604., 440.);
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
