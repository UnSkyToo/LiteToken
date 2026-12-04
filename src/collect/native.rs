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

use super::{
    BATCH_EVENTS, READ_BUFFER, ScanError, SourceStats, archive_stamp, file_key, metadata,
    read_line, time_stamp, visit_directory,
};
use crate::domain::{Cursor, Source, Tokens, UsageEvent};
use crate::store::Store;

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
        Format::GeminiJson => revision.saturating_mul(2),
        Format::GeminiJsonl => revision.saturating_mul(2).saturating_add(1),
        _ => revision,
    };
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, file.take(length));
    let mut batch = Batch::new(store, stats, progress, key);
    let complete = match format {
        Format::OpenCodeJson => opencode::legacy(&mut reader, path, &mut batch),
        Format::GeminiJson => gemini::document(&mut reader, revision, &mut batch),
        Format::GeminiJsonl => gemini::append_log(&mut reader, length, revision, &mut batch),
        Format::AntigravityJsonl => {
            antigravity::transcript(&mut reader, length, revision, path, &mut batch)
        }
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
        }
    }

    fn push(&mut self, event: UsageEvent) -> Result<(), ScanError> {
        self.events.push(event);
        if self.events.len() >= BATCH_EVENTS {
            self.commit(&Cursor::default())?;
        }
        Ok(())
    }

    fn skip(&mut self) {
        self.stats.skipped += 1;
    }

    fn commit(&mut self, cursor: &Cursor) -> Result<(), ScanError> {
        self.stats.changes += self.store.apply_batch(&self.key, cursor, &self.events)?;
        self.events.clear();
        (self.progress)(self.stats);
        Ok(())
    }

    fn finish(mut self, cursor: Option<Cursor>) -> Result<(), ScanError> {
        if cursor.is_some() || !self.events.is_empty() {
            self.commit(&cursor.unwrap_or_default())?;
        }
        Ok(())
    }
}

fn lines(
    reader: &mut impl BufRead,
    length: u64,
    batch: &mut Batch<'_>,
    mut parse: impl FnMut(&[u8], &mut Batch<'_>) -> Result<(), ScanError>,
) -> Result<bool, ScanError> {
    let mut line = Vec::with_capacity(4096);
    let mut offset = 0;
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
    Ok(offset == length)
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

fn disjoint_tokens(fresh: u64, output: u64, read: u64, write: u64) -> Option<Tokens> {
    let input = fresh.checked_add(read)?.checked_add(write)?;
    let total = input.checked_add(output)?;
    (total > 0).then_some(Tokens {
        input: Some(input),
        output: Some(output),
        total: Some(total),
        cache_read: Some(read),
        cache_write: Some(write),
        ..Tokens::default()
    })
}
