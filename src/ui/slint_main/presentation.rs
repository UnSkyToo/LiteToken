use super::{
    CalendarCell, Chart, Days, FULL_RATE, FeeView, GroupBy, Main, Metric, ModelRc, Months,
    NaiveDate, OverviewData, PlotBar, Range, Rank, RankingCapacity, RankingRow, SharedString,
    SyncStatus, TokenPart, Totals, TrendAxis, Ui, app_label, cache_hit_rate, date_text,
    empty_trend, format_count, hour_label, join_parts, label_value, list, model_name, model_rates,
    period_label, rate_label, sample_count, sync_status, t, today, token_count, trend,
    usage_details, usage_summary, usd,
};
use chrono::{Datelike, Timelike};

fn filter_keys(names: &[String], selected: Option<&str>) -> (Vec<Option<String>>, i32) {
    let mut keys = vec![None];
    keys.extend(names.iter().cloned().map(Some));
    let mut index = keys.iter().position(|name| name.as_deref() == selected);
    if index.is_none()
        && let Some(name) = selected
    {
        index = Some(keys.len());
        keys.push(Some(name.to_owned()));
    }
    (keys, index.unwrap_or(0) as i32)
}

pub(super) fn snapshot(
    ui: &Ui,
    rank_capacity: RankingCapacity,
) -> (OverviewData, Vec<Option<String>>, Vec<Option<String>>) {
    let main = &ui.main;
    let report = main.displayed_report();
    let checks = crate::ui::sync_details::Snapshot::read(ui);
    let (sources, source_index) = filter_keys(
        report.map_or(&[], |report| report.source_names.as_slice()),
        main.source.as_deref(),
    );
    let (models, model_index) = filter_keys(
        report.map_or(&[], |report| report.model_names.as_slice()),
        main.model.as_deref(),
    );
    let mut state = OverviewData {
        config_error: matches!(ui.sync, SyncStatus::ConfigError),
        analysis: crate::ui::analysis::view(ui),
        comparison: crate::ui::comparison::view(ui, &checks),
        period: main.range.preset_index(),
        range_caption: date_text(main.picker_dates()).into(),
        source_index,
        model_index,
        sources: list(
            sources
                .iter()
                .map(|item| item.as_deref().map_or(t::all_tools(), app_label).into())
                .collect(),
        ),
        models: list(
            models
                .iter()
                .map(|item| item.as_deref().map_or(t::all_models(), model_name).into())
                .collect(),
        ),
        status: sync_status::footer(&ui.sync, &main.surface, report, checks.reused_in_summary)
            .into(),
        hint: sync_status::empty_report(
            &main.surface,
            report,
            &ui.sync,
            source_index != 0 || model_index != 0,
            main.range == Range::All,
            checks.reused_in_summary,
        ),
        activity: sync_status::check_caption(&ui.sync).into(),
        sync_warning: sync_status::warning(ui, report, &checks).into(),
        sync_failed: matches!(ui.sync, SyncStatus::Failed),
        busy: ui.sync.busy(),
        stale: main.surface.failed() && report.is_some_and(|r| r.totals.records > 0),
        pending: main.surface.pending(),
        summary: usage_summary(report.map(|report| &report.totals)),
        metric: main.metric,
        calendar: main.chart == Chart::Calendar,
        group: match main.group {
            GroupBy::Day => 0,
            GroupBy::Week => 1,
            GroupBy::Month => 2,
        },
        unit: main.metric.unit().into(),
        by_model: main.rank == Rank::Models,
        ..OverviewData::default()
    };
    if main.surface.pending() && report.is_some() {
        state.range_caption = join_parts(&state.range_caption, t::updating()).into();
    } else if main.surface.failed() && report.is_some() {
        state.range_caption = t::stale_suffix(state.range_caption).into();
    }
    let current_day = today();
    if report
        .and_then(|r| r.daily.last())
        .is_some_and(|p| p.date == current_day)
    {
        let last_check = match &ui.sync {
            SyncStatus::Finished(summary) => {
                chrono::DateTime::from_timestamp(summary.checked_at, 0)
                    .map(|utc| utc.with_timezone(&chrono::Local))
                    .filter(|t| t.date_naive() == current_day)
            }
            _ => None,
        };
        if let Some(t) = last_check {
            let time = t.format("%H:%M").to_string();
            state.today_note = t::as_of(&time).into();
            if !main.surface.failed()
                && !main.surface.pending()
                && main.displayed_dates() == (Some(current_day), Some(current_day))
            {
                state.check_label = time.into();
                state.check_minute = (t.hour() * 60 + t.minute()) as i32;
            }
        } else {
            state.today_note = t::today_partial().into();
        }
    }
    if state.calendar {
        fill_calendar(&mut state, main);
    } else {
        fill_plot(&mut state, main);
    }
    if let Some(pin) = &main.pinned {
        let p = pin.period;
        state.rank_scope = if let Some(hour) = p.hour {
            hour_label(hour)
        } else if p.start == p.end {
            p.start.format("%m/%d").to_string()
        } else {
            format!("{} – {}", p.start.format("%m/%d"), p.end.format("%m/%d"))
        }
        .into();
        state.rank_day = p.start.num_days_from_ce();
        state.rank_pending = pin.request.is_some();
        state.rank_failed = !state.rank_pending && pin.report.is_none();
    }
    fill_ranking(&mut state, main, rank_capacity);
    state.fees = fee_view(main, &ui.sync);
    (state, sources, models)
}

