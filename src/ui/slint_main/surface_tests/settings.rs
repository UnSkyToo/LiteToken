use super::*;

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
    key_and_render(w, Key::Backtab);
    key_and_render(w, Key::Return);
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
        summary: "All".into(),
        details: "Codex CLI · gpt-5.4".into(),
        shared_scope: false,
        ..ready_exports("2026-12-15 — 2026-12-21")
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
            key_and_render(w, if tabs > 0 { Key::Tab } else { Key::Backtab });
        }
        capture_window(w, "settings-confirm-narrow");
        key_and_render(w, Key::Return);
        assert!(
            !app.get_confirming_settings() && app.get_editor_open() && app.get_settings_dirty()
        );
        assert_eq!(count.get(), 0);
    }
    escape(w);
    w.take_snapshot().unwrap();
    key_and_render(w, Key::Backtab);
    key_and_render(w, Key::Return);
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
    key_and_render(w, r"C:\合成 路径");
    assert!(app.get_settings_dirty());
    press(w, 85., 83.);
    w.take_snapshot().unwrap();
    press(w, 85., 127.);
    capture_window(w, "settings-edited-path");
    press(w, 452., 130.);
    key_and_render(w, Key::Return);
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
