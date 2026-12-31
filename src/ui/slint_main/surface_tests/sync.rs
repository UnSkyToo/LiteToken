use super::*;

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
        send_key(w, key);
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
            sync_status::feedback(&status, started + Duration::from_secs(seconds), false).0,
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
        // Compare the same layout with and without text in the warning row.
        let mut details = app.get_sync_details_view();
        details.issue = " ".into();
        app.set_sync_details_view(details.clone());
        let blank = w.take_snapshot().unwrap();
        for category in [t::sync_db_value(), t::sync_db_legacy_codex()] {
            details.issue = format!("{} · {category}", t::check_codex()).into();
            app.set_sync_details_view(details.clone());
            let shown = w.take_snapshot().unwrap();
            let warning = 150 * 680..188 * 680;
            assert!(
                blank.as_slice()[warning.clone()] != shown.as_slice()[warning],
                "missing sync failure in {tag} for {category}"
            );
        }
        app.set_sync_details_view(SyncDetailsView::default());
        w.take_snapshot().unwrap();
    }
}

#[test]
fn sync_details_only_restore_toolbar_focus_for_keyboard_navigation() {
    let overview = active_overview(950, 610);
    let window = overview.window();
    let weak = overview.as_weak();
    overview.on_sync_details(move || {
        weak.upgrade()
            .unwrap()
            .set_sync_details_view(SyncDetailsView {
                open: true,
                ..SyncDetailsView::default()
            });
    });
    let weak = overview.as_weak();
    overview.on_close_sync_details(move || {
        weak.upgrade()
            .unwrap()
            .set_sync_details_view(SyncDetailsView::default());
    });

    let has_focus_ring = || {
        let pixels = window.take_snapshot().unwrap();
        // Sample the straight section of the sync button's focus ring.
        let pixel = pixels.as_slice()[(8 * pixels.width() + 785) as usize];
        let accent = overview.global::<Appearance>().get_accent();
        (pixel.r, pixel.g, pixel.b) == (accent.red(), accent.green(), accent.blue())
    };
    let assert_closed = |focused| {
        assert!(!overview.get_sync_details_view().open);
        assert_eq!(has_focus_ring(), focused);
    };

    for (x, y) in [(898., 81.), (12., 80.)] {
        press(window, 785., 26.);
        assert!(overview.get_sync_details_view().open);
        window.take_snapshot().unwrap();
        press(window, x, y);
        assert_closed(false);
    }
    press(window, 785., 26.);
    window.take_snapshot().unwrap();
    send_key(window, Key::Escape);
    assert_closed(false);

    for _ in 0..64 {
        if has_focus_ring() {
            break;
        }
        send_key(window, Key::Tab);
    }
    assert!(has_focus_ring());
    send_key(window, Key::Return);
    assert!(overview.get_sync_details_view().open);
    window.take_snapshot().unwrap();
    send_key(window, Key::Escape);
    assert_closed(true);

    send_key(window, Key::Return);
    window.take_snapshot().unwrap();
    press(window, 898., 81.);
    assert_closed(false);
}
