//! On-demand, snapshot-bound session and working directory analysis.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::Local;
use rusqlite::{Connection, ToSql};

use super::{ReportReader, read};
use crate::domain::{
    PriceBasis, Query, ReportVersion, Source, Totals, UsageCursor, UsageDetail, UsageSession,
    fingerprint,
};
use crate::pricing::PagePricing;
use crate::reporting::{event_totals, merge_totals};

mod hourly;
pub(super) mod spill;
#[cfg(test)]
mod tests;

pub const PAGE_SIZE: usize = 7;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Dimension {
    #[default]
    Session,
    Directory,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Sort {
    #[default]
    Tokens,
    Cost,
    /// Last usage event matching the current filters and directory.
    Recent,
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

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd,
)]
pub enum Bucket {
    /// Opaque selector. The fingerprint comes first for short display labels.
    Known(String),
    Unknown,
    Conflict,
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
        Self::with_buffer(key, source, &mut String::new())
    }

    fn with_buffer(key: Option<&str>, source: &str, buffer: &mut String) -> Self {
        match key {
            None => Self::Unknown,
            Some("") => Self::Conflict,
            Some(value) => {
                buffer.clear();
                buffer.reserve(value.len() + 1 + source.len());
                buffer.push_str(value);
                buffer.push(':');
                buffer.push_str(source);
                Self::Known(std::mem::take(buffer))
            }
        }
    }

    fn matches(&self, key: Option<&str>, source: &str) -> bool {
        match self {
            Self::Unknown => key.is_none(),
            Self::Conflict => key == Some(""),
            Self::Known(selector) => selector.rsplit_once(':') == key.map(|key| (key, source)),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    pub dimension: Dimension,
    pub directory: Option<Bucket>,
    pub session: Option<Bucket>,
    pub sort: Sort,
    /// Exclude directory inferences without dropping usage.
    pub confirmed_only: bool,
    pub exclude_agents: bool,
    pub review: bool,
    pub page: usize,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Eq, PartialEq)]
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

    fn include(&mut self, source: &str, at: i64, totals: &Totals) {
        if self.source.as_deref() != Some(source) {
            self.source = None;
        }
        self.first = Some(self.first.unwrap_or(at).min(at));
        self.last = Some(self.last.unwrap_or(at).max(at));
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
        {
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
        if selection.review {
            let mut page = Analysis::default();
            super::codex_lineage::reviews(&db, selection.page, &mut page)?;
            db.commit()?;
            return Ok(Some(page));
        }
        // Proof tables can also be edited in an explicitly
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
            #[cfg(feature = "diagnostics")]
            crate::diagnostics::cache_hit("memory");
            let page = list.page(selection);
            db.commit()?;
            return Ok((!should_yield()).then_some(page));
        }
        *cache = None;
        let mut disk = self.analysis_spill.borrow_mut();
        if let Some(list) = disk.as_mut()
            && list.changes == changes
            && list.version == version
            && &list.query == query
            && list.selection == selection.list_key()
        {
            #[cfg(feature = "diagnostics")]
            crate::diagnostics::cache_hit(if list.sorted == Some(selection.sort) {
                "disk"
            } else {
                "rerank"
            });
            if list.sorted != Some(selection.sort)
                && !spill::rank(&db, selection.sort, &mut should_yield)?
            {
                return Ok(None);
            }
            let page = list.disk_page(&db, selection)?;
            let writes = db.total_changes();
            if should_yield() {
                return Ok(None);
            }
            db.commit()?;
            list.changes.0 = writes;
            list.sorted = Some(selection.sort);
            return Ok(Some(page));
        }
        // DDL is transactional. Keep the previous descriptor alive until
        // commit, including during cancellation, SQL errors and interruption.
        spill::clear(&db)?;
        let infer_directories = !selection.confirmed_only
            && (selection.dimension == Dimension::Directory || selection.directory.is_some());
        let workspace = infer_directories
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
            workspace,
            infer: infer_directories
                && query
                    .source
                    .as_deref()
                    .is_none_or(|tool| tool == Source::Codex.id()),
        };
        // A missing session with no recovery evidence cannot get a path.
        // With no eligible gaps, even a large direct-only query needs no
        // global uniqueness join. This probe runs on the same snapshot.
        if scan.infer {
            scan.infer = db
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM event_attribution INDEXED BY codex_directory_gaps
                    WHERE source='codex' AND session_key<>'' AND directory_key IS NULL)
                    OR EXISTS(SELECT 1 FROM codex_recovery)",
                )?
                .query_row([], |r| r.get(0))?;
        }
        let mut result = Analysis {
            page: selection.page,
            ..Default::default()
        };
        let mut groups = Groups::default();
        if should_yield()
            || !scan.visit(&db, &mut result, &mut groups, &mut should_yield)?
            || should_yield()
        {
            return Ok(None);
        }
        if selection.dimension == Dimension::Directory {
            result.pending_reviews = db.query_row(
                "SELECT count(*) FROM codex_review WHERE confirmed=0",
                [],
                |r| r.get(0),
            )?;
        }
        if selection.session.is_none() {
            let spilled = groups.overflow.is_some();
            if spilled {
                if !groups.finish_spill(&db, &mut result, selection.sort, &mut should_yield)? {
                    return Ok(None);
                }
            } else {
                Groups::finish(&mut result);
            }
            let mut list = CachedList {
                query: query.clone(),
                version,
                changes: (db.total_changes(), changes.1),
                selection: selection.list_key(),
                data: result,
                sorted: spilled.then_some(selection.sort),
            };
            result = if spilled {
                list.disk_page(&db, selection)?
            } else {
                list.page(selection)
            };
            if should_yield() {
                return Ok(None);
            }
            db.commit()?;
            if spilled {
                *disk = Some(list)
            } else {
                *disk = None;
                *cache = Some(list)
            }
        } else {
            result.has_next =
                selection.page.saturating_add(1).saturating_mul(PAGE_SIZE) < result.group_count;
            db.commit()?;
            *disk = None;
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
    sorted: Option<Sort>,
}

