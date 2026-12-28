//! Reuse the exact dashboard sums only when a slice is indivisible for
//! the requested list. Inferences are evaluated when reading.
use super::{Analysis, Bucket, Dimension, Groups, Inference, SINGLE_DIRECTORY, Scan, read};
use crate::reporting::merge_totals;
use crate::store::rollups;
use chrono::Local;
use rusqlite::Connection;
use std::collections::BTreeSet;

mod sessions;

// Only SINGLE_DIRECTORY reads this relation. Event-specific evidence still
// joins main.event_attribution by its real (source, event_key) identity.
pub(super) const OWNERS: &str = "event_attribution AS (
    SELECT source,session_key,directory_key FROM report_owners WHERE hour NOT IN report_dirty
    UNION ALL
    SELECT u.source,a.session_key,a.directory_key
    FROM report_dirty d CROSS JOIN usage_events u INDEXED BY usage_by_timestamp
    JOIN main.event_attribution a USING(source,event_key)
    WHERE u.timestamp BETWEEN d.hour*3600 AND d.hour*3600+3599
)";
const MAX_RANGES: usize = 256;

pub(super) enum Outcome {
    Complete(BTreeSet<i64>),
    Events,
    Cancelled,
}

fn complete_owners(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT NOT EXISTS(SELECT 1 FROM report_dirty LIMIT 1 OFFSET 256)
            AND NOT EXISTS(SELECT 1 FROM report_dirty WHERE hour NOT BETWEEN -2562047788015214 AND 2562047788015214)
            AND NOT EXISTS(SELECT 1 FROM report_hourly WHERE basis=-1 AND hour NOT IN report_dirty)
            AND NOT EXISTS(SELECT 1 FROM report_owners WHERE (mixed_session OR mixed_directory
                 OR (linked<>0 AND linked<>events)) AND hour NOT IN report_dirty)",
    )?
    .query_row([], |r| r.get(0))
}

