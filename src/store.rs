use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use chrono::{Local, NaiveDate, NaiveTime, Offset, TimeZone};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, ToSql, Transaction, TransactionBehavior, params,
    params_from_iter,
};

use crate::adapters::{has_usage, monotonic_merge, normalize_claude_usage};
use crate::domain::{
    Breakdown, CodexResponse, Cursor, DateBucket, FeeDetails, FeeGap, GroupBy, IngestRecord,
    Period, PriorEvent, Query, Report, Source, SourceCoverage, SourceCoverages, Tokens, Totals,
    UnpricedCounts, UsageEvent, UsageOptions, UsagePage, UsagePosition,
};
use crate::pricing::{PriceBasis, PriceError, UsagePrice, usage_price};

mod codex;
mod details;
mod history;
mod rollouts;

pub(crate) use rollouts::{LegacyCodexCursor, RolloutIdentity, SavedRollout};

const USAGE_SCHEMA_VERSION: u32 = 5;
// Preserve the format tier ahead of the observation time in the stored revision.
pub(crate) const GEMINI_JSONL_PRIORITY: i64 = 1 << 62;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage_events (
    source TEXT NOT NULL,
    event_key TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    recorded_cost_units TEXT,
    source_revision INTEGER,
    PRIMARY KEY (source, event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS usage_by_timestamp ON usage_events (timestamp);
CREATE INDEX IF NOT EXISTS usage_by_source_model ON usage_events (source, model);
CREATE TABLE IF NOT EXISTS claude_fragments (
    event_key TEXT PRIMARY KEY,
    input_tokens INTEGER,
    output_tokens INTEGER,
    reported_total INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    model TEXT
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS rollout_files (
    cursor_key TEXT PRIMARY KEY,
    name_key TEXT NOT NULL,
    namespace TEXT NOT NULL,
    compressed INTEGER NOT NULL,
    content_length INTEGER NOT NULL,
    content_hash INTEGER NOT NULL,
    physical_id TEXT,
    prior_scope TEXT
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS rollout_by_name ON rollout_files (name_key, compressed);
CREATE INDEX IF NOT EXISTS rollout_by_namespace ON rollout_files (namespace, compressed);
CREATE TABLE IF NOT EXISTS retired_rollout_files (
    physical_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    content_length INTEGER NOT NULL,
    content_hash INTEGER NOT NULL,
    prior_scope TEXT,
    name_key TEXT,
    PRIMARY KEY (physical_id, namespace)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS rollout_archive_prefixes (
    namespace TEXT NOT NULL,
    byte_offset INTEGER NOT NULL,
    content_hash INTEGER NOT NULL,
    PRIMARY KEY (namespace, byte_offset, content_hash)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS rollout_audits (
    namespace TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_forks (
    thread TEXT PRIMARY KEY,
    parent TEXT NOT NULL,
    cutoff INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_response_origins (
    event_key TEXT PRIMARY KEY,
    origin TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    response_id TEXT,
    inferred INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS codex_responses_by_ordinal ON codex_response_origins (origin, ordinal);
CREATE TABLE IF NOT EXISTS codex_response_observations (
    observation_key TEXT PRIMARY KEY,
    origin TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    response_id TEXT NOT NULL,
    explicit_thread INTEGER NOT NULL,
    legacy INTEGER NOT NULL,
    event_key TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS codex_observation_slot ON codex_response_observations (origin, ordinal);
CREATE INDEX IF NOT EXISTS codex_observation_event ON codex_response_observations (event_key);
CREATE TABLE IF NOT EXISTS codex_replay_evidence (
    legacy_key TEXT NOT NULL,
    event_key TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    PRIMARY KEY (legacy_key, event_key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS rollout_replay_evidence (
    source TEXT NOT NULL,
    legacy_key TEXT NOT NULL,
    event_key TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    PRIMARY KEY (source, legacy_key, event_key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS gemini_observations (
    cursor_key TEXT NOT NULL,
    event_key TEXT NOT NULL,
    projection INTEGER NOT NULL,
    PRIMARY KEY (cursor_key, event_key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sync_cursors (
    cursor_key TEXT PRIMARY KEY,
    byte_offset INTEGER NOT NULL CHECK (byte_offset >= 0),
    state TEXT NOT NULL,
    guard TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS codex_legacy_guard ON sync_cursors (guard)
    WHERE cursor_key GLOB 'codex:*' AND byte_offset > 0
      AND (state NOT GLOB 'rollout-*' OR state = 'rollout-review:');
CREATE TABLE IF NOT EXISTS legacy_rollout_bindings (
    cursor_key TEXT PRIMARY KEY,
    scope TEXT NOT NULL
) WITHOUT ROWID;
";

const UPSERT_EVENT: &str = "
INSERT INTO usage_events (
    source, event_key, timestamp, model, input_tokens, output_tokens,
    total_tokens, cache_read_tokens, cache_write_tokens, cache_write_extended_tokens,
    recorded_cost_units, source_revision
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
ON CONFLICT (source, event_key) DO UPDATE SET
    timestamp = MIN(usage_events.timestamp, excluded.timestamp),
    model = COALESCE(usage_events.model, excluded.model),
    input_tokens = COALESCE(MAX(usage_events.input_tokens, excluded.input_tokens), usage_events.input_tokens, excluded.input_tokens),
    output_tokens = COALESCE(MAX(usage_events.output_tokens, excluded.output_tokens), usage_events.output_tokens, excluded.output_tokens),
    total_tokens = COALESCE(MAX(usage_events.total_tokens, excluded.total_tokens), usage_events.total_tokens, excluded.total_tokens),
    cache_read_tokens = COALESCE(MAX(usage_events.cache_read_tokens, excluded.cache_read_tokens), usage_events.cache_read_tokens, excluded.cache_read_tokens),
    cache_write_tokens = COALESCE(MAX(usage_events.cache_write_tokens, excluded.cache_write_tokens), usage_events.cache_write_tokens, excluded.cache_write_tokens),
    cache_write_extended_tokens = COALESCE(MAX(usage_events.cache_write_extended_tokens, excluded.cache_write_extended_tokens), usage_events.cache_write_extended_tokens, excluded.cache_write_extended_tokens)
WHERE excluded.timestamp < usage_events.timestamp
    OR (usage_events.model IS NULL AND excluded.model IS NOT NULL)
    OR (excluded.input_tokens IS NOT NULL AND (usage_events.input_tokens IS NULL OR excluded.input_tokens > usage_events.input_tokens))
    OR (excluded.output_tokens IS NOT NULL AND (usage_events.output_tokens IS NULL OR excluded.output_tokens > usage_events.output_tokens))
    OR (excluded.total_tokens IS NOT NULL AND (usage_events.total_tokens IS NULL OR excluded.total_tokens > usage_events.total_tokens))
    OR (excluded.cache_read_tokens IS NOT NULL AND (usage_events.cache_read_tokens IS NULL OR excluded.cache_read_tokens > usage_events.cache_read_tokens))
    OR (excluded.cache_write_tokens IS NOT NULL AND (usage_events.cache_write_tokens IS NULL OR excluded.cache_write_tokens > usage_events.cache_write_tokens))
    OR (excluded.cache_write_extended_tokens IS NOT NULL AND (usage_events.cache_write_extended_tokens IS NULL OR excluded.cache_write_extended_tokens > usage_events.cache_write_extended_tokens));
";

const UPSERT_NATIVE_EVENT: &str = "
INSERT INTO usage_events (
    source, event_key, timestamp, model, input_tokens, output_tokens, total_tokens,
    cache_read_tokens, cache_write_tokens, cache_write_extended_tokens, recorded_cost_units,
    source_revision
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
ON CONFLICT (source, event_key) DO UPDATE SET
    timestamp = excluded.timestamp,
    model = COALESCE(excluded.model, usage_events.model),
    input_tokens = excluded.input_tokens,
    output_tokens = excluded.output_tokens,
    total_tokens = excluded.total_tokens,
    cache_read_tokens = excluded.cache_read_tokens,
    cache_write_tokens = excluded.cache_write_tokens,
    cache_write_extended_tokens = excluded.cache_write_extended_tokens,
    recorded_cost_units = excluded.recorded_cost_units,
    source_revision = excluded.source_revision
WHERE (usage_events.source_revision IS NULL OR excluded.source_revision >= usage_events.source_revision)
    AND (usage_events.timestamp, usage_events.model, usage_events.input_tokens, usage_events.output_tokens,
         usage_events.total_tokens, usage_events.cache_read_tokens, usage_events.cache_write_tokens,
         usage_events.cache_write_extended_tokens, usage_events.recorded_cost_units, usage_events.source_revision)
        IS NOT
        (excluded.timestamp, COALESCE(excluded.model, usage_events.model), excluded.input_tokens, excluded.output_tokens,
         excluded.total_tokens, excluded.cache_read_tokens, excluded.cache_write_tokens,
         excluded.cache_write_extended_tokens, excluded.recorded_cost_units, excluded.source_revision);
";

const UPSERT_CURSOR: &str = "
INSERT INTO sync_cursors (cursor_key, byte_offset, state, guard) VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (cursor_key) DO UPDATE SET
    byte_offset = excluded.byte_offset, state = excluded.state, guard = excluded.guard;
";

const EVENT_COLUMNS: &str = "timestamp, source, model, input_tokens, output_tokens, total_tokens,
                            cache_read_tokens, cache_write_tokens, cache_write_extended_tokens,
                            recorded_cost_units";

pub struct Store {
    connection: Connection,
}

pub(crate) struct ReportReader {
    connection: Connection,
}

impl ReportReader {
    pub(crate) fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(Self { connection })
    }

    pub(crate) fn report(
        &self,
        query: &Query,
        codex_review_luna: bool,
    ) -> rusqlite::Result<Report> {
        report_in_timezone(&self.connection, query, &Local, codex_review_luna)
    }

    pub(crate) fn coverage(&self, dates: &Query) -> rusqlite::Result<SourceCoverages> {
        coverage_in_timezone(&self.connection, dates, &Local)
    }

    #[cfg(test)]
    pub(crate) fn usage_page(
        &self,
        query: &Query,
        options: UsageOptions,
        position: &UsagePosition,
        codex_review_luna: bool,
    ) -> rusqlite::Result<UsagePage> {
        details::page(
            &self.connection,
            query,
            &Local,
            options,
            position,
            codex_review_luna,
        )
    }

    pub(crate) fn usage_page_interruptible(
        &self,
        query: &Query,
        options: UsageOptions,
        position: &UsagePosition,
        codex_review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<UsagePage>> {
        details::page_interruptible(
            &self.connection,
            query,
            &Local,
            options,
            position,
            codex_review_luna,
            should_yield,
        )
    }

    pub(crate) fn release_cache(&self) {
        let _ = self.connection.release_memory();
    }
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        connection.execute_batch(SCHEMA)?;
        let has_extended = usage_column_exists(&connection, "cache_write_extended_tokens")?;
        let has_cost = usage_column_exists(&connection, "recorded_cost_units")?;
        let has_revision = usage_column_exists(&connection, "source_revision")?;
        let schema: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if !has_extended || !has_cost || !has_revision || schema < USAGE_SCHEMA_VERSION {
            let transaction = connection.transaction()?;
            if !has_extended {
                transaction.execute_batch(
                    "ALTER TABLE usage_events ADD COLUMN cache_write_extended_tokens INTEGER;
                     UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
                     WHERE cursor_key LIKE 'claude:%';",
                )?;
            }
            if !has_cost {
                transaction.execute_batch(
                    "ALTER TABLE usage_events ADD COLUMN recorded_cost_units TEXT;",
                )?;
            }
            if !has_revision {
                transaction.execute_batch(
                    "ALTER TABLE usage_events ADD COLUMN source_revision INTEGER;",
                )?;
            }
            if schema == 0 {
                // Old Gemini revisions encoded the format only in their low bit.
                // Keep the stored provenance even if the original JSONL is gone.
                transaction.execute(
                    "UPDATE usage_events SET source_revision = MIN(source_revision / 2, ?1 - 1)
                        + CASE WHEN source_revision % 2 = 1 THEN ?1 ELSE 0 END
                     WHERE source = 'gemini' AND source_revision IS NOT NULL",
                    [GEMINI_JSONL_PRIORITY],
                )?;
                transaction.execute_batch(
                    "UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
                     WHERE cursor_key GLOB 'claude:*' OR cursor_key GLOB 'opencode:*'
                        OR cursor_key GLOB 'gemini:*' OR cursor_key GLOB 'agy:*';",
                )?;
            }
            if schema < 2 {
                let has_model: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('claude_fragments') WHERE name = 'model')",
                    [], |row| row.get(0),
                )?;
                if !has_model {
                    transaction
                        .execute_batch("ALTER TABLE claude_fragments ADD COLUMN model TEXT;")?;
                }
                let has_file_id: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('rollout_files') WHERE name = 'physical_id')",
                    [], |row| row.get(0),
                )?;
                if !has_file_id {
                    transaction.execute_batch(
                        "ALTER TABLE rollout_files ADD COLUMN physical_id TEXT;
                         ALTER TABLE rollout_files ADD COLUMN prior_scope TEXT;
                         UPDATE rollout_files AS file SET prior_scope = namespace
                         WHERE EXISTS(SELECT 1 FROM rollout_files AS peer
                            WHERE peer.namespace = file.namespace
                            AND peer.content_length = file.content_length
                            AND peer.content_hash <> file.content_hash);",
                    )?;
                }
                transaction.execute_batch(
                    "CREATE INDEX IF NOT EXISTS rollout_by_physical_id ON rollout_files (physical_id)
                     WHERE physical_id IS NOT NULL;",
                )?;
                transaction.execute_batch(
                    "INSERT OR IGNORE INTO rollout_replay_evidence SELECT 'codex', * FROM codex_replay_evidence;
                     DELETE FROM codex_replay_evidence;
                     UPDATE sync_cursors SET byte_offset = 0, state = '', guard = ''
                     WHERE cursor_key GLOB 'claude:*' OR cursor_key GLOB 'opencode:*';",
                )?;
            }
            if schema < 3 {
                transaction.execute_batch(
                    "INSERT OR IGNORE INTO rollout_audits
                     SELECT file.namespace FROM rollout_files AS file
                     WHERE file.cursor_key GLOB 'codex:*' AND file.prior_scope IS NOT file.namespace
                     AND EXISTS (SELECT 1 FROM rollout_files AS peer
                         WHERE peer.namespace = file.namespace
                         AND (peer.content_length <> file.content_length
                              OR peer.content_hash <> file.content_hash));",
                )?;
            }
            if schema < 4 {
                let has_retired_name: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('retired_rollout_files') WHERE name = 'name_key')",
                    [], |row| row.get(0),
                )?;
                if !has_retired_name {
                    transaction.execute_batch(
                        "ALTER TABLE retired_rollout_files ADD COLUMN name_key TEXT;",
                    )?;
                }
                // The origin is recoverable when the old namespace explicitly
                // contains a still-known path key. Other names remain unknown.
                transaction.execute_batch(
                    "UPDATE retired_rollout_files AS old SET name_key = (
                         SELECT file.name_key FROM rollout_files AS file
                         WHERE file.cursor_key = substr(old.namespace, 6, 22) AND file.compressed = 0
                           AND (old.namespace = 'file-' || file.cursor_key
                                OR substr(old.namespace, 1, 28) = 'file-' || file.cursor_key || '-')
                     ) WHERE old.name_key IS NULL AND old.namespace GLOB 'file-codex:*';
                     CREATE INDEX IF NOT EXISTS retired_rollout_by_name
                     ON retired_rollout_files(name_key) WHERE name_key IS NOT NULL;",
                )?;
            }
            if schema < 5 {
                transaction.execute_batch(
                    "DROP INDEX IF EXISTS codex_legacy_guard;
                     CREATE INDEX codex_legacy_guard ON sync_cursors(guard)
                         WHERE cursor_key GLOB 'codex:*' AND byte_offset > 0
                         AND (state NOT GLOB 'rollout-*' OR state = 'rollout-review:');
                     UPDATE sync_cursors AS old SET state = 'rollout-review:'
                         WHERE old.cursor_key GLOB 'codex:*' AND old.state = 'rollout-retired:'
                           AND NOT EXISTS(SELECT 1 FROM legacy_rollout_bindings AS bound
                                          WHERE bound.cursor_key = old.cursor_key)
                           AND EXISTS(SELECT 1 FROM usage_events WHERE source = 'codex'
                                   AND (event_key GLOB 'offset:16:*' OR event_key GLOB 'event:16:*'
                                     OR event_key GLOB 'snapshot:16:*' OR event_key GLOB 'response:16:*'));
                     INSERT OR IGNORE INTO rollout_audits
                        SELECT archive.namespace FROM rollout_files AS archive
                        JOIN rollout_files AS plain USING (namespace)
                        WHERE archive.cursor_key GLOB 'codex:*'
                          AND archive.compressed = 1 AND plain.compressed = 0
                          AND archive.prior_scope IS NOT archive.namespace
                          AND plain.prior_scope IS NOT plain.namespace
                          AND (archive.content_length <> plain.content_length
                            OR archive.content_hash <> plain.content_hash);",
                )?;
            }
            if schema < USAGE_SCHEMA_VERSION {
                transaction.pragma_update(None, "user_version", USAGE_SCHEMA_VERSION)?;
                let batch = UsageBatch(transaction);
                batch.repair_replay_evidence()?;
                batch.repair_retired_archive_copies()?;
                batch.load_codex_observations()?;
                batch.load_codex_forks()?;
                batch.repair_codex_ordinals()?;
                batch.0.commit()?;
            } else {
                transaction.commit()?;
            }
        }
        Ok(Self { connection })
    }

    pub fn cursor(&self, key: &str) -> rusqlite::Result<Option<Cursor>> {
        self.connection
            .prepare_cached(
                "SELECT byte_offset, state, guard FROM sync_cursors WHERE cursor_key = ?1",
            )?
            .query_row([key], |row| {
                let byte_offset: i64 = row.get(0)?;
                Ok(Cursor {
                    offset: u64::try_from(byte_offset)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, byte_offset))?,
                    state: row.get(1)?,
                    guard: row.get(2)?,
                })
            })
            .optional()
    }

    pub fn apply_batch(
        &mut self,
        key: &str,
        cursor: &Cursor,
        events: &[UsageEvent],
    ) -> rusqlite::Result<usize> {
        let batch = self.begin_batch()?;
        let changed = batch.write(events)?;
        batch.commit(key, cursor)?;
        Ok(changed)
    }

    pub(crate) fn begin_batch(&mut self) -> rusqlite::Result<UsageBatch<'_>> {
        // Fragment and migration batches inspect existing rows before updating
        // them. Acquire the writer role before taking a WAL read snapshot.
        Ok(UsageBatch(self.connection.transaction_with_behavior(
            TransactionBehavior::Immediate,
        )?))
    }

    pub fn report(&self, query: &Query) -> rusqlite::Result<Report> {
        report_in_timezone(&self.connection, query, &Local, false)
    }

    #[cfg(test)]
    fn report_in_timezone(
        &self,
        query: &Query,
        timezone: &impl TimeZone,
    ) -> rusqlite::Result<Report> {
        report_in_timezone(&self.connection, query, timezone, false)
    }
}

fn coverage_in_timezone(
    connection: &Connection,
    dates: &Query,
    timezone: &impl TimeZone,
) -> rusqlite::Result<SourceCoverages> {
    let snapshot = connection.unchecked_transaction()?;
    let mut totals = [SourceCoverage::default(); Source::ALL.len()];
    {
        let mut statement =
            snapshot.prepare_cached("SELECT source, timestamp FROM usage_events")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(date) = local_date(timezone, row.get(1)?) {
                let source: String = row.get(0)?;
                include_coverage(&mut totals, &source, date, dates);
            }
        }
    }
    if history::has_saved_history(&snapshot)? {
        let mut statement =
            snapshot.prepare_cached("SELECT DISTINCT app, date FROM imported_daily_usage")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let source: String = row.get(0)?;
            include_coverage(&mut totals, &source, history::parse_date(row, 1)?, dates);
        }
    }
    snapshot.commit()?;
    Ok(totals)
}

fn include_coverage(
    totals: &mut SourceCoverages,
    source: &str,
    date: NaiveDate,
    requested: &Query,
) {
    if let Some(index) = Source::ALL.iter().position(|app| app.id() == source) {
        let coverage = &mut totals[index];
        let (first, last) = coverage.dates.unwrap_or((date, date));
        coverage.dates = Some((first.min(date), last.max(date)));
        coverage.in_range |= in_range(requested, date);
    }
}

fn report_in_timezone(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
) -> rusqlite::Result<Report> {
    // Keep historical precedence, local events, and filter options on one WAL snapshot.
    let snapshot = connection.unchecked_transaction()?;
    let report = read_report(&snapshot, query, timezone, codex_review_luna)?;
    snapshot.commit()?;
    Ok(report)
}

fn read_report(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
) -> rusqlite::Result<Report> {
    let has_saved_history = history::has_saved_history(connection)?;
    let history = if has_saved_history {
        history::saved_history(connection, query)?
    } else {
        Vec::new()
    };
    let preferences = day_preferences(&history);
    let mut local_days = BTreeSet::new();
    let mut sql = format!("SELECT {EVENT_COLUMNS} FROM usage_events WHERE 1");
    let bounds = timestamp_bounds(query);
    // A day's precedence must include all its models even when a single model is visible.
    let arguments = filter_events(&mut sql, query, &bounds, history.is_empty());
    let mut events = connection.prepare_cached(&sql)?;
    let mut rows = events.query(arguments.as_slice())?;
    let mut result = ReportBuilder::default();
    result.fees.review_luna = codex_review_luna;

    while let Some(row) = rows.next()? {
        let Some(date) = local_date(timezone, row.get(0)?) else {
            continue;
        };
        if !in_range(query, date) {
            continue;
        }
        let source_id: String = row.get(1)?;
        if let Some((app, prefer_history)) = preferences
            .get(&date)
            .and_then(|apps| apps.get_key_value(source_id.as_str()))
        {
            if *prefer_history {
                continue;
            }
            local_days.insert((date, *app));
        }
        let model: Option<String> = row.get(2)?;
        if !matches_filter(query.model.as_deref(), model.as_deref().unwrap_or("")) {
            continue;
        }
        let (totals, _, price) = event_usage(row, &source_id, model.as_deref(), codex_review_luna)?;
        let is_review = price.basis.is_review();
        if is_review {
            result.note_review_date(date);
        }
        result.add(
            date,
            &source_id,
            model.as_deref().unwrap_or(""),
            &totals,
            is_review,
        );
    }

    for day in &history {
        if !local_days.contains(&(day.date, day.app.as_str()))
            && matches_filter(query.model.as_deref(), &day.model)
        {
            result.add(day.date, &day.app, &day.model, &day.totals, false);
        }
    }
    let (model_names, source_names) =
        available_names(connection, has_saved_history, query.source.as_deref())?;
    Ok(result.finish(query.group, model_names, source_names))
}

fn day_preferences(history: &[history::SavedDay]) -> BTreeMap<NaiveDate, BTreeMap<&str, bool>> {
    let mut preferences = BTreeMap::<NaiveDate, BTreeMap<&str, bool>>::new();
    for day in history {
        preferences
            .entry(day.date)
            .or_default()
            .insert(&day.app, day.preferred);
    }
    preferences
}

fn filter_events<'a>(
    sql: &mut String,
    query: &'a Query,
    bounds: &'a (i64, i64),
    by_model: bool,
) -> Vec<&'a dyn ToSql> {
    let mut arguments: Vec<&dyn ToSql> = Vec::with_capacity(7);
    if query.start.is_some() || query.end.is_some() {
        sql.push_str(" AND timestamp BETWEEN ? AND ?");
        arguments.extend([&bounds.0 as &dyn ToSql, &bounds.1]);
    }
    if let Some(source) = &query.source {
        sql.push_str(" AND source = ?");
        arguments.push(source);
    }
    if by_model && let Some(model) = &query.model {
        if model.is_empty() {
            sql.push_str(" AND (model IS NULL OR model = '')");
        } else {
            sql.push_str(" AND model = ?");
            arguments.push(model);
        }
    }
    arguments
}

fn event_usage(
    row: &Row<'_>,
    source: &str,
    model: Option<&str>,
    codex_review_luna: bool,
) -> rusqlite::Result<(Totals, Tokens, UsagePrice)> {
    let input = decode_count(row.get(3)?);
    let output = decode_count(row.get(4)?);
    let reported_total = decode_count(row.get(5)?);
    let tokens = Tokens {
        input,
        output,
        // Response fragments can independently supply input and output counts.
        total: reported_total.or_else(|| input?.checked_add(output?)),
        cache_read: decode_count(row.get(6)?),
        cache_write: decode_count(row.get(7)?),
        cache_write_extended: decode_count(row.get(8)?),
    };
    let recorded: Option<String> = row.get(9)?;
    let recorded = recorded.and_then(|cost| cost.parse::<u128>().ok());
    let price = usage_price(source, model, tokens, recorded, codex_review_luna);
    let totals = event_totals(tokens, price.amount, price.basis == PriceBasis::Recorded);
    Ok((totals, tokens, price))
}

fn available_names(
    connection: &Connection,
    has_saved_history: bool,
    source: Option<&str>,
) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
    // Match the covering index, then combine the distinct names across sources in memory.
    let model_query = if source.is_some() {
        "SELECT DISTINCT source, model FROM usage_events WHERE source = ?1"
    } else {
        "SELECT DISTINCT source, model FROM usage_events"
    };
    let mut models = connection.prepare_cached(model_query)?;
    let mut model_names = models
        .query_map(params_from_iter(source), |row| {
            Ok(row.get::<_, Option<String>>(1)?.unwrap_or_default())
        })?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let mut source_names: BTreeSet<_> = Source::ALL.iter().map(|s| s.id().to_owned()).collect();
    if has_saved_history {
        let model_query = if source.is_some() {
            "SELECT DISTINCT model FROM imported_daily_usage WHERE app = ?1"
        } else {
            "SELECT DISTINCT model FROM imported_daily_usage"
        };
        let mut imported_models = connection.prepare_cached(model_query)?;
        for name in imported_models.query_map(params_from_iter(source), |row| row.get(0))? {
            model_names.insert(name?);
        }
        let mut imported_sources =
            connection.prepare_cached("SELECT DISTINCT app FROM imported_daily_usage")?;
        for name in imported_sources.query_map([], |row| row.get(0))? {
            source_names.insert(name?);
        }
    }
    Ok((
        model_names.into_iter().collect(),
        source_names.into_iter().collect(),
    ))
}

pub(crate) struct UsageBatch<'a>(Transaction<'a>);

impl UsageBatch<'_> {
    pub(crate) fn write(&self, events: &[UsageEvent]) -> rusqlite::Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        self.write_records(events.iter().map(|event| (event, None, None, None)))
    }

    pub(crate) fn write_gemini(
        &self,
        cursor_key: &str,
        events: &[UsageEvent],
        fingerprint: impl Fn(&UsageEvent) -> u64,
    ) -> rusqlite::Result<usize> {
        let mut observe = self.0.prepare_cached(
            "INSERT INTO gemini_observations VALUES (?1, ?2, ?3)
             ON CONFLICT(cursor_key, event_key) DO UPDATE SET projection = excluded.projection
             WHERE gemini_observations.projection <> excluded.projection",
        )?;
        let mut changed = Vec::new();
        for event in events {
            // A newer file stamp alone does not make an unchanged message newer.
            if observe.execute(params![cursor_key, event.key, fingerprint(event) as i64])? != 0 {
                changed.push((event, None, None, None));
            }
        }
        self.write_records(changed.into_iter())
    }

    pub(crate) fn write_ingested(&self, events: &[IngestRecord]) -> rusqlite::Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut changed = 0;
        for group in events.split_inclusive(|record| matches!(record, IngestRecord::Fork(_))) {
            changed += self.write_records(group.iter().filter_map(|record| match record {
                IngestRecord::Usage(ingest) => Some((
                    &ingest.event,
                    ingest.claude_usage,
                    ingest.prior_event.as_ref(),
                    ingest.codex_response.as_ref(),
                )),
                IngestRecord::Fork(_) => None,
            }))?;
            if let Some(IngestRecord::Fork(fork)) = group.last() {
                changed += self.record_codex_fork(fork)?;
            }
        }
        Ok(changed)
    }

    fn write_records<'a>(
        &self,
        records: impl Iterator<
            Item = (
                &'a UsageEvent,
                Option<Tokens>,
                Option<&'a PriorEvent>,
                Option<&'a CodexResponse>,
            ),
        >,
    ) -> rusqlite::Result<usize> {
        let mut upsert = self.0.prepare_cached(UPSERT_EVENT)?;
        let mut upsert_native = self.0.prepare_cached(UPSERT_NATIVE_EVENT)?;
        let mut changed = 0;
        for (event, claude_usage, prior, codex_response) in records {
            if matches!(prior, Some(PriorEvent::DeferredLegacy)) {
                continue;
            }
            if let Some(response) = codex_response {
                changed += self.write_codex_response(event, response, prior)?;
                continue;
            }
            let merged_model;
            let tokens = match claude_usage {
                Some(usage) => {
                    let Some((tokens, model)) =
                        self.merge_claude_fragments(&event.key, usage, event.model.as_deref())?
                    else {
                        continue;
                    };
                    merged_model = model;
                    tokens
                }
                None => {
                    merged_model = None;
                    event.tokens
                }
            };
            let model = merged_model
                .as_deref()
                .or(event.model.as_deref())
                .filter(|model| !model.is_empty());
            if let Some(PriorEvent::File(key)) = prior {
                let mut projected = event.clone();
                projected.tokens = tokens;
                projected.model = model.map(str::to_owned);
                if let Some(repaired) = self.replay_legacy_offset(&projected, key)? {
                    changed += repaired;
                    continue;
                }
            }
            let statement = if event.revision.is_some() {
                &mut upsert_native
            } else {
                &mut upsert
            };
            changed += statement.execute(params![
                event.source.id(),
                event.key,
                event.timestamp,
                model,
                encode_count(tokens.input),
                encode_count(tokens.output),
                encode_count(tokens.total),
                encode_count(tokens.cache_read),
                encode_count(tokens.cache_write),
                encode_count(tokens.cache_write_extended),
                event.recorded_cost.map(|amount| amount.to_string()),
                event.revision,
            ])?;
            if let Some(PriorEvent::Inherited(key)) = prior
                && key != &event.key
            {
                changed += self.replay_inherited_response(key, &event.key)?;
            }
        }
        Ok(changed)
    }

    fn merge_claude_fragments(
        &self,
        key: &str,
        usage: Tokens,
        model: Option<&str>,
    ) -> rusqlite::Result<Option<(Tokens, Option<String>)>> {
        let saved = self
            .0
            .prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                    cache_write_tokens, cache_write_extended_tokens, model
             FROM claude_fragments WHERE event_key = ?1",
            )?
            .query_row([key], |row| {
                Ok((
                    Tokens {
                        input: decode_count(row.get(0)?),
                        output: decode_count(row.get(1)?),
                        total: decode_count(row.get(2)?),
                        cache_read: decode_count(row.get(3)?),
                        cache_write: decode_count(row.get(4)?),
                        cache_write_extended: decode_count(row.get(5)?),
                    },
                    row.get::<_, Option<String>>(6)?,
                ))
            })
            .optional()?;
        let merged = saved
            .as_ref()
            .map_or(usage, |(saved, _)| monotonic_merge(*saved, usage));
        let saved_model = saved.as_ref().and_then(|(_, model)| model.as_deref());
        let model = saved_model.or(model);
        if !saved.as_ref().is_some_and(|(usage, _)| *usage == merged) || saved_model != model {
            self.0
                .prepare_cached(
                    "INSERT INTO claude_fragments VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(event_key) DO UPDATE SET input_tokens = excluded.input_tokens,
                  output_tokens = excluded.output_tokens, reported_total = excluded.reported_total,
                  cache_read_tokens = excluded.cache_read_tokens,
                  cache_write_tokens = excluded.cache_write_tokens,
                  cache_write_extended_tokens = excluded.cache_write_extended_tokens,
                  model = excluded.model",
                )?
                .execute(params![
                    key,
                    encode_count(merged.input),
                    encode_count(merged.output),
                    encode_count(merged.total),
                    encode_count(merged.cache_read),
                    encode_count(merged.cache_write),
                    encode_count(merged.cache_write_extended),
                    model
                ])?;
        }
        Ok(has_usage(merged).then(|| {
            (
                normalize_claude_usage(merged).unwrap_or(Tokens {
                    input: None,
                    ..merged
                }),
                model.map(str::to_owned),
            )
        }))
    }

    pub(crate) fn commit(self, key: &str, cursor: &Cursor) -> rusqlite::Result<()> {
        let byte_offset = i64::try_from(cursor.offset)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        self.0.prepare_cached(UPSERT_CURSOR)?.execute(params![
            key,
            byte_offset,
            cursor.state,
            cursor.guard,
        ])?;
        self.0.commit()
    }
}

