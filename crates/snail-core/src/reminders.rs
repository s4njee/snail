//! Reminders (backlog-calendar C3): the user's to-dos, with a floating due date, an optional time
//! in a zone, a duration, a deadline and recurrence. Persistence is in `store/reminders.rs`;
//! the plain-English parser that makes them is [`crate::quickadd`].

use anyhow::Result;
use chrono::{DateTime, Datelike, Days, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// When a reminder is due. A date alone floats: "pay rent on the 1st" is the 1st wherever the
/// user is. A time keeps the zone it was set in and is shown in local time (decision 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Due {
    pub date: NaiveDate,
    /// Minutes after midnight.
    pub minute: Option<u16>,
    /// The IANA zone of `minute`; `None` is the system zone.
    pub tz: Option<String>,
}

/// The instant a wall-clock time falls on, in UTC seconds. Where the clocks go back the first of
/// the two is meant. Where they go forward past it, it is the first minute that exists that day,
/// so a repeating alert is late once rather than missed.
pub fn wall_instant(zone: chrono_tz::Tz, naive: chrono::NaiveDateTime) -> Option<i64> {
    (0..=180).find_map(|step| {
        let wall = naive.checked_add_signed(chrono::Duration::minutes(step))?;
        (wall.date() == naive.date()).then_some(())?;
        zone.from_local_datetime(&wall)
            .earliest()
            .map(|time| time.timestamp())
    })
}

impl Due {
    pub fn on(date: NaiveDate) -> Self {
        Self {
            date,
            minute: None,
            tz: None,
        }
    }

    pub fn at(date: NaiveDate, minute: u16) -> Self {
        Self {
            date,
            minute: Some(minute),
            tz: None,
        }
    }

    /// The instant a timed due falls on, in UTC seconds.
    pub fn instant(&self, local_tz: &str) -> Option<i64> {
        let minute = self.minute?;
        let zone: chrono_tz::Tz = self.tz.as_deref().unwrap_or(local_tz).parse().ok()?;
        let naive = self
            .date
            .and_hms_opt(u32::from(minute / 60), u32::from(minute % 60), 0)?;
        wall_instant(zone, naive)
    }

    /// Present a timed due date in the viewing zone. Date-only reminders never shift.
    pub fn in_zone(&self, local_tz: &str) -> Self {
        let zone = local_tz.parse::<chrono_tz::Tz>().ok();
        if let Some((at, zone)) = self
            .instant(local_tz)
            .and_then(|at| DateTime::from_timestamp(at, 0))
            .zip(zone)
        {
            let at = at.with_timezone(&zone);
            return Self {
                date: at.date_naive(),
                minute: Some((at.hour() * 60 + at.minute()) as u16),
                tz: Some(local_tz.into()),
            };
        }
        self.clone()
    }

    /// Move this occurrence to a date in the viewing zone, preserving its displayed time.
    pub fn on_view_date(&self, date: NaiveDate, local_tz: &str) -> Self {
        let mut due = self.in_zone(local_tz);
        due.date = date;
        if self.tz.is_none() {
            due.tz = None;
            return due;
        }
        // Carry the displayed time to the chosen displayed day. Then store it back in the
        // reminder's own zone so later changes of the viewing zone do not reinterpret it.
        due.in_zone(self.tz.as_deref().unwrap_or(local_tz))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Postpone {
    Tomorrow,
    Weekend,
    NextWeek,
}

impl Postpone {
    pub fn date(self, today: NaiveDate) -> Option<NaiveDate> {
        let weekday = today.weekday().num_days_from_monday();
        let days = match self {
            Self::Tomorrow => 1,
            // On Saturday or Sunday, choose the next weekend rather than a date in the past.
            Self::Weekend => {
                if weekday < 5 {
                    5 - weekday
                } else {
                    12 - weekday
                }
            }
            Self::NextWeek => 7 - weekday,
        };
        today.checked_add_days(Days::new(u64::from(days)))
    }
}

/// How a reminder repeats (C4.5): an RRULE over dates, counted from the due date, or from the day
/// it was completed ("every!").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repeat {
    pub rrule: String,
    pub from_completion: bool,
}

/// p1 is the most urgent; p4 is none.
pub const PRIORITY_NONE: u8 = 4;

/// Parse a comma-separated list of reminder alerts. Relative offsets are minutes before the
/// scheduled time (negative means after). Absolute entries are instants, not repeated rules.
pub fn parse_alerts(text: &str, today: NaiveDate, timezone: &str) -> Result<(Vec<i64>, Vec<i64>)> {
    use crate::quickadd::{Mode, parse};
    let (mut relative, mut absolute) = (Vec::new(), Vec::new());
    for entry in text
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        if let Ok(at) = DateTime::parse_from_rfc3339(entry) {
            absolute.push(at.timestamp());
            continue;
        }
        let lower = entry.to_ascii_lowercase();
        if let Some((duration, sign)) = lower
            .strip_suffix(" before")
            .map(|text| (text, 1))
            .or_else(|| lower.strip_suffix(" after").map(|text| (text, -1)))
        {
            let parsed = parse(&format!("for {duration}"), today, Mode::Reminder, &[]);
            if let Some(minutes) = parsed.duration_minutes.filter(|_| parsed.title.is_empty()) {
                relative.push(i64::from(minutes) * sign);
                continue;
            }
        }
        let parsed = parse(entry, today, Mode::Reminder, &[]);
        if let (Some(date), Some(minute)) = (parsed.date, parsed.minute)
            && parsed.title.is_empty()
            && let Some(at) = Due::at(date, minute).instant(timezone)
        {
            absolute.push(at);
        } else {
            anyhow::bail!("Could not read alert “{entry}”. Use 10m before or a date and time.");
        }
    }
    relative.sort_unstable();
    relative.dedup();
    absolute.sort_unstable();
    absolute.dedup();
    Ok((relative, absolute))
}

