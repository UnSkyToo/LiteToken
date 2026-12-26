//! The picker runs without borrowing UI state. Native modal message loops can
//! dispatch a report completion while the user is choosing a destination.
use super::{
    Ui,
    slint_main::{self, DataAction, DataView},
    usage_details::period_text,
    with_ui,
};
use crate::app::DataJob;
use crate::domain::{Query, ReportVersion, UsageOptions, app_label};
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

#[derive(Default)]
pub(super) struct State {
    pub active: bool,
    pub export: bool,
    pub notice: Option<Result<String, String>>,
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
        t::select_restore()
    } else if export {
        t::export_to()
    } else {
        t::backup_database()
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

fn export_query(ui: &Ui, details: bool) -> Option<(Query, ReportVersion, Option<UsageOptions>)> {
    if ui.main.surface.failed() || ui.main.surface.pending() {
        return None;
    }
    let report = ui.main.report.as_ref()?;
    if details {
        let (q, options) = ui.main.usage_details.export(&report.query)?;
        Some((q, report.version, Some(options)))
    } else {
        Some((report.query.clone(), report.version, None))
    }
}

// Scope is defined by actual filters, never by possibly identical display names.
// CSV details always use time order, independently of the visible table sort.
fn same_scope(summary: &Query, details: &Query, options: UsageOptions) -> bool {
    summary == details && !options.unpriced_only && options.local_hour.is_none()
}

pub(super) fn view(ui: &Ui) -> DataView {
    let scope = |query: &Query, hour: Option<u32>| {
        format!(
            "{} · {} · {}",
            period_text((query.start, query.end), hour),
            query.source.as_deref().map_or(t::all_tools(), app_label),
            query
                .model
                .as_deref()
                .map_or(t::all_models(), super::view::model_name)
        )
    };
    let summary = export_query(ui, false);
    let details = export_query(ui, true);
    let mut view = DataView {
        size: format!("{:.2} MiB", ui.backend.database_bytes() as f64 / 1048576.0).into(),
        pending: ui.backend.restore_pending(),
        busy: ui.data.active,
        report_failed: ui.main.surface.failed(),
        details_failed: ui.main.usage_details.export_failed(),
        shared_scope: summary.as_ref().zip(details.as_ref()).is_some_and(
            |((a, av, _), (b, bv, options))| {
                av == bv && same_scope(a, b, options.unwrap_or_default())
            },
        ),
        export_notice: ui.data.export,
        summary: summary
            .as_ref()
            .map(|(q, _, _)| scope(q, None))
            .unwrap_or_default()
            .into(),
        details: details
            .as_ref()
            .map(|(q, _, options)| {
                let options = options.unwrap_or_default();
                let mut s = scope(q, options.local_hour);
                if options.unpriced_only {
                    s.push_str(" · ");
                    s.push_str(t::only_unpriced());
                }
                s
            })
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
            export_query(ui, kind == DataAction::ExportDetails),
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
                let (query, version, options) = export.ok_or(t::wait_report())?;
                let Some(destination) = picker(owner, true, false)? else {
                    return Ok(None);
                };
                if with_ui(|ui| export_query(ui, kind == DataAction::ExportDetails))
                    != Some(Some((query.clone(), version, options)))
                {
                    return Err(t::export_stale().into());
                }
                Ok(Some(DataJob::Export {
                    destination,
                    query,
                    version,
                    options,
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
    if !matches!(&result, Ok(None)) {
        with_ui(|ui| {
            ui.data.export = matches!(kind, DataAction::ExportSummary | DataAction::ExportDetails)
        });
    }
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
    fn export_scope_checks_filters_and_hours_not_the_table_sort_or_labels() {
        let summary = Query {
            source: Some("codex".into()),
            ..Default::default()
        };
        let mut details = summary.clone();
        let mut options = UsageOptions {
            sort: crate::domain::UsageSort::Cost,
            ..Default::default()
        };
        assert!(same_scope(&summary, &details, options));
        options.local_hour = Some(0);
        assert!(!same_scope(&summary, &details, options));
        options.local_hour = None;
        options.unpriced_only = true;
        assert!(!same_scope(&summary, &details, options));
        options.unpriced_only = false;
        details.start = chrono::NaiveDate::from_ymd_opt(2026, 12, 25);
        assert!(!same_scope(&summary, &details, options));
        details.start = None;
        details.model = Some(String::new());
        assert!(!same_scope(&summary, &details, options));
    }
}
