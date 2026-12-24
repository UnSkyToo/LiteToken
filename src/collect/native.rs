pub(super) mod antigravity;
pub(super) mod gemini;
pub(super) mod opencode;
#[cfg(test)]
mod tests;

use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::DateTime;
use serde::{Deserialize, Serialize};

#[cfg(not(test))]
use super::change::stamp as change_stamp;
use super::{
    BATCH_BYTES, BATCH_EVENTS, READ_BUFFER, ScanError, SourceStats, archive_stamp,
    complete_line_end, file_key, metadata, read_line,
    rollouts::{Fingerprint, file_id},
    time_stamp, visit_directory,
};
use crate::domain::{Cursor, Source, Tokens, UsageEvent};
use crate::ingestion::GeminiFormat;
use crate::ingestion::cursor::{
    ANTIGRAVITY_STATE, JSONL_V1, LogState, MAX_BLOCKS, MessageProof, SnapshotState,
};
use crate::store::{Store, UsageBatch};
#[cfg(test)]
use tests::incremental::change_stamp;

#[cfg(test)]
pub(super) fn sync(
    source: Source,
    configured: &str,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    sync_cached(source, configured, store, stats, &mut None, progress)
}

pub(super) fn sync_cached(
    source: Source,
    configured: &str,
    store: &mut Store,
    stats: &mut SourceStats,
    watch: &mut Option<opencode::WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    let configured = configured.trim();
    if source == Source::OpenCode {
        return opencode::sync(configured, store, stats, watch, progress);
    }
    let discovered = match source {
        Source::Gemini => gemini::roots(),
        Source::Antigravity => antigravity::roots(),
        _ => Vec::new(),
    };
    let roots = if configured.is_empty() {
        discovered
    } else {
        vec![PathBuf::from(configured)]
    };
    stats.record_roots(&roots);
    for root in roots {
        let Some(info) = metadata(&root, stats) else {
            continue;
        };
        stats.found = true;
        if info.is_file() {
            if let Some(format) = text_format(source, &root, true) {
                import(source, format, &root, store, stats, progress)?;
            }
        } else if info.is_dir() {
            let mut discover = |entry: PathBuf, stats: &mut SourceStats| {
                if let Some(format) = text_format(source, &entry, false) {
                    import(source, format, &entry, store, stats, progress)?;
                }
                Ok(())
            };
            visit_directory(&root, stats, &mut discover)?;
        }
    }
    if source == Source::Gemini {
        stats.conflicts = store.gemini_conflicts()?;
    } else if source == Source::Antigravity {
        store.refresh_antigravity_workspaces(antigravity::workspaces(configured))?;
    }
    Ok(())
}

pub(super) fn home() -> Option<PathBuf> {
    nonempty_env("USERPROFILE").or_else(|| nonempty_env("HOME"))
}

fn nonempty_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[derive(Clone, Copy)]
enum Format {
    OpenCodeJson,
    GeminiJson,
    GeminiJsonl,
    AntigravityJsonl,
}

fn text_format(source: Source, path: &Path, explicit_file: bool) -> Option<Format> {
    let name = path.file_name()?.to_str()?;
    let ext = path.extension()?.to_str()?;
    let under_gemini_chats = path.ancestors().any(|dir| {
        dir.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("chats"))
    });
    match source {
        Source::Gemini if explicit_file || name.starts_with("session-") || under_gemini_chats => {
            if ext.eq_ignore_ascii_case("jsonl") {
                Some(Format::GeminiJsonl)
            } else if ext.eq_ignore_ascii_case("json") {
                Some(Format::GeminiJson)
            } else {
                None
            }
        }
        Source::Antigravity
            if name.eq_ignore_ascii_case("transcript_full.jsonl")
                || (explicit_file && ext.eq_ignore_ascii_case("jsonl")) =>
        {
            Some(Format::AntigravityJsonl)
        }
        _ => None,
    }
}

fn import(
    source: Source,
    format: Format,
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    stats.files += 1;
    complete_file_result(
        scan_file(source, format, path, store, stats, progress),
        stats,
    )
}

