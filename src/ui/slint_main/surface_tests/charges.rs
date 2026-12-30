use super::*;

fn fee_parts(rows: [(&str, &str, &str, &str); 4]) -> ModelRc<RecordFeePart> {
    list(
        rows.map(|(label, count, rate, subtotal)| RecordFeePart {
            label: label.into(),
            count: count.into(),
            rate: rate.into(),
            subtotal: subtotal.into(),
        })
        .to_vec(),
    )
}

fn inline_charge_sample() -> RecordFeeView {
    RecordFeeView {
        model: "claude-sonnet-4-6".into(),
        note: t::api_estimate().into(),
        counts: RecordCounts {
            input: "1,200".into(),
            output: "800".into(),
            cache_read: "6,000".into(),
            cache_write: "200".into(),
        },
        total: "$0.01815".into(),
        parts: fee_parts([
            ("新增输入", "1,200", "$3", "$0.0036"),
            ("输出", "800", "$15", "$0.012"),
            ("缓存读取", "6,000", "$0.30", "$0.0018"),
            ("常规缓存写入", "200", "$3.75", "$0.00075"),
        ]),
        ..Default::default()
    }
}

#[test]
fn single_fee_closes_when_its_detail_or_session_page_is_invalidated() {
    let app = app(950, 610);
    let w = app.window();
    for details_open in [true, false] {
        let mut data = app.get_data();
        data.busy = false;
        if details_open {
            app.set_usage_details(details());
        } else {
            app.set_usage_details(UsageDetailsView::default());
            data.analysis = AnalysisView {
                open: true,
                events: true,
                rows: list(vec![AnalysisLine::default()]),
                ..Default::default()
            };
        }
        app.set_data(data.clone());
        w.take_snapshot().unwrap();
        app.invoke_show_record_fee(
            0,
            RecordFeeView {
                total: "$1.23".into(),
                ..Default::default()
            },
        );
        data.busy = true;
        app.set_data(data.clone());
        w.take_snapshot().unwrap();
        assert!(
            app.get_record_fee_open(),
            "progress alone keeps the same snapshot"
        );
        if details_open {
            app.set_usage_details(UsageDetailsView {
                open: true,
                pending: true,
                ..Default::default()
            });
        } else {
            data.analysis.busy = true;
            data.analysis.rows = list(Vec::new());
            app.set_data(data);
        }
        w.take_snapshot().unwrap();
        assert!(
            !app.get_record_fee_open(),
            "an obsolete price must not cover a replacement page"
        );
        app.invoke_close_record_fee();
    }
}

