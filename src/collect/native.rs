mod antigravity;
mod gemini;
mod opencode;
#[cfg(test)]
mod tests;

use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use super::{
    BATCH_BYTES, BATCH_EVENTS, READ_BUFFER, ScanError, SourceStats, archive_stamp,
    complete_line_end, extend_hash, file_key, hash_bytes, metadata, read_line,
    rollouts::{Fingerprint, file_id},
    time_stamp, visit_directory,
};
use crate::domain::{Cursor, Source, Tokens, UsageEvent};
use crate::ingestion::GeminiFormat;
use crate::store::{Store, UsageBatch};

pub(super) fn sync(
    source: Source,
    configured: &str,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    let configured = configured.trim();
    if source == Source::OpenCode {
        return opencode::sync(configured, store, stats, progress);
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
        return scan_jsonl(&mut file, source, path, store, stats, progress);
    }
    let stamp = archive_stamp(&file)?;
    let length = file.metadata()?.len();
    let prefix = match format {
        Format::OpenCodeJson => "snapshot:opencode-fees-v2:",
        _ => "snapshot:",
    };
    let stamp = format!("{prefix}{stamp}");
    let key = file_key(source, path);
    if let Some(saved) = store.cursor(&key)?
        && saved.guard == stamp
    {
        // The size, timestamps and end blocks do not cover edits in the
        // middle of a snapshot. Old cursors without a digest are rechecked.
        if matches!(format, Format::OpenCodeJson)
            || (saved.offset == length
                && serde_json::from_str::<Fingerprint>(&saved.state).ok()
                    == Some(Fingerprint::default().through(&mut file, length)?))
        {
            return Ok(());
        }
    }
    let revision = revision_for_file(&file)?;
    let revision = match format {
        Format::GeminiJson => GeminiFormat::Snapshot.revision(revision),
        _ => revision,
    };
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(
        READ_BUFFER,
        SnapshotReader {
            input: file.take(length),
            fingerprint: Fingerprint::default(),
        },
    );
    let mut batch = Batch::new(store, stats, progress, key)?;
    let complete = match format {
        Format::OpenCodeJson => opencode::legacy(&mut reader, path, &mut batch),
        Format::GeminiJson => gemini::document(&mut reader, revision, &mut batch),
        Format::GeminiJsonl | Format::AntigravityJsonl => unreachable!(),
    }?;
    if !complete {
        return Ok(());
    }
    let mut current = File::open(path)?;
    if matches!(format, Format::GeminiJson)
        && reader.get_ref().fingerprint != Fingerprint::default().through(&mut current, length)?
    {
        return Err(ScanError::File);
    }
    if format!("{prefix}{}", archive_stamp(&current)?) != stamp {
        return Err(ScanError::File);
    }
    let state = if matches!(format, Format::GeminiJson) {
        serde_json::to_string(&reader.get_ref().fingerprint).map_err(io::Error::other)?
    } else {
        String::new()
    };
    batch.finish(Cursor {
        offset: length,
        state,
        guard: stamp,
    })
}

struct SnapshotReader<R> {
    input: io::Take<R>,
    fingerprint: Fingerprint,
}

impl<R: Read> Read for SnapshotReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buffer)?;
        self.fingerprint.include(&buffer[..count]);
        Ok(count)
    }
}

const JSONL_V1: &str = "jsonl-v1:";
const ANTIGRAVITY_STATE: &str = "jsonl-v2:";

