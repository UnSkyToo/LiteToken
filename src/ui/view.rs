use chrono::{Datelike, NaiveDate};
use litetoken::store::daily_buckets;
use windows_sys::Win32::{
    Graphics::Gdi::{DT_LEFT, DT_WORDBREAK},
    UI::WindowsAndMessaging::HICON,
};

use crate::domain::{Breakdown, GroupBy, Period, Totals, app_label};
use crate::pricing::{CODEX_AUTO_REVIEW_MODEL, UNITS_PER_USD, model_rates, rate_label, usd};

use super::draw::{Box2, Canvas, Color, Theme, blend};
use super::{Action, Chart, DateBounds, Hit, Main, Metric, Quick, Range, Rank, Surface, today};

pub const QUICK_WIDTH: i32 = 366;
pub const QUICK_HEIGHT: i32 = 429;
pub(super) const BRAND_SIZE: i32 = 32;
const PANEL_GAP: i32 = 16;
const METRIC_GAP: i32 = 12;
const METRIC_HEIGHT: i32 = 96;
const DETAIL_GAP: i32 = 8;
const DETAIL_HEIGHT: i32 = 48;
const CHART_HEIGHT: i32 = 310;
const STACKED_RANK_HEIGHT: i32 = 284;
const CHART_UNIT_WIDTH: i32 = 56;

struct MainLayout {
    stacked: bool,
    metrics_top: i32,
    chart: Box2,
    footer_top: i32,
}

impl MainLayout {
    fn new(width: i32) -> Self {
        let stacked = width < 770;
        let metrics_top = if stacked { 226 } else { 184 };
        let content_width = width - 48;
        let chart_width = if stacked {
            content_width
        } else {
            content_width - (content_width * 34 / 100).max(255) - PANEL_GAP
        };
        let chart = Box2::new(
            24,
            metrics_top + METRIC_HEIGHT + DETAIL_GAP + DETAIL_HEIGHT + PANEL_GAP,
            chart_width,
            CHART_HEIGHT,
        );
        let footer_top = chart.y
            + CHART_HEIGHT
            + PANEL_GAP
            + if stacked {
                STACKED_RANK_HEIGHT + PANEL_GAP
            } else {
                0
            };
        Self {
            stacked,
            metrics_top,
            chart,
            footer_top,
        }
    }
}

pub fn main_height(width: i32) -> i32 {
    MainLayout::new(width).footer_top + 76
}

pub(super) fn main_chart_bounds(width: i32) -> Box2 {
    MainLayout::new(width).chart
}

pub(super) fn format_count(value: Option<u64>) -> String {
    let Some(value) = value else {
        return "—".to_owned();
    };
    let digits = value.to_string();
    let mut output = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            output.push(',');
        }
        output.push(digit);
    }
    output
}

pub(super) fn token_count(value: Option<u64>) -> String {
    let Some(count) = value.filter(|&count| count >= 10_000) else {
        return format_count(value);
    };
    for (unit, factor) in [
        ("万", 10_000),
        ("亿", 100_000_000),
        ("万亿", 1_000_000_000_000),
    ] {
        let tenths = (u128::from(count) * 10 + factor / 2) / factor;
        if tenths < 100_000 || unit == "万亿" {
            return format!("{}.{}{unit}", tenths / 10, tenths % 10);
        }
    }
    unreachable!("the largest Token unit has no upper bound")
}

fn fitting_count(value: Option<u64>, width: i32, max_size: i32) -> (String, i32) {
    let text = token_count(value);
    let size = fitting_size(&text, width).clamp(11, max_size);
    (text, size)
}

fn fitting_size(text: &str, width: i32) -> i32 {
    let width_at_100 = text
        .chars()
        .map(|c| match c {
            ',' | '.' => 26,
            '万' | '亿' => 100,
            _ => 59,
        })
        .sum::<i32>()
        .max(1);
    width * 100 / width_at_100
}

fn compact_usd(value: Option<u128>) -> String {
    if let Some(value) = value {
        for (unit, factor) in [("亿", 100_000_000), ("万", 10_000)] {
            if value >= UNITS_PER_USD * factor {
                return format!(
                    "${:.1}{unit}",
                    value as f64 / (UNITS_PER_USD * factor) as f64
                );
            }
        }
    }
    usd(value)
}

impl Metric {
    pub(super) fn unit(self) -> &'static str {
        match self {
            Self::Tokens => "Token",
            Self::Cost => "USD",
        }
    }

    pub(super) fn value(self, totals: &Totals) -> Option<u128> {
        match self {
            Self::Tokens => totals.total.map(u128::from),
            Self::Cost => totals.estimated_usd,
        }
    }

    pub(super) fn detail(self, totals: &Totals) -> String {
        self.detail_value(self.value(totals))
    }

    pub(super) fn detail_value(self, value: Option<u128>) -> String {
        match self {
            Self::Tokens => format!("{} Token", token_count(value.map(|v| v as u64))),
            Self::Cost => usd(value),
        }
    }

    pub(super) fn tick(self, value: u128) -> String {
        match self {
            Self::Tokens => token_count(Some(value as u64)),
            Self::Cost => compact_usd(Some(value)),
        }
    }
}

pub fn short_date(date: NaiveDate) -> String {
    format!("{}/{}", date.month(), date.day())
}

pub(super) fn date_text(bounds: DateBounds) -> String {
    match bounds {
        (Some(start), Some(end)) if start == end => start.format("%Y-%m-%d").to_string(),
        (Some(start), Some(end)) => format!(
            "{}  —  {}",
            start.format("%Y-%m-%d"),
            end.format("%Y-%m-%d")
        ),
        _ => "全部日期".to_owned(),
    }
}

