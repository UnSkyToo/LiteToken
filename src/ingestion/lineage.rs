//! Opaque, transient evidence exchanged between the log verifier and writer.
use super::{CodexResponse, Source, UsageEvent, fingerprint};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct Gaps {
    pub events: HashMap<String, (i64, i64)>,
    pub directories: HashMap<String, String>,
}
impl Gaps {
    pub(crate) fn agrees(&self, id: &str, dir: &str) -> bool {
        self.directories
            .get(&fingerprint(Source::Codex, "session", id))
            .is_none_or(|d| d == dir)
    }
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Hint {
    pub event: UsageEvent,
    pub session: String,
    pub directory: String,
    pub kind: i32,
    pub response: Option<CodexResponse>,
}
pub(crate) struct Review {
    pub directory: String,
    pub witnesses: String,
    pub children: i64,
}
#[derive(Default)]
pub(crate) struct Recovery {
    pub events: HashMap<String, Hint>,
    pub reviews: HashMap<String, Review>,
    duplicates: HashSet<String>,
}
impl Recovery {
    pub(crate) fn insert(&mut self, h: Hint) {
        let key = &h.event.key;
        if self.events.remove(key).is_some() {
            self.duplicates.insert(key.clone());
        } else if !self.duplicates.contains(key) {
            self.events.insert(key.clone(), h);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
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
