//! Read-only SQL and snapshot boundaries for overview, tray and details.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use chrono::{Local, NaiveDate, NaiveTime, Offset, TimeZone};
use rusqlite::{Connection, OpenFlags, Row, ToSql, params_from_iter};

use super::{ReportReader, decode_count, details, history, migrations};
use crate::domain::{
    PriceBasis, Query, Report, ReportVersion, Source, SourceCoverage, SourceCoverages, Tokens,
    Totals, UsageOptions, UsagePage, UsagePosition, UsagePrice,
};
use crate::pricing::usage_price;
use crate::reporting::{ReportBuilder, event_totals};

pub(super) const EVENT_COLUMNS: &str =
    "timestamp, source, model, input_tokens, output_tokens, total_tokens,
                            cache_read_tokens, cache_write_tokens, cache_write_extended_tokens,
                            recorded_cost_units";

impl ReportReader {
    pub(crate) fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        migrations::schema_version(&connection)?;
        Ok(Self { connection })
    }

    pub(crate) fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.connection.get_interrupt_handle()
    }

    pub(crate) fn report_interruptible(
        &self,
        query: &Query,
        codex_review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        report_snapshot(
            &self.connection,
            query,
            &Local,
            codex_review_luna,
            should_yield,
        )
    }

    pub(crate) fn coverage_interruptible(
        &self,
        dates: &Query,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<SourceCoverages>> {
        coverage_in_timezone(&self.connection, dates, &Local, should_yield)
    }

    #[cfg(test)]
    pub(crate) fn report(
        &self,
        query: &Query,
        codex_review_luna: bool,
    ) -> rusqlite::Result<Report> {
        report_in_timezone(&self.connection, query, &Local, codex_review_luna)
    }

    #[cfg(test)]
    pub(crate) fn coverage(&self, dates: &Query) -> rusqlite::Result<SourceCoverages> {
        self.coverage_interruptible(dates, || false)
            .map(|c| c.expect("uninterrupted coverage"))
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
        self.connection.flush_prepared_statement_cache();
        let _ = self.connection.release_memory();
    }
}

pub(super) fn coverage_in_timezone(
    connection: &Connection,
    dates: &Query,
    timezone: &impl TimeZone,
    mut should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<SourceCoverages>> {
    if should_yield() {
        return Ok(None);
    }
    let mut scanned = 0usize;
    let snapshot = connection.unchecked_transaction()?;
    migrations::schema_version(&snapshot)?;
    let mut totals = [SourceCoverage::default(); Source::ALL.len()];
    {
        let mut statement =
            snapshot.prepare_cached("SELECT source, timestamp FROM usage_events")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(None);
            }
            if let Some(date) = local_date(timezone, row.get(1)?) {
                let source = row.get_ref(0)?.as_str()?;
                include_coverage(&mut totals, source, date, dates);
            }
        }
    }
    if history::has_saved_history(&snapshot)? {
        let mut statement =
            snapshot.prepare_cached("SELECT DISTINCT app, date FROM imported_daily_usage")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(None);
            }
            let source = row.get_ref(0)?.as_str()?;
            include_coverage(&mut totals, source, history::parse_date(row, 1)?, dates);
        }
    }
    snapshot.commit()?;
    Ok(Some(totals))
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

pub(super) fn report_in_timezone(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
) -> rusqlite::Result<Report> {
    report_snapshot(connection, query, timezone, codex_review_luna, || false)
        .map(|report| report.expect("uninterrupted report").1)
}

pub(super) fn snapshot_version(
    db: &Connection,
    review_luna: bool,
) -> rusqlite::Result<ReportVersion> {
    // Check the file format on this read snapshot too. A compatible read-only
    // connection can predate the migration, or outlive a newer writer.
    let schema = migrations::schema_version(db)?;
    let (database, generation) = if schema == migrations::VERSION {
        db.prepare_cached("SELECT database_id, generation FROM report_version WHERE singleton=1")?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?
    } else {
        // Old snapshots have no persisted generation. A negative schema tag
        // separates these reads from the subsequently upgraded database.
        (
            -(schema as i64),
            db.pragma_query_value(None, "data_version", |row| row.get(0))?,
        )
    };
    Ok(ReportVersion {
        database,
        generation,
        review_luna,
    })
}

