//! Export the displayed query from one read-only WAL snapshot.
use crate::i18n::t;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufWriter, Write},
    path::Path,
};

use chrono::{FixedOffset, Local, NaiveDate, NaiveTime, TimeZone};
use rusqlite::Connection;
use tempfile::NamedTempFile;

use super::{ReportReader, read};
use crate::{
    domain::{PriceBasis, Query, ReportVersion, Totals, UsageOptions},
    pricing::UNITS_PER_USD,
    reporting::merge_totals,
};

#[cfg(test)]
mod tests;

/// None exports daily totals. Some exports every matching detail, optionally
/// restricted to unpriced records. Returns data rows, excluding the header.
pub fn csv(
    live_db: &Path,
    destination: &Path,
    query: &Query,
    expected: ReportVersion,
    unpriced_only: Option<bool>,
) -> Result<u64, String> {
    csv_with_options(
        live_db,
        destination,
        query,
        expected,
        unpriced_only.map(|unpriced_only| UsageOptions {
            unpriced_only,
            ..Default::default()
        }),
    )
}

pub(crate) fn csv_with_options(
    live_db: &Path,
    destination: &Path,
    query: &Query,
    expected: ReportVersion,
    options: Option<UsageOptions>,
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
        Ok(_) => return Err(t::export_exists().into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(t::export_write_error().into()),
    }
    let reader = ReportReader::open(live_db).map_err(|_| t::export_read_error())?;
    let tx = reader
        .connection
        .unchecked_transaction()
        .map_err(|_| t::export_read_error())?;
    check_version(&tx, expected)?;
    let directory = destination.parent().ok_or(t::export_write_error())?;
    let mut file = NamedTempFile::new_in(directory).map_err(|_| t::export_write_error())?;
    let count = {
        let mut writer = BufWriter::new(file.as_file_mut());
        let count = stream(
            &tx,
            query,
            expected.review_luna,
            options,
            &Local,
            &mut writer,
        )?;
        writer.flush().map_err(|_| t::export_write_error())?;
        count
    };
    tx.commit().map_err(|_| t::export_read_error())?;
    file.as_file()
        .sync_all()
        .map_err(|_| t::export_write_error())?;
    publish(file, live_db, destination, expected)?;
    Ok(count)
}

fn publish(
    file: NamedTempFile,
    live_db: &Path,
    destination: &Path,
    expected: ReportVersion,
) -> Result<(), String> {
    // Reopen by path after releasing the pinned snapshot. This also catches
    // database replacement, which the original connection might never see.
    let latest = ReportReader::open(live_db).map_err(|_| t::export_read_error())?;
    check_version(&latest.connection, expected)?;
    file.persist_noclobber(destination)
        .map_err(|e| match e.error.kind() {
            io::ErrorKind::AlreadyExists => t::export_exists(),
            _ => t::export_write_error(),
        })?;
    Ok(())
}

fn check_version(db: &Connection, expected: ReportVersion) -> Result<(), String> {
    if read::snapshot_version(db, expected.review_luna).map_err(|_| t::export_read_error())?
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
    options: Option<UsageOptions>,
    timezone: &impl TimeZone,
    writer: &mut impl Write,
) -> Result<u64, String> {
    let mut output = Csv::new(writer, query).map_err(|_| t::export_write_error())?;
    let mut days = BTreeMap::<NaiveDate, Groups>::new();
    let details = options.is_some();
    let options = options.unwrap_or_default();
    // Stream raw events for both modes. Hourly projections omit extended
    // writes and cannot identify the exact offset of each event.
    let mut sql = format!(
        "SELECT {} FROM usage_events INDEXED BY usage_by_timestamp WHERE 1",
        read::EVENT_COLUMNS
    );
    let bounds = read::timestamp_bounds(query);
    let args = read::filter_events(&mut sql, query, &bounds);
    sql.push_str(" ORDER BY timestamp DESC, source DESC, event_key DESC");
    let mut statement = db.prepare(&sql).map_err(|_| t::export_read_error())?;
    let mut rows = statement
        .query(args.as_slice())
        .map_err(|_| t::export_read_error())?;
    while let Some(row) = rows.next().map_err(|_| t::export_read_error())? {
        let timestamp = row.get(0).map_err(|_| t::export_read_error())?;
        let Some((date, offset)) =
            read::detail_time(timezone, timestamp, query, options.local_hour)
        else {
            continue;
        };
        let (source, model) = event_names(row).map_err(|_| t::export_read_error())?;
        let (mut totals, tokens, price) = read::event_usage(row, source, model, review_luna)
            .map_err(|_| t::export_read_error())?;
        // Native pricing may treat an omitted read as free of cache hits.
        // Keep the observed field separate from that pricing convention.
        totals.cache_read = tokens.cache_read;
        if options.unpriced_only && price.amount.is_ok() {
            continue;
        }
        let model = model.unwrap_or_default();
        if details {
            let mut entry = Entry::default();
            entry.add(&totals, tokens.cache_write_extended, price.basis, offset);
            let time = offset
                .timestamp_opt(timestamp, 0)
                .single()
                .ok_or(t::export_read_error())?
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
                .add(&totals, tokens.cache_write_extended, price.basis, offset);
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
        basis: PriceBasis,
        offset: FixedOffset,
    ) {
        merge_totals(&mut self.totals, item);
        self.offsets.insert(offset.local_minus_utc());
        if let Some(value) = extended {
            let sum = self.extended.unwrap_or_default().checked_add(value);
            self.totals.incomplete |= sum.is_none();
            self.extended = Some(sum.unwrap_or(u64::MAX));
        }
        if let Some(amount) = item.estimated_usd {
            let subtotal = match basis {
                PriceBasis::Recorded => &mut self.recorded,
                PriceBasis::Reference => &mut self.reference,
                PriceBasis::ReviewZero => &mut self.review_zero,
                PriceBasis::ReviewLuna => &mut self.review_luna,
            };
            *subtotal = Some(subtotal.unwrap_or_default().saturating_add(amount));
        }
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
        let missing = &t.unpriced;
        write!(
            w,
            ",{},{},{},{},{},{},{}",
            t.records.saturating_sub(t.priced_records),
            missing.unknown_model,
            missing.missing_counts,
            missing.invalid_counts,
            missing.missing_rate,
            u8::from(t.incomplete),
            u8::from(t.priced_records < t.records || t.estimated_usd.is_none())
        )?;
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
