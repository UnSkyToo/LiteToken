mod attribution;
mod hourly_totals;
mod overflow;
mod rankings;

use super::*;
use crate::store::{Store, encode_count};
use rusqlite::params;
use std::path::Path;

fn reader() -> ReportReader {
    let store = Store::open(Path::new(":memory:")).unwrap();
    ReportReader::from_connection(store.connection)
}

fn load(reader: &ReportReader, query: &Query, selection: &Selection, review: bool) -> Analysis {
    let version = read::snapshot_version(&reader.connection, review).unwrap();
    let result = reader
        .analysis(query, version, selection, || false)
        .unwrap()
        .unwrap();
    assert!(!result.stale);
    if selection.directory.is_none() && selection.session.is_none() {
        assert_eq!(result.matched, reader.report(query, review).unwrap().totals);
    }
    result
}

fn same_list(left: &Analysis, right: &Analysis) {
    assert_eq!(left.rows, right.rows);
    assert_eq!(left.matched, right.matched);
    assert_eq!(left.identified, right.identified);
    assert_eq!(left.direct, right.direct);
    assert_eq!(left.inferred, right.inferred);
    assert_eq!(left.inference_totals, right.inference_totals);
    assert_eq!(left.pending_reviews, right.pending_reviews);
    assert_eq!(left.group_count, right.group_count);
    assert_eq!((left.page, left.has_next), (right.page, right.has_next));
}
