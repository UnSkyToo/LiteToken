use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    MAX_MESSAGE_BYTES, SourceStats, databases, is_json, json_data, message_root, open_database,
    roots, table, visit_directory,
};
use crate::domain::{Source, fingerprint};

// Parse optional metadata independently of counts. A duplicate path or
// malformed cwd disqualifies just that location. V1's root is a worktree,
// while V2 has no corresponding cwd on assistant or compaction messages.
pub(super) fn cwd(data: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Body<'a> {
        #[serde(borrow)]
        path: Option<&'a RawValue>,
        #[serde(borrow)]
        message: Option<&'a RawValue>,
    }
    let outer: Body<'_> = serde_json::from_slice(data).ok()?;
    let body = match outer.message {
        Some(inner) => serde_json::from_str::<Body<'_>>(inner.get()).ok()?,
        None => outer,
    };
    crate::adapters::directory_path(body.path?.get())
}

/// A current directory can supply a label for a known fingerprint. It can
/// never assign usage, even when every session row agrees on one directory.
pub(in crate::collect) fn resolve_labels(
    configured: &str,
    wanted: &BTreeSet<&str>,
    directories: &BTreeSet<&str>,
    mut offer_title: impl FnMut(&str, &str, Option<i64>, bool),
    mut offer_directory: impl FnMut(&str),
    mut should_yield: impl FnMut() -> bool,
) {
    if (directories.is_empty() && wanted.is_empty()) || should_yield() {
        return;
    }
    let mut paths_needed = !directories.is_empty();
    let mut missing = directories.clone();
    let mut offer = |candidate: &str| {
        if missing.remove(fingerprint(Source::OpenCode, "directory", candidate).as_str()) {
            offer_directory(candidate);
        }
        missing.is_empty()
    };
    let configured = configured.trim();
    for root in roots(configured) {
        let mut stats = SourceStats::default();
        let (paths, messages) = if root.is_dir() {
            let Ok(paths) = databases(&root, &mut stats) else {
                continue;
            };
            let messages = paths_needed.then(|| message_root(&root, configured, &paths));
            (paths, messages)
        } else if is_json(&root) {
            (Vec::new(), Some(root))
        } else if root.is_file() {
            (vec![root], None)
        } else {
            continue;
        };

        for path in paths {
            if should_yield() {
                return;
            }
            let Ok(db) = open_database(&path, Some(std::time::Duration::ZERO)) else {
                continue;
            };
            // Titles can be newer in another layout or database, even if
            // this snapshot resolves every directory on the page.
            if !wanted.is_empty() {
                for (name, v2) in [("session", false), ("session_v2", true)] {
                    if should_yield() {
                        return;
                    }
                    let _ = read_titles(
                        &db,
                        name,
                        wanted,
                        &mut should_yield,
                        |key, title, updated| offer_title(key, title, updated, v2),
                    );
                }
            }
            if !paths_needed {
                continue;
            }
            // Try cheap session columns before looking for historical paths.
            // Each query is optional, including on old or partial databases.
            for name in ["session", "session_v2", "message"] {
                if should_yield() {
                    return;
                }
                if read_paths(&db, name, &mut offer, &mut should_yield).unwrap_or_default() {
                    if wanted.is_empty() || should_yield() {
                        return;
                    }
                    paths_needed = false;
                    break;
                }
            }
        }
        if paths_needed && let Some(messages) = messages {
            let mut visit = |path: PathBuf, _: &mut SourceStats| {
                if should_yield()
                    || (is_json(&path) && json_cwd(&path).as_deref().is_some_and(&mut offer))
                {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                Ok(())
            };
            if messages.is_dir() {
                let _ = visit_directory(&messages, &mut stats, &mut visit);
            } else if messages.is_file() {
                let _ = visit(messages, &mut stats);
            }
        }
    }
}

// Fetch a title only for a source-scoped fingerprint on the requested page.
fn read_titles(
    db: &Connection,
    name: &'static str,
    wanted: &BTreeSet<&str>,
    should_yield: &mut impl FnMut() -> bool,
    mut offer: impl FnMut(&str, &str, Option<i64>),
) -> rusqlite::Result<()> {
    if !table(db, name)? {
        return Ok(());
    }
    let mut ids = db.prepare(&format!("SELECT id FROM {name}"))?;
    let mut title = db
        .prepare(&format!(
            "SELECT title,time_updated FROM {name} WHERE id=?1"
        ))
        .or_else(|_| db.prepare(&format!("SELECT title,NULL FROM {name} WHERE id=?1")))?;
    let mut rows = ids.query([])?;
    while let Some(row) = rows.next()? {
        if should_yield() {
            break;
        }
        let Ok(id) = row.get_ref(0)?.as_str() else {
            continue;
        };
        let key = fingerprint(Source::OpenCode, "session", id);
        if wanted.contains(key.as_str()) {
            let _ = title.query_row([id], |row| {
                if let Ok(value) = row.get_ref(0)?.as_str() {
                    offer(&key, value, row.get(1).ok());
                }
                Ok(())
            });
        }
    }
    Ok(())
}

fn read_paths(
    db: &Connection,
    name: &'static str,
    offer: &mut impl FnMut(&str) -> bool,
    should_yield: &mut impl FnMut() -> bool,
) -> rusqlite::Result<bool> {
    if !table(db, name)? {
        return Ok(false);
    }
    let column = if name == "message" {
        "data"
    } else {
        "directory"
    };
    let mut statement = db.prepare(&format!(
        "SELECT CASE WHEN length(CAST({column} AS BLOB)) <= ?1 THEN {column} END FROM {name}"
    ))?;
    let mut rows = statement.query([MAX_MESSAGE_BYTES as i64])?;
    while let Some(row) = rows.next()? {
        if should_yield() {
            return Ok(true);
        }
        let Ok(value) = row.get_ref(0)?.as_str() else {
            continue;
        };
        let done = if name == "message" {
            cwd(value.as_bytes()).as_deref().is_some_and(&mut *offer)
        } else {
            offer(value)
        };
        if done {
            return Ok(true);
        }
    }
    Ok(false)
}

fn json_cwd(path: &Path) -> Option<String> {
    let message = json_data(File::open(path).ok()?).ok().flatten()?;
    cwd(&message)
}
