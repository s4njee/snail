//! Local-time month and day ranges for browsing mail by date (backlog E21.1).
//!
//! A month runs from local midnight on its 1st to local midnight on the 1st of the next month, as
//! UTC epoch seconds, half-open. Consecutive months therefore share a boundary, so no message is
//! dropped or counted twice — including across DST changes, where a month is an hour shorter or
//! longer than its days suggest. Where local midnight does not exist (a zone that springs forward
//! at 00:00), the day starts at the first local time that does.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::Tz;

/// A calendar month, 1-based like humans write it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct YearMonth {
    pub year: i32,
    pub month: u32,
}

impl YearMonth {
    pub fn new(year: i32, month: u32) -> Option<Self> {
        (1..=12).contains(&month).then_some(Self { year, month })
    }

    /// This month moved by `months` (negative goes back), carrying into years.
    pub fn add(self, months: i32) -> Self {
        let index = self.year * 12 + self.month as i32 - 1 + months;
        Self {
            year: index.div_euclid(12),
            month: index.rem_euclid(12) as u32 + 1,
        }
    }

    pub fn days(self) -> u32 {
        let next = self.add(1);
        let first = NaiveDate::from_ymd_opt(self.year, self.month, 1).expect("valid month");
        let next_first = NaiveDate::from_ymd_opt(next.year, next.month, 1).expect("valid month");
        (next_first - first).num_days() as u32
    }

    /// "March 2021".
    pub fn label(self) -> String {
        format!("{} {}", MONTH_NAMES[self.month as usize - 1], self.year)
    }

    /// "Mar".
    pub fn short_name(self) -> &'static str {
        &MONTH_NAMES[self.month as usize - 1][..3]
    }
}

pub const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The UTC epoch of the first instant of a local calendar day.
pub fn day_start(date: NaiveDate, tz: Tz) -> i64 {
    let midnight = NaiveDateTime::new(date, NaiveTime::MIN);
    // The usual case, and the earlier of two instants when midnight repeats (fall back at 00:00).
    if let Some(instant) = tz.from_local_datetime(&midnight).earliest() {
        return instant.timestamp();
    }
    // Midnight falls in a spring-forward gap: the day starts when the clocks land. Gaps are at
    // most a few hours, so a minute-by-minute walk is cheap and needs no zone rules of its own.
    let mut probe = midnight;
    for _ in 0..(24 * 60) {
        probe += chrono::Duration::minutes(1);
        if let Some(instant) = tz.from_local_datetime(&probe).earliest() {
            return instant.timestamp();
        }
    }
    // Unreachable for real zones; fall back to treating the day as UTC.
    midnight.and_utc().timestamp()
}

/// `[start, end)` of a local month, as UTC epoch seconds.
pub fn month_range(month: YearMonth, tz: Tz) -> (i64, i64) {
    let next = month.add(1);
    (
        day_start(first_of(month), tz),
        day_start(first_of(next), tz),
    )
}

/// `[start, end)` of a local day, as UTC epoch seconds.
pub fn day_range(date: NaiveDate, tz: Tz) -> (i64, i64) {
    (
        day_start(date, tz),
        day_start(date.succ_opt().unwrap_or(date), tz),
    )
}

/// The boundaries of every day in a month: `days + 1` epochs, so day `i` is `[b[i], b[i+1])`.
pub fn day_boundaries(month: YearMonth, tz: Tz) -> Vec<i64> {
    let first = first_of(month);
    (0..=month.days())
        .map(|offset| day_start(first + chrono::Duration::days(offset as i64), tz))
        .collect()
}

/// The boundaries of every month in a year: 13 epochs, so month `i` (0-based) is `[b[i], b[i+1])`.
pub fn month_boundaries(year: i32, tz: Tz) -> Vec<i64> {
    (0..=12)
        .map(|offset| day_start(first_of(YearMonth { year, month: 1 }.add(offset)), tz))
        .collect()
}

/// The local month an instant falls in.
pub fn month_of(epoch: i64, tz: Tz) -> YearMonth {
    let local = tz
        .timestamp_opt(epoch, 0)
        .earliest()
        .map(|at| at.date_naive());
    let date = local.unwrap_or_else(|| {
        chrono::DateTime::from_timestamp(epoch, 0)
            .unwrap_or_default()
            .date_naive()
    });
    YearMonth {
        year: date.year(),
        month: date.month(),
    }
}

/// The local date an instant falls on.
pub fn date_of(epoch: i64, tz: Tz) -> NaiveDate {
    tz.timestamp_opt(epoch, 0)
        .earliest()
        .map(|at| at.date_naive())
        .unwrap_or_else(|| {
            chrono::DateTime::from_timestamp(epoch, 0)
                .unwrap_or_default()
                .date_naive()
        })
}

fn first_of(month: YearMonth) -> NaiveDate {
    NaiveDate::from_ymd_opt(month.year, month.month, 1).expect("valid month")
}

/// How much of a range the local store can vouch for (E21.4). Only 30 days of mail is fetched by
/// default, so an older month is not "empty", it is not downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Everything in the range is stored locally.
    Complete,
    /// The range straddles the start of local coverage.
    Partial,
    /// The range ends before local coverage begins.
    NotDownloaded,
}

