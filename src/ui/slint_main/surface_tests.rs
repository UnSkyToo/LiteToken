//! Shared setup for the offscreen interaction tests. Set LITETOKEN_UI_FIXTURES
//! to an existing directory to keep the synthetic frames.
use super::tests::{ranked, ranking};
use super::*;
use crate::app::Theme;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{
    Key, Platform, PointerEventButton, WindowAdapter, WindowEvent, set_platform,
};
use slint::{LogicalPosition, PhysicalSize, PlatformError};
use std::cell::Cell;
use std::rc::Rc;

mod analysis;
mod charges;
mod comparison;
mod data_settings;
mod dates;
mod dialogs;
mod navigation;
mod overview;
mod records;
mod settings;
mod sync;
mod tray;
mod trends;

struct OffscreenPlatform;

thread_local! {
    static COPIED: Cell<String> = const { Cell::new(String::new()) };
}

impl Platform for OffscreenPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }

    fn set_clipboard_text(&self, text: &str, clipboard: slint::platform::Clipboard) {
        if matches!(clipboard, slint::platform::Clipboard::DefaultClipboard) {
            COPIED.set(text.to_owned());
        }
    }
}

fn capture_window(window: &slint::Window, name: &str) {
    let rgb = window.take_snapshot().unwrap();
    assert_eq!(rgb.width(), window.size().width);
    if let Some(path) = std::env::var_os("LITETOKEN_UI_FIXTURES") {
        let mut ppm = format!("P6\n{} {}\n255\n", rgb.width(), rgb.height()).into_bytes();
        for c in rgb.as_slice() {
            ppm.extend([c.r, c.g, c.b]);
        }
        std::fs::write(
            std::path::PathBuf::from(path).join(format!("{name}.ppm")),
            ppm,
        )
        .unwrap();
    }
}

fn press(window: &slint::Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

fn send_key(window: &slint::Window, text: impl Into<SharedString>) {
    let text = text.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn resize_at_scale(window: &slint::Window, scale_factor: f32, width: u32, height: u32) {
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    window.set_size(PhysicalSize::new(width, height));
}

fn active_overview(width: u32, height: u32) -> Overview {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let app = Overview::new().unwrap();
    let window = app.window();
    window.set_size(PhysicalSize::new(width, height));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    app
}

fn app(width: u32, height: u32) -> Overview {
    let app = active_overview(width, height);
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
    let render = |n| {
        crate::ui::comparison::report_view(&main, &sync, |i| {
            checked(Source::ALL[i], n)
                .as_ref()
                .map(|s| sync_details::source_state(s, false))
        })
    };
    let ok = render(0);
    let partial = render(3);
    (main, ok, partial)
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

fn escape(window: &slint::Window) {
    send_key(window, Key::Escape);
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

fn key_and_render(w: &slint::Window, text: impl Into<SharedString>) {
    send_key(w, text);
    w.take_snapshot().unwrap();
}

fn ready_exports(period: &str) -> DataView {
    DataView {
        size: "42.91 MiB".into(),
        period: period.into(),
        report_status: ExportStatus::Ready,
        details_status: ExportStatus::Ready,
        shared_scope: true,
        ..Default::default()
    }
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