// Use the same raw counts as the overview. A partial or inconsistent
// breakdown must not be drawn as a complete 100% bar.
pub(super) fn token_parts_view(totals: &Totals) -> (ModelRc<TokenPart>, SharedString) {
    let counts = [
        (t::fresh_input(), totals.fresh_input),
        (t::cache_read(), totals.cache_read),
        (t::cache_write(), totals.cache_write),
        (t::output(), totals.output),
    ];
    let sum = counts
        .iter()
        .try_fold(0_u64, |acc, (_, count)| acc.checked_add((*count)?));
    let total = totals.total.unwrap_or_default();
    let note = if totals.records == 0 {
        t::empty_range()
    } else if totals.incomplete
        || counts.iter().any(|(_, n)| n.is_none())
        || totals.total.is_none()
        || totals.input.is_none()
    {
        t::incomplete_counts()
    } else if sum != Some(total)
        || totals.input.and_then(|n| n.checked_add(totals.output?)) != Some(total)
    {
        t::parts_mismatch()
    } else if total == 0 {
        t::total_zero()
    } else {
        ""
    };
    let mut prefix = 0u64;
    let parts = counts
        .into_iter()
        .map(|(label, value)| {
            let mut part = TokenPart {
                label: label.into(),
                value: format_count(value).into(),
                share: "—".into(),
                ..Default::default()
            };
            if note.is_empty()
                && let Some(n) = value
            {
                let tenths = (u128::from(n) * 1000 + u128::from(total) / 2) / u128::from(total);
                part.share = if n > 0 && tenths == 0 {
                    "<0.1%".into()
                } else {
                    format!("{}.{:01}%", tenths / 10, tenths % 10).into()
                };
                part.start = (prefix as f64 / total as f64) as f32;
                part.fraction = (n as f64 / total as f64) as f32;
                prefix += n;
            }
            part
        })
        .collect();
    (list(parts), note.into())
}

pub(super) fn fee_view(main: &Main, sync: &SyncStatus) -> FeeView {
    let Some(shown) = main.report.as_ref() else {
        return FeeView::default();
    };
    let report = &shown.data;
    let totals = &report.totals;
    let config_error = matches!(sync, SyncStatus::ConfigError);
    let stale = main.surface.failed();
    let error = if config_error {
        sync_status::settings_problem()
    } else if stale {
        t::read_stale().to_owned()
    } else {
        String::new()
    };
    let (parts, composition_note) = token_parts_view(totals);
    let covered = report
        .daily
        .first()
        .zip(report.daily.last())
        .map(|(first, last)| (first.date, last.date));
    let caption = |(start, end)| date_text((Some(start), Some(end)));
    FeeView {
        parts,
        composition_note,
        token_value: crate::ui::view::analysis_tokens(totals.total).into(),
        available: true,
        data_range: covered
            .filter(|&(start, end)| (Some(start), Some(end)) != main.picker_dates())
            .map_or_else(Default::default, |dates| {
                t::data_range(caption(dates)).into()
            }),
        recorded: report
            .fees
            .recorded_usd
            .map_or_else(Default::default, |v| usd(Some(v)).into()),
        reference: report
            .fees
            .reference_usd
            .map_or_else(Default::default, |v| usd(Some(v)).into()),
        review_amount: report
            .fees
            .review_usd
            .map_or_else(String::new, |amount| {
                format!(
                    "{} · {}",
                    usd(Some(amount)),
                    crate::ui::view::record_count(Some(report.fees.review_records))
                )
            })
            .into(),
        unestimated: usage_details::unestimated_note(totals).into(),
        review_enabled: !config_error && !stale,
        error: error.into(),
    }
}

