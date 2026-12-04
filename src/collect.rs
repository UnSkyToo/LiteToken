use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::adapters::Parser;
use crate::domain::{Cursor, Source, SourcePaths, UsageEvent};
use crate::store::Store;

mod native;

const MAX_LINE: usize = 2 * 1024 * 1024;
const BATCH_EVENTS: usize = 512;
const BATCH_BYTES: u64 = 4 * 1024 * 1024;
const GUARD_BYTES: u64 = 1024;
const READ_BUFFER: usize = 64 * 1024;
const ZSTD_WINDOW_LOG: u32 = 23;

#[derive(Default)]
pub(crate) struct SourceStats {
    pub paths: Vec<String>,
    pub found: bool,
    pub files: u64,
    pub compressed_files: u64,
    pub changes: usize,
    pub skipped: u64,
    pub io_errors: u64,
}

impl SourceStats {
    fn record_roots(&mut self, roots: &[PathBuf]) {
        self.paths = roots
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    }
}

pub(crate) type SyncStats = [SourceStats; Source::ALL.len()];

pub(crate) fn synchronize(
    store: &mut Store,
    paths: &SourcePaths,
    mut progress: impl FnMut(Source, &SourceStats),
) -> rusqlite::Result<SyncStats> {
    let mut result: SyncStats = std::array::from_fn(|_| SourceStats::default());
    let mut last_progress = Instant::now();
    for (source, stats) in Source::ALL.into_iter().zip(result.iter_mut()) {
        progress(source, stats);
        let mut plain_names = HashSet::new();
        let mut archives = Vec::new();
        let mut report = |stats: &SourceStats| {
            notify(source, stats, &mut last_progress, &mut progress);
        };
        if !matches!(source, Source::Claude | Source::Codex) {
            native::sync(source, paths.get(source), store, stats, &mut report)?;
            continue;
        }
        let mut discover = |path: PathBuf, stats: &mut SourceStats| {
            match rollout_kind(source, &path) {
                Some(RolloutKind::Plain) => {
                    if visit_file(source, &path, RolloutKind::Plain, store, stats, &mut report)?
                        && source == Source::Codex
                    {
                        plain_names.insert(rollout_name(&path, RolloutKind::Plain));
                    }
                }
                Some(RolloutKind::Compressed) => archives.push(path),
                None => {}
            }
            Ok(())
        };
        let roots = roots(source, paths.get(source));
        stats.record_roots(&roots);
        for root in roots {
            let Some(metadata) = metadata(&root, stats) else {
                continue;
            };
            stats.found = true;
            if metadata.is_file() {
                discover(root, stats)?;
            } else if metadata.is_dir() {
                visit_directory(&root, stats, &mut discover)?;
            }
        }
        for archive in archives {
            if !plain_names.contains(&rollout_name(&archive, RolloutKind::Compressed)) {
                visit_file(
                    source,
                    &archive,
                    RolloutKind::Compressed,
                    store,
                    stats,
                    &mut report,
                )?;
            }
        }
    }
    Ok(result)
}

fn notify(
    source: Source,
    stats: &SourceStats,
    last: &mut Instant,
    progress: &mut impl FnMut(Source, &SourceStats),
) {
    if last.elapsed() >= Duration::from_millis(350) {
        *last = Instant::now();
        progress(source, stats);
    }
}

fn roots(source: Source, path: &str) -> Vec<PathBuf> {
    let configured = path.trim();
    let home = if configured.is_empty() {
        let (variable, fallback) = match source {
            Source::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
            Source::Codex => ("CODEX_HOME", ".codex"),
            _ => return Vec::new(),
        };
        env::var_os(variable)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("USERPROFILE").map(|value| PathBuf::from(value).join(fallback)))
    } else {
        Some(PathBuf::from(configured))
    };
    let Some(home) = home else {
        return Vec::new();
    };
    let defaults: &[&str] = match source {
        Source::Claude => &["projects"],
        Source::Codex => &["sessions", "archived_sessions"],
        _ => return Vec::new(),
    };
    let candidate_roots: Vec<_> = defaults.iter().map(|name| home.join(name)).collect();
    if configured.is_empty() || candidate_roots.iter().any(|path| path.is_dir()) {
        candidate_roots
    } else {
        vec![home]
    }
}

