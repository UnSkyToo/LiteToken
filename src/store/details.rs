use chrono::TimeZone;
use rusqlite::{Connection, ToSql};

use crate::domain::{
    Query, UsageCursor, UsageDetail, UsageOptions, UsagePage, UsagePosition, UsageSort,
};

use super::read::{
    EVENT_COLUMNS, day_preferences, event_usage, filter_events, in_range, local_date,
    snapshot_version, timestamp_bounds,
};
use super::{encode_count, history};

#[cfg(test)]
mod tests;

pub(super) const PAGE_SIZE: usize = 12;

#[cfg(test)]
pub(super) fn page(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    options: UsageOptions,
    position: &UsagePosition,
    codex_review_luna: bool,
) -> rusqlite::Result<UsagePage> {
    page_interruptible(
        connection,
        query,
        timezone,
        options,
        position,
        codex_review_luna,
        || false,
    )
    .map(|page| page.expect("uninterrupted page"))
}

pub(super) fn page_interruptible(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    options: UsageOptions,
    position: &UsagePosition,
    codex_review_luna: bool,
    should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<UsagePage>> {
    let snapshot = connection.unchecked_transaction()?;
    let page = read_page(
        &snapshot,
        query,
        timezone,
        options,
        position,
        codex_review_luna,
        should_yield,
    )?;
    snapshot.commit()?;
    Ok(page)
}

fn read_page(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    options: UsageOptions,
    position: &UsagePosition,
    codex_review_luna: bool,
    mut should_yield: impl FnMut() -> bool,
) -> rusqlite::Result<Option<UsagePage>> {
    if should_yield() {
        return Ok(None);
    }
    let version = snapshot_version(connection, codex_review_luna)?;
    let expected = match position {
        UsagePosition::First => None,
        UsagePosition::FirstAt(version) => Some(*version),
        UsagePosition::Previous(cursor) | UsagePosition::Next(cursor) => Some(cursor.version),
    };
    if expected.is_some_and(|expected| expected != version) {
        return Ok(Some(UsagePage {
            stale: true,
            ..UsagePage::default()
        }));
    }
    let saved = if history::has_saved_history(connection)? {
        history::saved_history(connection, query)?
    } else {
        Vec::new()
    };
    let preferences = day_preferences(&saved);
    let bounds = timestamp_bounds(query);
    let reverse = matches!(position, UsagePosition::Previous(_));
    let mut cursor = match position {
        UsagePosition::First | UsagePosition::FirstAt(_) => None,
        UsagePosition::Next(cursor) | UsagePosition::Previous(cursor) => Some(cursor),
    };
    let token = encode_count(cursor.and_then(|c| c.value).and_then(|v| v.try_into().ok()));
    let scans = page_scans(connection, query, &bounds, options, position)?;
    if (query.source.is_some()
        || query.model.is_some()
        || query.start.is_some()
        || query.end.is_some()
        || !saved.is_empty())
        && should_yield()
    {
        return Ok(None);
    }
    let mut rows = Vec::with_capacity(PAGE_SIZE + 1);
    let mut scanned = 0;
    'page: for &scan in scans {
        // When crossing from known totals to NULLs (or back) the second
        // range starts at its edge, regardless of the first range's cursor.
        let (sql, args, projected) = scan.sql(query, &bounds, cursor.take(), &token, reverse);
        let mut statement = connection.prepare_cached(&sql)?;
        let mut candidates = statement.query(args.as_slice())?;
        while let Some(row) = candidates.next()? {
            scanned += 1;
            if scanned % 128 == 0 && should_yield() {
                return Ok(None);
            }
            if projected && row.get::<_, Option<bool>>(11)? != Some(true) {
                continue;
            }
            let timestamp = row.get(0)?;
            let Some(date) = local_date(timezone, timestamp) else {
                continue;
            };
            if !in_range(query, date) {
                continue;
            }
            let source: String = row.get(1)?;
            if preferences
                .get(&date)
                .and_then(|apps| apps.get(source.as_str()))
                == Some(&true)
            {
                continue;
            }
            let model: Option<String> = row.get(2)?;
            let (totals, tokens, price) =
                event_usage(row, &source, model.as_deref(), codex_review_luna)?;
            if options.unpriced_only && price.amount.is_ok() {
                continue;
            }
            let value = match options.sort {
                UsageSort::Time => None,
                UsageSort::Cost => price.amount.ok(),
                UsageSort::Tokens => totals.total.map(u128::from),
            };
            let record = UsageDetail {
                cursor: UsageCursor {
                    value,
                    timestamp,
                    source,
                    event_key: row.get(10)?,
                    version,
                },
                model: model.unwrap_or_default(),
                totals,
                tokens,
                price,
            };
            if scan.ranked() {
                keep_ranked(&mut rows, record, position, reverse);
            } else {
                rows.push(record);
                if rows.len() > PAGE_SIZE {
                    break 'page;
                }
            }
        }
    }
    let more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    if reverse {
        rows.reverse();
    }
    let nonempty = !rows.is_empty();
    Ok(Some(UsagePage {
        stale: false,
        rows,
        has_previous: if reverse {
            more
        } else {
            nonempty && matches!(position, UsagePosition::Next(_))
        },
        has_next: if reverse { nonempty } else { more },
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Time,
    KnownTokens,
    UnknownTokens,
    Ranked,
    SmallTimeRange,
    SmallSourceModel,
}

// Probe at most 4097 matching index entries. For a small range a bounded
// top-k over the selective index avoids walking the global Token index.
fn small_range(
    connection: &Connection,
    query: &Query,
    bounds: &(i64, i64),
) -> rusqlite::Result<Option<Scan>> {
    const LIMIT: i64 = 4096;
    if query.start.is_some() || query.end.is_some() {
        let large: bool = connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM usage_events INDEXED BY usage_by_timestamp
             WHERE timestamp BETWEEN ?1 AND ?2 LIMIT 1 OFFSET ?3)",
            )?
            .query_row([bounds.0, bounds.1, LIMIT], |row| row.get(0))?;
        if !large {
            return Ok(Some(Scan::SmallTimeRange));
        }
    }
    if let Some(source) = &query.source {
        let large: bool =
            if let Some(model) = query.model.as_ref().filter(|model| !model.is_empty()) {
                connection
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM usage_events INDEXED BY usage_by_source_model
                 WHERE source = ?1 AND model = ?2 LIMIT 1 OFFSET ?3)",
                    )?
                    .query_row(rusqlite::params![source, model, LIMIT], |row| row.get(0))?
            } else {
                connection
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM usage_events INDEXED BY usage_by_source_model
                 WHERE source = ?1 LIMIT 1 OFFSET ?2)",
                    )?
                    .query_row(rusqlite::params![source, LIMIT], |row| row.get(0))?
            };
        if !large {
            return Ok(Some(Scan::SmallSourceModel));
        }
    }
    Ok(None)
}