pub(super) fn price_note(totals: Option<&Totals>) -> String {
    let Some(totals) = totals else {
        return String::new();
    };
    let missing = totals.records.saturating_sub(totals.priced_records);
    if missing != 0 {
        format!("{} 条未计价", format_count(Some(missing)))
    } else if totals.historical_records > 0 {
        "含已保存的历史估算".into()
    } else if totals.recorded_cost_records > 0 {
        "含日志记录费用".into()
    } else if totals.estimated_usd.is_some() {
        "按标准 API 单价".into()
    } else {
        String::new()
    }
}

pub(super) fn review_price_note(row: &Breakdown, use_luna: bool) -> Option<&'static str> {
    (row.name == CODEX_AUTO_REVIEW_MODEL && row.totals.priced_records != 0).then_some(if use_luna {
        "含 GPT-5.6 Luna 估算"
    } else {
        "含本地零价估算"
    })
}

#[derive(Clone, Copy)]
pub(super) struct TrendBar {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub value: Option<u128>,
}

impl TrendBar {
    pub(super) fn tooltip(self, metric: Metric) -> (String, String) {
        let start = self.start.format("%Y-%m-%d");
        let date = if self.start == self.end {
            start.to_string()
        } else {
            format!("{start} 至 {}", self.end.format("%Y-%m-%d"))
        };
        let value = if metric == Metric::Cost && self.value.is_none() {
            "未计价".to_owned()
        } else {
            metric.detail_value(self.value)
        };
        (date, value)
    }
}

pub struct Scene<'a> {
    canvas: &'a mut Canvas,
    theme: &'a Theme,
    brand: HICON,
    hits: Vec<Hit>,
    focus: Option<&'a Action>,
    hover: Option<&'a Action>,
    pointer: Option<(i32, i32)>,
    chart_opacity: u8,
}

impl<'a> Scene<'a> {
    pub fn new(
        canvas: &'a mut Canvas,
        theme: &'a Theme,
        surface: &'a Surface,
        brand: HICON,
    ) -> Self {
        Self {
            canvas,
            theme,
            brand,
            hits: Vec::with_capacity(48),
            focus: surface.focus.as_ref(),
            hover: surface.hover.as_ref(),
            pointer: surface.pointer,
            chart_opacity: 255,
        }
    }

    fn finish(mut self, show_focus: bool, primary: Action) -> Vec<Hit> {
        if show_focus
            && let Some(hit) = self.hits.iter().find(|hit| Some(&hit.action) == self.focus)
        {
            let color = if hit.action == primary {
                self.theme.on_primary
            } else {
                self.theme.accent
            };
            self.canvas.focus(hit.rect.inset(2), color);
        }
        std::mem::take(&mut self.hits)
    }

    fn panel(&self, rect: Box2) {
        let t = self.theme;
        self.canvas
            .rounded(rect, 12, t.surface, t.high_contrast.then_some(t.line));
    }

    fn plot_color(&self, ink: Color) -> Color {
        blend(self.theme.surface, ink, self.chart_opacity)
    }

    fn button(&mut self, rect: Box2, label: &str, action: Action, selected: bool, primary: bool) {
        let t = self.theme;
        let hovered = self.hover == Some(&action);
        let quiet = matches!(
            action,
            Action::Settings | Action::Exit | Action::RankPage(_)
        );
        let outline = t.high_contrast.then_some(t.line);
        let (fill, color, border) = if primary {
            let fill = if hovered { t.primary_hover } else { t.primary };
            (Some(fill), t.on_primary, outline)
        } else if selected || hovered {
            (
                Some(t.selection),
                t.accent_dark,
                t.high_contrast.then_some(t.accent),
            )
        } else if quiet && !t.high_contrast {
            (None, t.muted, None)
        } else {
            (Some(t.surface), t.text, Some(t.line))
        };
        if let Some(fill) = fill {
            self.canvas.rounded(rect, 7, fill, border);
        }
        self.canvas
            .center(rect.inset(3), label, 13, selected || primary, color);
        self.hits.push(Hit {
            rect,
            action,
            tab: true,
        });
    }

    fn segment(&mut self, rect: Box2, choices: &[(&str, Action, bool)]) {
        let t = self.theme;
        self.canvas
            .rounded(rect, 8, t.subdued, t.high_contrast.then_some(t.line));
        let w = (rect.w - 6) / choices.len() as i32;
        for (index, (label, action, selected)) in choices.iter().enumerate() {
            let r = Box2::new(rect.x + 3 + index as i32 * w, rect.y + 3, w, rect.h - 6);
            let hovered = self.hover == Some(action);
            if *selected || hovered {
                let fill = if *selected { t.surface } else { t.selection };
                self.canvas
                    .rounded(r, 6, fill, t.high_contrast.then_some(t.accent));
            }
            let color = if *selected { t.accent_dark } else { t.muted };
            self.canvas.center(r.inset(2), label, 13, *selected, color);
            self.hits.push(Hit {
                rect: r,
                action: action.clone(),
                tab: true,
            });
        }
    }

    fn brand(&self, x: i32, y: i32) {
        self.canvas
            .icon(Box2::new(x, y, BRAND_SIZE, BRAND_SIZE), self.brand);
    }

    fn empty(&mut self, rect: Box2, loading: bool, text: &str, ink: Color) {
        let label = if loading {
            "正在读取用量…"
        } else {
            text
        };
        self.canvas.center(rect, label, 14, false, ink);
    }

