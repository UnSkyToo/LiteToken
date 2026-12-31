use super::*;

#[test]
fn tray_empty_hints_preserve_period_and_main_window_actions() {
    use crate::app::SyncSummary;
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let tray = QuickPanel::new().unwrap();
    let w = tray.window();
    let actions = Rc::new(Cell::new(-1));
    let out = actions.clone();
    tray.on_select_range(move |index| out.set(index));
    let out = actions.clone();
    tray.on_open_main(move || out.set(4));
    let empty = crate::domain::Report::default();
    let surface = Surface::default();
    let status = SyncStatus::Finished(SyncSummary::default());
    tray.set_data(QuickData {
        hint: sync_status::empty_report(&surface, Some(&empty), &status, false, false, false),
        activity: t::sources_missing().into(),
        summary: usage_summary(Some(&empty.totals)),
        empty: "当前范围暂无记录".into(),
        ..Default::default()
    });
    for (width, height, scale) in [(344, 460, 1.), (250, 350, 1.), (250, 350, 2.)] {
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        w.set_size(PhysicalSize::new(
            (width as f32 * scale) as u32,
            (height as f32 * scale) as u32,
        ));
        capture_window(w, &format!("tray-empty-{width}-{scale}"));
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(width as f32 - 85., 18.),
        });
        capture_window(w, &format!("tray-source-hover-{width}-{scale}"));
        press(w, width as f32 - 42., 60.);
        assert_eq!(actions.replace(-1), 3);
        press(w, 55., height as f32 - 22.);
        assert_eq!(actions.replace(-1), 4);
    }
}

#[test]
fn tray_today_keeps_the_cache_summary_when_switching_trends() {
    use crate::domain::{CacheSample, Period, Report, Totals};
    use crate::pricing::UNITS_PER_USD;
    use crate::ui::{DisplayedReport, Quick, slint_quick};
    use slint::Model;

    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let tray = QuickPanel::new().unwrap();
    let window = tray.window();
    window.set_size(PhysicalSize::new(344, 436));
    let date = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
    let weights = [
        0, 0, 2, 0, 0, 0, 0, 0, 3, 0, 26, 125, 166, 12, 74, 141, 232, 79, 110, 30, 0, 0, 0, 0,
    ];
    let counts = |n: u64| Totals {
        records: 5 * n,
        estimated_usd: Some(84 * UNITS_PER_USD / 100 * u128::from(n)),
        fresh_input: Some(14_400 * n),
        cache_write: Some(1_700 * n),
        cache_read: Some(1_650_000 * n),
        input: Some(1_666_100 * n),
        output: Some(2_400 * n),
        total: Some(1_668_500 * n),
        cache_sample: CacheSample {
            records: 5 * n,
            input: 1_666_100 * u128::from(n),
            read: 1_650_000 * u128::from(n),
        },
        ..Default::default()
    };
    let totals = counts(weights.iter().sum());
    let report = Report {
        series: vec![Period {
            date,
            totals: totals.clone(),
        }],
        totals,
        hourly: weights.map(counts).to_vec(),
        ..Default::default()
    };
    let mut quick = Quick {
        surface: Surface::default(),
        range: Range::Today,
        metric: Metric::Tokens,
        report: Some(DisplayedReport {
            query: Query {
                start: Some(date),
                end: Some(date),
                ..Default::default()
            },
            data: Box::new(report),
            version: Default::default(),
        }),
    };
    for (metric, name, tooltip) in [
        (Metric::Tokens, "tray-today", "3.9亿 Token"),
        (Metric::Records, "tray-records", "1,160 条"),
        (Metric::Cost, "tray-cost", "$194.88"),
    ] {
        quick.metric = metric;
        let mut data = slint_quick::report_view(&quick);
        data.activity = "19:30 已检查".into();
        assert_eq!(data.summary.cache_rate, "99.0%");
        assert_eq!(data.summary.cache_records, "5,000");
        assert_eq!(data.bars.row_data(16).unwrap().value, tooltip);
        tray.set_data(data);
        capture_window(window, name);
        press(window, 243., 324.);
        window.take_snapshot().unwrap();
        let point = slint_quick::selected_period(&tray).expect("pinned tray hour");
        assert_eq!((point.start, point.end), (date, date));
        assert_eq!(point.hour, Some(16));
    }
}

