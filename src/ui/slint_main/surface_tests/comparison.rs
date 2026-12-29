use super::*;

#[test]
fn english_comparison_keeps_the_period_order_and_the_largest_change_visible() {
    Language::English.activate();
    let (main, comparison, _) = comparison_sample();
    assert_eq!(
        comparison.periods,
        "Current 12/17–12/23  ·  Previous 12/10–12/16"
    );
    let ui = app(1000, 600);
    ui.global::<Appearance>().set_english(true);
    let mut data = ui.get_data();
    data.metric = Metric::Tokens;
    data.sources = list(vec![t::all_tools().into()]);
    data.models = list(vec![t::all_models().into()]);
    data.summary = usage_summary(main.displayed_report().map(|r| &r.totals));
    data.comparison = comparison;
    ui.set_data(data.clone());
    capture_window(ui.window(), "comparison-model-en");
    data.by_model = false;
    ui.set_data(data);
    capture_window(ui.window(), "comparison-tool-en");
    ui.window().set_size(PhysicalSize::new(680, 520));
    capture_window(ui.window(), "comparison-tool-en-compact");
    press(ui.window(), 90., 308.);
    assert!(ui.get_comparison_open());
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_card_keeps_report_price_explanation_without_periods() {
    use crate::domain::{ComparisonStatus, PeriodComparison, Report};
    use crate::ui::comparison::report_view;
    let ui = app(1000, 600);
    let w = ui.window();
    let mut main = Main::new();
    main.range = Range::All;
    for (language, tag) in [
        (Language::SimplifiedChinese, "zh"),
        (Language::English, "en"),
    ] {
        language.activate();
        ui.global::<Appearance>()
            .set_english(language == Language::English);
        for (status, scope) in [
            (ComparisonStatus::NotApplicable, "all"),
            (ComparisonStatus::AmbiguousTime, "clock"),
        ] {
            let totals = Totals {
                records: 5,
                recorded_cost_records: 4,
                unestimated_records: 1,
                estimated_usd: Some(0),
                total: Some(500),
                cache_sample: crate::domain::CacheSample {
                    records: 5,
                    read: 100,
                    input: 500,
                },
                ..Default::default()
            };
            let mut data = ui.get_data();
            data.period = 3;
            data.metric = Metric::Cost;
            data.activity = t::checked_time("14:27").into();
            data.range_caption = "2026-12-21 – 2026-12-22".into();
            data.summary = usage_summary(Some(&totals));
            main.apply_report(
                Query::default(),
                Box::new(Report {
                    totals,
                    comparison: Some(Box::new(PeriodComparison {
                        status,
                        ..Default::default()
                    })),
                    ..Default::default()
                }),
                Default::default(),
            );
            data.comparison =
                report_view(&main, &SyncStatus::Finished(Default::default()), |_| None);
            assert_eq!(data.comparison.cost.card_unestimated, "1");
            assert!(data.comparison.cost.coverage.is_empty());
            ui.set_data(data.clone());
            w.set_size(PhysicalSize::new(1000, 600));
            w.take_snapshot().unwrap();
            press(w, 130., 580.);
            assert!(ui.get_comparison_open());
            w.dispatch_event(WindowEvent::PointerExited);
            for (width, height) in [(1000, 600), (680, 520)] {
                w.set_size(PhysicalSize::new(width, height));
                capture_window(w, &format!("price-{scope}-{tag}-{width}"));
                let with = w.take_snapshot().unwrap();
                let mut clean = data.clone();
                clean.comparison.cost.card_unestimated = Default::default();
                ui.set_data(clean);
                let without = w.take_snapshot().unwrap();
                // Only the cost card's previously empty subtitle changes.
                let stride = width as usize;
                let y = 139 * stride..174 * stride;
                assert!(with.as_slice()[y.clone()] != without.as_slice()[y]);
                assert!(with.as_slice()[180 * stride..] == without.as_slice()[180 * stride..]);
                ui.set_data(data.clone());
            }
            escape(w);
        }
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_titles_fit_between_the_short_and_full_widths() {
    // Compare the glyphs up to the gap before the selectors. Every width
    // must render one of the two complete labels, never a clipped prefix.
    fn title(w: &slint::Window) -> Vec<u32> {
        let frame = w.take_snapshot().unwrap();
        let mut result = Vec::new();
        for x in 28..164 {
            let column = (194..216).fold(0u32, |bits, y| {
                let pixel = frame.as_slice()[y * frame.width() as usize + x];
                (bits << 1) | u32::from(pixel.r < 160)
            });
            result.push(column);
            if result.ends_with(&[0; 8]) {
                break;
            }
        }
        result
    }
    let ui = app(1000, 600);
    let w = ui.window();
    for (language, tag) in [
        (Language::English, "en"),
        (Language::SimplifiedChinese, "zh"),
    ] {
        language.activate();
        ui.global::<Appearance>()
            .set_english(language == Language::English);
        let (main, _, partial) = comparison_sample();
        for (metric, kind) in [
            (Metric::Cache, "rate"),
            (Metric::Cost, "cost"),
            (Metric::Records, "records"),
            (Metric::Tokens, "tokens"),
        ] {
            let mut data = ui.get_data();
            data.metric = metric;
            data.activity = t::checked_time("14:32").into();
            data.summary = usage_summary(main.displayed_report().map(|r| &r.totals));
            data.range_caption = "2026-12-17 – 2026-12-23".into();
            data.comparison = partial.clone();
            ui.set_data(data);
            w.set_size(PhysicalSize::new(1000, 600));
            w.take_snapshot().unwrap();
            press(w, 130., 580.);
            assert!(ui.get_comparison_open());
            w.dispatch_event(WindowEvent::PointerExited);
            let wide = title(w);
            capture_window(w, &format!("title-{tag}-{kind}-1000"));
            w.set_size(PhysicalSize::new(680, 520));
            let narrow = title(w);
            capture_window(w, &format!("title-{tag}-{kind}-680"));
            assert!(wide.len() > narrow.len(), "{tag} {kind}");
            for width in [820, 840, 842, 850, 860, 880, 900, 920, 940] {
                w.set_size(PhysicalSize::new(width, 520));
                let actual = title(w);
                capture_window(w, &format!("title-{tag}-{kind}-{width}"));
                assert!(
                    actual == wide || actual == narrow,
                    "{tag} {kind} {width}, glyph widths = {} / {} / {}",
                    narrow.len(),
                    actual.len(),
                    wide.len()
                );
            }
            escape(w);
        }
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_cards_keep_checked_deltas_when_only_source_skips_are_present() {
    use slint::Model;
    let (_, ok, partial) = comparison_sample();
    assert!(ok.partial.is_empty());
    assert!(partial.partial.contains("OpenCode") && partial.partial.contains("跳过 3 条"));
    assert!(!partial.sync_issue);
    assert_eq!(partial.tokens.summary, ok.tokens.summary);
    assert_eq!(partial.tokens.net, "+417,585,230");
    assert_eq!(partial.periods, "本期 12/17–12/23  ·  上期 12/10–12/16");
    assert_eq!(partial.tokens.card_value, "46.61亿");
    assert_eq!(partial.tokens.card_baseline, "42.43亿");
    assert_eq!(partial.tokens.relative, "+9.84%");
    assert_eq!(partial.records.relative, "+13.58%");
    assert_eq!(partial.tokens.models.row_count(), 5);
    assert_eq!(partial.tokens.sources.row_count(), 4);
    assert_eq!(partial.tokens.models.row_data(0).unwrap().magnitude, 1.);
    assert!(partial.cache.relative.ends_with("个百分点"));
    assert_eq!(partial.cost.net, "+$212.24");
    let app = app(1000, 600);
    let w = app.window();
    let mut data = app.get_data();
    data.range_caption = "2026-12-17  —  2026-12-23".into();
    data.metric = Metric::Tokens;
    data.comparison = ok;
    app.set_data(data.clone());
    w.take_snapshot().unwrap();
    press(w, 100., 580.);
    capture_window(w, "cards");
    press(w, 350., 69.);
    capture_window(w, "cards-periods");
    escape(w);
    assert!(
        app.get_comparison_open(),
        "Esc closes only the aligned periods"
    );
    w.take_snapshot().unwrap();
    key_and_render(w, Key::Return);
    let reopened = w.take_snapshot().unwrap();
    escape(w);
    assert!(app.get_comparison_open());
    assert!(reopened.as_slice() != w.take_snapshot().unwrap().as_slice());
    key_and_render(w, " ");
    escape(w);
    assert!(app.get_comparison_open());
    for (x, name) in [
        (365., "cards-cost"),
        (620., "cards-records"),
        (869., "cards-cache"),
        (125., "cards-token"),
    ] {
        press(w, x, 164.);
        capture_window(w, name);
    }
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    app.on_select_sync_tool(move |n| out.set(n));
    data.comparison = partial;
    app.set_data(data);
    capture_window(w, "cards-partial");
    press(w, 865., 572.);
    assert_eq!(selected.get(), 2);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "cards-narrow");
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(1000, 600));
    capture_window(w, "cards-dark");
}

#[test]
fn comparison_shortcut_reuses_the_overview_and_restores_the_drilled_group() {
    let app = app(1000, 600);
    hook_analysis_navigation(&app);
    let w = app.window();
    let mut data = app.get_data();
    data.metric = Metric::Cost;
    data.by_model = false;
    let change = |key: &str, name: &str, old: &str, new: &str, delta: &str| ChangeItem {
        key: key.into(),
        title: name.into(),
        previous: old.into(),
        current: new.into(),
        change: delta.into(),
        brief: delta.into(),
        increase: delta.starts_with('+'),
        can_browse: true,
        ..Default::default()
    };
    data.comparison = ChangeView {
        scope: Default::default(),
        previous: "2026-12-08 00:00  –  2026-12-14 14:32".into(),
        current: "2026-12-15 00:00  –  2026-12-21 14:32".into(),
        cost: ChangeMetric {
            value: "$12.80".into(),
            baseline: "$10.00".into(),
            summary: "+$2.80  ·  +28.0%".into(),
            sources: list(vec![
                change("codex", "Codex CLI", "$4.00", "$8.20", "+$4.20"),
                change("claude", "Claude Code", "$4.00", "$2.10", "−$1.90"),
                change("gemini", "Gemini CLI", "$2.00", "$2.50", "+$0.50"),
            ]),
            models: list(vec![
                change("gpt-5.4", "gpt-5.4", "$4.00", "$8.20", "+$4.20"),
                change(
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6",
                    "$4.00",
                    "$2.10",
                    "−$1.90",
                ),
                change("gemini-3-pro", "gemini-3-pro", "$2.00", "$2.50", "+$0.50"),
            ]),
            ..Default::default()
        },
        tokens: ChangeMetric {
            value: "1,248,000".into(),
            baseline: "1,040,000".into(),
            summary: "+20.8万  ·  +20.0%".into(),
            models: list(vec![change(
                "gpt-5.4",
                "gpt-5.4",
                "1,040,000",
                "1,248,000",
                "+208,000",
            )]),
            ..Default::default()
        },
        ..Default::default()
    };
    app.set_data(data);
    let selected = Rc::new(Cell::new(None));
    let out = selected.clone();
    let weak = app.as_weak();
    app.on_browse_change(move |model, key, cost| {
        out.set(Some((model, key.to_string(), cost)));
        let app = weak.unwrap();
        let mut data = app.get_data();
        data.analysis = AnalysisView {
            open: true,
            filtered: true,
            scope: "近 7 天 · Codex CLI".into(),
            ..Default::default()
        };
        app.set_data(data);
    });
    w.take_snapshot().unwrap();
    press(w, 402., 580.);
    capture_window(w, "comparison-default");
    assert!(app.get_comparison_open());
    assert!(
        !app.get_data().analysis.open,
        "summary must not request session data"
    );
    press(w, 148., 253.);
    capture_window(w, "comparison-tool-expanded");
    for keyboard in [false, true] {
        press(w, 484., 354.);
        w.take_snapshot().unwrap();
        assert_eq!(selected.take(), Some((false, "codex".into(), true)));
        assert!(app.get_data().analysis.filtered && !app.get_comparison_open());
        if keyboard {
            escape(w);
        } else {
            press(w, 105., 205.);
            w.take_snapshot().unwrap();
            assert!(app.get_data().analysis.directory);
            press(w, 60., 68.);
        }
        w.take_snapshot().unwrap();
        assert!(app.get_comparison_open() && !app.get_data().analysis.open);
    }
    // A refresh changes the order. The expanded action must still belong to Codex.
    let mut refreshed = app.get_data();
    refreshed.comparison.cost.sources = list(vec![
        change("claude", "Claude Code", "$2.00", "$7.20", "+$5.20"),
        change("codex", "Codex CLI", "$6.00", "$3.50", "−$2.50"),
        change("gemini", "Gemini CLI", "$2.00", "$2.10", "+$0.10"),
    ]);
    app.set_data(refreshed);
    capture_window(w, "comparison-reordered");
    press(w, 484., 398.);
    w.take_snapshot().unwrap();
    assert_eq!(selected.take(), Some((false, "codex".into(), true)));
    escape(w);
    w.take_snapshot().unwrap();
    press(w, 143., 205.); // Models
    press(w, 130., 165.); // Token card
    w.take_snapshot().unwrap();
    press(w, 148., 253.);
    w.take_snapshot().unwrap();
    press(w, 484., 354.);
    w.take_snapshot().unwrap();
    assert_eq!(selected.take(), Some((true, "gpt-5.4".into(), false)));
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    assert_eq!(app.get_data().metric, Metric::Cost);
    assert!(!app.get_data().by_model);
    // On the report-only route the user can switch sections before a browser exists.
    press(w, 108., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_composition_open() && !app.get_data().analysis.open);
    press(w, 46., 68.);
    w.take_snapshot().unwrap();
    press(w, 106., 205.);
    w.take_snapshot().unwrap();
    assert!(app.get_data().analysis.open && app.get_data().analysis.directory);
    press(w, 165., 68.);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    app.global::<Appearance>().set_dark(true);
    w.set_size(PhysicalSize::new(680, 520));
    capture_window(w, "comparison-narrow");
    press(w, 100., 251.);
    capture_window(w, "comparison-narrow-expanded");
    press(w, 340., 345.);
    w.take_snapshot().unwrap();
    assert_eq!(selected.take(), Some((true, "gpt-5.4".into(), false)));
    escape(w);
    w.take_snapshot().unwrap();
    assert!(app.get_comparison_open());
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_data().analysis.open && !app.get_comparison_open());
}

#[test]
fn missing_period_has_one_reason_and_yields_to_source_errors() {
    use crate::domain::{ComparisonPeriod, ComparisonStatus, PeriodComparison, Report};
    use crate::ui::comparison::report_view;

    let app = app(680, 520);
    let w = app.window();
    let mut main = Main::new();
    let sync = SyncStatus::Finished(Default::default());
    let period = |day| {
        let start = NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        ComparisonPeriod {
            start,
            end: start + chrono::Days::new(7),
            ..Default::default()
        }
    };
    for (status, language, expected, name) in [
        (
            ComparisonStatus::NoPrevious,
            Language::SimplifiedChinese,
            "上期 · 暂无记录",
            "prior",
        ),
        (
            ComparisonStatus::NoCurrent,
            Language::English,
            "Current · No records",
            "current",
        ),
    ] {
        language.activate();
        app.global::<Appearance>()
            .set_english(language == Language::English);
        main.apply_report(
            Query::default(),
            Box::new(Report {
                comparison: Some(Box::new(PeriodComparison {
                    status,
                    previous: period(8),
                    current: period(15),
                })),
                ..Default::default()
            }),
            Default::default(),
        );
        let mut data = app.get_data();
        data.summary = usage_summary(Some(&Totals::default()));
        data.sources = list(vec![t::all_tools().into()]);
        data.models = list(vec![t::all_models().into()]);
        data.comparison = report_view(&main, &sync, |_| None);
        assert!(data.comparison.tokens.summary.is_empty());
        assert_eq!(data.comparison.tokens.reason, expected);
        app.set_data(data.clone());
        capture_window(w, &format!("empty-period-{name}"));
        press(w, 600., 308.);
        assert!(app.get_comparison_open());
        escape(w);
        let failure = report_view(&main, &SyncStatus::ConfigError, |_| None);
        assert!(failure.sync_issue);
        assert_eq!(failure.tokens.reason, t::settings_error());
        assert!(failure.tokens.summary.is_empty());
    }
    Language::SimplifiedChinese.activate();
}

#[test]
fn comparison_remedies_keep_the_original_comparison_available() {
    let app = app(1120, 664);
    let w = app.window();
    let regular = w.take_snapshot().unwrap();
    let mut data = app.get_data();
    data.status = "最近检查 12-21 14:32 · 跳过 53 条".into();
    data.comparison.sync_issue = true;
    data.comparison.sync_tool = 2;
    data.comparison.tokens = ChangeMetric {
        summary: "暂无法比较".into(),
        reason: "OpenCode · 同步跳过 53 条".into(),
        ..Default::default()
    };
    let opened = Rc::new(Cell::new(false));
    let out = opened.clone();
    app.on_sync_details(move || out.set(true));
    let selected = Rc::new(Cell::new(-1));
    let out = selected.clone();
    app.on_select_sync_tool(move |i| out.set(i));
    app.set_data(data.clone());
    capture_window(w, "sync-issue");
    let issue = w.take_snapshot().unwrap();
    let toolbar = 48 * issue.width() as usize;
    assert!(regular.as_slice()[..toolbar] == issue.as_slice()[..toolbar]);
    press(w, 955., 24.);
    assert!(opened.get() && selected.get() == 2);
    assert!(!app.get_comparison_open());
    press(w, 837., 632.);
    assert!(app.get_comparison_open());
    capture_window(w, "comparison-sync-issue");
    escape(w);
    w.take_snapshot().unwrap();
    assert!(!app.get_comparison_open());
}

#[test]
fn comparison_explains_disjoint_and_reweighted_groups_in_both_languages() {
    use crate::domain::{
        Breakdown, CacheSample, ComparisonPeriod, ComparisonStatus, PeriodComparison, Report,
    };
    use crate::ui::comparison::report_view;
    let app = app(1000, 600);
    let w = app.window();
    let period = |day, groups: &[(&str, u128, u128)]| {
        let start = NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let mut p = ComparisonPeriod {
            start,
            end: start + chrono::Days::new(1),
            ..Default::default()
        };
        for &(name, read, input) in groups {
            let total = input as u64;
            let totals = Totals {
                records: 1,
                total: Some(total),
                estimated_usd: Some(0),
                cache_sample: CacheSample {
                    records: 1,
                    input,
                    read,
                },
                ..Default::default()
            };
            p.totals.records += 1;
            *p.totals.total.get_or_insert(0) += total;
            p.totals.estimated_usd = Some(0);
            p.totals.cache_sample.input += input;
            p.totals.cache_sample.read += read;
            p.totals.cache_sample.records += 1;
            p.models.push(Breakdown {
                name: name.into(),
                totals,
            });
        }
        p.sources = p.models.clone();
        p
    };
    let mut main = Main::new();
    for (english, tag) in [(false, "zh"), (true, "en")] {
        app.global::<Appearance>().set_english(english);
        if english {
            Language::English
        } else {
            Language::SimplifiedChinese
        }
        .activate();
        for (kind, previous, current) in [
            (
                "disjoint",
                period(21, &[("A", 80, 100)]),
                period(22, &[("B", 20, 100)]),
            ),
            (
                "weighted",
                period(21, &[("A", 810, 900), ("B", 30, 100)]),
                period(22, &[("A", 90, 100), ("B", 270, 900)]),
            ),
            (
                "offset",
                period(21, &[("A", 80, 100), ("B", 20, 100)]),
                period(22, &[("A", 20, 100), ("B", 80, 100)]),
            ),
        ] {
            let mut data = app.get_data();
            data.metric = Metric::Cache;
            data.by_model = true;
            data.sources = list(vec![t::all_tools().into()]);
            data.models = list(vec![t::all_models().into()]);
            data.range_caption = "2026-12-22".into();
            data.summary = usage_summary(Some(&current.totals));
            main.apply_report(
                Query::default(),
                Box::new(Report {
                    totals: current.totals.clone(),
                    comparison: Some(Box::new(PeriodComparison {
                        current,
                        previous,
                        status: ComparisonStatus::Ready,
                    })),
                    ..Default::default()
                }),
                Default::default(),
            );
            data.comparison =
                report_view(&main, &SyncStatus::Finished(Default::default()), |_| None);
            app.set_data(data);
            w.set_size(PhysicalSize::new(1000, 600));
            capture_window(w, &format!("rate-{tag}-{kind}-overview"));
            press(w, 130., 580.);
            assert!(app.get_comparison_open());
            w.dispatch_event(WindowEvent::PointerExited);
            capture_window(w, &format!("rate-{tag}-{kind}"));
            w.set_size(PhysicalSize::new(680, 520));
            capture_window(w, &format!("rate-{tag}-{kind}-small"));
            if kind == "weighted" {
                press(w, 405., 68.);
                capture_window(w, &format!("rate-{tag}-inputs"));
                escape(w);
                w.take_snapshot().unwrap();
            }
            escape(w);
            assert!(!app.get_comparison_open());
        }
    }
    Language::SimplifiedChinese.activate();
}
