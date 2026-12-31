//! Bounded plain and compressed input. Only complete lines may advance a batch.
use super::{BATCH_BYTES, BATCH_EVENTS, GUARD_BYTES, MAX_LINE, ScanError, ZSTD_WINDOW_LOG};
use crate::adapters::Parser;
use crate::adapters::codex::oversized::Projection;
use crate::ingestion::{IngestRecord, cursor::Fingerprint, hash_bytes};
use std::{
    fs::File,
    io::{self, BufRead, Read, Seek, SeekFrom},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn complete_line_end(
    reader: &mut (impl Read + Seek),
    committed: u64,
    size: u64,
) -> io::Result<u64> {
    let mut buffer = [0; 4096];
    let mut end = size;
    while end > committed {
        let length = (end - committed).min(buffer.len() as u64) as usize;
        let start = end - length as u64;
        reader.seek(SeekFrom::Start(start))?;
        reader.read_exact(&mut buffer[..length])?;
        if let Some(newline) = memchr::memrchr(b'\n', &buffer[..length]) {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(committed)
}

pub(super) fn archive_digest(
    file: &File,
    size: u64,
    requested: Option<u64>,
) -> Result<Option<Fingerprint>, ScanError> {
    let decoder = archive_decoder(file, size)?;
    let fingerprint = Fingerprint::default().read(decoder.take(requested.unwrap_or(u64::MAX)))?;
    Ok(requested
        .is_none_or(|length| length == fingerprint.length())
        .then_some(fingerprint))
}

pub(super) fn archive_decoder(mut file: &File, size: u64) -> Result<impl Read + '_, ScanError> {
    if size == 0 {
        return Err(ScanError::File);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut decoder = zstd::stream::read::Decoder::new(file.take(size))?;
    decoder.window_log_max(ZSTD_WINDOW_LOG)?;
    Ok(decoder)
}

pub(super) fn archive_stamp(file: &File) -> io::Result<String> {
    archive_info(file).map(|(_, stamp)| stamp)
}

pub(super) fn archive_info(mut file: &File) -> io::Result<(u64, String)> {
    let metadata = file.metadata()?;
    let size = metadata.len();
    let physical = guard(&mut file, size, metadata.created().ok())?;
    let modified = time_stamp(metadata.modified().ok());
    Ok((size, format!("{size:x}:{modified:x}:{physical}")))
}

pub(super) fn scan_lines<R: BufRead>(
    reader: &mut R,
    size: u64,
    mut parser: Parser,
    mut offset: u64,
    mut batch: impl FnMut(&mut R, u64, &Parser, &[IngestRecord], u64) -> Result<(), ScanError>,
) -> Result<(u64, Parser), ScanError> {
    let mut batch_start = offset;
    let mut line = Vec::with_capacity(4096);
    let mut events = Vec::with_capacity(BATCH_EVENTS);
    let mut skipped = 0;
    let mut projection = parser.is_codex().then(Projection::default);
    while let Some((len, oversized)) =
        read_line_with_projection(reader, &mut line, size - offset, projection.as_mut())?
    {
        if oversized {
            if !projection
                .as_mut()
                .is_some_and(|p| std::mem::take(p).irrelevant())
            {
                skipped += 1;
            }
        } else {
            match parser.parse_ingest_line(offset, &line) {
                Ok(Some(event)) => events.push(event),
                Ok(None) => {}
                Err(_) => skipped += 1,
            }
        }
        offset += len;
        if events.len() >= BATCH_EVENTS || offset - batch_start >= BATCH_BYTES {
            parser.record_skips(skipped);
            batch(reader, offset, &parser, &events, skipped)?;
            batch_start = offset;
            events.clear();
            skipped = 0;
        }
    }
    parser.record_skips(skipped);
    batch(reader, offset, &parser, &events, skipped)?;
    Ok((offset, parser))
}

// Only newline-terminated records may advance a checkpoint. Long rows are consumed
// without unbounded allocation and become diagnostics only after their newline arrives.
pub(super) fn read_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    remaining: u64,
) -> io::Result<Option<(u64, bool)>> {
    read_line_with_projection(reader, line, remaining, None)
}

fn read_line_with_projection(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    remaining: u64,
    mut projection: Option<&mut Projection>,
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
        } else if let Some(p) = projection.as_deref_mut() {
            // Start only on overflow. Include the entire crossing chunk
            // without adding it to the normal parser's bounded buffer.
            if bytes - length as u64 <= MAX_LINE as u64 {
                p.push(line, MAX_LINE);
            }
            p.push(&buffer[..length], MAX_LINE);
        }
        reader.consume(length);
        if newline.is_some() {
            return Ok(Some((bytes, bytes > MAX_LINE as u64)));
        }
    }
    Ok(None)
}

pub(super) fn guard(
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

pub(super) fn time_stamp(time: Option<SystemTime>) -> u128 {
    time.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos())
}
