//! Rescheduling an existing occurrence must not round-trip through an event form.

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;

use super::{CalendarEvent, EventEditScope, ScopedEventMutation, ical_utc, scoped_event_edit};
use crate::ical::expand_event_between;

/// Move or resize an occurrence without rebuilding the event's recurrence or losing metadata.
pub fn scoped_event_motion(
    event: &CalendarEvent,
    occurrence: i64,
    start: i64,
    end: i64,
    scope: EventEditScope,
) -> Result<ScopedEventMutation> {
    ensure!(start < end, "An event must end after it starts.");
    let mut replacement = event.clone();
    replacement.start_utc = Some(start);
    replacement.end_utc = Some(end);
    replacement.sequence = Some(event.sequence.unwrap_or(0).saturating_add(1));
    replacement.raw_ical = None;
    if event.rrule.is_none() && event.rdate.is_none() {
        return Ok(ScopedEventMutation {
            master: Some(replacement),
            ..Default::default()
        });
    }
    let master_start = event
        .start_utc
        .context("The series has no starting time.")?;
    if scope == EventEditScope::This {
        return Ok(scoped_event_edit(event, occurrence, &replacement, scope));
    }
    let zone: Tz = event
        .tz
        .as_deref()
        .and_then(|zone| zone.parse().ok())
        .unwrap_or(chrono_tz::UTC);
    let delta = start
        .checked_sub(occurrence)
        .context("The new time is out of range.")?;
    let duration = end
        .checked_sub(start)
        .context("The new duration is out of range.")?;
    if scope == EventEditScope::All || occurrence == master_start {
        let start = master_start
            .checked_add(delta)
            .context("The new series start is out of range.")?;
        replacement.start_utc = Some(start);
        replacement.end_utc = Some(
            start
                .checked_add(duration)
                .context("The new series end is out of range.")?,
        );
        replacement.rrule = event
            .rrule
            .as_deref()
            .map(|rule| shift_until(rule, delta, zone));
        replacement.rdate = move_dates(event.rdate.as_deref(), None, delta, zone);
        replacement.exdate = move_dates(event.exdate.as_deref(), None, delta, zone);
        return Ok(ScopedEventMutation {
            master: Some(replacement),
            ..Default::default()
        });
    }
    let mut split = scoped_event_edit(event, occurrence, &replacement, scope);
    // Count the underlying rule's starts, without exceptions. Using COUNT for the prefix
    // also avoids mixing wall times with UTC UNTIL when expanding a TZID-based rule.
    let prior = if event.rrule.is_some() && occurrence > master_start {
        let original_rule = CalendarEvent {
            rdate: None,
            exdate: None,
            raw_ical: None,
            ..event.clone()
        };
        expand_event_between(&original_rule, master_start, occurrence)?
            .iter()
            .filter(|instance| instance.start_utc < occurrence)
            .count()
    } else {
        0
    };
    if let Some(earlier) = split.master.as_mut() {
        earlier.sequence = replacement.sequence;
        earlier.rrule = event
            .rrule
            .as_deref()
            .and_then(|rule| count_rule(rule, prior));
        earlier.rdate = move_dates(event.rdate.as_deref(), Some((occurrence, false)), 0, zone);
        earlier.exdate = move_dates(event.exdate.as_deref(), Some((occurrence, false)), 0, zone);
    }
    if let Some(later) = split.successor.as_mut() {
        let rule = event.rrule.as_deref().and_then(|rule| {
            match rule
                .split(';')
                .find_map(|part| part.strip_prefix("COUNT=")?.parse::<usize>().ok())
            {
                Some(count) => count_rule(rule, count.saturating_sub(prior)),
                None => Some(shift_until(rule, delta, zone)),
            }
        });
        later.rrule = rule;
        later.rdate = move_dates(
            event.rdate.as_deref(),
            Some((occurrence, true)),
            delta,
            zone,
        );
        later.exdate = move_dates(
            event.exdate.as_deref(),
            Some((occurrence, true)),
            delta,
            zone,
        );
    }
    Ok(split)
}

/// Save an event as the form has it: `replacement` holds the opened occurrence. What the form does
/// not show stays, and earlier occurrences keep their days.
pub fn scoped_event_revision(
    event: &CalendarEvent,
    occurrence: i64,
    replacement: &CalendarEvent,
    scope: EventEditScope,
) -> Result<ScopedEventMutation> {
    let start = replacement.start_utc.context("The event has no start.")?;
    let end = replacement.end_utc.context("The event has no end.")?;
    let mut mutation = scoped_event_motion(event, occurrence, start, end, scope)?;
    let exception = mutation.exception.is_some();
    if let Some(edited) = edited_part(&mut mutation) {
        edited.summary.clone_from(&replacement.summary);
        edited.location.clone_from(&replacement.location);
        edited.description.clone_from(&replacement.description);
        edited.all_day = replacement.all_day;
        edited.tz.clone_from(&replacement.tz);
        edited.attendees.clone_from(&replacement.attendees);
        edited.reminders.clone_from(&replacement.reminders);
        edited
            .provider_color
            .clone_from(&replacement.provider_color);
        if !exception && replacement.rrule != event.rrule {
            edited.rrule.clone_from(&replacement.rrule);
            // Dates left out of the old rule mean nothing to the new one.
            edited.rdate = None;
            edited.exdate = None;
        }
        edited.raw_ical = None;
    }
    Ok(mutation)
}

