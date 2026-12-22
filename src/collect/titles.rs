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

/// Only opaque selectors are kept in the read queue. Resolved text belongs
/// to the requesting page, never to the database or the list cache.
#[derive(Default)]
pub(crate) struct Visible {
    pub(crate) receipt: LabelReceipt,
    sessions: BTreeSet<Bucket>,
    directories: BTreeSet<Bucket>,
}

/// Bound to the visible page. A receipt contains no labels or paths.
#[derive(Default, Clone)]
pub struct LabelReceipt(Vec<(Source, String)>);

#[derive(Default)]
pub struct Labels {
    pub receipt: LabelReceipt,
    keep: Vec<Source>,
    sessions: BTreeMap<Bucket, String>,
    directories: BTreeMap<Bucket, String>,
}

impl Visible {
    pub(crate) fn analysis(selection: &Selection, page: &Analysis) -> Self {
        let mut keys = Self::default();
        if !page.stale {
            keys.sessions.extend(selection.session.iter().cloned());
            keys.directories.extend(selection.directory.iter().cloned());
            keys.directories
                .extend(page.reviews.iter().map(|r| r.directory.clone()));
            let list = match selection.dimension {
                Dimension::Directory => &mut keys.directories,
                Dimension::Session => &mut keys.sessions,
            };
            list.extend(page.rows.iter().map(|r| r.key.clone()));
        }
        keys
    }

    pub(crate) fn usage(page: &UsagePage) -> Self {
        Self {
            sessions: page
                .rows
                .iter()
                .filter_map(|r| {
                    r.session.as_ref().map(|session| {
                        Bucket::from_key(Some(&session.fingerprint), &r.cursor.source)
                    })
                })
                .collect(),
            ..Default::default()
        }
    }

    pub(crate) fn resolve(
        &self,
        reader: &ReportReader,
        paths: &SourcePaths,
        aliased: impl Fn(&str) -> bool,
        mut should_yield: impl FnMut() -> bool,
    ) -> Labels {
        let mut labels = Labels::default();
        for source in Source::ALL {
            let sessions = self
                .sessions
                .iter()
                .filter(|key| matches!(key,Bucket::Known(selector) if !aliased(selector)))
                .filter_map(|b| b.key_for(source))
                .collect();
            // Directory paths are also used to verify manual confirmations.
            let directories = self
                .directories
                .iter()
                .filter_map(|b| b.key_for(source))
                .collect();
            let mut names = Names::new(source, sessions, directories);
            let configured = paths.get(source);
            let mark = names.mark(reader, configured, &mut should_yield);
            if let Some(current) = &mark
                && let Some((_, previous)) = self.receipt.0.iter().find(|(tool, _)| *tool == source)
                && super::change::reusable(previous, current)
            {
                labels.keep.push(source);
                labels.receipt.0.push((source, previous.clone()));
                continue;
            }
            names.resolve(reader, configured, &mut should_yield);
            if let Some(mark) = mark
                && names.found.len() == names.wanted.len()
                && names.mark(reader, configured, &mut should_yield).as_ref() == Some(&mark)
            {
                labels
                    .receipt
                    .0
                    .push((source, super::change::verified(&mark)));
            }
            for (key, (_, name)) in names.found {
                labels
                    .sessions
                    .insert(Bucket::from_key(Some(&key), source.id()), name);
            }
            for (key, path) in names.paths {
                labels
                    .directories
                    .insert(Bucket::from_key(Some(&key), source.id()), path);
            }
        }
        labels
    }
}

impl Labels {
    fn apply_rows(&self, rows: &mut [crate::domain::UsageDetail]) {
        for row in rows {
            if self.keep.iter().any(|s| s.id() == row.cursor.source) {
                continue;
            }
            if let Some(session) = &mut row.session {
                session.title = self
                    .sessions
                    .get(&Bucket::from_key(
                        Some(&session.fingerprint),
                        &row.cursor.source,
                    ))
                    .cloned();
            }
        }
    }

    pub fn apply_usage(&self, page: &mut UsagePage) {
        self.apply_rows(&mut page.rows);
    }

    pub fn apply_analysis(self, page: &mut Analysis) {
        self.apply_rows(&mut page.events);
        page.session_names
            .retain(|key, _| self.keep.iter().any(|s| key.key_for(*s).is_some()));
        page.session_names.extend(self.sessions);
        page.directory_paths = self.directories;
    }
}

#[cfg(test)]
pub(crate) fn load(
    reader: &ReportReader,
    paths: &SourcePaths,
    selection: &Selection,
    page: &mut Analysis,
    should_yield: impl FnMut() -> bool,
) {
    Visible::analysis(selection, page)
        .resolve(reader, paths, |_| false, should_yield)
        .apply_analysis(page);
}