    pub fn main(
        mut self,
        main: &Main,
        width: i32,
        status: &str,
        busy: bool,
        error: bool,
    ) -> Vec<Hit> {
        let t = self.theme;
        let w = width - 48;
        let layout = MainLayout::new(width);
        self.canvas.fill_view(t.bg);
        self.brand(24, 20);
        self.canvas
            .left(Box2::new(64, 19, 145, 34), "LiteToken", 21, true, t.text);
        self.button(
            Box2::new(width - 201, 19, 75, 34),
            "设置",
            Action::Settings,
            false,
            false,
        );
        let sync = if busy { "同步中…" } else { "立即同步" };
        self.button(
            Box2::new(width - 117, 19, 93, 34),
            sync,
            Action::Sync,
            false,
            true,
        );
        self.canvas
            .left(Box2::new(24, 73, 275, 44), "Token 用量", 30, true, t.text);
        let report = main.displayed_report();
        let update_note = match (
            main.surface.pending,
            main.report_error.is_some(),
            report.is_some(),
        ) {
            (true, _, true) => Some("正在更新 · 显示上次结果"),
            (true, _, false) => Some("正在读取用量"),
            (false, true, true) => Some("更新失败 · 显示上次结果"),
            (false, true, false) => Some("更新失败"),
            _ => None,
        };
        self.canvas.right(
            Box2::new(width - 284, 77, 260, 27),
            &date_text(main.displayed_dates()),
            13,
            false,
            t.muted,
        );
        if let Some(note) = update_note {
            self.canvas.right(
                Box2::new(width - 284, 104, 260, 16),
                note,
                12,
                false,
                if main.report_error.is_some() {
                    t.danger
                } else {
                    t.muted
                },
            );
        }

        self.segment(Box2::new(24, 132, 258, 34), &range_choices(main.range));
        let custom = matches!(main.range, Range::Dates(..));
        self.button(
            Box2::new(292, 132, 118, 34),
            "自选日期 ▾",
            Action::CustomRange,
            custom,
            false,
        );
        let source = main.source.as_deref().map_or("全部工具", app_label);
        let model = main.model.as_deref().map(model_name).unwrap_or("全部模型");
        let (filter_x, filter_y) = if layout.stacked {
            (24, 174)
        } else {
            (426, 132)
        };
        self.button(
            Box2::new(filter_x, filter_y, 128, 34),
            &format!("{source} ▾"),
            Action::SourceMenu,
            main.source.is_some(),
            false,
        );
        self.button(
            Box2::new(
                filter_x + 138,
                filter_y,
                (width - filter_x - 162).min(305),
                34,
            ),
            &format!("{model} ▾"),
            Action::ModelMenu,
            main.model.is_some(),
            false,
        );

        let totals = report.map(|report| &report.totals);
        self.metrics(
            Box2::new(24, layout.metrics_top, w, METRIC_HEIGHT),
            totals,
            main.surface.pending,
        );
        let chart = layout.chart;
        self.chart_opacity = main.chart_opacity();
        self.chart(chart, main);
        let rank_rect = if layout.stacked {
            Box2::new(24, chart.y + chart.h + PANEL_GAP, w, STACKED_RANK_HEIGHT)
        } else {
            Box2::new(
                chart.x + chart.w + PANEL_GAP,
                chart.y,
                w - chart.w - PANEL_GAP,
                chart.h,
            )
        };
        self.ranking(rank_rect, main);

        let sync_top = layout.footer_top;
        self.canvas.fill(Box2::new(24, sync_top, w, 1), t.line);
        let incomplete = totals.is_some_and(|totals| totals.incomplete);
        let error = main.report_error.is_some() || error;
        let status = main.report_error.as_deref().unwrap_or(status);
        let indicator = if error { t.danger } else { t.accent };
        self.canvas
            .rounded(Box2::new(26, sync_top + 15, 6, 6), 3, indicator, None);
        self.canvas.text(
            Box2::new(38, sync_top + 10, w - 14, 39),
            status,
            12,
            false,
            if error { t.danger } else { t.muted },
            DT_LEFT | DT_WORDBREAK,
        );
        if let Some(report) = report {
            let coverage = match (report.daily.first(), report.daily.last()) {
                (Some(first), Some(last)) => format!("覆盖 {} 至 {}", first.date, last.date),
                _ => "所选范围暂无记录".into(),
            };
            let totals = &report.totals;
            let mut parts = vec![coverage];
            if totals.historical_records > 0 {
                parts.push(format!(
                    "含 {} 条已保存的历史记录",
                    format_count(Some(totals.historical_records))
                ));
            }
            if totals.recorded_cost_records != 0 {
                parts.push(format!(
                    "{} 条采用日志费用",
                    format_count(Some(totals.recorded_cost_records))
                ));
            }
            if incomplete {
                parts.push("部分计数缺失".into());
            }
            for (reason, count) in [
                ("模型无价", totals.unpriced.unknown_model),
                ("缺少计数", totals.unpriced.missing_counts),
                ("计数冲突", totals.unpriced.invalid_counts),
                ("缺少费率", totals.unpriced.missing_rate),
            ] {
                if count != 0 {
                    parts.push(format!("{reason} {}", format_count(Some(count))));
                }
            }
            self.canvas.left(
                Box2::new(38, sync_top + 45, w - 14, 22),
                &parts.join(" · "),
                12,
                false,
                t.muted,
            );
        }
        self.finish(main.surface.keyboard_focus, Action::Sync)
    }

    fn metrics(&mut self, rect: Box2, totals: Option<&Totals>, pending: bool) {
        let left = (rect.w - METRIC_GAP) / 2;
        let token = Box2::new(rect.x, rect.y, left, rect.h);
        let cost = Box2::new(
            rect.x + left + METRIC_GAP,
            rect.y,
            rect.w - left - METRIC_GAP,
            rect.h,
        );
        self.token_card(token, totals, pending, 34);
        self.cost_card(cost, totals, 30);

        let details = Box2::new(rect.x, rect.y + rect.h + DETAIL_GAP, rect.w, DETAIL_HEIGHT);
        self.panel(details);
        let column_width = details.w / 4;
        for (index, (label, value)) in [
            ("新增输入", totals.and_then(|t| t.fresh_input)),
            ("输出", totals.and_then(|t| t.output)),
            ("缓存读取", totals.and_then(|t| t.cache_read)),
            ("缓存写入", totals.and_then(|t| t.cache_write)),
        ]
        .into_iter()
        .enumerate()
        {
            let x = details.x + index as i32 * column_width + 14;
            let width = column_width - 28;
            self.canvas.left(
                Box2::new(x, details.y + 5, width, 17),
                label,
                12,
                false,
                self.theme.muted,
            );
            let (number, size) = fitting_count(value, width, 16);
            self.canvas.left(
                Box2::new(x, details.y + 22, width, 22),
                &number,
                size,
                true,
                self.theme.text,
            );
        }
    }