fn usage_column_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('usage_events') WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn in_range(query: &Query, date: NaiveDate) -> bool {
    query.start.is_none_or(|start| date >= start) && query.end.is_none_or(|end| date <= end)
}

fn matches_filter(filter: Option<&str>, value: &str) -> bool {
    filter.is_none_or(|filter| filter == value)
}

// Shifting the sign bit preserves unsigned ordering in SQLite's signed integers.
const COUNT_SIGN_BIT: u64 = 1 << 63;

fn encode_count(count: Option<u64>) -> Option<i64> {
    count.map(|count| (count ^ COUNT_SIGN_BIT) as i64)
}

fn decode_count(count: Option<i64>) -> Option<u64> {
    count.map(|count| (count as u64) ^ COUNT_SIGN_BIT)
}

fn timestamp_bounds(query: &Query) -> (i64, i64) {
    const DAY_SECONDS: i64 = 86_400;
    let midnight = |date: NaiveDate| date.and_time(NaiveTime::MIN).and_utc().timestamp();
    // UTC offsets fit inside one day. Keep an envelope for the index, then check the local date.
    let earliest = query
        .start
        .map_or(i64::MIN, |date| midnight(date) - DAY_SECONDS);
    let latest = query
        .end
        .map_or(i64::MAX, |date| midnight(date) + 2 * DAY_SECONDS - 1);
    (earliest, latest)
}

