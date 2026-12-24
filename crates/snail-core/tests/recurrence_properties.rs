//! Rules that hold for every repeating event, tried on a few dozen made-up ones (plan.md 17.8).
//! Wrong answers here are silent: a meeting is simply not on the day it should be.

use chrono::{DateTime, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use snail_core::calendar::CalendarEvent;
use snail_core::ical::expand_event_between;

const DAY: i64 = 86_400;
const ZONES: [Tz; 5] = [
    chrono_tz::UTC,
    chrono_tz::America::Chicago,
    chrono_tz::Europe::Berlin,
    chrono_tz::Australia::Lord_Howe,
    chrono_tz::Asia::Kolkata,
];

struct Random(u64);

impl Random {
    fn below(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len() as u64) as usize]
    }
}

struct Case {
    event: CalendarEvent,
    zone: Tz,
    start: i64,
    count: Option<usize>,
}

fn case(random: &mut Random) -> Case {
    let zone = ZONES[random.below(ZONES.len() as u64) as usize];
    let date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap()
        + chrono::Duration::days(random.below(700) as i64);
    // Clear of the hours clocks change in, where a wall time can be missing or double.
    let hour = 4 + random.below(19) as u32;
    let wall = date.and_hms_opt(hour, random.below(60) as u32, 0).unwrap();
    let start = zone.from_local_datetime(&wall).unwrap().timestamp();
    let mut rule = random
        .pick(&[
            "FREQ=DAILY",
            "FREQ=WEEKLY",
            "FREQ=WEEKLY;BYDAY=MO,WE,FR",
            "FREQ=MONTHLY",
            "FREQ=MONTHLY;BYDAY=2TU",
            "FREQ=MONTHLY;BYDAY=-1FR",
            "FREQ=MONTHLY;BYMONTHDAY=-1",
            "FREQ=YEARLY",
        ])
        .to_string();
    rule.push_str(&format!(";INTERVAL={}", 1 + random.below(3)));
    let count = (random.below(2) == 0).then(|| 1 + random.below(20) as usize);
    if let Some(count) = count {
        rule.push_str(&format!(";COUNT={count}"));
    }
    Case {
        event: CalendarEvent {
            remote_id: "event".into(),
            start_utc: Some(start),
            end_utc: Some(start + 1_800),
            tz: Some(zone.name().into()),
            rrule: Some(rule),
            ..Default::default()
        },
        zone,
        start,
        count,
    }
}

/// The starts in a range, asked for in one go.
fn starts(event: &CalendarEvent, from: i64, to: i64) -> Vec<i64> {
    expand_event_between(event, from, to)
        .unwrap()
        .into_iter()
        .map(|occurrence| occurrence.start_utc)
        .filter(|start| (from..to).contains(start))
        .collect()
}

#[test]
fn every_repeating_event_keeps_its_time_and_does_not_depend_on_the_range_asked_for() {
    let mut random = Random(0x5EED_CA1E);
    for _ in 0..40 {
        let case = case(&mut random);
        let label = format!(
            "{:?} from {} in {}",
            case.event.rrule, case.start, case.zone
        );
        let (from, to) = (case.start - 40 * DAY, case.start + 900 * DAY);
        let all = starts(&case.event, from, to);

        assert!(
            all.windows(2).all(|pair| pair[0] < pair[1]),
            "out of order or twice: {label}"
        );
        assert!(
            all.first().is_none_or(|first| *first >= case.start),
            "before it begins: {label}"
        );
        if let Some(count) = case.count {
            assert!(all.len() <= count, "more than its count: {label}");
        }
        let wall = |at: i64| {
            let time = DateTime::<Utc>::from_timestamp(at, 0)
                .unwrap()
                .with_timezone(&case.zone);
            (time.hour(), time.minute())
        };
        for at in &all {
            assert_eq!(wall(*at), wall(case.start), "another time of day: {label}");
        }

        // A few months at a time finds the same ones.
        let mut pieces = Vec::new();
        let mut at = from;
        while at < to {
            let next = (at + (60 + random.below(120) as i64) * DAY).min(to);
            pieces.extend(starts(&case.event, at, next));
            at = next;
        }
        assert_eq!(pieces, all, "depends on the range: {label}");
    }
}