/// The part of a mutation that carries what was typed; a split series also has an earlier half.
pub fn edited_part(mutation: &mut ScopedEventMutation) -> Option<&mut CalendarEvent> {
    mutation
        .successor
        .as_mut()
        .or(mutation.exception.as_mut())
        .or(mutation.master.as_mut())
}

fn count_rule(rule: &str, count: usize) -> Option<String> {
    (count > 0).then(|| {
        rule.split(';')
            .filter(|part| !part.starts_with("COUNT=") && !part.starts_with("UNTIL="))
            .chain(std::iter::once(&*format!("COUNT={count}")))
            .collect::<Vec<_>>()
            .join(";")
    })
}

fn shift_until(rule: &str, delta: i64, zone: Tz) -> String {
    rule.split(';')
        .map(|part| {
            part.strip_prefix("UNTIL=")
                .map(|date| format!("UNTIL={}", shift_date(date, delta, zone)))
                .unwrap_or_else(|| part.into())
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn move_dates(
    values: Option<&str>,
    cut: Option<(i64, bool)>,
    delta: i64,
    zone: Tz,
) -> Option<String> {
    let values: Vec<_> = values?
        .split(['\n', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|date| {
            cut.is_none_or(|(at, keep_later)| {
                date_at(date, zone).is_none_or(|time| (time >= at) == keep_later)
            })
        })
        .map(|date| shift_date(date, delta, zone))
        .collect();
    (!values.is_empty()).then(|| values.join("\n"))
}

fn date_at(date: &str, zone: Tz) -> Option<i64> {
    if let Some(date) = date.strip_suffix('Z') {
        return NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%S")
            .ok()
            .map(|time| time.and_utc().timestamp());
    }
    if let Ok(time) = NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%S") {
        return zone
            .from_local_datetime(&time)
            .earliest()
            .map(|time| time.timestamp());
    }
    if let Ok(day) = NaiveDate::parse_from_str(date, "%Y%m%d") {
        return zone
            .from_local_datetime(&day.and_hms_opt(0, 0, 0)?)
            .earliest()
            .map(|time| time.timestamp());
    }
    None
}

fn shift_date(date: &str, delta: i64, zone: Tz) -> String {
    if delta == 0 || date.len() == 8 {
        return date.into();
    }
    let Some(at) = date_at(date, zone).and_then(|at| at.checked_add(delta)) else {
        return date.into();
    };
    if date.ends_with('Z') {
        return ical_utc(at);
    }
    DateTime::<Utc>::from_timestamp(at, 0)
        .map(|time| {
            time.with_timezone(&zone)
                .format("%Y%m%dT%H%M%S")
                .to_string()
        })
        .unwrap_or_else(|| date.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    const START: i64 = 1_798_715_600;
    const DAY: i64 = 86400;

    fn series() -> CalendarEvent {
        CalendarEvent {
            remote_id: "series".into(),
            summary: Some("Team check-in".into()),
            sequence: Some(3),
            start_utc: Some(START),
            end_utc: Some(START + 1800),
            tz: Some("Etc/UTC".into()),
            rrule: Some("FREQ=DAILY;COUNT=5".into()),
            ..Default::default()
        }
    }

    #[test]
    fn moving_one_leaves_the_series_and_only_creates_an_override() {
        let occurrence = START + DAY;
        let moved = scoped_event_motion(
            &series(),
            occurrence,
            occurrence + 900,
            occurrence + 2700,
            EventEditScope::This,
        )
        .unwrap();
        assert!(moved.master.is_none());
        let exception = moved.exception.unwrap();
        assert_eq!(exception.start_utc, Some(occurrence + 900));
        assert_eq!(exception.recurring_event_id.as_deref(), Some("series"));
        assert_eq!(exception.original_start, Some(occurrence.to_string()));
        assert!(exception.rrule.is_none());
        let repeated_move = scoped_event_motion(
            &exception,
            occurrence + 900,
            occurrence + 1200,
            occurrence + 3000,
            EventEditScope::All,
        )
        .unwrap()
        .master
        .unwrap();
        assert_eq!(repeated_move.identity(), exception.identity());
    }

    #[test]
    fn moving_all_starts_at_the_original_anchor_and_moving_future_keeps_remaining_count() {
        let master = series();
        let occurrence = START + 2 * DAY;
        let all = scoped_event_motion(
            &master,
            occurrence,
            occurrence + 900,
            occurrence + 3600,
            EventEditScope::All,
        )
        .unwrap()
        .master
        .unwrap();
        assert_eq!(all.start_utc, Some(START + 900));
        assert_eq!(all.end_utc, Some(START + 3600));
        assert_eq!(all.rrule, master.rrule);
        let split = scoped_event_motion(
            &master,
            occurrence,
            occurrence + 900,
            occurrence + 3600,
            EventEditScope::ThisAndFuture,
        )
        .unwrap();
        let earlier = split.master.unwrap();
        let later = split.successor.unwrap();
        let count = |event| {
            expand_event_between(event, START - DAY, START + 10 * DAY)
                .unwrap()
                .len()
        };
        assert_eq!(count(&earlier), 2);
        assert_eq!(count(&later), 3);
        assert_eq!(later.rrule.as_deref(), Some("FREQ=DAILY;COUNT=3"));
    }
}