fn complete_file_result(
    result: Result<(), ScanError>,
    stats: &mut SourceStats,
) -> rusqlite::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(ScanError::File) => {
            stats.io_errors += 1;
            Ok(())
        }
        Err(ScanError::Database(error)) => Err(error),
    }
}

fn scan_file(
    source: Source,
    format: Format,
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let mut file = File::open(path)?;
    if matches!(format, Format::GeminiJsonl | Format::AntigravityJsonl) {
        return scan_jsonl(&mut file, source, path, store, stats, progress, false);
    }
    let before = if matches!(format, Format::GeminiJson) {
        change_stamp(&file)
    } else {
        None
    };
    let stamp = archive_stamp(&file)?;
    let length = file.metadata()?.len();
    let prefix = match format {
        Format::OpenCodeJson => "snapshot:opencode:",
        _ => "snapshot:",
    };
    let stamp = format!("{prefix}{stamp}");
    let key = file_key(source, path);
    let saved = store.cursor(&key)?;
    let mut observation = None;
    let mut revision = 0;
    if matches!(format, Format::GeminiJson) {
        let identity = snapshot_identity(&file, &key);
        revision = revision_for_file(&file)?;
        if let Some(mut saved) = saved
            && saved.offset == length
            && let Ok(mut state) = serde_json::from_str::<SnapshotState>(&saved.state)
            && state.fingerprint.length() == length
        {
            let same_location = saved.guard == stamp
                && store.gemini_location(&key)?.as_ref() == Some(&identity)
                && state.gemini.current(path, &key, store)?;
            if same_location && !stats.verify_contents && unchanged(&file, &before, &state.change) {
                return Ok(());
            }
            if state.fingerprint == fingerprint(&mut file, length)? {
                if same_location {
                    if let Some(stamp) = confirmed_change(&file, &before) {
                        state.change = Some(stamp);
                        saved.state = serde_json::to_string(&state).map_err(io::Error::other)?;
                        store.begin_batch()?.commit(&key, &saved)?;
                    }
                    return Ok(());
                }
                // A touch or a changed project marker alone cannot promote unchanged usage.
                revision = snapshot_micros(&saved.guard).unwrap_or(revision);
            }
        }
        revision = GeminiFormat::Snapshot.revision(revision);
        observation = Some(identity);
    } else if let Some(saved) = saved
        && saved.guard == stamp
        && saved.offset == length
        && let Ok(prefix) = serde_json::from_str::<Fingerprint>(&saved.state)
        && prefix.length() == length
        && prefix == fingerprint(&mut file, length)?
    {
        return Ok(());
    }
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(
        READ_BUFFER,
        SnapshotReader {
            input: file.take(length),
            fingerprint: Fingerprint::default(),
        },
    );
    let mut batch = Batch::new(store, stats, progress, key);
    if let Some(identity) = observation {
        batch.binding = Some((batch.key.clone(), identity.clone()));
        batch.observe_gemini = Some((identity, batch.key.clone()));
    }
    let complete = match format {
        Format::OpenCodeJson => opencode::json_message(&mut reader, length, path, &mut batch),
        Format::GeminiJson => gemini::document(&mut reader, revision, &mut batch),
        Format::GeminiJsonl | Format::AntigravityJsonl => unreachable!(),
    }?;
    if !complete {
        return Ok(());
    }
    let mut current = File::open(path)?;
    if let Some((identity, _)) = &batch.observe_gemini
        && (*identity != snapshot_identity(&current, &batch.key)
            || reader.get_ref().fingerprint != fingerprint(&mut current, length)?)
    {
        return Err(ScanError::File);
    }
    if format!("{prefix}{}", archive_stamp(&current)?) != stamp {
        return Err(ScanError::File);
    }
    let state = if matches!(format, Format::GeminiJson) {
        serde_json::to_string(&SnapshotState {
            fingerprint: reader.get_ref().fingerprint,
            change: confirmed_change(&current, &before),
            gemini: batch.gemini.clone(),
        })
        .map_err(io::Error::other)?
    } else {
        let prefix = reader.get_ref().fingerprint;
        // Oversized messages are skipped without reading unbounded input.
        if prefix.length() != length {
            return Ok(());
        }
        if fingerprint(&mut current, length)? != prefix {
            return Err(ScanError::File);
        }
        serde_json::to_string(&prefix).map_err(io::Error::other)?
    };
    batch.finish(
        path,
        Cursor {
            offset: length,
            state,
            guard: stamp,
        },
    )
}