#[test]
fn detail_focus_outline_survives_clipping_dividers_and_the_hovered_scrollbar() {
    use slint::Model;
    let app = app(1012, 620);
    let w = app.window();
    let mut page = details();
    page.has_period = false;
    page.summary = crate::ui::usage_details::summary_view(&Totals {
        records: 24,
        total: Some(160_800),
        estimated_usd: Some(208_800_000_000),
        cache_sample: crate::domain::CacheSample {
            records: 24,
            input: 141_600,
            read: 108_000,
        },
        ..Default::default()
    });
    let mut records = page.rows.iter().collect::<Vec<_>>();
    let mut first = records[1].clone();
    first.time = records[0].time.clone();
    first.session = "合成会话 · 核对长名称、缓存记录和各分项费用".into();
    records[0] = first.clone();
    page.rows = list(records);
    let window = app.as_weak();
    app.on_open_record_fee(move |index| {
        let mut fee = inline_charge_sample();
        fee.context = format!("{} · {} {}", first.tool, first.date, first.time).into();
        fee.session = first.session.clone();
        window.unwrap().invoke_show_record_fee(index, fee);
    });
    app.set_usage_details(page);
    let appearance = app.global::<Appearance>();
    appearance.set_system_palette(SystemPalette {
        canvas: Color::from_rgb_u8(0, 0, 0),
        ink: Color::from_rgb_u8(255, 255, 255),
        selection: Color::from_rgb_u8(255, 255, 0),
        selected_ink: Color::from_rgb_u8(0, 0, 0),
    });
    for (scale, width, height, theme) in [
        (1.0_f32, 1012, 620, "wide"),
        (1., 680, 520, "narrow"),
        (1.5, 680, 520, "dark-150"),
        (2., 680, 520, "contrast-200"),
    ] {
        let px = |n: f32| (n * scale).round() as usize;
        appearance.set_dark(theme == "dark-150");
        appearance.set_high_contrast(theme == "contrast-200");
        w.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        w.set_size(PhysicalSize::new(
            px(width as f32) as u32,
            px(height as f32) as u32,
        ));
        w.take_snapshot().unwrap();
        press(w, 65., 200.);
        w.dispatch_event(WindowEvent::PointerExited);
        capture_window(w, &format!("outline-{theme}"));
        assert_eq!(app.get_inline_row(), 0);
        w.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(width as f32 - 21., 224.),
        });
        capture_window(w, &format!("outline-hover-{theme}"));
        let frame = w.take_snapshot().unwrap();
        let stride = frame.width() as usize;
        let color = appearance.get_accent();
        let marked = |x: usize, y: usize| {
            let p = frame.as_slice()[y * stride + x];
            p.r.abs_diff(color.red()) <= 15
                && p.g.abs_diff(color.green()) <= 15
                && p.b.abs_diff(color.blue()) <= 15
        };
        // The header and outer frame can also be white in high contrast.
        // Only the focus outline leaves a gap before the scrollbar track.
        let edges = (px(163.)..px(245.))
            .filter(|&y| {
                !marked(stride - px(32.), y) && (px(30.)..stride - px(44.)).all(|x| marked(x, y))
            })
            .collect::<Vec<_>>();
        let top = *edges
            .first()
            .unwrap_or_else(|| panic!("missing focus frame at {theme}"));
        let bottom = *edges.last().unwrap();
        assert!(
            bottom - top >= px(if width == 680 { 40. } else { 34. }),
            "missing bottom edge at {theme}: {edges:?}"
        );
        for y in top + px(9.)..bottom - px(9.) {
            assert!(
                (px(19.)..px(23.)).any(|x| marked(x, y)),
                "left edge at {theme}, y={y}"
            );
            assert!(
                (stride - px(37.)..stride - px(33.)).any(|x| marked(x, y)),
                "right edge at {theme}, y={y}"
            );
        }
        escape(w);
        assert!(!app.get_record_fee_open());
    }
}

