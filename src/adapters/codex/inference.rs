//! Corroborate a log's owner independently of whichever thread is being
//! replayed inside it. These hints never become direct usage attribution.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::{LogLine, LogPayload, Parser, Source, decode, fingerprint, text, turn_key};
use crate::domain::UsageEvent;
use crate::ingestion::{Evidence, IngestRecord};

fn digest(kind: &str, value: &str) -> String {
    fingerprint(Source::Codex, kind, value)
}

pub(super) fn native_spelling(path: &str) -> String {
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
}

// Only compare registry paths against already discovered files. Never open
// a path from a thread record or from the user's working directory fields.
pub(super) fn location(path: &str) -> String {
    let mut path = native_spelling(path);
    if cfg!(windows) {
        path = path.replace('/', r"\").to_lowercase();
    }
    digest("rollout", path.strip_suffix(".zst").unwrap_or(&path))
}

struct Thread {
    path: String,
    created: i64,
    cwd: Option<String>,
}

pub(crate) struct Owner {
    session: String,
    created: i64,
    // Confirmed spawn edge and matching child/parent state directories.
    agent: Option<(String, String)>,
}

impl Owner {
    pub(crate) fn signature(&self) -> String {
        digest(
            "registration",
            &format!("{}:{}:{:?}", self.session, self.created, self.agent),
        )
    }
}

pub(crate) struct Registry(HashMap<String, Option<Owner>>);

impl Registry {
    pub(crate) fn read<'a>(
        db: &rusqlite::Connection,
        paths: impl Iterator<Item = &'a Path>,
    ) -> rusqlite::Result<Self> {
        let wanted: HashSet<_> = paths.filter_map(Path::to_str).map(location).collect();
        let mut threads = HashMap::new();
        let mut invalid = HashSet::new();
        let valid = "typeof(id)='text' AND id<>'' AND typeof(rollout_path)='text'
             AND rollout_path<>'' AND typeof(created_at)='integer'";
        // A path cannot be looked up by a textual equality predicate: Windows
        // spelling, separators and compression suffixes are significant here.
        let mut query = db.prepare(&format!(
            "SELECT id,rollout_path FROM threads WHERE {valid}"
        ))?;
        if wanted.is_empty() {
            return Ok(Self(HashMap::new()));
        }
        let mut rows = query.query([])?;
        let mut matched = HashMap::new();
        while let Some(row) = rows.next()? {
            let path = location(row.get_ref(1)?.as_str()?);
            if wanted.contains(&path) {
                matched
                    .entry(path)
                    .and_modify(|id| *id = None)
                    .or_insert(Some(row.get::<_, String>(0)?));
            }
        }
        drop(rows);
        let ids: HashSet<_> = matched.values().flatten().cloned().collect();
        let mut parents = HashMap::new();
        let mut targets = ids.clone();
        if !ids.is_empty()
            && let Ok(mut edges) =
                db.prepare("SELECT child_thread_id,parent_thread_id FROM thread_spawn_edges")
        {
            // Only retain one hop. A duplicate edge of a parent invalidates
            // that parent's testimony even if its own log is offline.
            for pass in 0..2 {
                let mut rows = edges.query([])?;
                while let Some(row) = rows.next()? {
                    let child = row.get_ref(0)?.as_str()?;
                    if (pass == 0) != ids.contains(child) || !targets.contains(child) {
                        continue;
                    }
                    let parent = row.get_ref(1)?.as_str()?;
                    if child == parent
                        || parents
                            .insert(child.to_owned(), parent.to_owned())
                            .is_some()
                    {
                        invalid.insert(child.to_owned());
                    }
                }
                if pass == 0 {
                    targets.extend(
                        parents
                            .iter()
                            .filter(|(id, _)| !invalid.contains(*id))
                            .map(|(_, parent)| parent.clone()),
                    );
                    if targets.len() == ids.len() {
                        break;
                    }
                }
            }
        }
        let keys: Vec<_> = targets.iter().collect();
        for chunk in keys.chunks(512) {
            let markers = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut query=db.prepare(&format!("SELECT id,rollout_path,created_at,cwd FROM threads WHERE {valid} AND id IN ({markers})"))?;
            let mut rows = query.query(rusqlite::params_from_iter(chunk))?;
            while let Some(row) = rows.next()? {
                let id = row.get::<_, String>(0)?;
                let thread = Thread {
                    path: location(row.get_ref(1)?.as_str()?),
                    created: row.get(2)?,
                    cwd: row
                        .get_ref(3)?
                        .as_str()
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(|s| digest("directory", &native_spelling(s))),
                };
                if threads.insert(id.clone(), thread).is_some() {
                    invalid.insert(id);
                }
            }
        }
        let mut owners = HashMap::new();
        for (id, thread) in &threads {
            if matched.get(&thread.path).and_then(Option::as_ref) != Some(id) {
                continue;
            }
            let agent = parents.get(id).and_then(|parent| {
                let cwd = thread.cwd.as_ref()?;
                (!invalid.contains(parent) && threads.get(parent)?.cwd.as_ref() == Some(cwd))
                    .then(|| (digest("session", parent), cwd.clone()))
            });
            let owner = (!invalid.contains(id)).then(|| Owner {
                session: digest("session", id),
                created: thread.created,
                agent,
            });
            owners
                .entry(thread.path.clone())
                .and_modify(|other| *other = None)
                .or_insert(owner);
        }
        Ok(Self(owners))
    }

    pub(crate) fn owner(&self, path: &Path) -> Option<&Owner> {
        self.0.get(&location(path.to_str()?))?.as_ref()
    }
}

