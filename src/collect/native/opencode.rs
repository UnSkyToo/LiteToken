use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::{
    BATCH_BYTES, BATCH_EVENTS, Batch, Format, ScanError, SourceStats, archive_stamp,
    complete_file_result, disjoint_tokens, file_key, home, import, metadata, nonempty_env,
    usable_model, visit_directory,
};
use crate::adapters::ParseError;
use crate::adapters::opencode::Observation;
use crate::collect::staging::Spool;
use crate::domain::{Cursor, Source, Tokens, UsageEvent, fingerprint};
use crate::ingestion::cursor::ReplicaIndexes;
use crate::ingestion::{Attribution, scoped_key};
use crate::store::{Store, UsageBatch};

mod database;
mod directories;
mod message;
mod prefetch;
mod wal;

use database::scan_database;
pub(in crate::collect) use directories::resolve_labels;
pub(super) use message::json_message;
use message::{Message, json_data, non_usage_message};
pub(in crate::collect) use prefetch::{Prefetch, prefetch};
#[cfg(test)]
mod directory_tests;

const MAX_MESSAGE_BYTES: usize = super::super::MAX_LINE;
// Only the non-billable metadata check may stream beyond the normal message
// budget. Never deserialize large messages into usage or attribution objects.
const MAX_INSPECTION_BYTES: u64 = 64 * 1024 * 1024;

fn roots(configured: &str) -> Vec<PathBuf> {
    let data = nonempty_env("XDG_DATA_HOME")
        .filter(|path| path.is_absolute())
        .or_else(|| home().map(|home| home.join(".local").join("share")))
        .map(|root| root.join("opencode"));
    let explicit = if !configured.is_empty() {
        Some(PathBuf::from(configured))
    } else {
        nonempty_env("OPENCODE_DB").and_then(|path| {
            if path == Path::new(":memory:") {
                None
            } else if path.is_absolute() {
                Some(path)
            } else {
                data.as_ref().map(|root| root.join(path))
            }
        })
    };
    explicit.or(data).into_iter().collect()
}

fn databases(root: &Path, stats: &mut SourceStats) -> std::io::Result<Vec<PathBuf>> {
    let mut databases = Vec::new();
    for file in fs::read_dir(root)? {
        let Ok(file) = file else {
            stats.io_errors += 1;
            continue;
        };
        let name = file.file_name();
        let name = name.to_string_lossy();
        if (name.as_ref() == "opencode.db"
            || (name.starts_with("opencode-") && name.ends_with(".db")))
            && file.file_type().is_ok_and(|kind| kind.is_file())
        {
            databases.push(file.path());
        }
    }
    databases.sort();
    Ok(databases)
}