fn metadata(path: &Path, stats: &mut SourceStats) -> Option<fs::Metadata> {
    match fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            stats.io_errors += 1;
            None
        }
    }
}

fn visit_directory(
    path: &Path,
    stats: &mut SourceStats,
    discover: &mut impl FnMut(PathBuf, &mut SourceStats) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let Ok(entries) = fs::read_dir(path) else {
        stats.io_errors += 1;
        return Ok(());
    };
    let mut folders = vec![entries];
    while let Some(entries) = folders.last_mut() {
        let Some(entry) = entries.next() else {
            folders.pop();
            continue;
        };
        let Ok(entry) = entry else {
            stats.io_errors += 1;
            continue;
        };
        match entry.file_type() {
            Ok(kind) if kind.is_file() => {
                discover(entry.path(), stats)?;
            }
            Ok(kind) if kind.is_dir() && folders.len() < 64 => {
                match entry.metadata() {
                    Ok(metadata) if is_reparse_point(&metadata) => continue,
                    Ok(_) => {}
                    Err(_) => {
                        stats.io_errors += 1;
                        continue;
                    }
                }
                match fs::read_dir(entry.path()) {
                    Ok(children) => folders.push(children),
                    Err(_) => stats.io_errors += 1,
                }
            }
            Ok(kind) if kind.is_dir() => stats.io_errors += 1,
            Ok(_) => {}
            Err(_) => stats.io_errors += 1,
        }
    }
    Ok(())
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions, which can form directory cycles.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RolloutKind {
    Plain,
    Compressed,
}

fn rollout_kind(source: Source, path: &Path) -> Option<RolloutKind> {
    let extension = path.extension()?;
    let (kind, plain_name) = if extension.eq_ignore_ascii_case("jsonl") {
        (RolloutKind::Plain, path.file_name()?)
    } else if source == Source::Codex && extension.eq_ignore_ascii_case("zst") {
        let name = path.file_stem()?;
        if !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            return None;
        }
        (RolloutKind::Compressed, name)
    } else {
        return None;
    };
    (source != Source::Codex || !plain_name.eq_ignore_ascii_case("history.jsonl")).then_some(kind)
}