#[test]
fn closing_sync_details_preserves_the_expanded_charge_underneath() {
    let app = app(1000, 600);
    let w = app.window();
    let mut page = details();
    page.has_period = false;
    page.summary = FilterSummaryView {
        records: "28".into(),
        tokens: "124.8万".into(),
        cost: "$12.80".into(),
        rate: "60.0%".into(),
        ..Default::default()
    };
    app.set_usage_details(page);
    let weak = app.as_weak();
    app.on_open_record_fee(move |i| {
        weak.unwrap()
            .invoke_show_record_fee(i, inline_charge_sample())
    });
    app.set_sync_tools(list(Source::ALL.iter().map(|s| s.label().into()).collect()));
    let weak = app.as_weak();
    app.on_sync_details(move || {
        weak.unwrap().set_sync_details_view(SyncDetailsView {
            open: true,
            tool_status: list(vec!["检查完成".into(); 5]),
            tool_warning: list(vec![false; 5]),
            tool_success: list(vec!["2026-12-21 14:32:00".into(); 5]),
            ..Default::default()
        })
    });
    let weak = app.as_weak();
    app.on_close_sync_details(move || {
        weak.unwrap()
            .set_sync_details_view(SyncDetailsView::default())
    });
    w.take_snapshot().unwrap();
    press(w, 401., 221.);
    w.dispatch_event(WindowEvent::PointerExited);
    capture_window(w, "close-charge");
    let original = w.take_snapshot().unwrap();
    assert_eq!(app.get_inline_row(), 1);
    press(w, 826., 23.);
    w.dispatch_event(WindowEvent::PointerExited);
    capture_window(w, "close-sync");
    assert!(app.get_sync_details_view().open && app.get_record_fee_open());
    assert!(app.invoke_dismiss_dialog());
    capture_window(w, "close-first");
    assert!(!app.get_sync_details_view().open);
    assert_eq!(app.get_inline_row(), 1);
    let returned = w.take_snapshot().unwrap();
    // Compare the focus ring and the expanded record, excluding the animated scrollbar.
    for y in 211..470 {
        let row = 1000 * y + 20..1000 * y + 966;
        assert!(
            returned.as_slice()[row.clone()] == original.as_slice()[row],
            "row at y={y}"
        );
    }
    assert!(app.invoke_dismiss_dialog());
    capture_window(w, "close-second");
    assert!(!app.get_record_fee_open() && app.get_usage_details().open);
    assert!(!app.invoke_dismiss_dialog());
    // The collapsed row is still the keyboard target.
    key_and_render(w, Key::Return);
    assert_eq!(app.get_inline_row(), 1);
    for method in ["escape", "button", "settings"] {
        press(w, 826., 23.);
        w.take_snapshot().unwrap();
        assert!(app.get_sync_details_view().open);
        match method {
            "escape" => key_and_render(w, Key::Escape),
            "button" => press(w, 948., 81.),
            _ => {
                press(w, 790., 375.);
                w.take_snapshot().unwrap();
                assert!(app.get_data_settings_open());
                assert!(app.invoke_dismiss_dialog());
                capture_window(w, "close-settings");
                assert!(!app.get_editor_open() && app.get_sync_details_view().open);
                assert_eq!(app.get_inline_row(), 1);
                assert!(app.invoke_dismiss_dialog());
            }
        }
        w.take_snapshot().unwrap();
        assert!(!app.get_sync_details_view().open, "{method}");
        assert_eq!(app.get_inline_row(), 1, "{method}");
    }
    for _ in 0..3 {
        key_and_render(w, Key::DownArrow);
    }
    let scrolled = w.take_snapshot().unwrap();
    assert!(scrolled.as_slice()[260000..310000] != original.as_slice()[260000..310000]);
    press(w, 826., 23.);
    w.take_snapshot().unwrap();
    assert!(app.invoke_dismiss_dialog());
    w.dispatch_event(WindowEvent::PointerExited);
    let restored = w.take_snapshot().unwrap();
    for y in 170..540 {
        let row = 1000 * y + 20..1000 * y + 966;
        assert!(
            scrolled.as_slice()[row.clone()] == restored.as_slice()[row],
            "scroll at y={y}"
        );
    }
    key_and_render(w, Key::Return);
    assert!(
        !app.get_record_fee_open(),
        "Enter must still operate on the expanded row"
    );
}

#[test]
fn inline_charges_are_scoped_to_one_record_and_its_page() {
    let app = app(1000, 600);
    let w = app.window();
    let mut page = details();
    page.has_period = false;
    page.summary = FilterSummaryView {
        records: "28".into(),
        tokens: "124.8万".into(),
        cost: "$12.80".into(),
        ..Default::default()
    };
    app.set_usage_details(page.clone());
    let original = inline_charge_sample();
    let show = app.as_weak();
    let charge = original.clone();
    app.on_open_record_fee(move |index| {
        assert!(matches!(index, 1 | 8));
        show.unwrap().invoke_show_record_fee(index, charge.clone());
    });
    capture_window(w, "inline-list");
    press(w, 401., 221.);
    capture_window(w, "inline-fee");
    assert_eq!(app.get_inline_row(), 1);
    let mut variant = original.clone();
    variant.counts.input = "9,876,543".into();
    let wide = w.take_snapshot().unwrap();
    app.invoke_show_record_fee(1, variant);
    assert!(wide.as_slice() != w.take_snapshot().unwrap().as_slice());
    w.set_size(PhysicalSize::new(680, 520));
    let narrow = w.take_snapshot().unwrap();
    app.invoke_show_record_fee(1, original);
    assert!(narrow.as_slice() != w.take_snapshot().unwrap().as_slice());
    capture_window(w, "inline-fee-narrow");
    w.set_size(PhysicalSize::new(1000, 600));
    w.take_snapshot().unwrap();
    // The first activation already shows all rates. Escape returns to the
    // original row and Return can immediately reopen its disclosure.
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_record_fee_open());
    key_and_render(w, Key::Return);
    w.take_snapshot().unwrap();
    assert_eq!(app.get_inline_row(), 1);
    escape(w);
    w.take_snapshot().unwrap();
    press(w, 401., 509.);
    w.take_snapshot().unwrap();
    assert_eq!(app.get_inline_row(), 8);
    page.pending = true;
    app.set_usage_details(page);
    w.take_snapshot().unwrap();
    assert!(!app.get_record_fee_open());
}

