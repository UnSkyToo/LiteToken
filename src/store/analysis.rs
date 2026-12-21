//! On-demand, snapshot-bound session and working directory analysis.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use chrono::Local;
use rusqlite::{Connection, ToSql};

use super::{ReportReader, history, migrations, read};
use crate::domain::{
    PriceBasis, Query, ReportVersion, Source, Totals, UsageCursor, UsageDetail, fingerprint,
};
use crate::pricing::PagePricing;
use crate::reporting::{event_totals, merge_totals};

#[cfg(test)]
mod tests;

pub const PAGE_SIZE: usize = 7;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Dimension {
    #[default]
    Session,
    Directory,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Bucket {
    /// Opaque selector. The fingerprint comes first for short display labels.
    Known(String),
    Unknown,
    Conflict,
    History,
}

impl Bucket {
    pub(crate) fn key_for(&self, source: Source) -> Option<&str> {
        let Self::Known(selector) = self else {
            return None;
        };
        let (key, tool) = selector.rsplit_once(':')?;
        (tool == source.id()).then_some(key)
    }

    /// Compare the exact logged path, without resolving or retaining the user's input.
    pub fn matches_directory(&self, value: &str) -> bool {
        let Self::Known(selector) = self else {
            return false;
        };
        let Some((key, tool)) = selector.rsplit_once(':') else {
            return false;
        };
        Source::ALL
            .into_iter()
            .any(|source| source.id() == tool && fingerprint(source, "directory", value) == key)
    }

    fn from_key(key: Option<&str>, source: &str) -> Self {
        match key {
            None => Self::Unknown,
            Some("") => Self::Conflict,
            Some(value) => Self::Known(format!("{value}:{source}")),
        }
    }

    fn matches(&self, key: Option<&str>, source: &str) -> bool {
        match self {
            Self::Unknown => key.is_none(),
            Self::Conflict => key == Some(""),
            Self::Known(selector) => selector.rsplit_once(':') == key.map(|key| (key, source)),
            Self::History => false,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    pub dimension: Dimension,
    pub directory: Option<Bucket>,
    pub session: Option<Bucket>,
    pub cost: bool,
    pub page: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub key: Bucket,
    pub source: Option<String>,
    pub first: Option<i64>,
    pub last: Option<i64>,
    pub totals: Totals,
}

impl Entry {
    fn new(key: Bucket, source: &str) -> Self {
        Self {
            key,
            source: Some(source.to_owned()),
            first: None,
            last: None,
            totals: Totals::default(),
        }
    }

    fn include(&mut self, source: &str, timestamp: Option<i64>, totals: &Totals) {
        if self.source.as_deref() != Some(source) {
            self.source = None;
        }
        if let Some(at) = timestamp {
            self.first = Some(self.first.unwrap_or(at).min(at));
            self.last = Some(self.last.unwrap_or(at).max(at));
        }
        merge_totals(&mut self.totals, totals);
    }
}

#[derive(Debug, Default)]
pub struct Analysis {
    pub rows: Vec<Entry>,
    /// Populated by the desktop reader only, after the usage snapshot closes.
    pub session_names: BTreeMap<Bucket, String>,
    pub directory_paths: BTreeMap<Bucket, String>,
    pub matched: Totals,
    pub identified: Totals,
    /// Number of list rows across all pages, including separate gap rows.
    pub group_count: usize,
    pub page: usize,
    pub has_next: bool,
    pub events: Vec<UsageDetail>,
    pub stale: bool,
}

impl ReportReader {
    // File names are just a way to avoid rereading unrelated logs. This
    // includes renamed files and sessions spanning more than one log.
    pub(crate) fn claude_label_files(
        &self,
        sessions: &[&str],
        directories: &[&str],
    ) -> rusqlite::Result<BTreeSet<String>> {
        let session_markers = markers(sessions.len());
        let directory_markers = markers(directories.len());
        let mut query = self.connection.prepare_cached(&format!(
            "SELECT name_key FROM rollout_files WHERE cursor_key GLOB 'claude:*'
             AND COALESCE(physical_id, cursor_key) IN
                (SELECT origin FROM claude_attribution WHERE pending=0 AND
                    (session_key IN ({session_markers}) OR directory_key IN ({directory_markers})))"
        ))?;
        query
            .query_map(
                rusqlite::params_from_iter(sessions.iter().chain(directories)),
                |row| row.get(0),
            )?
            .collect()
    }

    /// Narrow the fallback scan to rollouts for sessions with usage in the
    /// requested directories. The cursor is only a hint for locating a log.
    pub(crate) fn codex_directory_files(
        &self,
        directories: &[&str],
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<BTreeSet<String>> {
        let mut query = self.connection.prepare_cached(&format!(
            "SELECT DISTINCT session_key FROM event_attribution
             WHERE source='codex' AND session_key<>'' AND directory_key IN ({})",
            markers(directories.len())
        ))?;
        let sessions = query
            .query_map(rusqlite::params_from_iter(directories), |row| row.get(0))?
            .collect::<rusqlite::Result<BTreeSet<String>>>()?;
        let mut files = BTreeSet::new();
        if sessions.is_empty() {
            return Ok(files);
        }
        let mut query = self.connection.prepare_cached(
            "SELECT cursor_key,state FROM sync_cursors WHERE cursor_key GLOB 'codex:*'",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            if should_yield() {
                break;
            }
            if let Some(session) =
                crate::adapters::codex::checkpoint_session(row.get_ref(1)?.as_str()?)
                && sessions.contains(&session)
            {
                files.insert(row.get(0)?);
            }
        }
        Ok(files)
    }

    pub(crate) fn analysis(
        &self,
        query: &Query,
        version: ReportVersion,
        selection: &Selection,
        mut should_yield: impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<Analysis>> {
        if should_yield() {
            return Ok(None);
        }
        let db = self.connection.unchecked_transaction()?;
        if read::snapshot_version(&db, version.review_luna)? != version {
            return Ok(Some(Analysis {
                stale: true,
                ..Analysis::default()
            }));
        }
        let saved = if history::has_saved_history(&db)? {
            history::saved_history(&db, query)?
        } else {
            Vec::new()
        };
        let scan = Scan {
            query,
            version,
            selection,
            saved: &saved,
            attributed: migrations::schema_version(&db)? >= 9,
        };
        let result = scan.run(&db, &mut should_yield)?;
        db.commit()?;
        Ok(result)
    }
}

fn markers(length: usize) -> String {
    std::iter::repeat_n("?", length)
        .collect::<Vec<_>>()
        .join(",")
}

// Rank by the exact amount, including amounts wider than SQLite integers.
// Retain only the requested prefix. For unusually deep pages resume after a
// bounded batch on the same snapshot, so even a distinct key per event cannot
// turn the list into a second in-memory copy of the database.
type Rank = (Reverse<Option<u128>>, Bucket);
const MAX_PREFIX: usize = 256 * PAGE_SIZE;

struct Ranking {
    after: Option<Rank>,
    limit: usize,
    best: BTreeMap<Rank, Entry>,
}

impl Ranking {
    fn include(&mut self, entry: Entry, cost: bool, result: &mut Analysis) {
        result.group_count += 1;
        merge_totals(&mut result.matched, &entry.totals);
        if matches!(entry.key, Bucket::Known(_)) {
            merge_totals(&mut result.identified, &entry.totals);
        }
        let value = if cost {
            entry.totals.estimated_usd
        } else {
            entry.totals.total.map(u128::from)
        };
        let rank = (Reverse(value), entry.key.clone());
        if self.after.as_ref().is_some_and(|after| rank <= *after) {
            return;
        }
        if self.best.len() == self.limit {
            if self
                .best
                .last_key_value()
                .is_some_and(|(last, _)| rank >= *last)
            {
                return;
            }
            self.best.pop_last();
        }
        self.best.insert(rank, entry);
    }
}

struct Scan<'a> {
    query: &'a Query,
    version: ReportVersion,
    selection: &'a Selection,
    saved: &'a [history::SavedDay],
    attributed: bool,
}

impl Scan<'_> {
    fn run(
        &self,
        db: &Connection,
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<Analysis>> {
        let page = self.selection.page;
        let offset = page.saturating_mul(PAGE_SIZE);
        let mut skip = offset;
        let mut ranking = Ranking {
            after: None,
            limit: 0,
            best: BTreeMap::new(),
        };
        loop {
            let mut result = Analysis {
                page,
                ..Analysis::default()
            };
            ranking.limit = skip.saturating_add(PAGE_SIZE).min(MAX_PREFIX);
            if should_yield()
                || !self.visit(db, &mut result, &mut ranking, should_yield)?
                || should_yield()
            {
                return Ok(None);
            }
            let end = offset.saturating_add(PAGE_SIZE);
            result.has_next = end < result.group_count;
            if self.selection.session.is_some() || offset >= result.group_count {
                return Ok(Some(result));
            }
            if skip + PAGE_SIZE <= MAX_PREFIX {
                result.rows = ranking.best.into_values().skip(skip).collect();
                return Ok(Some(result));
            }
            ranking.after = ranking.best.pop_last().map(|(last, _)| last);
            ranking.best.clear();
            skip -= MAX_PREFIX;
        }
    }

    fn event_query<'a>(
        &'a self,
        bounds: &'a (i64, i64),
        all_models: bool,
    ) -> (String, Vec<&'a dyn ToSql>) {
        let selection = self.selection;
        let details = selection.session.is_some();
        let column = match selection.dimension {
            _ if details => "event_key",
            _ if !self.attributed => "NULL",
            Dimension::Directory => "directory_key",
            Dimension::Session => "session_key",
        };
        let mut sql = format!("SELECT {}, {column} FROM usage_events", read::EVENT_COLUMNS);
        if self.attributed {
            sql.push_str(" LEFT JOIN event_attribution USING(source, event_key)");
        }
        sql.push_str(" WHERE 1");
        let mut args = read::filter_events(&mut sql, self.query, bounds, !all_models);
        // Filter before sorting so a drill-down doesn't materialize other
        // directories' sessions. Legacy events all lack evidence.
        for (field, filter) in [
            ("directory_key", &selection.directory),
            ("session_key", &selection.session),
        ] {
            let field = if self.attributed { field } else { "NULL" };
            match filter {
                None => {}
                Some(Bucket::Unknown) => sql.push_str(&format!(" AND {field} IS NULL")),
                Some(Bucket::Conflict) => sql.push_str(&format!(" AND {field} = ''")),
                Some(Bucket::History) => sql.push_str(" AND 0"),
                Some(Bucket::Known(selector)) => {
                    sql.push_str(&format!(" AND {field} || ':' || source = ?"));
                    args.push(selector);
                }
            }
        }
        // SQLite can spill the sort to disk and the read queue can interrupt
        // it before the first row. Only one group's totals are live at a time.
        if details {
            sql.push_str(" ORDER BY timestamp DESC, source DESC, event_key DESC");
        } else if self.attributed {
            sql.push_str(&format!(" ORDER BY {column}, source"));
        }
        (sql, args)
    }

    fn visit(
        &self,
        db: &Connection,
        result: &mut Analysis,
        ranking: &mut Ranking,
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<bool> {
        let selection = self.selection;
        let details = selection.session.is_some();
        let global = !details && selection.directory.is_none();
        // A local record in any model supersedes a non-preferred history
        // day. Keep such records until the local day has been accounted for.
        let all_models = global && !self.saved.is_empty();
        let preferences = read::day_preferences(self.saved);
        let mut local_days = BTreeSet::new();
        let bounds = read::timestamp_bounds(self.query);
        let (sql, args) = self.event_query(&bounds, all_models);
        let mut statement = db.prepare_cached(&sql)?;
        let mut rows = statement.query(args.as_slice())?;
        let mut current: Option<Entry> = None;
        let mut pricing = PagePricing::new(self.version.review_luna);
        let mut scanned = 0usize;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(false);
            }
            let source = row.get_ref(1)?.as_str()?;
            let timestamp = row.get(0)?;
            let Some(date) = read::local_date(&Local, timestamp) else {
                continue;
            };
            if !read::in_range(self.query, date) {
                continue;
            }
            if let Some((app, preferred)) = preferences
                .get(&date)
                .and_then(|apps| apps.get_key_value(source))
            {
                if *preferred {
                    continue;
                }
                if global {
                    local_days.insert((date, *app));
                }
            }
            let model = row.get_ref(2)?.as_str_or_null()?;
            if all_models
                && self
                    .query
                    .model
                    .as_deref()
                    .is_some_and(|m| m != model.unwrap_or_default())
            {
                continue;
            }
            let (tokens, reported_read) = read::event_tokens(row, source)?;
            let price = pricing.price(source, model, tokens, read::recorded_cost(row)?);
            let totals = event_totals(
                tokens,
                reported_read,
                price.amount,
                price.basis == PriceBasis::Recorded,
            );
            if details {
                merge_totals(&mut result.matched, &totals);
                if matches!(selection.session, Some(Bucket::Known(_))) {
                    merge_totals(&mut result.identified, &totals);
                }
                let index = result.group_count;
                result.group_count += 1;
                if index / PAGE_SIZE == selection.page {
                    result.events.push(UsageDetail {
                        cursor: UsageCursor {
                            timestamp,
                            source: source.to_owned(),
                            event_key: row.get(10)?,
                            value: None,
                            version: self.version,
                        },
                        model: model.unwrap_or_default().to_owned(),
                        totals,
                        tokens,
                        price,
                    });
                }
                continue;
            }
            let key = row.get_ref(10)?.as_str_or_null()?;
            if current
                .as_ref()
                .is_some_and(|entry| !entry.key.matches(key, source))
                && let Some(entry) = current.take()
            {
                ranking.include(entry, selection.cost, result);
            }
            current
                .get_or_insert_with(|| Entry::new(Bucket::from_key(key, source), source))
                .include(source, Some(timestamp), &totals);
        }
        if let Some(entry) = current {
            ranking.include(entry, selection.cost, result);
        }
        if global {
            let mut history = None;
            for (index, day) in self.saved.iter().enumerate() {
                if index.is_multiple_of(128) && should_yield() {
                    return Ok(false);
                }
                if !local_days.contains(&(day.date, day.app.as_str()))
                    && self.query.model.as_ref().is_none_or(|m| m == &day.model)
                {
                    history
                        .get_or_insert_with(|| Entry::new(Bucket::History, &day.app))
                        .include(&day.app, None, &day.totals);
                }
            }
            if let Some(history) = history {
                ranking.include(history, selection.cost, result);
            }
        }
        Ok(true)
    }
}
