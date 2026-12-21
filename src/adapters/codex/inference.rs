//! Corroborate a log's owner independently of whichever thread is being
//! replayed inside it. These hints never become direct usage attribution.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::{LogLine, LogPayload, Parser, Source, decode, fingerprint, open_state, text, turn_key};
use crate::domain::UsageEvent;
use crate::ingestion::{CodexResponse, Evidence, IngestRecord};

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
    pub(crate) fn read(path: &Path) -> rusqlite::Result<Self> {
        let db = open_state(path)?;
        db.execute_batch("BEGIN")?;
        let mut threads = HashMap::new();
        let mut invalid = HashSet::new();
        let mut query = db.prepare(
            "SELECT id,rollout_path,created_at,cwd FROM threads
             WHERE typeof(id)='text' AND id<>'' AND typeof(rollout_path)='text'
             AND rollout_path<>'' AND typeof(created_at)='integer'",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let session = digest("session", row.get_ref(0)?.as_str()?);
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
            if threads.insert(session.clone(), thread).is_some() {
                invalid.insert(session);
            }
        }
        let mut parents = HashMap::new();
        if let Ok(mut edges) =
            db.prepare("SELECT child_thread_id,parent_thread_id FROM thread_spawn_edges")
        {
            let mut rows = edges.query([])?;
            while let Some(row) = rows.next()? {
                let child = digest("session", row.get_ref(0)?.as_str()?);
                let parent = digest("session", row.get_ref(1)?.as_str()?);
                if child == parent || parents.insert(child.clone(), parent).is_some() {
                    invalid.insert(child);
                }
            }
        }
        let mut owners = HashMap::new();
        for (session, thread) in &threads {
            let agent = parents.get(session).and_then(|parent| {
                let cwd = thread.cwd.as_ref()?;
                (!invalid.contains(parent) && threads.get(parent)?.cwd.as_ref() == Some(cwd))
                    .then(|| (parent.clone(), cwd.clone()))
            });
            let owner = (!invalid.contains(session)).then(|| Owner {
                session: session.clone(),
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

pub(crate) enum Proof {
    Context {
        session: String,
        turn: String,
        directory: String,
    },
    Closed {
        session: String,
        turn: String,
        directory: String,
        snapshots: Vec<UsageEvent>,
    },
    Agent {
        session: String,
        parent: String,
        directory: String,
        event: Box<UsageEvent>,
        response: CodexResponse,
    },
}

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
