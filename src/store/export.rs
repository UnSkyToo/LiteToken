//! Export the displayed query from one read-only WAL snapshot.
use crate::i18n::t;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufWriter, Write},
    path::Path,
    time::{Duration, Instant},
};

use chrono::{FixedOffset, Local, NaiveDate, NaiveTime, TimeZone};
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, TransactionState};
use tempfile::NamedTempFile;

use super::{ReportReader, read};
use crate::{
    domain::{ExportKind, PriceBasis, Query, ReportVersion, Totals, UsagePrice, ZeroReason},
    pricing::UNITS_PER_USD,
    reporting::merge_totals,
};

#[cfg(test)]
mod tests;

/// Both exports cover complete local dates, independently of page sorting or drill-down hours.
pub fn csv(
    live_db: &Path,
    destination: &Path,
    query: &Query,
    expected: ReportVersion,
    kind: ExportKind,
) -> Result<u64, String> {
    csv_with_publish_guard(live_db, destination, query, expected, kind, || Ok(()))
}

/// Reacquire the policy guard on each publication attempt, never while staging.
pub(crate) fn csv_with_publish_guard<G>(
    live_db: &Path,
    destination: &Path,
    query: &Query,
    expected: ReportVersion,
    kind: ExportKind,
    guard: impl FnMut() -> Result<G, String>,
) -> Result<u64, String> {
    if !destination
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
        || destination
            .file_name()
            .is_none_or(|name| name.to_string_lossy().contains(':'))
    {
        return Err(t::extension("csv"));
    }
    // Avoid an expensive scan for a known collision. persist_noclobber also
    // guards against a file created while the query is running.
    match destination.symlink_metadata() {
        Ok(_) => return Err(t::exists(destination.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(t::export_write_error().into()),
    }
    let reader = ReportReader::open(live_db).map_err(|_| t::database_error())?;
    let tx = reader
        .connection
        .unchecked_transaction()
        .map_err(|_| t::database_error())?;
    check_version(&tx, expected)?;
    let directory = destination.parent().ok_or(t::export_write_error())?;
    let mut file = NamedTempFile::new_in(directory).map_err(|_| t::export_write_error())?;
    let count = {
        let mut writer = BufWriter::new(file.as_file_mut());
        let count = stream(&tx, query, expected.review_luna, kind, &Local, &mut writer)?;
        writer.flush().map_err(|_| t::export_write_error())?;
        count
    };
    tx.commit().map_err(|_| t::database_error())?;
    file.as_file()
        .sync_all()
        .map_err(|_| t::export_write_error())?;
    publish(file, live_db, destination, expected, guard)?;
    Ok(count)
}

fn publish<G>(
    file: NamedTempFile,
    live_db: &Path,
    destination: &Path,
    expected: ReportVersion,
    guard: impl FnMut() -> Result<G, String>,
) -> Result<(), String> {
    // Reopen by path after releasing the pinned snapshot. This also catches
    // database replacement, which the original connection might never see.
    let latest = ReportReader::open(live_db).map_err(|_| t::database_error())?;
    check_version(&latest.connection, expected)?;
    let published = publish_current(live_db, expected, guard, || {
        file.persist_noclobber(destination)
    })?;
    published.map_err(|e| match e.error.kind() {
        // Some Windows path errors mask a collision. Never retry with overwrite.
        kind if kind == io::ErrorKind::AlreadyExists || destination.symlink_metadata().is_ok() => {
            t::exists(destination.display())
        }
        _ => t::export_write_error().to_owned(),
    })?;
    Ok(())
}

fn publish_current<G, T>(
    live_db: &Path,
    expected: ReportVersion,
    mut guard: impl FnMut() -> Result<G, String>,
    persist: impl FnOnce() -> T,
) -> Result<T, String> {
    // Open outside the policy lock. Never create a missing database or run
    // writer initialization. Check pricing before reporting reservation errors.
    let mut connection = Connection::open_with_flags(
        live_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    );
    let mut policy = guard()?;
    let db = connection.as_mut().map_err(|_| t::database_error())?;
    db.busy_timeout(Duration::ZERO)
        .map_err(|_| t::database_error())?;

    // SQLite can silently open read-only and accept BEGIN IMMEDIATE as a
    // read transaction. On Windows deny writes and replacement in that case.
    #[cfg(windows)]
    if db.is_readonly("main").map_err(|_| t::database_error())? {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let _file = std::fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(live_db)
            .map_err(|_| t::database_error())?;
        check_version(db, expected)?;
        return Ok(persist());
    }

    // Briefly yield to a batch already in flight. Never wait for a writer
    // with the pricing lock held, or wait for pricing inside a transaction.
    let deadline = Instant::now() + Duration::from_millis(200);
    let tx = loop {
        match db.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => break tx,
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                drop(policy);
                std::thread::sleep(Duration::from_millis(5));
                policy = guard()?;
            }
            Err(_) => return Err(t::database_error().into()),
        }
    };
    if tx.transaction_state(Some("main")) != Ok(TransactionState::Write) {
        return Err(t::database_error().into());
    }
    // No data changes. Drop rolls back the empty reservation after the rename.
    check_version(&tx, expected)?;
    Ok(persist())
}