fn rollout_name(path: &Path, kind: RolloutKind) -> std::ffi::OsString {
    let name = match kind {
        RolloutKind::Plain => path.file_name(),
        RolloutKind::Compressed => path.file_stem(),
    };
    let name = name.unwrap_or_default();
    if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

fn visit_file(
    source: Source,
    path: &Path,
    kind: RolloutKind,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<bool> {
    stats.files += 1;
    let result = match kind {
        RolloutKind::Plain => scan_file(source, path, store, stats, progress),
        RolloutKind::Compressed => {
            stats.compressed_files += 1;
            scan_archive(path, store, stats, progress)
        }
    };
    match result {
        Ok(()) => Ok(true),
        Err(ScanError::File) => {
            stats.io_errors += 1;
            Ok(false)
        }
        Err(ScanError::Database(error)) => Err(error),
    }
}

enum ScanError {
    File,
    Database(rusqlite::Error),
}

impl From<io::Error> for ScanError {
    fn from(_: io::Error) -> Self {
        Self::File
    }
}

impl From<rusqlite::Error> for ScanError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

fn scan_file(
    source: Source,
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    let created = metadata.created().ok();
    let file_key = file_key(source, path);
    let namespace = namespace(path);
    let mut reader = BufReader::with_capacity(READ_BUFFER, file);
    let mut cursor = store.cursor(&file_key)?.unwrap_or_default();
    if cursor.offset > size
        || (cursor.offset != 0 && guard(&mut reader, cursor.offset, created)? != cursor.guard)
    {
        cursor = Cursor::default();
    }
    if cursor.offset == size {
        return Ok(());
    }
    reader.seek(SeekFrom::Start(cursor.offset))?;
    let parser = Parser::new(
        source,
        &namespace,
        (cursor.offset != 0).then_some(cursor.state.as_str()),
    );
    let mut saved_offset = cursor.offset;
    scan_lines(
        &mut reader,
        size,
        parser,
        cursor.offset,
        |reader, offset, parser, events, skipped| {
            if offset != saved_offset {
                let mut cursor = checkpoint(parser, offset);
                cursor.guard = guard(reader, offset, created)?;
                stats.changes += store.apply_batch(&file_key, &cursor, events)?;
                saved_offset = offset;
            }
            stats.skipped += skipped;
            progress(stats);
            Ok(())
        },
    )?;
    Ok(())
}

fn scan_archive(
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    progress: &mut impl FnMut(&SourceStats),
) -> Result<(), ScanError> {
    let file = File::open(path)?;
    let stamp = archive_stamp(&file)?;
    let complete_guard = format!("zstd:complete:{stamp}");
    let pending_guard = format!("zstd:pending:{stamp}");
    let file_key = file_key(Source::Codex, path);
    let cursor = store.cursor(&file_key)?.unwrap_or_default();
    if cursor.guard == complete_guard {
        return Ok(());
    }

    let mut offset = if cursor.guard == pending_guard {
        cursor.offset
    } else {
        0
    };
    let size = file.metadata()?.len();
    let mut decoder = archive_decoder(&file, size)?;
    if offset != 0 && io::copy(&mut (&mut decoder).take(offset), &mut io::sink())? != offset {
        drop(decoder);
        decoder = archive_decoder(&file, size)?;
        offset = 0;
    }

    let namespace = namespace(Path::new(path.file_stem().unwrap_or_default()));
    let parser = Parser::new(
        Source::Codex,
        &namespace,
        (offset != 0).then_some(cursor.state.as_str()),
    );

    // Keep the archive's batches in one transaction until its final frame is verified.
    let batch = store.begin_batch()?;
    let mut changes = 0;
    let mut skipped = 0;
    let mut reader = BufReader::with_capacity(READ_BUFFER, decoder);
    let (offset, parser) = scan_lines(
        &mut reader,
        u64::MAX,
        parser,
        offset,
        |_, _, _, events, batch_skipped| {
            changes += batch.write(events)?;
            skipped += batch_skipped;
            progress(stats);
            Ok(())
        },
    )?;
    drop(reader);
    if archive_stamp(&file)? != stamp {
        return Err(ScanError::File);
    }
    let mut cursor = checkpoint(&parser, offset);
    cursor.guard = complete_guard;
    batch.commit(&file_key, &cursor)?;
    stats.changes += changes;
    stats.skipped += skipped;
    Ok(())
}

fn archive_decoder(mut file: &File, size: u64) -> Result<impl Read + '_, ScanError> {
    if size == 0 {
        return Err(ScanError::File);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut decoder = zstd::stream::read::Decoder::new(file.take(size))?;
    decoder.window_log_max(ZSTD_WINDOW_LOG)?;
    Ok(decoder)
}

fn archive_stamp(mut file: &File) -> io::Result<String> {
    let metadata = file.metadata()?;
    let size = metadata.len();
    let physical = guard(&mut file, size, metadata.created().ok())?;
    let modified = time_stamp(metadata.modified().ok());
    Ok(format!("{size:x}:{modified:x}:{physical}"))
}

fn scan_lines<R: BufRead>(
    reader: &mut R,
    size: u64,
    mut parser: Parser,
    mut offset: u64,
    mut batch: impl FnMut(&mut R, u64, &Parser, &[UsageEvent], u64) -> Result<(), ScanError>,
) -> Result<(u64, Parser), ScanError> {
    let mut batch_start = offset;
    let mut line = Vec::with_capacity(4096);
    let mut events = Vec::with_capacity(BATCH_EVENTS);
    let mut skipped = 0;
    while let Some((len, oversized)) = read_line(reader, &mut line, size - offset)? {
        if oversized {
            skipped += 1;
        } else {
            match parser.parse_line(offset, &line) {
                Ok(Some(event)) => events.push(event),
                Ok(None) => {}
                Err(_) => skipped += 1,
            }
        }
        offset += len;
        if events.len() >= BATCH_EVENTS || offset - batch_start >= BATCH_BYTES {
            batch(reader, offset, &parser, &events, skipped)?;
            batch_start = offset;
            events.clear();
            skipped = 0;
        }
    }
    batch(reader, offset, &parser, &events, skipped)?;
    Ok((offset, parser))
}

fn checkpoint(parser: &Parser, offset: u64) -> Cursor {
    Cursor {
        offset,
        state: parser.checkpoint(),
        guard: String::new(),
    }
}

fn file_key(source: Source, path: &Path) -> String {
    format!(
        "{}:{:016x}",
        source.id(),
        hash_bytes(path.as_os_str().as_encoded_bytes())
    )
}

fn namespace(plain_path: &Path) -> String {
    format!(
        "{:016x}",
        hash_bytes(
            plain_path
                .file_stem()
                .unwrap_or_default()
                .as_encoded_bytes()
        )
    )
}

// Only newline-terminated records may advance a checkpoint. Long rows are consumed
// without unbounded allocation and become diagnostics only after their newline arrives.
fn read_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    remaining: u64,
) -> io::Result<Option<(u64, bool)>> {
    line.clear();
    let mut bytes = 0;
    while bytes < remaining {
        let buffer = reader.fill_buf()?;
        let usable = (remaining - bytes).min(buffer.len() as u64) as usize;
        if usable == 0 {
            break;
        }
        let newline = memchr::memchr(b'\n', &buffer[..usable]);
        let length = newline.map_or(usable, |index| index + 1);
        bytes += length as u64;
        if bytes <= MAX_LINE as u64 {
            line.extend_from_slice(&buffer[..length]);
        }
        reader.consume(length);
        if newline.is_some() {
            return Ok(Some((bytes, bytes > MAX_LINE as u64)));
        }
    }
    Ok(None)
}

fn guard(
    reader: &mut (impl Read + Seek),
    offset: u64,
    created: Option<SystemTime>,
) -> io::Result<String> {
    let mut buffer = [0; GUARD_BYTES as usize];
    let length = offset.min(GUARD_BYTES) as usize;
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut buffer[..length])?;
    let head = hash_bytes(&buffer[..length]);
    reader.seek(SeekFrom::Start(offset - length as u64))?;
    reader.read_exact(&mut buffer[..length])?;
    let tail = hash_bytes(&buffer[..length]);
    let created = time_stamp(created);
    Ok(format!("{created:x}:{head:016x}:{tail:016x}"))
}

