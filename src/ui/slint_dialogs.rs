use chrono::{Datelike, Days, Months, NaiveDate};
use litetoken::i18n::{Language, t};
use slint::ComponentHandle;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
};

use crate::app::Theme;
use crate::domain::SourcePaths;

use super::slint_main::{
    DateCalendar, DateChoice, EditorKind, Overview, SettingsPage, SourceInputs, list, main_window,
    native_handle, refresh_palette,
};
use super::{Action, Kind, Range, SettingsWrite, handle_action, today, with_ui};

fn language(english: bool) -> Language {
    if english {
        Language::English
    } else {
        Language::SimplifiedChinese
    }
}

pub(super) fn hook_controls(window: &Overview) {
    window.on_preview_language(|english| super::display_language(language(english)));
    window.on_preview_theme(|index| {
        with_ui(|ui| ui.preview_theme = Some(Theme::from_index(index)));
        refresh_palette();
    });
    window.on_end_theme_preview(|| {
        if with_ui(|ui| {
            if let SettingsWrite::Failed(id) = ui.settings_write {
                ui.backend.discard_failed_draft(id);
                ui.settings_write = SettingsWrite::Idle;
            }
            ui.preview_theme.take().is_some()
        }) == Some(true)
        {
            refresh_palette();
        }
    });
    window.on_save_settings(|paths, index, review_luna, english| {
        with_ui(|ui| {
            ui.next_request = ui.next_request.wrapping_add(1);
            let paths = SourcePaths {
                claude: paths.claude.to_string(),
                codex: paths.codex.to_string(),
                opencode: paths.opencode.to_string(),
                gemini: paths.gemini.to_string(),
                antigravity: paths.antigravity.to_string(),
            };
            ui.settings_write = SettingsWrite::Saving(ui.next_request);
            ui.backend.save_desktop_settings(
                paths,
                Theme::from_index(index),
                language(english),
                review_luna,
                ui.next_request,
            );
        });
    });
    window.on_select_export_range(|index| {
        if let Some(&range) = Range::PRESETS.get(index as usize) {
            super::data::select_range(range);
        }
    });
    let weak = window.as_weak();
    window.on_apply_date_range(move |start, end| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        match date_range(start.as_str(), end.as_str()) {
            Ok(range) if window.get_export_dates_open() => {
                super::data::select_range(range);
                window.invoke_close_editor();
            }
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
        title: t::year_month(month.year(), month.month()).into(),
        days: list(days),
        can_previous: (month.year(), month.month()) > (1, 1),
        can_next: (month.year(), month.month()) < (9999, 12),
    }
}

pub(super) fn show_settings(page: SettingsPage) {
    let Some(window) = main_window().filter(|window| !window.get_editor_open()) else {
        return;
    };
    let Some((paths, theme, review_luna)) = with_ui(|ui| {
        let (paths, theme) = ui.backend.settings();
        ui.preview_theme = Some(theme);
        (paths, theme, ui.backend.codex_review_luna())
    }) else {
        return;
    };
    window.set_source_inputs(SourceInputs {
        claude: paths.claude.into(),
        codex: paths.codex.into(),
        opencode: paths.opencode.into(),
        gemini: paths.gemini.into(),
        antigravity: paths.antigravity.into(),
    });
    window.set_settings_theme(theme.index());
    window.set_settings_review_luna(review_luna);
    window.set_settings_page(page);
    window.invoke_open_editor(EditorKind::Settings);
}

pub(super) fn show_dates() {
    let Some(window) = main_window().filter(|window| !window.get_editor_open()) else {
        return;
    };
    let Some((start, end)) = with_ui(|ui| ui.main.picker_dates()) else {
        return;
    };
    let now = today();
    window.set_start_date(start.unwrap_or(now).to_string().into());
    window.set_end_date(end.unwrap_or(now).to_string().into());
    window.set_date_error(Default::default());
    window.invoke_open_editor(EditorKind::Dates);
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
        return Err(t::invalid_date());
    };
    if end < start {
        return Err(t::invalid_range());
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