fn report_snapshot(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
    should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
    // Keep historical precedence, local events, and filter options on one WAL snapshot.
    let snapshot = connection.unchecked_transaction()?;
    let version = snapshot_version(&snapshot, codex_review_luna)?;
    let report = read_report(&snapshot, query, timezone, codex_review_luna, should_yield)?;
    snapshot.commit()?;
    Ok(report.map(|report| (version, report)))
}

pub(super) fn read_report(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
    mut should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<Report>> {
    if should_yield() {
        return Ok(None);
    }
    let has_saved_history = history::has_saved_history(connection)?;
    let history = if has_saved_history {
        history::saved_history(connection, query)?
    } else {
        Vec::new()
    };
    if (has_saved_history || query.source.is_some() || query.model.is_some()) && should_yield() {
        return Ok(None);
    }
    let preferences = day_preferences(&history);
    let mut local_days = BTreeSet::new();
    let mut sql = format!("SELECT {EVENT_COLUMNS} FROM usage_events WHERE 1");
    let bounds = timestamp_bounds(query);
    // A day's precedence must include all its models even when a single model is visible.
    let arguments = filter_events(&mut sql, query, &bounds, history.is_empty());
    let mut events = connection.prepare_cached(&sql)?;
    let mut rows = events.query(arguments.as_slice())?;
    let mut result = ReportBuilder::new(codex_review_luna);
    let mut scanned = 0usize;

    while let Some(row) = rows.next()? {
        scanned += 1;
        if scanned.is_multiple_of(128) && should_yield() {
            return Ok(None);
        }
        let Some(date) = local_date(timezone, row.get(0)?) else {
            continue;
        };
        if !in_range(query, date) {
            continue;
        }
        let source_id = row.get_ref(1)?.as_str()?;
        if let Some((app, prefer_history)) = preferences
            .get(&date)
            .and_then(|apps| apps.get_key_value(source_id))
        {
            if *prefer_history {
                continue;
            }
            local_days.insert((date, *app));
        }
        let model = row.get_ref(2)?.as_str_or_null()?;
        if !matches_filter(query.model.as_deref(), model.unwrap_or("")) {
            continue;
        }
        let (totals, _, price) = event_usage(row, source_id, model, codex_review_luna)?;
        let is_review = price.basis.is_review();
        result.add(date, source_id, model.unwrap_or(""), &totals, is_review);
    }

    for (i, day) in history.iter().enumerate() {
        if i.is_multiple_of(128) && should_yield() {
            return Ok(None);
        }
        if !local_days.contains(&(day.date, day.app.as_str()))
            && matches_filter(query.model.as_deref(), &day.model)
        {
            result.add(day.date, &day.app, &day.model, &day.totals, false);
        }
    }
    if should_yield() {
        return Ok(None);
    }
    let (model_names, source_names) =
        available_names(connection, has_saved_history, query.source.as_deref())?;
    Ok(Some(result.finish(query.group, model_names, source_names)))
}

pub(super) fn day_preferences(
    history: &[history::SavedDay],
) -> BTreeMap<NaiveDate, BTreeMap<&str, bool>> {
    let mut preferences = BTreeMap::<NaiveDate, BTreeMap<&str, bool>>::new();
    for day in history {
        preferences
            .entry(day.date)
            .or_default()
            .insert(&day.app, day.preferred);
    }
    preferences
}

pub(super) fn filter_events<'a>(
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

pub(super) fn event_usage(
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
    let recorded = row.get_ref(9)?.as_str_or_null()?;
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

pub(super) fn in_range(query: &Query, date: NaiveDate) -> bool {
    query.start.is_none_or(|start| date >= start) && query.end.is_none_or(|end| date <= end)
}

fn matches_filter(filter: Option<&str>, value: &str) -> bool {
    filter.is_none_or(|filter| filter == value)
}

pub(super) fn timestamp_bounds(query: &Query) -> (i64, i64) {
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

pub(super) fn local_date(timezone: &impl TimeZone, timestamp: i64) -> Option<NaiveDate> {
    let instant = timezone.timestamp_opt(timestamp, 0).single()?;
    Some(
        instant
            .naive_utc()
            .checked_add_offset(instant.offset().fix())?
            .date(),
    )
}
