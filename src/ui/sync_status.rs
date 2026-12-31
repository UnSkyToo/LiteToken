use litetoken::i18n::t;
use std::fmt::Write;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};

use super::sync_details::Snapshot;
use super::{
    DateBounds, Report, Surface, SyncStatus,
    slint_main::{ReportAction, ReportHint, SyncFeedback},
    view::{date_text, format_count, join_parts, label_value},
};
use crate::app::{SyncMode, SyncStep, SyncSummary};

fn partial(summary: &SyncSummary, reused: bool) -> bool {
    reused || summary.io_errors != 0 || summary.conflicts != 0 || summary.skipped != 0
}

pub(super) fn settings_problem() -> String {
    format!("{} · {}", t::settings_error(), t::settings_help())
}

// A sync describes the available sources, not the contents of the local
// database. Never replace a non-empty report with a sync diagnostic.
pub(super) fn empty_report(
    surface: &Surface,
    report: Option<&Report>,
    sync: &SyncStatus,
    filtered: bool,
    all_dates: bool,
    reused: bool,
) -> ReportHint {
    use ReportAction as Action;
    if report.is_some_and(|r| r.totals.records > 0) {
        return ReportHint::default();
    }
    let info = |title: &str, detail: &str, action| ReportHint {
        title: title.into(),
        detail: detail.into(),
        action,
        ..Default::default()
    };
    let warning = |title: &str, detail: &str, action| ReportHint {
        warning: true,
        ..info(title, detail, action)
    };
    let working = |title: &str, detail: &str| ReportHint {
        working: true,
        ..info(title, detail, Action::None)
    };
    match sync {
        SyncStatus::IncompatibleDatabase => warning(
            t::incompatible(),
            t::unsupported_help(),
            Action::SyncDetails,
        ),
        SyncStatus::ConfigError => {
            warning(t::settings_error(), t::settings_help(), Action::Sources)
        }
        _ if surface.failed() => warning(t::report_failure(), "", Action::Retry),
        _ if surface.pending() => working(t::reading(), ""),
        SyncStatus::Searching(_) | SyncStatus::Progress { .. } => working(t::search_logs(), ""),
        SyncStatus::Failed => warning(t::sync_failed(), t::sync_kept(), Action::SyncDetails),
        _ if report.is_none() => working(t::reading(), ""),
        SyncStatus::Finished(s) if partial(s, reused) => {
            warning(t::empty_range(), t::source_warning(), Action::SyncDetails)
        }
        _ if filtered => info(t::no_records(), "", Action::ClearFilters),
        SyncStatus::Finished(s) if !s.found => info(t::sources_missing(), "", Action::Sources),
        SyncStatus::Finished(s) if s.files == 0 => info(t::no_logs(), "", Action::Sources),
        _ if !all_dates => info(t::empty_range(), "", Action::AllDates),
        _ => info(t::no_records(), "", Action::SyncDetails),
    }
}

// A failed first check has no previous result to describe. The two
// windows can independently have a retained report or an empty scope.
pub(super) fn failure_title(report: Option<&Report>) -> &'static str {
    if report.is_some_and(|r| r.totals.records > 0) {
        t::sync_stale()
    } else {
        t::sync_failed()
    }
}

pub(super) fn coverage_dates(report: &Report) -> Option<DateBounds> {
    Some((
        Some(report.daily.first()?.date),
        Some(report.daily.last()?.date),
    ))
}