/// The next due date of a repeating reminder after one is completed on `completed_on`: the
/// first occurrence of the rule after the current due date, or after the completion day for
/// "every!". Returns `None` when the rule has ended.
pub fn next_due_date(
    repeat: &Repeat,
    current: NaiveDate,
    completed_on: NaiveDate,
) -> Result<Option<NaiveDate>> {
    advance_repeat(repeat, current, current, completed_on, 1)
}

/// Preserve the original DTSTART and COUNT when an occurrence is completed or postponed.
/// `scheduled` is the occurrence's unmodified date and `completed_count` includes this completion.
pub fn advance_repeat(
    repeat: &Repeat,
    anchor: NaiveDate,
    scheduled: NaiveDate,
    completed_on: NaiveDate,
    completed_count: u32,
) -> Result<Option<NaiveDate>> {
    let mut rule = repeat.rrule.clone();
    let (anchor, after) = if repeat.from_completion {
        if let Some(count) = rule
            .split(';')
            .find_map(|part| part.strip_prefix("COUNT="))
            .and_then(|count| count.parse::<u32>().ok())
        {
            if completed_count >= count {
                return Ok(None);
            }
            // Include the new DTSTART when counting occurrences of the restarted rule.
            let replacement = format!("COUNT={}", count - completed_count + 1);
            rule = rule
                .split(';')
                .map(|part| {
                    if part.starts_with("COUNT=") {
                        replacement.as_str()
                    } else {
                        part
                    }
                })
                .collect::<Vec<_>>()
                .join(";");
        }
        (completed_on, completed_on)
    } else {
        (anchor, scheduled)
    };
    first_after(&rule, anchor, after)
}

fn first_after(rule: &str, anchor: NaiveDate, after: NaiveDate) -> Result<Option<NaiveDate>> {
    let midnight = |date: NaiveDate| {
        Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).expect("midnight exists"))
            .timestamp()
    };
    let event = crate::calendar::CalendarEvent {
        remote_id: "reminder".into(),
        start_utc: Some(midnight(anchor)),
        end_utc: Some(midnight(anchor) + 86_400),
        all_day: true,
        rrule: Some(rule.into()),
        ..Default::default()
    };
    let start = midnight(after) + 86_400;
    // Nearly every rule comes round within two months, and quick add asks at each keystroke.
    // Nine years is far enough for "every 4 years" (29 February) and then some.
    for days in [62, 9 * 366] {
        let occurrences =
            crate::ical::expand_event_between(&event, start, midnight(after) + days * 86_400)?;
        let first = occurrences
            .into_iter()
            .filter_map(|occurrence| {
                chrono::DateTime::<Utc>::from_timestamp(occurrence.start_utc, 0)
                    .map(|time| time.date_naive())
            })
            .find(|date| *date > after);
        if first.is_some() {
            return Ok(first);
        }
    }
    Ok(None)
}

