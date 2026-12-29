use super::*;

#[test]
fn metric_guide_expands_in_data_settings_without_changing_the_draft() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut data = ui.get_data();
    data.fees.review_enabled = true;
    ui.set_data(data);
    ui.set_file_data(ready_exports("2026-12-15  —  2026-12-21"));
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
            key_and_render(w, Key::Tab);
            let focused = w.take_snapshot().unwrap();
            focused.as_slice()[title..title + 45] != before.as_slice()[title..title + 45]
        }));
        key_and_render(w, " ");
        assert!(!ui.get_settings_dirty());
        assert!(expanded == definitions(), "{label} {width}");
        key_and_render(w, Key::Return);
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
fn settings_sections_keep_drafts_across_exports_and_backup_actions() {
    let app = app(950, 610);
    let w = app.window();
    let mut data = app.get_data();
    data.fees.review_enabled = true;
    app.set_data(data);
    app.set_file_data(ready_exports("近 7 天"));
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
        start: "2026-12-30".into(),
        end: "2027-01-02".into(),
        ..ready_exports("2026-12-30  —  2027-01-02")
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
        summary: "全部".into(),
        details: "Codex CLI · gpt-5.4".into(),
        shared_scope: false,
        ..ready_exports("近 7 天")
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
        key_and_render(w, Key::Tab);
        let before = w.take_snapshot().unwrap();
        key_and_render(w, Key::End);
        let after = w.take_snapshot().unwrap();
        if before.as_slice().as_chunks::<680>().0[200..420]
            .iter()
            .zip(&after.as_slice().as_chunks::<680>().0[200..420])
            .any(|(a, b)| a[24..140] != b[24..140])
        {
            scrolled = true;
            capture_window(w, "file-exists-end");
            key_and_render(w, Key::Home);
            break;
        }
    }
    assert!(scrolled);
    assert_eq!(initial.width(), 680);
    assert!(!app.get_settings_dirty());
}
