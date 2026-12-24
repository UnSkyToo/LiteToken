//! Supplemental evidence only. Logical threads can have several physical
//! rollouts. A fork references a logical parent and a physical prefix. Keep
//! both identities separate from the event key used by the normal importer.
use super::inference::{location, native_spelling};
use super::{
    LogLine, LogPayload, Parser, Source, decode, event_time, fingerprint, open_state, text,
    turn_key,
};
use crate::ingestion::lineage::{Gaps, Hint, Recovery, Review};
use crate::ingestion::{Evidence, IngestRecord};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

fn session(s: &str) -> String {
    fingerprint(Source::Codex, "session", s)
}
pub(crate) fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}
pub(crate) fn session_scope(key: &str) -> Option<&str> {
    let rest = key
        .strip_prefix("response:36:")
        .or_else(|| key.strip_prefix("snapshot:36:"))?;
    let (scope, suffix) = rest.split_once(':')?;
    (uuid(scope) && !suffix.is_empty()).then_some(scope)
}

pub(crate) fn ids(path: &Path) -> Option<(&str, &str)> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".zst")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?
        .strip_prefix("rollout-")?;
    let suffix = stem.get(20..)?;
    let (thread, rollout) = suffix.split_once('_').unwrap_or((suffix, suffix));
    let prefix = stem.get(..19)?;
    (stem.as_bytes()[19] == b'-'
        && chrono::NaiveDateTime::parse_from_str(prefix, "%Y-%m-%dT%H-%M-%S").is_ok()
        && uuid(thread)
        && uuid(rollout))
    .then_some((thread, rollout))
}

#[derive(Hash)]
struct Thread {
    path: String,
    directory: String,
    created: i64,
    other: bool,
}
#[derive(Clone, Copy, Debug, Hash, PartialEq)]
struct Bounds {
    start: u64,
    end: u64,
    from: u64,
    to: u64,
    began: i64,
    finished: i64,
}
#[derive(Default, Hash)]
pub(crate) struct Projection {
    next: Option<(u64, u64)>,
    digest: u128,
}
#[derive(Default)]
pub(crate) struct Index {
    threads: HashMap<String, Thread>,
    parents: HashMap<String, String>,
    projections: HashMap<String, Projection>,
    turns: Option<rusqlite::Connection>,
}

