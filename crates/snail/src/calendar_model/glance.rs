//! One source for C7's summary, titlebar, and due-today badge. It uses the same
//! rendered occurrences and local dates as Timeline.

use chrono::{DateTime, Days, NaiveDate, Utc};
use snail_core::{meeting::MeetingLink, reminders::Due};
use snail_ui::{tr, trn, words};

use super::*;

const UPCOMING_DAYS: u64 = 45;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Glance {
    pub due_today: i64,
    pub next: Option<NextUp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NextUp {
    pub event_id: i64,
    pub starts_at: i64,
    pub title: String,
    pub when: String,
    pub countdown: Option<u16>,
    pub join: Option<MeetingLink>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DaySummary {
    pub events: usize,
    pub reminders: usize,
    pub first_minute: Option<u16>,
}

impl DaySummary {
    pub fn message(&self) -> String {
        let mut body = tr!(
            "Today: {events}, {reminders}",
            events = trn!(self.events, "{count} event", "{count} events"),
            reminders = trn!(self.reminders, "{count} reminder", "{count} reminders")
        );
        if let Some(minute) = self.first_minute {
            body.push_str(&tr!(
                ", first at {time}",
                time = format_args!("{:02}:{:02}", minute / 60, minute % 60)
            ));
        }
        body
    }
}

impl CalendarModel {
    pub(crate) fn at_a_glance(
        &self,
        now: i64,
        timezone: &str,
        show_declined: bool,
        badge: bool,
        seek_next: bool,
        summarize: bool,
    ) -> Result<(Glance, Option<DaySummary>)> {
        if !(badge || seek_next || summarize) {
            return Ok((Glance::default(), None));
        }
        let zone: Tz = timezone.parse()?;
        let today = DateTime::<Utc>::from_timestamp(now, 0)
            .context("Calendar glance has no current date")?
            .with_timezone(&zone)
            .date_naive();
        let tomorrow = today.succ_opt().context("Calendar day has no successor")?;
        let due_today = if badge || summarize {
            self.store.reminders_in_view(
                &ReminderList::Between(today, tomorrow),
                false,
                today,
                timezone,
            )?
        } else {
            Vec::new()
        };
        let (today_events, upcoming) = if seek_next || summarize {
            let limit = if seek_next {
                today
                    .checked_add_days(Days::new(UPCOMING_DAYS))
                    .unwrap_or(tomorrow)
            } else {
                tomorrow
            };
            let calendars = self.list_items()?;
            // Buffer both ends so a floating all-day date doesn't fall outside a zone boundary.
            let query_start = midnight(today, timezone)?.min(utc_midnight(today)?);
            let query_end = midnight(limit, timezone)?.max(utc_midnight(limit)?);
            let mut events =
                self.load_occurrences(query_start, query_end, timezone, show_declined, &calendars)?;
            let lookup_today = CivilDate::from_naive(today);
            let today_events = if summarize {
                let start = midnight(today, timezone)?;
                let end = midnight(tomorrow, timezone)?;
                events
                    .iter()
                    .filter(|event| on_today(event, lookup_today, start, end))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            events.retain(|event| {
                !event.declined && !event.rendered.all_day && event.occurrence_start_utc > now
            });
            let next = if seek_next {
                events
                    .into_iter()
                    .min_by_key(|event| (event.occurrence_start_utc, event.event_id))
                    .and_then(|event| next_up(event, now, today, zone))
            } else {
                None
            };
            (today_events, next)
        } else {
            (Vec::new(), None)
        };

        let summary = summarize.then(|| {
            let calendar_times = today_events
                .iter()
                .filter(|event| {
                    !event.rendered.all_day && event.rendered.local_date.to_naive() == today
                })
                .map(|event| event.rendered.local_start_minute);
            let reminder_times = due_today.iter().filter_map(|item| {
                item.due
                    .as_ref()
                    .and_then(|due| due.in_zone(timezone).minute)
            });
            DaySummary {
                events: today_events.len(),
                reminders: due_today.len(),
                first_minute: calendar_times.chain(reminder_times).min(),
            }
        });
        Ok((
            Glance {
                due_today: if badge { due_today.len() as i64 } else { 0 },
                next: upcoming,
            },
            summary,
        ))
    }
}

fn midnight(day: NaiveDate, zone: &str) -> Result<i64> {
    Due::at(day, 0)
        .instant(zone)
        .context("Calendar day has no local midnight")
}

fn utc_midnight(day: NaiveDate) -> Result<i64> {
    day.and_hms_opt(0, 0, 0)
        .context("Calendar day has no UTC midnight")
        .map(|at| at.and_utc().timestamp())
}

fn on_today(event: &CalendarOccurrence, today: CivilDate, start: i64, end: i64) -> bool {
    let rendered = &event.rendered;
    if rendered.all_day {
        rendered.local_date <= today && rendered.local_end_date > today
    } else {
        event.occurrence_start_utc < end && event.occurrence_end_utc > start
    }
}

fn next_up(event: CalendarOccurrence, now: i64, today: NaiveDate, tz: Tz) -> Option<NextUp> {
    let seconds = event.occurrence_start_utc.checked_sub(now)?;
    let start = DateTime::<Utc>::from_timestamp(event.occurrence_start_utc, 0)?.with_timezone(&tz);
    let when = if start.date_naive() == today {
        start.format("%H:%M").to_string()
    } else if today.succ_opt() == Some(start.date_naive()) {
        tr!("Tomorrow {time}", time = start.format("%H:%M"))
    } else {
        words::date(&start, "%a %-d %b · %H:%M")
    };
    Some(NextUp {
        event_id: event.event_id,
        starts_at: event.occurrence_start_utc,
        title: event.title,
        when,
        countdown: (1..=15 * 60)
            .contains(&seconds)
            .then_some(((seconds + 59) / 60) as u16),
        join: event.meeting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::store::NewReminder;
    use std::sync::Arc;

    #[test]
    fn summary_uses_timeline_day_and_next_up_uses_the_actual_start() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let model = CalendarModel::new(store.clone());
        let day = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let zone = "America/Chicago";
        let local = |day, minute| Due::at(day, minute).instant(zone).unwrap();
        let now = local(day, 10 * 60);
        let tomorrow = day.succ_opt().unwrap();
        let yesterday = day.pred_opt().unwrap();
        let visible = store.create_local_calendar("Work", None, now).unwrap();
        let hidden = store.create_local_calendar("Hidden", None, now).unwrap();
        store.set_calendar_visible(hidden, false).unwrap();
        let add_event = |calendar, title: &str, start, end, all_day, location: Option<&str>| {
            store
                .put_local_event(
                    calendar,
                    &CalendarEvent {
                        remote_id: title.into(),
                        summary: Some(title.into()),
                        start_utc: Some(start),
                        end_utc: Some(end),
                        all_day,
                        location: location.map(str::to_string),
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        add_event(
            visible,
            "All day",
            utc_midnight(day).unwrap(),
            utc_midnight(tomorrow).unwrap(),
            true,
            None,
        );
        add_event(
            visible,
            "Overnight",
            local(yesterday, 23 * 60),
            local(day, 6 * 60),
            false,
            None,
        );
        let soon = add_event(
            visible,
            "Next meeting",
            now + 750,
            now + 1200,
            false,
            Some("https://meet.google.com/abc-defg-hij"),
        );
        add_event(
            visible,
            "Next day",
            local(tomorrow, 9 * 60),
            local(tomorrow, 10 * 60),
            false,
            None,
        );
        add_event(hidden, "Invisible", now + 10, now + 100, false, None);
        let cancelled = add_event(visible, "Cancelled", now + 20, now + 100, false, None);
        let mut cancelled_row = store.event_by_id(cancelled).unwrap().unwrap().event;
        cancelled_row.status = Some("cancelled".into());
        store.put_local_event(visible, &cancelled_row).unwrap();

        // An exception moved a full week out of the one-day query shouldn't leave its
        // original occurrence in today's summary.
        store
            .put_local_event(
                visible,
                &CalendarEvent {
                    remote_id: "series".into(),
                    summary: Some("Moved away".into()),
                    start_utc: Some(local(day, 12 * 60)),
                    end_utc: Some(local(day, 13 * 60)),
                    rrule: Some("FREQ=DAILY;COUNT=1".into()),
                    tz: Some(zone.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let later = day.checked_add_days(Days::new(7)).unwrap();
        store
            .put_local_event(
                visible,
                &CalendarEvent {
                    remote_id: "exception".into(),
                    recurring_event_id: Some("series".into()),
                    original_start: Some(local(day, 12 * 60).to_string()),
                    start_utc: Some(local(later, 12 * 60)),
                    end_utc: Some(local(later, 13 * 60)),
                    ..Default::default()
                },
            )
            .unwrap();

        let add_reminder = |title: &str, due: Due, project_id| {
            store
                .insert_reminder(
                    &NewReminder {
                        title: title.into(),
                        due: Some(due),
                        project_id,
                        ..Default::default()
                    },
                    now,
                )
                .unwrap()
        };
        // 23:30 in Tokyo is 08:30 on the viewing day.
        add_reminder(
            "Timed",
            Due {
                date: day,
                minute: Some(23 * 60 + 30),
                tz: Some("Asia/Tokyo".into()),
            },
            None,
        );
        add_reminder("Date only", Due::on(day), None);
        add_reminder("Overdue, not today", Due::on(yesterday), None);
        let done = add_reminder("Already completed", Due::on(day), None);
        store.complete_reminder(done, now, day).unwrap();
        let private = store.insert_project("Archived", None, None, now).unwrap();
        add_reminder("Archived reminder", Due::on(day), Some(private));
        store.set_project_archived(private, true).unwrap();

        let (_, summary_only) = model
            .at_a_glance(now, zone, true, false, false, true)
            .unwrap();
        assert_eq!(summary_only.unwrap().events, 3);
        let (glance, summary) = model
            .at_a_glance(now, zone, true, true, true, true)
            .unwrap();
        assert_eq!(glance.due_today, 2);
        assert_eq!(
            summary.unwrap().message(),
            "Today: 3 events, 2 reminders, first at 08:30"
        );
        let next = glance.next.unwrap();
        assert_eq!(next.event_id, soon);
        assert_eq!(next.countdown, Some(13));
        assert_eq!(next.join.unwrap().service, "Google Meet");

        let (glance, _) = model
            .at_a_glance(next.starts_at, zone, true, false, true, false)
            .unwrap();
        let next = glance.next.unwrap();
        assert_eq!(next.title, "Next day");
        assert_eq!(next.when, "Tomorrow 09:00");
        assert_eq!(next.countdown, None);
        assert_eq!(glance.due_today, 0);
    }
}