fn page_scans(
    connection: &Connection,
    query: &Query,
    bounds: &(i64, i64),
    options: UsageOptions,
    position: &UsagePosition,
) -> rusqlite::Result<&'static [Scan]> {
    use Scan::*;
    match options.sort {
        UsageSort::Time => return Ok(&[Time]),
        UsageSort::Cost if options.unpriced_only => return Ok(&[Time]),
        UsageSort::Cost => return Ok(&[Ranked]),
        UsageSort::Tokens => {}
    }

    match small_range(connection, query, bounds)? {
        Some(SmallTimeRange) => return Ok(&[SmallTimeRange]),
        Some(SmallSourceModel) => return Ok(&[SmallSourceModel]),
        _ => {}
    }

    // A read-only connection can see the old snapshot until migration commits.
    let indexed: bool = connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema
             WHERE type = 'index' AND name = 'usage_by_tokens')",
        )?
        .query_row([], |row| row.get(0))?;
    if !indexed {
        return Ok(&[Ranked]);
    }

    // A row comparison with NULL cannot cross the boundary. Seek each
    // contiguous range separately, stopping as soon as the page is full.
    Ok(match position {
        UsagePosition::Next(c) | UsagePosition::Previous(c)
            if c.value > Some(u128::from(u64::MAX)) =>
        {
            &[Ranked]
        }
        UsagePosition::Next(cursor) if cursor.value.is_none() => &[UnknownTokens],
        UsagePosition::Previous(cursor) if cursor.value.is_none() => &[UnknownTokens, KnownTokens],
        UsagePosition::Previous(_) => &[KnownTokens],
        _ => &[KnownTokens, UnknownTokens],
    })
}

