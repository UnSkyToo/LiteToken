//! The picker runs without borrowing UI state. Native modal message loops can
//! dispatch a report completion while the user is choosing a destination.
use super::{
    Ui,
    slint_main::{self, DataView},
    usage_details::period_text,
    with_ui,
};
use crate::app::DataJob;
use crate::domain::{Query, ReportVersion, UsageOptions, app_label};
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
        "CSV 表格 (*.csv)\0*.csv\0"
    } else {
        "LiteToken 用量备份 (*.sqlite3)\0*.sqlite3\0"
    });
    let title = wide(if open {
        "选择要恢复的本地备份"
    } else if export {
        "导出当前筛选到新文件"
    } else {
        "创建用量备份"
    });
    let default_extension = wide(extension);
    let mut name = vec![0u16; 32768];
    if !open {
        let suggestion = wide(&format!(
            "LiteToken-{}-{}.{}",
            if export { "用量" } else { "备份" },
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
            Err("无法打开文件选择窗口。".into())
        };
    }
    let len = name.iter().position(|&c| c == 0).ok_or("文件名过长。")?;
    let file = PathBuf::from(OsString::from_wide(&name[..len]));
    if !file.is_absolute()
        || file
            .file_name()
            .is_none_or(|n| n.to_string_lossy().contains(':'))
        || file
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case(extension))
    {
        return Err(format!("请选择 .{extension} 文件。"));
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

pub(super) fn view(ui: &Ui) -> DataView {
    let scope = |query: &Query, hour: Option<u32>| {
        format!(
            "{} · {} · {}",
            period_text((query.start, query.end), hour),
            query.source.as_deref().map_or("全部工具", app_label),
            query
                .model
                .as_deref()
                .map_or("全部模型", super::view::model_name)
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
                    s.push_str(" · 只看未计价");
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

pub(super) fn action(kind: i32) {
    let Some((owner, dir, export)) = with_ui(|ui| {
        (
            ui.main.surface.hwnd,
            ui.backend.data_directory().to_owned(),
            export_query(ui, kind == 2),
        )
    }) else {
        return;
    };
    let prepare = || -> Result<Option<DataJob>, String> {
        match kind {
            0 => {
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
                    return Err("系统无法打开数据目录。".into());
                }
                Ok(None)
            }
            1 | 2 => {
                let (query, version, options) = export.ok_or("请等待当前报表加载完成。")?;
                let Some(destination) = picker(owner, true, false)? else {
                    return Ok(None);
                };
                if with_ui(|ui| export_query(ui, kind == 2))
                    != Some(Some((query.clone(), version, options)))
                {
                    return Err("报表已变化，请重新导出。".into());
                }
                Ok(Some(DataJob::Export {
                    destination,
                    query,
                    version,
                    options,
                }))
            }
            3 => Ok(picker(owner, false, false)?.map(DataJob::Backup)),
            4 => {
                let Some(file) = picker(owner, false, true)? else {
                    return Ok(None);
                };
                let message = wide(&format!(
                    "恢复以下备份？\n\n{}\n\n下次启动时将替换用量库，原库会另存备份。当前设置与日志不会改变。请仅选择可信备份。",
                    file.display()
                ));
                let accepted = unsafe {
                    MessageBoxW(
                        owner,
                        message.as_ptr(),
                        wide("确认恢复").as_ptr(),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    )
                };
                Ok((accepted == IDYES).then_some(DataJob::Restore(file)))
            }
            5 => Ok(Some(DataJob::CancelRestore)),
            _ => Err("未知的数据操作。".into()),
        }
    };
    let result = prepare();
    if !matches!(&result, Ok(None)) {
        with_ui(|ui| ui.data.export = matches!(kind, 1 | 2));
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
