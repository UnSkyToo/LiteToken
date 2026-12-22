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
    for source in Source::ALL {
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
                .filter_map(|bucket| bucket.key_for(source))
                .collect()
        };
        let mut names = Names::new(
            source,
            visible(Dimension::Session),
            visible(Dimension::Directory),
        );
        names.resolve(reader, paths.get(source), &mut should_yield);
        for (key, (_, name)) in names.found {
            page.session_names
                .insert(Bucket::from_key(Some(&key), source.id()), name);
        }
        for (key, path) in names.paths {
            page.directory_paths
                .insert(Bucket::from_key(Some(&key), source.id()), path);
        }
    }
    if let Some(key) = &selection.session {
        for session in page
            .events
            .iter_mut()
            .filter_map(|row| row.session.as_mut())
        {
            session.title = page.session_names.get(key).cloned();
        }
    }
}

/// Keep lookups scoped to the distinct sessions in the displayed page. No
/// source is opened in the overview, tray, ranking scan or export path.
pub(crate) fn load_usage(
    reader: &ReportReader,
    paths: &SourcePaths,
    page: &mut UsagePage,
    mut should_yield: impl FnMut() -> bool,
) {
    for source in Source::ALL {
        let keys = page
            .rows
            .iter()
            .filter(|row| row.cursor.source == source.id())
            .filter_map(|row| row.session.as_ref().map(|s| s.fingerprint.as_str()))
            .collect::<BTreeSet<_>>();
        if keys.is_empty() {
            continue;
        }
        let mut names = Names::new(source, keys, BTreeSet::new());
        names.resolve(reader, paths.get(source), &mut should_yield);
        let titles = names.found;
        for session in page
            .rows
            .iter_mut()
            .filter(|row| row.cursor.source == source.id())
            .filter_map(|row| row.session.as_mut())
        {
            session.title = titles
                .get(&session.fingerprint)
                .map(|(_, title)| title.clone());
        }
    }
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

struct Names<'a> {
    source: Source,
    wanted: BTreeSet<&'a str>,
    found: BTreeMap<String, (bool, String)>,
    directories: BTreeSet<&'a str>,
    paths: BTreeMap<String, String>,
}

impl<'a> Names<'a> {
    fn new(source: Source, wanted: BTreeSet<&'a str>, directories: BTreeSet<&'a str>) -> Self {
        Self {
            source,
            wanted,
            directories,
            found: BTreeMap::new(),
            paths: BTreeMap::new(),
        }
    }

    fn resolve(
        &mut self,
        reader: &ReportReader,
        configured: &str,
        should_yield: &mut impl FnMut() -> bool,
    ) {
        if (self.wanted.is_empty() && self.directories.is_empty()) || should_yield() {
            return;
        }
        let configured = configured.trim();
        let source = self.source;
        let mut directory = |value: &str| {
            let key = fingerprint(source, "directory", value);
            if self.directories.contains(key.as_str()) {
                self.paths.insert(key, value.to_owned());
            }
        };
        let mut title = |id: &str, value: &str| {
            let key = fingerprint(source, "session", id);
            if !id.trim().is_empty()
                && self.wanted.contains(key.as_str())
                && let Some(title) = clean_title(value)
            {
                self.found.insert(key, (true, title));
            }
        };
        match source {
            Source::Codex => self.codex(reader, configured, should_yield),
            Source::Claude => self.claude(reader, configured, should_yield),
            Source::Gemini => super::native::gemini::labels(
                reader,
                configured,
                &self.wanted,
                &self.directories,
                &mut title,
                &mut directory,
                should_yield,
            ),
            Source::Antigravity => super::native::antigravity::labels(
                configured,
                &self.wanted,
                &self.directories,
                &mut title,
                &mut directory,
                should_yield,
            ),
            Source::OpenCode => {
                let mut ranks = BTreeMap::new();
                super::native::opencode::session_titles(
                    configured,
                    &self.wanted,
                    |key, value, updated, v2| {
                        let rank = (updated, v2);
                        if ranks.get(key).is_none_or(|prior| rank >= *prior)
                            && let Some(name) = clean_title(value)
                        {
                            ranks.insert(key.to_owned(), rank);
                            self.found.insert(key.to_owned(), (true, name));
                        }
                    },
                    &mut *should_yield,
                );
                super::native::opencode::directory_paths(
                    configured,
                    &self.directories,
                    directory,
                    should_yield,
                );
            }
        }
    }

    fn offer_directory(&mut self, path: &str) {
        let key = fingerprint(self.source, "directory", path);
        if self.directories.remove(key.as_str()) {
            self.paths.insert(key, path.to_owned());
        }
    }

    fn offer(&mut self, id: &str, value: &str, preferred: bool) {
        let key = fingerprint(self.source, "session", id.trim());
        if !self.wanted.contains(key.as_str()) {
            return;
        };
        if id.trim().is_empty() || (!preferred && matches!(self.found.get(&key), Some((true, _)))) {
            return;
        }
        if let Some(name) = clean_title(value) {
            self.found.insert(key, (preferred, name));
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
        let keys = self.directories.iter().copied().collect::<Vec<_>>();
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
        let keys = self.wanted.iter().copied().collect::<Vec<_>>();
        let dirs = self.directories.iter().copied().collect::<Vec<_>>();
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
                                .contains(fingerprint(Source::Claude, "session", id).as_str())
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
                    .contains(fingerprint(Source::Claude, "session", id).as_str())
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