fn snapshot_identity(file: &File, key: &str) -> String {
    file_id(file).map_or_else(|| key.to_owned(), |id| format!("gemini:json:{id}"))
}

// Sample on both sides of reading the file (even just the guard). A missing
// stamp requires content verification and cannot authorize a later shortcut.
fn confirmed_change(file: &File, before: &Option<String>) -> Option<String> {
    let expected = before.as_ref()?;
    change_stamp(file)
        .filter(|now| now == expected)
        .map(|stamp| super::change::verified(&stamp))
}

fn unchanged(file: &File, before: &Option<String>, saved: &Option<String>) -> bool {
    matches!((before, saved), (Some(now), Some(previous))
        if super::change::reusable(previous, now) && change_stamp(file).as_ref() == Some(now))
}

fn fingerprint(file: &mut File, length: u64) -> io::Result<Fingerprint> {
    let result = Fingerprint::default().through(file, length)?;
    #[cfg(test)]
    tests::incremental::record_bytes(result.length());
    Ok(result)
}

struct SnapshotReader<R> {
    input: io::Take<R>,
    fingerprint: Fingerprint,
}

impl<R: Read> Read for SnapshotReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buffer)?;
        #[cfg(test)]
        tests::incremental::record_bytes(count as u64);
        self.fingerprint.include(&buffer[..count]);
        Ok(count)
    }
}

fn jsonl_key(source: Source, path: &Path, id: Option<&str>) -> String {
    id.map_or_else(
        || {
            let canonical = std::fs::canonicalize(path).ok();
            file_key(source, canonical.as_deref().unwrap_or(path))
        },
        |id| format!("{}:file:{id}", source.id()),
    )
}

