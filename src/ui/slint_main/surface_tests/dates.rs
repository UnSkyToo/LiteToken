use super::*;

#[test]
fn all_and_custom_dates_remain_reachable_by_keyboard_and_in_narrow_windows() {
    let app = app(1000, 600);
    let w = app.window();
    let picked = Rc::new(Cell::new(-1));
    let out = picked.clone();
    app.on_select_range(move |period| out.set(period));
    let weak = app.as_weak();
    app.on_custom_range(move || {
        let app = weak.unwrap();
        app.set_start_date("2026-12-15".into());
        app.set_end_date("2026-12-21".into());
        app.invoke_open_editor(EditorKind::Dates);
    });
    let mut data = app.get_data();
    data.period = 3;
    app.set_data(data.clone());
    capture_window(w, "filter-all");
    // The focus outline on the All preset is the last stop before the date.
    let all_focused = || {
        let frame = w.take_snapshot().unwrap();
        let pixel = frame.as_slice()[55 * frame.width() as usize + 246];
        let ink = app.global::<Appearance>().get_accent();
        (pixel.r, pixel.g, pixel.b) == (ink.red(), ink.green(), ink.blue())
    };
    for _ in 0..18 {
        if all_focused() {
            break;
        }
        key_and_render(w, Key::Tab);
    }
    assert!(all_focused());
    key_and_render(w, " ");
    assert_eq!(picked.replace(-1), 3);
    key_and_render(w, Key::Tab);
    key_and_render(w, Key::Return);
    assert!(app.get_editor_open());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_editor_open());
    assert_eq!(app.get_data().period, 3);
    key_and_render(w, " ");
    assert!(
        app.get_editor_open(),
        "focus returns to the date after Escape"
    );
    escape(w);
    data.period = -1;
    data.range_caption = "2025-12-31  —  2026-01-02".into();
    app.set_data(data);
    capture_window(w, "filter-custom");
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "filter-custom-narrow");
    press(w, 223., 68.);
    assert_eq!(picked.take(), 3);
    press(w, 125., 98.);
    assert!(app.get_editor_open());
    escape(w);
}

#[test]
fn main_date_presets_apply_immediately_without_changing_export_dates() {
    let app = app(1000, 600);
    let w = app.window();
    let picked = Rc::new(Cell::new(None));
    let out = picked.clone();
    app.on_select_range(move |index| out.set(Some(Range::PRESETS[index as usize])));
    app.on_select_export_range(|_| panic!("A main date choice must not affect exports"));
    app.on_apply_date_range(|_, _| panic!("Presets must not apply the typed dates"));
    app.set_file_data(DataView {
        period: "2025-12-30  —  2026-01-02".into(),
        ..Default::default()
    });
    app.set_start_date("2026-12-15".into());
    app.set_end_date("2026-12-21".into());
    for (scale_factor, width, height, english) in [
        (1., 1000, 600, false),
        (1.5, 1020, 780, false),
        (2., 1360, 1040, true),
    ] {
        resize_at_scale(w, scale_factor, width, height);
        app.global::<Appearance>().set_english(english);
        let center = (
            width as f32 / scale_factor / 2.,
            height as f32 / scale_factor / 2.,
        );
        for (offset, range) in [
            (-125., Range::Today),
            (-20., Range::Week),
            (86., Range::Month),
            (187., Range::All),
        ] {
            app.invoke_open_editor(EditorKind::Dates);
            w.take_snapshot().unwrap();
            if range == Range::Today {
                capture_window(w, &format!("custom-presets-{width}"));
            }
            press(w, center.0 + offset, center.1 - 37.);
            assert!(!app.get_editor_open());
            assert_eq!(picked.take(), Some(range));
            assert_eq!(app.get_file_data().period, "2025-12-30  —  2026-01-02");
        }
    }
}

#[test]
fn dates_can_be_chosen_and_edited_without_stale_errors() {
    let app = app(950, 610);
    let w = app.window();
    slint_dialogs::hook_controls(&app);
    app.set_start_date("2026-12-15".into());
    app.set_end_date("2026-12-21".into());
    app.invoke_open_editor(EditorKind::Dates);
    capture_window(w, "dates");
    press(w, 440., 334.);
    capture_window(w, "calendar");
    assert!(app.get_editor_calendar().title.contains("12"));
    press(w, 330., 357.);
    capture_window(w, "dates-chosen");
    press(w, 658., 374.);
    assert!(!app.get_date_error().is_empty());
    assert!(app.get_editor_open());
    press(w, 440., 334.);
    w.take_snapshot().unwrap();
    press(w, 333., 342.);
    w.take_snapshot().unwrap();
    assert!(app.get_date_error().is_empty());
    escape(w);
    assert!(!app.get_editor_open());
}
