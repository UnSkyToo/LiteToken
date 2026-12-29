use chrono::{Local, TimeZone};
use litetoken::i18n::t;

use crate::app::{SourceSync, SyncStatus};
use crate::domain::{Source, SourceCoverages};

use super::{DateBounds, Report, Ui, sync_status, view::date_text, with_ui};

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
    pub recovery: &'static str,
    pub counts: String,
    pub checked: String,
    pub last_success: String,
    pub coverage: String,
    pub date_hint: &'static str,
    pub paths: String,
}

pub(super) fn has_warning(stats: &SourceSync) -> bool {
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

fn check_counts(recent: &SourceSync) -> String {
    let mut counts = t::files_checked(recent.files);
    if recent.compressed_files > 0 {
        counts.push_str(&t::compressed_files(recent.compressed_files));
    }
    for message in [
        (recent.skipped > 0).then(|| t::sync_skipped(recent.skipped)),
        (recent.io_errors > 0).then(|| t::read_errors(recent.io_errors)),
        (recent.conflicts > 0).then(|| t::source_conflicts(recent.conflicts)),
    ]
    .into_iter()
    .flatten()
    {
        counts.push_str(" · ");
        counts.push_str(&message);
    }
    counts
}

fn duplicate_check(recent: &SourceSync) -> bool {
    recent.found
        && recent.files > 0
        && !has_warning(recent)
        && recent.last_success_at == Some(recent.checked_at)
}

fn scope_label(dates: DateBounds, sync: &SyncStatus, report: Option<&Report>) -> String {
    // The finished check's summary already names the actual coverage. Keep the
    // requested range for partial coverage, unbounded queries and errors.
    if matches!(sync, SyncStatus::Finished(_))
        && report.and_then(sync_status::coverage_dates) == Some(dates)
    {
        return String::new();
    }
    let mut scope = t::scope_dates(date_text(dates));
    if sync.busy() {
        scope.push_str(" · ");
        scope.push_str(t::sync_imported());
    }
    scope
}

pub(super) fn view(
    ui: &Ui,
    details: &Details,
    snapshot: &crate::app::SyncSnapshot,
) -> Option<DetailsText> {
    let index = details.tool_index;
    let source = *Source::ALL.get(index)?;
    let configured = snapshot.paths.get(source);
    let recent = &snapshot.sources[index];
    let scope = scope_label(details.dates, &ui.sync, ui.main.displayed_report());
    let counts = recent.as_ref().map(check_counts).unwrap_or_default();
    let (coverage, date_hint) = match &details.coverage {
        Coverage::Loading => (t::reading().into(), ""),
        Coverage::Ready(entries) => {
            let source_coverage = entries[index];
            if let Some((first, last)) = source_coverage.dates {
                let hint = if !source_coverage.in_range
                    && (details.dates.0.is_some() || details.dates.1.is_some())
                {
                    t::empty_range()
                } else {
                    ""
                };
                (date_text((Some(first), Some(last))), hint)
            } else {
                (t::no_records().into(), "")
            }
        }
        Coverage::Unavailable => (t::database_error().into(), ""),
    };
    let paths = match recent {
        Some(stats) if !stats.paths.is_empty() => stats.paths.join("\n"),
        Some(_) => t::paths_unknown().into(),
        None if configured.is_empty() => t::auto_detect().into(),
        None => configured.to_owned(),
    };
    Some(DetailsText {
        scope,
        status: recent.as_ref().map_or(t::source_unchecked(), check_status),
        warning: recent.as_ref().is_some_and(|s| has_warning(s) || !s.found),
        recovery: recent.as_ref().map_or("", recovery),
        counts,
        checked: if !matches!(
            ui.sync,
            SyncStatus::Failed | SyncStatus::IncompatibleDatabase | SyncStatus::ConfigError
        ) && recent.as_ref().is_some_and(duplicate_check)
        {
            String::new()
        } else {
            display_time(recent.as_ref().map(|stats| stats.checked_at))
        },
        last_success: display_time(recent.as_ref().and_then(|stats| stats.last_success_at)),
        coverage,
        date_hint,
        paths,
    })
}

// A failure to access the configured root can set both !found and io_errors.
// Lead with the path/permissions remedy while keeping all counters visible.
pub(super) enum SourceState {
    Unavailable,
    ReadError(u64),
    Conflict(u64),
    Empty,
    Skipped(u64),
    Checked,
}

pub(super) fn source_state(recent: &SourceSync) -> SourceState {
    if !recent.found {
        SourceState::Unavailable
    } else if recent.io_errors != 0 {
        SourceState::ReadError(recent.io_errors)
    } else if recent.conflicts != 0 {
        SourceState::Conflict(recent.conflicts)
    } else if recent.files == 0 {
        SourceState::Empty
    } else if recent.skipped != 0 {
        SourceState::Skipped(recent.skipped)
    } else {
        SourceState::Checked
    }
}

fn recovery(recent: &SourceSync) -> &'static str {
    match source_state(recent) {
        SourceState::Unavailable => t::fix_source_path(),
        SourceState::ReadError(_) => t::fix_source_read(),
        SourceState::Conflict(_) => t::fix_source_conflict(),
        SourceState::Empty => t::fix_source_empty(),
        SourceState::Skipped(_) => t::fix_source_skipped(),
        SourceState::Checked => "",
    }
}

