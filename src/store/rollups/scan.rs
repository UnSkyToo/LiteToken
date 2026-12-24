//! Plan reads inside the caller's WAL snapshot. The query can use just raw
//! events, just complete hours, or disjoint ranges from both.
use super::{RAW, current, hour_usage, limits};
use crate::domain::{Query, Totals};
use crate::store::read::{
    EVENT_COLUMNS, event_usage, filter_events, filter_names, in_range, local_date,
    local_date_and_offset, small_source_model, source_model_range, timestamp_bounds,
};
use chrono::{NaiveDate, TimeZone};
use rusqlite::{Connection, ToSql};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub(in crate::store) enum Read {
    Coverage,
    Usage {
        review_luna: bool,
        by_hour: bool,
        unpriced_only: bool,
    },
}

enum Plan {
    Events,
    Selected,
    Hourly {
        bounds: [i64; 2],
        raw: BTreeSet<i64>,
    },
}

impl Read {
    fn plan(self, db: &Connection, query: &Query) -> rusqlite::Result<Plan> {
        if small_source_model(db, query)? {
            return Ok(Plan::Selected);
        }
        if !current(db)? {
            return Ok(Plan::Events);
        }
        let (start, end) = timestamp_bounds(query);
        let bounds = [start.div_euclid(3600), end.div_euclid(3600)];
        // During a bulk import prefer one scan to thousands of short reads.
        let mut raw = db
            .prepare_cached("SELECT hour FROM report_dirty WHERE hour BETWEEN ?1 AND ?2 LIMIT 257")?
            .query_map(bounds, |r| r.get(0))?
            .collect::<rusqlite::Result<BTreeSet<i64>>>()?;
        if raw.len() <= 256
            && matches!(
                self,
                Self::Usage {
                    unpriced_only: true,
                    ..
                }
            )
        {
            // Some hourly groups contain both priced and unpriced records.
            // Their Token and cache totals cannot be split by subtracting
            // record counts. Re-read those hours through the dirty-hour path.
            let mut sql = String::from(
                "SELECT DISTINCT hour FROM report_overview
                 WHERE hour BETWEEN ? AND ? AND priced > 0 AND priced < records",
            );
            let mut args: Vec<&dyn ToSql> = vec![&bounds[0], &bounds[1]];
            filter_names(&mut sql, query, &mut args);
            sql.push_str(" LIMIT 257");
            for h in db
                .prepare_cached(&sql)?
                .query_map(args.as_slice(), |row| row.get::<_, i64>(0))?
            {
                raw.insert(h?);
            }
        }
        Ok(if raw.len() <= 256 {
            Plan::Hourly { bounds, raw }
        } else {
            Plan::Events
        })
    }