    fn summary_card(&mut self, rect: Box2, label: &str, value: (&str, i32, Color), note: &str) {
        let t = self.theme;
        self.panel(rect);
        let (number, size, ink) = value;
        let x = rect.x + 14;
        let width = rect.w - 28;
        self.canvas.left(
            Box2::new(x, rect.y + 10, width, 21),
            label,
            13,
            true,
            t.muted,
        );
        self.canvas.left(
            Box2::new(x, rect.y + 30, width, rect.h - 55),
            number,
            size,
            true,
            ink,
        );
        self.canvas.left(
            Box2::new(x, rect.y + rect.h - 23, width, 17),
            note,
            11,
            false,
            t.muted,
        );
    }

    fn token_card(&mut self, rect: Box2, totals: Option<&Totals>, pending: bool, max_size: i32) {
        let (number, size) =
            fitting_count(totals.and_then(|total| total.total), rect.w - 28, max_size);
        let note = if let Some(total) = totals {
            format!("{} 条记录", format_count(Some(total.records)))
        } else if pending {
            "正在读取…".to_owned()
        } else {
            "等待同步".to_owned()
        };
        self.summary_card(
            rect,
            "总 Token",
            (&number, size, self.theme.accent_dark),
            &note,
        );
    }

    fn cost_card(&mut self, rect: Box2, totals: Option<&Totals>, max_size: i32) {
        let width = rect.w - 28;
        let amount = totals.and_then(|t| t.estimated_usd);
        let mut display = usd(amount);
        if fitting_size(&display, width) < 15 {
            display = compact_usd(amount);
        }
        let size = fitting_size(&display, width).clamp(13, max_size);
        self.summary_card(
            rect,
            "预估费用 · USD",
            (&display, size, self.theme.text),
            &price_note(totals),
        );
    }

    fn chart(&mut self, rect: Box2, main: &Main) {
        let t = self.theme;
        let x = rect.x + 17;
        let y = rect.y;
        let inner = rect.w - 34;
        self.panel(rect);
        self.canvas
            .left(Box2::new(x, y + 15, 140, 30), "用量分布", 18, true, t.text);
        self.segment(
            Box2::new(x + inner - 269, y + 16, 113, 31),
            &metric_choices(main.metric),
        );
        self.segment(
            Box2::new(x + inner - 146, y + 16, 146, 31),
            &[
                (
                    "趋势",
                    Action::Chart(Chart::Trend),
                    main.chart == Chart::Trend,
                ),
                (
                    "日历",
                    Action::Chart(Chart::Calendar),
                    main.chart == Chart::Calendar,
                ),
            ],
        );
        self.canvas.right(
            Box2::new(x + inner - CHART_UNIT_WIDTH, y + 57, CHART_UNIT_WIDTH, 29),
            main.metric.unit(),
            12,
            false,
            self.plot_color(t.muted),
        );
        match main.chart {
            Chart::Trend => {
                self.segment(
                    Box2::new(x, y + 58, 124, 29),
                    &[
                        (
                            "日",
                            Action::Group(GroupBy::Day),
                            main.group == GroupBy::Day,
                        ),
                        (
                            "周",
                            Action::Group(GroupBy::Week),
                            main.group == GroupBy::Week,
                        ),
                        (
                            "月",
                            Action::Group(GroupBy::Month),
                            main.group == GroupBy::Month,
                        ),
                    ],
                );
                let selected = match self.hover.or(self.focus) {
                    Some(Action::Period(date)) => Some(*date),
                    _ => main.selected_period,
                };
                let group = main.displayed_group();
                let point = selected.and_then(|date| {
                    let points = &main.displayed_report()?.series;
                    points
                        .binary_search_by_key(&date, |p| p.date)
                        .ok()
                        .map(|index| &points[index])
                });
                if let Some(point) = point {
                    let caption = format!(
                        "{} · {}",
                        period_label(point.date, group),
                        main.metric.detail(&point.totals)
                    );
                    self.canvas.right(
                        Box2::new(x + 131, y + 59, inner - 139 - CHART_UNIT_WIDTH, 27),
                        &caption,
                        12,
                        false,
                        self.plot_color(t.muted),
                    );
                }
                let chart = Box2::new(x, y + 101, inner, 183);
                let series = main
                    .displayed_report()
                    .map(|r| r.series.as_slice())
                    .unwrap_or_default();
                if let Some(message) = empty_trend(series, main.metric) {
                    self.empty(
                        chart,
                        main.surface.pending && main.displayed_report().is_none(),
                        message,
                        self.plot_color(t.muted),
                    );
                } else {
                    self.series(
                        chart,
                        series,
                        (group, main.displayed_dates()),
                        main.metric,
                        selected,
                        false,
                    );
                }
            }
            Chart::Calendar => self.calendar(Box2::new(x, y + 55, inner, 232), main),
        }
    }