pub(super) fn footer(
    sync: &SyncStatus,
    surface: &Surface,
    report: Option<&Report>,
    reused: bool,
) -> String {
    let mut text = match sync {
        SyncStatus::IncompatibleDatabase => {
            format!("{} · {}", t::incompatible(), t::unsupported_help())
        }
        // Active scan text is delivered separately from report snapshots.
        SyncStatus::Searching(_) | SyncStatus::Progress { .. } => String::new(),
        SyncStatus::Failed => join_parts(failure_title(report), t::sync_kept()),
        SyncStatus::ConfigError => settings_problem(),
        SyncStatus::Finished(summary) => {
            let mut text = Local
                .timestamp_opt(summary.checked_at, 0)
                .single()
                .map_or_else(
                    || t::checked().to_owned(),
                    |time| label_value(t::last_check(), time.format("%m-%d %H:%M")),
                );
            let mut append = |message: &str| {
                text.push_str(" · ");
                text.push_str(message);
            };
            if let Some(done) = summary.completion {
                let label = match done.run.mode {
                    SyncMode::Manual => join_parts(t::manual(), t::full_check()),
                    SyncMode::Automatic if done.run.full => join_parts(t::auto(), t::full_check()),
                    SyncMode::Automatic => t::incremental_sync().to_owned(),
                    SyncMode::Settings => t::full_check().to_owned(),
                };
                let time = elapsed_text(done.ended.saturating_duration_since(done.run.started));
                append(&format!("{label} · {}", t::sync_result(done.changes, time)));
            }
            if summary.io_errors != 0 {
                append(&t::read_errors(summary.io_errors));
            } else if !summary.found {
                append(t::sources_missing());
            } else if summary.files == 0 {
                append(t::no_logs());
            }
            if summary.skipped != 0 {
                append(&t::sync_skipped(summary.skipped));
            } else if reused {
                append(t::some_skipped());
            }
            if summary.conflicts != 0 {
                append(&t::source_conflicts(summary.conflicts));
            }
            if let Some(report) = report {
                if let Some(dates) = coverage_dates(report) {
                    append(&t::data_range(date_text(dates)));
                } else if summary.files > 0 && !surface.failed() && !surface.pending() {
                    append(t::no_records());
                }
                if report.totals.incomplete {
                    append(t::incomplete_counts());
                }
            }
            text
        }
    };
    if surface.failed() && !matches!(sync, SyncStatus::IncompatibleDatabase) {
        text = join_parts(t::database_error(), &text);
    } else if surface.pending() && report.is_none() {
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(t::reading());
    }
    text
}

const AUTO_DELAY: Duration = Duration::from_secs(1);
const RECEIPT: Duration = Duration::from_secs(2);

fn elapsed_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0 => t::under_second().into(),
        1..60 => t::seconds(seconds),
        60..3600 => format!("{}:{:02}", seconds / 60, seconds % 60),
        _ => format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        ),
    }
}

fn reading_label(step: SyncStep, view: &mut SyncFeedback) -> String {
    match step {
        SyncStep::Incremental => t::incremental_sync().into(),
        SyncStep::Verifying => t::full_check().into(),
        SyncStep::Reading {
            source,
            files,
            total,
        } if files > 0 => {
            let mut position = format_count(Some(files));
            if let Some(total) = total.filter(|&n| n >= files) {
                // The active file is still being read. Only completed files
                // contribute to the progress bar.
                view.has_total = total > 1;
                view.progress = (files - 1) as f32 / total as f32;
                let _ = write!(position, " / {}", format_count(Some(total)));
            }
            t::file_index(source.label(), position)
        }
        SyncStep::Reading { source, .. } => t::check_source(source.label()),
        SyncStep::CodexLinks => t::check_codex().into(),
        SyncStep::Rollups => t::rollups().into(),
    }
}