#[cfg(test)]
pub(crate) fn load_usage(
    reader: &ReportReader,
    paths: &SourcePaths,
    page: &mut UsagePage,
    should_yield: impl FnMut() -> bool,
) {
    Visible::usage(page)
        .resolve(reader, paths, |_| false, should_yield)
        .apply_usage(page);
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

    // Refresh a visible page without replaying unchanged large logs.
    // The evidence set, aliases, physical identities and OS change markers
    // must all agree. Never apply this shortcut to a review or a path.
    fn mark(
        &self,
        reader: &ReportReader,
        configured: &str,
        should_yield: &mut impl FnMut() -> bool,
    ) -> Option<String> {
        use siphasher::sip128::{Hasher128, SipHasher24};
        use std::hash::{Hash, Hasher};
        if self.wanted.is_empty() || !self.directories.is_empty() || should_yield() {
            return None;
        }
        let mut hash = SipHasher24::new();
        configured.hash(&mut hash);
        self.wanted.hash(&mut hash);
        let mut mark = |file: &Path| -> Option<()> {
            file.hash(&mut hash);
            let stamp = super::change::stamp(&File::open(file).ok()?)?;
            hash.write(stamp.as_bytes());
            if self.source == Source::Claude {
                sidecar(file, file.file_stem()?.to_str()?).hash(&mut hash);
            }
            Some(())
        };
        match self.source {
            Source::Claude => {
                for file in self.claude_files(reader, configured, should_yield) {
                    mark(&file)?;
                }
            }
            Source::Gemini => {
                for (file, _) in super::native::gemini::label_files(
                    reader,
                    configured,
                    &self.wanted,
                    &self.directories,
                    should_yield,
                ) {
                    mark(&file)?;
                }
            }
            _ => return None,
        }
        Some(format!("{:032x}", hash.finish128().as_u128()))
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

    fn claude_files(
        &self,
        reader: &ReportReader,
        configured: &str,
        should_yield: &mut impl FnMut() -> bool,
    ) -> Vec<PathBuf> {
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
        files
    }

    fn claude(
        &mut self,
        reader: &ReportReader,
        configured: &str,
        should_yield: &mut impl FnMut() -> bool,
    ) {
        for file in self.claude_files(reader, configured, should_yield) {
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

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use crate::domain::{Query, UsagePosition};
    use crate::store::Store;

    #[test]
    fn visible_session_receipts_skip_unchanged_logs_and_recheck_renames_and_disappearance() {
        for source in [Source::Gemini, Source::Claude] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("会话 标题.jsonl");
            let db = dir.path().join("用量.db");
            let absent = dir.path().join("absent").display().to_string();
            let mut paths = SourcePaths {
                codex: absent.clone(),
                opencode: absent.clone(),
                gemini: absent.clone(),
                antigravity: absent.clone(),
                claude: absent,
            };
            let log = if source == Source::Gemini {
                paths.gemini = path.display().to_string();
                concat!(
                    "{\"sessionId\":\"s\"}\n",
                    "{\"type\":\"gemini\",\"id\":\"m\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"tokens\":{\"input\":1,\"output\":2}}\n",
                    "{\"$set\":{\"summary\":\"before\"}}\n"
                )
            } else {
                paths.claude = path.display().to_string();
                concat!(
                    "{\"type\":\"assistant\",\"sessionId\":\"s\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n",
                    "{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"before\"}\n"
                )
            };
            std::fs::write(&path, log).unwrap();
            let mut writer = Store::open(&db).unwrap();
            crate::collect::synchronize(&mut writer, &paths, |_, _| {}).unwrap();
            let r = ReportReader::open(&db).unwrap();
            let mut page = r
                .usage_page(
                    &Query::default(),
                    Default::default(),
                    &UsagePosition::First,
                    false,
                )
                .unwrap();
            assert_eq!(page.rows.len(), 1);
            let mut keys = Visible::usage(&page);
            let first = keys.resolve(&r, &paths, |_| false, || false);
            first.apply_usage(&mut page);
            assert_eq!(
                page.rows[0].session.as_ref().unwrap().title.as_deref(),
                Some("before")
            );
            keys.receipt = first.receipt;
            let second = keys.resolve(&r, &paths, |_| false, || false);
            if !keys.receipt.0.is_empty() {
                assert_eq!(second.keep, [source]);
                assert!(second.sessions.is_empty());
            }
            second.apply_usage(&mut page);
            assert_eq!(
                page.rows[0].session.as_ref().unwrap().title.as_deref(),
                Some("before")
            );
            std::fs::write(&path, log.replace("before", "after!")).unwrap();
            let renamed = keys.resolve(&r, &paths, |_| false, || false);
            renamed.apply_usage(&mut page);
            assert_eq!(
                page.rows[0].session.as_ref().unwrap().title.as_deref(),
                Some("after!")
            );
            keys.receipt = renamed.receipt;
            std::fs::rename(&path, dir.path().join("offline")).unwrap();
            keys.resolve(&r, &paths, |_| false, || false)
                .apply_usage(&mut page);
            assert!(page.rows[0].session.as_ref().unwrap().title.is_none());
        }
    }
}