/// Where `[start, end)` sits against a store that is complete from `complete_since` onwards.
pub fn coverage(start: i64, end: i64, complete_since: i64) -> Coverage {
    if start >= complete_since {
        Coverage::Complete
    } else if end > complete_since {
        Coverage::Partial
    } else {
        Coverage::NotDownloaded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str) -> Tz {
        name.parse().unwrap()
    }

    fn ym(year: i32, month: u32) -> YearMonth {
        YearMonth::new(year, month).unwrap()
    }

    #[test]
    fn months_step_across_years_both_ways() {
        assert_eq!(ym(2021, 12).add(1), ym(2022, 1));
        assert_eq!(ym(2021, 1).add(-1), ym(2020, 12));
        assert_eq!(ym(2021, 3).add(-27), ym(2018, 12));
        assert_eq!(ym(2021, 3).add(24), ym(2023, 3));
        assert_eq!(YearMonth::new(2021, 13), None);
        assert_eq!(ym(2021, 3).label(), "March 2021");
        assert_eq!(ym(2021, 9).short_name(), "Sep");
    }

    #[test]
    fn month_lengths_include_leap_years() {
        assert_eq!(ym(2024, 2).days(), 29);
        assert_eq!(ym(2023, 2).days(), 28);
        assert_eq!(ym(2000, 2).days(), 29);
        assert_eq!(ym(1900, 2).days(), 28);
        assert_eq!(ym(2021, 12).days(), 31);
        assert_eq!(ym(2021, 4).days(), 30);
    }

    #[test]
    fn a_utc_month_is_its_days_long() {
        let (start, end) = month_range(ym(2024, 2), zone("Etc/UTC"));
        assert_eq!(start, 1_706_745_600); // 2024-02-01T00:00:00Z
        assert_eq!(end - start, 29 * 86_400);
    }

    #[test]
    fn dst_makes_months_an_hour_shorter_or_longer() {
        let new_york = zone("America/New_York");
        // DST starts 2026-03-08: March loses an hour; it ends 2026-11-01: November gains one.
        let (start, end) = month_range(ym(2026, 3), new_york);
        assert_eq!(end - start, 31 * 86_400 - 3_600);
        let (start, end) = month_range(ym(2026, 11), new_york);
        assert_eq!(end - start, 30 * 86_400 + 3_600);
        // Midnight local is 05:00 UTC in winter.
        assert_eq!(month_range(ym(2026, 1), new_york).0 % 86_400, 5 * 3_600);

        // Lord Howe Island moves its clocks by half an hour.
        let lord_howe = zone("Australia/Lord_Howe");
        let (start, end) = month_range(ym(2026, 10), lord_howe);
        assert_eq!(end - start, 31 * 86_400 - 1_800);
    }

    #[test]
    fn consecutive_months_share_their_boundary_in_every_zone() {
        // No gaps and no overlaps: the end of one month is the start of the next, so nothing is
        // dropped or counted twice.
        for name in [
            "Etc/UTC",
            "America/New_York",
            "Europe/London",
            "Australia/Lord_Howe",
            "America/Santiago",
            "Asia/Kolkata",
            "Pacific/Chatham",
        ] {
            let tz = zone(name);
            let mut month = ym(2018, 1);
            while month < ym(2031, 1) {
                let (_, end) = month_range(month, tz);
                let (next_start, _) = month_range(month.add(1), tz);
                assert_eq!(end, next_start, "{name} {month:?}");
                month = month.add(1);
            }
            let boundaries = month_boundaries(2026, tz);
            for index in 0..12 {
                assert_eq!(
                    (boundaries[index], boundaries[index + 1]),
                    month_range(ym(2026, index as u32 + 1), tz),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn a_day_without_a_midnight_starts_when_the_clocks_land() {
        // Chile sprang forward at 00:00 on 2022-09-11: 00:00–00:59 did not exist.
        let santiago = zone("America/Santiago");
        let date = NaiveDate::from_ymd_opt(2022, 9, 11).unwrap();
        let (start, end) = day_range(date, santiago);
        let local = santiago.timestamp_opt(start, 0).unwrap();
        assert_eq!(local.format("%H:%M").to_string(), "01:00");
        assert_eq!(end - start, 23 * 3_600);
        // And the day before ends exactly there.
        let (_, previous_end) = day_range(date.pred_opt().unwrap(), santiago);
        assert_eq!(previous_end, start);
    }

    #[test]
    fn day_boundaries_cover_the_month_exactly() {
        let tz = zone("Europe/London");
        let month = ym(2026, 3); // BST starts 2026-03-29
        let days = day_boundaries(month, tz);
        assert_eq!(days.len(), 32);
        assert_eq!(
            (days[0], days[31]),
            month_range(month, tz),
            "first and last boundaries are the month's"
        );
        assert_eq!(days[29] - days[28], 23 * 3_600, "the 29th is 23 hours long");
    }

    #[test]
    fn instants_map_back_to_their_local_month_and_day() {
        let new_york = zone("America/New_York");
        let (start, end) = month_range(ym(2026, 3), new_york);
        assert_eq!(month_of(start, new_york), ym(2026, 3));
        assert_eq!(month_of(end - 1, new_york), ym(2026, 3));
        assert_eq!(month_of(end, new_york), ym(2026, 4));
        // 2026-04-01T03:00Z is still March 31st in New York.
        assert_eq!(
            date_of(1_775_012_400, new_york),
            NaiveDate::from_ymd_opt(2026, 3, 31).unwrap()
        );
    }

    #[test]
    fn coverage_is_complete_partial_or_not_downloaded() {
        assert_eq!(coverage(100, 200, 50), Coverage::Complete);
        assert_eq!(coverage(100, 200, 100), Coverage::Complete);
        assert_eq!(coverage(100, 200, 150), Coverage::Partial);
        assert_eq!(coverage(100, 200, 200), Coverage::NotDownloaded);
        assert_eq!(coverage(100, 200, 900), Coverage::NotDownloaded);
    }
}