fn position(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

fn bounds(r: &rusqlite::Row<'_>) -> rusqlite::Result<Bounds> {
    Ok(Bounds {
        start: position(r, 0)?,
        end: position(r, 1)?,
        from: position(r, 2)?,
        to: position(r, 3)?,
        began: r.get(4)?,
        finished: r.get(5)?,
    })
}

impl Index {
    // The projection digests include the unique, complete turns. Sort the
    // map entries so the proof survives a process restart.
    pub fn hash_evidence(&self, hash: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.threads.iter().collect::<BTreeMap<_, _>>().hash(hash);
        self.parents.iter().collect::<BTreeMap<_, _>>().hash(hash);
        self.projections
            .iter()
            .collect::<BTreeMap<_, _>>()
            .hash(hash);
    }

    pub fn read(
        home: &Path,
        state: &rusqlite::Connection,
        logical: &HashSet<&str>,
        headers: &HashMap<String, Header>,
        physical: &HashSet<&str>,
    ) -> rusqlite::Result<Self> {
        let history = open_state(&home.join("thread_history_1.sqlite"))?;
        history.execute_batch("BEGIN")?;
        let mut scope = logical.clone();
        let witnesses: HashSet<_> = headers.values().filter_map(Header::parent).collect();
        scope.extend(witnesses.iter().copied());
        let mut index = Self::default();
        let base = "SELECT id,rollout_path,cwd,created_at,source FROM threads";
        state.prepare(base)?;
        let mut edges =
            state.prepare("SELECT child_thread_id,parent_thread_id FROM thread_spawn_edges")?;
        let mut projection=history.prepare("SELECT thread_id,next_rollout_ordinal,next_rollout_byte_offset FROM thread_history_projection_state")?;
        const COMPLETE: &str = "completed_at IS NOT NULL AND rollout_end_byte_offset IS NOT NULL AND rollout_end_ordinal IS NOT NULL AND rollout_byte_offset IS NOT NULL AND started_at IS NOT NULL";
        let mut turns=history.prepare(&format!("SELECT thread_id,turn_id,rollout_ordinal,rollout_end_ordinal,rollout_byte_offset,rollout_end_byte_offset,started_at,completed_at
            FROM thread_turns WHERE {COMPLETE}"))?;
        if headers.is_empty() {
            return Ok(index);
        }
        let ids: Vec<_> = scope.into_iter().collect();
        for batch in ids.chunks(512) {
            let markers = std::iter::repeat_n("?", batch.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut query = state.prepare(&format!("{base} WHERE id IN ({markers})"))?;
            let mut rows = query.query(rusqlite::params_from_iter(batch))?;
            while let Some(row) = rows.next()? {
                let id = row.get_ref(0)?.as_str()?;
                let path = location(row.get_ref(1)?.as_str()?);
                let cwd = native_spelling(row.get_ref(2)?.as_str()?);
                let source = row
                    .get_ref(4)?
                    .as_str_or_null()?
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
                let other = source.is_some_and(|v| v.pointer("/subagent/other").is_some());
                let directory = fingerprint(Source::Codex, "directory", &cwd);
                if index
                    .threads
                    .insert(
                        id.into(),
                        Thread {
                            path,
                            directory,
                            other,
                            created: row.get(3)?,
                        },
                    )
                    .is_some()
                {
                    return Err(rusqlite::Error::InvalidQuery);
                }
            }
        }
        if index.threads.is_empty() {
            return Ok(index);
        }
        let mut rows = edges.query([])?;
        while let Some(row) = rows.next()? {
            let child = row.get_ref(0)?.as_str()?;
            if logical.contains(child) {
                index
                    .parents
                    .entry(child.to_owned())
                    .and_modify(|p| p.clear())
                    .or_insert(row.get(1)?);
            }
        }
        let mut rows = projection.query([])?;
        while let Some(r) = rows.next()? {
            let id = r.get_ref(0)?.as_str()?;
            if !physical.contains(id) && !witnesses.contains(id) {
                continue;
            }
            let p = index.projections.entry(id.to_owned()).or_default();
            if p.next.replace((position(r, 1)?, position(r, 2)?)).is_some() {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        // A valid turn without a projection still vetoes "missing parent".
        let absent: HashSet<_> = witnesses
            .into_iter()
            .filter(|p| index.missing(p) && !logical.contains(p))
            .collect();
        let projected = headers.iter().any(|(rid, h)| {
            h.inherited()
                && index.threads.contains_key(&h.meta.id)
                && index.projections.contains_key(rid.as_str())
        });
        if absent.is_empty() && !projected {
            return Ok(index);
        }

        // Only candidate physical rollouts get turn bounds. Use a private
        // file-backed B-tree so a single very long history cannot fill RAM.
        let scratch = rusqlite::Connection::open("")?;
        scratch.execute_batch("PRAGMA cache_size=-512; PRAGMA journal_mode=OFF;
          CREATE TABLE turns(k TEXT PRIMARY KEY,rid TEXT,a,b,c,d,e,f,n INTEGER DEFAULT 0) WITHOUT ROWID;
          BEGIN")?;
        {
            let mut insert =
                scratch.prepare("INSERT OR IGNORE INTO turns VALUES(?,?,?,?,?,?,?,?,0)")?;
            let mut rows = turns.query([])?;
            while let Some(r) = rows.next()? {
                let id = r.get_ref(0)?.as_str()?;
                if absent.contains(id) {
                    index.projections.entry(id.to_owned()).or_default();
                }
                if !projected || !physical.contains(id) || !index.projections.contains_key(id) {
                    continue;
                }
                let key = fingerprint(Source::Codex, "turn", r.get_ref(1)?.as_str()?.trim());
                insert.execute(rusqlite::params![
                    key,
                    id,
                    position(r, 2)? as i64,
                    position(r, 3)? as i64,
                    position(r, 4)? as i64,
                    position(r, 5)? as i64,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?
                ])?;
            }
        }
        if !scratch.prepare("SELECT 1 FROM turns")?.exists([])? {
            return Ok(index);
        }
        {
            // Count all occurrences, including another thread, another
            // physical copy and whitespace variants of a matching turn.
            let mut all = history.prepare(&format!(
                "SELECT turn_id FROM thread_turns WHERE {COMPLETE}"
            ))?;
            let mut rows = all.query([])?;
            let mut mark = scratch.prepare("UPDATE turns SET n=n+1 WHERE k=?")?;
            while let Some(r) = rows.next()? {
                mark.execute([fingerprint(
                    Source::Codex,
                    "turn",
                    r.get_ref(0)?.as_str()?.trim(),
                )])?;
            }
        }
        scratch.execute_batch("DELETE FROM turns WHERE n<>1; COMMIT")?;
        {
            use siphasher::sip128::{Hasher128, SipHasher24};
            use std::hash::Hash;
            let mut digests = HashMap::new();
            let mut q = scratch.prepare("SELECT a,b,c,d,e,f,k,rid FROM turns ORDER BY k")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let hash = digests
                    .entry(r.get::<_, String>(7)?)
                    .or_insert_with(SipHasher24::new);
                (r.get_ref(6)?.as_str()?, bounds(r)?).hash(hash);
            }
            for (rid, hash) in digests {
                index.projections.get_mut(&rid).unwrap().digest = hash.finish128().as_u128();
            }
        }
        index.turns = Some(scratch);
        Ok(index)
    }

    fn turn(&self, rid: &str, key: &str) -> rusqlite::Result<Option<Bounds>> {
        use rusqlite::OptionalExtension;
        let Some(db) = &self.turns else {
            return Ok(None);
        };
        db.prepare_cached("SELECT a,b,c,d,e,f FROM turns WHERE k=?1 AND rid=?2")?
            .query_row([key, rid], bounds)
            .optional()
    }

    pub fn relevant(&self, id: &str, gaps: &Gaps) -> bool {
        gaps.events.contains_key(id)
            || self
                .parents
                .get(id)
                .is_some_and(|p| gaps.events.contains_key(p))
    }
    pub fn current(&self, id: &str, path: &Path) -> bool {
        self.threads
            .get(id)
            .is_some_and(|t| path.to_str().is_some_and(|s| location(s) == t.path))
    }
    pub fn missing(&self, id: &str) -> bool {
        !self.threads.contains_key(id) && !self.projections.contains_key(id)
    }
    pub fn possible_witness(&self, id: &str) -> bool {
        self.threads.get(id).is_some_and(|t| t.other) || self.parents.contains_key(id)
    }
}

#[derive(Clone, Deserialize)]
struct Base {
    thread_id: String,
    end_ordinal_exclusive: u64,
    end_byte_offset: u64,
}
#[derive(Clone, Deserialize)]
struct Meta {
    id: String,
    thread_id: Option<String>,
    session_id: Option<String>,
    parent_thread_id: Option<String>,
    history_mode: String,
    history_base: Option<Base>,
    forked_from_id: Option<String>,
    forked_from_ordinal_exclusive: Option<u64>,
    subagent_history_start_ordinal: Option<u64>,
    source: Option<serde_json::Value>,
    timestamp: String,
}
#[derive(Clone)]
pub(crate) struct Header {
    meta: Meta,
    directory: String,
    start: u64,
    created: i64,
    other: bool,
    spawned_by: Option<String>,
}
impl Header {
    pub fn parse(bytes: &[u8], id: &str) -> Option<Self> {
        let row: LogLine =
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()?;
        let raw = row.payload?.get();
        let mut m: Meta = serde_json::from_str(raw).ok()?;
        let start = row.ordinal?;
        if row.kind != "session_meta"
            || m.history_mode != "paginated"
            || m.id != id
            || m.thread_id.as_ref().is_some_and(|s| s != id)
            || m.history_base
                .as_ref()
                .map_or(0, |b| b.end_ordinal_exclusive)
                != start
        {
            return None;
        }
        let created = event_time(&row.timestamp, &None)
            .ok()?
            .timestamp_millis()
            .max(
                chrono::DateTime::parse_from_rfc3339(&m.timestamp)
                    .ok()?
                    .timestamp_millis(),
            );
        let source = m.source.take().unwrap_or_default();
        Some(Self {
            meta: m,
            other: source.pointer("/subagent/other").is_some(),
            spawned_by: source
                .pointer("/subagent/thread_spawn/parent_thread_id")
                .and_then(|s| s.as_str())
                .map(str::to_owned),
            start,
            created,
            directory: super::super::directory(Source::Codex, raw)?,
        })
    }
    pub fn base(&self) -> Option<&str> {
        self.meta
            .history_base
            .as_ref()
            .map(|b| b.thread_id.as_str())
    }
    pub fn inherited(&self) -> bool {
        self.base().is_some() || self.meta.subagent_history_start_ordinal.is_some()
    }
    pub fn parent(&self) -> Option<&str> {
        self.meta.parent_thread_id.as_deref()
    }

    pub fn cache_bytes(&self) -> usize {
        let m = &self.meta;
        size_of::<Self>()
            + self.directory.len()
            + m.id.len()
            + m.timestamp.len()
            + m.history_mode.len()
            + self.base().map_or(0, str::len)
            + [
                &m.thread_id,
                &m.session_id,
                &m.parent_thread_id,
                &m.forked_from_id,
                &self.spawned_by,
            ]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum::<usize>()
    }
}

#[derive(Default)]
pub(crate) struct Witnesses(BTreeMap<String, BTreeMap<String, String>>);
impl Witnesses {
    pub fn observe(&mut self, header: &Header, index: &Index, gaps: &Gaps) {
        let m = &header.meta;
        let Some(parent) = m.parent_thread_id.as_deref() else {
            return;
        };
        let Some(events) = gaps.events.get(parent) else {
            return;
        };
        let Some(child) = index.threads.get(&m.id) else {
            return;
        };
        let dir = &header.directory;
        let valid = child.other
            && m.session_id.as_deref() == Some(parent)
            && header.other
            && m.history_base.is_none()
            && m.forked_from_id.is_none()
            && m.forked_from_ordinal_exclusive.is_none()
            && m.subagent_history_start_ordinal.is_none()
            && index.parents.get(&m.id).is_none_or(|p| p == parent)
            && events.0 <= child.created
            && events.1 >= child.created
            && child.directory == *dir
            && gaps.agrees(parent, dir)
            && gaps.agrees(&m.id, dir);
        self.0.entry(parent.to_owned()).or_default().insert(
            m.id.clone(),
            if valid { dir.clone() } else { String::new() },
        );
    }
    pub fn finish(self, out: &mut Recovery) {
        for (parent, children) in self.0 {
            let Some(dir) = children.values().next() else {
                continue;
            };
            if dir.is_empty() || children.values().any(|s| s != dir) {
                continue;
            }
            let sid = session(&parent);

            let mut proof = String::new();
            for child in children.keys() {
                proof.push_str(&session(child))
            }
            out.reviews.insert(
                sid,
                Review {
                    directory: dir.clone(),
                    children: children.len() as i64,
                    witnesses: proof,
                },
            );
        }
    }
}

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
                && super::super::directory(Source::Codex, raw).as_ref()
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
            && super::super::directory(Source::Codex, raw).as_ref() != Some(&self.header.directory)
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
