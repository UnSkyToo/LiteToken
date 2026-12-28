//! The picker runs without borrowing UI state. Native modal message loops can
//! dispatch a report completion while the user is choosing a destination.
use super::{
    DateBounds, Main, Range, Ui,
    slint_main::{self, DataAction, DataView, ExportStatus},
    view::date_text,
    with_ui,
};
use crate::app::DataJob;
use crate::domain::{ExportKind, Query, ReportVersion};
use litetoken::i18n::t;
use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr::null,
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::{Controls::Dialogs::*, Shell::ShellExecuteW, WindowsAndMessaging::*},
};

pub(super) struct State {
    pub active: bool,
    pub notice: Option<Result<String, String>>,
    pub export_range: Range,
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn picker(owner: HWND, export: bool, open: bool) -> Result<Option<PathBuf>, String> {
    let extension = if export { "csv" } else { "sqlite3" };
    let filter = wide(if export {
        t::csv_filter()
    } else {
        t::backup_filter()
    });
    let title = wide(if open {
        t::restore_backup()
    } else if export {
        t::export_report()
    } else {
        t::new_backup()
    });
    let default_extension = wide(extension);
    let mut name = vec![0u16; 32768];
    if !open {
        let suggestion = wide(&format!(
            "LiteToken-{}-{}.{}",
            if export { t::usage() } else { t::backup() },
            chrono::Local::now().format("%Y%m%d-%H%M%S"),
            extension
        ));
        name[..suggestion.len()].copy_from_slice(&suggestion);
    }
    let mut options = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: name.as_mut_ptr(),
        nMaxFile: name.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: default_extension.as_ptr(),
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY
            | if open { OFN_FILEMUSTEXIST } else { 0 },
        ..Default::default()
    };
    // SAFETY: all backing UTF-16 buffers outlive this synchronous dialog.
    let accepted = unsafe {
        if open {
            GetOpenFileNameW(&mut options)
        } else {
            GetSaveFileNameW(&mut options)
        }
    };
    if accepted == 0 {
        return if unsafe { CommDlgExtendedError() } == 0 {
            Ok(None)
        } else {
            Err(t::picker_failed().into())
        };
    }
    let len = name.iter().position(|&c| c == 0).ok_or(t::long_name())?;
    let file = PathBuf::from(OsString::from_wide(&name[..len]));
    if !file.is_absolute()
        || file
            .file_name()
            .is_none_or(|n| n.to_string_lossy().contains(':'))
        || file
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case(extension))
    {
        return Err(t::extension(extension));
    }
    Ok(Some(file))
}

pub(super) fn select_range(range: Range) {
    with_ui(|ui| ui.data.export_range = range);
    slint_main::refresh_data();
}

// Both files use the export panel's dates. A drill-down may narrow a tool or
// model, but its hour must not silently recur on every exported day.
pub(super) fn file_query(
    main: &Main,
    kind: ExportKind,
    dates: DateBounds,
) -> Option<(Query, ReportVersion)> {
    if main.surface.failed() || main.surface.pending() {
        return None;
    }
    let report = main.report.as_ref()?;
    let mut query = match kind {
        ExportKind::Details => main.usage_details.selected_query(&report.query)?,
        ExportKind::Daily => report.query.clone(),
    };
    (query.start, query.end) = dates;
    Some((query, report.version))
}

fn export_query(ui: &Ui, action: DataAction) -> Option<(Query, ReportVersion, ExportKind)> {
    let kind = match action {
        DataAction::ExportSummary => ExportKind::Daily,
        DataAction::ExportDetails => ExportKind::Details,
        _ => return None,
    };
    let (query, version) = file_query(&ui.main, kind, ui.data.export_range.bounds())?;
    Some((query, version, kind))
}

// Presentation labels do not define the actual selection.
fn export_filters(query: &Query, shared: bool) -> String {
    let filters = super::view::filter_caption(query.source.as_deref(), query.model.as_deref());
    if !shared && filters.is_empty() {
        t::all().into()
    } else {
        filters
    }
}

fn export_status(failed: bool, ready: bool) -> ExportStatus {
    if failed {
        ExportStatus::Failed
    } else if ready {
        ExportStatus::Ready
    } else {
        ExportStatus::Loading
    }
}

