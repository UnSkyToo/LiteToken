//! On-demand, snapshot-bound session and working directory analysis.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::Local;
use rusqlite::{Connection, ToSql};

use super::{ReportReader, history, migrations, read};
use crate::domain::{
    PriceBasis, Query, ReportVersion, Source, Totals, UsageCursor, UsageDetail, UsageSession,
    fingerprint,
};
use crate::pricing::PagePricing;
use crate::reporting::{event_totals, merge_totals};

mod hourly;
#[cfg(test)]
mod tests;

pub const PAGE_SIZE: usize = 7;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Dimension {
    #[default]
    Session,
    Directory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Inference {
    Session,
    Turn,
    Agent,
    History,
    Agreement,
    Manual,
    Workspace,
}

impl Inference {
    pub const ALL: [Self; 7] = [
        Self::Session,
        Self::Turn,
        Self::Agent,
        Self::History,
        Self::Agreement,
        Self::Manual,
        Self::Workspace,
    ];
    fn from_code(code: i64) -> Option<Self> {
        match code {
            1 => Some(Self::Session),
            2 => Some(Self::Turn),
            3 => Some(Self::Agent),
            4 => Some(Self::History),
            5 => Some(Self::Agreement),
            6 => Some(Self::Manual),
            7 => Some(Self::Workspace),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Bucket {
    /// Opaque selector. The fingerprint comes first for short display labels.
    Known(String),
    Unknown,
    Conflict,
    History,
}

impl Bucket {
    pub(crate) fn key_for(&self, source: Source) -> Option<&str> {
        self.key_for_id(source.id())
    }

    fn key_for_id(&self, source: &str) -> Option<&str> {
        let Self::Known(selector) = self else {
            return None;
        };
        let (key, tool) = selector.rsplit_once(':')?;
        (tool == source).then_some(key)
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

    pub(crate) fn from_key(key: Option<&str>, source: &str) -> Self {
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
    /// Exclude directory inferences without dropping usage.
    pub confirmed_only: bool,
    pub exclude_agents: bool,
    pub review: bool,
    pub page: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub key: Bucket,
    pub source: Option<String>,
    pub first: Option<i64>,
    pub last: Option<i64>,
    pub totals: Totals,
    pub inferred_records: u64,
    pub inference_counts: [u64; Inference::ALL.len()],
}

impl Entry {
    fn value(&self, cost: bool) -> Reverse<Option<u128>> {
        Reverse(if cost {
            self.totals.estimated_usd
        } else {
            self.totals.total.map(u128::from)
        })
    }

    fn new(key: Bucket, source: &str) -> Self {
        Self {
            key,
            source: Some(source.to_owned()),
            first: None,
            last: None,
            totals: Totals::default(),
            inferred_records: 0,
            inference_counts: [0; Inference::ALL.len()],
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryReview {
    pub session: Bucket,
    pub directory: Bucket,
    pub first: i64,
    pub last: i64,
    pub records: i64,
    pub children: i64,
    pub confirmed: bool,
    pub(super) proof: String,
}

#[derive(Debug, Default)]
pub struct Analysis {
    pub reviews: Vec<DirectoryReview>,
    pub pending_reviews: i64,
    pub rows: Vec<Entry>,
    /// Populated by the desktop reader only, after the usage snapshot closes.
    pub session_names: BTreeMap<Bucket, String>,
    pub directory_paths: BTreeMap<Bucket, String>,
    pub matched: Totals,
    pub identified: Totals,
    /// Disjoint directory subtotals, also populated inside a directory.
    pub direct: Totals,
    pub inferred: Totals,
    pub inference_totals: [Totals; Inference::ALL.len()],
    /// Indices in this page's events, not persisted event attributes.
    pub inferred_events: BTreeMap<usize, Inference>,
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
        // A historical turn can be the only evidence for a directory that
        // no longer appears in threads.cwd or any directly attributed row.
        if migrations::schema_version(&self.connection)? >= 11 {
            let mut hints = self.connection.prepare_cached(&format!(
                "SELECT DISTINCT cursor_key FROM codex_inference_events WHERE directory_key IN ({})",
                markers(directories.len())
            ))?;
            for file in
                hints.query_map(rusqlite::params_from_iter(directories), |row| row.get(0))?
            {
                files.insert(file?);
            }
        }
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
        let schema = migrations::schema_version(&db)?;
        if selection.review {
            let mut page = Analysis::default();
            if schema >= 12 {
                super::codex_lineage::reviews(&db, selection.page, &mut page)?;
            }
            db.commit()?;
            return Ok(Some(page));
        }
        // Proof and history tables can also be edited in an explicitly
        // supplied library database. Such edits may not have gone through
        // the desktop writer's generation increment.
        let changes = (
            db.total_changes(),
            db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
        );
        let mut cache = self.analysis_cache.borrow_mut();
        if let Some(list) = cache.as_mut()
            && list.changes == changes
            && list.version == version
            && &list.query == query
            && list.selection == selection.list_key()
        {
            let page = list.page(selection);
            db.commit()?;
            return Ok((!should_yield()).then_some(page));
        }
        *cache = None;
        let saved = if history::has_saved_history(&db)? {
            history::saved_history(&db, query)?
        } else {
            Vec::new()
        };
        let infer_directories = !selection.confirmed_only
            && (selection.dimension == Dimension::Directory || selection.directory.is_some());
        let workspace = schema >= 14
            && infer_directories
            && query
                .source
                .as_deref()
                .is_none_or(|s| matches!(s, "agy" | "gemini"))
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM antigravity_workspaces)
                    OR EXISTS(SELECT 1 FROM gemini_attribution WHERE directory_key IS NOT NULL)",
                [],
                |r| r.get(0),
            )?;
        let mut scan = Scan {
            query,
            version,
            selection,
            saved: &saved,
            schema,
            workspace,
            infer: schema >= 10
                && infer_directories
                && query
                    .source
                    .as_deref()
                    .is_none_or(|tool| tool == Source::Codex.id()),
        };
        // A missing session with no recovery evidence cannot get a path.
        // With no eligible gaps, even a large direct-only query needs no
        // global uniqueness join. This probe runs on the same snapshot.
        if scan.infer && schema >= 13 {
            scan.infer = db
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM event_attribution INDEXED BY codex_directory_gaps
                    WHERE source='codex' AND session_key<>'' AND directory_key IS NULL)
                    OR EXISTS(SELECT 1 FROM codex_recovery)",
                )?
                .query_row([], |r| r.get(0))?;
        }
        let Some((mut result, complete_list)) = scan.run(&db, &mut should_yield)? else {
            return Ok(None);
        };
        if schema >= 12 && selection.dimension == Dimension::Directory {
            result.pending_reviews = db.query_row(
                "SELECT count(*) FROM codex_review WHERE confirmed=0",
                [],
                |r| r.get(0),
            )?;
        }
        db.commit()?;
        if complete_list {
            let mut list = CachedList {
                query: query.clone(),
                version,
                changes,
                selection: selection.list_key(),
                data: result,
                sorted: None,
            };
            let page = list.page(selection);
            if should_yield() {
                return Ok(None);
            }
            *cache = Some(list);
            result = page;
        }
        Ok(Some(result))
    }
}

fn markers(length: usize) -> String {
    std::iter::repeat_n("?", length)
        .collect::<Vec<_>>()
        .join(",")
}

// The SQL envelope adds a day on each end. A further day inside the
// requested UTC midnights is certainly in range for any local offset.
fn interior(bounds: (i64, i64)) -> std::ops::RangeInclusive<i64> {
    (bounds.0 + 2 * 86_400).max(chrono::DateTime::<chrono::Utc>::MIN_UTC.timestamp() + 86_400)
        ..=(bounds.1 - 2 * 86_400)
            .min(chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp() - 86_400)
}

// Only one bounded list per reader. Never cache paths, titles, individual
// events, SQLite cursors or a read transaction between user actions.
pub(super) struct CachedList {
    query: Query,
    version: ReportVersion,
    changes: (u64, i64),
    selection: Selection,
    data: Analysis,
    sorted: Option<bool>,
}

impl Selection {
    fn list_key(&self) -> Self {
        Self {
            cost: false,
            page: 0,
            ..self.clone()
        }
    }
}

impl CachedList {
    fn page(&mut self, selection: &Selection) -> Analysis {
        let list = &mut self.data;
        let cost = selection.cost;
        if self.sorted != Some(cost) {
            list.rows
                .sort_unstable_by(|a, b| (a.value(cost), &a.key).cmp(&(b.value(cost), &b.key)));
            self.sorted = Some(cost);
        }
        let start = selection
            .page
            .saturating_mul(PAGE_SIZE)
            .min(list.group_count);
        let end = (start + PAGE_SIZE).min(list.group_count);
        Analysis {
            pending_reviews: list.pending_reviews,
            matched: list.matched.clone(),
            identified: list.identified.clone(),
            direct: list.direct.clone(),
            inferred: list.inferred.clone(),
            inference_totals: list.inference_totals.clone(),
            group_count: list.group_count,
            page: selection.page,
            has_next: end < list.group_count,
            rows: list.rows[start..end].to_vec(),
            ..Analysis::default()
        }
    }
}

const MAX_GROUPS: usize = 12_288;
const MAX_LABEL_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct Groups {
    indices: HashMap<Bucket, usize>,
    bytes: usize,
    last: usize,
}

impl Groups {
    fn finish(result: &mut Analysis) {
        let rows = std::mem::take(&mut result.rows);
        for entry in &rows {
            Ranking::count(entry, result);
        }
        result.rows = rows;
    }

    fn entry<'a>(
        &mut self,
        rows: &'a mut Vec<Entry>,
        key: Option<&str>,
        source: &str,
    ) -> Option<&'a mut Entry> {
        if !rows
            .get(self.last)
            .is_some_and(|row| row.key.matches(key, source))
        {
            let key = Bucket::from_key(key, source);
            if let Some(index) = self.indices.get(&key) {
                self.last = *index;
            } else {
                self.bytes += source.len()
                    + match &key {
                        Bucket::Known(value) => value.len(),
                        _ => 0,
                    };
                if rows.len() >= MAX_GROUPS || self.bytes > MAX_LABEL_BYTES {
                    return None;
                }
                self.last = rows.len();
                self.indices.insert(key.clone(), self.last);
                rows.push(Entry::new(key, source));
            }
        }
        Some(&mut rows[self.last])
    }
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
    fn count(entry: &Entry, result: &mut Analysis) {
        result.group_count += 1;
        merge_totals(&mut result.matched, &entry.totals);
        if matches!(entry.key, Bucket::Known(_)) {
            merge_totals(&mut result.identified, &entry.totals);
        }
    }
    fn include(&mut self, entry: Entry, cost: bool, result: &mut Analysis) {
        Self::count(&entry, result);
        let rank = (entry.value(cost), entry.key.clone());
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
    schema: u32,
    infer: bool,
    workspace: bool,
}

enum Visit {
    Done,
    Cancelled,
    TooManyGroups,
}

// Evaluate uniqueness over the entire snapshot before date/model filters.
// Empty directory keys signal conflicts. Context can veto a match but can
// never supply one without a directly confirmed event. One row per session
// keeps the join from multiplying counts, including across pages.
pub(super) const SINGLE_DIRECTORY: &str = "
 LEFT JOIN (
    SELECT a.session_key AS sole_session, min(a.directory_key) AS sole_directory
    FROM event_attribution a
    LEFT JOIN codex_directory_context c ON c.session_key=a.session_key
    WHERE a.source='codex' AND a.session_key<>'' AND a.directory_key IS NOT NULL
    GROUP BY a.session_key
    HAVING min(a.directory_key)<>'' AND min(a.directory_key)=max(a.directory_key)
       AND (max(c.directory_key) IS NULL OR max(c.directory_key)=min(a.directory_key))
 ) only_dir ON source='codex' AND directory_key IS NULL AND session_key=sole_session";

// Require agreement across log copies. Multiple directories in one session
// can be legitimate for distinct turns, but never for the same turn. An
// agent's launch directory must remain consistent on both sides of its edge.
pub(super) const EXTRA_DIRECTORIES: &str = "
 LEFT JOIN (
   SELECT h.event_key AS hint_event,min(h.session_key) AS hint_session,
          min(h.directory_key) AS hint_directory,min(h.kind) AS hint_kind
   FROM codex_inference_events h
   LEFT JOIN codex_turn_context t ON h.kind=2 AND t.session_key=h.session_key AND t.turn_key=h.link_key
   LEFT JOIN codex_directory_context child ON h.kind=3 AND child.session_key=h.session_key
   LEFT JOIN codex_directory_context parent ON h.kind=3 AND parent.session_key=h.link_key
   GROUP BY h.event_key
   HAVING min(h.session_key)=max(h.session_key) AND min(h.kind)=max(h.kind)
      AND min(h.link_key)=max(h.link_key)
      AND min(h.directory_key)<>'' AND min(h.directory_key)=max(h.directory_key)
      AND min(CASE WHEN h.kind=2 AND t.directory_key=h.directory_key THEN 1
                   WHEN h.kind=3 AND child.directory_key=h.directory_key AND parent.directory_key=h.directory_key
                     AND NOT EXISTS (SELECT 1 FROM codex_turn_context v
                         WHERE v.session_key IN (h.session_key,h.link_key) AND v.directory_key<>h.directory_key)
                     THEN 1
                   ELSE 0 END)=1
 ) hints ON source='codex' AND directory_key IS NULL AND sole_directory IS NULL
       AND event_key=hint_event AND session_key=hint_session";

impl Scan<'_> {
    fn run(
        &self,
        db: &Connection,
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<Option<(Analysis, bool)>> {
        let page = self.selection.page;
        let offset = page.saturating_mul(PAGE_SIZE);
        let mut skip = offset;
        let mut ranking = Ranking {
            after: None,
            limit: 0,
            best: BTreeMap::new(),
        };
        let mut grouped = self.selection.session.is_none();
        loop {
            let mut result = Analysis {
                page,
                ..Analysis::default()
            };
            ranking.limit = skip.saturating_add(PAGE_SIZE).min(MAX_PREFIX);
            if should_yield() {
                return Ok(None);
            }
            match self.visit(db, &mut result, &mut ranking, grouped, should_yield)? {
                Visit::Cancelled => return Ok(None),
                Visit::TooManyGroups => {
                    // Discard the partial pass and stream a disk-sortable
                    // ordered query from the very same read transaction.
                    grouped = false;
                    continue;
                }
                Visit::Done => {}
            }
            if should_yield() {
                return Ok(None);
            }
            if grouped {
                return Ok(Some((result, true)));
            }
            let end = offset.saturating_add(PAGE_SIZE);
            result.has_next = end < result.group_count;
            if self.selection.session.is_some() || offset >= result.group_count {
                return Ok(Some((result, false)));
            }
            if skip + PAGE_SIZE <= MAX_PREFIX {
                result.rows = ranking.best.into_values().skip(skip).collect();
                return Ok(Some((result, false)));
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
        grouped: bool,
        ranges: &'a [(i64, i64)],
    ) -> (String, Vec<&'a dyn ToSql>) {
        let selection = self.selection;
        let details = selection.session.is_some();
        let (directory, inferred) = if self.infer && self.schema >= 12 {
            (
                "COALESCE(directory_key,sole_directory,hint_directory,recovered_directory)",
                "CASE WHEN sole_directory IS NOT NULL THEN 1 ELSE coalesce(hint_kind,recovered_kind,0) END",
            )
        } else if self.infer && self.schema >= 11 {
            (
                "COALESCE(directory_key,sole_directory,hint_directory)",
                "CASE WHEN sole_directory IS NOT NULL THEN 1 ELSE coalesce(hint_kind,0) END",
            )
        } else if self.infer {
            (
                "COALESCE(directory_key, sole_directory)",
                "sole_directory IS NOT NULL",
            )
        } else {
            ("directory_key", "0")
        };
        let (workspace_directory, workspace_method);
        let (directory, inferred) = if self.workspace {
            workspace_directory = format!("coalesce({directory},ws_directory)");
            workspace_method =
                format!("CASE WHEN ws_directory IS NOT NULL THEN 7 ELSE {inferred} END");
            (workspace_directory.as_str(), workspace_method.as_str())
        } else {
            (directory, inferred)
        };
        // Only a validated owner in a retained segment can fill a missing
        // session within a directory. Agreement and review are path-only.
        let session = if self.infer && self.schema >= 12 {
            "COALESCE(session_key,CASE WHEN recovered_kind=4 THEN recovered_session END)"
        } else {
            "session_key"
        };
        let column = match selection.dimension {
            _ if details => "event_key",
            _ if self.schema < 9 => "NULL",
            Dimension::Directory => directory,
            Dimension::Session => session,
        };
        let mut sql = String::new();
        let mut args: Vec<&dyn ToSql> = Vec::new();
        if !ranges.is_empty() {
            sql.push_str("WITH ");
            if self.infer {
                sql.push_str(hourly::OWNERS);
                sql.push(',');
            }
            sql.push_str(" intervals(lo,hi) AS (VALUES ");
            for (i, (lo, hi)) in ranges.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push_str("(?,?)");
                args.extend([lo as &dyn ToSql, hi]);
            }
            sql.push_str(") ");
        }
        sql.push_str(&format!(
            "SELECT {}, {column}, {inferred} FROM ",
            read::EVENT_COLUMNS
        ));
        if ranges.is_empty() {
            sql.push_str("usage_events");
        } else {
            sql.push_str("intervals CROSS JOIN usage_events INDEXED BY usage_by_timestamp");
        }
        if self.schema >= 9 {
            sql.push_str(" LEFT JOIN main.event_attribution USING(source, event_key)");
        }
        if self.workspace {
            sql.push_str(super::workspaces::JOIN);
        }
        if self.infer {
            sql.push_str(SINGLE_DIRECTORY);
            if self.schema >= 11 {
                sql.push_str(EXTRA_DIRECTORIES);
                if selection.exclude_agents {
                    sql.push_str(" AND hint_kind=2");
                }
                if self.schema >= 12 {
                    sql.push_str(super::codex_lineage::DIRECTORIES);
                    if selection.exclude_agents {
                        sql.push_str(" AND recovered_kind<>5");
                    }
                }
            }
        }
        if ranges.is_empty() {
            sql.push_str(" WHERE 1");
            args = read::filter_events(&mut sql, self.query, bounds, !all_models);
        } else {
            sql.push_str(" WHERE timestamp BETWEEN lo AND hi");
            read::filter_names(&mut sql, self.query, !all_models, &mut args);
        }
        // Filter before sorting so a drill-down doesn't materialize other
        // directories' sessions. Legacy events all lack evidence.
        for (field, filter) in [
            (directory, &selection.directory),
            (session, &selection.session),
        ] {
            let field = if self.schema >= 9 { field } else { "NULL" };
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
        } else if self.schema >= 9 && !grouped {
            sql.push_str(&format!(" ORDER BY {column}, source"));
        }
        (sql, args)
    }

    fn visit(
        &self,
        db: &Connection,
        result: &mut Analysis,
        ranking: &mut Ranking,
        grouped: bool,
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<Visit> {
        let selection = self.selection;
        let details = selection.session.is_some();
        let global = !details && selection.directory.is_none();
        // A local record in any model supersedes a non-preferred history
        // day. Keep such records until the local day has been accounted for.
        let all_models = global && !self.saved.is_empty();
        let preferences = read::day_preferences(self.saved);
        let mut local_days = BTreeSet::new();
        let bounds = read::timestamp_bounds(self.query);
        let interior = interior(bounds);
        let mut groups = Groups::default();
        let mut ranges = Vec::new();
        if details && self.schema >= 13 {
            ranges = self.detail_ranges(db, bounds)?;
        } else if grouped && self.schema >= 13 && self.saved.is_empty() {
            match self.hourly(db, result, &mut groups, should_yield)? {
                hourly::Outcome::Complete(hours) if hours.is_empty() => {
                    Groups::finish(result);
                    return Ok(Visit::Done);
                }
                hourly::Outcome::Complete(hours) => {
                    ranges.extend(hours.into_iter().map(super::rollups::limits));
                }
                hourly::Outcome::Cancelled => return Ok(Visit::Cancelled),
                hourly::Outcome::Events => {
                    groups = Groups::default();
                    *result = Analysis {
                        page: selection.page,
                        ..Default::default()
                    };
                }
            }
        }
        let (sql, args) = self.event_query(&bounds, all_models, grouped, &ranges);
        let mut statement = db.prepare_cached(&sql)?;
        let mut rows = statement.query(args.as_slice())?;
        let mut current: Option<Entry> = None;
        let mut pricing = PagePricing::new(self.version.review_luna);
        let mut scanned = 0usize;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(Visit::Cancelled);
            }
            let source = row.get_ref(1)?.as_str()?;
            let timestamp = row.get(0)?;
            if !preferences.is_empty() || !interior.contains(&timestamp) {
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
            let mut totals = event_totals(
                tokens,
                reported_read,
                price.amount,
                price.basis == PriceBasis::Recorded,
            );
            let method = Inference::from_code(row.get(11)?);
            if let Some(source) = method {
                merge_totals(&mut result.inferred, &totals);
                merge_totals(&mut result.inference_totals[source as usize], &totals);
            } else if matches!(selection.directory, Some(Bucket::Known(_)))
                || (!details
                    && selection.dimension == Dimension::Directory
                    && row
                        .get_ref(10)?
                        .as_str_or_null()?
                        .is_some_and(|key| !key.is_empty()))
            {
                merge_totals(&mut result.direct, &totals);
            }
            if details {
                merge_totals(&mut result.matched, &totals);
                if matches!(selection.session, Some(Bucket::Known(_))) {
                    merge_totals(&mut result.identified, &totals);
                }
                let index = result.group_count;
                result.group_count += 1;
                if index / PAGE_SIZE == selection.page {
                    if !reported_read {
                        totals.cache_read = None;
                    }
                    if let Some(method) = method {
                        result.inferred_events.insert(result.events.len(), method);
                    }
                    result.events.push(UsageDetail {
                        session: selection
                            .session
                            .as_ref()
                            .and_then(|bucket| bucket.key_for_id(source))
                            .map(|key| UsageSession {
                                fingerprint: key.to_owned(),
                                title: None,
                            }),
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
            let entry = if grouped {
                let Some(entry) = groups.entry(&mut result.rows, key, source) else {
                    return Ok(Visit::TooManyGroups);
                };
                entry
            } else {
                if current
                    .as_ref()
                    .is_some_and(|entry| !entry.key.matches(key, source))
                    && let Some(entry) = current.take()
                {
                    ranking.include(entry, selection.cost, result);
                }
                current.get_or_insert_with(|| Entry::new(Bucket::from_key(key, source), source))
            };
            entry.include(source, Some(timestamp), &totals);
            if let Some(method) = method {
                entry.inferred_records += 1;
                entry.inference_counts[method as usize] += 1;
            }
        }
        if let Some(entry) = current {
            ranking.include(entry, selection.cost, result);
        }
        if global {
            let mut history = None;
            for (index, day) in self.saved.iter().enumerate() {
                if index.is_multiple_of(128) && should_yield() {
                    return Ok(Visit::Cancelled);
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
                if grouped {
                    result.rows.push(history);
                } else {
                    ranking.include(history, selection.cost, result);
                }
            }
        }
        if grouped {
            Groups::finish(result);
        }
        Ok(Visit::Done)
    }
}
