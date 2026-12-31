use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::Local;
use serde::{Deserialize, Serialize};

use super::{SyncMode, SyncStatus, SyncSummary};
use crate::collect::SyncStats;
use crate::domain::{Source, SourcePaths};
use crate::i18n::Language;
use std::time::Duration;

pub(super) const PREFERENCES_NAME: &str = "settings.json";
pub(super) const SYNC_STATE_NAME: &str = "sync-state.json";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    WarmIndigo,
    ClassicTeal,
    #[default]
    #[serde(other)]
    NeutralBlue,
}

impl Theme {
    pub const fn index(self) -> i32 {
        match self {
            Self::NeutralBlue => 0,
            Self::WarmIndigo => 1,
            Self::ClassicTeal => 2,
        }
    }

    pub const fn from_index(index: i32) -> Self {
        match index {
            1 => Self::WarmIndigo,
            2 => Self::ClassicTeal,
            _ => Self::NeutralBlue,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourceSync {
    pub paths: Vec<String>,
    pub checked_at: i64,
    pub last_success_at: Option<i64>,
    pub found: bool,
    pub files: u64,
    pub compressed_files: u64,
    pub skipped: u64,
    pub io_errors: u64,
    pub conflicts: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Preferences {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) analysis_names: BTreeMap<String, String>,
    pub(super) paths: SourcePaths,
    pub(super) theme: Theme,
    pub(super) language: Language,
    pub(super) codex_review_luna: bool,
}

#[derive(Default)]
pub(super) struct SettingsState {
    pub(super) sync_issue: Option<(u64, super::sync::SyncIssue)>,
    pub(super) preferences: Preferences,
    pub(super) sync: SyncState,
    pub(super) config_error: bool,
    pub(super) paths_generation: u64,
    pub(super) paths_cancelled: Arc<Mutex<bool>>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct SyncState {
    pub(super) database_id: Option<i64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) unverified_full: bool,
    configured_paths: SourcePaths,
    last_manual_ms: Option<u64>,
    last_automatic_ms: Option<u64>,
    pub(super) history: SyncHistory,
    pub(super) codex_recovery: Option<String>,
    pub(super) source_sync: BTreeMap<String, SourceSync>,
    // Per-source evidence is separate from this pass's public skip counts.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) reused_skips: BTreeSet<String>,
    #[serde(skip)]
    pub(super) ended: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct SyncReceipt {
    pub completed_at: i64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct SyncHistory {
    pub incremental: Option<SyncReceipt>,
    pub full: Option<SyncReceipt>,
}

impl SyncHistory {
    pub fn next_full(&self) -> Option<i64> {
        self.full?.completed_at.checked_add(24 * 60 * 60)
    }

    // UTC seconds survive restarts, sleep and local calendar changes.
    // A future receipt after a clock adjustment must not suppress checks.
    pub(super) fn until_full(&self, now: i64) -> Duration {
        match (self.full, self.next_full()) {
            (Some(last), Some(next)) if last.completed_at <= now && now < next => {
                Duration::from_secs((next - now) as u64)
            }
            _ => Duration::ZERO,
        }
    }
}

impl SyncState {
    pub(super) fn bind_database(&mut self, database_id: i64) -> bool {
        let changed = self.database_id != Some(database_id);
        if self.database_id.is_some_and(|id| id != database_id) {
            *self = Self {
                configured_paths: std::mem::take(&mut self.configured_paths),
                ..Default::default()
            };
        } else if self.database_id.is_none() {
            // Old history remains useful for display. Even after a failed
            // first check and restart, it cannot postpone verification.
            self.unverified_full = self.history.full.is_some();
            self.codex_recovery = None;
        }
        self.database_id = Some(database_id);
        changed
    }

    pub(super) fn until_full(&self, now: i64) -> Duration {
        if self.unverified_full {
            Duration::ZERO
        } else {
            self.history.until_full(now)
        }
    }

    pub(super) fn previous_duration(&self, mode: SyncMode) -> Option<Duration> {
        match mode {
            SyncMode::Automatic => self.last_automatic_ms,
            SyncMode::Manual => self.last_manual_ms,
            SyncMode::Settings => None,
        }
        .map(Duration::from_millis)
    }

    pub(super) fn record_duration(&mut self, mode: SyncMode, duration: Duration) {
        let ms = Some(duration.as_millis() as u64);
        match mode {
            SyncMode::Automatic => self.last_automatic_ms = ms,
            SyncMode::Manual => self.last_manual_ms = ms,
            SyncMode::Settings => {}
        }
    }

    pub(super) fn restored_status(&self) -> Option<SyncStatus> {
        self.source_sync
            .values()
            .map(|row| row.checked_at)
            .max()
            .map(|checked_at| SyncStatus::Finished(self.summary(checked_at)))
    }

    fn summary(&self, checked_at: i64) -> SyncSummary {
        let mut summary = SyncSummary {
            checked_at,
            ..SyncSummary::default()
        };
        for row in self
            .source_sync
            .values()
            .filter(|row| row.checked_at == checked_at)
        {
            summary.found |= row.found;
            summary.files = summary.files.saturating_add(row.files);
            summary.skipped = summary.skipped.saturating_add(row.skipped);
            summary.io_errors = summary.io_errors.saturating_add(row.io_errors);
            summary.conflicts = summary.conflicts.saturating_add(row.conflicts);
        }
        summary
    }

    pub(super) fn apply_paths(&mut self, paths: &SourcePaths) {
        for source in Source::ALL {
            if self.configured_paths.get(source) != paths.get(source) {
                self.source_sync.remove(source.id());
                self.reused_skips.remove(source.id());
                self.last_manual_ms = None;
                self.last_automatic_ms = None;
                self.history = SyncHistory::default();
                self.unverified_full = false;
                self.codex_recovery = None;
            }
        }
        self.configured_paths = paths.clone();
    }

    pub(super) fn record_sync(&mut self, checked: i64, stats: SyncStats) -> SyncSummary {
        self.reused_skips.clear();
        for (source, stats) in Source::ALL.into_iter().zip(stats) {
            if stats.reused_skips {
                self.reused_skips.insert(source.id().to_owned());
            }
            let last_success_at = if stats.files != 0 && stats.clean() {
                Some(checked)
            } else {
                self.source_sync
                    .get(source.id())
                    .filter(|previous| previous.paths == stats.paths)
                    .and_then(|previous| previous.last_success_at)
            };
            self.source_sync.insert(
                source.id().to_owned(),
                SourceSync {
                    paths: stats.paths,
                    checked_at: checked,
                    last_success_at,
                    found: stats.found,
                    files: stats.files,
                    compressed_files: stats.compressed_files,
                    skipped: stats.skipped,
                    io_errors: stats.io_errors,
                    conflicts: stats.conflicts,
                },
            );
        }
        self.summary(checked)
    }
}

pub(super) fn backup_settings(directory: &Path) -> io::Result<()> {
    let source = directory.join(PREFERENCES_NAME);
    match fs::read(source) {
        Ok(bytes) => {
            let stamp = Local::now().timestamp_nanos_opt().unwrap_or_default();
            let backup = directory.join(format!("settings.unreadable-{stamp}.json"));
            fs::File::create_new(backup)?.write_all(&bytes)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    Ok(())
}

pub(super) fn load_preferences(directory: &Path) -> (Preferences, bool) {
    match fs::read(directory.join(PREFERENCES_NAME)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(preferences) => (preferences, false),
            Err(_) => (Preferences::default(), true),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Preferences::default(), false),
        Err(_) => (Preferences::default(), true),
    }
}

pub(super) fn save_preferences(directory: &Path, preferences: &Preferences) -> io::Result<()> {
    save_json(directory, PREFERENCES_NAME, preferences)
}

pub(super) fn load_sync_state(directory: &Path, paths: &SourcePaths) -> SyncState {
    #[derive(Deserialize)]
    struct Saved {
        database_id: Option<i64>,
        #[serde(default)]
        unverified_full: bool,
        configured_paths: SourcePaths,
        last_manual_ms: Option<u64>,
        last_automatic_ms: Option<u64>,
        #[serde(default)]
        history: SyncHistory,
        codex_recovery: Option<String>,
        source_sync: BTreeMap<String, serde_json::Value>,
        reused_skips: Option<serde_json::Value>,
    }
    let Some(saved) = fs::read(directory.join(SYNC_STATE_NAME))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
    else {
        return SyncState {
            configured_paths: paths.clone(),
            ..Default::default()
        };
    };
    let mut state = SyncState {
        database_id: saved.database_id,
        unverified_full: saved.unverified_full,
        configured_paths: saved.configured_paths,
        last_manual_ms: saved.last_manual_ms,
        last_automatic_ms: saved.last_automatic_ms,
        history: saved.history,
        codex_recovery: saved.codex_recovery,
        ended: None,
        reused_skips: BTreeSet::new(),
        source_sync: Source::ALL
            .into_iter()
            .filter_map(|source| {
                serde_json::from_value(saved.source_sync.get(source.id())?.clone())
                    .ok()
                    .map(|state| (source.id().to_owned(), state))
            })
            .collect(),
    };
    if let Some(serde_json::Value::Array(sources)) = saved.reused_skips {
        for source in sources.iter().filter_map(serde_json::Value::as_str) {
            if state.source_sync.contains_key(source) {
                state.reused_skips.insert(source.to_owned());
            }
        }
    }
    state.apply_paths(paths);
    state
}

pub(super) fn save_json(directory: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    stage_json(directory, name, value)?()
}

pub(super) fn stage_json(
    directory: &Path,
    name: &str,
    value: &impl Serialize,
) -> io::Result<impl FnOnce() -> io::Result<()>> {
    let pending = directory.join(format!("{name}.tmp"));
    fs::write(&pending, serde_json::to_vec(value)?)?;
    let destination = directory.join(name);
    Ok(move || fs::rename(pending, destination))
}
