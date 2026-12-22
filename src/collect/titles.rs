//! Best-effort local labels for only the visible sessions. A missing index,
//! locked database or bad title must never take the usage report down.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::{
    BufReader, File, RolloutFile, SourceStats, read_line, rollout_kind, roots, visit_directory,
};
use crate::adapters::{claude, codex, logged_directory};
use crate::domain::{Source, SourcePaths, UsagePage, fingerprint};
use crate::store::ReportReader;
use crate::store::analysis::{Analysis, Bucket, Dimension, Selection};

pub(crate) fn load(
    reader: &ReportReader,
    paths: &SourcePaths,
    selection: &Selection,
    page: &mut Analysis,
    mut should_yield: impl FnMut() -> bool,
) {
    page.session_names.clear();
    page.directory_paths.clear();
    if page.stale {
        return;
    }
    for source in [Source::Codex, Source::Claude, Source::OpenCode] {
        let visible = |dimension| {
            let selected = match dimension {
                Dimension::Session => &selection.session,
                Dimension::Directory => &selection.directory,
            };
            selected
                .iter()
                .chain(
                    page.rows
                        .iter()
                        .filter(|_| selection.dimension == dimension)
                        .map(|row| &row.key),
                )
                .chain(
                    page.reviews
                        .iter()
                        .filter(|_| dimension == Dimension::Directory)
                        .map(|r| &r.directory),
                )
                .filter_map(|bucket| Some((bucket.key_for(source)?, bucket)))
                .collect::<BTreeMap<_, _>>()
        };
        let wanted = visible(Dimension::Session);
        let directories = visible(Dimension::Directory);
        if (wanted.is_empty() && directories.is_empty()) || should_yield() {
            continue;
        }
        if source == Source::OpenCode {
            let titles =
                opencode_titles(&paths.opencode, wanted.keys().copied(), &mut should_yield);
            for (key, title) in titles {
                if let Some(bucket) = wanted.get(key.as_str()) {
                    page.session_names.insert((*bucket).clone(), title);
                }
            }
            if let Some(bucket) = &selection.session {
                for session in page
                    .events
                    .iter_mut()
                    .filter_map(|row| row.session.as_mut())
                {
                    session.title = page.session_names.get(bucket).cloned();
                }
            }
            continue;
        }
        let mut names = Names {
            source,
            wanted,
            found: BTreeMap::new(),
            directories,
            paths: &mut page.directory_paths,
        };
        match source {
            Source::Codex => names.codex(reader, &paths.codex, &mut should_yield),
            Source::Claude => names.claude(reader, &paths.claude, &mut should_yield),
            _ => unreachable!(),
        }
        for (key, (_, name)) in names.found {
            page.session_names.insert(key.clone(), name);
        }
    }
}

pub(crate) fn load_usage(
    paths: &SourcePaths,
    page: &mut UsagePage,
    should_yield: impl FnMut() -> bool,
) {
    let keys = page.rows.iter().filter_map(|row| {
        row.session
            .as_ref()
            .map(|session| session.fingerprint.as_str())
    });
    let titles = opencode_titles(&paths.opencode, keys, should_yield);
    for session in page.rows.iter_mut().filter_map(|row| row.session.as_mut()) {
        session.title = titles.get(&session.fingerprint).cloned();
    }
}

fn opencode_titles<'a>(
    configured: &str,
    keys: impl Iterator<Item = &'a str>,
    should_yield: impl FnMut() -> bool,
) -> BTreeMap<String, String> {
    let wanted = keys.collect::<BTreeSet<_>>();
    let mut found = BTreeMap::new();
    super::native::opencode::session_titles(
        configured,
        &wanted,
        |key, value, updated, v2| {
            let rank = (updated, v2);
            if found.get(key).is_none_or(|(prior, _)| rank >= *prior)
                && let Some(title) = clean_title(value)
            {
                found.insert(key.to_owned(), (rank, title));
            }
        },
        should_yield,
    );
    found.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

// Keep names single-line, including when read from an untrusted copy.
fn clean_title(value: &str) -> Option<String> {
    let name: String = value
        .trim()
        .chars()
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                ' '
            } else {
                c
            }
        })
        .take(160)
        .collect();
    (!name.trim().is_empty()).then_some(name)
}

