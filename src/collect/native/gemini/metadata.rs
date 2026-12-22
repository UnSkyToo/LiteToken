//! A Gemini recording has one conversation header. A resumed JSONL may
//! update individual fields with $set. Never infer an ID from the filename
//! or use the first user message as the title.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use serde::{
    Deserialize, Serialize,
    de::{IgnoredAny, MapAccess},
};
use serde_json::value::RawValue;

use super::super::{Format, SourceStats, file_key, read_line, text_format, visit_directory};
use super::{Message, Source, parse_document, roots};
use crate::domain::fingerprint;
use crate::ingestion::Attribution;
use crate::store::{ReportReader, Store, UsageBatch};

#[derive(Default)]
pub(super) struct Metadata {
    // Outer None means omitted. Invalid or explicitly cleared fields
    // withdraw the corresponding evidence without dropping valid usage.
    session: Option<Option<String>>,
    project: Option<Option<String>>,
    directories: Option<Vec<String>>,
    summary: Option<String>,
}

impl Metadata {
    // A bare JSONL header identifies a session. Only $set can amend
    // individual fields without repeating the conversation identity.
    pub(super) fn header(line: &[u8], labels: bool) -> Option<Self> {
        let meta = parse_document(line, 0, None, false, labels).ok()??;
        meta.session.as_ref()?;
        Some(meta)
    }