fn check_version(db: &Connection, expected: ReportVersion) -> Result<(), String> {
    if read::snapshot_version(db, expected.review_luna).map_err(|_| t::database_error())?
        != expected
    {
        return Err(t::export_stale().into());
    }
    Ok(())
}

fn event_names<'a>(row: &'a rusqlite::Row<'_>) -> rusqlite::Result<(&'a str, Option<&'a str>)> {
    Ok((row.get_ref(1)?.as_str()?, row.get_ref(2)?.as_str_or_null()?))
}

fn stream(
    db: &Connection,
    query: &Query,
    review_luna: bool,
    kind: ExportKind,
    timezone: &impl TimeZone,
    writer: &mut impl Write,
) -> Result<u64, String> {
    let mut output = Csv::new(writer, query).map_err(|_| t::export_write_error())?;
    let mut days = BTreeMap::<NaiveDate, Groups>::new();
    // Stream raw events for both modes. Hourly projections omit extended
    // writes and cannot identify the exact offset of each event.
    let mut sql = format!(
        "SELECT {} FROM usage_events INDEXED BY usage_by_timestamp WHERE 1",
        read::EVENT_COLUMNS
    );
    let bounds = read::timestamp_bounds(query);
    let args = read::filter_events(&mut sql, query, &bounds);
    sql.push_str(" ORDER BY timestamp DESC, source DESC, event_key DESC");
    let mut statement = db.prepare(&sql).map_err(|_| t::database_error())?;
    let mut rows = statement
        .query(args.as_slice())
        .map_err(|_| t::database_error())?;
    while let Some(row) = rows.next().map_err(|_| t::database_error())? {
        let timestamp = row.get(0).map_err(|_| t::database_error())?;
        let Some((date, offset)) = read::detail_time(timezone, timestamp, query, None) else {
            continue;
        };
        let (source, model) = event_names(row).map_err(|_| t::database_error())?;
        let (totals, extended, price) =
            read::event_usage(row, source, model, review_luna).map_err(|_| t::database_error())?;
        let model = model.unwrap_or_default();
        if kind == ExportKind::Details {
            let mut entry = Entry::default();
            entry.add(&totals, extended, price, offset);
            let time = offset
                .timestamp_opt(timestamp, 0)
                .single()
                .ok_or(t::database_error())?
                .time();
            output
                .row(date, Some(time), source, model, &entry)
                .map_err(|_| t::export_write_error())?;
        } else {
            // UTC offsets are strictly less than 24 hours. A local day D can
            // receive no more events once the scan passes UTC midnight D-1,
            // even across a clock rollback. Retain at most three dates.
            while let Some((&latest, _)) = days.last_key_value() {
                if timestamp >= latest.and_time(NaiveTime::MIN).and_utc().timestamp() - 86_400 {
                    break;
                }
                let (day, groups) = days.pop_last().unwrap();
                output
                    .groups(day, groups)
                    .map_err(|_| t::export_write_error())?;
            }
            days.entry(date)
                .or_default()
                .entry((source.to_owned(), model.to_owned()))
                .or_default()
                .add(&totals, extended, price, offset);
        }
    }
    for (day, groups) in days.into_iter().rev() {
        output
            .groups(day, groups)
            .map_err(|_| t::export_write_error())?;
    }
    Ok(output.count)
}

type Groups = BTreeMap<(String, String), Entry>;