impl Selection {
    fn list_key(&self) -> Self {
        Self {
            sort: Sort::default(),
            page: 0,
            ..self.clone()
        }
    }
}

impl CachedList {
    fn page(&mut self, selection: &Selection) -> Analysis {
        let list = &mut self.data;
        let sort = selection.sort;
        if self.sorted != Some(sort) {
            list.rows.sort_unstable_by(|a, b| {
                match sort {
                    Sort::Tokens => b.totals.total.cmp(&a.totals.total),
                    Sort::Cost => b.totals.estimated_usd.cmp(&a.totals.estimated_usd),
                    Sort::Recent => b.last.cmp(&a.last),
                }
                .then_with(|| a.key.cmp(&b.key))
            });
            self.sorted = Some(sort);
        }
        let start = selection
            .page
            .saturating_mul(PAGE_SIZE)
            .min(list.group_count);
        let end = (start + PAGE_SIZE).min(list.group_count);
        let rows = list.rows[start..end].to_vec();
        self.with_rows(selection, rows)
    }

    fn with_rows(&self, selection: &Selection, rows: Vec<Entry>) -> Analysis {
        let list = &self.data;
        Analysis {
            pending_reviews: list.pending_reviews,
            matched: list.matched.clone(),
            identified: list.identified.clone(),
            direct: list.direct.clone(),
            inferred: list.inferred.clone(),
            inference_totals: list.inference_totals.clone(),
            group_count: list.group_count,
            page: selection.page,
            has_next: selection.page.saturating_add(1).saturating_mul(PAGE_SIZE) < list.group_count,
            rows,
            ..Analysis::default()
        }
    }
}

const MAX_GROUPS: usize = 12_288;
const MAX_LABEL_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct Groups {
    overflow: Option<Entry>,
    indices: HashMap<Bucket, usize>,
    bytes: usize,
    last: usize,
    lookup: String,
}

impl Groups {
    fn finish(result: &mut Analysis) {
        let rows = std::mem::take(&mut result.rows);
        for entry in &rows {
            Self::count(entry, result);
        }
        result.rows = rows;
    }

    fn entry<'a>(
        &'a mut self,
        db: &Connection,
        rows: &'a mut Vec<Entry>,
        key: Option<&str>,
        source: &str,
    ) -> rusqlite::Result<&'a mut Entry> {
        if !rows
            .get(self.last)
            .is_some_and(|row| row.key.matches(key, source))
        {
            // Interleaved sessions rarely hit the last-row shortcut. Reuse
            // the lookup string on a hit, without retaining extra groups.
            let key = Bucket::with_buffer(key, source, &mut self.lookup);
            if let Some(index) = self.indices.get(&key) {
                if let Bucket::Known(buffer) = key {
                    self.lookup = buffer;
                }
                self.last = *index;
            } else {
                let bytes = source.len()
                    + match &key {
                        Bucket::Known(value) => value.len(),
                        _ => 0,
                    };
                if rows.len() >= MAX_GROUPS
                    || self.bytes.saturating_add(bytes) > MAX_LABEL_BYTES
                    || self.overflow.is_some()
                {
                    return self.spill(db, key, source);
                }
                self.bytes += bytes;
                self.last = rows.len();
                self.indices.insert(key.clone(), self.last);
                rows.push(Entry::new(key, source));
            }
        }
        Ok(&mut rows[self.last])
    }
    fn count(entry: &Entry, result: &mut Analysis) {
        result.group_count += 1;
        merge_totals(&mut result.matched, &entry.totals);
        if matches!(entry.key, Bucket::Known(_)) {
            merge_totals(&mut result.identified, &entry.totals);
        }
    }
}