fn local_date(timezone: &impl TimeZone, timestamp: i64) -> Option<NaiveDate> {
    let instant = timezone.timestamp_opt(timestamp, 0).single()?;
    Some(
        instant
            .naive_utc()
            .checked_add_offset(instant.offset().fix())?
            .date(),
    )
}

fn event_totals(tokens: Tokens, price: Result<u128, PriceError>, recorded: bool) -> Totals {
    let mut unpriced = UnpricedCounts::default();
    match price {
        Err(PriceError::UnknownModel) => unpriced.unknown_model = 1,
        Err(PriceError::MissingCounts) => unpriced.missing_counts = 1,
        Err(PriceError::InvalidCounts) => unpriced.invalid_counts = 1,
        Err(PriceError::MissingRate) => unpriced.missing_rate = 1,
        Ok(_) => {}
    }
    let fresh_input = tokens.input.and_then(|input| {
        if input == 0 && tokens.cache_read.is_none() && tokens.cache_write.is_none() {
            return Some(0);
        }
        input
            .checked_sub(tokens.cache_read?)?
            .checked_sub(tokens.cache_write.unwrap_or(0))
    });
    Totals {
        input: tokens.input,
        fresh_input,
        output: tokens.output,
        total: tokens.total,
        cache_read: tokens.cache_read,
        cache_write: tokens.cache_write,
        estimated_usd: price.ok(),
        priced_records: u64::from(price.is_ok()),
        recorded_cost_records: u64::from(recorded),
        unpriced,
        records: 1,
        incomplete: tokens.input.is_none() || tokens.output.is_none() || tokens.total.is_none(),
        ..Totals::default()
    }
}

