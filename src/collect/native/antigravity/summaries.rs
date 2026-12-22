//! The CLI and App keep titles and mounted workspaces in a separate index.
//! Neither the preview nor any per-conversation message database is needed.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use super::{PRODUCTS, Source};
use crate::domain::fingerprint;

fn indexes(configured: &str) -> Vec<PathBuf> {
    let root = Path::new(configured.trim());
    let index = |product: &Path| product.join("conversation_summaries.db");
    if root.as_os_str().is_empty() {
        return super::roots()
            .iter()
            .filter_map(|brain| brain.parent().map(index))
            .collect();
    }
    // An explicit source must never fall back to the user's default store.
    // Accept the product, its brain directory, or a path inside that brain.
    if let Some(brain) = root.ancestors().take(5).find(|p| p.ends_with("brain"))
        && let Some(product) = brain.parent()
    {
        return vec![index(product)];
    }
    if root.is_dir() {
        if root.join("brain").is_dir() {
            return vec![index(root)];
        }
        return PRODUCTS
            .iter()
            .map(|name| index(&root.join(name)))
            .collect();
    }
    Vec::new()
}

// An App index can also mirror CLI conversations. Never let scan order
// resolve contradictory metadata for one ID.
fn merge(values: &mut BTreeMap<String, String>, id: &str, value: &str) {
    values
        .entry(id.to_owned())
        .and_modify(|prior| {
            if prior != value {
                prior.clear();
            }
        })
        .or_insert_with(|| value.to_owned());
}

pub(in crate::collect) fn labels(
    configured: &str,
    wanted: &BTreeSet<&str>,
    directories: &BTreeSet<&str>,
    mut offer: impl FnMut(&str, &str),
    mut offer_directory: impl FnMut(&str),
    mut should_yield: impl FnMut() -> bool,
) {
    if (wanted.is_empty() && directories.is_empty()) || should_yield() {
        return;
    }
    let mut titles = BTreeMap::new();
    for path in indexes(configured) {
        if should_yield() {
            return;
        }
        if !matches!(
            read_index(
                &path,
                wanted,
                !directories.is_empty(),
                &mut should_yield,
                |id, title| merge(&mut titles, id, title),
                |_, directory| {
                    if let Some(path) = directory
                        && directories
                            .contains(fingerprint(Source::Antigravity, "directory", path).as_str())
                    {
                        offer_directory(path);
                    }
                },
            ),
            Ok(true)
        ) {
            return;
        }
    }
    for (id, title) in titles {
        if should_yield() {
            return;
        }
        if !title.is_empty() {
            offer(&id, &title);
        }
    }
}

/// Mounted workspaces are session-level inference only. A child gets its own
/// row, never its parent's. Persist only the two source-scoped fingerprints.
pub(in crate::collect::native) fn workspaces(configured: &str) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    for path in indexes(configured) {
        if read_index(
            &path,
            &BTreeSet::new(),
            true,
            &mut || false,
            |_, _| {},
            |id, path| {
                let key = fingerprint(Source::Antigravity, "session", id);
                let value = path.map(|path| fingerprint(Source::Antigravity, "directory", path));
                merge(&mut result, &key, value.as_deref().unwrap_or_default());
            },
        )
        .is_err()
        {
            // A partially read index can still contain a conflicting copy.
            return BTreeMap::new();
        }
    }
    result.retain(|_, value| !value.is_empty());
    result
}

fn read_index(
    path: &Path,
    wanted: &BTreeSet<&str>,
    directories: bool,
    should_yield: &mut impl FnMut() -> bool,
    mut title: impl FnMut(&str, &str),
    mut directory: impl FnMut(&str, Option<&str>),
) -> rusqlite::Result<bool> {
    if !path.is_file() {
        return Ok(true);
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
    )?;
    db.busy_timeout(Duration::ZERO)?;
    db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-1024; BEGIN;",
    )?;
    db.query_row(
        "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='conversation_summaries'",
        [],
        |_| Ok(()),
    )?;
    // Old schemas may lack either column. Only query a title by exact ID
    // after matching the visible page. Never fetch titles on the sync path.
    let mut by_id = if wanted.is_empty() {
        None
    } else {
        db.prepare(
            "SELECT title FROM conversation_summaries
             WHERE conversation_id=?1 COLLATE BINARY AND length(CAST(title AS BLOB))<=16384",
        )
        .ok()
    };
    let summary = if directories {
        db.prepare(
            "SELECT conversation_id,
                CASE WHEN length(CAST(workspace_uris AS BLOB))<=65536 THEN workspace_uris END
             FROM conversation_summaries",
        )
        .ok()
    } else {
        None
    };
    if by_id.is_none() && summary.is_none() {
        return Ok(true);
    }
    let has_directory = summary.is_some();
    let mut statement = match summary {
        Some(statement) => statement,
        None => db.prepare("SELECT conversation_id FROM conversation_summaries")?,
    };
    let mut remaining = wanted.clone();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if should_yield() {
            return Ok(false);
        }
        let Ok(id) = row.get_ref(0)?.as_str() else {
            continue;
        };
        if id.len() > 1024 || id.trim().is_empty() {
            continue;
        }
        if has_directory {
            let path = row.get_ref(1)?.as_str().ok().and_then(workspace);
            directory(id, path.as_deref());
        }
        if let Some(query) = &mut by_id
            && remaining.remove(fingerprint(Source::Antigravity, "session", id).as_str())
        {
            let mut names = query.query([id])?;
            while let Some(name) = names.next()? {
                if should_yield() {
                    return Ok(false);
                }
                if let Ok(value) = name.get_ref(0)?.as_str()
                    && !value.trim().is_empty()
                {
                    title(id, value);
                }
            }
            if !has_directory && remaining.is_empty() {
                break;
            }
        }
    }
    Ok(true)
}

fn workspace(json: &str) -> Option<String> {
    let [uri] = serde_json::from_str::<[String; 1]>(json).ok()?;
    let raw = uri.strip_prefix("file:///")?;
    if raw.starts_with('/') || raw.contains(['?', '#', '\\']) {
        return None;
    }
    // Both file:///C:/... and file:///c%3A/... occur on Windows. Decode
    // exactly once, without querying the filesystem or resolving aliases.
    let mut decoded = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            let value = (high * 16 + low) as u8;
            if matches!(value, b'/' | b'\\') {
                return None;
            }
            decoded.push(value);
        } else {
            decoded.push(b);
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    if path.contains(char::is_control) || path.split('/').any(|part| matches!(part, "." | "..")) {
        return None;
    }
    match path.as_bytes() {
        [drive, b':', b'/', ..] if drive.is_ascii_alphabetic() => Some(path.replace('/', "\\")),
        [_, b':', ..] => None,
        _ => Some(format!("/{path}")),
    }
}