#[test]
fn record_and_about_close_without_losing_details() {
    let app = app(950, 610);
    let w = app.window();
    use slint::Model;
    let mut page = details();
    let title = "测试项目 · 修复增量导入并核对同一会话在不同日期范围内的用量";
    let mut row = page.rows.row_data(1).unwrap();
    row.session = title.into();
    page.has_period = false;
    page.rows = list(vec![row]);
    page.can_next = false;
    page.summary_covers_page = true;
    page.summary = crate::ui::usage_details::summary_view(&Totals {
        records: 1,
        total: Some(8_200),
        estimated_usd: Some(18_150_000_000),
        cache_sample: crate::domain::CacheSample {
            records: 1,
            input: 7_400,
            read: 6_000,
        },
        ..Default::default()
    });
    app.set_usage_details(page);
    app.invoke_show_record_fee(
        0,
        RecordFeeView {
            context: "Claude Code · 2026-12-21 14:48:38".into(),
            session: title.into(),
            ..inline_charge_sample()
        },
    );
    capture_window(w, "record");
    w.set_size(PhysicalSize::new(680, 520));
    app.global::<Appearance>().set_english(true);
    Language::English.activate();
    let mut english = details();
    english.page = t::page_number(1).into();
    english.filters = format!("{} · {}", t::all_tools(), t::all_models()).into();
    english.rows = list(vec![UsageDetailView {
        model: "claude-sonnet-4-6".into(),
        time: "14:48:38".into(),
        date: "2026-12-21".into(),
        tool: "OpenCode".into(),
        cost_source: t::estimate().into(),
        ..Default::default()
    }]);
    english.can_next = false;
    app.set_usage_details(english);
    app.invoke_show_record_fee(
        0,
        RecordFeeView {
            model: "claude-sonnet-4-6".into(),
            context: "OpenCode · 2026-12-21 14:48:38".into(),
            note: t::api_estimate().into(),
            total: "$0.00075".into(),
            parts: list(vec![RecordFeePart {
                label: t::extended_write().into(),
                count: "200".into(),
                rate: "$3.75".into(),
                subtotal: "$0.00075".into(),
            }]),
            ..Default::default()
        },
    );
    capture_window(w, "record-en");
    app.set_usage_details(details());
    app.global::<Appearance>().set_english(false);
    Language::SimplifiedChinese.activate();
    w.set_size(PhysicalSize::new(950, 610));
    escape(w);
    assert!(!app.get_record_fee_open());
    assert!(app.get_usage_details().open);
    w.take_snapshot().unwrap();
    press(w, 901., 27.);
    w.take_snapshot().unwrap();
    press(w, 855., 296.);
    assert_eq!(app.get_settings_page(), SettingsPage::About);
    capture_window(w, "about");
    assert!(app.get_editor_open());
    escape(w);
    assert!(!app.get_editor_open());
    assert!(app.get_usage_details().open);
}

