use super::*;

#[test]
fn refresh_messages_stay_out_of_the_table_and_only_appear_once() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut data = ui.get_data();
    data.analysis.open = true;
    ui.set_data(data.clone());
    let empty = w.take_snapshot().unwrap();
    data.analysis.refreshing = true;
    ui.set_data(data.clone());
    let refreshing = w.take_snapshot().unwrap();
    capture_window(w, "analysis-refresh");
    let body = 1000 * 232..1000 * 500;
    let bottom = 1000 * 500;
    assert!(empty.as_slice()[body.clone()] != refreshing.as_slice()[body]);
    assert!(empty.as_slice()[bottom..] == refreshing.as_slice()[bottom..]);

    data.analysis.refreshing = false;
    data.analysis.rows = list(vec![AnalysisLine {
        title: "测试会话".into(),
        ..Default::default()
    }]);
    data.analysis.page = "第 1 / 3 页  ·  30 项".into();
    data.analysis.share_note = "46.61亿 / 46.61亿".into();
    data.analysis.can_next = true;
    data.analysis.notice = "".into();
    ui.set_data(data.clone());
    let before = w.take_snapshot().unwrap();
    data.analysis.notice = "范围、用量或计价已更新，返回首页。".into();
    ui.set_data(data);
    let after = w.take_snapshot().unwrap();
    let footer = 1000 * 556;
    assert!(before.as_slice()[..footer] == after.as_slice()[..footer]);
    assert!(before.as_slice()[footer..] != after.as_slice()[footer..]);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "analysis-notice-narrow");
    let mut data = ui.get_data();
    data.analysis.reviewing = true;
    data.analysis.deciding = true;
    data.analysis.notice = "".into();
    ui.set_data(data.clone());
    let deciding = w.take_snapshot().unwrap();
    data.analysis.notice = "保存失败，请稍后重试。".into();
    ui.set_data(data);
    let failed = w.take_snapshot().unwrap();
    let banner = 680 * 448..680 * 475;
    assert!(deciding.as_slice()[banner.clone()] != failed.as_slice()[banner]);
    assert!(deciding.as_slice()[680 * 476..] == failed.as_slice()[680 * 476..]);
}

#[test]
fn detail_footer_waits_for_a_result_but_keeps_a_completed_empty_summary() {
    let ui = app(1000, 600);
    let w = ui.window();
    let mut report = ui.get_data();
    report.busy = true;
    ui.set_data(report.clone());
    let opened = Rc::new(Cell::new(false));
    let out = opened.clone();
    ui.on_retry_usage_summary(move || out.set(true));
    let mut page = details();
    page.rows = Default::default();
    page.can_next = false;
    page.pending = true;
    page.notice = "用量正在变化，同步完成后会刷新首页。".into();
    ui.set_usage_details(page.clone());
    let footer_visible = || {
        let frame = w.take_snapshot().unwrap();
        let pixels = frame.as_slice();
        let start = ((frame.height() - 44) * frame.width()) as usize;
        pixels[start..].iter().any(|p| *p != pixels[start])
    };
    capture_window(w, "detail-waiting-for-sync");
    assert!(!footer_visible());
    press(w, 914., 140.);
    assert!(!opened.get());

    page.pending = false;
    page.notice = "".into();
    report.pending = true;
    ui.set_data(report.clone());
    ui.set_usage_details(page);
    assert!(!footer_visible());
    report.pending = false;
    ui.set_data(report);
    assert!(footer_visible());
    press(w, 914., 140.);
    assert!(!opened.get());

    // Paging can keep the previous rows on screen while the next page loads.
    let mut next = details();
    next.pending = true;
    ui.set_usage_details(next);
    assert!(footer_visible());
    press(w, 914., 140.);
    assert!(!opened.get());
}

#[test]
fn page_count_is_hidden_only_for_a_matching_ready_single_page() {
    let app = app(680, 520);
    let w = app.window();
    let mut d = details();
    d.can_next = false;
    d.has_period = false;
    d.summary.records = "12".into();
    d.summary.tokens = "1,234".into();
    d.summary_covers_page = true;
    let has_count = |page: &UsageDetailsView| {
        app.set_usage_details(page.clone());
        let frame = w.take_snapshot().unwrap();
        frame.as_slice().as_chunks::<680>().0[481..504]
            .iter()
            .any(|row| row[16..165].iter().any(|p| *p != row[0]))
    };
    assert!(!has_count(&d));
    capture_window(w, "details-one-page");
    d.summary.pending = true;
    assert!(has_count(&d));
    d.summary.pending = false;
    d.summary.failed = true;
    assert!(has_count(&d));
    d.summary.failed = false;
    d.can_next = true;
    assert!(has_count(&d));
    d.can_next = false;
    d.summary_covers_page = false;
    d.summary.records = "13".into();
    assert!(has_count(&d));
}