    pub(super) fn field<'de, M: MapAccess<'de>>(
        &mut self,
        key: &str,
        map: &mut M,
        labels: bool,
    ) -> Result<(), M::Error> {
        fn read<'de, M: MapAccess<'de>, T: Default>(
            map: &mut M,
            field: &mut Option<T>,
            parse: impl FnOnce(&str) -> T,
        ) -> Result<(), M::Error> {
            let raw = map.next_value::<Box<RawValue>>()?;
            *field = Some(if field.is_some() {
                T::default()
            } else {
                parse(raw.get())
            });
            Ok(())
        }
        match key {
            "sessionId" => read(map, &mut self.session, |s| {
                let id = serde_json::from_str::<String>(s).ok()?;
                let id = id.trim();
                (!id.is_empty() && id.len() <= 1024 && !id.contains(char::is_control))
                    .then(|| id.to_owned())
            })?,
            "projectHash" => read(map, &mut self.project, |s| {
                serde_json::from_str::<String>(s)
                    .ok()
                    .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            })?,
            "directories" => read(map, &mut self.directories, |s| {
                serde_json::from_str(s).unwrap_or_default()
            })?,
            "summary" if labels => read(map, &mut self.summary, |s| {
                serde_json::from_str::<String>(s)
                    .unwrap_or_default()
                    .chars()
                    .take(1024)
                    .collect()
            })?,
            _ => {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(in crate::collect::native) struct Scope {
    session: Option<String>,
    #[serde(default)]
    withdrawn: bool,
    project: Option<String>,
    workspace: Option<String>,
    // Markers are path-specific. Only recording metadata belongs in the
    // cursor, which JSONL aliases share by physical file identity.
    #[serde(skip)]
    marker: Option<String>,
}

impl Scope {
    fn match_path(&self, path: &str) -> Option<String> {
        let project = self.project.as_ref()?;
        if path.contains(char::is_control) || !Path::new(path).is_absolute() {
            return None;
        }
        let hash = project_hash(path)?;
        (project == &fingerprint(Source::Gemini, "project", &hash))
            .then(|| fingerprint(Source::Gemini, "directory", path))
    }

    pub(super) fn update(&mut self, meta: &Metadata) {
        if let Some(id) = &meta.session {
            let session = id
                .as_deref()
                .map(|s| fingerprint(Source::Gemini, "session", s));
            // A recording with contradictory IDs cannot identify an origin,
            // even if the usage revision winner happens to come from it.
            self.withdrawn = session.is_none();
            if let Some(key) = session {
                let existing = self.session.get_or_insert_with(|| key.clone());
                if existing != &key {
                    existing.clear();
                }
            }
        }
        if let Some(hash) = &meta.project {
            let key = hash
                .as_deref()
                .map(|s| fingerprint(Source::Gemini, "project", s));
            if self.project != key {
                self.project = key;
                self.workspace = None;
            }
        }
        if let Some(dirs) = &meta.directories {
            self.workspace = dirs.iter().find_map(|dir| self.match_path(dir));
        }
    }

    fn marker(&self, path: &Path) -> Option<(String, String)> {
        self.project.as_ref()?;
        let chats = path.ancestors().find(|dir| {
            dir.file_name()
                .is_some_and(|s| s.eq_ignore_ascii_case("chats"))
        })?;
        let file = chats.parent()?.join(".project_root");
        let info = file.symlink_metadata().ok()?;
        if !info.is_file() || info.len() > 128 * 1024 {
            return None;
        }
        let mut root = String::new();
        File::open(file)
            .ok()?
            .take(128 * 1024)
            .read_to_string(&mut root)
            .ok()?;
        let root = root.trim_end_matches(['\r', '\n']);
        Some((self.match_path(root)?, root.to_owned()))
    }

    fn marker_project(&self) -> Option<&str> {
        if self.withdrawn
            || self.workspace.is_some()
            || self.session.as_deref().is_none_or(str::is_empty)
        {
            return None;
        }
        self.project.as_deref()
    }

    pub(in crate::collect::native) fn current(
        &self,
        path: &Path,
        path_key: &str,
        store: &Store,
    ) -> rusqlite::Result<bool> {
        let Some(project) = self.marker_project() else {
            return Ok(true);
        };
        Ok(store.gemini_marker(path_key, project)? == self.marker(path).map(|(key, _)| key))
    }

    pub(in crate::collect::native) fn resolve(
        &mut self,
        path: &Path,
        transaction: &UsageBatch<'_>,
        file: &str,
        alias: &str,
        append: bool,
    ) -> rusqlite::Result<()> {
        let project = self.marker_project();
        let marker = project.and_then(|_| self.marker(path)).map(|(key, _)| key);
        self.marker =
            transaction.resolve_gemini_marker(file, alias, project, marker.as_deref(), append)?;
        Ok(())
    }

    pub(in crate::collect::native) fn attribution(&self) -> Attribution {
        if self.withdrawn {
            return Attribution::default();
        }
        Attribution {
            session: self.session.clone(),
            directory: self
                .session
                .as_ref()
                .filter(|s| !s.is_empty())
                .and(self.workspace.as_ref().or(self.marker.as_ref()))
                .cloned(),
        }
    }
}

// getProjectHash() hashes the exact UTF-8 project root. No case folding,
// path normalization, guessing from a slug or probing the project itself.
#[cfg(windows)]
fn project_hash(path: &str) -> Option<String> {
    use std::fmt::Write;
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let mut digest = [0u8; 32];
    let len = u32::try_from(path.len()).ok()?;
    // SAFETY: the input is valid for len bytes and the output is an
    // exclusive SHA-256 digest buffer. The pseudo handle needs no closing.
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null(),
            0,
            path.as_ptr(),
            len,
            digest.as_mut_ptr(),
            digest.len() as u32,
        )
    };
    if status < 0 {
        return None;
    }
    let mut result = String::with_capacity(64);
    for byte in digest {
        write!(result, "{byte:02x}").ok()?;
    }
    Some(result)
}

#[cfg(not(windows))]
fn project_hash(_: &str) -> Option<String> {
    None
}

#[derive(Default)]
struct Labels {
    scope: Scope,
    session: Option<String>,
    title: Option<String>,
    workspace: Option<String>,
}

impl Labels {
    fn apply(&mut self, meta: Metadata) {
        self.scope.update(&meta);
        if let Some(id) = meta.session {
            self.session = id;
        }
        if let Some(value) = meta.summary {
            self.title = Some(value);
        }
        if let Some(dirs) = meta.directories {
            self.workspace = dirs
                .into_iter()
                .find(|path| self.scope.match_path(path).is_some());
        }
    }
}

// Permit cancellation even inside an unusually large legacy snapshot.
struct Cancellable<'a, R>(R, &'a mut dyn FnMut() -> bool);
impl<R: Read> Read for Cancellable<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.1() {
            return Err(io::Error::other("cancelled"));
        }
        self.0.read(bytes)
    }
}