    pub(in crate::store) fn visit(
        self,
        db: &Connection,
        query: &Query,
        tz: &impl TimeZone,
        cutoffs: &[i64],
        mut should_yield: impl FnMut() -> bool,
        mut emit: impl FnMut(NaiveDate, i64, &str, &str, &Totals, bool),
    ) -> rusqlite::Result<bool> {
        let mut scanned = 0usize;
        let mut interrupted = || {
            scanned += 1;
            scanned.is_multiple_of(128) && should_yield()
        };
        let mut plan = self.plan(db, query)?;
        let unpriced_only = matches!(
            self,
            Self::Usage {
                unpriced_only: true,
                ..
            }
        );
        let review_luna = matches!(
            self,
            Self::Usage {
                review_luna: true,
                ..
            }
        );
        if let Plan::Hourly { bounds, raw } = &mut plan {
            // An hour can stand in for all its events only when they fall on
            // the same side of each exclusive cutoff.
            for &timestamp in cutoffs {
                if timestamp.rem_euclid(3600) != 0 {
                    raw.insert(timestamp.div_euclid(3600));
                }
            }
            let mut stmt = db.prepare_cached(match self {
                Self::Coverage => {
                    "SELECT hour,source,model,basis FROM report_overview
                        WHERE hour BETWEEN ?1 AND ?2 ORDER BY hour"
                }
                Self::Usage { .. } => {
                    "SELECT hour,source,model,basis,records,priced,input_tokens,
                        fresh_input,output_tokens,total_tokens,cache_read,cache_write,cost_units,
                        unknown_model,missing_counts,invalid_counts,missing_rate,incomplete
                        FROM report_overview WHERE hour BETWEEN ?1 AND ?2 ORDER BY hour"
                }
            })?;
            let mut rows = stmt.query(*bounds)?;
            let mut last = None;
            let mut day = None;
            while let Some(row) = rows.next()? {
                if interrupted() {
                    return Ok(false);
                }
                let hour = row.get(0)?;
                if last != Some(hour) {
                    last = Some(hour);
                    day = None;
                    if raw.contains(&hour) {
                        continue;
                    }
                    if row.get::<_, i64>(3)? != RAW
                        && let Some(date) = whole_period(
                            tz,
                            hour,
                            matches!(self, Self::Usage { by_hour: true, .. }),
                        )
                    {
                        day = in_range(query, date).then_some(date);
                    } else {
                        raw.insert(hour);
                    }
                }
                let Some(date) = day else { continue };
                let source = row.get_ref(1)?.as_str()?;
                if query.source.as_deref().is_some_and(|s| s != source) {
                    continue;
                }
                if matches!(self, Self::Coverage) {
                    emit(date, limits(hour).0, source, "", &Totals::default(), false);
                } else {
                    let model = row.get_ref(2)?.as_str()?;
                    if query.model.as_deref().is_none_or(|name| name == model)
                        && (!unpriced_only || row.get::<_, i64>(5)? == 0)
                        && let Some((usage, review)) = hour_usage(row, review_luna)?
                    {
                        emit(date, limits(hour).0, source, model, &usage, review);
                    }
                }
            }
            if raw.is_empty() {
                return Ok(true);
            }
        }

        let bounds = timestamp_bounds(query);
        let (sql, filters) = self.event_query(&plan, query, &bounds);
        let mut stmt = db.prepare_cached(&sql)?;
        let mut scan = |range: Option<(i64, i64)>| -> rusqlite::Result<bool> {
            let mut args: Vec<&dyn ToSql> = Vec::new();
            if let Some((ref lo, ref hi)) = range {
                args.extend([lo as &dyn ToSql, hi]);
            }
            args.extend_from_slice(&filters);
            let mut rows = stmt.query(args.as_slice())?;
            while let Some(row) = rows.next()? {
                if interrupted() {
                    return Ok(false);
                }
                let timestamp = row.get(0)?;
                let Some(date) = local_date(tz, timestamp).filter(|d| in_range(query, *d)) else {
                    continue;
                };
                let source = row.get_ref(1)?.as_str()?;
                if matches!(self, Self::Coverage) {
                    emit(date, timestamp, source, "", &Totals::default(), false);
                } else {
                    let model = row.get_ref(2)?.as_str_or_null()?;
                    let (totals, _, price) = event_usage(row, source, model, review_luna)?;
                    if unpriced_only && price.amount.is_ok() {
                        continue;
                    }
                    emit(
                        date,
                        timestamp,
                        source,
                        model.unwrap_or(""),
                        &totals,
                        price.basis.is_review(),
                    );
                }
            }
            Ok(true)
        };
        if let Plan::Hourly { raw, .. } = plan {
            for hour in raw {
                if !scan(Some(limits(hour)))? {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            scan(None)
        }
    }

    fn event_query<'a>(
        self,
        plan: &Plan,
        query: &'a Query,
        bounds: &'a (i64, i64),
    ) -> (String, Vec<&'a dyn ToSql>) {
        let mut sql = match self {
            Self::Coverage => "SELECT timestamp,source".to_owned(),
            Self::Usage { .. } => format!("SELECT {EVENT_COLUMNS}"),
        };
        let filters = match plan {
            Plan::Selected => source_model_range(&mut sql, query),
            Plan::Hourly { .. } => {
                // A second, date-wide BETWEEN can force SQLite to scan the
                // entire selected range for each individual fallback hour.
                sql.push_str(" FROM usage_events INDEXED BY usage_by_timestamp WHERE timestamp BETWEEN ? AND ?");
                let mut args = Vec::new();
                filter_names(&mut sql, query, &mut args);
                args
            }
            Plan::Events => {
                sql.push_str(" FROM usage_events WHERE 1");
                filter_events(&mut sql, query, bounds)
            }
        };
        (sql, filters)
    }
}

// A clock rollback just after midnight can put both endpoints on one
// date and a minute in between on the next. Compare the offsets too.
pub(in crate::store) fn whole_day(tz: &impl TimeZone, hour: i64) -> Option<NaiveDate> {
    whole_period(tz, hour, false)
}

fn whole_period(tz: &impl TimeZone, hour: i64, by_hour: bool) -> Option<NaiveDate> {
    let (first, last) = limits(hour);
    let start = local_date_and_offset(tz, first)?;
    // UTC rollups straddle two local hours in fractional-offset time zones.
    if by_hour && start.1.local_minus_utc().rem_euclid(3600) != 0 {
        return None;
    }
    (local_date_and_offset(tz, last)? == start).then_some(start.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use rusqlite::StatementStatus;

    #[test]
    fn fallback_scans_only_its_hour_and_sparse_models_use_the_existing_index() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let db = &store.connection;
        db.execute_batch(
            "WITH RECURSIVE seq(i) AS (VALUES (0) UNION ALL SELECT i+1 FROM seq WHERE i<19999)
             INSERT INTO usage_events(source,event_key,timestamp,model)
             SELECT 'codex',i,i*60,CASE WHEN i<7 THEN 'rare' ELSE 'common' END FROM seq",
        )
        .unwrap();
        let read = Read::Usage {
            review_luna: false,
            by_hour: false,
            unpriced_only: false,
        };
        let day = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let query = Query {
            start: Some(day),
            ..Query::default()
        };
        let bounds = timestamp_bounds(&query);
        let (sql, args) = read.event_query(
            &Plan::Hourly {
                bounds: [0, 333],
                raw: BTreeSet::new(),
            },
            &query,
            &bounds,
        );
        assert!(args.is_empty());
        let mut stmt = db.prepare(&sql).unwrap();
        assert_eq!(
            stmt.query_map([0i64, 3599], |_| Ok(())).unwrap().count(),
            60
        );
        assert!(stmt.get_status(StatementStatus::VmStep) < 2000);
        let rare = Query {
            model: Some("rare".into()),
            ..query
        };
        assert!(matches!(read.plan(db, &rare).unwrap(), Plan::Selected));
        assert_eq!(store.report(&rare).unwrap().totals.records, 7);
    }
}