struct Names<'a, 'out> {
    source: Source,
    wanted: BTreeMap<&'a str, &'a Bucket>,
    found: BTreeMap<&'a Bucket, (bool, String)>,
    directories: BTreeMap<&'a str, &'a Bucket>,
    paths: &'out mut BTreeMap<Bucket, String>,
}

impl Names<'_, '_> {
    fn offer_directory(&mut self, path: &str) {
        let key = fingerprint(self.source, "directory", path);
        if let Some(bucket) = self.directories.remove(key.as_str()) {
            self.paths.insert(bucket.clone(), path.to_owned());
        }
    }

    fn offer(&mut self, id: &str, value: &str, preferred: bool) {
        let key = fingerprint(self.source, "session", id.trim());
        let Some(&bucket) = self.wanted.get(key.as_str()) else {
            return;
        };
        if id.trim().is_empty() || (!preferred && matches!(self.found.get(bucket), Some((true, _))))
        {
            return;
        }
        if let Some(name) = clean_title(value) {
            self.found.insert(bucket, (preferred, name));
        }
    }

    fn codex(
        &mut self,
        reader: &ReportReader,
        configured: &str,
        should_yield: &mut impl FnMut() -> bool,
    ) {
        let Some(home) = codex_home(configured) else {
            return;
        };
        let db = home.join("state_5.sqlite");
        if !self.wanted.is_empty() {
            let _ = lines(&home.join("session_index.jsonl"), should_yield, |line| {
                if let Some((id, name)) = codex::index_name(line) {
                    self.offer(&id, &name, false);
                }
                true
            });
            if should_yield() {
                return;
            }
            let _ = codex::state_names(&db, |id, name| {
                self.offer(id, name, true);
                !should_yield()
            });
        }
        if self.directories.is_empty() || should_yield() {
            return;
        }
        let _ = codex::state_directories(&db, |cwd| {
            self.offer_directory(cwd);
            !self.directories.is_empty() && !should_yield()
        });
        if self.directories.is_empty() || should_yield() {
            return;
        }
        let keys = self.directories.keys().copied().collect::<Vec<_>>();
        let hints = reader
            .codex_directory_files(&keys, should_yield)
            .unwrap_or_default();
        for root in roots(Source::Codex, configured) {
            if self.directories.is_empty() || should_yield() {
                break;
            }
            if root.is_file() {
                self.codex_log(&root, should_yield);
            } else if !hints.is_empty() {
                let _ = visit_directory(&root, &mut SourceStats::default(), &mut |path, _| {
                    if should_yield() || self.directories.is_empty() {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                    if rollout_kind(Source::Codex, &path).is_some()
                        && hints.contains(&super::file_key(Source::Codex, &path))
                    {
                        self.codex_log(&path, should_yield);
                    }
                    Ok(())
                });
            }
        }
    }

    fn codex_log(&mut self, path: &Path, should_yield: &mut impl FnMut() -> bool) {
        let Some(kind) = rollout_kind(Source::Codex, path) else {
            return;
        };
        let visit = |line: &[u8]| {
            if let Some(cwd) = logged_directory(Source::Codex, line) {
                self.offer_directory(&cwd);
            }
            !self.directories.is_empty()
        };
        if kind == super::RolloutKind::Compressed {
            if let Ok(file) = File::open(path)
                && let Ok(meta) = file.metadata()
                && let Ok(decoder) = super::archive_decoder(&file, meta.len())
            {
                let _ = scan(decoder, u64::MAX, should_yield, visit);
            }
        } else {
            let _ = lines(path, should_yield, visit);
        }
    }

    fn claude(
        &mut self,
        reader: &ReportReader,
        configured: &str,
        should_yield: &mut impl FnMut() -> bool,
    ) {
        let keys = self.wanted.keys().copied().collect::<Vec<_>>();
        let dirs = self.directories.keys().copied().collect::<Vec<_>>();
        let hints = reader.claude_label_files(&keys, &dirs).unwrap_or_default();
        let mut files = Vec::new();
        for root in roots(Source::Claude, configured) {
            if root.is_file() {
                if rollout_kind(Source::Claude, &root).is_some() {
                    files.push(root);
                }
                continue;
            }
            let _ = visit_directory(&root, &mut SourceStats::default(), &mut |path, _| {
                if should_yield() {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                if let Some(kind) = rollout_kind(Source::Claude, &path)
                    && (hints.contains(&RolloutFile::name_key("claude", &path, kind))
                        || path.file_stem().and_then(|s| s.to_str()).is_some_and(|id| {
                            self.wanted
                                .contains_key(fingerprint(Source::Claude, "session", id).as_str())
                        }))
                {
                    files.push(path);
                }
                Ok(())
            });
        }
        // Later complete entries win within a file. For copies, prefer the
        // newer file at equal priority, with a stable tie-break on the path.
        files.sort();
        files.sort_by_cached_key(|file| file.metadata().and_then(|m| m.modified()).ok());
        for file in files {
            if should_yield() || (self.wanted.is_empty() && self.directories.is_empty()) {
                break;
            }
            let _ = lines(&file, should_yield, |line| {
                if !self.directories.is_empty()
                    && let Some(cwd) = logged_directory(Source::Claude, line)
                {
                    self.offer_directory(&cwd);
                }
                if !self.wanted.is_empty()
                    && let Some((id, name, custom)) = claude::session_title(line)
                {
                    self.offer(&id, &name, custom);
                }
                !self.wanted.is_empty() || !self.directories.is_empty()
            });
            // Only consult a sidecar for an already attributed session. Never
            // construct a path from an identifier supplied by a JSON record.
            if let Some(id) = file.file_stem().and_then(|s| s.to_str())
                && self
                    .wanted
                    .contains_key(fingerprint(Source::Claude, "session", id).as_str())
                && let Some(name) = sidecar(&file, id)
            {
                self.offer(id, &name, true);
            }
        }
    }
}

fn sidecar(log: &Path, id: &str) -> Option<String> {
    if !id
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return None;
    }
    const LIMIT: u64 = 16 * 1024;
    let dir = log.with_extension("");
    let path = dir.join("custom-title.json");
    let folder = dir.symlink_metadata().ok()?;
    if !folder.is_dir() || super::is_reparse_point(&folder) {
        return None;
    }
    let info = path.symlink_metadata().ok()?;
    if !info.is_file() || super::is_reparse_point(&info) {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    claude::custom_title(id, &bytes)
}

pub(super) fn codex_home(configured: &str) -> Option<PathBuf> {
    let start = roots(Source::Codex, configured).into_iter().next()?;
    let folder = if start.is_file() {
        start.parent()?
    } else {
        &start
    };
    for dir in folder.ancestors() {
        if dir.file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("sessions") || name.eq_ignore_ascii_case("archived_sessions")
        }) {
            return dir.parent().map(Path::to_owned);
        }
    }
    Some(folder.to_owned())
}

fn lines(
    path: &Path,
    should_yield: &mut impl FnMut() -> bool,
    visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    scan(file, size, should_yield, visit)
}

fn scan(
    input: impl Read,
    mut remaining: u64,
    should_yield: &mut impl FnMut() -> bool,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(super::READ_BUFFER, input);
    let mut line = Vec::new();
    while let Some((size, oversized)) = read_line(&mut reader, &mut line, remaining)? {
        if should_yield() {
            break;
        }
        remaining -= size;
        if !oversized && !visit(line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)) {
            break;
        }
    }
    Ok(())
}
