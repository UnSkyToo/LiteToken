use chrono::TimeZone;
use rusqlite::{Connection, ToSql};

use crate::domain::{
    Query, UsageCursor, UsageDetail, UsageOptions, UsagePage, UsagePosition, UsageSort,
};

use super::history;
use super::read::{
    EVENT_COLUMNS, day_preferences, event_usage, filter_events, in_range, local_date,
    timestamp_bounds,
};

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
    let saved = if history::has_saved_history(connection)? {
        history::saved_history(connection, query)?
    } else {
        Vec::new()
    };
    let preferences = day_preferences(&saved);
    let bounds = timestamp_bounds(query);
    let chronological = options.sort == UsageSort::Time
        || (options.sort == UsageSort::Cost && options.unpriced_only);
    let reverse = matches!(position, UsagePosition::Previous(_));
    let mut sql = format!("SELECT {EVENT_COLUMNS}, event_key FROM usage_events");
    if chronological {
        // The index includes the primary key as a tiebreaker.
        sql.push_str(" INDEXED BY usage_by_timestamp");
    }
    sql.push_str(" WHERE 1");
    let mut args = filter_events(&mut sql, query, &bounds, true);
    if chronological {
        if let UsagePosition::Next(cursor) | UsagePosition::Previous(cursor) = position {
            sql.push_str(if reverse {
                " AND (timestamp, source, event_key) > (?, ?, ?)"
            } else {
                " AND (timestamp, source, event_key) < (?, ?, ?)"
            });
            args.extend([
                &cursor.timestamp as &dyn ToSql,
                &cursor.source,
                &cursor.event_key,
            ]);
        }
        let order = if reverse { "ASC" } else { "DESC" };
        sql.push_str(&format!(" ORDER BY timestamp {order}"));
        if query.source.is_none() {
            sql.push_str(&format!(", source {order}"));
        }
        sql.push_str(&format!(", event_key {order}"));
    }
    let mut statement = connection.prepare_cached(&sql)?;
    let mut candidates = statement.query(args.as_slice())?;
    let mut rows = Vec::with_capacity(PAGE_SIZE + 1);
    let mut scanned = 0;
    while let Some(row) = candidates.next()? {
        scanned += 1;
        if scanned % 128 == 0 && should_yield() {
            return Ok(None);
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
            },
            model: model.unwrap_or_default(),
            totals,
            tokens,
            price,
        };
        if chronological {
            rows.push(record);
            if rows.len() > PAGE_SIZE {
                break;
            }
        } else {
            keep_ranked(&mut rows, record, position, reverse);
        }
    }
    let more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    if reverse {
        rows.reverse();
    }
    let nonempty = !rows.is_empty();
    Ok(Some(UsagePage {
        rows,
        has_previous: if reverse {
            more
        } else {
            nonempty && matches!(position, UsagePosition::Next(_))
        },
        has_next: if reverse { nonempty } else { more },
    }))
}

fn keep_ranked(
    rows: &mut Vec<UsageDetail>,
    record: UsageDetail,
    position: &UsagePosition,
    reverse: bool,
) {
    let in_page = match position {
        UsagePosition::First => true,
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