    fn series(
        &mut self,
        rect: Box2,
        series: &[Period],
        grouping: (GroupBy, DateBounds),
        metric: Metric,
        selected: Option<NaiveDate>,
        small: bool,
    ) {
        let t = self.theme;
        let (group, (first, last)) = grouping;
        let left = if small {
            0
        } else if metric == Metric::Cost {
            60
        } else {
            49
        };
        let body = Box2::new(rect.x + left, rect.y + 7, rect.w - left, rect.h - 27);
        if body.w <= 0 || body.h <= 0 {
            return;
        }
        let sum_intervals = small && first.is_none() && last.is_none();
        let first = period_start(first.unwrap_or(series[0].date), group);
        let last = period_start(last.unwrap_or(series[series.len() - 1].date), group);
        let from = period_index(first, group);
        let span = (period_index(last, group) - from + 1).max(1);
        let slots = i64::from((body.w / 5).max(1)).min(span) as usize;
        let bars: Vec<Option<TrendBar>> = if sum_intervals {
            daily_buckets(series, slots)
                .into_iter()
                .map(|bucket| {
                    bucket.map(|bucket| TrendBar {
                        start: bucket.start,
                        end: bucket.end,
                        value: metric.value(&bucket.totals),
                    })
                })
                .collect()
        } else {
            let mut bars = vec![None::<TrendBar>; slots];
            for point in series {
                let index = ((period_index(point.date, group) - from) * slots as i64 / span)
                    .clamp(0, slots as i64 - 1) as usize;
                let value = metric.value(&point.totals);
                if bars[index].is_none_or(|bar| value >= bar.value) {
                    bars[index] = Some(TrendBar {
                        start: point.date,
                        end: point.date,
                        value,
                    });
                }
            }
            bars
        };
        let peak = bars
            .iter()
            .flatten()
            .filter_map(|bar| bar.value)
            .max()
            .unwrap_or(0);
        for division in [0, 1, 2] {
            let line_y = body.y + division * body.h / 2;
            self.canvas.fill(
                Box2::new(body.x, line_y, body.w, 1),
                self.plot_color(t.grid),
            );
            if !small {
                let tick = [peak, peak / 2, 0][division as usize];
                self.canvas.left(
                    Box2::new(rect.x, line_y - 9, left - 3, 18),
                    &metric.tick(tick),
                    11,
                    false,
                    self.plot_color(t.muted),
                );
            }
        }

        let slots = bars.len();
        let slot_width = (body.w / slots as i32).min(if small { 58 } else { 68 });
        let start_x = body.x + (body.w - slot_width * slots as i32) / 2;
        let columns = Box2::new(start_x, body.y, slot_width * slots as i32, body.h);
        let hovered = self
            .pointer
            .filter(|&(x, y)| small && columns.contains(x, y))
            .and_then(|(x, _)| {
                let index = ((x - start_x) / slot_width) as usize;
                bars[index].map(|bar| (index as i32, bar))
            });
        let selected_date = selected.or(hovered.map(|(_, bar)| bar.start)).or_else(|| {
            if sum_intervals {
                bars.iter()
                    .rev()
                    .flatten()
                    .find(|bar| bar.value.is_some_and(|value| value > 0))
                    .map(|bar| bar.start)
            } else {
                series
                    .iter()
                    .rfind(|point| metric.value(&point.totals).is_some_and(|v| v > 0))
                    .map(|p| p.date)
            }
        });
        let mut first_focus = true;
        for (i, point) in bars.into_iter().enumerate() {
            let v = point.and_then(|bar| bar.value).unwrap_or(0);
            let height = if v == 0 || peak == 0 {
                2
            } else {
                ((v as f64 / peak as f64 * body.h as f64).round() as i32).max(3)
            };
            let action = point.map(|bar| Action::Period(bar.start));
            let active = point.is_some_and(|bar| Some(bar.start) == selected_date);
            let color = if active {
                t.accent
            } else if v == 0 {
                t.line
            } else {
                t.bar
            };
            let x = start_x + i as i32 * slot_width;
            let gap = if slot_width > 30 {
                8
            } else if slot_width > 8 {
                3
            } else {
                1
            };
            let bar = Box2::new(
                x + gap,
                body.y + body.h - height,
                slot_width - gap * 2,
                height,
            );
            self.canvas.rounded(
                bar,
                if slot_width > 8 { 3 } else { 1 },
                self.plot_color(color),
                None,
            );
            if let Some(action) = action {
                self.hits.push(Hit {
                    rect: Box2::new(x, body.y, slot_width, body.h),
                    action,
                    tab: !small && first_focus,
                });
                first_focus = false;
            }
        }
        let label_y = body.y + body.h + 5;
        self.canvas.left(
            Box2::new(body.x, label_y, body.w / 2, 17),
            &period_label(first, group),
            11,
            false,
            self.plot_color(t.muted),
        );
        if first != last {
            self.canvas.right(
                Box2::new(body.x + body.w / 2, label_y, body.w - body.w / 2, 17),
                &period_label(last, group),
                11,
                false,
                self.plot_color(t.muted),
            );
        }
        if span > slots as i64 {
            self.canvas.center(
                Box2::new(body.x + body.w / 4, label_y, body.w / 2, 17),
                if sum_intervals {
                    "每列显示区间合计"
                } else {
                    "每列显示区间峰值"
                },
                11,
                false,
                self.plot_color(t.muted),
            );
        }
        if let Some((index, point)) = hovered {
            let slot = Box2::new(start_x + index * slot_width, body.y, slot_width, body.h);
            self.trend_tooltip(rect, slot, point, metric);
        }
    }

    fn trend_tooltip(&mut self, chart: Box2, slot: Box2, point: TrendBar, metric: Metric) {
        let (date, value) = point.tooltip(metric);
        let date_width = self.canvas.text_width(&date, 12, false);
        let value_width = self.canvas.text_width(&value, 14, true);
        let width = (date_width.max(value_width) + 20).min(chart.w);
        let height = chart.h.min(46);
        let chart_right = chart.x + chart.w;
        let after_bar = slot.x + slot.w + 6;
        let before_bar = slot.x - width - 6;
        let x = if after_bar + width <= chart_right {
            after_bar
        } else if before_bar >= chart.x {
            before_bar
        } else if slot.x - chart.x > chart_right - slot.x - slot.w {
            chart.x
        } else {
            chart_right - width
        };
        let y = (slot.y + slot.h - height).clamp(chart.y, chart.y + chart.h - height);
        let text_width = width - 20;
        let date_size = (12 * text_width / date_width).clamp(9, 12);
        let value_size = (14 * text_width / value_width).clamp(10, 14);
        let t = self.theme;
        self.canvas
            .rounded(Box2::new(x, y, width, height), 8, t.surface, Some(t.line));
        self.canvas.left(
            Box2::new(x + 10, y + 3, text_width, 17),
            &date,
            date_size,
            false,
            t.muted,
        );
        self.canvas.left(
            Box2::new(x + 10, y + 20, text_width, height - 24),
            &value,
            value_size,
            true,
            t.text,
        );
    }

