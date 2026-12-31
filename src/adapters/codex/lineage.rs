//! Supplemental evidence only. Logical threads can have several physical
//! rollouts. A fork references a logical parent and a physical prefix. Keep
//! both identities separate from the event key used by the normal importer.
mod segment;
pub(crate) use segment::{CachedSegment, Segment};

use super::inference::{location, native_spelling};
use super::{LogLine, LogPayload, Parser, Source, decode, event_time, fingerprint, text, turn_key};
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
    pub(crate) consulted_turns: bool,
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

const TURNS: &str = "SELECT thread_id,turn_id,rollout_ordinal,rollout_end_ordinal,
    rollout_byte_offset,rollout_end_byte_offset,started_at,completed_at
    FROM thread_turns WHERE completed_at IS NOT NULL AND rollout_end_byte_offset IS NOT NULL
    AND rollout_end_ordinal IS NOT NULL AND rollout_byte_offset IS NOT NULL AND started_at IS NOT NULL";

impl Index {
    // Exact SQLite values, including type and row boundaries. An extra
    // invalidation on row reordering is safe. The index still checks global
    // turn uniqueness, so even a duplicate in an unrelated thread matters.
    pub(crate) fn hash_inputs(
        state: &rusqlite::Connection,
        history: &rusqlite::Connection,
        include_turns: bool,
        hash: &mut impl std::hash::Hasher,
    ) -> rusqlite::Result<()> {
        for (db, sql) in [
            (
                state,
                "SELECT id,rollout_path,cwd,created_at,source FROM threads",
            ),
            (
                state,
                "SELECT child_thread_id,parent_thread_id FROM thread_spawn_edges",
            ),
            (
                history,
                "SELECT thread_id,next_rollout_ordinal,next_rollout_byte_offset FROM thread_history_projection_state",
            ),
        ] {
            crate::sqlite_proof::rows(db, sql, hash)?;
        }
        if include_turns {
            crate::sqlite_proof::rows(history, TURNS, hash)?;
        } else {
            history.prepare(TURNS)?;
        }
        Ok(())
    }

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

    // Retained chains also depend on the registrations of the owner and
    // its parent. Include a missing parent as a distinct value.
    pub(crate) fn hash_dependency(&self, rid: &str, h: &Header, hash: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let sid = &h.meta.id;
        self.threads.get(sid).hash(hash);
        self.parents.get(sid).hash(hash);
        h.parent().and_then(|p| self.threads.get(p)).hash(hash);
        self.projections.get(rid).hash(hash);
    }

    pub fn read(
        history: &rusqlite::Connection,
        state: &rusqlite::Connection,
        logical: &HashSet<&str>,
        headers: &HashMap<String, Header>,
        physical: &HashSet<&str>,
    ) -> rusqlite::Result<Self> {
        let mut scope = logical.clone();
        let witnesses: HashSet<_> = headers.values().filter_map(Header::parent).collect();
        scope.extend(witnesses.iter().copied());
        let mut index = Self::default();
        let base = "SELECT id,rollout_path,cwd,created_at,source FROM threads";
        state.prepare(base)?;
        let mut edges =
            state.prepare("SELECT child_thread_id,parent_thread_id FROM thread_spawn_edges")?;
        let mut projection=history.prepare("SELECT thread_id,next_rollout_ordinal,next_rollout_byte_offset FROM thread_history_projection_state")?;
        let mut turns = history.prepare(TURNS)?;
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

        // The private pager grows on demand (up to 8 MiB) and spills larger
        // histories to disk. Its lifetime is one directory pass.
        index.consulted_turns = true;
        let scratch = rusqlite::Connection::open("")?;
        scratch.execute_batch("PRAGMA cache_size=-512; PRAGMA journal_mode=OFF;
          CREATE TABLE turns(k TEXT PRIMARY KEY,rid TEXT,a,b,c,d,e,f,n INTEGER DEFAULT 0) WITHOUT ROWID;
          BEGIN")?;
        let mut outside = false;
        {
            let mut insert = scratch.prepare(
                "INSERT INTO turns VALUES(?,?,?,?,?,?,?,?,1)
                 ON CONFLICT(k) DO UPDATE SET n=2 WHERE n=1",
            )?;
            let mut rows = turns.query([])?;
            let mut candidates = 0usize;
            while let Some(r) = rows.next()? {
                let id = r.get_ref(0)?.as_str()?;
                if absent.contains(id) {
                    index.projections.entry(id.to_owned()).or_default();
                }
                if !projected || !physical.contains(id) || !index.projections.contains_key(id) {
                    outside = true;
                    continue;
                }
                let key = fingerprint(Source::Codex, "turn", r.get_ref(1)?.as_str()?.trim());
                candidates += 1;
                match candidates {
                    2048 => scratch.execute_batch("PRAGMA cache_size=-2048")?,
                    12288 => scratch.execute_batch("PRAGMA cache_size=-8192")?,
                    _ => {}
                }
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
        if outside {
            // Outside rows have no local bounds but can still disqualify a
            // turn, including whitespace variants and other physical copies.
            let mut rows = turns.query([])?;
            let mut mark = scratch.prepare("UPDATE turns SET n=2 WHERE k=? AND n=1")?;
            while let Some(r) = rows.next()? {
                let id = r.get_ref(0)?.as_str()?;
                if physical.contains(id) && index.projections.contains_key(id) {
                    continue;
                }
                mark.execute([fingerprint(
                    Source::Codex,
                    "turn",
                    r.get_ref(1)?.as_str()?.trim(),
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

#[derive(Default, Hash)]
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