#[derive(Default, Deserialize, Serialize)]
struct LogState {
    prefix: Fingerprint,
    antigravity: antigravity::ModelContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_identity: Option<String>,
    // Keep the initial fallback scope even when a transcript is moved into
    // or out of .system_generated/logs. An absent scope means file identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder_session: Option<String>,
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

#[derive(Clone, Copy)]
struct LegacySnapshot {
    end: u64,
    revision: i64,
    incremental: bool,
}

fn scan_jsonl(
    file: &mut File,
    source: Source,
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let stamp = format!("snapshot:{}", archive_stamp(file)?);
    let size = file.metadata()?.len();
    let id = file_id(file);
    let key = jsonl_key(source, path, id.as_deref());
    let old_key = file_key(source, path);
    let is_gemini = source == Source::Gemini;
    let version = if is_gemini {
        JSONL_V1
    } else {
        ANTIGRAVITY_STATE
    };
    let current_cursor = store.cursor(&key)?;
    let known_file = current_cursor.is_some();
    let (saved, path_cursor) = match current_cursor {
        Some(cursor) => (cursor, false),
        None if old_key != key => match store.cursor(&old_key)? {
            Some(cursor) => (cursor, true),
            None => (Cursor::default(), false),
        },
        None => (Cursor::default(), false),
    };
    let previous = saved
        .state
        .strip_prefix(version)
        .and_then(|state| serde_json::from_str::<LogState>(state).ok())
        .filter(|state| state.file_identity.is_none() || state.file_identity == id);
    let verified = if let Some(state) = &previous {
        state.prefix.length() == saved.offset
            && saved.offset <= size
            && Fingerprint::default().through(file, saved.offset)? == state.prefix
    } else {
        false
    };
    let last_location = if is_gemini {
        store.gemini_location(&old_key)?
    } else {
        None
    };
    let bind_location = is_gemini && (path_cursor || last_location.as_deref() != Some(&key));
    if verified && !path_cursor && !bind_location && saved.guard == stamp {
        return Ok(());
    }
    let legacy = if !saved.state.starts_with(version) {
        prior_snapshot(&saved, &stamp, file, size)?
    } else {
        None
    };
    let folder = if !is_gemini && (path_cursor || previous.is_none()) {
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
        GeminiFormat::JsonLines.revision(legacy.map_or(revision, |prior| prior.revision))
    } else {
        revision
    };
    let start = if !is_gemini && state.antigravity.read_changes(file, length, offset)? {
        0
    } else {
        offset
    };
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
    let mut batch = Batch::new(store, stats, progress, key)?;
    if path_cursor && (is_gemini || verified || legacy.is_some()) {
        batch.transaction.retire_path_cursor(&old_key)?;
    }
    if bind_location {
        let inherit = if path_cursor {
            Some(old_key.as_str())
        } else if known_file {
            None
        } else {
            Some(last_location.as_deref().unwrap_or(&old_key))
        };
        batch
            .transaction
            .bind_gemini_location(&old_key, &batch.key, inherit)?;
    }
    batch.observe_gemini = is_gemini;
    let end = if !is_gemini {
        let identity = id.as_deref().unwrap_or(&batch.key).to_owned();
        antigravity::transcript(
            &mut reader,
            length,
            start,
            revision,
            antigravity::Session::new(path, &identity, state.folder_session.as_deref(), legacy),
            &mut state.antigravity,
            &mut batch,
        )?
    } else {
        gemini::append_log(&mut reader, length, start, revision, &mut batch)?
    };
    state.prefix = reader.into_inner().fingerprint;
    if end != length || state.prefix.length() != end {
        return Err(ScanError::File);
    }
    // A live writer may append during parsing. Commit only our original
    // complete lines after verifying that none of their bytes changed.
    let mut current = File::open(path)?;
    if file_id(&current) != id
        || Fingerprint::default().through(&mut current, end)? != state.prefix
        || (format!("snapshot:{}", archive_stamp(&current)?) != stamp
            && current.metadata()?.len() <= size)
    {
        return Err(ScanError::File);
    }
    let json = serde_json::to_string(&state)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    batch.finish(Cursor {
        offset: end,
        state: format!("{version}{json}"),
        guard: stamp,
    })
}

fn prior_snapshot(
    saved: &Cursor,
    current: &str,
    file: &mut File,
    length: u64,
) -> io::Result<Option<LegacySnapshot>> {
    fn parts(stamp: &str) -> Option<(&str, &str, &str)> {
        let (size, rest) = stamp.strip_prefix("snapshot:")?.split_once(':')?;
        let (modified, guard) = rest.split_once(':')?;
        Some((size, modified, guard))
    }
    let Some((size, modified, guard)) = parts(&saved.guard) else {
        return Ok(None);
    };
    let Some(revision) = u128::from_str_radix(modified, 16)
        .ok()
        .and_then(|nanos| i64::try_from(nanos / 1_000).ok())
    else {
        return Ok(None);
    };
    if let Some(v1) = saved.state.strip_prefix(JSONL_V1) {
        // Each old append had its own revision. Only the complete prefix
        // proved by the old cursor can explain rows from earlier appends.
        let Ok(prior) = serde_json::from_str::<LogState>(v1) else {
            return Ok(None);
        };
        if saved.offset == 0
            || saved.offset > length
            || saved.offset != prior.prefix.length()
            || Fingerprint::default().through(file, saved.offset)? != prior.prefix
        {
            return Ok(None);
        }
        return Ok(Some(LegacySnapshot {
            end: saved.offset,
            revision,
            incremental: true,
        }));
    }
    if !saved.state.is_empty() || !parts(current).is_some_and(|(n, _, g)| size == n && guard == g) {
        return Ok(None);
    }
    Ok(Some(LegacySnapshot {
        end: complete_line_end(file, 0, saved.offset.min(length))?,
        revision,
        incremental: false,
    }))
}

fn gemini_projection(event: &UsageEvent) -> u64 {
    let mut hash = hash_bytes(&event.timestamp.to_le_bytes());
    let tokens = event.tokens;
    for count in [
        tokens.input,
        tokens.output,
        tokens.total,
        tokens.cache_read,
        tokens.cache_write,
        tokens.cache_write_extended,
    ] {
        hash = extend_hash(hash, &[u8::from(count.is_some())]);
        if let Some(count) = count {
            hash = extend_hash(hash, &count.to_le_bytes());
        }
    }
    event
        .model
        .as_deref()
        .map_or(hash, |model| extend_hash(hash, model.as_bytes()))
}

fn revision_for_file(file: &File) -> io::Result<i64> {
    let nanos = time_stamp(file.metadata()?.modified().ok());
    // A microsecond stamp preserves write order for append-only transcripts.
    Ok(i64::try_from(nanos / 1_000).unwrap_or(i64::MAX))
}

struct Batch<'a> {
    transaction: UsageBatch<'a>,
    stats: &'a mut SourceStats,
    progress: &'a mut dyn FnMut(&SourceStats),
    key: String,
    events: Vec<UsageEvent>,
    buffered_bytes: usize,
    pending_changes: usize,
    observe_gemini: bool,
}