/// The first date on or after `from` that the rule produces: where a new repeating reminder
/// starts when it was given no date ("every monday" typed on a Wednesday is next Monday).
pub fn first_due_date(rrule: &str, from: NaiveDate) -> Result<Option<NaiveDate>> {
    // "every 2 weeks" names no day, so it starts on the day it was typed.
    if !rrule.contains("BY") {
        return Ok(Some(from));
    }
    // The first date is the next day the rule names, ignoring its interval: "every 2 weeks on
    // mon" typed on a Friday starts on Monday, and the fortnights count from there.
    let rule = rrule
        .split(';')
        // COUNT applies after the first matching date is chosen. A synthetic seed on the day
        // before capture must not consume the only occurrence of a COUNT=1 reminder.
        .filter(|part| !part.starts_with("INTERVAL=") && !part.starts_with("COUNT="))
        .collect::<Vec<_>>()
        .join(";");
    let day_before = from.pred_opt().unwrap_or(from);
    first_after(&rule, day_before, day_before)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn completing_moves_the_due_date_by_the_rule() {
        let monthly = Repeat {
            rrule: "FREQ=MONTHLY;BYMONTHDAY=1".into(),
            from_completion: false,
        };
        assert_eq!(
            next_due_date(&monthly, date(2026, 12, 1), date(2026, 12, 3)).unwrap(),
            Some(date(2027, 1, 1))
        );
        let weekdays = Repeat {
            rrule: "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR".into(),
            from_completion: false,
        };
        // Friday 4 December 2026 → Monday 7 December.
        assert_eq!(
            next_due_date(&weekdays, date(2026, 12, 4), date(2026, 12, 4)).unwrap(),
            Some(date(2026, 12, 7))
        );
    }

    #[test]
    fn rare_rules_still_find_their_next_date() {
        assert_eq!(
            first_due_date("FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=29", date(2026, 12, 24)).unwrap(),
            Some(date(2028, 2, 29))
        );
        // Both sides of the first, shorter look ahead.
        for due in [date(2027, 2, 23), date(2027, 2, 24), date(2027, 2, 25)] {
            let rule = format!("FREQ=YEARLY;BYMONTH=2;BYMONTHDAY={}", due.day());
            assert_eq!(
                first_due_date(&rule, date(2026, 12, 24)).unwrap(),
                Some(due)
            );
        }
    }

    #[test]
    fn every_bang_counts_from_completion() {
        let water = Repeat {
            rrule: "FREQ=DAILY;INTERVAL=3".into(),
            from_completion: true,
        };
        // Due last Friday, done on Monday 7 December: next is Thursday 10 December.
        assert_eq!(
            next_due_date(&water, date(2026, 12, 4), date(2026, 12, 7)).unwrap(),
            Some(date(2026, 12, 10))
        );
    }

    #[test]
    fn a_finished_rule_has_no_next_date() {
        let twice = Repeat {
            rrule: "FREQ=DAILY;COUNT=2".into(),
            from_completion: false,
        };
        assert_eq!(
            next_due_date(&twice, date(2026, 12, 5), date(2026, 12, 5)).unwrap(),
            Some(date(2026, 12, 6))
        );
        let until = Repeat {
            rrule: "FREQ=DAILY;UNTIL=20261205".into(),
            from_completion: false,
        };
        assert_eq!(
            next_due_date(&until, date(2026, 12, 5), date(2026, 12, 5)).unwrap(),
            None
        );
    }

    #[test]
    fn the_first_date_is_the_next_one_the_rule_makes() {
        // Wednesday 2 December 2026; "every monday" starts on the 7th.
        assert_eq!(
            first_due_date("FREQ=WEEKLY;BYDAY=MO", date(2026, 12, 2)).unwrap(),
            Some(date(2026, 12, 7))
        );
        // "every 1st" typed on the 1st starts that day.
        assert_eq!(
            first_due_date("FREQ=MONTHLY;BYMONTHDAY=1", date(2026, 12, 1)).unwrap(),
            Some(date(2026, 12, 1))
        );
        assert_eq!(
            first_due_date("FREQ=WEEKLY;INTERVAL=2", date(2026, 12, 2)).unwrap(),
            Some(date(2026, 12, 2))
        );
    }

    #[test]
    fn a_timed_due_is_an_instant_in_its_zone() {
        let due = Due {
            date: date(2026, 12, 1),
            minute: Some(9 * 60),
            tz: Some("Europe/London".into()),
        };
        assert_eq!(due.instant("America/New_York"), Some(1_796_115_600));
        assert_eq!(Due::on(date(2026, 12, 1)).instant("UTC"), None);
    }

    #[test]
    fn alerts_parse_relative_and_explicit_instants_without_switching_zones() {
        let today = date(2026, 12, 4);
        let (offsets, instants) = parse_alerts(
            "10m before, 1h before, 5m after, 2026-12-04T16:30:00Z, tomorrow 9am",
            today,
            "America/Chicago",
        )
        .unwrap();
        assert_eq!(offsets, [-5, 10, 60]);
        assert_eq!(
            instants,
            [
                DateTime::parse_from_rfc3339("2026-12-04T16:30:00Z")
                    .unwrap()
                    .timestamp(),
                DateTime::parse_from_rfc3339("2026-12-05T15:00:00Z")
                    .unwrap()
                    .timestamp(),
            ]
        );
    }
}