    fn calendar(&mut self, rect: Box2, main: &Main) {
        let t = self.theme;
        let (start, end) = main.displayed_dates();
        let report = main.displayed_report();
        let recent = report.and_then(|report| report.daily.last().map(|p| p.date));
        let first = report.and_then(|report| report.daily.first().map(|p| p.date));
        let date = main.calendar_month.or(end).or(recent).unwrap_or_else(today);
        let month = date.with_day(1).unwrap_or(date);
        if let Some(prev) = month.pred_opt().and_then(|p| p.with_day(1))
            && month > start.or(first).unwrap_or_else(today)
        {
            self.button(
                Box2::new(rect.x, rect.y, 29, 27),
                "‹",
                Action::CalendarMonth(prev),
                false,
                false,
            );
        }
        let next = month.checked_add_months(chrono::Months::new(1));
        if let Some(next) = next
            && next <= end.or(recent).unwrap_or_else(today)
        {
            self.button(
                Box2::new(rect.x + 35, rect.y, 29, 27),
                "›",
                Action::CalendarMonth(next),
                false,
                false,
            );
        }
        let label = format!("{} 年 {} 月", month.year(), month.month());
        self.canvas.left(
            Box2::new(rect.x + 77, rect.y, rect.w - 85 - CHART_UNIT_WIDTH, 27),
            &label,
            15,
            true,
            self.plot_color(t.text),
        );

        let column_w = rect.w / 7;
        let cell_w = column_w - 4;
        let top = rect.y + 55;
        for (idx, label) in ["一", "二", "三", "四", "五", "六", "日"]
            .into_iter()
            .enumerate()
        {
            self.canvas.center(
                Box2::new(rect.x + idx as i32 * column_w, rect.y + 30, cell_w, 23),
                label,
                12,
                false,
                self.plot_color(t.muted),
            );
        }

        let points = report.map(|r| r.daily.as_slice()).unwrap_or_default();
        let peak = points
            .iter()
            .filter(|p| p.date >= month && next.is_none_or(|n| p.date < n))
            .filter_map(|p| main.metric.value(&p.totals))
            .max()
            .unwrap_or(0);
        let weekday = month.weekday().num_days_from_monday();
        let mut day = month;
        let mut first_focus = true;
        while day.month() == month.month() {
            let index = (weekday + day.day() - 1) as i32;
            let cell = Box2::new(
                rect.x + index % 7 * column_w,
                top + index / 7 * 24,
                cell_w,
                21,
            );
            let count = points
                .binary_search_by_key(&day, |point| point.date)
                .ok()
                .and_then(|i| main.metric.value(&points[i].totals))
                .unwrap_or(0);
            let strength = if peak == 0 || count == 0 {
                0
            } else {
                (count as f64 / peak as f64 * 4.0).ceil() as usize
            };
            let in_range = start.is_none_or(|s| day >= s) && end.is_none_or(|e| day <= e);
            let action = Action::Day(day);
            if in_range {
                let hovered = self.hover == Some(&action);
                let color = if hovered {
                    t.selection
                } else {
                    t.heat[strength]
                };
                self.canvas
                    .rounded(cell, 4, self.plot_color(color), hovered.then_some(t.accent));
                let foreground = if hovered {
                    t.accent_dark
                } else {
                    t.heat_text[strength]
                };
                self.canvas.center(
                    cell,
                    &day.day().to_string(),
                    12,
                    count > 0,
                    self.plot_color(foreground),
                );
                self.hits.push(Hit {
                    rect: cell,
                    action,
                    tab: first_focus,
                });
                first_focus = false;
            } else {
                self.canvas.center(
                    cell,
                    &day.day().to_string(),
                    12,
                    false,
                    self.plot_color(t.muted),
                );
            }
            let Some(next_day) = day.succ_opt() else {
                break;
            };
            day = next_day;
        }
        let hint = self
            .hover
            .or(self.focus)
            .and_then(|action| {
                let Action::Day(day) = action else {
                    return None;
                };
                report?;
                let totals = points
                    .binary_search_by_key(day, |p| p.date)
                    .ok()
                    .map(|i| &points[i].totals);
                Some(format!(
                    "{} · {}",
                    short_date(*day),
                    totals.map_or_else(
                        || main.metric.detail_value(Some(0)),
                        |total| main.metric.detail(total),
                    ),
                ))
            })
            .unwrap_or_else(|| "选择日期查看当天用量".to_owned());
        self.canvas.left(
            Box2::new(rect.x, rect.y + 205, rect.w - 111, 20),
            &hint,
            12,
            false,
            self.plot_color(t.muted),
        );
        self.canvas.right(
            Box2::new(rect.x + rect.w - 114, rect.y + 205, 22, 20),
            "少",
            11,
            false,
            self.plot_color(t.muted),
        );
        for (idx, color) in t.heat.into_iter().enumerate() {
            self.canvas.rounded(
                Box2::new(rect.x + rect.w - 86 + idx as i32 * 13, rect.y + 210, 10, 10),
                2,
                self.plot_color(color),
                None,
            );
        }
        self.canvas.right(
            Box2::new(rect.x + rect.w - 21, rect.y + 205, 21, 20),
            "多",
            11,
            false,
            self.plot_color(t.muted),
        );
    }

