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
                    // A saved zero is a known amount. A missing daily total
                    // gives no evidence of pricing for any record in the row.
                    priced_records: if estimated_usd.is_some() { records } else { 0 },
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        Store, encode_count,
        read::{ReportMode, report_snapshot},
    };
    use chrono::Utc;

    #[test]
    fn missing_history_cost_and_saved_zero_have_distinct_coverage() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let db = &store.connection;
        db.execute_batch(
            "CREATE TABLE imported_daily_usage (
                date, app, model, records, input_tokens, fresh_input_tokens, output_tokens,
                total_tokens, cache_read_tokens, cache_write_tokens, cost_units, incomplete,
                preferred);",
        )
        .unwrap();
        for (day, count, amount) in [
            ("2026-06-01", 1, Some("100")),
            ("2026-06-02", 2, Some("0")),
            ("2026-06-03", 3, None),
            ("2026-06-04", 4, Some("0")),
        ] {
            db.execute(
                "INSERT INTO imported_daily_usage
                    (date,app,model,records,total_tokens,cost_units,incomplete,preferred)
                 VALUES (?1,'codex','sample',?2,?3,?4,0,1)",
                params![
                    day,
                    encode_count(Some(count)),
                    encode_count(Some(50)),
                    amount
                ],
            )
            .unwrap();
        }
        let query = Query {
            start: Some("2026-06-03".parse().unwrap()),
            end: Some("2026-06-04".parse().unwrap()),
            ..Default::default()
        };
        let day = Query {
            end: query.start,
            ..query.clone()
        };
        let (_, tray) = report_snapshot(db, &day, &Utc, false, ReportMode::Tray, || false)
            .unwrap()
            .unwrap();
        assert!(tray.hourly.is_empty());
        assert_eq!(tray.totals.historical_records, 3);
        assert_eq!(tray.totals.total, Some(50));
        let now = "2026-06-05T08:00:00".parse().unwrap();
        let (_, report) =
            report_snapshot(db, &query, &Utc, false, ReportMode::Compare(now), || false)
                .unwrap()
                .unwrap();
        let pair = report.comparison.unwrap();
        assert_eq!(report.totals.records, 7);
        assert_eq!(report.totals.priced_records, 4);
        assert_eq!(report.totals.estimated_usd, Some(0));
        assert_eq!(report.daily[0].totals.estimated_usd, None);
        assert_eq!(report.daily[0].totals.priced_records, 0);
        assert_eq!(report.models[0].totals, report.totals);
        assert_eq!(report.sources[0].totals, report.totals);
        assert_eq!(pair.current.totals, report.totals);
        assert_eq!(pair.previous.totals.priced_records, 3);
        assert_eq!(pair.previous.totals.estimated_usd, Some(100));
    }
}