pub(super) fn view(ui: &Ui) -> DataView {
    let dates = ui.data.export_range.bounds();
    let summary = file_query(&ui.main, ExportKind::Daily, dates);
    let details = file_query(&ui.main, ExportKind::Details, dates);
    let (start, end) = if dates.0.is_some() {
        dates
    } else {
        Range::Week.bounds()
    };
    let shared_scope = summary.is_some() && summary == details;
    let mut view = DataView {
        period: date_text(dates).into(),
        start: start.map(|d| d.to_string()).unwrap_or_default().into(),
        end: end.map(|d| d.to_string()).unwrap_or_default().into(),
        size: format!("{:.2} MiB", ui.backend.database_bytes() as f64 / 1048576.0).into(),
        pending: ui.backend.restore_pending(),
        busy: ui.data.active,
        report_status: export_status(ui.main.surface.failed(), summary.is_some()),
        details_status: export_status(ui.main.usage_details.export_failed(), details.is_some()),
        shared_scope,
        summary: summary
            .as_ref()
            .map(|(q, _)| export_filters(q, shared_scope))
            .unwrap_or_default()
            .into(),
        details: details
            .as_ref()
            .map(|(q, _)| export_filters(q, shared_scope))
            .unwrap_or_default()
            .into(),
        ..Default::default()
    };
    if let Some(notice) = &ui.data.notice {
        view.error = notice.is_err();
        view.message = match notice {
            Ok(s) | Err(s) => s.as_str().into(),
        };
    }
    view
}

pub(super) fn action(kind: DataAction) {
    let Some((owner, dir, export)) = with_ui(|ui| {
        (
            ui.main.surface.hwnd,
            ui.backend.data_directory().to_owned(),
            export_query(ui, kind),
        )
    }) else {
        return;
    };
    let prepare = || -> Result<Option<DataJob>, String> {
        match kind {
            DataAction::OpenFolder => {
                let path = dir.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
                // SAFETY: only open the application's own directory. No shell
                // command or argument string is formed from user input.
                if unsafe {
                    ShellExecuteW(
                        owner,
                        wide("open").as_ptr(),
                        path.as_ptr(),
                        null(),
                        null(),
                        SW_SHOWNORMAL,
                    )
                } as isize
                    <= 32
                {
                    return Err(t::open_failed().into());
                }
                Ok(None)
            }
            DataAction::ExportSummary | DataAction::ExportDetails => {
                let request = export.ok_or(t::wait_report())?;
                let Some(destination) = picker(owner, true, false)? else {
                    return Ok(None);
                };
                if with_ui(|ui| export_query(ui, kind)).flatten().as_ref() != Some(&request) {
                    return Err(t::export_stale().into());
                }
                let (query, version, kind) = request;
                Ok(Some(DataJob::Export {
                    destination,
                    query,
                    version,
                    kind,
                }))
            }
            DataAction::Backup => Ok(picker(owner, false, false)?.map(DataJob::Backup)),
            DataAction::Restore => {
                let Some(file) = picker(owner, false, true)? else {
                    return Ok(None);
                };
                let message = wide(&t::restore_question(file.display()));
                let accepted = unsafe {
                    MessageBoxW(
                        owner,
                        message.as_ptr(),
                        wide(t::confirm_restore()).as_ptr(),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    )
                };
                Ok((accepted == IDYES).then_some(DataJob::Restore(file)))
            }
            DataAction::CancelRestore => Ok(Some(DataJob::CancelRestore)),
        }
    };
    let result = prepare();
    with_ui(move |ui| match result {
        Ok(None) => (),
        Ok(Some(job)) => match ui.backend.run_data_job(job) {
            Ok(()) => {
                ui.data.active = true;
                ui.data.notice = None;
            }
            Err(message) => ui.data.notice = Some(Err(message)),
        },
        Err(message) => ui.data.notice = Some(Err(message)),
    });
    slint_main::refresh_data();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_dates_are_independent_of_the_overview_and_preserve_tool_and_model() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 21);
        let query = Query {
            start: day,
            end: day,
            source: Some("codex".into()),
            model: Some("custom · model".into()),
            ..Default::default()
        };
        let mut main = Main::new();
        main.apply_report(query.clone(), Box::default(), Default::default());
        let dates = (
            chrono::NaiveDate::from_ymd_opt(2025, 12, 31),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1),
        );
        for bounds in [dates, (None, None)] {
            for kind in [ExportKind::Daily, ExportKind::Details] {
                let (q, _) = file_query(&main, kind, bounds).unwrap();
                assert_eq!((q.start, q.end), bounds);
                assert_eq!(export_filters(&q, true), "Codex CLI · custom · model");
            }
        }
        assert_eq!(main.report.as_ref().unwrap().query, query);
    }
}