fn scan_jsonl(
    file: &mut File,
    source: Source,
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
    replay_gemini: bool,
) -> Result<(), ScanError> {
    let before = change_stamp(file);
    let stamp = format!("snapshot:{}", archive_stamp(file)?);
    let size = file.metadata()?.len();
    let id = file_id(file);
    let key = jsonl_key(source, path, id.as_deref());
    let path_key = file_key(source, path);
    let is_gemini = source == Source::Gemini;
    let version = if is_gemini {
        JSONL_V1
    } else {
        ANTIGRAVITY_STATE
    };
    let mut saved = store.cursor(&key)?.unwrap_or_default();
    let parsed = saved
        .state
        .strip_prefix(version)
        .map(serde_json::from_str::<LogState>)
        .transpose()
        .map_err(|_| ScanError::File)?;
    if parsed
        .as_ref()
        .is_some_and(|state| state.prefix.length() != saved.offset)
    {
        return Err(ScanError::File);
    }
    let mut previous = parsed
        .filter(|state| state.file_identity == id)
        .filter(|state| !is_gemini || (!replay_gemini && state.gemini.is_some()));
    let last_location = if is_gemini {
        store.gemini_location(&path_key)?
    } else {
        None
    };
    let bind_location = is_gemini && last_location.as_deref() != Some(&key);
    let same_location = !bind_location
        && saved.guard == stamp
        && match previous.as_ref().and_then(|s| s.gemini.as_ref()) {
            Some(scope) if is_gemini => scope.current(path, &path_key, store)?,
            _ => true,
        };
    let mut model_prefix = None;
    let mut backfill_layout = false;
    let mut tentative = false;
    let verified = if let Some(state) = &mut previous
        && saved.offset <= size
    {
        backfill_layout = !is_gemini
            && state
                .antigravity
                .needs_layout(path, state.folder_session.as_deref());
        if !backfill_layout
            && same_location
            && saved.offset == size
            && !stats.verify_contents
            && unchanged(file, &before, &state.change)
        {
            return Ok(());
        }
        // An append can be parsed speculatively. Seed its digest with the
        // *committed* prefix and compare against every byte on a fresh handle
        // before publication. No metadata-only assumption about the middle.
        tentative = !replay_gemini
            && !backfill_layout
            && saved.offset > 0
            && size > saved.offset
            && complete_line_end(file, saved.offset, size)? > saved.offset;
        let verified = tentative || fingerprint(file, saved.offset)? == state.prefix;
        if verified
            && !tentative
            && !backfill_layout
            && same_location
            && complete_line_end(file, saved.offset, size)? == saved.offset
        {
            if let Some(stamp) = confirmed_change(file, &before) {
                state.change = Some(stamp);
                let json = serde_json::to_string(state).map_err(io::Error::other)?;
                saved.state = format!("{version}{json}");
                store.begin_batch()?.commit(&key, &saved)?;
            }
            return Ok(());
        }
        verified
    } else {
        false
    };
    let folder = if !is_gemini && previous.is_none() {
        antigravity::folder_session(path).map(str::to_owned)
    } else {
        previous.as_ref().and_then(|old| old.folder_session.clone())
    };
    let mut state = previous.filter(|_| verified).unwrap_or_default();
    let offset = state.prefix.length();
    let length = complete_line_end(file, offset, size)?;
    state.file_identity = id.clone();
    state.folder_session = folder;
    let revision = revision_for_file(file)?;
    let revision = if is_gemini {
        GeminiFormat::JsonLines.revision(revision)
    } else {
        revision
    };
    let start = if !is_gemini
        && state.antigravity.read_changes(
            file,
            length,
            offset,
            &mut model_prefix,
            snapshot_micros(&saved.guard),
        )? {
        0
    } else {
        offset
    };
    if tentative && start == 0 {
        // A retroactive model switch depends on the old context. Recheck
        // it before allowing that context to influence a full replay.
        return scan_jsonl(file, source, path, store, stats, progress, true);
    }
    let prior_skipped = stats.skipped;
    let mut batch = Batch::new(store, stats, progress, key);
    // A move into the standard layout can supply a session without changing usage.
    if backfill_layout
        && start > 0
        && let Some(folder) = state.folder_session.as_deref()
    {
        antigravity::backfill_layout(file, state.prefix, folder, &mut batch)?;
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(
        READ_BUFFER,
        SnapshotReader {
            input: (&mut *file).take(length - start),
            fingerprint: if start == 0 {
                Fingerprint::default()
            } else {
                state.prefix
            },
        },
    );
    if bind_location {
        batch.binding = Some((path_key.clone(), batch.key.clone()));
    }
    batch.observe_gemini = is_gemini.then(|| (batch.key.clone(), path_key));
    let end = if !is_gemini {
        let identity = id.as_deref().unwrap_or(&batch.key).to_owned();
        antigravity::transcript(
            &mut reader,
            length,
            start,
            revision,
            antigravity::Session::new(
                path,
                &identity,
                state.folder_session.as_deref(),
                model_prefix,
            ),
            &mut state.antigravity,
            &mut batch,
        )?
    } else {
        let skipped = batch.stats.skipped;
        batch.gemini = state.gemini.take().unwrap_or_default();
        let previous = batch.gemini.clone();
        let end = gemini::append_log(&mut reader, length, start, revision, &mut batch)?;
        if start > 0 && previous != batch.gemini {
            // Metadata belongs to the whole conversation. A late header
            // must also cover messages before the cursor. Restart once,
            // discarding the staged suffix and its diagnostics together.
            batch.stats.skipped = skipped;
            drop(batch);
            drop(reader);
            return scan_jsonl(file, source, path, store, stats, progress, true);
        }
        batch.gemini_append = start > 0;
        state.gemini = Some(batch.gemini.clone());
        end
    };
    state.prefix = reader.into_inner().fingerprint;
    if end != length || state.prefix.length() != end {
        return Err(ScanError::File);
    }
    // A live writer may append during parsing. Commit only our original
    // complete lines after verifying that none of their bytes changed.
    let mut current = File::open(path)?;
    if file_id(&current) != id {
        return Err(ScanError::File);
    }
    if fingerprint(&mut current, end)? != state.prefix {
        if tentative
            && current.metadata()?.len() == size
            && format!("snapshot:{}", archive_stamp(&current)?) == stamp
        {
            // A correction and an append arrived together. Discard both
            // the tentative records and diagnostics. At most one retry.
            drop(batch);
            stats.skipped = prior_skipped;
            return scan_jsonl(&mut current, source, path, store, stats, progress, true);
        }
        return Err(ScanError::File);
    }
    if format!("snapshot:{}", archive_stamp(&current)?) != stamp
        && current.metadata()?.len() <= size
    {
        return Err(ScanError::File);
    }
    // A concurrent append can leave the prefix valid but the file longer.
    // Never associate the new file's stamp with that older boundary.
    state.change = confirmed_change(&current, &before);
    let json = serde_json::to_string(&state)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    batch.finish(
        path,
        Cursor {
            offset: end,
            state: format!("{version}{json}"),
            guard: stamp,
        },
    )
}

fn snapshot_micros(guard: &str) -> Option<i64> {
    let modified = guard.strip_prefix("snapshot:")?.split(':').nth(1)?;
    i64::try_from(u128::from_str_radix(modified, 16).ok()? / 1_000).ok()
}

fn revision_for_file(file: &File) -> io::Result<i64> {
    let nanos = time_stamp(file.metadata()?.modified().ok());
    // A microsecond stamp preserves write order for append-only transcripts.
    Ok(i64::try_from(nanos / 1_000).unwrap_or(i64::MAX))
}

#[derive(Serialize, Deserialize)]
enum Edit {
    Revise(UsageEvent, i64, Option<String>),
    KeepModel(String),
    Backfill(String, String),
    Session(usize, String),
}

#[derive(Default, Serialize, Deserialize)]
struct Chunk {
    events: Vec<UsageEvent>,
    edits: Vec<Edit>,
}
impl Chunk {
    fn publish(
        self,
        tx: &UsageBatch<'_>,
        key: &str,
        gemini: bool,
        models: &mut bool,
    ) -> rusqlite::Result<usize> {
        if gemini {
            tx.stage_gemini(&self.events)?;
            return Ok(0);
        }
        let mut changes = 0;
        for edit in self.edits {
            match edit {
                Edit::Revise(event, revision, prior) => {
                    if !*models {
                        tx.begin_step_models()?;
                        *models = true;
                    }
                    tx.stage_step_model(key, &event, revision, prior.as_deref())?;
                }
                Edit::KeepModel(event) => {
                    if *models {
                        tx.keep_step_model(&event)?;
                    }
                }
                Edit::Backfill(event, session) => tx.backfill_step_session(&event, &session)?,
                Edit::Session(index, id) => tx.record_step_session(
                    self.events
                        .get(index)
                        .ok_or(rusqlite::Error::InvalidQuery)?,
                    &id,
                )?,
            }
        }
        if !self.events.is_empty() {
            // All model corrections concern the verified prefix. Publish
            // them before the first new response in the appended suffix.
            if std::mem::take(models) {
                changes += tx.publish_step_models()?;
            }
            changes += tx.write_from(&self.events, Some(key))?;
        }
        Ok(changes)
    }
}

struct Batch<'a> {
    store: &'a mut Store,
    stats: &'a mut SourceStats,
    progress: &'a mut dyn FnMut(&SourceStats),
    key: String,
    chunk: Chunk,
    staged: super::staging::Spool,
    buffered_bytes: usize,
    binding: Option<(String, String)>,
    json_message: Option<crate::ingestion::IngestEvent>,
    observe_gemini: Option<(String, String)>,
    gemini: gemini::Scope,
    gemini_append: bool,
}

