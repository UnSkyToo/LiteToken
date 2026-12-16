use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use chrono::Local;
use serde::{Deserialize, Serialize};

use super::{SyncStatus, SyncSummary};
use crate::collect::SyncStats;
use crate::domain::{ReviewExemption, Source, SourcePaths};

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
    #[serde(default)]
    pub conflicts: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Preferences {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) analysis_names: BTreeMap<String, String>,
    pub(super) paths: SourcePaths,
    pub(super) theme: Theme,
    pub(super) codex_review_luna: bool,
    // Preserve date confirmations saved by older versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) review_exemption: Option<ReviewExemption>,
}

#[derive(Default)]
pub(super) struct SettingsState {
    pub(super) preferences: Preferences,
    pub(super) sync: SyncState,
    pub(super) config_error: bool,
    pub(super) paths_generation: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct SyncState {
    #[serde(skip)]
    legacy_status: Option<String>,
    configured_paths: SourcePaths,
    pub(super) source_sync: BTreeMap<String, SourceSync>,
}

impl SyncState {
    pub(super) fn restored_status(&self) -> Option<SyncStatus> {
        // Legacy settings may contain valid diagnostics for only some sources.
        // Never infer counts or dates by parsing a localized status line.
        if let Some(checked_at) = self.source_sync.values().map(|row| row.checked_at).max() {
            return Some(SyncStatus::Finished(self.summary(checked_at)));
        }
        self.legacy_status.clone().map(SyncStatus::Legacy)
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
        if self.configured_paths != *paths {
            self.legacy_status = None;
        }
        for source in Source::ALL {
            if self.configured_paths.get(source) != paths.get(source) {
                self.source_sync.remove(source.id());
            }
        }
        self.configured_paths = paths.clone();
    }

    pub(super) fn record_sync(&mut self, checked: i64, stats: SyncStats) -> SyncSummary {
        self.legacy_status = None;
        for (source, stats) in Source::ALL.into_iter().zip(stats) {
            let last_success_at = if stats.files != 0 && stats.io_errors == 0 {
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
    let bytes = match fs::read(directory.join(SYNC_STATE_NAME)) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::read(directory.join(PREFERENCES_NAME))
        }
        Err(error) => Err(error),
    };
    let value: serde_json::Value = bytes
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut state = SyncState {
        legacy_status: value["status"].as_str().map(str::to_owned),
        configured_paths: serde_json::from_value(value["configured_paths"].clone())
            .unwrap_or_else(|_| paths.clone()),
        source_sync: Source::ALL
            .into_iter()
            .filter_map(|source| {
                serde_json::from_value(value["source_sync"][source.id()].clone())
                    .ok()
                    .map(|state| (source.id().to_owned(), state))
            })
            .collect(),
    };
    state.apply_paths(paths);
    state
}

pub(super) fn save_json(directory: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let pending = directory.join(format!("{name}.tmp"));
    fs::write(&pending, serde_json::to_vec(value)?)?;
    fs::rename(pending, directory.join(name))
}