fn read_labels(
    path: &Path,
    jsonl: bool,
    should_yield: &mut impl FnMut() -> bool,
) -> Option<Labels> {
    let file = File::open(path).ok()?;
    let mut remaining = file.metadata().ok()?.len();
    let mut reader = BufReader::new(Cancellable(file.take(remaining), should_yield));
    let mut result = Labels::default();
    if jsonl {
        let mut line = Vec::new();
        let mut first = true;
        while let Some((size, oversized)) = read_line(&mut reader, &mut line, remaining).ok()? {
            remaining -= size;
            let strip_bom = std::mem::take(&mut first);
            if oversized {
                continue;
            }
            let line = if strip_bom {
                line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
            } else {
                &line
            };
            let Ok(message) = serde_json::from_slice::<Message>(line) else {
                continue;
            };
            if !message.kind.is_empty() || !message.id.is_empty() {
                continue;
            }
            let meta = if let Some(checkpoint) = message.checkpoint {
                parse_document(checkpoint.get().as_bytes(), 0, None, true, true)
                    .ok()
                    .flatten()
            } else {
                Metadata::header(line, true)
            };
            if let Some(meta) = meta {
                result.apply(meta);
            }
        }
    } else {
        result.apply(parse_document(reader, 0, None, false, true).ok()??);
    }
    Some(result)
}

pub(in crate::collect) fn labels(
    reader: &ReportReader,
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
    let Ok(mut files) = reader.gemini_label_files(wanted, directories) else {
        return;
    };
    if files.is_empty() {
        return;
    }
    let roots = if configured.trim().is_empty() {
        roots()
    } else {
        vec![configured.trim().into()]
    };
    let mut names = BTreeMap::new();
    for root in roots {
        let explicit = root.is_file();
        let mut visit = |path: std::path::PathBuf, _: &mut SourceStats| {
            if files.is_empty() || should_yield() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let Some(format) = text_format(Source::Gemini, &path, explicit) else {
                return Ok(());
            };
            if !files.remove(&file_key(Source::Gemini, &path)) {
                return Ok(());
            }
            let jsonl = matches!(format, Format::GeminiJsonl);
            let Some(label) = read_labels(&path, jsonl, &mut should_yield) else {
                return Ok(());
            };
            if !directories.is_empty()
                && let Some(raw) = label
                    .workspace
                    .or_else(|| label.scope.marker(&path).map(|(_, root)| root))
                && let Some(key) = label.scope.match_path(&raw)
                && directories.contains(key.as_str())
            {
                offer_directory(&raw);
            }
            if let (Some(id), Some(key), Some(title)) =
                (label.session, label.scope.session, label.title)
                && wanted.contains(key.as_str())
            {
                // A JSONL upgrade supersedes its JSON snapshot. Explicitly
                // cleared summaries must also win over older copies.
                let rank = (jsonl, path.metadata().and_then(|m| m.modified()).ok(), path);
                let candidate = (rank, id, title);
                if names.get(&key).is_none_or(|old| &candidate > old) {
                    names.insert(key, candidate);
                }
            }
            Ok(())
        };
        let mut stats = SourceStats::default();
        let result = if explicit {
            visit(root, &mut stats)
        } else {
            visit_directory(&root, &mut stats, &mut visit)
        };
        if result.is_err() {
            break;
        }
    }
    for (_, id, title) in names.into_values() {
        if !title.trim().is_empty() {
            offer(&id, &title);
        }
    }
}