// Historical page boundary used for regression coverage.
#[cfg(test)]
const MAX_PREFIX: usize = 256 * PAGE_SIZE;

struct Scan<'a> {
    query: &'a Query,
    version: ReportVersion,
    selection: &'a Selection,
    infer: bool,
    workspace: bool,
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
    fn event_query<'a>(
        &'a self,
        bounds: &'a (i64, i64),
        ranges: &'a [(i64, i64)],
    ) -> (String, Vec<&'a dyn ToSql>) {
        let selection = self.selection;
        let details = selection.session.is_some();
        let (directory, inferred) = if self.infer {
            (
                "COALESCE(directory_key,sole_directory,hint_directory,recovered_directory)",
                "CASE WHEN sole_directory IS NOT NULL THEN 1 ELSE coalesce(hint_kind,recovered_kind,0) END",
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
        let session = if self.infer {
            "COALESCE(session_key,CASE WHEN recovered_kind=4 THEN recovered_session END)"
        } else {
            "session_key"
        };
        let column = match selection.dimension {
            _ if details => "event_key",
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
        sql.push_str(" LEFT JOIN main.event_attribution USING(source, event_key)");
        if self.workspace {
            sql.push_str(super::workspaces::JOIN);
        }
        if self.infer {
            sql.push_str(SINGLE_DIRECTORY);
            sql.push_str(EXTRA_DIRECTORIES);
            if selection.exclude_agents {
                sql.push_str(" AND hint_kind=2");
            }
            sql.push_str(super::codex_lineage::DIRECTORIES);
            if selection.exclude_agents {
                sql.push_str(" AND recovered_kind<>5");
            }
        }
        if ranges.is_empty() {
            sql.push_str(" WHERE 1");
            args = read::filter_events(&mut sql, self.query, bounds);
        } else {
            sql.push_str(" WHERE timestamp BETWEEN lo AND hi");
            read::filter_names(&mut sql, self.query, &mut args);
        }
        // Filter before sorting so a drill-down doesn't materialize other
        // directories' sessions.
        for (field, filter) in [
            (directory, &selection.directory),
            (session, &selection.session),
        ] {
            match filter {
                None => {}
                Some(Bucket::Unknown) => sql.push_str(&format!(" AND {field} IS NULL")),
                Some(Bucket::Conflict) => sql.push_str(&format!(" AND {field} = ''")),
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
        }
        (sql, args)
    }

    fn visit(
        &self,
        db: &Connection,
        result: &mut Analysis,
        groups: &mut Groups,
        should_yield: &mut impl FnMut() -> bool,
    ) -> rusqlite::Result<bool> {
        let selection = self.selection;
        let details = selection.session.is_some();
        let bounds = read::timestamp_bounds(self.query);
        let interior = interior(bounds);
        let mut ranges = Vec::new();
        if details {
            ranges = self.detail_ranges(db, bounds)?;
        } else {
            match self.hourly(db, result, groups, should_yield)? {
                hourly::Outcome::Complete(hours) if hours.is_empty() => {
                    return Ok(true);
                }
                hourly::Outcome::Complete(hours) => {
                    ranges.extend(hours.into_iter().map(super::rollups::limits));
                }
                hourly::Outcome::Cancelled => return Ok(false),
                hourly::Outcome::Events => {
                    if groups.overflow.is_some() {
                        spill::clear(db)?;
                    }
                    *groups = Groups::default();
                    *result = Analysis {
                        page: selection.page,
                        ..Default::default()
                    };
                }
            }
        }
        let (sql, args) = self.event_query(&bounds, &ranges);
        let mut statement = db.prepare_cached(&sql)?;
        let mut rows = statement.query(args.as_slice())?;
        let mut pricing = PagePricing::new(self.version.review_luna);
        let mut scanned = 0usize;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned.is_multiple_of(128) && should_yield() {
                return Ok(false);
            }
            let source = row.get_ref(1)?.as_str()?;
            let timestamp = row.get(0)?;
            if !interior.contains(&timestamp) {
                let Some(date) = read::local_date(&Local, timestamp) else {
                    continue;
                };
                if !read::in_range(self.query, date) {
                    continue;
                }
            }
            let model = row.get_ref(2)?.as_str_or_null()?;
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
            let entry = groups.entry(db, &mut result.rows, key, source)?;
            entry.include(source, timestamp, &totals);
            if let Some(method) = method {
                entry.inferred_records += 1;
                entry.inference_counts[method as usize] += 1;
            }
        }
        Ok(true)
    }
}
