//! The index uses a UTC envelope. The local clock decides membership.
use crate::domain::Query;
use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Timelike};

pub(in crate::store) fn in_range(query: &Query, date: NaiveDate) -> bool {
    query.start.is_none_or(|start| date >= start) && query.end.is_none_or(|end| date <= end)
}

pub(in crate::store) fn timestamp_bounds(query: &Query) -> (i64, i64) {
    const DAY_SECONDS: i64 = 86_400;
    let midnight = |date: NaiveDate| date.and_time(NaiveTime::MIN).and_utc().timestamp();
    // UTC offsets fit inside one day. Keep an envelope for the index, then check the local date.
    let earliest = query
        .start
        .map_or(i64::MIN, |date| midnight(date) - DAY_SECONDS);
    let latest = query
        .end
        .map_or(i64::MAX, |date| midnight(date) + 2 * DAY_SECONDS - 1);
    (earliest, latest)
}

// A local hour can be split across UTC hours, repeated, or skipped altogether.
// Use the same local civil time for the on-screen page and every exported row.
pub(in crate::store) fn detail_time(
    timezone: &impl TimeZone,
    timestamp: i64,
    query: &Query,
    hour: Option<u32>,
) -> Option<(NaiveDate, chrono::FixedOffset)> {
    let (local, offset) = local_clock(timezone, timestamp)?;
    (in_range(query, local.date()) && hour.is_none_or(|h| h == local.hour()))
        .then_some((local.date(), offset))
}

pub(in crate::store) fn local_date(timezone: &impl TimeZone, timestamp: i64) -> Option<NaiveDate> {
    local_date_and_offset(timezone, timestamp).map(|(day, _)| day)
}

pub(in crate::store) fn local_date_and_offset(
    timezone: &impl TimeZone,
    timestamp: i64,
) -> Option<(NaiveDate, chrono::FixedOffset)> {
    local_clock(timezone, timestamp).map(|(local, offset)| (local.date(), offset))
}

fn local_clock(
    timezone: &impl TimeZone,
    timestamp: i64,
) -> Option<(NaiveDateTime, chrono::FixedOffset)> {
    let instant = timezone.timestamp_opt(timestamp, 0).single()?;
    let offset = instant.offset().fix();
    Some((instant.naive_utc().checked_add_offset(offset)?, offset))
}