fn time_stamp(time: Option<SystemTime>) -> u128 {
    time.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos())
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::domain::Query;

    fn claude(id: &str, input: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-12-02T03:00:00Z","message":{{"id":"{id}","model":"claude-test","usage":{{"input_tokens":{input},"output_tokens":7,"cache_read_input_tokens":10,"cache_creation_input_tokens":0}}}}}}"#
        )
    }

    fn codex(at: u64, input: u64) -> String {
        format!(
            r#"{{"type":"token_usage_record","timestamp":"2026-12-02T03:00:{at:02}Z","payload":{{"model":"gpt-5.4","usage":{{"input_tokens":{input},"output_tokens":7}}}}}}"#
        )
    }

    fn archive(data: &[u8]) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        encoder.include_checksum(true).unwrap();
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn codex_archive_keeps_plain_event_keys_across_moves_and_materialization() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("Codex 合成日志");
        let sessions = home.join("sessions").join("2026").join("12").join("02");
        let archives = home.join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archives).unwrap();
        let paths = SourcePaths {
            claude: temp.path().join("absent").display().to_string(),
            codex: home.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let plain = sessions.join("rollout-中文.jsonl");
        let compressed = archives.join("rollout-中文.jsonl.zst");
        let complete = format!("{}\n{{bad}}\n", codex(1, 10));
        fs::write(&plain, &complete).unwrap();
        fs::write(
            &compressed,
            archive(format!("{}\n", codex(3, 99)).as_bytes()),
        )
        .unwrap();
        fs::write(archives.join("history.jsonl.zst"), archive(b"{bad}\n")).unwrap();

        let first = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(first[1].changes, 1);
        assert_eq!(first[1].files, 1);
        assert_eq!(first[1].compressed_files, 0);
        fs::remove_file(&plain).unwrap();
        fs::write(&compressed, archive(complete.as_bytes())).unwrap();

        let moved = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(moved[1].changes, 0);
        assert_eq!(moved[1].compressed_files, 1);
        assert_eq!(moved[1].skipped, 1);
        let unchanged = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(unchanged[1].changes, 0);
        assert_eq!(unchanged[1].skipped, 0);
        assert_eq!(unchanged[1].io_errors, 0);

        let updated = format!("{complete}{}\n", codex(2, 20));
        fs::remove_file(&compressed).unwrap();
        fs::write(&plain, updated).unwrap();
        let materialized = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(materialized[1].changes, 1);
        let total = store.report(&Query::default()).unwrap().totals;
        assert_eq!(total.records, 2);
        assert_eq!(total.total, Some(44));
    }

    #[test]
    fn codex_archive_retries_truncated_frames_without_committing_their_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rollout 合成.jsonl.zst");
        let paths = SourcePaths {
            claude: temp.path().join("absent").display().to_string(),
            codex: path.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let complete = format!("{}\n", codex(1, 10)).repeat(BATCH_EVENTS + 1);
        // The final checksum is missing, after enough newline-terminated events
        // to otherwise commit a batch. A separate valid frame precedes this one.
        let mut contents = archive(complete.as_bytes());
        contents.extend(archive(b"{bad}\n"));
        fs::write(&path, &contents[..contents.len() - 1]).unwrap();
        for _ in 0..2 {
            let invalid = synchronize(&mut store, &paths, |_, _| {}).unwrap();
            assert_eq!(invalid[1].compressed_files, 1);
            assert_eq!(invalid[1].io_errors, 1);
            assert_eq!(invalid[1].changes, 0);
            assert!(
                store
                    .cursor(&file_key(Source::Codex, &path))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(store.report(&Query::default()).unwrap().totals.records, 0);
        }

        fs::write(&path, contents).unwrap();
        let recovered = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(recovered[1].changes, BATCH_EVENTS + 1);
        assert_eq!(recovered[1].skipped, 1);
        assert_eq!(recovered[1].io_errors, 0);
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(17 * (BATCH_EVENTS as u64 + 1))
        );
        let rescanned = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(rescanned[1].changes, 0);
        assert_eq!(rescanned[1].skipped, 0);
    }

    #[test]
    fn codex_archive_resumes_a_pending_checkpoint_from_the_previous_importer() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rollout 合成.jsonl.zst");
        let paths = SourcePaths {
            codex: path.display().to_string(),
            ..absent_sources(temp.path())
        };
        let context = "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\"}}\n";
        let first = format!("{}\n", codex(1, 10));
        let last = format!("{}\n", codex(2, 20).replace(r#""model":"gpt-5.4","#, ""));
        let contents = format!("{context}{first}{last}");
        fs::write(&path, archive(contents.as_bytes())).unwrap();

        let name = namespace(Path::new(path.file_stem().unwrap()));
        let mut parser = Parser::new(Source::Codex, &name, None);
        assert!(parser.parse_line(0, context.as_bytes()).unwrap().is_none());
        let event = parser
            .parse_line(context.len() as u64, first.as_bytes())
            .unwrap()
            .unwrap();
        let mut saved = checkpoint(&parser, (context.len() + first.len()) as u64);
        saved.guard = format!(
            "zstd:pending:{}",
            archive_stamp(&File::open(&path).unwrap()).unwrap()
        );
        let key = file_key(Source::Codex, &path);
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        store.apply_batch(&key, &saved, &[event]).unwrap();

        let synced = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(synced[1].changes, 1);
        assert_eq!(synced[1].io_errors, 0);
        let query = Query {
            model: Some("gpt-5.4".into()),
            ..Query::default()
        };
        let totals = store.report(&query).unwrap().totals;
        assert_eq!(totals.records, 2);
        assert_eq!(totals.total, Some(44));
        let completed = store.cursor(&key).unwrap().unwrap();
        assert!(completed.guard.starts_with("zstd:complete:"));
        assert_eq!(completed.offset, contents.len() as u64);
    }

    #[test]
    fn incremental_sync_retries_tail_and_handles_truncation_in_unicode_path() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("合成 会话");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("会话 一.jsonl");
        let codex = temp.path().join("absent");
        let paths = SourcePaths {
            claude: dir.display().to_string(),
            codex: codex.display().to_string(),
            ..absent_sources(temp.path())
        };
        let mut store = Store::open(&temp.path().join("usage.sqlite3")).unwrap();
        let first = claude("one", 11);
        let second = claude("two", 20);
        let split = second.len() / 2;
        fs::write(&path, format!("{first}\n{{broken}}\n{}", &second[..split])).unwrap();
        let stats = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(stats[0].changes, 1);
        assert_eq!(stats[0].skipped, 1);
        assert!(!stats[1].found);
        let retry = synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(retry[0].changes, 0);
        assert_eq!(retry[0].skipped, 0);

        let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(writer, "{}", &second[split..]).unwrap();
        drop(writer);
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        assert_eq!(
            store.report(&Query::default()).unwrap().totals.total,
            Some(65)
        );

        fs::write(&path, format!("{first}\n{}\n", claude("three", 30))).unwrap();
        synchronize(&mut store, &paths, |_, _| {}).unwrap();
        let total = store.report(&Query::default()).unwrap().totals;
        assert_eq!(total.records, 3);
        assert_eq!(total.total, Some(112));
    }

    fn absent_sources(root: &Path) -> SourcePaths {
        let absent = root.join("absent").display().to_string();
        SourcePaths {
            claude: absent.clone(),
            codex: absent.clone(),
            opencode: absent.clone(),
            gemini: absent.clone(),
            antigravity: absent,
        }
    }

    #[test]
    fn a_long_line_is_skipped_once_with_a_bounded_buffer() {
        let mut bytes = vec![b'x'; MAX_LINE + 10];
        bytes.extend_from_slice(b"\nnext\npartial");
        let mut input = BufReader::with_capacity(1024, bytes.as_slice());
        let mut line = Vec::new();
        let first = read_line(&mut input, &mut line, bytes.len() as u64)
            .unwrap()
            .unwrap();
        assert_eq!(first, (MAX_LINE as u64 + 11, true));
        assert!(line.len() <= MAX_LINE);
        let remaining = bytes.len() as u64 - first.0;
        assert_eq!(
            read_line(&mut input, &mut line, remaining).unwrap(),
            Some((5, false))
        );
        assert_eq!(line, b"next\n");
        assert_eq!(
            read_line(&mut input, &mut line, remaining - 5).unwrap(),
            None
        );
    }
}