fn is_json(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn message_root(root: &Path, configured: &str, databases: &[PathBuf]) -> PathBuf {
    let messages = root.join("storage").join("message");
    if messages.is_dir() || configured.is_empty() || !databases.is_empty() {
        return messages;
    }
    let direct = root.join("message");
    if direct.is_dir() {
        direct
    } else {
        root.to_owned()
    }
}

pub(super) fn sync(
    configured: &str,
    store: &mut Store,
    stats: &mut SourceStats,
    watch: &mut Option<WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    let roots = roots(configured);
    let mut active = watch.take();
    let mut seen_db = false;
    stats.record_roots(&roots);
    for root in roots {
        let Some(info) = metadata(&root, stats) else {
            continue;
        };
        stats.found = true;
        if info.is_file() {
            if is_json(&root) {
                import(
                    Source::OpenCode,
                    Format::OpenCodeJson,
                    &root,
                    store,
                    stats,
                    progress,
                )?;
            } else {
                import_database(&root, store, stats, &mut active, progress)?;
                seen_db = true;
            }
        } else if info.is_dir() {
            let Ok(databases) = databases(&root, stats) else {
                stats.io_errors += 1;
                continue;
            };
            let messages = message_root(&root, configured, &databases);
            if messages.is_dir() {
                let mut discover = |entry: PathBuf, stats: &mut SourceStats| {
                    if is_json(&entry) {
                        import(
                            Source::OpenCode,
                            Format::OpenCodeJson,
                            &entry,
                            store,
                            stats,
                            progress,
                        )?;
                    }
                    Ok(())
                };
                visit_directory(&messages, stats, &mut discover)?;
            }
            for path in databases {
                import_database(&path, store, stats, &mut active, progress)?;
                seen_db = true;
            }
        }
    }
    stats.conflicts = store.opencode_conflicts()?;
    if seen_db && stats.io_errors == 0 && stats.skipped == 0 {
        *watch = active;
    }
    Ok(())
}

fn import_database(
    path: &Path,
    store: &mut Store,
    stats: &mut SourceStats,
    watch: &mut Option<WalWatch>,
    progress: &mut impl FnMut(&SourceStats),
) -> rusqlite::Result<()> {
    stats.files += 1;
    let key = file_key(Source::OpenCode, path);
    let saved = store.cursor(&key)?;
    let mut writer = DatabaseWriter::default();
    let result = scan_database(
        path,
        saved.as_ref(),
        stats,
        watch,
        progress,
        |cursor, events| writer.write_batch(store, &key, cursor, events),
    );
    complete_file_result(result, stats)
}

type Messages = Vec<Observation>;

#[derive(Default)]
struct DatabaseWriter {
    indexes: ReplicaIndexes,
    retry: Spool,
}

impl DatabaseWriter {
    fn write(
        &mut self,
        tx: &UsageBatch<'_>,
        key: &str,
        events: &[Observation],
    ) -> Result<usize, ScanError> {
        let changes = tx.write_opencode(key, events, &mut self.indexes)?;
        if let Some(index) = self
            .indexes
            .current
            .as_ref()
            .filter(|i| i.secondary_limited)
        {
            let deferred: Vec<_> = events
                .iter()
                .filter(|item| {
                    item.provenance.secondary.is_some()
                        && index.lookup(&item.event, item.layout).secondary.is_none()
                })
                .collect();
            if !deferred.is_empty() {
                self.retry.push(&deferred)?;
            }
        }
        Ok(changes)
    }

    fn reconcile(
        &mut self,
        tx: &UsageBatch<'_>,
        key: &str,
        cursor: &Cursor,
    ) -> Result<usize, ScanError> {
        let mut changes = 0;
        if !cursor.guard.is_empty() {
            tx.compact_opencode_models(key, &mut self.indexes)?;
            std::mem::take(&mut self.retry).replay(|events: Messages| {
                changes += tx.write_opencode(key, &events, &mut self.indexes)?;
                Ok(())
            })?;
        }
        Ok(changes)
    }

    fn write_batch(
        &mut self,
        store: &mut Store,
        key: &str,
        cursor: &Cursor,
        events: &[Observation],
    ) -> Result<usize, ScanError> {
        let batch = store.begin_batch()?;
        let mut changes = self.write(&batch, key, events)?;
        changes += self.reconcile(&batch, key, cursor)?;
        batch.commit_opencode(key, cursor, &mut self.indexes)?;
        Ok(changes)
    }
}

// data_version is comparable only on the same connection. Keep at most
// one read-only connection to an already live WAL, with no open transaction.
// The version catches commits of previously uncommitted WAL pages. File
// stamps separately invalidate replacements and non-SQLite writes.
pub(in crate::collect) struct WalWatch {
    db: crate::external_db::ExternalDb,
    key: String,
    guard: String,
    identity: wal::Identity,
    kv: Option<wal::KvProof>,
    version: i64,
}

impl WalWatch {
    fn reusable(&mut self, path: &Path, stamp: &str, identity: &wal::Identity) -> bool {
        let Some(current) = version(&self.db) else {
            return false;
        };
        if current == self.version {
            return self.guard == stamp && *identity == self.identity;
        }
        // Verify only small, uninterrupted runs of commits confined to
        // existing kv leaf pages. Any ambiguity takes the message path.
        if !self.identity.same_files(identity)
            || self
                .kv
                .as_mut()
                .and_then(|kv| kv.advance(&self.db, path, current))
                .is_none()
        {
            return false;
        }
        self.version = current;
        true
    }
}

fn version(db: &Connection) -> Option<i64> {
    db.query_row("PRAGMA main.data_version", [], |r| r.get(0))
        .ok()
}

fn database_stamp(path: &Path) -> std::io::Result<String> {
    let base = archive_stamp(&File::open(path)?)?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = match File::open(wal) {
        Ok(file) => archive_stamp(&file)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    Ok(format!("sqlite:{base}:{wal}"))
}

fn table(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

fn open_database(
    path: &Path,
    timeout: Option<std::time::Duration>,
) -> rusqlite::Result<crate::external_db::ExternalDb> {
    let db = crate::external_db::open(path)?;
    if let Some(timeout) = timeout {
        db.busy_timeout(timeout)?;
    }
    db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-2048; BEGIN;",
    )?;
    Ok(db)
}

#[cfg(test)]
pub(super) mod metrics {
    use std::cell::Cell;
    thread_local! {
        pub(crate) static PARSED:Cell<usize>=const{Cell::new(0)};
        pub(crate) static STREAMS:Cell<usize>=const{Cell::new(0)};
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_open_code_models_use_only_an_explicit_vendor() {
        let parse = |provider: Option<&str>, model: serde_json::Value, name: Option<&str>| {
            let body = serde_json::json!({
                "role":"assistant","providerID":provider,"modelID":name,"model":model,
                "time":{"created":1000,"completed":2000},
                "tokens":{"input":100,"output":10},"cost":1
            })
            .to_string();
            let message: Message<'_> = serde_json::from_str(&body).unwrap();
            message
                .event(None, "test-session", "test-message", 1000, 2000, true)
                .unwrap()
                .unwrap()
                .event
        };
        let inferred = parse(Some("openai"), serde_json::Value::Null, None);
        assert_eq!(inferred.model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(inferred.recorded_cost, Some(1_000_000_000_000));
        let named = parse(Some("openai"), serde_json::Value::Null, Some("explicit-id"));
        assert_eq!(named.key, inferred.key);
        assert_eq!(named.model.as_deref(), Some("openai/explicit-id"));
        assert_eq!(
            parse(Some("openai"), serde_json::Value::Null, Some("gpt-5.4"))
                .model
                .as_deref(),
            Some("gpt-5.4")
        );
        assert_eq!(
            parse(None, serde_json::json!({"providerID":"google"}), None)
                .model
                .as_deref(),
            Some("gemini-3.5-flash-lite")
        );
        assert!(
            parse(Some("gateway"), serde_json::Value::Null, None)
                .model
                .is_none()
        );
    }

    #[test]
    fn keeps_zero_only_for_documented_free_opencode_routes() {
        let recorded = |provider, model, cost: serde_json::Value| {
            let body = serde_json::json!({
                "role": "assistant", "modelID": model, "providerID": provider,
                "time": { "created": 1000, "completed": 2000 },
                "tokens": { "input": 100, "output": 10 }, "cost": cost,
            })
            .to_string();
            let message: Message<'_> = serde_json::from_str(&body).unwrap();
            message
                .event(None, "test-session", "test-message", 1000, 2000, true)
                .unwrap()
                .unwrap()
                .event
                .recorded_cost
        };
        assert_eq!(recorded("opencode", "mimo-v2-pro-free", 0.into()), Some(0));
        assert_eq!(recorded("opencode", "big-pickle", 0.into()), Some(0));
        for id in [
            "mimo-v2.6-flash-free",
            "muse-ember-1.1-free",
            "hy4-flash-free",
        ] {
            assert_eq!(recorded("opencode", id, 0.into()), Some(0));
            assert_eq!(recorded("custom", id, 0.into()), None);
            assert_eq!(recorded("opencode", id, serde_json::Value::Null), None);
            assert_eq!(recorded("opencode", id, 1.into()), Some(1_000_000_000_000));
        }
        assert_eq!(recorded("opencode", "custom-free", 0.into()), None);
        assert_eq!(recorded("custom", "big-pickle", 0.into()), None);
        assert_eq!(recorded("opencode", "kimi-k3", 0.into()), None);
        assert_eq!(
            recorded("opencode", "big-pickle", serde_json::Value::Null),
            None
        );
        assert_eq!(
            recorded("opencode", "big-pickle", 1.into()),
            Some(1_000_000_000_000)
        );
    }
}