#[derive(Default)]
struct ReportBuilder {
    totals: Totals,
    daily: BTreeMap<NaiveDate, Totals>,
    models: BTreeMap<String, Totals>,
    sources: BTreeMap<String, Totals>,
    fees: FeeDetails,
    fee_gaps: BTreeMap<(String, String), UnpricedCounts>,
}

impl ReportBuilder {
    fn note_review_date(&mut self, date: NaiveDate) {
        self.fees.review_dates =
            Some(self.fees.review_dates.map_or((date, date), |(start, end)| {
                (start.min(date), end.max(date))
            }));
    }

    fn add(&mut self, date: NaiveDate, app: &str, model: &str, usage: &Totals, is_review: bool) {
        merge_totals(&mut self.totals, usage);
        merge_totals(self.daily.entry(date).or_default(), usage);
        merge_totals(self.models.entry(model.to_owned()).or_default(), usage);
        merge_totals(self.sources.entry(app.to_owned()).or_default(), usage);
        if usage.unpriced.count() != 0 {
            self.fee_gaps
                .entry((app.to_owned(), model.to_owned()))
                .or_default()
                .merge(&usage.unpriced);
        }
        if let Some(amount) = usage.estimated_usd {
            let subtotal = if is_review {
                self.fees.review_priced_records = self
                    .fees
                    .review_priced_records
                    .saturating_add(usage.records);
                &mut self.fees.review_usd
            } else if usage.historical_records != 0 {
                &mut self.fees.historical_usd
            } else if usage.recorded_cost_records != 0 {
                &mut self.fees.recorded_usd
            } else {
                &mut self.fees.reference_usd
            };
            *subtotal = Some(subtotal.unwrap_or(0).saturating_add(amount));
        }
    }

