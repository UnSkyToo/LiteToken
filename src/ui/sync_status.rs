use std::fmt::Write;

use chrono::{Local, TimeZone};

use super::{Report, SettingsError, Surface, SyncStatus, view::date_text};

pub(super) fn settings_message(error: SettingsError) -> &'static str {
    match error {
        SettingsError::Save => "无法保存设置。",
        SettingsError::Pricing => "无法保存自动审查估算选项。",
    }
}

pub(super) fn footer(
    sync: &SyncStatus,
    settings_error: Option<SettingsError>,
    surface: &Surface,
    report: Option<&Report>,
) -> String {
    let mut text = match sync {
        SyncStatus::IncompatibleDatabase => {
            "数据库格式不兼容，请使用匹配的 LiteToken 版本。".to_owned()
        }
        SyncStatus::Searching => "正在查找本地会话日志…".to_owned(),
        SyncStatus::Progress {
            source,
            files,
            changes,
        } => {
            format!(
                "正在同步 {} · {files} 个文件 · {changes} 条更新",
                source.label()
            )
        }
        SyncStatus::Failed => "同步失败，已完成的批次保存在本地，可以重试。".to_owned(),
        SyncStatus::ConfigError => "配置读取失败，重新保存设置后可同步。".to_owned(),
        SyncStatus::Finished(summary) => {
            let mut text = Local
                .timestamp_opt(summary.checked_at, 0)
                .single()
                .map_or_else(
                    || "检查完成".to_owned(),
                    |time| format!("最近检查 {}", time.format("%m-%d %H:%M")),
                );
            if summary.io_errors != 0 {
                let _ = write!(text, " · 读取异常 {}", summary.io_errors);
            } else if !summary.found {
                text.push_str(" · 未找到用量数据源");
            } else if summary.files == 0 {
                text.push_str(" · 暂无日志");
            }
            if summary.skipped != 0 {
                let _ = write!(text, " · 跳过 {} 条", summary.skipped);
            }
            if summary.conflicts != 0 {
                let _ = write!(text, " · 来源冲突 {} 条", summary.conflicts);
            }
            if let Some(report) = report {
                if let Some((first, last)) = report.daily.first().zip(report.daily.last()) {
                    let range = date_text((Some(first.date), Some(last.date)));
                    let _ = write!(text, " · 数据覆盖 {range}");
                } else if summary.files > 0 && !surface.failed() && !surface.pending() {
                    text.push_str(" · 当前筛选暂无记录");
                }
                if report.totals.incomplete {
                    text.push_str(" · 部分计数缺失");
                }
            }
            text
        }
    };
    if let Some(error) = settings_error {
        text = format!("{} · {text}", settings_message(error));
    }
    if surface.failed() && !matches!(sync, SyncStatus::IncompatibleDatabase) {
        text = format!("无法读取本地用量数据库。 · {text}");
    } else if surface.pending() && report.is_none() {
        text.push_str(" · 正在读取用量…");
    }
    text
}

pub(super) fn overview_badge(
    sync: &SyncStatus,
    settings_error: Option<SettingsError>,
    surface: &Surface,
    report: Option<&Report>,
) -> (String, bool) {
    if surface.failed() {
        return ("读取失败".into(), true);
    }
    if settings_error.is_some() {
        return ("设置保存失败".into(), true);
    }
    if let SyncStatus::Finished(summary) = sync
        && summary.found
        && summary.files > 0
        && summary.skipped == 0
        && summary.io_errors == 0
        && summary.conflicts == 0
    {
        if report.is_some_and(|r| r.totals.incomplete) {
            return ("部分计数缺失".into(), true);
        }
        let time = Local
            .timestamp_opt(summary.checked_at, 0)
            .single()
            .map_or_else(
                || "已检查".into(),
                |t| format!("{} 已检查", t.format("%H:%M")),
            );
        return (time, false);
    }
    if sync.busy() {
        return ("同步详情".into(), false);
    }
    (activity(sync, settings_error, &Surface::default()), true)
}

pub(super) fn activity(
    sync: &SyncStatus,
    settings_error: Option<SettingsError>,
    surface: &Surface,
) -> String {
    let status = match sync {
        SyncStatus::IncompatibleDatabase => "数据库格式不兼容",
        SyncStatus::Failed => "同步失败",
        SyncStatus::ConfigError => "配置读取失败",
        SyncStatus::Searching | SyncStatus::Progress { .. } => "正在同步…",
        _ if settings_error.is_some() => "设置保存失败",
        SyncStatus::Finished(summary) if summary.io_errors != 0 => "日志读取异常",
        SyncStatus::Finished(summary) if summary.conflicts != 0 => "用量来源有冲突",
        SyncStatus::Finished(summary) if summary.skipped != 0 => "部分记录已跳过",
        SyncStatus::Finished(summary) if !summary.found => "未找到用量数据源",
        SyncStatus::Finished(summary) if summary.files == 0 => "暂无日志",
        _ => "",
    };
    let read = if surface.failed() {
        "报表读取失败"
    } else if surface.pending() {
        "正在读取…"
    } else {
        ""
    };
    match (status, read) {
        ("", "") if let SyncStatus::Finished(summary) = sync => Local
            .timestamp_opt(summary.checked_at, 0)
            .single()
            .map_or_else(
                || "已检查".into(),
                |time| format!("{} 已检查", time.format("%H:%M")),
            ),
        ("", read) => read.into(),
        (status, "") => status.into(),
        _ => format!("{status} · {read}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SyncSummary;

    #[test]
    fn sync_failures_remain_visible_through_report_reload_and_database_failure() {
        let mut surface = Surface {
            load: crate::ui::ReportLoad::Pending(1),
            ..Surface::default()
        };
        let failed = SyncStatus::Failed;
        assert!(!failed.busy());
        assert!(footer(&failed, None, &surface, None).contains("同步失败"));
        assert_eq!(activity(&failed, None, &surface), "同步失败 · 正在读取…");
        surface.load = crate::ui::ReportLoad::Failed;
        let text = footer(&failed, None, &surface, None);
        assert!(text.contains("同步失败") && text.contains("无法读取本地用量数据库"));
        assert_eq!(activity(&failed, None, &surface), "同步失败 · 报表读取失败");
        assert!(SyncStatus::Searching.busy());
    }

    #[test]
    fn diagnostics_come_from_counts() {
        let surface = Surface::default();
        let status = SyncStatus::Finished(SyncSummary {
            checked_at: 100,
            found: true,
            files: 2,
            skipped: 4,
            io_errors: 3,
            conflicts: 2,
        });
        let text = footer(&status, None, &surface, None);
        assert!(text.contains("读取异常 3") && text.contains("跳过 4 条"));
        assert_eq!(activity(&status, None, &surface), "日志读取异常");
        assert!(text.contains("来源冲突 2 条"));
        let incompatible = SyncStatus::IncompatibleDatabase;
        assert!(footer(&incompatible, None, &surface, None).contains("匹配的 LiteToken 版本"));
        assert!(activity(&incompatible, None, &surface).contains("数据库格式不兼容"));
    }
}