#[test]
fn session_charge_keeps_the_original_row_after_scrolling_and_escape() {
    let app = app(1000, 600);
    let w = app.window();
    let mut data = app.get_data();
    data.analysis = AnalysisView {
        open: true,
        events: true,
        can_back: true,
        parent_title: "合成会话".into(),
        scope: "2026-12-21".into(),
        summary: usage_summary(Some(&Totals {
            total: Some(14_400),
            records: 12,
            estimated_usd: Some(36_000_000_000),
            cache_sample: crate::domain::CacheSample {
                records: 12,
                input: 14_400,
                read: 0,
            },
            ..Default::default()
        })),
        rows: list(
            (0..12)
                .map(|i| AnalysisLine {
                    title: format!("gpt-5.4 · {i}").into(),
                    description: format!("Codex CLI · 2026-12-21 14:{i:02}:30").into(),
                    tokens: "1,200".into(),
                    cost: "$0.003".into(),
                    enabled: true,
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    };
    app.set_data(data);
    let weak = app.as_weak();
    let selected = Rc::new(Cell::new(None));
    let index = selected.clone();
    app.on_analysis_action(move |code| {
        assert!(code >= 10);
        index.set(Some(code - 10));
        weak.unwrap().invoke_show_record_fee(
            code - 10,
            RecordFeeView {
                model: "gpt-5.4".into(),
                context: format!("Codex CLI · 2026-12-21 14:{:02}:30", code - 10).into(),
                session: "合成会话 · 回归核对长名称、日期、计数和各分项费用 "
                    .repeat(5)
                    .into(),
                note: t::api_estimate().into(),
                total: "$0.003".into(),
                counts: RecordCounts {
                    input: "1,200".into(),
                    output: "0".into(),
                    cache_write: "0".into(),
                    cache_read: "0".into(),
                },
                parts: fee_parts([
                    (t::fresh_input(), "1,200", "$2.5", "$0.003"),
                    (t::output(), "0", "$15", "$0.00"),
                    (t::cache_read(), "0", "$0.25", "$0.00"),
                    (t::regular_write(), "0", "—", "$0.00"),
                ]),
            },
        );
    });
    for (width, height, y) in [(1000, 600, 495.), (680, 520, 415.)] {
        w.set_size(PhysicalSize::new(width, height));
        w.take_snapshot().unwrap();
        press(w, 200., y);
        let first = selected.take().unwrap();
        assert_eq!(app.get_inline_row(), first);
        capture_window(w, &format!("session-fee-{width}"));
        key_and_render(w, Key::DownArrow);
        capture_window(w, &format!("session-fee-scroll-{width}"));
        escape(w);
        w.take_snapshot().unwrap();
        assert!(!app.get_record_fee_open());
        key_and_render(w, Key::Return);
        assert_eq!(selected.take(), Some(first));
        escape(w);
        w.take_snapshot().unwrap();
        press(w, 200., y);
        assert_eq!(selected.take(), Some(first));
        escape(w);
        w.take_snapshot().unwrap();
    }
}

#[test]
fn exact_zero_explanations_and_the_one_failed_quote_are_visible_without_a_second_action() {
    use crate::domain::{PriceBasis, Tokens, UsageCursor, UsageDetail, UsagePrice, UsageSession};
    use crate::pricing::model_rates;
    use crate::ui::usage_details::{record_fee, summary_view};
    let app = app(1000, 600);
    let w = app.window();
    for (language, tag) in [
        (Language::SimplifiedChinese, "zh"),
        (Language::English, "en"),
    ] {
        language.activate();
        app.global::<Appearance>()
            .set_english(language == Language::English);
        let mut page = details();
        page.has_period = false;
        page.can_next = false;
        page.page = t::page_number(1).into();
        page.summary_covers_page = true;
        let mut all = Totals::default();
        let mut fees = Vec::new();
        let mut rows = Vec::new();
        for (index, (basis, model, source, amount, expected)) in [
            (
                PriceBasis::Recorded,
                "free-channel",
                "opencode",
                0,
                t::zero_logged(),
            ),
            (
                PriceBasis::Reference,
                "gpt-5.4",
                "codex",
                0,
                t::zero_quoted(),
            ),
            (
                PriceBasis::ReviewZero,
                "codex-auto-review",
                "codex",
                0,
                t::zero_policy(),
            ),
            (
                PriceBasis::Reference,
                "custom-model",
                "opencode",
                0,
                t::zero_failed(),
            ),
            (
                PriceBasis::Recorded,
                "custom-model",
                "opencode",
                1,
                t::logged_cost(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let n = if index == 1 { 0 } else { 1000 };
            let tokens = Tokens {
                input: Some(n),
                cache_read: Some(n / 2),
                cache_write: Some(0),
                output: Some(0),
                total: Some(n),
                ..Default::default()
            };
            let totals = Totals {
                records: 1,
                input: tokens.input,
                fresh_input: Some(n / 2),
                output: tokens.output,
                cache_read: tokens.cache_read,
                cache_write: tokens.cache_write,
                total: tokens.total,
                estimated_usd: Some(amount),
                unestimated_records: u64::from(index == 3),
                ..Default::default()
            };
            all.records += 1;
            all.unestimated_records += totals.unestimated_records;
            *all.total.get_or_insert(0) += n;
            *all.estimated_usd.get_or_insert(0) += amount;
            if n > 0 {
                all.cache_sample.records += 1;
                all.cache_sample.input += u128::from(n);
                all.cache_sample.read += u128::from(n / 2);
            }
            let date = NaiveDate::from_ymd_opt(2026, 12, 21)
                .unwrap()
                .and_hms_opt(14, 52 - index as u32, 38)
                .unwrap();
            let record = UsageDetail {
                model: model.into(),
                tokens,
                totals,
                cursor: UsageCursor {
                    source: source.into(),
                    event_key: index.to_string(),
                    timestamp: date
                        .and_local_timezone(chrono::Local)
                        .single()
                        .unwrap()
                        .timestamp(),
                    version: Default::default(),
                    value: None,
                },
                price: UsagePrice {
                    basis,
                    amount,
                    rates: model_rates(model),
                },
                session: Some(UsageSession {
                    fingerprint: "test-abc123".into(),
                    title: Some(
                        if tag == "zh" {
                            "合成项目 · 用量核对"
                        } else {
                            "Synthetic project · Usage review"
                        }
                        .into(),
                    ),
                }),
            };
            let fee = record_fee(&record, |_| None);
            assert!(fee.note.contains(expected));
            assert_eq!(
                fee.total,
                if index == 4 {
                    "$0.000000000001"
                } else {
                    "$0.00"
                }
            );
            rows.push(UsageDetailView {
                date: "2026-12-21".into(),
                time: date.format("%H:%M:%S").to_string().into(),
                tool: crate::domain::app_label(source).into(),
                session: fee.session.clone(),
                model: model.into(),
                counts: fee.counts.clone(),
                total: format_count(Some(n)).into(),
                cost: if amount == 0 { "$0.0000" } else { "<$0.0001" }.into(),
                cost_source: if basis == PriceBasis::Recorded {
                    t::logged_cost()
                } else {
                    t::estimate()
                }
                .into(),
            });
            fees.push(fee);
        }
        page.summary = summary_view(&all);
        assert_eq!(page.summary.unestimated, t::unestimated_count("1"));
        page.rows = list(rows);
        let mut data = app.get_data();
        data.sources = list(vec![t::all_tools().into()]);
        data.models = list(vec![t::all_models().into()]);
        data.activity = t::checked_time("14:32").into();
        data.summary = usage_summary(Some(&all));
        assert_eq!(data.summary.unestimated, "1");
        app.set_data(data);
        app.set_usage_details(page);
        let weak = app.as_weak();
        app.on_open_record_fee(move |index| {
            weak.unwrap()
                .invoke_show_record_fee(index, fees[index as usize].clone())
        });
        w.set_size(PhysicalSize::new(1000, 600));
        w.take_snapshot().unwrap();
        for (i, kind) in ["logged", "quoted", "policy", "failed", "tiny"]
            .iter()
            .enumerate()
        {
            press(w, 230., 202. + i as f32 * 42.);
            w.take_snapshot().unwrap();
            assert_eq!(app.get_inline_row(), i as i32);
            capture_window(w, &format!("zero-{tag}-{kind}"));
            if i == 3 {
                w.set_size(PhysicalSize::new(680, 520));
                capture_window(w, &format!("zero-{tag}-narrow"));
                let appearance = app.global::<Appearance>();
                appearance.set_system_palette(SystemPalette {
                    canvas: Color::from_rgb_u8(0, 0, 0),
                    ink: Color::from_rgb_u8(255, 255, 255),
                    selection: Color::from_rgb_u8(255, 255, 0),
                    selected_ink: Color::from_rgb_u8(0, 0, 0),
                });
                appearance.set_high_contrast(true);
                capture_window(w, &format!("zero-{tag}-contrast"));
                appearance.set_high_contrast(false);
                w.set_size(PhysicalSize::new(1000, 600));
            }
            escape(w);
            w.take_snapshot().unwrap();
            assert!(!app.get_record_fee_open());
        }
    }
    Language::SimplifiedChinese.activate();
}
