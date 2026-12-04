use chrono::TimeZone;
use rusqlite::{Connection, ToSql};

use crate::domain::{Query, UsageCursor, UsageDetail, UsagePage, UsagePosition};

use super::{
    EVENT_COLUMNS, day_preferences, event_usage, filter_events, history, in_range, local_date,
    timestamp_bounds,
};

pub(super) const PAGE_SIZE: usize = 12;

pub(super) fn page(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    position: &UsagePosition,
    codex_review_luna: bool,
) -> rusqlite::Result<UsagePage> {
    let snapshot = connection.unchecked_transaction()?;
    let page = read_page(&snapshot, query, timezone, position, codex_review_luna)?;
    snapshot.commit()?;
    Ok(page)
}

fn read_page(
    connection: &Connection,
    query: &Query,
    timezone: &impl TimeZone,
    position: &UsagePosition,
    codex_review_luna: bool,
) -> rusqlite::Result<UsagePage> {
    let saved = if history::has_saved_history(connection)? {
        history::saved_history(connection, query)?
    } else {
        Vec::new()
    };
    let preferences = day_preferences(&saved);
    let bounds = timestamp_bounds(query);
    // Stream chronologically from the existing index and stop once the page is full.
    let mut sql = format!(
        "SELECT {EVENT_COLUMNS}, event_key FROM usage_events INDEXED BY usage_by_timestamp WHERE 1"
    );
    let mut args = filter_events(&mut sql, query, &bounds, true);
    match position {
        UsagePosition::Newest => {}
        UsagePosition::Older(cursor) | UsagePosition::Newer(cursor) => {
            sql.push_str(if matches!(position, UsagePosition::Older(_)) {
                " AND (timestamp, source, event_key) < (?, ?, ?)"
            } else {
                " AND (timestamp, source, event_key) > (?, ?, ?)"
            });
            args.extend([
                &cursor.timestamp as &dyn ToSql,
                &cursor.source,
                &cursor.event_key,
            ]);
        }
    }
    let ascending = matches!(position, UsagePosition::Newer(_));
    let order = if ascending { "ASC" } else { "DESC" };
    sql.push_str(&format!(" ORDER BY timestamp {order}"));
    if query.source.is_none() {
        sql.push_str(&format!(", source {order}"));
    }
    sql.push_str(&format!(", event_key {order}"));
    let mut statement = connection.prepare_cached(&sql)?;
    let mut candidates = statement.query(args.as_slice())?;
    let mut rows = Vec::with_capacity(PAGE_SIZE);
    let mut more = false;
    while let Some(row) = candidates.next()? {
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
        if rows.len() == PAGE_SIZE {
            more = true;
            break;
        }
        let model: Option<String> = row.get(2)?;
        let (totals, _) = event_usage(row, &source, model.as_deref(), codex_review_luna)?;
        rows.push(UsageDetail {
            cursor: UsageCursor {
                timestamp,
                source,
                event_key: row.get(10)?,
            },
            model: model.unwrap_or_default(),
            totals,
        });
    }
    if ascending {
        rows.reverse();
    }
    let nonempty = !rows.is_empty();
    Ok(UsagePage {
        rows,
        has_newer: if ascending {
            more
        } else {
            nonempty && matches!(position, UsagePosition::Older(_))
        },
        has_older: if ascending { nonempty } else { more },
    })
}
