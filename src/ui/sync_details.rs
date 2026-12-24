use std::fmt::Write;

use chrono::{Local, TimeZone};

use crate::app::{SourceSync, SyncStatus};
use crate::domain::{Source, SourceCoverages};

use super::{DateBounds, Ui, view::date_text, with_ui};

pub(super) struct Details {
    dates: DateBounds,
    pub tool_index: usize,
    pub request_id: u64,
    pub coverage: Coverage,
}

pub(super) enum Coverage {
    Loading,
    Ready(SourceCoverages),
    Unavailable,
}

pub(super) struct DetailsText {
    pub scope: String,
    pub status: &'static str,
    pub warning: bool,
    pub counts: String,
    pub checked: String,
    pub last_success: String,
    pub coverage: String,
    pub date_hint: &'static str,
    pub paths: String,
}

fn has_warning(stats: &SourceSync) -> bool {
    stats.io_errors != 0 || stats.skipped != 0 || stats.conflicts != 0
}

fn selected_source(filter: Option<&str>, needs_attention: impl Fn(Source) -> bool) -> usize {
    Source::ALL
        .iter()
        .position(|source| Some(source.id()) == filter)
        .or_else(|| Source::ALL.into_iter().position(needs_attention))
        .unwrap_or(0)
}

pub(super) fn open() {
    with_ui(|ui| {
        let dates = ui.main.range.bounds();
        ui.sync_details = Some(Details {
            dates,
            tool_index: selected_source(ui.main.source.as_deref(), |source| {
                ui.backend
                    .source_sync(source)
                    .1
                    .as_ref()
                    .is_some_and(has_warning)
            }),
            request_id: 0,
            coverage: Coverage::Loading,
        });
        request(ui, dates);
    });
}

pub(super) fn request(ui: &mut Ui, dates: DateBounds) {
    let Some(details) = ui.sync_details.as_mut() else {
        return;
    };
    ui.next_request = ui.next_request.wrapping_add(1);
    details.dates = dates;
    details.coverage = Coverage::Loading;
    details.request_id = ui.next_request;
    ui.backend
        .request_coverage(details.request_id, details.dates.0, details.dates.1);
}

pub(super) fn view(ui: &Ui, index: usize) -> Option<DetailsText> {
    let details = ui.sync_details.as_ref()?;
    let source = *Source::ALL.get(index)?;
    let (configured, recent) = ui.backend.source_sync(source);
    let scope = date_text(details.dates);
    let scope = match ui.sync {
        SyncStatus::Failed => format!("主窗口日期 · {scope}    同步失败，显示上次检查结果"),
        SyncStatus::IncompatibleDatabase => format!("主窗口日期 · {scope}    数据库格式不兼容"),
        SyncStatus::ConfigError => format!("主窗口日期 · {scope}    配置读取失败"),
        _ if ui.sync.busy() => format!("主窗口日期 · {scope}    正在同步，显示已入库用量"),
        _ => format!("主窗口日期 · {scope}"),
    };
    let mut counts = String::new();
    if let Some(recent) = &recent {
        let _ = write!(counts, "检查 {} 个文件", recent.files);
        if recent.compressed_files > 0 {
            let _ = write!(counts, "（{} 个压缩）", recent.compressed_files);
        }
        let _ = write!(
            counts,
            " · 跳过 {} 条 · 读取异常 {}",
            recent.skipped, recent.io_errors,
        );
        if recent.conflicts != 0 {
            let _ = write!(counts, " · 冲突 {} 条", recent.conflicts);
        }
    }
    let (coverage, date_hint) = match &details.coverage {
        Coverage::Loading => ("正在查询…".into(), ""),
        Coverage::Ready(entries) => {
            let source_coverage = entries[index];
            if let Some((first, last)) = source_coverage.dates {
                let hint = if details.dates.0.is_none() && details.dates.1.is_none() {
                    ""
                } else if source_coverage.in_range {
                    "所选日期范围内有记录"
                } else {
                    "所选日期范围内暂无记录"
                };
                (date_text((Some(first), Some(last))), hint)
            } else {
                ("暂无已入库记录".into(), "")
            }
        }
        Coverage::Unavailable => ("无法读取本地用量数据库。".into(), ""),
    };
    let paths = match &recent {
        Some(stats) if !stats.paths.is_empty() => stats.paths.join("\n"),
        Some(_) => "未解析到检查路径".into(),
        None if configured.is_empty() => "自动查找".into(),
        None => configured,
    };
    Some(DetailsText {
        scope,
        status: recent.as_ref().map_or("尚无同步检查结果", check_status),
        warning: recent.as_ref().is_some_and(has_warning),
        counts,
        checked: display_time(recent.as_ref().map(|stats| stats.checked_at)),
        last_success: display_time(recent.as_ref().and_then(|stats| stats.last_success_at)),
        coverage,
        date_hint,
        paths,
    })
}

fn check_status(recent: &SourceSync) -> &'static str {
    if recent.io_errors != 0 {
        "读取有异常"
    } else if recent.conflicts != 0 {
        "来源记录有冲突"
    } else if !recent.found {
        "路径未找到"
    } else if recent.files == 0 {
        "路径中没有可用日志"
    } else if recent.skipped != 0 {
        "部分记录已跳过"
    } else {
        "检查完成"
    }
}

pub(super) fn receipt(receipt: Option<crate::app::SyncReceipt>) -> String {
    let Some(r) = receipt else {
        return "暂无".into();
    };
    let Some(at) = Local.timestamp_opt(r.completed_at, 0).single() else {
        return "暂无".into();
    };
    let elapsed = if r.elapsed_ms < 1000 {
        format!("{} 毫秒", r.elapsed_ms)
    } else {
        format!("{:.1} 秒", r.elapsed_ms as f64 / 1000.0)
    };
    format!("{} · {elapsed}", at.format("%m-%d %H:%M"))
}

pub(super) fn next_full(history: crate::app::SyncHistory) -> String {
    let now = Local::now().timestamp();
    match history.next_full() {
        Some(at) if at > now && at <= now + 86400 => display_time(Some(at)),
        _ => "待校验".into(),
    }
}

fn display_time(timestamp: Option<i64>) -> String {
    timestamp
        .and_then(|seconds| Local.timestamp_opt(seconds, 0).single())
        .map_or_else(
            || "暂无".into(),
            |time| time.format("%Y-%m-%d %H:%M:%S").to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_details_prefer_the_filtered_tool_then_the_first_warning() {
        let warning = |tool| matches!(tool, Source::OpenCode | Source::Gemini);
        assert_eq!(
            Source::ALL[selected_source(Some("codex"), warning)],
            Source::Codex
        );
        assert_eq!(
            Source::ALL[selected_source(None, warning)],
            Source::OpenCode
        );
        assert_eq!(selected_source(None, |_| false), 0);
    }
}
