use super::*;

fn date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

#[test]
fn daily_buckets_sum_tokens_and_known_costs_across_date_boundaries() {
    let day = |date, total, cost| Period {
        date,
        totals: Totals {
            total: Some(total),
            estimated_usd: cost,
            records: 1,
            ..Totals::default()
        },
    };
    let daily = [
        day(date(2026, 1, 30), 100, Some(20)),
        day(date(2026, 2, 1), 250, Some(30)),
        day(date(2026, 2, 7), 700, None),
        day(date(2026, 2, 8), 9, Some(4)),
        day(date(2026, 2, 9), 11, None),
    ];
    let buckets = daily_buckets(&daily, 4);
    assert_eq!(buckets.len(), 4);
    let first = buckets[0].as_ref().unwrap();
    assert_eq!(
        (first.start, first.end),
        (date(2026, 1, 30), date(2026, 2, 1))
    );
    assert_eq!(first.totals.total, Some(350));
    assert_eq!(first.totals.estimated_usd, Some(50));
    assert!(buckets[1].is_none());
    let unpaid = buckets[2].as_ref().unwrap();
    assert_eq!(
        (unpaid.start, unpaid.end),
        (date(2026, 2, 5), date(2026, 2, 7))
    );
    assert_eq!(unpaid.totals.estimated_usd, None);
    let last = buckets[3].as_ref().unwrap();
    assert_eq!((last.start, last.end), (date(2026, 2, 8), date(2026, 2, 9)));
    assert_eq!(last.totals.total, Some(20));
    assert_eq!(last.totals.estimated_usd, Some(4));

    let all = daily_buckets(&daily, 1).pop().flatten().unwrap();
    assert_eq!(all.totals.total, Some(1_070));
    assert_eq!(all.totals.estimated_usd, Some(54));
    assert_eq!(daily_buckets(&daily[..1], 60).len(), 1);
    assert!(daily_buckets(&[], 60).is_empty());
}

#[test]
fn short_trends_keep_natural_periods_inside_the_date_filter() {
    let lower = date(2026, 12, 30);
    let upper = date(2027, 1, 5);
    let points = [date(2026, 12, 31), date(2027, 1, 1), date(2027, 1, 4)].map(|date| Period {
        date,
        totals: Totals {
            total: Some(1),
            ..Totals::default()
        },
    });
    let bounds = (Some(lower), Some(upper));
    let days = period_buckets(&points, GroupBy::Day, bounds, 58);
    assert_eq!(days.len(), 7);
    assert!(days[0].is_none());
    assert_eq!(days[1].as_ref().unwrap().start, date(2026, 12, 31));
    assert_eq!(days[1].as_ref().unwrap().end, date(2026, 12, 31));
    for (group, expected) in [
        (
            GroupBy::Week,
            [(lower, date(2027, 1, 3), 2), (date(2027, 1, 4), upper, 1)],
        ),
        (
            GroupBy::Month,
            [(lower, date(2026, 12, 31), 1), (date(2027, 1, 1), upper, 2)],
        ),
    ] {
        let buckets = period_buckets(&points, group, bounds, 58);
        let ranges: Vec<_> = buckets
            .iter()
            .flatten()
            .map(|bucket| (bucket.start, bucket.end, bucket.totals.total.unwrap()))
            .collect();
        assert_eq!(ranges, expected, "{group:?}");
    }
}