#[derive(Default)]
struct Entry {
    totals: Totals,
    extended: Option<u64>,
    offsets: BTreeSet<i32>,
    recorded: Option<u128>,
    reference: Option<u128>,
    review_zero: Option<u128>,
    review_luna: Option<u128>,
}

impl Entry {
    fn add(
        &mut self,
        item: &Totals,
        extended: Option<u64>,
        price: UsagePrice,
        offset: FixedOffset,
    ) {
        merge_totals(&mut self.totals, item);
        self.offsets.insert(offset.local_minus_utc());
        if let Some(value) = extended {
            let sum = self.extended.unwrap_or_default().checked_add(value);
            self.totals.incomplete |= sum.is_none();
            self.extended = Some(sum.unwrap_or(u64::MAX));
        }
        // An unavailable quote contributes zero to the total but has no
        // price subtotal. A recorded free event retains an explicit zero.
        if price.zero_reason() == Some(ZeroReason::EstimateFailed) {
            return;
        }
        let subtotal = match price.basis {
            PriceBasis::Recorded => &mut self.recorded,
            PriceBasis::Reference => &mut self.reference,
            PriceBasis::ReviewZero => &mut self.review_zero,
            PriceBasis::ReviewLuna => &mut self.review_luna,
        };
        *subtotal = Some(subtotal.unwrap_or_default().saturating_add(price.amount));
    }
}

struct Csv<'a, W> {
    writer: &'a mut W,
    range: String,
    count: u64,
}

impl<'a, W: Write> Csv<'a, W> {
    fn new(writer: &'a mut W, query: &Query) -> io::Result<Self> {
        write!(writer, "\u{feff}{}\r\n", t::csv_header())?;
        let bound =
            |day: Option<NaiveDate>| day.map_or_else(|| t::unbounded().into(), |d| d.to_string());
        let range = format!("{},{}", bound(query.start), bound(query.end));
        Ok(Self {
            writer,
            range,
            count: 0,
        })
    }

    fn groups(&mut self, day: NaiveDate, groups: Groups) -> io::Result<()> {
        for ((source, model), entry) in groups {
            self.row(day, None, &source, &model, &entry)?;
        }
        Ok(())
    }

    fn row(
        &mut self,
        day: NaiveDate,
        time: Option<NaiveTime>,
        source: &str,
        model: &str,
        entry: &Entry,
    ) -> io::Result<()> {
        let t = &entry.totals;
        let kind = if time.is_some() {
            t::details()
        } else {
            t::local_summary()
        };
        let zone = entry
            .offsets
            .iter()
            .map(|&s| format!("UTC{}", FixedOffset::east_opt(s).unwrap()))
            .collect::<Vec<_>>()
            .join("/");
        let w = &mut self.writer;
        write!(
            w,
            "{},{kind},{day},{},{zone},{},{},{}",
            self.range,
            time.map(|t| t.to_string()).unwrap_or_default(),
            text(source),
            text(model),
            t.records
        )?;
        for count in [
            t.input,
            t.fresh_input,
            t.output,
            t.total,
            t.cache_read,
            t.cache_write,
            entry.extended,
        ] {
            write!(w, ",")?;
            if let Some(value) = count {
                write!(w, "{value}")?;
            }
        }
        for cost in [
            t.estimated_usd,
            entry.recorded,
            entry.reference,
            entry.review_zero,
            entry.review_luna,
        ] {
            write!(w, ",")?;
            if let Some(value) = cost {
                write!(w, "{}.{:012}", value / UNITS_PER_USD, value % UNITS_PER_USD)?;
            }
        }
        write!(w, ",{}", u8::from(t.incomplete))?;
        let sample = t.cache_sample;
        if sample.records == 0 {
            write!(w, ",,,0\r\n")?;
        } else {
            write!(
                w,
                ",{},{},{}\r\n",
                sample.input, sample.read, sample.records
            )?;
        }
        self.count += 1;
        Ok(())
    }
}

// Quoting alone cannot prevent spreadsheet applications evaluating formulas.
fn text(value: &str) -> String {
    let trimmed =
        value.trim_start_matches(|c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}');
    let protect = value.starts_with(['\t', '\r', '\n'])
        || trimmed.starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠']);
    let prefix = if protect { "'" } else { "" };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}
