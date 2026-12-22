//! Read-only SQL and snapshot boundaries for overview, tray and details.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Timelike};
use rusqlite::{Connection, OpenFlags, Row, ToSql, params_from_iter};

use super::{
    ReportReader, comparison::Windows, decode_count, details, history, migrations, rollups,
};
use crate::domain::{
    PriceBasis, Query, Report, ReportVersion, Source, SourceCoverage, SourceCoverages, Tokens,
    Totals, UsageOptions, UsagePage, UsagePosition, UsagePrice,
};
use crate::pricing::usage_price;
use crate::reporting::{ReportBuilder, event_totals, merge_totals};

pub(super) enum ReportMode {
    Standard,
    Tray,
    Compare(NaiveDateTime),
}

pub(super) const EVENT_COLUMNS: &str =
    "timestamp, source, model, input_tokens, output_tokens, total_tokens,
                            cache_read_tokens, cache_write_tokens, cache_write_extended_tokens,
                            recorded_cost_units";

// Seek past a whole tool on the leading column of (source, model). This
// also discovers legacy tools that aren't among today's built-in sources.
const DISTINCT_TOOLS: &str = "WITH RECURSIVE tools(app) AS (
    SELECT min(source) FROM usage_events
    UNION ALL
    SELECT (SELECT source FROM usage_events WHERE source > app ORDER BY source LIMIT 1)
    FROM tools WHERE app IS NOT NULL
)";

impl ReportReader {
    pub(crate) fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        migrations::schema_version(&connection)?;
        Ok(Self::from_connection(connection))
    }

    pub(super) fn from_connection(connection: Connection) -> Self {
        Self {
            connection,
            analysis_spill: Default::default(),
            analysis_cache: Default::default(),
        }
    }

    pub(crate) fn matches_version(&self, expected: ReportVersion) -> bool {
        snapshot_version(&self.connection, expected.review_luna) == Ok(expected)
    }

    pub(crate) fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.connection.get_interrupt_handle()
    }

    pub(crate) fn tray_report_interruptible(
        &self,
        query: &Query,
        codex_review_luna: bool,
        should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
        let mode = if query.start.is_some() && query.start == query.end {
            ReportMode::Tray
        } else {
            ReportMode::Standard
        };
        report_snapshot(
            &self.connection,
            query,
            &Local,
            codex_review_luna,
            mode,
            should_yield,
        )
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
            ReportMode::Standard,
            should_yield,
        )
    }

    pub(crate) fn comparison_report_interruptible(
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
            ReportMode::Compare(Local::now().naive_local()),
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
        self.analysis_cache.take();
        self.analysis_spill.take();
        let _ = super::analysis::spill::clear(&self.connection);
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
    if !rollups::Read::Coverage.visit(
        &snapshot,
        &Query::default(),
        timezone,
        &[],
        &mut should_yield,
        |date, _, source, _, _, _| include_coverage(&mut totals, source, date, dates),
    )? || should_yield()
    {
        return Ok(None);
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
    report_snapshot(
        connection,
        query,
        timezone,
        codex_review_luna,
        ReportMode::Standard,
        || false,
    )
    .map(|report| report.expect("uninterrupted report").1)
}

// A timezone switch can change historical dates even with the same current
// UTC offset. Bind cursors, cache entries and exports to the Windows zone.
fn local_zone() -> u64 {
    #[cfg(windows)]
    {
        use std::hash::{DefaultHasher, Hash, Hasher};
        use windows_sys::Win32::System::Time::{
            DYNAMIC_TIME_ZONE_INFORMATION, GetDynamicTimeZoneInformation,
        };
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        let mut hash = DefaultHasher::new();
        // SAFETY: zone is an initialized, writable structure for this
        // synchronous Win32 query. No borrowed pointer escapes the call.
        unsafe { GetDynamicTimeZoneInformation(&mut zone) }.hash(&mut hash);
        zone.TimeZoneKeyName.hash(&mut hash);
        zone.DynamicDaylightTimeDisabled.hash(&mut hash);
        (zone.Bias, zone.StandardBias, zone.DaylightBias).hash(&mut hash);
        for date in [zone.StandardDate, zone.DaylightDate] {
            (
                date.wYear,
                date.wMonth,
                date.wDayOfWeek,
                date.wDay,
                date.wHour,
                date.wMinute,
                date.wSecond,
                date.wMilliseconds,
            )
                .hash(&mut hash);
        }
        hash.finish()
    }
    #[cfg(not(windows))]
    {
        Local::now().offset().local_minus_utc() as u64
    }
}

pub(super) fn snapshot_version(
    db: &Connection,
    review_luna: bool,
) -> rusqlite::Result<ReportVersion> {
    // Check the file format on this read snapshot too. A compatible read-only
    // connection can predate the migration, or outlive a newer writer.
    let schema = migrations::schema_version(db)?;
    let (database, generation) = if schema >= 7 {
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
        zone: local_zone(),
        database,
        generation,
        review_luna,
    })
}

