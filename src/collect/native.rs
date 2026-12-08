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
    BATCH_EVENTS, READ_BUFFER, ScanError, SourceStats, archive_stamp, extend_hash, file_key,
    hash_bytes, metadata, read_line, rollouts::Fingerprint, time_stamp, visit_directory,
};
use crate::domain::{Cursor, Source, Tokens, UsageEvent};
use crate::store::{GEMINI_JSONL_PRIORITY, Store};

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
    let length = file.metadata()?.len();
    let stamp = archive_stamp(&file)?;
    let prefix = match format {
        Format::OpenCodeJson => "snapshot:opencode-fees-v2:",
        _ => "snapshot:",
    };
    let stamp = format!("{prefix}{stamp}");
    let key = file_key(source, path);
    if store
        .cursor(&key)?
        .is_some_and(|saved| saved.guard == stamp)
    {
        return Ok(());
    }
    let revision = revision_for_file(&file)?;
    let revision = match format {
        Format::GeminiJson => revision.min(GEMINI_JSONL_PRIORITY - 1),
        _ => revision,
    };
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file.take(length));
    let mut batch = Batch::new(store, stats, progress, key);
    let complete = match format {
        Format::OpenCodeJson => opencode::legacy(&mut reader, path, &mut batch),
        Format::GeminiJson => gemini::document(&mut reader, revision, &mut batch),
        Format::GeminiJsonl | Format::AntigravityJsonl => unreachable!(),
    }?;
    let stamp = if complete {
        let current = File::open(path)?;
        (format!("{prefix}{}", archive_stamp(&current)?) == stamp).then_some(stamp)
    } else {
        None
    };
    batch.finish(stamp.map(|guard| Cursor {
        offset: length,
        state: String::new(),
        guard,
    }))
}

const JSONL_STATE: &str = "jsonl-v1:";

#[derive(Default, Deserialize, Serialize)]
struct LogState {
    prefix: Fingerprint,
    antigravity: antigravity::ModelContext,
}

fn scan_jsonl(
    file: &mut File,
    source: Source,
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let length = file.metadata()?.len();
    let stamp = format!("snapshot:{}", archive_stamp(file)?);
    let key = file_key(source, path);
    let saved = store.cursor(&key)?.unwrap_or_default();
    let mut state = saved
        .state
        .strip_prefix(JSONL_STATE)
        .and_then(|state| serde_json::from_str::<LogState>(state).ok());
    if state.is_some() && saved.guard == stamp {
        return Ok(());
    }
    if let Some(prior) = &state
        && (prior.prefix.length() != saved.offset
            || saved.offset > length
            || Fingerprint::default().through(file, saved.offset)? != prior.prefix)
    {
        state = None;
    }
    let resumed = state.is_some();
    let mut state = state.unwrap_or_default();
    let offset = state.prefix.length();
    let is_gemini = source == Source::Gemini;
    let mut revision = revision_for_file(file)?;
    if is_gemini {
        // The previous importer kept a physical stamp but no complete prefix
        // digest. When that stamp still matches, retain its observation time.
        if !resumed
            && saved.state.is_empty()
            && let Some(previous) = prior_snapshot_revision(&saved.guard, &stamp)
        {
            revision = previous;
        }
        revision = GEMINI_JSONL_PRIORITY + revision.min(GEMINI_JSONL_PRIORITY - 1);
    }
    let start = if !is_gemini && state.antigravity.read_changes(file, length, offset)? {
        0
    } else {
        offset
    };
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, (&mut *file).take(length - start));
    let mut batch = Batch::new(store, stats, progress, key);
    batch.observe_gemini = is_gemini;
    if resumed {
        batch.resume = saved;
    }
    let end = if is_gemini {
        gemini::append_log(&mut reader, length, start, revision, &mut batch)?
    } else {
        antigravity::transcript(
            &mut reader,
            length,
            start,
            revision,
            path,
            &mut state.antigravity,
            &mut batch,
        )?
    };
    let current = File::open(path)?;
    if format!("snapshot:{}", archive_stamp(&current)?) != stamp {
        return batch.finish(None);
    }
    state.prefix = state.prefix.through(file, end)?;
    let json = serde_json::to_string(&state)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    batch.finish(Some(Cursor {
        offset: end,
        state: format!("{JSONL_STATE}{json}"),
        guard: stamp,
    }))
}

fn prior_snapshot_revision(previous: &str, current: &str) -> Option<i64> {
    fn parts(stamp: &str) -> Option<(&str, &str, &str)> {
        let (size, rest) = stamp.strip_prefix("snapshot:")?.split_once(':')?;
        let (modified, guard) = rest.split_once(':')?;
        Some((size, modified, guard))
    }
    let (size, modified, guard) = parts(previous)?;
    let (current_size, _, current_guard) = parts(current)?;
    if size == current_size && guard == current_guard {
        i64::try_from(u128::from_str_radix(modified, 16).ok()? / 1_000).ok()
    } else {
        None
    }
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
    store: &'a mut Store,
    stats: &'a mut SourceStats,
    progress: &'a mut dyn FnMut(&SourceStats),
    key: String,
    events: Vec<UsageEvent>,
    resume: Cursor,
    observe_gemini: bool,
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
            events: Vec::with_capacity(BATCH_EVENTS),
            resume: Cursor::default(),
            observe_gemini: false,
        }
    }

    fn push(&mut self, event: UsageEvent) -> Result<(), ScanError> {
        self.events.push(event);
        if self.events.len() >= BATCH_EVENTS {
            self.commit(None)?;
        }
        Ok(())
    }

    fn skip(&mut self) {
        self.stats.skipped += 1;
    }

    fn commit(&mut self, cursor: Option<&Cursor>) -> Result<(), ScanError> {
        let cursor = cursor.unwrap_or(&self.resume);
        let transaction = self.store.begin_batch()?;
        let changes = if self.observe_gemini {
            transaction.write_gemini(&self.key, &self.events, gemini_projection)?
        } else {
            transaction.write(&self.events)?
        };
        transaction.commit(&self.key, cursor)?;
        self.stats.changes += changes;
        self.events.clear();
        (self.progress)(self.stats);
        Ok(())
    }

    fn finish(mut self, cursor: Option<Cursor>) -> Result<(), ScanError> {
        if cursor.is_some() || !self.events.is_empty() {
            self.commit(cursor.as_ref())?;
        }
        Ok(())
    }
}

fn lines(
    reader: &mut impl BufRead,
    length: u64,
    mut offset: u64,
    batch: &mut Batch<'_>,
    mut parse: impl FnMut(&[u8], &mut Batch<'_>) -> Result<(), ScanError>,
) -> Result<u64, ScanError> {
    let mut line = Vec::with_capacity(4096);
    while let Some((bytes, oversized)) = read_line(reader, &mut line, length - offset)? {
        if oversized {
            batch.skip();
        } else {
            if offset == 0 && line.starts_with(b"\xEF\xBB\xBF") {
                parse(&line[3..], batch)?;
            } else {
                parse(&line, batch)?;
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