pub(super) fn success_time(recent: &SourceSync) -> String {
    if duplicate_check(recent) {
        display_time(Some(recent.checked_at))
    } else {
        String::new()
    }
}

pub(super) fn check_status(recent: &SourceSync) -> &'static str {
    match source_state(recent) {
        SourceState::Unavailable => t::unavailable_path(),
        SourceState::ReadError(_) => t::logs_error(),
        SourceState::Conflict(_) => t::conflicts(),
        SourceState::Empty => t::no_logs(),
        SourceState::Skipped(_) => t::some_skipped(),
        SourceState::Checked => t::checked(),
    }
}

pub(super) fn receipt(receipt: Option<crate::app::SyncReceipt>) -> String {
    let Some(r) = receipt else {
        return t::none_yet().into();
    };
    let Some(at) = Local.timestamp_opt(r.completed_at, 0).single() else {
        return t::none_yet().into();
    };
    let elapsed = if r.elapsed_ms < 1000 {
        t::millis(r.elapsed_ms)
    } else {
        t::seconds(format_args!("{:.1}", r.elapsed_ms as f64 / 1000.0))
    };
    format!("{} · {elapsed}", at.format("%m-%d %H:%M"))
}

pub(super) fn next_full(history: crate::app::SyncHistory) -> String {
    let now = Local::now().timestamp();
    match history.next_full() {
        Some(at) if at > now && at <= now + 86400 => display_time(Some(at)),
        _ => t::due().into(),
    }
}

fn display_time(timestamp: Option<i64>) -> String {
    timestamp
        .and_then(|seconds| Local.timestamp_opt(seconds, 0).single())
        .map_or_else(
            || t::none_yet().into(),
            |time| time.format("%Y-%m-%d %H:%M:%S").to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_is_omitted_only_when_the_summary_shows_the_same_bounds() {
        use crate::domain::Period;
        let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let dates = (Some(day(15)), Some(day(21)));
        let done = SyncStatus::Finished(Default::default());
        let report = Report {
            daily: [15, 21]
                .map(|d| Period {
                    date: day(d),
                    totals: Default::default(),
                })
                .to_vec(),
            ..Default::default()
        };
        assert!(scope_label(dates, &done, Some(&report)).is_empty());
        for bounds in [
            (None, None),
            (Some(day(14)), dates.1),
            (dates.0, Some(day(22))),
        ] {
            assert_eq!(
                scope_label(bounds, &done, Some(&report)),
                t::scope_dates(date_text(bounds))
            );
        }
        assert!(!scope_label(dates, &done, None).is_empty());
        assert!(!scope_label(dates, &done, Some(&Report::default())).is_empty());
        assert!(!scope_label(dates, &SyncStatus::Failed, Some(&report)).is_empty());
    }

    #[test]
    fn only_an_identical_clean_check_is_redundant() {
        let mut row = SourceSync {
            paths: vec![],
            checked_at: 42,
            last_success_at: Some(42),
            found: true,
            files: 267,
            compressed_files: 85,
            skipped: 0,
            io_errors: 0,
            conflicts: 0,
        };
        assert!(duplicate_check(&row));
        assert_eq!(success_time(&row), display_time(Some(42)));
        assert!(recovery(&row).is_empty());
        for language in [
            litetoken::i18n::Language::English,
            litetoken::i18n::Language::SimplifiedChinese,
        ] {
            language.activate();
            for (issue, label, repair) in [
                (
                    SourceSync {
                        found: false,
                        files: 0,
                        io_errors: 1,
                        ..row.clone()
                    },
                    t::unavailable_path(),
                    t::fix_source_path(),
                ),
                (
                    SourceSync {
                        files: 0,
                        ..row.clone()
                    },
                    t::no_logs(),
                    t::fix_source_empty(),
                ),
                (
                    SourceSync {
                        found: false,
                        ..row.clone()
                    },
                    t::unavailable_path(),
                    t::fix_source_path(),
                ),
                (
                    SourceSync {
                        skipped: 2,
                        ..row.clone()
                    },
                    t::some_skipped(),
                    t::fix_source_skipped(),
                ),
                (
                    SourceSync {
                        io_errors: 2,
                        ..row.clone()
                    },
                    t::logs_error(),
                    t::fix_source_read(),
                ),
                (
                    SourceSync {
                        conflicts: 2,
                        ..row.clone()
                    },
                    t::conflicts(),
                    t::fix_source_conflict(),
                ),
            ] {
                assert_eq!(check_status(&issue), label);
                assert_eq!(recovery(&issue), repair);
                assert!(success_time(&issue).is_empty());
            }
        }
        assert_eq!(check_counts(&row), "检查 267 个文件（85 个压缩）");
        row.last_success_at = None;
        assert!(!duplicate_check(&row));
        row.last_success_at = Some(41);
        assert!(!duplicate_check(&row));
        row.last_success_at = Some(42);
        row.skipped = 2;
        assert!(!duplicate_check(&row));
        assert_eq!(
            check_counts(&row),
            "检查 267 个文件（85 个压缩） · 跳过 2 条"
        );
        row.io_errors = 3;
        row.conflicts = 4;
        assert_eq!(
            check_counts(&row),
            "检查 267 个文件（85 个压缩） · 跳过 2 条 · 读取异常 3 项 · 来源冲突 4 条"
        );
        row.files = 0;
        row.found = false;
        assert!(!duplicate_check(&row));
    }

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