use crate::ingestion::lineage::Proof;
struct Window {
    turn: String,
    last: u64,
    directory: Option<String>,
    snapshots: Vec<UsageEvent>,
    buffered: usize,
}

#[derive(Default)]
pub(crate) struct Tracker {
    first_meta: bool,
    owner_verified: bool,
    agent_verified: bool,
    window: Option<Window>,
}

impl Tracker {
    pub(crate) fn interrupt(&mut self) {
        self.window = None;
    }

    pub(crate) fn agent_verified(&self) -> bool {
        self.agent_verified
    }

    pub(crate) fn observe(
        &mut self,
        parser: &Parser,
        owner: Option<&Owner>,
        line: &[u8],
        item: Option<IngestRecord>,
    ) -> Option<Proof> {
        let row: LogLine = serde_json::from_slice(line).ok()?;
        if !matches!(
            row.kind.as_str(),
            "session_meta" | "turn_context" | "event_msg" | "token_usage_record"
        ) {
            return None;
        }
        let payload: LogPayload = decode(row.payload).ok()??;
        let state = &parser.state.codex;
        if row.kind == "session_meta" {
            self.interrupt();
            if !self.first_meta {
                self.first_meta = true;
                let owner = owner?;
                let thread = state.thread.as_deref()?;
                self.owner_verified = !state.missing_thread
                    && digest("session", thread) == owner.session
                    && text(&payload.id).is_none_or(|s| s == thread);
                if let Some((parent, cwd)) = &owner.agent {
                    self.agent_verified = self.owner_verified
                        && text(&payload.forked_from_id)
                            .is_some_and(|p| digest("session", p) == *parent)
                        && super::super::directory(Source::Codex, row.payload?.get()).as_ref()
                            == Some(cwd);
                }
            } else if let Some(owner) = owner
                && let Some((parent, _)) = &owner.agent
                && state
                    .thread
                    .as_deref()
                    .is_some_and(|id| digest("session", id) == owner.session)
                && text(&payload.forked_from_id).is_some_and(|p| digest("session", p) != *parent)
            {
                self.agent_verified = false;
            }
            return None;
        }
        let thread = state.thread.as_deref()?;
        let own = owner.filter(|o| self.owner_verified && digest("session", thread) == o.session);
        let same_thread = text(&payload.thread_id).is_none_or(|t| t == thread);
        if !same_thread {
            self.interrupt();
        }
        let ordinal = row.ordinal;
        let valid = own.is_some()
            && !state.missing_thread
            && !state.ambiguous_fork
            && !state.is_inherited(&row)
            && same_thread
            && ordinal.is_some();
        let Ok(turn) = turn_key(&row) else {
            self.interrupt();
            return None;
        };
        match (row.kind.as_str(), text(&payload.kind)) {
            ("turn_context", _) => {
                if let Some(w) = self.window.as_mut() {
                    if valid
                        && turn.as_ref() == Some(&w.turn)
                        && let Some(ctx) = state.directory.as_ref()
                        && ordinal.is_some_and(|n| n > w.last)
                        && w.directory.as_ref().is_none_or(|d| d == &ctx.key)
                    {
                        w.last = ordinal?;
                        w.directory = Some(ctx.key.clone());
                    } else {
                        self.interrupt();
                    }
                }
                // An additional copy may contradict a previously closed turn.
                if !same_thread || state.missing_thread {
                    return None;
                }
                Some(Proof::Context {
                    session: digest("session", thread),
                    turn: turn?,
                    directory: super::super::directory(Source::Codex, row.payload?.get())?,
                })
            }
            ("event_msg", Some("task_started" | "turn_started")) => {
                self.interrupt();
                if valid {
                    self.window = Some(Window {
                        turn: turn?,
                        last: ordinal?,
                        directory: None,
                        snapshots: Vec::new(),
                        buffered: 0,
                    });
                }
                None
            }
            ("event_msg", Some("user_message")) => {
                if !same_thread
                    || self
                        .window
                        .as_ref()
                        .is_some_and(|w| turn.as_ref() != Some(&w.turn))
                {
                    self.interrupt();
                }
                None
            }
            ("event_msg", Some("token_count")) => {
                let Some(IngestRecord::Usage(item)) = item else {
                    return None;
                };
                let w = self.window.as_mut()?;
                if !valid
                    || ordinal.is_none_or(|n| n <= w.last)
                    || turn.as_ref().is_some_and(|t| t != &w.turn)
                {
                    self.interrupt();
                    return None;
                }
                w.last = ordinal?;
                let ctx = state.directory.as_ref()?;
                if turn.is_none()
                    && ctx.turn.as_ref() == Some(&w.turn)
                    && w.directory.as_ref() == Some(&ctx.key)
                    && item.event.key.starts_with("snapshot:")
                    && item.event.timestamp >= own?.created
                    && item.attribution.session.as_ref() == Some(&own?.session)
                    && item.attribution.directory.is_none()
                {
                    // Bound unclosed or maliciously long turns. Never publish a partial list.
                    w.buffered +=
                        item.event.key.len() + item.event.model.as_ref().map_or(0, String::len);
                    if w.snapshots.len() >= 4096 || w.buffered > 4 * 1024 * 1024 {
                        self.interrupt();
                        return None;
                    }
                    w.snapshots.push(item.event);
                }
                None
            }
            (
                "event_msg",
                Some("task_complete" | "turn_complete" | "turn_completed" | "turn_aborted"),
            ) => {
                let w = self.window.take()?;
                if !valid || turn? != w.turn || ordinal? <= w.last || w.snapshots.is_empty() {
                    return None;
                }
                Some(Proof::Closed {
                    session: own?.session.clone(),
                    turn: w.turn,
                    directory: w.directory?,
                    snapshots: w.snapshots,
                })
            }
            ("token_usage_record", _) => {
                let owner = owner?;
                let (parent, dir) = owner.agent.as_ref()?;
                if !self.agent_verified
                    || state.missing_thread
                    || digest("session", thread) != *parent
                    || text(&payload.session_id) != Some(thread)
                    || digest("session", text(&payload.thread_id)?) != owner.session
                {
                    return None;
                }
                let Some(IngestRecord::Usage(item)) = item else {
                    return None;
                };
                if item.attribution.session.as_ref() != Some(&owner.session)
                    || item.attribution.directory.is_some()
                    || item.event.timestamp < owner.created
                    || !item.event.key.starts_with("response:")
                {
                    return None;
                }
                let Evidence::Codex(response) = item.evidence else {
                    return None;
                };
                if !response.explicit_thread || response.id.is_none() {
                    return None;
                }
                Some(Proof::Agent {
                    session: owner.session.clone(),
                    parent: parent.clone(),
                    directory: dir.clone(),
                    event: Box::new(item.event),
                    response,
                })
            }
            _ => None,
        }
    }
}