impl<'a> Batch<'a> {
    fn new(
        store: &'a mut Store,
        stats: &'a mut SourceStats,
        progress: &'a mut dyn FnMut(&SourceStats),
        key: String,
    ) -> Self {
        Self {
            store,
            stats,
            progress,
            key,
            chunk: Chunk::default(),
            staged: Default::default(),
            buffered_bytes: 0,
            binding: None,
            json_message: None,
            observe_gemini: None,
            gemini: Default::default(),
            gemini_append: false,
        }
    }
    fn push(&mut self, event: UsageEvent) -> Result<(), ScanError> {
        self.buffered_bytes += event.key.len() + event.model.as_ref().map_or(0, String::len);
        self.chunk.events.push(event);
        self.flush_if_full()
    }
    fn edit(&mut self, edit: Edit) -> Result<(), ScanError> {
        self.buffered_bytes += match &edit {
            Edit::Revise(e, _, prior) => {
                e.key.len()
                    + e.model.as_ref().map_or(0, String::len)
                    + prior.as_ref().map_or(0, String::len)
            }
            Edit::KeepModel(key) => key.len(),
            Edit::Backfill(k, s) => k.len() + s.len(),
            _ => unreachable!(),
        };
        self.chunk.edits.push(edit);
        self.flush_if_full()
    }
    fn flush_if_full(&mut self) -> Result<(), ScanError> {
        if self.chunk.events.len() >= BATCH_EVENTS
            || self.chunk.edits.len() >= BATCH_EVENTS
            || self.buffered_bytes >= BATCH_BYTES as usize
        {
            self.staged.push(&self.chunk)?;
            self.chunk = Chunk::default();
            self.buffered_bytes = 0;
            (self.progress)(self.stats);
        }
        Ok(())
    }
    fn skip(&mut self) {
        self.stats.skipped += 1;
    }
    fn finish(mut self, path: &Path, cursor: Cursor) -> Result<(), ScanError> {
        let tx = self.store.begin_batch()?;
        if let Some((alias, file)) = &self.binding {
            tx.bind_gemini_location(alias, file)?;
        }
        let mut changes = 0;
        let mut models = false;
        let mut publish = |chunk: Chunk| {
            changes += chunk.publish(&tx, &self.key, self.observe_gemini.is_some(), &mut models)?;
            Ok(())
        };
        self.staged.replay(&mut publish)?;
        publish(self.chunk)?;
        if models {
            changes += tx.publish_step_models()?;
        }
        if let Some((file, alias)) = &self.observe_gemini {
            self.gemini
                .resolve(path, &tx, file, alias, self.gemini_append)?;
            changes +=
                tx.publish_gemini(file, alias, &self.gemini.attribution(), self.gemini_append)?;
        }
        if let Some(record) = self.json_message {
            changes += tx.write_opencode(&self.key, &[(record, 0)])?;
        }
        tx.commit(&self.key, &cursor)?;
        self.stats.changes += changes;
        (self.progress)(self.stats);
        Ok(())
    }
}

