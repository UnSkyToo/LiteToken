use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use chrono::{Datelike, Days, Local, NaiveDate, NaiveTime, Offset, TimeZone};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, ToSql, Transaction, params, params_from_iter,
};

use crate::domain::{
    Breakdown, Cursor, DateBucket, FeeDetails, FeeGap, GroupBy, Period, Query, Report, Source,
    SourceCoverage, SourceCoverages, Tokens, Totals, UnpricedCounts, UsageEvent, UsagePage,
    UsagePosition,
};
use crate::pricing::{
    CODEX_AUTO_REVIEW_LUNA_MODEL, CODEX_AUTO_REVIEW_MODEL, PriceError, estimate_model,
};

mod details;
mod history;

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
CREATE TABLE IF NOT EXISTS sync_cursors (
    cursor_key TEXT PRIMARY KEY,
    byte_offset INTEGER NOT NULL CHECK (byte_offset >= 0),
    state TEXT NOT NULL,
    guard TEXT NOT NULL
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

    pub(crate) fn usage_page(
        &self,
        query: &Query,
        position: &UsagePosition,
        codex_review_luna: bool,
    ) -> rusqlite::Result<UsagePage> {
        details::page(&self.connection, query, &Local, position, codex_review_luna)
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
        if !has_extended || !has_cost || !has_revision {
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
            transaction.commit()?;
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
        Ok(UsageBatch(self.connection.transaction()?))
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
        let (totals, is_review) =
            event_usage(row, &source_id, model.as_deref(), codex_review_luna)?;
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
) -> rusqlite::Result<(Totals, bool)> {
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
    let is_review = source == Source::Codex.id()
        && model == Some(CODEX_AUTO_REVIEW_MODEL)
        && recorded.is_none();
    let price = if let Some(recorded) = recorded {
        Ok(recorded)
    } else if is_review && codex_review_luna {
        estimate_model(Some(CODEX_AUTO_REVIEW_LUNA_MODEL), tokens)
    } else if is_review {
        Ok(0)
    } else {
        estimate_model(model, tokens)
    };
    Ok((event_totals(tokens, price, recorded.is_some()), is_review))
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
        let mut upsert = self.0.prepare_cached(UPSERT_EVENT)?;
        let mut upsert_native = self.0.prepare_cached(UPSERT_NATIVE_EVENT)?;
        let mut changed = 0;
        for event in events {
            let model = event.model.as_deref().filter(|model| !model.is_empty());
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
                encode_count(event.tokens.input),
                encode_count(event.tokens.output),
                encode_count(event.tokens.total),
                encode_count(event.tokens.cache_read),
                encode_count(event.tokens.cache_write),
                encode_count(event.tokens.cache_write_extended),
                event.recorded_cost.map(|amount| amount.to_string()),
                event.revision,
            ])?;
        }
        Ok(changed)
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

fn period_start(date: NaiveDate, group: &GroupBy) -> NaiveDate {
    match group {
        GroupBy::Day => date,
        GroupBy::Week => {
            let days_since_monday = u64::from(date.weekday().num_days_from_monday());
            date.checked_sub_days(Days::new(days_since_monday))
                .unwrap_or(NaiveDate::MIN)
        }
        GroupBy::Month => date.with_day(1).unwrap_or(date),
    }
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
                    grouped.entry(period_start(day.date, &group)).or_default(),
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
    let Some(start) = daily.iter().map(|day| day.date).min() else {
        return Vec::new();
    };
    let end = daily.iter().map(|day| day.date).max().unwrap_or(start);
    let span = (end - start).num_days() as u64 + 1;
    let count = span.min(max_buckets.max(1) as u64);
    let mut buckets = vec![None; count as usize];
    for day in daily {
        let offset = (day.date - start).num_days() as u64;
        let index = offset * count / span;
        let bucket = buckets[index as usize].get_or_insert_with(|| DateBucket {
            start: start + Days::new((index * span).div_ceil(count)),
            end: start + Days::new(((index + 1) * span).div_ceil(count) - 1),
            totals: Totals::default(),
        });
        merge_totals(&mut bucket.totals, &day.totals);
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
