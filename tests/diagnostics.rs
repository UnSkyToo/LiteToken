#![cfg(feature = "diagnostics")]

use litetoken::{app::ReportTarget, diagnostics};
use std::fs;
use std::time::Instant;

// A separate test process gives the application singleton a single owner.
#[test]
fn worker_flushes_on_exit_without_touching_usage_or_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("diagnostics");
    let session = diagnostics::start(tmp.path()).unwrap();
    diagnostics::window(ReportTarget::Main, true);
    diagnostics::ui(diagnostics::UiActivity::Overview, Instant::now(), Some(1));
    diagnostics::window(ReportTarget::Main, false);
    diagnostics::cache_released();
    drop(session);
    assert!(!diagnostics::active());
    assert!(!folder.join(".running").exists());
    let mut events = Vec::new();
    for file in fs::read_dir(&folder).unwrap() {
        let path = file.unwrap().path();
        assert_eq!(path.extension().unwrap(), "jsonl");
        for line in fs::read_to_string(path).unwrap().lines() {
            events.push(serde_json::from_str::<serde_json::Value>(line).unwrap());
        }
    }
    for event in [
        "start",
        "window",
        "resource",
        "ui",
        "cache_released",
        "exit",
    ] {
        assert!(
            events.iter().any(|e| e["event"] == event),
            "missing {event}"
        );
    }
    let marker = fs::read(tmp.path().join("diagnostics-trial.json")).unwrap();
    let marker: serde_json::Value = serde_json::from_slice(&marker).unwrap();
    assert_eq!(
        marker["expires_at_ms"].as_u64().unwrap() - marker["started_at_ms"].as_u64().unwrap(),
        14 * 86400 * 1000
    );
    for file in ["settings.json", "sync-state.json", "litetoken.sqlite3"] {
        assert!(!tmp.path().join(file).exists());
    }
    #[cfg(windows)]
    {
        let sample = &events.iter().find(|e| e["event"] == "resource").unwrap()["sample"];
        for field in ["working_bytes", "private_bytes", "threads", "handles"] {
            assert!(sample[field].as_u64().is_some_and(|v| v > 0), "{field}");
        }
    }
}