fn lines(
    reader: &mut impl BufRead,
    length: u64,
    mut offset: u64,
    batch: &mut Batch<'_>,
    mut parse: impl FnMut(&[u8], u64, &mut Batch<'_>) -> Result<(), ScanError>,
) -> Result<u64, ScanError> {
    let mut line = Vec::with_capacity(4096);
    while let Some((bytes, oversized)) = read_line(reader, &mut line, length - offset)? {
        if oversized {
            batch.skip();
        } else {
            if offset == 0 && line.starts_with(b"\xEF\xBB\xBF") {
                parse(&line[3..], offset + bytes, batch)?;
            } else {
                parse(&line, offset + bytes, batch)?;
            }
        }
        offset += bytes;
    }
    Ok(offset)
}

fn date_time(ts: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|ts| ts.timestamp())
}

fn usable_model(model: &str) -> Option<&str> {
    let model = model.trim();
    (!model.is_empty() && !model.eq_ignore_ascii_case("unknown")).then_some(model)
}

// Absence is distinct from a measured zero. Keep rejecting malformed
// present fields (including null) as the former u64 decoder did.
fn cache_read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

fn disjoint_tokens(
    fresh: Option<u64>,
    output: Option<u64>,
    read: Option<u64>,
    write: u64,
) -> Option<Tokens> {
    let input = match fresh {
        Some(fresh) => Some(
            fresh
                .checked_add(read.unwrap_or_default())?
                .checked_add(write)?,
        ),
        None => None,
    };
    let total = match (input, output) {
        (Some(input), Some(output)) => Some(input.checked_add(output)?),
        _ => None,
    };
    Some(Tokens {
        input,
        output,
        total,
        cache_read: read,
        cache_write: Some(write),
        ..Tokens::default()
    })
}