pub(super) fn fill_plot(state: &mut OverviewData, main: &Main) {
    let report = main.displayed_report();
    let points = report.map_or(&[][..], |report| report.trend());
    let hours = report.map_or(&[][..], |report| &report.hourly[..]);
    state.has_hours = hours.len() == 24;
    state.hourly = state.has_hours && main.prefer_hours;
    if let Some(reason) = empty_trend(points, main.metric) {
        state.plot_empty = if main.surface.failed() {
            t::report_failure()
        } else if main.surface.pending() && main.displayed_report().is_none() {
            t::reading()
        } else {
            reason
        }
        .into();
        return;
    }
    let group = main.displayed_group();
    let bounds = main.displayed_dates();
    let (start, end) = bounds;
    let start = group.period_start(start.unwrap_or(points[0].date));
    let end = group.period_start(end.unwrap_or(points[points.len() - 1].date));
    let trend = trend(
        points,
        state.hourly.then_some(hours),
        bounds,
        group,
        58,
        main.metric,
    );
    let columns = trend.bars;
    let label_each = columns.len() <= 7;
    let peak = trend.peak;
    state.initial_index = trend.peak_index;
    let axis = TrendAxis::new(main.metric, peak);
    let scale = axis.ceiling;
    state.unit = axis.unit.into();
    state.peak_label = main.metric.tick(peak).into();
    state.axis_labels = list(axis.labels.into_iter().map(Into::into).collect());
    state.plot_start = period_label(start, group).into();
    state.plot_end = if start == end {
        SharedString::default()
    } else {
        period_label(end, group).into()
    };
    state.bars = list(
        columns
            .into_iter()
            .enumerate()
            .map(|(offset, slot)| {
                if let Some(bucket) = slot {
                    let value = bucket.value;
                    let (date, detail) = bucket.tooltip(main.metric);
                    let date = if state.hourly {
                        hour_label(offset as u32)
                    } else {
                        date
                    };
                    let amount = match main.metric {
                        Metric::Records | Metric::Tokens => format_count(value.map(|n| n as u64)),
                        Metric::Cost | Metric::Cache => detail.clone(),
                    };
                    let detail = if main.metric == Metric::Cache && value.is_some() {
                        t::detail_input(&detail, sample_count(bucket.sample_input))
                    } else {
                        detail
                    };
                    let pinned = main.pinned.as_ref().is_some_and(|p| {
                        if state.hourly {
                            p.period.hour == Some(offset as u32)
                        } else {
                            p.period.hour.is_none()
                                && p.period.start >= bucket.start
                                && p.period.end <= bucket.end
                        }
                    });
                    if pinned {
                        state.initial_index = offset as i32;
                    }
                    return PlotBar {
                        unavailable: value.is_none(),
                        ratio: (value.unwrap_or(0) as f64 / scale.max(1) as f64) as f32,
                        present: true,
                        label: period_label(bucket.start, group).into(),
                        detail: format!("{date} · {detail}").into(),
                        interval: date.into(),
                        amount: amount.into(),
                        selected: peak > 0
                            && main.pinned.is_none()
                            && state.initial_index == offset as i32,
                        start_day: bucket.start.num_days_from_ce(),
                        end_day: bucket.end.num_days_from_ce(),
                    };
                }
                if !label_each {
                    return PlotBar::default();
                }
                let date = match group {
                    GroupBy::Day => start.checked_add_days(Days::new(offset as u64)),
                    GroupBy::Week => start.checked_add_days(Days::new(offset as u64 * 7)),
                    GroupBy::Month => start.checked_add_months(Months::new(offset as u32)),
                };
                PlotBar {
                    label: date.map_or_else(SharedString::default, |date| {
                        period_label(date, group).into()
                    }),
                    ..PlotBar::default()
                }
            })
            .collect(),
    );
}

pub(super) fn calendar_month(main: &Main) -> NaiveDate {
    let (_, end) = main.displayed_dates();
    let recent = main
        .displayed_report()
        .and_then(|report| report.daily.last())
        .map(|point| point.date);
    let date = main.calendar_month.or(end).or(recent).unwrap_or_else(today);
    date.with_day(1).unwrap_or(date)
}

