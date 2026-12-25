//! A day worth looking at (backlog-calendar C8.5): local calendars, projects, repeating
//! reminders and a full schedule, so a screenshot of the Timeline needs no account.

use anyhow::{Context as _, Result};
use chrono::{Days, NaiveDate};
use chrono_tz::Tz;

use crate::calendar::{CalendarEvent, CalendarReminder};
use crate::reminders::{Due, Repeat, wall_instant};
use crate::store::{NewReminder, Store};

/// (calendar, title, place, days from today, start, minutes, rule)
type Event = (
    usize,
    &'static str,
    &'static str,
    u64,
    u16,
    i64,
    Option<&'static str>,
);

const EVENTS: &[Event] = &[
    (0, "Stand-up", "", 0, 9 * 60 + 15, 15, Some("FREQ=DAILY")),
    (0, "Design review", "Room 4", 0, 10 * 60, 60, None),
    (0, "Interview: Priya", "Room 2", 0, 10 * 60 + 30, 60, None),
    (0, "Plan the release", "", 0, 14 * 60, 90, None),
    (0, "One to one", "", 1, 11 * 60, 30, Some("FREQ=WEEKLY")),
    (
        1,
        "Lunch with Maya",
        "Corner Café",
        0,
        12 * 60 + 30,
        60,
        None,
    ),
    (1, "Swimming", "Pool", 0, 18 * 60, 45, Some("FREQ=WEEKLY")),
    (1, "Dinner", "", 2, 19 * 60, 120, None),
];

/// (project, title, days from today, time, minutes, priority, rule, counted from completion)
type Item = (
    Option<usize>,
    &'static str,
    i64,
    Option<u16>,
    Option<u32>,
    u8,
    Option<&'static str>,
    bool,
);

const ITEMS: &[Item] = &[
    (
        Some(0),
        "Send the agenda",
        0,
        Some(9 * 60),
        None,
        1,
        None,
        false,
    ),
    (
        Some(0),
        "Draft the Q1 plan",
        0,
        Some(16 * 60),
        Some(60),
        2,
        None,
        false,
    ),
    (
        Some(0),
        "Weekly report",
        0,
        Some(17 * 60),
        None,
        2,
        Some("FREQ=WEEKLY"),
        false,
    ),
    (Some(0), "Answer the survey", -2, None, None, 3, None, false),
    (
        Some(1),
        "Water the plants",
        0,
        None,
        None,
        4,
        Some("FREQ=DAILY;INTERVAL=3"),
        true,
    ),
    (
        Some(1),
        "Pay the rent",
        3,
        None,
        None,
        1,
        Some("FREQ=MONTHLY"),
        false,
    ),
    (Some(1), "Fix the tap", 1, None, None, 4, None, false),
    (
        Some(2),
        "Book the train",
        5,
        Some(12 * 60),
        None,
        2,
        None,
        false,
    ),
    (
        None,
        "Call the dentist",
        0,
        Some(11 * 60 + 30),
        None,
        3,
        None,
        false,
    ),
];

pub(super) struct Added {
    pub events: usize,
    pub reminders: usize,
}

/// Add the day to `store`. The same day and zone always make the same rows.
pub(super) fn add(store: &Store, today: NaiveDate, zone: Tz) -> Result<Added> {
    let midnight = wall_instant(zone, today.and_hms_opt(0, 0, 0).context("midnight")?)
        .context("the day has no start")?;
    let calendars = [
        store.create_local_calendar("Work", Some(0), midnight)?,
        store.create_local_calendar("Personal", Some(1), midnight)?,
    ];
    let mut events = Vec::new();
    for (index, (calendar, title, place, days, start, minutes, rule)) in EVENTS.iter().enumerate() {
        let date = today.checked_add_days(Days::new(*days)).context("date")?;
        let start = Due::at(date, *start)
            .instant(zone.name())
            .context("the event has no start")?;
        events.push((
            *calendar,
            CalendarEvent {
                remote_id: format!("fixture-day-{index}"),
                summary: Some((*title).into()),
                location: (!place.is_empty()).then(|| (*place).into()),
                start_utc: Some(start),
                end_utc: Some(start + minutes * 60),
                tz: Some(zone.name().into()),
                rrule: rule.map(Into::into),
                reminders: vec![CalendarReminder::MinutesBefore(10)],
                ..Default::default()
            },
        ));
    }
    // An all-day event is a date at midnight UTC.
    let date = today.and_hms_opt(0, 0, 0).context("midnight")?.and_utc();
    events.push((
        1,
        CalendarEvent {
            remote_id: "fixture-day-birthday".into(),
            summary: Some("Sam’s birthday".into()),
            start_utc: Some(date.timestamp()),
            end_utc: Some(date.timestamp() + 86_400),
            all_day: true,
            rrule: Some("FREQ=YEARLY".into()),
            ..Default::default()
        },
    ));
    for (calendar, event) in &events {
        store.put_local_event(calendars[*calendar], event)?;
    }

    let mut projects = Vec::new();
    for (name, color) in [
        ("Work", "#2c5fb8"),
        ("Home", "#3b8a5a"),
        ("Trip", "#b8602c"),
    ] {
        projects.push(store.insert_project(name, Some(color), None, midnight)?);
    }
    for (project, title, days, minute, duration, priority, rule, from_completion) in ITEMS {
        let date = today
            .checked_add_signed(chrono::Duration::days(*days))
            .context("date")?;
        store.insert_reminder(
            &NewReminder {
                title: (*title).into(),
                project_id: project.map(|index| projects[index]),
                priority: Some(*priority),
                due: Some(Due {
                    date,
                    minute: *minute,
                    tz: None,
                }),
                duration_minutes: *duration,
                repeat: rule.map(|rule| Repeat {
                    rrule: rule.into(),
                    from_completion: *from_completion,
                }),
                ..Default::default()
            },
            midnight,
        )?;
    }
    Ok(Added {
        events: events.len(),
        reminders: ITEMS.len(),
    })
}
