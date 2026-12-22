use chrono::TimeZone;
use rusqlite::{Connection, OptionalExtension, ToSql};

use crate::domain::{
    PriceBasis, Query, UsageCursor, UsageDetail, UsageOptions, UsagePage, UsagePosition,
    UsageSession, UsageSort,
};
use crate::pricing::PagePricing;
use crate::reporting::event_totals;

use super::read::{
    EVENT_COLUMNS, day_preferences, event_tokens, filter_events, in_range, local_date,
    recorded_cost, small_source_model, snapshot_version, source_model_range, timestamp_bounds,
};
use super::{encode_count, history, migrations, rollups};

#[cfg(test)]
mod benchmarks;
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
    let mut rows = Vec::<UsageDetail>::with_capacity(PAGE_SIZE + 1);
    let mut pricing = PagePricing::new(codex_review_luna);
    let mut scanned = 0;
    let mut hours = if (options.sort == UsageSort::Cost || options.unpriced_only)
        && !matches!(scans, [Scan::SmallSourceModel] | [Scan::SmallTimeRange])
    {
        price_hours(connection, bounds, codex_review_luna, options, reverse)?
    } else {
        None
    };
    let mut ranges = hours
        .as_mut()
        .map(|statement| {
            statement.query(rusqlite::params![
                bounds.0.div_euclid(3600),
                bounds.1.div_euclid(3600),
                cursor
                    .filter(|_| options.sort == UsageSort::Cost)
                    .map(|c| rollups::cost_key(c.value)),
            ])
        })
        .transpose()?;
    let mut scans = scans.iter();
    'page: loop {
        let (scan, bounds) = if let Some(ranges) = &mut ranges {
            let Some(range) = ranges.next()? else { break };
            if should_yield() {
                return Ok(None);
            }
            let hour: i64 = range.get(0)?;
            // Token values have no time or price ordering. Every candidate
            // hour must compete, on both sides of the keyset cursor.
            if options.sort != UsageSort::Tokens
                && let Some(last) = rows.get(PAGE_SIZE)
            {
                let edge = range.get_ref(1)?.as_blob()?;
                let limit = rollups::cost_key(last.cursor.value);
                let cutoff = (limit.as_slice(), last.cursor.timestamp.div_euclid(3600));
                // Hours are disjoint. An equal price in a worse hour
                // cannot win on the timestamp, source or event key.
                if (reverse && (edge, hour) >= cutoff) || (!reverse && (edge, hour) <= cutoff) {
                    break;
                }
            }
            (Scan::CostHour, rollups::limits(hour))
        } else if let Some(&scan) = scans.next() {
            (scan, bounds)
        } else {
            break;
        };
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
            let recorded = recorded_cost(row)?;
            if options.unpriced_only && recorded.is_some() {
                continue;
            }
            let source = row.get_ref(1)?.as_str()?;
            let model = row.get_ref(2)?.as_str_or_null()?;
            let (tokens, reported_read) = event_tokens(row, source)?;
            let price = pricing.price(source, model, tokens, recorded);
            if options.unpriced_only && price.amount.is_ok() {
                continue;
            }
            let value = match options.sort {
                UsageSort::Time => None,
                UsageSort::Cost => price.amount.ok(),
                UsageSort::Tokens => tokens.total.map(u128::from),
            };
            // Avoid even reading long event keys when the value alone rules
            // out this candidate. Ties still need the full cursor comparison.
            if let Some(last) = rows.get(PAGE_SIZE) {
                let cutoff = last.cursor.value;
                if (reverse && value > cutoff) || (!reverse && value < cutoff) {
                    continue;
                }
            }
            let timestamp = row.get(0)?;
            let event_key = row.get_ref(10)?.as_str()?;
            let insert_at = if scan.ranked() {
                let key = (value, timestamp, source, event_key);
                let Some(index) = ranked_index(&rows, key, position, reverse) else {
                    continue;
                };
                index
            } else {
                rows.len()
            };
            // Date conversion, allocating strings and building all display
            // fields are only needed for contenders. A hidden candidate must
            // never tighten the cutoff for subsequent rows.
            let Some(date) = local_date(timezone, timestamp) else {
                continue;
            };
            if !in_range(query, date) {
                continue;
            }
            if preferences.get(&date).and_then(|apps| apps.get(source)) == Some(&true) {
                continue;
            }
            let mut totals = event_totals(
                tokens,
                reported_read,
                price.amount,
                price.basis == PriceBasis::Recorded,
            );
            // Keep the effective counts for the fee breakdown, but show an
            // omitted read as unknown just as in the per-event CSV.
            if !reported_read {
                totals.cache_read = None;
            }
            let record = UsageDetail {
                session: None,
                cursor: UsageCursor {
                    value,
                    timestamp,
                    source: source.to_owned(),
                    event_key: event_key.to_owned(),
                    version,
                },
                model: model.unwrap_or_default().to_owned(),
                totals,
                tokens,
                price,
            };
            rows.truncate(PAGE_SIZE);
            rows.insert(insert_at, record);
            if !scan.ranked() && rows.len() > PAGE_SIZE {
                break 'page;
            }
        }
    }
    let more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    if reverse {
        rows.reverse();
    }
    // Only the final page needs session evidence. Keep these point lookups
    // on the same snapshot, outside the potentially large ranking scan.
    if !rows.is_empty() && migrations::schema_version(connection)? >= 9 {
        let mut lookup = connection.prepare_cached(
            "SELECT session_key FROM event_attribution
             WHERE source=?1 AND event_key=?2 AND session_key<>''",
        )?;
        for record in &mut rows {
            record.session = lookup
                .query_row([&record.cursor.source, &record.cursor.event_key], |row| {
                    Ok(UsageSession {
                        fingerprint: row.get(0)?,
                        title: None,
                    })
                })
                .optional()?;
        }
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

// A price bound can only exclude an entire hour. Rank the actual events
// within all remaining hours, applying the full filters and the exact cursor.
// Never trust a previous policy or partial maintenance on this snapshot.
fn price_hours(
    db: &Connection,
    bounds: (i64, i64),
    luna: bool,
    options: UsageOptions,
    reverse: bool,
) -> rusqlite::Result<Option<rusqlite::CachedStatement<'_>>> {
    if migrations::schema_version(db)? < 13
        || !rollups::current(db)?
        || db
            .prepare_cached(
                "SELECT 1 FROM report_dirty WHERE hour BETWEEN ?1 AND ?2 LIMIT 1 OFFSET 256",
            )?
            .exists([bounds.0.div_euclid(3600), bounds.1.div_euclid(3600)])?
    {
        return Ok(None);
    }
    let (low, high) = if luna {
        ("luna_low", "luna_high")
    } else {
        ("low", "high")
    };
    let unpriced = options.unpriced_only;
    // For dense gaps, prefer seeking directly on the Token index.
    if options.sort == UsageSort::Tokens
        && db
            .prepare_cached(&format!(
                "SELECT 1 FROM report_price_ranges WHERE hour BETWEEN ?1 AND ?2
          AND {low}=x'' LIMIT 1 OFFSET 256"
            ))?
            .exists([bounds.0.div_euclid(3600), bounds.1.div_euclid(3600)])?
    {
        return Ok(None);
    }
    let (edge, condition, order) = if reverse {
        (low, format!("{high}>=?3"), "ASC")
    } else {
        (high, format!("{low}<=?3"), "DESC")
    };
    let (edge, filter) = if unpriced {
        ("x''", format!(" AND {low}=x''"))
    } else {
        (edge, String::new())
    };
    // Dirty hours are a disjoint part of the same scan. An unbounded
    // edge forces them to compete even if a correction moved a record
    // into a new hour or the previous maximum was much lower.
    let unknown_edge = if unpriced || reverse {
        "x''"
    } else {
        "x'ffffffffffffffffffffffffffffffff'"
    };
    db.prepare_cached(&format!(
        "SELECT hour, {edge} AS edge FROM report_price_ranges
         WHERE hour BETWEEN ?1 AND ?2 AND (?3 IS NULL OR {condition}){filter}
         AND hour NOT IN (SELECT hour FROM report_dirty)
         UNION ALL SELECT hour, {unknown_edge} AS edge FROM report_dirty
         WHERE hour BETWEEN ?1 AND ?2
         ORDER BY edge {order},hour {order}"
    ))
    .map(Some)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Time,
    KnownTokens,
    UnknownTokens,
    Ranked,
    CostHour,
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
    if small_source_model(connection, query)? {
        return Ok(Some(Scan::SmallSourceModel));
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
    if options.sort == UsageSort::Tokens || query.model.is_some() || query.source.is_some() {
        match small_range(connection, query, bounds)? {
            Some(SmallTimeRange)
                if options.sort == UsageSort::Tokens
                    || (options.sort == UsageSort::Cost && !options.unpriced_only) =>
            {
                return Ok(&[SmallTimeRange]);
            }
            Some(SmallSourceModel) => return Ok(&[SmallSourceModel]),
            _ => {}
        }
    }
    match options.sort {
        UsageSort::Time => return Ok(&[Time]),
        UsageSort::Cost if options.unpriced_only => return Ok(&[Time]),
        UsageSort::Cost => return Ok(&[Ranked]),
        UsageSort::Tokens => {}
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
            Self::Ranked | Self::CostHour | Self::SmallTimeRange | Self::SmallSourceModel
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
        if self == Self::CostHour {
            sql.push_str(
                " FROM usage_events INDEXED BY usage_by_timestamp WHERE timestamp BETWEEN ? AND ?",
            );
            let mut args = vec![&bounds.0 as &dyn ToSql, &bounds.1];
            super::read::filter_names(&mut sql, query, true, &mut args);
            return (sql, args, false);
        }
        if self == Self::SmallSourceModel {
            let args = source_model_range(&mut sql, query);
            // The probe bounded all matching dates together. read_page
            // applies the exact local date range to these candidates.
            return (sql, args, false);
        }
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
            Self::SmallSourceModel | Self::CostHour => unreachable!(),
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

// The snapshot version was checked once before scanning. Compare the same
// remaining fields as UsageCursor, borrowing both strings from SQLite.
type Rank<'a> = (Option<u128>, i64, &'a str, &'a str);

fn rank(cursor: &UsageCursor) -> Rank<'_> {
    (
        cursor.value,
        cursor.timestamp,
        &cursor.source,
        &cursor.event_key,
    )
}

fn ranked_index(
    rows: &[UsageDetail],
    key: Rank<'_>,
    position: &UsagePosition,
    reverse: bool,
) -> Option<usize> {
    let in_page = match position {
        UsagePosition::First | UsagePosition::FirstAt(_) => true,
        UsagePosition::Next(cursor) => key < rank(cursor),
        UsagePosition::Previous(cursor) => key > rank(cursor),
    };
    if !in_page {
        return None;
    }
    // Keep only the closest page and one lookahead. Exact USD values may exceed
    // SQLite's integer range, and must use the same pricing rules as the report.
    let precedes = |item: &UsageDetail| {
        if reverse {
            rank(&item.cursor) < key
        } else {
            rank(&item.cursor) > key
        }
    };
    if rows.get(PAGE_SIZE).is_some_and(precedes) {
        return None;
    }
    Some(rows.partition_point(precedes))
}