pub(super) fn fill_calendar(state: &mut OverviewData, main: &Main) {
    let month = calendar_month(main);
    let (start, end) = main.displayed_dates();
    let points = main
        .displayed_report()
        .map_or(&[][..], |report| &report.daily[..]);
    let next = month.checked_add_months(Months::new(1));
    state.calendar_title = t::year_month(month.year(), month.month()).into();
    state.can_prev = month
        > start
            .or_else(|| points.first().map(|point| point.date))
            .unwrap_or_else(today);
    state.can_next = next.is_some_and(|next| {
        next <= end
            .or_else(|| points.last().map(|point| point.date))
            .unwrap_or_else(today)
    });
    let peak = points
        .iter()
        .filter(|point| point.date >= month && next.is_none_or(|date| point.date < date))
        .filter_map(|point| main.metric.value(&point.totals))
        .max()
        .unwrap_or(0)
        .max(1);
    let peak = if main.metric == Metric::Cache {
        FULL_RATE
    } else {
        peak
    };
    let mut cells = Vec::with_capacity(31);
    for (day, row, column) in crate::ui::view::month_cells(month) {
        let totals = points
            .binary_search_by_key(&day, |point| point.date)
            .ok()
            .map(|index| &points[index].totals)
            .filter(|totals| totals.records != 0);
        let usage = totals
            .and_then(|totals| main.metric.value(totals))
            .unwrap_or(0);
        cells.push(CalendarCell {
            column,
            row,
            label: day.day().to_string().into(),
            detail: format!(
                "{} · {}",
                day,
                totals.map_or_else(
                    || t::no_records().to_owned(),
                    |totals| main.metric.detail(totals)
                )
            )
            .into(),
            intensity: (usage as f64 / peak as f64) as f32,
            inside: start.is_none_or(|start| day >= start) && end.is_none_or(|end| day <= end),
            has_records: totals.is_some(),
            day: day.num_days_from_ce(),
        });
    }
    state.days = list(cells);
}

pub(super) fn ranking_page(main: &Main, capacity: &RankingCapacity) -> (usize, usize, usize) {
    main.ranking_page(
        capacity.with_pager.max(1) as usize,
        capacity.without_pager.max(1) as usize,
    )
}

pub(super) fn fill_ranking(state: &mut OverviewData, main: &Main, capacity: RankingCapacity) {
    // The report already orders both dimensions by descending Token count
    // and then by name. Other metrics need an index, never cloned rows.
    let rows = main.ranking_rows();
    let order = if main.metric == Metric::Tokens {
        None
    } else {
        let mut order: Vec<_> = (0..rows.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            main.metric
                .value(&rows[b].totals)
                .cmp(&main.metric.value(&rows[a].totals))
                .then_with(|| rows[a].name.cmp(&rows[b].name))
        });
        Some(order)
    };
    let ordered = |index: usize| &rows[order.as_ref().map_or(index, |v| v[index])];
    let (page, pages, page_size) = ranking_page(main, &capacity);
    if pages > 1 {
        state.page = t::page_of(page + 1, pages).into();
        state.can_back = page > 0;
        state.can_forward = page + 1 < pages;
    }
    let peak = if main.metric == Metric::Cache {
        FULL_RATE
    } else if rows.is_empty() {
        1
    } else {
        main.metric.value(&ordered(0).totals).unwrap_or(0).max(1)
    };
    state.ranks = list(
        (0..rows.len())
            .skip(page * page_size)
            .take(page_size)
            .map(|index| {
                let row = ordered(index);
                let title = if main.rank == Rank::Models {
                    model_name(&row.name)
                } else {
                    app_label(&row.name)
                };
                let usage = token_count(row.totals.total);
                let sample = row.totals.cache_sample;
                let note = if main.metric == Metric::Cache {
                    if sample.input == 0 {
                        t::no_valid_samples().to_owned()
                    } else {
                        t::valid_input(
                            sample_count(sample.input),
                            format_count(Some(sample.records)),
                        )
                    }
                } else if main.metric == Metric::Records {
                    format!("{usage} {}", t::tokens())
                } else if main.rank == Rank::Sources {
                    crate::ui::view::record_count(Some(row.totals.records))
                } else if row.totals.recorded_cost_records > 0 {
                    t::includes_logged().into()
                } else {
                    model_rates(&row.name).map_or_else(
                        || crate::ui::view::record_count(Some(row.totals.records)),
                        |rates| {
                            join_parts(
                                &label_value(t::input_short(), rate_label(rates.input)),
                                &label_value(t::output(), rate_label(rates.output)),
                            )
                        },
                    )
                };
                let cost = row
                    .totals
                    .estimated_usd
                    .map_or_else(|| "—".into(), |value| Metric::Cost.tick(value));
                let (primary, secondary) = match main.metric {
                    Metric::Tokens => (usage, cost),
                    Metric::Cost => (cost, usage),
                    Metric::Cache => (
                        cache_hit_rate(sample).unwrap_or_else(|| "—".into()),
                        if sample.input > 0 {
                            label_value(t::read_short(), sample_count(sample.read))
                        } else {
                            String::new()
                        },
                    ),
                    Metric::Records => (
                        crate::ui::view::record_count(Some(row.totals.records)),
                        cost,
                    ),
                };
                let value = main.metric.value(&row.totals).unwrap_or(0);
                RankingRow {
                    key: row.name.as_str().into(),
                    selected: main.rank == Rank::Models && main.model.as_ref() == Some(&row.name),
                    title: title.into(),
                    note: note.into(),
                    primary: primary.into(),
                    secondary: secondary.into(),
                    ratio: (value as f64 / peak as f64) as f32,
                }
            })
            .collect(),
    );
}