    fn finish(
        mut self,
        group: GroupBy,
        model_names: Vec<String>,
        source_names: Vec<String>,
    ) -> Report {
        let daily = periods(self.daily);
        let series = if group == GroupBy::Day {
            daily.clone()
        } else {
            let mut grouped = BTreeMap::new();
            for day in &daily {
                merge_totals(
                    grouped.entry(group.period_start(day.date)).or_default(),
                    &day.totals,
                );
            }
            periods(grouped)
        };
        self.fees.gaps = self
            .fee_gaps
            .into_iter()
            .map(|((source, model), reasons)| FeeGap {
                source,
                model,
                reasons,
            })
            .collect();
        self.fees
            .gaps
            .sort_by_key(|gap| std::cmp::Reverse(gap.reasons.count()));
        Report {
            totals: self.totals,
            series,
            daily,
            models: breakdowns(self.models),
            sources: breakdowns(self.sources),
            model_names,
            source_names,
            fees: self.fees,
        }
    }
}

fn merge_totals(total: &mut Totals, item: &Totals) {
    total.records = total.records.saturating_add(item.records);
    total.priced_records = total.priced_records.saturating_add(item.priced_records);
    total.recorded_cost_records = total
        .recorded_cost_records
        .saturating_add(item.recorded_cost_records);
    total.historical_records = total
        .historical_records
        .saturating_add(item.historical_records);
    total.unpriced.merge(&item.unpriced);
    total.incomplete |= item.incomplete;
    if let Some(cost) = item.estimated_usd {
        let sum = total.estimated_usd.unwrap_or(0).checked_add(cost);
        total.estimated_usd = Some(sum.unwrap_or(u128::MAX));
        total.incomplete |= sum.is_none();
    }
    total.incomplete |= add_count(&mut total.input, item.input);
    total.incomplete |= add_count(&mut total.fresh_input, item.fresh_input);
    total.incomplete |= add_count(&mut total.output, item.output);
    total.incomplete |= add_count(&mut total.total, item.total);
    total.incomplete |= add_count(&mut total.cache_read, item.cache_read);
    total.incomplete |= add_count(&mut total.cache_write, item.cache_write);
}