#[test]
fn tray_switches_period_and_metric_and_keeps_all_actions_reachable() {
    set_platform(Box::new(OffscreenPlatform)).unwrap();
    let tray = QuickPanel::new().unwrap();
    let window = tray.window();
    let (width, height) = crate::ui::slint_quick::POPUP_SIZE;
    window.set_size(PhysicalSize::new(width as u32, height as u32));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let pressed = Rc::new(Cell::new(-1));
    let out = pressed.clone();
    tray.on_select_range(move |i| out.set(i));
    let out = pressed.clone();
    tray.on_select_metric(move |metric| {
        out.set(match metric {
            Metric::Tokens => 4,
            Metric::Records => 5,
            Metric::Cost => 6,
            Metric::Cache => panic!("tray cache card must remain read-only"),
        })
    });
    let out = pressed.clone();
    tray.on_sync_now(move || out.set(7));
    let out = pressed.clone();
    tray.on_open_main(move || out.set(8));
    let out = pressed.clone();
    tray.on_quit(move || out.set(9));
    let out = pressed.clone();
    tray.on_settings(move || out.set(10));
    let out = pressed.clone();
    tray.on_sync_details(move || out.set(11));
    let check = |x, y, expected| {
        press(window, x, y);
        assert_eq!(pressed.replace(-1), expected, "coordinate {x},{y}");
    };
    let amounts = [
        0, 1, 2, 3, 1, 0, 0, 1, 0, 2, 1, 0, 1, 0, 0, 0, 2, 3, 6, 42, 45, 19, 70, 37, 210, 72, 124,
        520, 356, 182, 331, 411,
    ];
    let mut data = QuickData {
        period: 3,
        activity: "14:32 已检查".into(),
        summary: large_summary(),
        peak: "52.0亿".into(),
        peak_index: 27,
        middle: "26.0亿".into(),
        zero: "0".into(),
        labels: list(["3/24", "6/23", "9/22", "12/22"].map(Into::into).to_vec()),
        bars: list(
            amounts
                .into_iter()
                .enumerate()
                .map(|(i, n)| {
                    let first = NaiveDate::from_ymd_opt(2026, 3, 24).unwrap();
                    let edge = |slot: usize| first + Days::new((slot * 274).div_ceil(32) as u64);
                    let (date, value) = crate::ui::view::TrendBar {
                        sample_input: 0,
                        start: edge(i),
                        end: edge(i + 1).pred_opt().unwrap(),
                        value: Some(n as u128 * 10_000_000),
                    }
                    .tooltip(Metric::Tokens);
                    QuickBar {
                        ratio: n as f32 / 520.0,
                        present: n > 0,
                        date: date.into(),
                        interval: format!(
                            "{}–{}",
                            crate::ui::view::short_date(edge(i)),
                            crate::ui::view::short_date(edge(i + 1).pred_opt().unwrap())
                        )
                        .into(),
                        value: value.into(),
                        start_day: edge(i).num_days_from_ce(),
                        end_day: edge(i + 1).pred_opt().unwrap().num_days_from_ce(),
                    }
                })
                .collect(),
        ),
        ..Default::default()
    };
    tray.set_data(data.clone());
    capture_window(window, "tray-all");
    let plain = window.take_snapshot().unwrap();
    let point = slint::LogicalPosition::new(278., 322.);
    window.dispatch_event(WindowEvent::PointerMoved { position: point });
    capture_window(window, "tray-hover");
    assert!(plain.as_bytes() != window.take_snapshot().unwrap().as_bytes());
    press(window, point.x, point.y);
    window.dispatch_event(WindowEvent::PointerExited);
    assert!(plain.as_bytes() != window.take_snapshot().unwrap().as_bytes());
    let point_range = crate::ui::slint_quick::selected_period(&tray).unwrap();
    assert!(point_range.end > point_range.start && point_range.hour.is_none());
    press(window, point.x, point.y);
    window.dispatch_event(WindowEvent::PointerExited);
    assert!(plain.as_bytes() == window.take_snapshot().unwrap().as_bytes());
    assert!(crate::ui::slint_quick::selected_period(&tray).is_none());
    for (index, x) in [52., 130., 208., 288.].into_iter().enumerate() {
        check(x, 63., index as i32);
    }
    for (x, y, action) in [
        (55., 132., 4),
        (255., 132., 6),
        (62., 210., 5),
        (248., 210., -1),
        (165., 25., 7),
        (61., 413., 8),
        (294., 413., 9),
        (319., 25., 10),
    ] {
        check(x, y, action);
    }
    for (scale_factor, w, h, name) in [
        (1.5, 516, 654, "tray-150"),
        (2., 688, 872, "tray-200"),
        (1., 344, 436, "tray-100"),
    ] {
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        window.set_size(PhysicalSize::new(w, h));
        window.dispatch_event(WindowEvent::PointerExited);
        capture_window(window, name);
        check(52., 63., 0);
        check(65., 133., 4);
        check(65., 211., 5);
        check(244., 211., -1);
        check(253., 133., 6);
        check(165., 25., 7);
        check(233., 25., 11);
        check(294., 412., 9);
        check(319., 25., 10);
    }
    data.busy = true;
    data.activity = "同步中…".into();
    tray.set_data(data.clone());
    window.dispatch_event(WindowEvent::PointerExited);
    tray.global::<Appearance>().set_dark(true);
    capture_window(window, "tray-all-dark");
    check(165., 23., -1);
    check(233., 23., 11);
    data.busy = false;
    data.activity = "日志读取异常".into();
    tray.set_data(data);
    window.set_size(PhysicalSize::new(250, 350));
    capture_window(window, "tray-compact");
    check(94., 16., 7);
    check(44., 329., 8);
    check(211., 329., 9);
    check(233., 16., 10);
}