// All time is measured by the worker. The UI can reopen midway, coalesce
// progress messages or miss a tick without inventing time or a completion.
pub(super) fn feedback(
    sync: &SyncStatus,
    now: Instant,
    reused: bool,
) -> (SyncFeedback, Option<Duration>) {
    let mut view = SyncFeedback::default();
    let run = match sync {
        SyncStatus::Searching(run) => {
            view.title = t::search_logs().into();
            run
        }
        SyncStatus::Progress { run, step, changes } => {
            view.title = reading_label(*step, &mut view).into();
            view.detail = t::updated(changes).into();
            run
        }
        SyncStatus::Finished(summary) => {
            let Some(done) = summary.completion else {
                return (view, None);
            };
            let duration = done.ended.saturating_duration_since(done.run.started);
            let age = now.saturating_duration_since(done.ended);
            if age >= RECEIPT || (done.run.mode == SyncMode::Automatic && duration < AUTO_DELAY) {
                return (view, None);
            }
            view.show = true;
            view.title = if partial(summary, reused) {
                t::sync_review()
            } else if !summary.found {
                t::sources_missing()
            } else if summary.files == 0 {
                t::no_logs()
            } else if done.run.full {
                t::full_check()
            } else {
                t::incremental_sync()
            }
            .into();
            view.detail = t::sync_result(done.changes, elapsed_text(duration)).into();
            return (view, Some(RECEIPT - age));
        }
        _ => return (view, None),
    };
    let elapsed = now.saturating_duration_since(run.started);
    view.show = run.mode != SyncMode::Automatic || elapsed >= AUTO_DELAY;
    let time = elapsed_text(elapsed);
    let verifying = run.full
        && !matches!(
            sync,
            SyncStatus::Progress {
                step: SyncStep::Incremental,
                ..
            }
        );
    let kind = if verifying {
        t::full_label()
    } else {
        t::incremental_label()
    };
    view.button = if elapsed < AUTO_DELAY {
        format!("{kind}…").into()
    } else if elapsed.as_secs() >= 3600 {
        t::elapsed(&time).into()
    } else {
        format!("{kind} {time}").into()
    };
    if let Some(previous) = run.previous {
        let mode = if run.mode == SyncMode::Manual {
            t::manual()
        } else {
            t::auto()
        };
        let kind = if run.full {
            t::full_check()
        } else {
            t::incremental_sync()
        };
        view.hint = t::last_duration(mode, kind, elapsed_text(previous)).into();
    }
    let mut description = view.title.to_string();
    if !view.detail.is_empty() {
        let _ = write!(description, " · {}", view.detail);
    }
    description.push_str(" · ");
    description.push_str(&t::elapsed(time));
    if !view.hint.is_empty() {
        let _ = write!(description, " · {}", view.hint);
    }
    view.description = description.into();
    let next = Duration::from_millis(1000 - u64::from(elapsed.subsec_millis()));
    (view, Some(next))
}

// Keep a check timestamp separate from a warning or a failed local report read.
pub(super) fn check_caption(sync: &SyncStatus) -> String {
    if let SyncStatus::Finished(summary) = sync
        && let Some(time) = Local.timestamp_opt(summary.checked_at, 0).single()
    {
        return t::checked_time(time.format("%H:%M"));
    }
    match sync {
        SyncStatus::Failed | SyncStatus::ConfigError | SyncStatus::IncompatibleDatabase => {
            t::sync_failed()
        }
        _ if sync.busy() => t::syncing(),
        _ => t::checked(),
    }
    .to_owned()
}

pub(super) fn warning(ui: &super::Ui, report: Option<&Report>, snapshot: &Snapshot) -> String {
    if matches!(ui.sync, SyncStatus::Failed) && report.is_some_and(|r| r.totals.records > 0) {
        return t::sync_stale().to_owned();
    }
    warning_text(
        &ui.sync,
        || {
            crate::domain::Source::ALL
                .into_iter()
                .enumerate()
                .filter(|(i, _)| snapshot.has_warning(*i))
                .map(|(_, source)| source.label())
                .collect::<Vec<_>>()
                .join(", ")
        },
        snapshot.reused_in_summary,
    )
}

