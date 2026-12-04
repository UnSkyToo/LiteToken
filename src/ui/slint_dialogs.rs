use chrono::{Datelike, Days, Months, NaiveDate};
use slint::ComponentHandle;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
};

use crate::domain::SourcePaths;

use super::slint_main::{
    DateCalendar, DateChoice, Overview, SourceInputs, list, main_window, native_handle,
};
use super::{Action, Kind, Range, handle_action, today, with_ui};

pub(super) fn hook_controls(window: &Overview) {
    window.on_save_settings(|paths| {
        with_ui(|ui| {
            ui.backend.set_paths(SourcePaths {
                claude: paths.claude.to_string(),
                codex: paths.codex.to_string(),
                opencode: paths.opencode.to_string(),
                gemini: paths.gemini.to_string(),
                antigravity: paths.antigravity.to_string(),
            });
        });
    });
    let weak = window.as_weak();
    window.on_apply_date_range(move |start, end| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        match date_range(start.as_str(), end.as_str()) {
            Ok(range) => {
                window.invoke_close_editor();
                handle_action(Kind::Main, Action::Range(range));
            }
            Err(message) => window.set_date_error(message.into()),
        }
    });
    let weak = window.as_weak();
    window.on_open_editor_calendar(move |text| {
        if let Some(window) = weak.upgrade() {
            let selected = parse_date(text.as_str());
            window.set_editor_calendar(calendar(selected.unwrap_or_else(today), selected));
        }
    });
    let weak = window.as_weak();
    window.on_editor_calendar_step(move |step, text| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(month) = NaiveDate::from_num_days_from_ce_opt(window.get_editor_calendar().month)
        else {
            return;
        };
        let next = if step < 0 {
            month.checked_sub_months(Months::new(1))
        } else {
            month.checked_add_months(Months::new(1))
        };
        if let Some(next) = next.filter(|date| (1..=9999).contains(&date.year())) {
            window.set_editor_calendar(calendar(next, parse_date(text.as_str())));
        }
    });
}

fn calendar(date: NaiveDate, selected: Option<NaiveDate>) -> DateCalendar {
    let month = date.with_day(1).unwrap();
    let start_column = month.weekday().num_days_from_monday() as i32;
    let days = (0..31)
        .map_while(|offset| {
            month
                .checked_add_days(Days::new(offset))
                .filter(|date| date.month() == month.month())
        })
        .enumerate()
        .map(|(index, date)| {
            let slot = start_column + index as i32;
            DateChoice {
                row: slot / 7,
                column: slot % 7,
                date: date.to_string().into(),
                day: date.day().to_string().into(),
                selected: selected == Some(date),
            }
        })
        .collect();
    DateCalendar {
        month: month.num_days_from_ce(),
        title: format!("{} 年 {} 月", month.year(), month.month()).into(),
        days: list(days),
        can_previous: (month.year(), month.month()) > (1, 1),
        can_next: (month.year(), month.month()) < (9999, 12),
    }
}

pub(super) fn show_settings() {
    let Some(window) = main_window().filter(|window| !window.get_editor_open()) else {
        return;
    };
    let Some(paths) = with_ui(|ui| ui.backend.paths()) else {
        return;
    };
    window.set_source_inputs(SourceInputs {
        claude: paths.claude.into(),
        codex: paths.codex.into(),
        opencode: paths.opencode.into(),
        gemini: paths.gemini.into(),
        antigravity: paths.antigravity.into(),
    });
    window.invoke_open_editor(true);
}

pub(super) fn show_dates() {
    let Some(window) = main_window().filter(|window| !window.get_editor_open()) else {
        return;
    };
    let Some((start, end)) = with_ui(|ui| ui.main.range.bounds()) else {
        return;
    };
    let now = today();
    window.set_start_date(start.unwrap_or(now).to_string().into());
    window.set_end_date(end.unwrap_or(now).to_string().into());
    window.set_date_error(Default::default());
    window.invoke_open_editor(false);
}

pub(super) fn focus_open() -> bool {
    let Some(window) = main_window().filter(|window| window.get_editor_open()) else {
        return false;
    };
    if let Some(hwnd) = native_handle(window.window()) {
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }
    true
}

fn parse_date(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .ok()
        .filter(|date| (1..=9999).contains(&date.year()))
}

fn date_range(start: &str, end: &str) -> Result<Range, &'static str> {
    let (Some(start), Some(end)) = (parse_date(start), parse_date(end)) else {
        return Err("请输入有效日期，格式为 YYYY-MM-DD。");
    };
    if end < start {
        return Err("结束日期须晚于或等于开始日期。");
    }
    Ok(Range::Dates(start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn date_editor_accepts_inclusive_ranges_and_rejects_invalid_dates() {
        let day = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(
            date_range(" 2024-02-29 ", "2024-02-29"),
            Ok(Range::Dates(day, day))
        );
        assert!(date_range("2026-02-29", "2026-03-01").is_err());
        assert!(date_range("2026-12-02", "2026-12-01").is_err());
    }

    #[test]
    fn date_picker_puts_leap_month_days_in_monday_based_columns() {
        let leap_day = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let view = calendar(leap_day, Some(leap_day));
        assert_eq!(view.days.row_count(), 29);
        let first = view.days.row_data(0).unwrap();
        let last = view.days.row_data(28).unwrap();
        assert_eq!((first.row, first.column), (0, 3));
        assert_eq!((last.row, last.column), (4, 3));
        assert!(last.selected);
    }
}
