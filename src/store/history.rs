use super::decode_count;
use crate::domain::{Query, Totals};
use chrono::NaiveDate;
use rusqlite::{Connection, Row, params, types::Type};

pub(super) struct SavedDay {
    pub date: NaiveDate,
    pub app: String,
    pub model: String,
    pub totals: Totals,
    pub preferred: bool,
}

pub(super) fn has_saved_history(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema
             WHERE type = 'table' AND name = 'imported_daily_usage')",
        )?
        .query_row([], |row| row.get(0))
}

pub(super) fn parse_date(row: &Row<'_>, column: usize) -> rusqlite::Result<NaiveDate> {
    let date: String = row.get(column)?;
    NaiveDate::parse_from_str(&date, "%Y-%m-%d").map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
}

// Read snapshots already saved in LiteToken by v0.3. Keep the recorded prices
// and per-day selection so upgrading cannot count both sets of records.
pub(super) fn saved_history(
    connection: &Connection,
    query: &Query,
) -> rusqlite::Result<Vec<SavedDay>> {
    let start = query.start.map(|day| day.to_string());
    let end = query.end.map(|day| day.to_string());
    let mut statement = connection.prepare_cached(
        "SELECT date, app, model, records, input_tokens, fresh_input_tokens,
                output_tokens, total_tokens, cache_read_tokens, cache_write_tokens,
                cost_units, incomplete, preferred
         FROM imported_daily_usage
         WHERE (?1 IS NULL OR date >= ?1) AND (?2 IS NULL OR date <= ?2)
           AND (?3 IS NULL OR app = ?3)",
    )?;
    statement
        .query_map(params![start, end, query.source.as_deref()], |row| {
            let date = parse_date(row, 0)?;
            let cost: Option<String> = row.get(10)?;
            let estimated_usd = cost
                .map(|digits| {
                    digits.parse::<u128>().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(10, Type::Text, Box::new(error))
                    })
                })
                .transpose()?;
            let records = decode_count(row.get(3)?).unwrap_or_default();
            Ok(SavedDay {
                date,
                app: row.get(1)?,
                model: row.get(2)?,
                totals: Totals {
                    input: decode_count(row.get(4)?),
                    fresh_input: decode_count(row.get(5)?),
                    output: decode_count(row.get(6)?),
                    total: decode_count(row.get(7)?),
                    cache_read: decode_count(row.get(8)?),
                    cache_write: decode_count(row.get(9)?),
                    estimated_usd,
                    // The snapshots retain a saved total rather than per-request prices.
                    priced_records: records,
                    historical_records: records,
                    records,
                    incomplete: row.get(11)?,
                    ..Totals::default()
                },
                preferred: row.get(12)?,
            })
        })?
        .collect()
}