pub(super) fn report_snapshot(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
    mode: ReportMode,
    should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<(ReportVersion, Report)>> {
    // Keep historical precedence, local events, and filter options on one WAL snapshot.
    let snapshot = connection.unchecked_transaction()?;
    let version = snapshot_version(&snapshot, codex_review_luna)?;
    let report = read_range(
        &snapshot,
        query,
        timezone,
        codex_review_luna,
        mode,
        should_yield,
    )?;
    snapshot.commit()?;
    Ok(report.map(|report| (version, report)))
}

#[cfg(test)]
pub(super) fn read_report(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
    should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<Report>> {
    read_range(
        connection,
        query,
        timezone,
        codex_review_luna,
        ReportMode::Standard,
        should_yield,
    )
}

fn read_range(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    codex_review_luna: bool,
    mode: ReportMode,
    mut should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<Report>> {
    if should_yield() {
        return Ok(None);
    }
    let mut hourly = Vec::new();
    let mut comparison = match mode {
        ReportMode::Standard => None,
        ReportMode::Compare(now) => Some(Windows::new(query, timezone, now)),
        ReportMode::Tray => {
            hourly.resize(24, Totals::default());
            None
        }
    };
    let mut windows = comparison.as_mut().and_then(|result| result.as_mut().ok());
    let extended;
    let mut cutoffs = Vec::new();
    let range = if let Some(pair) = windows.as_deref() {
        extended = Query {
            start: Some(pair.previous_start()),
            ..query.clone()
        };
        cutoffs.extend(pair.cutoffs());
        &extended
    } else {
        query
    };
    let has_saved_history = history::has_saved_history(connection)?;
    let history = if has_saved_history {
        history::saved_history(connection, range)?
    } else {
        Vec::new()
    };
    if (has_saved_history || query.source.is_some() || query.model.is_some()) && should_yield() {
        return Ok(None);
    }
    let preferences = day_preferences(&history);
    let mut local_days = BTreeSet::new();
    let mut result = ReportBuilder::new(codex_review_luna);
    let by_hour = !hourly.is_empty();
    let mut include = |date, timestamp, app: &str, model: &str, totals: &Totals, review| {
        if let Some(pair) = &mut windows {
            pair.add(date, timestamp, app, model, totals);
            if !in_range(query, date) {
                return;
            }
        }
        if !hourly.is_empty() {
            if let Some(local) = timestamp.and_then(|ts| timezone.timestamp_opt(ts, 0).single()) {
                merge_totals(&mut hourly[local.hour() as usize], totals);
            } else {
                // Never distribute an undated daily sum across clock hours.
                hourly.clear();
            }
        }
        result.add(date, app, model, totals, review);
    };
    let usage = rollups::Read::Usage {
        review_luna: codex_review_luna,
        by_hour,
        // A local model hidden by the filter can still supersede a saved day.
        all_models: !history.is_empty(),
    };
    if !usage.visit(
        connection,
        range,
        timezone,
        &cutoffs,
        &mut should_yield,
        |date, timestamp, source_id, model, totals, review| {
            if let Some((app, prefer_history)) = preferences
                .get(&date)
                .and_then(|apps| apps.get_key_value(source_id))
            {
                if *prefer_history {
                    return;
                }
                local_days.insert((date, *app));
            }
            if matches_filter(query.model.as_deref(), model) {
                include(date, Some(timestamp), source_id, model, totals, review);
            }
        },
    )? {
        return Ok(None);
    }

    for (i, day) in history.iter().enumerate() {
        if i.is_multiple_of(128) && should_yield() {
            return Ok(None);
        }
        if !local_days.contains(&(day.date, day.app.as_str()))
            && matches_filter(query.model.as_deref(), &day.model)
        {
            include(day.date, None, &day.app, &day.model, &day.totals, false);
        }
    }
    if should_yield() {
        return Ok(None);
    }
    let (model_names, source_names) =
        available_names(connection, has_saved_history, query.source.as_deref())?;
    let mut report = result.finish(query.group, model_names, source_names);
    report.hourly = hourly;
    if let Some(comparison) = comparison {
        report.comparison = Some(Box::new(Windows::finish(comparison, timezone)));
    }
    Ok(Some(report))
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

// SQLite can seek (source, model) for a model-only filter if we supply
// the leading key. Step directly to the next distinct source, including
// any legacy source names, without scanning all entries for each tool.
pub(super) fn source_model_range<'a>(sql: &mut String, query: &'a Query) -> Vec<&'a dyn ToSql> {
    let mut args: Vec<&dyn ToSql> = Vec::new();
    sql.push_str(" FROM ");
    if query.source.is_none() {
        sql.push('(');
        sql.push_str(DISTINCT_TOOLS);
        sql.push_str(" SELECT app FROM tools) CROSS JOIN ");
    }
    if query.model.as_deref() == Some("") {
        // Two equality seeks. An OR can degrade to scanning the whole tool.
        sql.push_str("(SELECT NULL AS name UNION ALL SELECT '') CROSS JOIN ");
    }
    sql.push_str("usage_events INDEXED BY usage_by_source_model WHERE source = ");
    if let Some(source) = &query.source {
        sql.push('?');
        args.push(source);
    } else {
        sql.push_str("app");
    }
    if let Some(model) = &query.model {
        if model.is_empty() {
            sql.push_str(" AND model IS name");
        } else {
            sql.push_str(" AND model = ?");
            args.push(model);
        }
    }
    args
}

pub(super) fn small_source_model(connection: &Connection, query: &Query) -> rusqlite::Result<bool> {
    const LIMIT: i64 = 4096;
    if query.source.is_some() || query.model.is_some() {
        let mut sql = String::from("SELECT EXISTS(SELECT 1");
        let mut args = source_model_range(&mut sql, query);
        sql.push_str(" LIMIT 1 OFFSET ?)");
        args.push(&LIMIT);
        let large: bool = connection
            .prepare_cached(&sql)?
            .query_row(args.as_slice(), |row| row.get(0))?;
        if !large {
            return Ok(true);
        }
    }
    Ok(false)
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
    filter_names(sql, query, by_model, &mut arguments);
    arguments
}

pub(super) fn filter_names<'a>(
    sql: &mut String,
    query: &'a Query,
    by_model: bool,
    arguments: &mut Vec<&'a dyn ToSql>,
) {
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
}

pub(super) fn event_tokens(row: &Row<'_>, source: &str) -> rusqlite::Result<(Tokens, bool)> {
    let input = decode_count(row.get(3)?);
    let output = decode_count(row.get(4)?);
    let reported_total = decode_count(row.get(5)?);
    let mut tokens = Tokens {
        input,
        output,
        // Response fragments can independently supply input and output counts.
        total: reported_total.or_else(|| input?.checked_add(output?)),
        cache_read: decode_count(row.get(6)?),
        cache_write: decode_count(row.get(7)?),
        cache_write_extended: decode_count(row.get(8)?),
    };
    let reported_read = tokens.cache_read.is_some();
    // Native adapters always supply a cache write count for token objects.
    // Preserve their original arithmetic and rates, but don't manufacture
    // a cache hit sample or fill in an OpenCode cost-only record.
    if tokens.cache_write.is_some() && matches!(source, "gemini" | "agy" | "opencode") {
        tokens.cache_read.get_or_insert(0);
    }
    Ok((tokens, reported_read))
}

pub(super) fn recorded_cost(row: &Row<'_>) -> rusqlite::Result<Option<u128>> {
    let recorded = row.get_ref(9)?.as_str_or_null()?;
    Ok(recorded.and_then(|cost| cost.parse::<u128>().ok()))
}

pub(super) fn event_usage(
    row: &Row<'_>,
    source: &str,
    model: Option<&str>,
    codex_review_luna: bool,
) -> rusqlite::Result<(Totals, Tokens, UsagePrice)> {
    let (mut tokens, reported_read) = event_tokens(row, source)?;
    let recorded = recorded_cost(row)?;
    let price = usage_price(source, model, tokens, recorded, codex_review_luna);
    let totals = event_totals(
        tokens,
        reported_read,
        price.amount,
        price.basis == PriceBasis::Recorded,
    );
    // The aggregate and price use the source's arithmetic. Keep the event
    // fields suitable for exporting the original observations separately.
    if !reported_read {
        tokens.cache_read = None;
    }
    Ok((totals, tokens, price))
}

fn available_names(
    connection: &Connection,
    has_saved_history: bool,
    source: Option<&str>,
) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
    // Display all model options independently of the selected date. Jump
    // to each distinct name instead of scanning every event on every read.
    // NULL and an empty name correspond to the same UI filter.
    let mut models = connection.prepare_cached(&format!(
        "{DISTINCT_TOOLS}, names(tool,name) AS (
            SELECT app, coalesce((SELECT model FROM usage_events
                WHERE source=app ORDER BY model LIMIT 1),'')
            FROM tools WHERE app IS NOT NULL AND (?1 IS NULL OR app=?1)
            UNION ALL
            SELECT tool, (SELECT model FROM usage_events
                WHERE source=tool AND model>name ORDER BY model LIMIT 1)
            FROM names WHERE name IS NOT NULL
        ) SELECT name FROM names WHERE name IS NOT NULL"
    ))?;
    let mut model_names = models
        .query_map([source], |row| row.get::<_, String>(0))?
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
    local_date_and_offset(timezone, timestamp).map(|(day, _)| day)
}

pub(super) fn local_date_and_offset(
    timezone: &impl TimeZone,
    timestamp: i64,
) -> Option<(NaiveDate, chrono::FixedOffset)> {
    let instant = timezone.timestamp_opt(timestamp, 0).single()?;
    let offset = instant.offset().fix();
    Some((
        instant.naive_utc().checked_add_offset(offset)?.date(),
        offset,
    ))
}