    fn ranking(&mut self, rect: Box2, main: &Main) {
        let t = self.theme;
        let x = rect.x + 16;
        let w = rect.w - 32;
        self.panel(rect);
        self.canvas.left(
            Box2::new(x, rect.y + 15, 85, 30),
            "用量排行",
            18,
            true,
            t.text,
        );
        self.segment(
            Box2::new(x + w - 113, rect.y + 16, 113, 31),
            &[
                (
                    "模型",
                    Action::Rank(Rank::Models),
                    main.rank == Rank::Models,
                ),
                (
                    "工具",
                    Action::Rank(Rank::Sources),
                    main.rank == Rank::Sources,
                ),
            ],
        );
        let items = main.displayed_report().map(|report| match main.rank {
            Rank::Models => &report.models,
            Rank::Sources => &report.sources,
        });
        let top = if main.rank == Rank::Models {
            self.canvas.left(
                Box2::new(x + 4, rect.y + 48, w - 8, 22),
                "模型单价 · USD / 百万 Token",
                11,
                false,
                t.muted,
            );
            rect.y + 72
        } else {
            rect.y + 59
        };
        let Some(items) = items.filter(|list| !list.is_empty()) else {
            self.empty(
                Box2::new(x, top, w, rect.h - 75),
                main.surface.pending && items.is_none(),
                "暂无排行数据",
                t.muted,
            );
            return;
        };
        const PAGE_SIZE: usize = 4;
        let pages = items.len().div_ceil(PAGE_SIZE);
        let page = main.rank_page.min(pages - 1);
        let footer = if pages > 1 { 33 } else { 0 };
        let row_h = (rect.y + rect.h - 6 - top - footer) / PAGE_SIZE as i32;
        let peak = items
            .iter()
            .filter_map(|row| row.totals.total)
            .max()
            .unwrap_or(0);
        let rows = &items[page * PAGE_SIZE..];
        let review_luna = main
            .displayed_report()
            .is_some_and(|report| report.fees.review_luna);
        for (idx, row) in rows.iter().take(PAGE_SIZE).enumerate() {
            self.rank_row(
                Box2::new(x, top + idx as i32 * row_h, w, row_h),
                row,
                peak,
                main.rank,
                review_luna,
            );
        }
        if pages > 1 {
            let y = rect.y + rect.h - 33;
            self.canvas.left(
                Box2::new(x + 4, y, w - 70, 24),
                &format!("{} / {} 页", page + 1, pages),
                12,
                false,
                t.muted,
            );
            if page > 0 {
                self.button(
                    Box2::new(x + w - 62, y, 28, 24),
                    "‹",
                    Action::RankPage(page - 1),
                    false,
                    false,
                );
            }
            if page + 1 < pages {
                self.button(
                    Box2::new(x + w - 28, y, 28, 24),
                    "›",
                    Action::RankPage(page + 1),
                    false,
                    false,
                );
            }
        }
    }

    fn rank_row(&mut self, rect: Box2, row: &Breakdown, peak: u64, rank: Rank, review_luna: bool) {
        let t = self.theme;
        let (label, action) = match rank {
            Rank::Models => (
                model_name(&row.name),
                Some(Action::Model(Some(row.name.clone()))),
            ),
            Rank::Sources => (
                app_label(&row.name),
                Some(Action::Source(Some(row.name.clone()))),
            ),
        };
        if action.is_some() && self.hover == action.as_ref() {
            self.canvas.rounded(rect, 7, t.selection, None);
        }
        self.canvas.left(
            Box2::new(rect.x + 4, rect.y, rect.w - 91, 21),
            label,
            13,
            true,
            t.text,
        );
        self.canvas.right(
            Box2::new(rect.x + rect.w - 88, rect.y, 84, 21),
            &compact_usd(row.totals.estimated_usd),
            13,
            true,
            t.accent_dark,
        );
        if rank == Rank::Models {
            let rates = if row.totals.historical_records != 0 {
                "含已保存的历史估算".to_owned()
            } else if row.totals.recorded_cost_records != 0 {
                "含日志记录费用".to_owned()
            } else if let Some(note) = review_price_note(row, review_luna) {
                note.to_owned()
            } else {
                model_rates(&row.name).map_or_else(
                    || "未定价".to_owned(),
                    |rate| {
                        format!(
                            "输入 {} · 输出 {}",
                            rate_label(rate.input),
                            rate_label(rate.output)
                        )
                    },
                )
            };
            self.canvas.left(
                Box2::new(rect.x + 4, rect.y + 18, rect.w - 78, 16),
                &rates,
                11,
                false,
                t.muted,
            );
        }
        self.canvas.right(
            Box2::new(rect.x + rect.w - 74, rect.y + 18, 70, 16),
            &token_count(row.totals.total),
            11,
            false,
            t.muted,
        );
        let rail = Box2::new(rect.x + 4, rect.y + 35, rect.w - 8, 3);
        self.canvas.rounded(rail, 2, t.subdued, None);
        if let Some(value) = row.totals.total.filter(|value| *value > 0 && peak > 0) {
            let fill = (value as f64 / peak as f64 * rail.w as f64).round() as i32;
            self.canvas.rounded(
                Box2::new(rail.x, rail.y, fill.max(2), rail.h),
                2,
                t.bar,
                None,
            );
        }
        if let Some(action) = action {
            self.hits.push(Hit {
                rect,
                action,
                tab: true,
            });
        }
    }

