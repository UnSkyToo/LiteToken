//! Physical rollout windows and proof checks for inherited prefixes.
use super::{
    Bounds, Deserialize, Evidence, Gaps, HashMap, HashSet, Header, Hint, Index, IngestRecord,
    LogLine, LogPayload, Parser, Projection, Recovery, Source, decode, event_time, session,
    session_scope, text, turn_key,
};

struct Window {
    turn: String,
    bounds: Bounds,
    context: bool,
    hints: Vec<Hint>,
}
#[derive(serde::Serialize, Deserialize)]
struct Closed {
    end: u64,
    hints: Vec<Hint>,
}

pub(crate) struct Segment {
    pub stamp: Option<String>,
    header: Header,
    // Ordinals are continuous, so indexing by (ordinal - start) is unambiguous.
    ends: Vec<u64>,
    window: Option<Window>,
    closed: Vec<Closed>,
    current: Option<String>,
    mismatched: bool,
    invalid: bool,
}

// Keep only parsed positions and usage evidence between scans. The source
// line, unfinished turn and parser state never enter this memory cache.
pub(crate) struct CachedSegment {
    pub stamp: String,
    rows: Vec<u8>,
    decoded_len: usize,
    mismatched: bool,
}

impl CachedSegment {
    pub fn size(&self) -> usize {
        size_of::<Self>() + self.rows.capacity() + self.stamp.len()
    }

    pub fn restore(&self, header: &Header) -> Option<Segment> {
        let bytes = zstd::bulk::decompress(&self.rows, self.decoded_len).ok()?;
        let (ends, closed) = serde_json::from_slice(&bytes).ok()?;
        Some(Segment {
            ends,
            closed,
            mismatched: self.mismatched,
            ..Segment::new(header.clone())
        })
    }
}

impl Segment {
    pub fn new(header: Header) -> Self {
        Self {
            stamp: None,
            header,
            ends: Vec::new(),
            window: None,
            closed: Vec::new(),
            current: None,
            mismatched: false,
            invalid: false,
        }
    }

    pub fn base(&self) -> Option<&str> {
        self.header.base()
    }

    // This signature gates reuse of parsed rows only. The retained ranges,
    // registration, spawn edges and conflicting paths are checked every time.
    pub fn signature(
        index: &Index,
        file: &str,
        cursor: &crate::domain::Cursor,
        rid: &str,
    ) -> Option<String> {
        use siphasher::sip128::{Hasher128, SipHasher24};
        use std::hash::Hash;
        let mut hash = SipHasher24::new();
        (
            file,
            cursor.offset,
            &cursor.guard,
            index.projections.get(rid)?,
        )
            .hash(&mut hash);
        Some(format!("{:032x}", hash.finish128().as_u128()))
    }

    pub fn pack(&mut self) -> Option<CachedSegment> {
        let stamp = self.stamp.take()?;
        self.window = None;
        let mut size = self.ends.capacity() * size_of::<u64>()
            + self.closed.capacity() * size_of::<Closed>()
            + size_of::<Self>();
        for w in &self.closed {
            size += w.hints.capacity() * size_of::<Hint>();
            for h in &w.hints {
                size += h.event.key.len()
                    + h.event.model.as_ref().map_or(0, String::len)
                    + h.directory.len()
                    + h.session.len()
                    + h.response
                        .as_ref()
                        .map_or(0, |r| r.thread.len() + r.id.as_ref().map_or(0, String::len));
            }
        }
        if size > 8 * 1024 * 1024 {
            return None;
        }
        let bytes = serde_json::to_vec(&(&self.ends, &self.closed)).ok()?;
        let mut rows = zstd::bulk::compress(&bytes, 1).ok()?;
        rows.shrink_to_fit();
        Some(CachedSegment {
            stamp,
            rows,
            decoded_len: bytes.len(),
            mismatched: self.mismatched,
        })
    }