impl<'a> Batch<'a> {
    fn new(
        store: &'a mut Store,
        stats: &'a mut SourceStats,
        progress: &'a mut dyn FnMut(&SourceStats),
        key: String,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            transaction: store.begin_batch()?,
            stats,
            progress,
            key,
            events: Vec::with_capacity(BATCH_EVENTS),
            buffered_bytes: 0,
            pending_changes: 0,
            observe_gemini: false,
        })
    }

    fn push(&mut self, event: UsageEvent) -> Result<(), ScanError> {
        self.buffered_bytes += event.key.len() + event.model.as_ref().map_or(0, String::len);
        self.events.push(event);
        if self.events.len() >= BATCH_EVENTS || self.buffered_bytes >= BATCH_BYTES as usize {
            self.flush()?;
            (self.progress)(self.stats);
        }
        Ok(())
    }

    fn skip(&mut self) {
        self.stats.skipped += 1;
    }

    // Flush bounded chunks without publishing a partial file or changing
    // its cursor. Dropping the transaction discards an invalid snapshot.
    fn flush(&mut self) -> Result<(), ScanError> {
        if self.observe_gemini {
            self.transaction
                .stage_gemini(&self.events, gemini_projection)?;
        } else {
            self.pending_changes += self.transaction.write(&self.events)?;
        }
        self.events.clear();
        self.buffered_bytes = 0;
        Ok(())
    }

    fn finish(mut self, cursor: Cursor) -> Result<(), ScanError> {
        self.flush()?;
        if self.observe_gemini {
            self.pending_changes += self.transaction.publish_gemini(&self.key)?;
        }
        self.transaction.commit(&self.key, &cursor)?;
        self.stats.changes += self.pending_changes;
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

fn disjoint_tokens(
    fresh: Option<u64>,
    output: Option<u64>,
    read: u64,
    write: u64,
) -> Option<Tokens> {
    let input = match fresh {
        Some(fresh) => Some(fresh.checked_add(read)?.checked_add(write)?),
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
        cache_read: Some(read),
        cache_write: Some(write),
        ..Tokens::default()
    })
}