// Only consult individual sources if the last check reported a problem.
fn warning_text(
    sync: &SyncStatus,
    affected_sources: impl FnOnce() -> String,
    reused: bool,
) -> String {
    match sync {
        SyncStatus::Failed => t::sync_kept().into(),
        SyncStatus::ConfigError => t::settings_error().into(),
        SyncStatus::IncompatibleDatabase => t::incompatible().into(),
        SyncStatus::Finished(s) if partial(s, reused) => {
            let names = affected_sources();
            let label = if !names.is_empty() {
                &names
            } else if s.io_errors > 0 {
                t::logs_error()
            } else if s.conflicts > 0 {
                t::conflicts()
            } else {
                t::some_skipped()
            };
            join_parts(label, t::source_warning())
        }
        SyncStatus::Finished(s) if !s.found => t::sources_missing().into(),
        SyncStatus::Finished(s) if s.files == 0 => t::no_logs().into(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{SyncCompletion, SyncRun};
    use crate::domain::Source;

    #[test]
    fn empty_state_uses_the_report_before_diagnosing_the_source() {
        use crate::ui::ReportLoad;

        let mut surface = Surface::default();
        let mut report = Report::default();
        let missing = SyncStatus::Finished(SyncSummary::default());
        let healthy = SyncStatus::Finished(SyncSummary {
            found: true,
            files: 1,
            ..Default::default()
        });
        let scan = SyncStatus::Searching(SyncRun {
            mode: SyncMode::Automatic,
            full: false,
            started: Instant::now(),
            previous: None,
        });
        assert!(empty_report(&surface, None, &healthy, false, false, false).working);
        assert!(empty_report(&surface, Some(&report), &scan, false, false, false).working);
        for (status, filtered, all, expected) in [
            (&missing, false, false, ReportAction::Sources),
            (&healthy, false, false, ReportAction::AllDates),
            (&healthy, false, true, ReportAction::SyncDetails),
            (&healthy, true, false, ReportAction::ClearFilters),
            (&SyncStatus::ConfigError, false, true, ReportAction::Sources),
            (&SyncStatus::Failed, false, true, ReportAction::SyncDetails),
        ] {
            let hint = empty_report(&surface, Some(&report), status, filtered, all, false);
            assert_eq!(hint.action, expected);
            assert!(!hint.working && !hint.title.is_empty());
        }
        surface.load = ReportLoad::Failed;
        let failure = empty_report(&surface, None, &healthy, false, false, false);
        assert!(failure.warning && failure.action == ReportAction::Retry);
        report.totals.records = 1;
        report.totals.total = Some(0);
        report.totals.estimated_usd = Some(0);
        for status in [&missing, &scan, &SyncStatus::Failed] {
            assert!(
                empty_report(&surface, Some(&report), status, false, false, false)
                    .title
                    .is_empty()
            );
        }
    }

    #[test]
    fn bilingual_file_positions_keep_the_active_file_out_of_the_completed_count() {
        use litetoken::i18n::Language;
        for (language, with_total, without_total) in [
            (
                Language::SimplifiedChinese,
                "Codex CLI · 文件 3 / 1,240",
                "Codex CLI · 文件 3",
            ),
            (
                Language::English,
                "Codex CLI · File 3 / 1,240",
                "Codex CLI · File 3",
            ),
        ] {
            language.activate();
            for (total, expected) in [
                (Some(1240), with_total),
                (None, without_total),
                (Some(2), without_total),
            ] {
                let mut view = SyncFeedback::default();
                let step = SyncStep::Reading {
                    source: Source::Codex,
                    files: 3,
                    total,
                };
                assert_eq!(reading_label(step, &mut view), expected);
                assert_eq!(view.has_total, total == Some(1240));
                assert_eq!(
                    view.progress,
                    if view.has_total { 2.0 / 1240.0 } else { 0.0 }
                );
            }
        }
        Language::SimplifiedChinese.activate();
    }

    #[test]
    fn only_completed_files_fill_the_track_and_elapsed_uses_worker_time() {
        let started = Instant::now();
        let run = SyncRun {
            mode: SyncMode::Manual,
            full: true,
            started,
            previous: Some(Duration::from_secs(7)),
        };
        let searching = SyncStatus::Searching(run);
        assert!(searching.busy());
        assert!(feedback(&searching, started, false).0.show);
        let active = |files, total| SyncStatus::Progress {
            run,
            changes: 15,
            step: SyncStep::Reading {
                source: Source::Codex,
                files,
                total,
            },
        };
        let (view, delay) = feedback(
            &active(4, Some(4)),
            started + Duration::from_millis(4850),
            false,
        );
        assert_eq!(view.button, "全量 4 秒");
        assert_eq!(view.hint, "上次手动全量校验 7 秒");
        assert_eq!(view.detail, "已更新 15 条");
        assert_eq!(delay, Some(Duration::from_millis(150)));
        assert!(view.has_total);
        assert_eq!(view.progress, 0.75);
        assert!(!feedback(&active(1, None), started, false).0.has_total);
        assert!(!feedback(&active(1, Some(1)), started, false).0.has_total);
        assert_eq!(
            feedback(&active(1, None), started + Duration::from_secs(78), false)
                .0
                .button,
            "全量 1:18"
        );
        assert_eq!(elapsed_text(Duration::from_secs(3711)), "1:01:51");
        let auto = SyncStatus::Searching(SyncRun {
            mode: SyncMode::Automatic,
            full: false,
            ..run
        });
        assert!(
            !feedback(&auto, started + Duration::from_millis(999), false)
                .0
                .show
        );
        let shown = feedback(&auto, started + AUTO_DELAY, false).0;
        assert!(shown.show && shown.hint.contains("自动"));
        assert!(feedback(&SyncStatus::Failed, started, false).1.is_none());
    }

    #[test]
    fn fast_auto_and_restored_results_are_quiet_and_receipts_expire() {
        let started = Instant::now();
        let result = |mode, duration, errors| {
            SyncStatus::Finished(SyncSummary {
                completion: Some(SyncCompletion {
                    run: SyncRun {
                        mode,
                        full: mode != SyncMode::Automatic,
                        started,
                        previous: None,
                    },
                    ended: started + duration,
                    changes: 2,
                }),
                io_errors: errors,
                found: true,
                files: 1,
                ..Default::default()
            })
        };
        let fast = Duration::from_millis(100);
        let now = started + fast;
        for quiet in [
            result(SyncMode::Automatic, fast, 0),
            SyncStatus::Finished(SyncSummary::default()),
        ] {
            let (view, delay) = feedback(&quiet, now, false);
            assert!(!view.show && delay.is_none());
        }
        let finished = result(SyncMode::Manual, fast, 0);
        let (view, delay) = feedback(&finished, now, false);
        assert!(
            view.show && view.detail.contains("更新 2 条") && view.detail.contains("不足 1 秒")
        );
        assert_eq!(delay, Some(RECEIPT));
        assert!(
            footer(&finished, &Surface::default(), None, false)
                .contains("手动 · 全量校验 · 更新 2 条 · 不足 1 秒")
        );
        let (view, delay) = feedback(&finished, now + RECEIPT, false);
        assert!(!view.show && delay.is_none());
        let warning = result(SyncMode::Automatic, AUTO_DELAY, 1);
        assert!(
            feedback(&warning, started + AUTO_DELAY, false)
                .0
                .title
                .contains("需检查")
        );
        for language in [
            litetoken::i18n::Language::English,
            litetoken::i18n::Language::SimplifiedChinese,
        ] {
            language.activate();
            for mode in [SyncMode::Manual, SyncMode::Automatic] {
                let finished = result(mode, AUTO_DELAY, 0);
                let at = started + AUTO_DELAY;
                assert_eq!(feedback(&finished, at, true).0.title, t::sync_review());
                assert_ne!(feedback(&finished, at, false).0.title, t::sync_review());
                let text = footer(&finished, &Surface::default(), None, true);
                assert!(text.contains(t::some_skipped()));
                assert!(!text.contains(&t::sync_skipped(0)));
                let warning = warning_text(&finished, || Source::Codex.label().into(), true);
                assert!(
                    warning.contains(Source::Codex.label())
                        && warning.contains(t::source_warning())
                );
                let hint = empty_report(
                    &Surface::default(),
                    Some(&Report::default()),
                    &finished,
                    false,
                    true,
                    true,
                );
                assert!(hint.warning && hint.action == ReportAction::SyncDetails);
            }
            for quiet in [
                result(SyncMode::Automatic, fast, 0),
                SyncStatus::Finished(Default::default()),
            ] {
                let (view, delay) = feedback(&quiet, now, true);
                assert!(!view.show && delay.is_none());
            }
        }
    }

    #[test]
    fn sync_failures_remain_visible_through_report_reload_and_database_failure() {
        let mut surface = Surface {
            load: crate::ui::ReportLoad::Pending(1),
            ..Surface::default()
        };
        let failed = SyncStatus::Failed;
        assert!(!failed.busy());
        assert!(footer(&failed, &surface, None, false).contains("同步失败"));
        assert_eq!(check_caption(&failed), "同步失败");
        assert!(empty_report(&surface, None, &failed, false, false, false).working);
        assert_eq!(warning_text(&failed, String::new, false), t::sync_kept());
        surface.load = crate::ui::ReportLoad::Failed;
        let text = footer(&failed, &surface, None, false);
        assert!(text.contains("同步失败") && text.contains("用量库读取失败"));
        let hint = empty_report(&surface, None, &failed, false, false, false);
        assert_eq!(hint.title, t::report_failure());
        assert_eq!(hint.action, ReportAction::Retry);
        assert_eq!(check_caption(&failed), "同步失败");
    }

    #[test]
    fn bilingual_help_keeps_recovery_steps_and_separates_elapsed_from_history() {
        use crate::app::SyncReceipt;
        use litetoken::i18n::Language;
        let surface = Surface::default();
        for (language, seconds, decimal, preserved, saved, old_result) in [
            (
                Language::SimplifiedChinese,
                "3 秒",
                "3.2 秒",
                "原库已保留",
                "重新保存",
                "上次结果",
            ),
            (
                Language::English,
                "3 s",
                "3.2 s",
                "Original kept",
                "save again",
                "previous results",
            ),
        ] {
            language.activate();
            assert_eq!(elapsed_text(Duration::from_millis(3200)), seconds);
            let history = super::super::sync_details::receipt(Some(SyncReceipt {
                completed_at: 60,
                elapsed_ms: 3200,
            }));
            assert!(history.ends_with(decimal));
            let message = |state| footer(&state, &surface, None, false);
            let db = message(SyncStatus::IncompatibleDatabase);
            assert!(db.contains(preserved) && db.contains(t::incompatible()));
            let config = message(SyncStatus::ConfigError);
            assert!(config.contains(saved) && config.contains(t::settings_error()));
            let first = message(SyncStatus::Failed);
            assert!(first.contains(t::sync_kept()) && !first.contains(old_result));
            let mut report = Report::default();
            assert_eq!(failure_title(Some(&report)), t::sync_failed());
            report.totals.records = 1;
            let retained = footer(&SyncStatus::Failed, &surface, Some(&report), false);
            assert!(retained.contains(t::sync_kept()) && retained.contains(old_result));
        }
        Language::SimplifiedChinese.activate();
    }

    #[test]
    fn diagnostics_come_from_counts() {
        let surface = Surface::default();
        let status = SyncStatus::Finished(SyncSummary {
            checked_at: 100,
            completion: None,
            found: true,
            files: 2,
            skipped: 4,
            io_errors: 3,
            conflicts: 2,
        });
        let text = footer(&status, &surface, None, false);
        assert!(text.contains("读取异常 3") && text.contains("跳过 4 条"));
        assert!(warning_text(&status, String::new, false).contains("日志读取异常"));
        let warning = warning_text(&status, || "Codex CLI".into(), false);
        assert!(warning.contains("Codex CLI") && warning.contains(t::source_warning()));
        assert!(text.contains("来源冲突 2 条"));
        let incompatible = SyncStatus::IncompatibleDatabase;
        assert!(footer(&incompatible, &surface, None, false).contains("匹配的 LiteToken 版本"));
        assert!(warning_text(&incompatible, String::new, false).contains("用量库格式不兼容"));
    }
}
