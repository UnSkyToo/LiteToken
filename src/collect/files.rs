//! Physical discovery and path keys. Traversal order feeds the rollout catalog.
use super::SourceStats;
use crate::{domain::Source, ingestion::hash_bytes};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub(super) fn roots(source: Source, path: &str) -> Vec<PathBuf> {
    let configured = path.trim();
    let home = if configured.is_empty() {
        let (variable, fallback) = match source {
            Source::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
            Source::Codex => ("CODEX_HOME", ".codex"),
            _ => return Vec::new(),
        };
        env::var_os(variable)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("USERPROFILE").map(|value| PathBuf::from(value).join(fallback)))
    } else {
        Some(PathBuf::from(configured))
    };
    let Some(home) = home else {
        return Vec::new();
    };
    let defaults: &[&str] = match source {
        Source::Claude => &["projects"],
        Source::Codex => &["sessions", "archived_sessions"],
        _ => return Vec::new(),
    };
    let candidate_roots: Vec<_> = defaults.iter().map(|name| home.join(name)).collect();
    if configured.is_empty() || candidate_roots.iter().any(|path| path.is_dir()) {
        candidate_roots
    } else {
        vec![home]
    }
}

pub(super) fn metadata(path: &Path, stats: &mut SourceStats) -> Option<fs::Metadata> {
    match fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            stats.io_errors += 1;
            None
        }
    }
}

pub(super) fn visit_directory(
    path: &Path,
    stats: &mut SourceStats,
    discover: &mut impl FnMut(PathBuf, &mut SourceStats) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let Ok(entries) = fs::read_dir(path) else {
        stats.io_errors += 1;
        return Ok(());
    };
    let mut folders = vec![entries];
    while let Some(entries) = folders.last_mut() {
        let Some(entry) = entries.next() else {
            folders.pop();
            continue;
        };
        let Ok(entry) = entry else {
            stats.io_errors += 1;
            continue;
        };
        match entry.file_type() {
            Ok(kind) if kind.is_file() => {
                discover(entry.path(), stats)?;
            }
            Ok(kind) if kind.is_dir() && folders.len() < 64 => {
                match entry.metadata() {
                    Ok(metadata) if is_reparse_point(&metadata) => continue,
                    Ok(_) => {}
                    Err(_) => {
                        stats.io_errors += 1;
                        continue;
                    }
                }
                match fs::read_dir(entry.path()) {
                    Ok(children) => folders.push(children),
                    Err(_) => stats.io_errors += 1,
                }
            }
            Ok(kind) if kind.is_dir() => stats.io_errors += 1,
            Ok(_) => {}
            Err(_) => stats.io_errors += 1,
        }
    }
    Ok(())
}

pub(super) fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions, which can form directory cycles.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RolloutKind {
    Plain,
    Compressed,
}

pub(super) fn rollout_kind(source: Source, path: &Path) -> Option<RolloutKind> {
    let extension = path.extension()?;
    let (kind, plain_name) = if extension.eq_ignore_ascii_case("jsonl") {
        (RolloutKind::Plain, path.file_name()?)
    } else if source == Source::Codex && extension.eq_ignore_ascii_case("zst") {
        let name = path.file_stem()?;
        if !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            return None;
        }
        (RolloutKind::Compressed, name)
    } else {
        return None;
    };
    (source != Source::Codex
        || !(plain_name.eq_ignore_ascii_case("history.jsonl")
            || plain_name.eq_ignore_ascii_case("session_index.jsonl")))
    .then_some(kind)
}

pub(super) fn rollout_name(path: &Path, kind: RolloutKind) -> std::ffi::OsString {
    let name = match kind {
        RolloutKind::Plain => path.file_name(),
        RolloutKind::Compressed => path.file_stem(),
    };
    let name = name.unwrap_or_default();
    if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

pub(super) fn file_key(source: Source, path: &Path) -> String {
    let canonical = if matches!(source, Source::Claude | Source::Codex) {
        fs::canonicalize(path).ok()
    } else {
        None
    };
    path_key(source, canonical.as_deref().unwrap_or(path))
}

fn path_key(source: Source, path: &Path) -> String {
    format!(
        "{}:{:016x}",
        source.id(),
        hash_bytes(path.as_os_str().as_encoded_bytes())
    )
}