fn add_count(sum: &mut Option<u64>, count: Option<u64>) -> bool {
    let Some(count) = count else {
        return false;
    };
    let added = sum.unwrap_or(0).checked_add(count);
    *sum = Some(added.unwrap_or(u64::MAX));
    added.is_none()
}

/// Group daily totals into consecutive date ranges, including slots without usage.
pub fn daily_buckets(daily: &[Period], max_buckets: usize) -> Vec<Option<DateBucket>> {
    period_buckets(daily, GroupBy::Day, (None, None), max_buckets)
}

/// Combine a filtered series into consecutive slots of whole groups.
/// The plotted dates are clipped to the bounds used to query the series.
pub fn period_buckets(
    series: &[Period],
    group: GroupBy,
    (lower, upper): (Option<NaiveDate>, Option<NaiveDate>),
    max_buckets: usize,
) -> Vec<Option<DateBucket>> {
    let Some(start) = lower.or_else(|| series.iter().map(|period| period.date).min()) else {
        return Vec::new();
    };
    let end = upper
        .or_else(|| series.iter().map(|period| period.date).max())
        .unwrap_or(start);
    let first = group.index(start);
    let span = group.index(end) - first + 1;
    if series.is_empty() || span <= 0 || lower.zip(upper).is_some_and(|(start, end)| start > end) {
        return Vec::new();
    }

    let count = span.min(i64::try_from(max_buckets).unwrap_or(i64::MAX).max(1));
    let mut buckets = vec![None; count as usize];
    for period in series {
        let offset = group.index(period.date) - first;
        if !(0..span).contains(&offset) {
            continue;
        }
        let index = offset * count / span;
        let bucket = buckets[index as usize].get_or_insert_with(|| {
            // Invert the slot assignment to recover its full inclusive date range.
            let group_start = first + (index * span + count - 1) / count;
            let next_group = first + ((index + 1) * span + count - 1) / count;
            let start = group.start_at(group_start).unwrap_or(NaiveDate::MIN);
            let end = group
                .start_at(next_group)
                .and_then(|date| date.pred_opt())
                .unwrap_or(NaiveDate::MAX);
            DateBucket {
                start: lower.map_or(start, |bound| start.max(bound)),
                end: upper.map_or(end, |bound| end.min(bound)),
                totals: Totals::default(),
            }
        });
        merge_totals(&mut bucket.totals, &period.totals);
    }
    buckets
}

fn periods(entries: BTreeMap<NaiveDate, Totals>) -> Vec<Period> {
    entries
        .into_iter()
        .map(|(date, totals)| Period { date, totals })
        .collect()
}

fn breakdowns(entries: BTreeMap<impl Into<String>, Totals>) -> Vec<Breakdown> {
    let mut breakdowns: Vec<_> = entries
        .into_iter()
        .map(|(name, totals)| Breakdown {
            name: name.into(),
            totals,
        })
        .collect();
    breakdowns.sort_by(|left, right| {
        right
            .totals
            .total
            .cmp(&left.totals.total)
            .then_with(|| left.name.cmp(&right.name))
    });
    breakdowns
}

#[cfg(test)]
mod tests;