    pub fn observe(
        &mut self,
        parser: &mut Parser,
        line: &[u8],
        from: u64,
        to: u64,
        index: &Index,
        rid: &str,
    ) -> rusqlite::Result<()> {
        let n = self.header.start.saturating_add(self.ends.len() as u64);
        self.ends.push(to);
        let bytes = if from == 0 {
            line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line)
        } else {
            line
        };
        let Ok(row) = serde_json::from_slice::<LogLine>(bytes) else {
            self.invalid = true;
            self.window = None;
            return Ok(());
        };
        if row.ordinal != Some(n) {
            self.invalid = true;
            return Ok(());
        }
        let Ok(item) = parser.parse_ingest_line(from, line) else {
            self.window = None;
            if row.kind == "session_meta" {
                self.current = None
            }
            return Ok(());
        };
        if !matches!(
            row.kind.as_str(),
            "session_meta" | "turn_context" | "token_usage_record" | "event_msg"
        ) {
            return Ok(());
        }
        let Ok(Some(payload)) = decode::<LogPayload>(row.payload) else {
            self.window = None;
            return Ok(());
        };
        let meta = &self.header.meta;
        let start = meta.subagent_history_start_ordinal.unwrap_or(0);
        let raw = row.payload.expect("decoded payload").get();
        if row.kind == "session_meta" {
            self.window = None;
            let id = text(&payload.id);
            let own = id == Some(&meta.id);
            let prefix = n < start && id == meta.parent_thread_id.as_deref();
            self.current = id
                .filter(|s| (own || prefix) && text(&payload.thread_id).is_none_or(|t| t == *s))
                .map(str::to_owned);
            if self.current.is_some()
                && crate::adapters::directory(Source::Codex, raw).as_ref()
                    != Some(&self.header.directory)
            {
                self.mismatched = true;
            }
            return Ok(());
        }
        if n < start {
            return Ok(());
        }
        let Some(thread) = self.current.as_ref() else {
            return Ok(());
        };
        if text(&payload.thread_id).is_some_and(|t| t != thread && t != meta.id) {
            self.window = None;
            return Ok(());
        }
        let Ok(turn) = turn_key(&row) else {
            self.window = None;
            return Ok(());
        };
        let kind = (row.kind.as_str(), text(&payload.kind));
        if matches!(kind, ("event_msg", Some("task_started" | "turn_started"))) {
            self.window = None;
            if let Some(turn) = turn
                && let Some(b) = index.turn(rid, &turn)?
                && (b.start, b.from) == (n, from)
                && b.end > n
                && b.finished >= b.began
            {
                self.window = Some(Window {
                    turn,
                    bounds: b,
                    context: false,
                    hints: Vec::new(),
                })
            }
            return Ok(());
        }
        if row.kind == "turn_context"
            && crate::adapters::directory(Source::Codex, raw).as_ref()
                != Some(&self.header.directory)
        {
            self.window = None;
            self.mismatched = true;
            return Ok(());
        }
        let Some(w) = self.window.as_mut() else {
            return Ok(());
        };
        if n > w.bounds.end || turn.as_ref().is_some_and(|t| t != &w.turn) {
            self.window = None;
            return Ok(());
        }
        match kind {
            ("turn_context", _) | ("event_msg", Some("user_message")) => {
                if turn.is_none() {
                    self.window = None
                } else if row.kind == "turn_context" {
                    w.context = true
                }
            }
            (
                "event_msg",
                Some("task_complete" | "turn_complete" | "turn_completed" | "turn_aborted"),
            ) => {
                let Some(w) = self.window.take() else {
                    return Ok(());
                };
                if turn.is_some()
                    && w.context
                    && (n, to) == (w.bounds.end, w.bounds.to)
                    && !w.hints.is_empty()
                {
                    self.closed.push(Closed {
                        end: n,
                        hints: w.hints,
                    })
                }
            }
            ("event_msg", Some("token_count")) | ("token_usage_record", _) if w.context => {
                let Some(IngestRecord::Usage(item)) = item else {
                    return Ok(());
                };
                let event = item.event;
                if session_scope(&event.key) != Some(thread)
                    || !(w.bounds.began..=w.bounds.finished).contains(&event.timestamp)
                    || !event_time(&row.timestamp, &payload.timestamp)
                        .is_ok_and(|t| t.timestamp_millis() >= self.header.created)
                {
                    return Ok(());
                }
                let response = match item.evidence {
                    Evidence::Codex(r)
                        if thread == &meta.id
                            && turn.is_some()
                            && r.explicit_thread
                            && r.id.is_some()
                            && r.thread == *thread
                            && r.ordinal == n
                            && event.key.starts_with("response:") =>
                    {
                        Some(r)
                    }
                    Evidence::Direct if event.key.starts_with("snapshot:") => None,
                    _ => return Ok(()),
                };
                w.hints.push(Hint {
                    event,
                    session: session(thread),
                    directory: self.header.directory.clone(),
                    kind: if thread == &meta.id { 4 } else { 5 },
                    response,
                });
            }
            _ => {}
        }
        Ok(())
    }
    pub fn oversized(&mut self) {
        // The previous and following ordinals must still line up. This row
        // cannot close a turn or be used to verify a prefix boundary.
        self.ends.push(0);
        self.window = None;
    }
    pub fn complete(&self, projection: &Projection, offset: u64) -> bool {
        !self.invalid
            && self.ends.last() == Some(&offset)
            && self
                .header
                .start
                .checked_add(self.ends.len() as u64)
                .is_some_and(|n| projection.next == Some((n, offset)))
    }
}