#[test]
fn english_detail_counts_and_both_page_actions_fit_a_narrow_footer() {
    let app = app(680, 520);
    let w = app.window();
    app.global::<Appearance>().set_english(true);
    Language::English.activate();
    let step = Rc::new(Cell::new(0));
    let out = step.clone();
    app.on_usage_page_step(move |direction| out.set(direction));
    let mut page = details();
    page.can_previous = true;
    page.page = t::page_number(2).into();
    page.filters = t::all_tools().into();
    for count in [1, 2] {
        page.rows = list(vec![UsageDetailView::default(); count]);
        app.set_usage_details(page.clone());
        capture_window(w, &format!("details-en-page-{count}"));
        press(w, 470., 492.);
        assert_eq!(step.replace(0), -1);
        press(w, 600., 492.);
        assert_eq!(step.replace(0), 1);
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn detail_notices_counts_and_page_numbers_keep_action_targets_in_place() {
    let ui = app(1000, 600);
    let w = ui.window();
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    ui.on_open_record_fee(move |i| out.set(i));
    let out = selected.clone();
    ui.on_retry_usage_summary(move || out.set(21));
    for (width, height) in [(1000, 600), (680, 520)] {
        w.set_size(PhysicalSize::new(width, height));
        let mut d = details();
        ui.set_usage_details(d.clone());
        let table = w.take_snapshot().unwrap();
        d.notice = "用量或计价已更新，明细已返回首页。".into();
        ui.set_usage_details(d.clone());
        let shown = w.take_snapshot().unwrap();
        let end = ((height - 44) * width) as usize;
        assert!(table.as_slice()[..end] == shown.as_slice()[..end]);
        assert!(table.as_slice()[end..] != shown.as_slice()[end..]);
        for page in [1, 2, 1000] {
            if page > 1 {
                d.notice = "".into();
            }
            d.page = format!("第 {page} 页").into();
            ui.set_usage_details(d.clone());
            w.take_snapshot().unwrap();
            if page == 1 {
                capture_window(w, &format!("detail-notice-{width}"));
            }
            press(w, 60., 240.);
            assert_eq!(selected.replace(-1), 0);
            press(w, 220., 142.);
            assert_eq!(selected.replace(-1), -1);
        }
    }
}

#[test]
fn detail_summary_stays_visible_and_retries_independently_of_rows() {
    use crate::domain::CacheSample;
    use crate::ui::usage_details::summary_view;
    use slint::Model;
    let app = app(1000, 600);
    let w = app.window();
    let mut data = details();
    data.has_period = false;
    data.summary = summary_view(&Totals {
        records: 18,
        total: Some(120_600),
        estimated_usd: Some(162_900_000_000),
        cache_sample: CacheSample {
            records: 16,
            input: 106_200,
            read: 81_000,
        },
        ..Default::default()
    });
    app.set_usage_details(data.clone());
    capture_window(w, "detail-summary");
    let shown = app.get_usage_details();
    assert_eq!(shown.rows.row_count(), 12);
    assert_eq!(shown.summary.records, "18");
    assert_eq!(shown.summary.tokens, "120,600");
    assert_eq!(shown.summary.cost, "$0.1629");
    assert_eq!(shown.summary.rate, "76.3%");
    assert!(shown.summary.sample_note.contains("16"));
    assert!(shown.summary.unestimated.is_empty());
    assert!(!app.invoke_dismiss_dialog());
    data.page = "第 2 页".into();
    data.can_previous = true;
    data.can_next = false;
    data.rows = list(data.rows.iter().take(6).collect());
    app.set_usage_details(data.clone());
    capture_window(w, "detail-summary-next");
    assert_eq!(app.get_usage_details().summary.records, "18");
    data.summary = summary_view(&Totals {
        records: 18,
        total: Some(18_000),
        estimated_usd: Some(0),
        unestimated_records: 18,
        cache_sample: CacheSample {
            records: 18,
            input: 18_000,
            read: 9_000,
        },
        ..Default::default()
    });
    data.rows = list(
        (0..6)
            .map(|index| UsageDetailView {
                model: "custom-model".into(),
                tool: "OpenCode".into(),
                cost: "$0.0000".into(),
                cost_source: t::estimate().into(),
                total: "1,000".into(),
                date: "2026-12-21".into(),
                time: format!("14:0{}:12", 5 - index).into(),
                counts: RecordCounts {
                    input: "500".into(),
                    output: "0".into(),
                    cache_read: "500".into(),
                    cache_write: "0".into(),
                },
                ..Default::default()
            })
            .collect(),
    );
    let current = data.summary.clone();
    data.has_period = true;
    data.grouped = true;
    data.scope = "2026-12-21  14:00 – 15:00".into();
    data.filters = "OpenCode · custom-model".into();
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    app.set_usage_details(data.clone());
    capture_window(w, "detail-hour-dark");
    let button = Rc::new(Cell::new(false));
    let retries = button.clone();
    let weak = app.as_weak();
    app.on_retry_usage_summary(move || {
        retries.set(true);
        let app = weak.unwrap();
        let mut d = app.get_usage_details();
        d.summary = current.clone();
        app.set_usage_details(d);
    });
    let picked = Rc::new(Cell::new(-1));
    let pressed = picked.clone();
    app.on_open_record_fee(move |idx| pressed.set(idx));
    data.summary = FilterSummaryView {
        pending: true,
        ..Default::default()
    };
    app.set_usage_details(data.clone());
    capture_window(w, "detail-loading");
    let loading = w.take_snapshot().unwrap();
    data.summary.pending = false;
    data.summary.failed = true;
    app.set_usage_details(data);
    capture_window(w, "detail-error");
    press(w, 200., 240.);
    assert_eq!(picked.get(), 0);
    press(w, 600., 147.);
    assert!(button.get() && !app.get_usage_details().summary.failed);
    capture_window(w, "detail-reloaded");
    let ready = w.take_snapshot().unwrap();
    assert!(loading.as_slice()[..680 * 120] == ready.as_slice()[..680 * 120]);
    assert_eq!(app.get_usage_details().page, "第 2 页");
    assert!(app.get_usage_details().grouped);
}

#[test]
fn failed_details_retry_in_place_without_clearing_filters_or_stale_rows() {
    let app = app(680, 520);
    let w = app.window();
    let retries = Rc::new(Cell::new(0));
    let calls = retries.clone();
    app.on_reload_usage_details(move || calls.set(calls.get() + 1));
    app.on_clear_usage_period(|| panic!("retry must keep the selected period"));
    for (english, lang) in [(false, "zh"), (true, "en")] {
        app.global::<Appearance>().set_english(english);
        let mut page = details();
        page.failed = true;
        page.filters = "Codex CLI".into();
        page.rows = list(vec![]);
        app.set_usage_details(page.clone());
        capture_window(w, &format!("details-empty-error-{lang}"));
        press(w, 595., 492.);
        assert_eq!(retries.get(), 0);
        press(w, 340., 363.);
        assert_eq!(retries.replace(0), 1);
        page.pending = true;
        app.set_usage_details(page.clone());
        capture_window(w, &format!("details-loading-{lang}"));
        press(w, 340., 363.);
        assert_eq!(retries.get(), 0);

        page.pending = false;
        page.rows = list(vec![UsageDetailView {
            model: "gpt-5.4".into(),
            ..Default::default()
        }]);
        app.set_usage_details(page);
        capture_window(w, &format!("details-stale-error-{lang}"));
        press(w, 595., 492.);
        assert_eq!(retries.replace(0), 1);
        assert!(app.get_usage_details().has_period);
    }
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
    capture_window(w, "details");
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "details-narrow");
    press(w, 61., 180.);
    assert_eq!(action.get(), 0);
    press(w, 586., 180.);
    assert_eq!(action.get(), 1);
    press(w, 348., 180.);
    assert_eq!(action.get(), 2);
    press(w, 166., 240.);
    assert_eq!(action.get(), 10);
    press(w, 616., 489.);
    assert_eq!(action.get(), 21);
    press(w, 610., 105.);
    assert_eq!(action.get(), 31);
    let mut data = details();
    data.can_next = false;
    data.rows = Default::default();
    app.set_usage_details(data);
    capture_window(w, "details-empty");
    action.set(-1);
    press(w, 340., 374.);
    assert_eq!(action.get(), 31);
    escape(w);
    assert_eq!(action.get(), 30);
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
        resize_at_scale(window, factor, width, height);
        capture_window(window, name);
        press(window, 588., 180.);
        assert_eq!(sort.replace(-1), 1);
        press(window, 616., 489.);
        assert_eq!(page.replace(0), 1);
    }
}
