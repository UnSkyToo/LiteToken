mod database;
mod refresh;
mod reports;
mod scheduling;
mod settings;

use super::settings::{
    PREFERENCES_NAME, Preferences, SYNC_STATE_NAME, save_json, save_preferences,
};
use super::*;
use crate::collect::{SourceStats, SyncStats};
use crate::domain::{Cursor, Tokens, UsageEvent};
use crate::store::{ReportReader, Store};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Instant;

// Empty paths would trigger discovery in the user's home directory.
fn offline_paths(path: impl AsRef<Path>) -> SourcePaths {
    let absent = path.as_ref().display().to_string();
    SourcePaths {
        claude: absent.clone(),
        codex: absent.clone(),
        opencode: absent.clone(),
        gemini: absent.clone(),
        antigravity: absent,
    }
}

fn save_paths(root: &Path, paths: SourcePaths) {
    save_preferences(
        root,
        &Preferences {
            paths,
            ..Preferences::default()
        },
    )
    .unwrap();
}

fn save_claude_log(root: &Path, log: &Path) {
    save_paths(
        root,
        SourcePaths {
            claude: log.display().to_string(),
            ..offline_paths(root.join("missing"))
        },
    );
}

pub(super) fn event(source: Source, key: &str, total: u64) -> UsageEvent {
    UsageEvent {
        source,
        key: key.into(),
        timestamp: 1_767_225_600,
        model: Some("synthetic".into()),
        tokens: Tokens {
            total: Some(total),
            ..Tokens::default()
        },
        recorded_cost: None,
        revision: None,
    }
}

fn await_report(backend: &Backend, expected_id: u64, expected_query: &Query) -> Box<Report> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("report should arrive while the writer is blocked")
        {
            Update::Report {
                request_id,
                query,
                report,
                ..
            } => {
                assert_eq!(request_id, expected_id);
                assert_eq!(&query, expected_query);
                return report;
            }
            Update::ReportError { .. } => panic!("report failed"),
            Update::Sync(SyncStatus::Finished(_)) => panic!("sync finished before the report"),
            _ => {}
        }
    }
}

fn assert_both_reports(backend: &Backend, expected: [(u64, &Query, u64); 2]) {
    // A tiny main report can complete before the tray request is submitted.
    let mut remaining = Vec::from(expected);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !remaining.is_empty() {
        match backend
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            Update::Report {
                request_id,
                query,
                report,
                ..
            } => {
                let index = remaining
                    .iter()
                    .position(|(id, _, _)| *id == request_id)
                    .unwrap();
                let (_, expected_query, total) = remaining.remove(index);
                assert_eq!(&query, expected_query);
                assert_eq!(report.totals.total, Some(total));
            }
            Update::Sync(SyncStatus::Progress { .. }) => {}
            _ => panic!("report expected"),
        }
    }
}

fn synthetic_backend(interval: Duration) -> (tempfile::TempDir, Backend) {
    let directory = tempfile::tempdir().unwrap();
    save_claude_log(directory.path(), &directory.path().join("合成 日志.jsonl"));
    let backend = Backend::open_in(directory.path().to_owned(), interval).unwrap();
    (directory, backend)
}

// Pause one worker after each publication. Dropping the sender lets it run
// freely again. Other workers keep their own wakeups.
fn step_worker(backend: &Backend, name: &'static str) -> Sender<()> {
    let (step, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    backend.set_waker(move || {
        if thread::current().name() == Some(name) {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
        }
    });
    step
}

#[track_caller]
fn assert_no_update(backend: &Backend) {
    assert!(matches!(
        backend.updates.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
}

fn receive(backend: &Backend) -> Update {
    backend
        .updates
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
}

fn receive_labels(backend: &Backend, id: u64, expected: crate::domain::ReportVersion) -> Labels {
    let Update::Labels {
        request_id,
        version,
        labels,
        ..
    } = receive(backend)
    else {
        panic!("missing second-stage labels")
    };
    assert_eq!((request_id, version), (id, expected));
    labels
}

fn finish_sync(backend: &Backend, step: Option<&Sender<()>>) -> SyncSummary {
    loop {
        match receive(backend) {
            Update::Sync(SyncStatus::Finished(summary)) => return summary,
            Update::Sync(SyncStatus::Searching(_) | SyncStatus::Progress { .. }) => {
                if let Some(step) = step {
                    step.send(()).unwrap();
                }
            }
            _ => panic!("expected a successful sync"),
        }
    }
}