impl Index {
    pub fn projection(&self, id: &str) -> Option<&Projection> {
        self.projections.get(id)
    }

    // Walk physical references all the way to the root, including the
    // logical parent of a fork. Only retain ranges belonging to the owner.
    fn retained(
        &self,
        head: &str,
        segments: &HashMap<String, Segment>,
    ) -> Option<Vec<(String, u64)>> {
        let mut id = head;
        let mut visited = HashSet::new();
        let mut kept = Vec::new();
        let mut high = u64::MAX;
        let mut same = true;
        loop {
            if !visited.insert(id) {
                return None;
            }
            let part = segments.get(id)?;
            let h = &part.header;
            let m = &h.meta;
            let thread = self.threads.get(&m.id)?;
            if thread.directory != h.directory || part.mismatched {
                return None;
            }
            if same {
                kept.push((id.to_owned(), high))
            }
            if let Some(start) = m.subagent_history_start_ordinal {
                let parent = m.parent_thread_id.as_ref()?;
                if start <= h.start
                    || m.forked_from_id.as_ref() != Some(parent)
                    || m.history_base.is_some()
                    || m.forked_from_ordinal_exclusive.is_some()
                    || self.parents.get(&m.id) != Some(parent)
                    || h.spawned_by.as_ref() != Some(parent)
                    || parent == &m.id
                {
                    return None;
                }
                break;
            }
            let Some(base) = &m.history_base else {
                if m.forked_from_id.is_some() || m.forked_from_ordinal_exclusive.is_some() {
                    return None;
                }
                break;
            };
            let prev = segments.get(&base.thread_id)?;
            let end = base.end_ordinal_exclusive;
            let index = end.checked_sub(prev.header.start)?.checked_sub(1)?;
            if base.end_byte_offset == 0
                || *prev.ends.get(usize::try_from(index).ok()?)? != base.end_byte_offset
            {
                return None;
            }
            if prev.header.meta.id == m.id {
                if m.forked_from_id.is_some() || m.forked_from_ordinal_exclusive.is_some() {
                    return None;
                }
            } else {
                if m.forked_from_id.as_ref() != Some(&prev.header.meta.id)
                    || m.forked_from_ordinal_exclusive != Some(end)
                {
                    return None;
                }
                same = false;
            }
            high = high.min(end);
            id = &base.thread_id;
        }
        segments[head].header.inherited().then_some(kept)
    }
    pub fn resolve(
        &self,
        heads: &[String],
        segments: &HashMap<String, Segment>,
        gaps: &Gaps,
        out: &mut Recovery,
        mut matches: impl FnMut(&Hint) -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<()> {
        let mut eligible = Vec::new();
        for head in heads {
            if let Some(kept) = self.retained(head, segments) {
                eligible.extend(kept)
            }
        }
        for (rid, high) in eligible {
            let Some(part) = segments.get(&rid) else {
                continue;
            };
            let m = &part.header.meta;
            let dir = &part.header.directory;
            if !gaps.agrees(&m.id, dir) {
                continue;
            }
            let agreement = m.parent_thread_id.as_ref().is_some_and(|parent| {
                m.subagent_history_start_ordinal.is_some()
                    && gaps.agrees(parent, dir)
                    && self
                        .threads
                        .get(parent)
                        .is_some_and(|p| p.directory == *dir)
            });
            for w in &part.closed {
                if w.end >= high {
                    continue;
                }
                for hint in &w.hints {
                    if (hint.kind == 4 || agreement) && matches(hint)? {
                        out.insert(hint.clone())
                    }
                }
            }
        }
        Ok(())
    }
}