    pub fn quick(mut self, width: i32, height: i32, quick: &Quick, busy: bool) -> Vec<Hit> {
        let t = self.theme;
        let inset = 16;
        let w = width - 2 * inset;
        let footer = height - 49;
        let totals = quick.displayed_report().map(|report| &report.totals);
        self.canvas.fill_view(t.bg);
        if t.high_contrast {
            self.canvas.focus(Box2::new(0, 0, width, height), t.line);
        }
        self.brand(inset, 16);
        self.canvas
            .left(Box2::new(56, 16, 130, 31), "LiteToken", 19, true, t.text);
        self.segment(Box2::new(inset, 60, w, 32), &range_choices(quick.range));
        if footer >= 196 {
            let gap = 10;
            let amount_w = (w - gap) / 2;
            self.cost_card(Box2::new(inset, 104, amount_w, 88), totals, 25);
            self.token_card(
                Box2::new(inset + amount_w + gap, 104, w - amount_w - gap, 88),
                totals,
                quick.surface.pending,
                26,
            );
        }
        if footer >= 244 {
            let group_width = w / 4;
            for (index, (label, count)) in [
                ("新增输入", totals.and_then(|t| t.fresh_input)),
                ("输出", totals.and_then(|t| t.output)),
                ("缓存读取", totals.and_then(|t| t.cache_read)),
                ("缓存写入", totals.and_then(|t| t.cache_write)),
            ]
            .into_iter()
            .enumerate()
            {
                let x = inset + index as i32 * group_width;
                self.canvas.center(
                    Box2::new(x, 201, group_width, 18),
                    label,
                    11,
                    false,
                    t.muted,
                );
                self.canvas.center(
                    Box2::new(x, 218, group_width, 22),
                    &token_count(count),
                    14,
                    true,
                    t.text,
                );
            }
        }
        if footer >= 345 {
            self.panel(Box2::new(inset, 253, w, footer - 263));
            self.canvas.left(
                Box2::new(30, 262, w - 150, 24),
                "用量趋势",
                15,
                true,
                t.text,
            );
            self.segment(
                Box2::new(inset + w - 124, 262, 110, 25),
                &metric_choices(quick.metric),
            );
            let chart = Box2::new(30, 292, w - 28, footer - 306);
            let data = quick
                .displayed_report()
                .map(|report| report.series.as_slice())
                .unwrap_or_default();
            if let Some(message) = empty_trend(data, quick.metric) {
                self.empty(chart, quick.surface.pending || busy, message, t.muted);
            } else {
                self.series(
                    chart,
                    data,
                    (GroupBy::Day, quick.displayed_dates()),
                    quick.metric,
                    None,
                    true,
                );
            }
        }
        self.canvas.fill(Box2::new(inset, footer, w, 1), t.line);
        let buttons = w - 16;
        let exit_w = buttons * 23 / 100;
        let sync_w = buttons * 31 / 100;
        let open_w = buttons - exit_w - sync_w;
        self.button(
            Box2::new(inset, footer + 9, open_w, 30),
            "打开主界面",
            Action::MainFromQuick,
            false,
            true,
        );
        self.button(
            Box2::new(inset + 8 + open_w, footer + 9, sync_w, 30),
            if busy { "同步中…" } else { "立即同步" },
            Action::Sync,
            false,
            false,
        );
        self.button(
            Box2::new(inset + 16 + open_w + sync_w, footer + 9, exit_w, 30),
            "退出",
            Action::Exit,
            false,
            false,
        );
        self.finish(quick.surface.keyboard_focus, Action::MainFromQuick)
    }
}

pub(super) fn empty_trend(series: &[Period], metric: Metric) -> Option<&'static str> {
    if series.is_empty() {
        Some("这个范围内暂无用量")
    } else if metric == Metric::Cost
        && !series
            .iter()
            .any(|point| point.totals.estimated_usd.is_some())
    {
        Some("这个范围内暂无可计价记录")
    } else {
        None
    }
}

fn metric_choices(metric: Metric) -> [(&'static str, Action, bool); 2] {
    [
        (
            "Token",
            Action::Metric(Metric::Tokens),
            metric == Metric::Tokens,
        ),
        ("费用", Action::Metric(Metric::Cost), metric == Metric::Cost),
    ]
}

fn range_choices(current: Range) -> [(&'static str, Action, bool); 4] {
    [
        ("今天", Range::Today),
        ("近7天", Range::Week),
        ("近30天", Range::Month),
        ("全部", Range::All),
    ]
    .map(|(label, range)| (label, Action::Range(range), range == current))
}

pub(super) fn period_label(date: NaiveDate, group: GroupBy) -> String {
    if group == GroupBy::Month {
        date.format("%Y/%m").to_string()
    } else {
        short_date(date)
    }
}

pub(super) fn period_start(date: NaiveDate, group: GroupBy) -> NaiveDate {
    match group {
        GroupBy::Day => date,
        GroupBy::Week => date
            .checked_sub_days(chrono::Days::new(
                date.weekday().num_days_from_monday().into(),
            ))
            .unwrap_or(date),
        GroupBy::Month => date.with_day(1).unwrap_or(date),
    }
}

pub(super) fn period_index(date: NaiveDate, group: GroupBy) -> i64 {
    let days = i64::from(date.num_days_from_ce());
    match group {
        GroupBy::Day => days,
        GroupBy::Week => (days - 1).div_euclid(7),
        GroupBy::Month => i64::from(date.year()) * 12 + i64::from(date.month0()),
    }
}

pub(super) fn model_name(name: &str) -> &str {
    if name.is_empty() {
        "未知模型"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::token_count;

    #[test]
    fn token_counts_use_one_decimal_when_scaled() {
        for (count, label) in [
            (None, "—"),
            (Some(0), "0"),
            (Some(9_999), "9,999"),
            (Some(10_000), "1.0万"),
            (Some(14_500), "1.5万"),
            (Some(99_999_499), "9999.9万"),
            (Some(99_999_500), "1.0亿"),
            (Some(1_120_156_766), "11.2亿"),
            (Some(999_995_000_000), "1.0万亿"),
            (Some(u64::MAX), "18446744.1万亿"),
        ] {
            assert_eq!(token_count(count), label);
        }
    }
}