impl Scan {
    fn ranked(self) -> bool {
        matches!(
            self,
            Self::Ranked | Self::SmallTimeRange | Self::SmallSourceModel
        )
    }

    fn by_tokens(self) -> bool {
        matches!(self, Self::KnownTokens | Self::UnknownTokens)
    }

    fn sql<'a>(
        self,
        query: &'a Query,
        bounds: &'a (i64, i64),
        cursor: Option<&'a UsageCursor>,
        token: &'a Option<i64>,
        reverse: bool,
    ) -> (String, Vec<&'a dyn ToSql>, bool) {
        let mut sql = format!("SELECT {EVENT_COLUMNS}, event_key");
        let mut filters = String::new();
        let mut args = filter_events(&mut filters, query, bounds, true);
        let projected = self.by_tokens() && !filters.is_empty();
        if projected {
            // Project the filter so even sparse matches yield every 128 index
            // entries. Constraining source in WHERE can also force a temporary
            // sort for the remaining keys of a large tie.
            sql.push_str(", 1");
            sql.push_str(&filters);
            sql.push_str(" AS matches_query");
        }
        sql.push_str(" FROM usage_events");
        sql.push_str(match self {
            Self::Time => " INDEXED BY usage_by_timestamp WHERE 1",
            Self::KnownTokens => " INDEXED BY usage_by_tokens WHERE token_order IS NOT NULL",
            Self::UnknownTokens => " INDEXED BY usage_by_tokens WHERE token_order IS NULL",
            Self::Ranked => " WHERE 1",
            Self::SmallTimeRange => " INDEXED BY usage_by_timestamp WHERE 1",
            Self::SmallSourceModel => " INDEXED BY usage_by_source_model WHERE 1",
        });
        if !projected {
            sql.push_str(&filters);
        }
        if self.ranked() {
            return (sql, args, projected);
        }
        if let Some(cursor) = cursor {
            let op = if reverse { ">" } else { "<" };
            if self == Self::KnownTokens {
                sql.push_str(&format!(
                    " AND (token_order, timestamp, source, event_key) {op} (?, ?, ?, ?)"
                ));
                args.push(token);
            } else {
                sql.push_str(&format!(
                    " AND (timestamp, source, event_key) {op} (?, ?, ?)"
                ));
            }
            args.extend([
                &cursor.timestamp as &dyn ToSql,
                &cursor.source,
                &cursor.event_key,
            ]);
        }
        let order = if reverse { "ASC" } else { "DESC" };
        sql.push_str(" ORDER BY ");
        if self == Self::KnownTokens {
            sql.push_str(&format!("token_order {order}, "));
        }
        sql.push_str(&format!("timestamp {order}"));
        if self.by_tokens() || query.source.is_none() {
            sql.push_str(&format!(", source {order}"));
        }
        sql.push_str(&format!(", event_key {order}"));
        (sql, args, projected)
    }
}

fn keep_ranked(
    rows: &mut Vec<UsageDetail>,
    record: UsageDetail,
    position: &UsagePosition,
    reverse: bool,
) {
    let in_page = match position {
        UsagePosition::First | UsagePosition::FirstAt(_) => true,
        UsagePosition::Next(cursor) => &record.cursor < cursor,
        UsagePosition::Previous(cursor) => &record.cursor > cursor,
    };
    if !in_page {
        return;
    }
    // Keep only the closest page and one lookahead. Exact USD values may exceed
    // SQLite's integer range, and must use the same pricing rules as the report.
    let insert_at = rows.partition_point(|item| {
        if reverse {
            item.cursor < record.cursor
        } else {
            item.cursor > record.cursor
        }
    });
    if insert_at <= PAGE_SIZE {
        rows.truncate(PAGE_SIZE);
        rows.insert(insert_at, record);
    }
}
