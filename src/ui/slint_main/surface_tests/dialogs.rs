use super::*;

#[test]
fn tab_navigation_cannot_escape_the_active_dialog() {
    let app = app(680, 520);
    let w = app.window();
    for tabs in -6i32..9 {
        app.invoke_settings(SettingsPage::Data);
        w.take_snapshot().unwrap();
        for _ in 0..tabs.abs() {
            send_key(w, if tabs < 0 { Key::Backtab } else { Key::Tab });
        }
        escape(w);
        assert!(!app.get_editor_open(), "Escape after {tabs} tabs");
        w.take_snapshot().unwrap();
    }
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
    app.set_file_data(ready_exports("2026-12-17  —  2026-12-23"));
    let saved = Rc::new(Cell::new(false));
    let out = saved.clone();
    app.on_save_settings(move |_, _, _, _| out.set(true));
    for (scale_factor, width, height, name) in [
        (1.5, 1020, 780, "pricing-150"),
        (2., 1360, 1040, "pricing-200"),
    ] {
        resize_at_scale(w, scale_factor, width, height);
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
fn narrow_dialogs_keep_their_contents_and_close_only_the_top_layer() {
    let app = app(680, 520);
    let w = app.window();
    app.global::<Appearance>().set_dark(true);
    app.invoke_settings(SettingsPage::Data);
    app.set_file_data(DataView {
        pending: true,
        summary: "全部".into(),
        details: "Codex CLI · gpt-5.4".into(),
        shared_scope: false,
        ..ready_exports("近 30 天")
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
fn overview_and_tray_use_the_same_palette_in_light_dark_and_high_contrast() {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let overview = Overview::new().unwrap();
    overview.window().set_size(PhysicalSize::new(950, 610));
    overview.set_data(OverviewData {
        bars: list(vec![PlotBar {
            ratio: 0.7,
            present: true,
            selected: true,
            ..PlotBar::default()
        }]),
        ..OverviewData::default()
    });
    let tray = QuickPanel::new().unwrap();
    tray.window().set_size(PhysicalSize::new(344, 436));
    tray.set_data(QuickData {
        bars: list(vec![QuickBar {
            ratio: 0.7,
            present: true,
            ..QuickBar::default()
        }]),
        ..QuickData::default()
    });
    for (dark, theme, canvas, bar) in [
        (false, Theme::NeutralBlue, (245, 247, 251), (55, 104, 220)),
        (true, Theme::NeutralBlue, (23, 27, 34), (147, 176, 255)),
        (false, Theme::WarmIndigo, (246, 244, 241), (110, 92, 184)),
        (true, Theme::WarmIndigo, (28, 26, 30), (170, 149, 227)),
        (false, Theme::ClassicTeal, (241, 245, 246), (20, 129, 139)),
        (true, Theme::ClassicTeal, (21, 31, 34), (77, 184, 195)),
    ] {
        for appearance in [overview.global::<Appearance>(), tray.global::<Appearance>()] {
            appearance.set_dark(dark);
            appearance.set_palette_index(theme.index());
            assert_eq!(
                appearance.get_bar(),
                Color::from_rgb_u8(bar.0, bar.1, bar.2)
            );
        }
        // Sample the selected overview bar and the unselected tray bar directly.
        // The neutral theme uses a separate shade for unselected bars.
        let tray_bar = match (theme, dark) {
            (Theme::NeutralBlue, false) => (91, 146, 237),
            (Theme::NeutralBlue, true) => (135, 176, 252),
            _ => bar,
        };
        for (window, x, y, expected) in [
            (overview.window(), 324, 370, bar),
            (tray.window(), 197, 332, tray_bar),
        ] {
            let pixels = window.take_snapshot().unwrap();
            for (index, (r, g, b)) in [(0, canvas), (y * pixels.width() as usize + x, expected)] {
                let pixel = pixels.as_slice()[index];
                assert_eq!((pixel.r, pixel.g, pixel.b, pixel.a), (r, g, b, 255));
            }
        }
    }
    for appearance in [overview.global::<Appearance>(), tray.global::<Appearance>()] {
        let canvas = Color::from_rgb_u8(0, 0, 0);
        let ink = Color::from_rgb_u8(255, 255, 255);
        let selection = Color::from_rgb_u8(255, 255, 0);
        appearance.set_system_palette(SystemPalette {
            canvas,
            ink,
            selection,
            selected_ink: canvas,
        });
        appearance.set_high_contrast(true);
        assert_eq!(appearance.get_canvas(), canvas);
        assert_eq!(appearance.get_bar(), selection);
    }
}

#[test]
fn theme_choice_previews_before_save_and_dismiss_ends_preview() {
    let overview = active_overview(950, 610);
    let window = overview.window();
    let weak = overview.as_weak();
    overview.on_preview_theme(move |index| {
        weak.upgrade()
            .unwrap()
            .global::<Appearance>()
            .set_palette_index(index);
    });
    let weak = overview.as_weak();
    overview.on_end_theme_preview(move || {
        weak.upgrade()
            .unwrap()
            .global::<Appearance>()
            .set_palette_index(Theme::NeutralBlue.index());
    });
    let saved = Rc::new(Cell::new(false));
    let saved_on_submit = Rc::clone(&saved);
    overview.on_save_settings(move |_, _, _, _| saved_on_submit.set(true));

    overview.invoke_open_editor(EditorKind::Settings);
    window.take_snapshot().unwrap();
    capture_window(window, "settings");
    press(window, 796., 190.);
    assert!(overview.get_editor_open());
    assert_eq!(
        overview.global::<Appearance>().get_canvas(),
        Color::from_rgb_u8(241, 245, 246)
    );
    assert!(!saved.get());

    capture_window(window, "settings-edited");
    press(window, 74., 36.);
    assert!(overview.get_confirming_settings() && overview.get_editor_open());
    capture_window(window, "settings-discard");
    press(window, 509., 342.);
    assert!(!overview.get_editor_open());
    assert_eq!(
        overview.global::<Appearance>().get_canvas(),
        Color::from_rgb_u8(245, 247, 251)
    );
    assert!(!saved.get());
}