impl Scan<'_> {
    // A named session usually touches very few hours. Only retained history
    // can supply a session absent from direct attribution. Include those
    // possible hours too, then verify all evidence in the event query.
    pub(super) fn detail_ranges(
        &self,
        db: &Connection,
        bounds: (i64, i64),
    ) -> rusqlite::Result<Vec<(i64, i64)>> {
        let Some(Bucket::Known(session)) = &self.selection.session else {
            return Ok(Vec::new());
        };
        if !rollups::current(db)? || !complete_owners(db)? {
            return Ok(Vec::new());
        }
        let mut stmt = db.prepare_cached(
            "SELECT hour FROM report_owners
             WHERE session_key || ':' || source=?1 AND hour BETWEEN ?2 AND ?3
             UNION
             SELECT hour FROM report_dirty WHERE hour BETWEEN ?2 AND ?3
             UNION
             SELECT timestamp/3600-(timestamp%3600<0)
             FROM codex_recovery AS r CROSS JOIN usage_events AS u
             ON u.source='codex' AND u.event_key=r.event_key
             WHERE ?4 AND r.kind=4 AND r.session_key || ':codex'=?1
               AND timestamp BETWEEN ?5 AND ?6 LIMIT 257",
        )?;
        let mut ranges = stmt
            .query_map(
                rusqlite::params![
                    session,
                    bounds.0.div_euclid(3600),
                    bounds.1.div_euclid(3600),
                    self.infer,
                    bounds.0,
                    bounds.1
                ],
                |r| Ok(rollups::limits(r.get(0)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ranges.len() > MAX_RANGES {
            ranges.clear();
        }
        Ok(ranges)
    }

    pub(super) fn hourly(
        &self,
        db: &Connection,
        result: &mut Analysis,
        groups: &mut Groups,
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<Outcome> {
        let bounds = read::timestamp_bounds(self.query);
        let hours = [bounds.0.div_euclid(3600), bounds.1.div_euclid(3600)];
        let interior = super::interior(bounds);
        if !rollups::current(db)? {
            return Ok(Outcome::Events);
        }
        let mut raw = db
            .prepare_cached("SELECT hour FROM report_dirty WHERE hour BETWEEN ?1 AND ?2 LIMIT 257")?
            .query_map(hours, |r| r.get(0))?
            .collect::<rusqlite::Result<BTreeSet<i64>>>()?;
        if raw.len() > MAX_RANGES {
            return Ok(Outcome::Events);
        }
        if self.selection.dimension == Dimension::Session && self.selection.directory.is_none() {
            return self.sessions(db, result, groups, raw, hours, should_yield);
        }
        // Global evidence is the disjoint union of clean partitions and
        // actual links in every dirty hour, including dates outside this filter.
        let mut sql = String::new();
        if self.infer {
            if !complete_owners(db)? {
                return Ok(Outcome::Events);
            }
            let event_hints = db
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM codex_inference_events)
                    OR EXISTS(SELECT 1 FROM codex_recovery)",
                )?
                .query_row([], |r| r.get(0))?;
            if event_hints {
                // Resolve only the hours with an actual candidate left after
                // the higher-priority direct and session rules. Even invalid
                // or contradictory hints are safe: the event scan rechecks
                // each proof using the normal drill-down query.
                let mut candidates = db.prepare_cached(&format!(
                    "WITH {OWNERS}, candidates(k) AS (
                        SELECT event_key FROM codex_inference_events WHERE kind=2 OR ?3
                        UNION SELECT event_key FROM codex_recovery r
                        WHERE kind=4 OR (kind=5 AND ?3) OR (kind=6 AND EXISTS(
                          SELECT 1 FROM codex_review c WHERE c.session_key=r.session_key
                          AND c.directory_key=r.directory_key AND c.confirmed=1))
                     )
                     SELECT DISTINCT timestamp/3600-(timestamp%3600<0) AS affected_hour
                     FROM candidates CROSS JOIN usage_events ON source='codex' AND event_key=k
                     LEFT JOIN main.event_attribution USING(source,event_key)
                     {SINGLE_DIRECTORY}
                     WHERE directory_key IS NULL AND sole_directory IS NULL
                       AND timestamp BETWEEN ?1 AND ?2 LIMIT 257"
                ))?;
                let mut rows = candidates.query(rusqlite::params![
                    bounds.0,
                    bounds.1,
                    !self.selection.exclude_agents
                ])?;
                while let Some(row) = rows.next()? {
                    if should_yield() {
                        return Ok(Outcome::Cancelled);
                    }
                    raw.insert(row.get(0)?);
                    if raw.len() > MAX_RANGES {
                        return Ok(Outcome::Events);
                    }
                }
            }
            sql.push_str(&format!("WITH {OWNERS} "));
        }
        let sole = match (self.infer, self.workspace) {
            (true, true) => "coalesce(sole_directory,ws_directory)",
            (true, false) => "sole_directory",
            (false, true) => "ws_directory",
            (false, false) => "NULL",
        };
        let join = if self.infer { SINGLE_DIRECTORY } else { "" };
        let workspace = if self.workspace {
            super::super::workspaces::JOIN
        } else {
            ""
        };
        let shift = rollups::PART_SHIFT;
        sql.push_str(&format!(
            "SELECT h.hour,h.source,h.model,h.basis,h.records,h.input_tokens,
                h.fresh_input,h.output_tokens,h.total_tokens,h.cache_read,h.cache_write,h.cost_units,
                h.incomplete,
                o.first,o.last,o.session_key,o.directory_key,o.mixed_session,o.mixed_directory,
                o.linked=0 OR o.linked=o.events,{sole}
             FROM (SELECT *,basis >> {shift} AS part FROM report_hourly) h
             LEFT JOIN report_owners o USING(hour,source,model,part) {join} {workspace}
             WHERE h.hour BETWEEN ?1 AND ?2 ORDER BY h.hour"
        ));
        let mut statement = db.prepare_cached(&sql)?;
        let mut rows = statement.query(hours)?;
        let mut scanned = 0usize;
        let by_directory = self.selection.dimension == Dimension::Directory;
        let need_directory = by_directory || self.selection.directory.is_some();
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(Outcome::Cancelled);
            }
            let hour = row.get(0)?;
            if raw.contains(&hour) {
                continue;
            }
            // An oversized hour has just this sentinel, with no tool or
            // owner. Reuse the other hours as for a dirty-hour correction.
            // Global Codex inference already required complete_owners above.
            if row.get::<_, Option<bool>>(19)? != Some(true) {
                if row.get::<_, i64>(3)? == rollups::RAW && raw.len() < MAX_RANGES {
                    raw.insert(hour);
                    continue;
                }
                return Ok(Outcome::Events);
            }
            let source = row.get_ref(1)?.as_str()?;
            let model = row.get_ref(2)?.as_str()?;
            if self.query.source.as_deref().is_some_and(|s| s != source)
                || self.query.model.as_deref().is_some_and(|m| m != model)
            {
                continue;
            }
            let (lo, hi) = rollups::limits(hour);
            if !interior.contains(&lo) || !interior.contains(&hi) {
                let Some(date) = rollups::whole_day(&Local, hour) else {
                    raw.insert(hour);
                    if raw.len() > MAX_RANGES {
                        return Ok(Outcome::Events);
                    }
                    continue;
                };
                if !read::in_range(self.query, date) {
                    continue;
                }
            }
            let inferred = row.get_ref(20)?.as_str_or_null()?;
            let directory = row.get_ref(16)?.as_str_or_null()?.or(inferred);
            if need_directory {
                // Mixed sessions may map to different workspaces even if
                // the entire partition has no directly recorded directory.
                if row.get::<_, bool>(18)?
                    || (self.workspace
                        && matches!(source, "gemini" | "agy")
                        && row.get::<_, bool>(17)?)
                {
                    return Ok(Outcome::Events);
                }
                if self
                    .selection
                    .directory
                    .as_ref()
                    .is_some_and(|d| !d.matches(directory, source))
                {
                    continue;
                }
            }
            let key = if by_directory {
                directory
            } else if row.get::<_, bool>(17)? {
                return Ok(Outcome::Events);
            } else {
                row.get_ref(15)?.as_str_or_null()?
            };
            let Some((totals, _)) = rollups::hour_usage(row, self.version.review_luna)? else {
                continue;
            };
            let method = if source == "codex" {
                Inference::Session
            } else {
                Inference::Workspace
            };
            if inferred.is_some() {
                merge_totals(&mut result.inferred, &totals);
                merge_totals(&mut result.inference_totals[method as usize], &totals);
            } else if matches!(self.selection.directory, Some(Bucket::Known(_)))
                || (by_directory && directory.is_some_and(|key| !key.is_empty()))
            {
                merge_totals(&mut result.direct, &totals);
            }
            let entry = groups.entry(db, &mut result.rows, key, source)?;
            entry.include(source, row.get(13)?, &totals);
            if inferred.is_some() {
                entry.inferred_records += totals.records;
                entry.inference_counts[method as usize] += totals.records;
            }
            let last = row.get(14)?;
            entry.last = Some(entry.last.unwrap_or(last).max(last));
        }
        Ok(Outcome::Complete(raw))
    }
}
