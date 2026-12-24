//! Durable calendar-reminder scheduling (plan.md E13.7).
//!
//! Event alerts expand only a bounded horizon. The same pass delivers local reminder alerts.
//! Each ledger records acknowledgements across process restarts and sleep.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use snail_core::ical::expand_event_between;
use snail_core::reminders::wall_instant;
use snail_core::store::{DueReminder, ReminderItemDelivery, ReminderKind, Store};

pub const MATERIALIZE_AHEAD_SECS: i64 = 45 * 24 * 60 * 60;
pub const LATE_GRACE_SECS: i64 = 24 * 60 * 60;
pub const DUE_BATCH: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReminderPass {
    pub materialized: usize,
    pub due: Vec<DueReminder>,
    pub reminder_items: Vec<ReminderItemDelivery>,
}

/// Rebuild the near-future queue and claim reminders due now. A machine waking after a short sleep
/// gets one late notification per reminder; older stale deliveries stay silent.
pub fn tick(store: &Store, now: i64) -> Result<ReminderPass> {
    tick_in_zone(store, now, "Etc/UTC")
}

pub fn tick_in_zone(store: &Store, now: i64, timezone: &str) -> Result<ReminderPass> {
    let start = now.saturating_sub(LATE_GRACE_SECS);
    let end = now.saturating_add(MATERIALIZE_AHEAD_SECS);
    let mut pass = ReminderPass::default();
    for row in store.calendar_events_for_range(start, end, false)? {
        let reminders = store.reminders_for_event(row.id)?;
        if reminders.is_empty() {
            continue;
        }
        let expanded = match expand_event_between(&row.event, start, end) {
            Ok(occurrences) => occurrences,
            Err(error) => {
                log::warn!(
                    "could not expand event {} for its alerts: {error:#}",
                    row.id
                );
                continue;
            }
        };
        for occurrence in expanded {
            for reminder in &reminders {
                let due = match reminder_due(
                    &reminder.kind,
                    occurrence.start_utc,
                    row.event.tz.as_deref(),
                    row.event.all_day,
                ) {
                    Ok(due) => due,
                    Err(error) => {
                        log::warn!("invalid alert for event {}: {error:#}", row.id);
                        continue;
                    }
                };
                store.schedule_reminder_delivery(reminder.id, occurrence.start_utc, due)?;
                pass.materialized += 1;
            }
        }
    }
    for delivery in store.due_reminders(now, start, DUE_BATCH)? {
        if current_event(store, &delivery)?.is_some() {
            pass.due.push(delivery);
        } else {
            // An edited or cancelled occurrence cannot be revived by a pending snooze.
            store.acknowledge_calendar_reminders(&[delivery], now)?;
        }
    }
    pass.reminder_items =
        store.tick_reminder_item_deliveries(now, start, end, timezone, DUE_BATCH)?;
    Ok(pass)
}

pub fn acknowledge(store: &Store, reminders: &[DueReminder], now: i64) -> Result<()> {
    store.acknowledge_calendar_reminders(reminders, now)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventSnooze {
    FiveMinutes,
    TenMinutes,
    UntilStart,
}

/// Time at which an all-day event actually begins. Its stored timestamp is just a civil-date key.
pub fn occurrence_begins(
    event: &snail_core::calendar::CalendarEvent,
    occurrence: i64,
    viewing_zone: &str,
) -> Option<i64> {
    if !event.all_day {
        return Some(occurrence);
    }
    let day = DateTime::<Utc>::from_timestamp(occurrence, 0)?.date_naive();
    snail_core::reminders::Due::at(day, 0).instant(event.tz.as_deref().unwrap_or(viewing_zone))
}

pub fn snooze_event_alert(
    store: &Store,
    delivery: &DueReminder,
    choice: EventSnooze,
    now: i64,
    timezone: &str,
) -> Result<bool> {
    let Some(event) = current_event(store, delivery)? else {
        return Ok(false);
    };
    let until = match choice {
        EventSnooze::FiveMinutes => now.saturating_add(5 * 60),
        EventSnooze::TenMinutes => now.saturating_add(10 * 60),
        EventSnooze::UntilStart => {
            let Some(start) = occurrence_begins(&event, delivery.occurrence_start, timezone) else {
                return Ok(false);
            };
            start
        }
    };
    store.snooze_calendar_reminder(delivery, now, until)
}

/// A queued recurring alert may refer to a removed occurrence or a provider override.
fn current_event(
    store: &Store,
    delivery: &DueReminder,
) -> Result<Option<snail_core::calendar::CalendarEvent>> {
    let Some(row) = store.event_by_id(delivery.event_id)? else {
        return Ok(None);
    };
    let event = row.event;
    if event
        .status
        .as_deref()
        .is_some_and(|status| status.eq_ignore_ascii_case("cancelled"))
    {
        return Ok(None);
    }
    let at = delivery.occurrence_start;
    if event.rrule.is_none() && event.rdate.is_none() {
        return Ok((event.start_utc == Some(at)).then_some(event));
    }
    if store
        .cancelled_occurrences(row.id)?
        .iter()
        .any(|value| same_start(value, at))
        || store
            .event_exceptions(row.calendar_id, &event.remote_id)?
            .iter()
            .any(|exception| {
                exception
                    .event
                    .original_start
                    .as_deref()
                    .is_some_and(|value| same_start(value, at))
            })
    {
        return Ok(None);
    }
    let retained = match expand_event_between(&event, at, at.saturating_add(1)) {
        Ok(items) => items.iter().any(|occurrence| occurrence.start_utc == at),
        Err(error) => {
            log::warn!(
                "Could not check if event {} still has this alert: {error:#}",
                row.id
            );
            false
        }
    };
    Ok(retained.then_some(event))
}

fn same_start(original: &str, at: i64) -> bool {
    original
        .parse::<i64>()
        .ok()
        .or_else(|| {
            DateTime::parse_from_rfc3339(original)
                .ok()
                .map(|time| time.timestamp())
        })
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(original, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| date.and_utc().timestamp())
        })
        == Some(at)
}

fn reminder_due(
    kind: &ReminderKind,
    occurrence_start: i64,
    timezone: Option<&str>,
    all_day: bool,
) -> Result<i64> {
    // DATE values store a civil date at midnight UTC, not an instant in the event's zone.
    let zone = || -> Result<Tz> {
        timezone
            .unwrap_or("Etc/UTC")
            .parse()
            .with_context(|| format!("invalid event timezone {}", timezone.unwrap_or("Etc/UTC")))
    };
    let start = || {
        DateTime::<Utc>::from_timestamp(occurrence_start, 0).context("invalid occurrence timestamp")
    };
    match kind {
        ReminderKind::MinutesBefore(minutes) if all_day => {
            let wall = start()?
                .naive_utc()
                .checked_sub_signed(chrono::Duration::minutes(*minutes))
                .context("invalid all-day reminder time")?;
            wall_instant(zone()?, wall).context("all-day reminder falls in a missing local time")
        }
        ReminderKind::MinutesBefore(minutes) => {
            Ok(occurrence_start.saturating_sub(minutes.saturating_mul(60)))
        }
        ReminderKind::Absolute(timestamp) => Ok(*timestamp),
        ReminderKind::SameDayMinute(minute) => {
            let zone = zone()?;
            let date = if all_day {
                start()?.date_naive()
            } else {
                start()?.with_timezone(&zone).date_naive()
            };
            let time = date
                .and_hms_opt((*minute / 60) as u32, (*minute % 60) as u32, 0)
                .context("invalid same-day reminder time")?;
            wall_instant(zone, time).context("same-day reminder falls in a missing local time")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pass_delivers_both_kinds_and_remembers_acknowledgement_and_snooze_after_reopen() {
        use snail_core::calendar::CalendarEvent;
        use snail_core::paths::Paths;
        use snail_core::reminders::Due;
        use snail_core::store::NewReminder;

        let dir = std::env::temp_dir().join(format!(
            "snail-reminder-delivery-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let paths = Paths {
            config: dir.join("config"),
            cache: dir.join("cache"),
            log: dir.join("log"),
        };
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let zone = "America/Chicago";
        let due = Due::at(day, 9 * 60);
        let at = due.instant(zone).unwrap();
        let stores = || Store::open(&paths).unwrap();
        let item_id;
        let alert_id;
        {
            let store = stores();
            let calendar = store.create_local_calendar("Home", None, at).unwrap();
            let event = store
                .put_local_event(
                    calendar,
                    &CalendarEvent {
                        remote_id: "event".into(),
                        summary: Some("Call".into()),
                        start_utc: Some(at + 600),
                        end_utc: Some(at + 1800),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .replace_event_reminders(event, &[ReminderKind::MinutesBefore(10)])
                .unwrap();
            item_id = store
                .insert_reminder(
                    &NewReminder {
                        title: "Take notes".into(),
                        due: Some(due),
                        ..Default::default()
                    },
                    at,
                )
                .unwrap();
            let pass = tick_in_zone(&store, at, zone).unwrap();
            assert_eq!(pass.due.len(), 1);
            assert_eq!(pass.due[0].event_id, event);
            assert_eq!(pass.reminder_items.len(), 1);
            assert_eq!(pass.reminder_items[0].reminder_id, item_id);
            alert_id = pass.reminder_items[0].id;
            acknowledge(&store, &pass.due, at).unwrap();
            store
                .acknowledge_reminder_item_deliveries(&pass.reminder_items, at)
                .unwrap();
            assert!(
                store
                    .snooze_reminder_item_delivery(&pass.reminder_items[0], at + 600)
                    .unwrap()
            );
        }
        {
            let store = stores();
            let early = tick_in_zone(&store, at + 599, zone).unwrap();
            assert!(early.due.is_empty() && early.reminder_items.is_empty());
            let snoozed = tick_in_zone(&store, at + 600, zone).unwrap();
            assert!(snoozed.due.is_empty());
            assert_eq!(snoozed.reminder_items.len(), 1);
            assert_eq!(snoozed.reminder_items[0].id, alert_id);
            assert!(
                store
                    .complete_notified_reminder(&snoozed.reminder_items[0], at + 600, day)
                    .unwrap()
                    .is_some()
            );
        }
        let store = stores();
        assert!(
            tick_in_zone(&store, at + 601, zone)
                .unwrap()
                .reminder_items
                .is_empty()
        );
        assert!(store.reminder(item_id).unwrap().unwrap().is_done());
        assert_eq!(store.reminder_history("Take notes").unwrap().len(), 1);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_day_alerts_use_the_civil_date_in_the_event_zone() {
        let start = DateTime::parse_from_rfc3339("2026-03-08T00:00:00Z")
            .unwrap()
            .timestamp();
        let zone = Some("America/New_York");
        let morning =
            reminder_due(&ReminderKind::SameDayMinute(9 * 60), start, zone, true).unwrap();
        let evening =
            reminder_due(&ReminderKind::MinutesBefore(6 * 60), start, zone, true).unwrap();
        let fmt = |at| DateTime::<Utc>::from_timestamp(at, 0).unwrap().to_rfc3339();
        assert_eq!(fmt(morning), "2026-03-08T13:00:00+00:00");
        assert_eq!(fmt(evening), "2026-03-07T23:00:00+00:00");
    }

    #[test]
    fn relative_and_same_day_reminders_obey_the_event_zone() {
        let occurrence = DateTime::parse_from_rfc3339("2026-03-08T09:00:00-04:00")
            .unwrap()
            .timestamp();
        assert_eq!(
            reminder_due(&ReminderKind::MinutesBefore(10), occurrence, None, false).unwrap(),
            occurrence - 600
        );
        let due = reminder_due(
            &ReminderKind::SameDayMinute(8 * 60),
            occurrence,
            Some("America/New_York"),
            false,
        )
        .unwrap();
        assert_eq!(
            DateTime::<Utc>::from_timestamp(due, 0)
                .unwrap()
                .to_rfc3339(),
            "2026-03-08T12:00:00+00:00"
        );
    }
}

/// Time zones, clock changes and sleep (backlog-calendar C8.3).
#[cfg(test)]
mod clock_tests {
    use super::*;
    use chrono::NaiveDate;
    use snail_core::calendar::{CalendarEvent, CalendarReminder};
    use snail_core::reminders::{Due, Repeat};
    use snail_core::store::NewReminder;

    const CHICAGO: &str = "America/Chicago";

    fn at(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text).unwrap().timestamp()
    }

    fn day(month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, month, day).unwrap()
    }

    fn add(store: &Store, due: Due, repeat: Option<(&str, bool)>, created: i64) -> i64 {
        store
            .insert_reminder(
                &NewReminder {
                    title: "Water the plants".into(),
                    due: Some(due),
                    repeat: repeat.map(|(rrule, from_completion)| Repeat {
                        rrule: rrule.into(),
                        from_completion,
                    }),
                    ..Default::default()
                },
                created,
            )
            .unwrap()
    }

    /// When the reminder's next alert goes off: nothing a second earlier, one then.
    fn assert_fires(store: &Store, zone: &str, when: i64) {
        let before = tick_in_zone(store, when - 1, zone).unwrap();
        assert!(before.reminder_items.is_empty(), "too early");
        let pass = tick_in_zone(store, when, zone).unwrap();
        let times: Vec<i64> = pass
            .reminder_items
            .iter()
            .map(|item| item.due_utc)
            .collect();
        assert_eq!(times, [when]);
        store
            .acknowledge_reminder_item_deliveries(&pass.reminder_items, when)
            .unwrap();
        let again = tick_in_zone(store, when + 3_600, zone).unwrap();
        assert!(again.reminder_items.is_empty(), "once only");
    }

    #[test]
    fn a_daily_reminder_keeps_its_wall_time_across_both_clock_changes() {
        let store = Store::open_in_memory().unwrap();
        for (first, times) in [
            // Forward at 2:00 on 8 March: 2:30 does not exist, so 3:00 stands in for it once.
            (
                day(3, 7),
                [
                    "2026-03-07T02:30:00-06:00",
                    "2026-03-08T03:00:00-05:00",
                    "2026-03-09T02:30:00-05:00",
                ],
            ),
            // Back at 2:00 on 1 November.
            (
                day(10, 31),
                [
                    "2026-10-31T02:30:00-05:00",
                    "2026-11-01T02:30:00-06:00",
                    "2026-11-02T02:30:00-06:00",
                ],
            ),
        ] {
            let created = at(times[0]) - 86_400;
            let id = add(
                &store,
                Due::at(first, 150),
                Some(("FREQ=DAILY", false)),
                created,
            );
            let mut date = first;
            for time in times {
                assert_fires(&store, CHICAGO, at(time));
                store.complete_reminder(id, at(time) + 60, date).unwrap();
                date = date.succ_opt().unwrap();
            }
            store.delete_reminders(&[id]).unwrap();
        }
    }

    #[test]
    fn a_time_that_comes_twice_alerts_once_the_first_time() {
        let store = Store::open_in_memory().unwrap();
        let first = at("2026-11-01T01:30:00-05:00");
        add(&store, Due::at(day(11, 1), 90), None, first - 86_400);
        // `assert_fires` looks again an hour later, when it is 1:30 for the second time.
        assert_fires(&store, CHICAGO, first);
    }

    #[test]
    fn a_floating_time_follows_the_traveller_and_a_zoned_one_does_not() {
        let store = Store::open_in_memory().unwrap();
        let now = at("2026-06-01T00:00:00Z");
        let date = day(6, 2);
        add(&store, Due::at(date, 9 * 60), None, now);
        // Already queued for Chicago when the computer arrives in Paris.
        tick_in_zone(&store, now, CHICAGO).unwrap();
        assert_fires(&store, "Europe/Paris", at("2026-06-02T09:00:00+02:00"));

        let zoned = Due {
            tz: Some(CHICAGO.into()),
            ..Due::at(date, 9 * 60)
        };
        add(&store, zoned, None, now);
        assert_fires(&store, "Europe/Paris", at("2026-06-02T09:00:00-05:00"));
    }

    #[test]
    fn counting_days_from_completion_ignores_the_missing_or_extra_hour() {
        let store = Store::open_in_memory().unwrap();
        // Done late in the evening, when three times 24 hours would land on another date.
        for (start, done, next) in [
            (
                day(3, 6),
                "2026-03-06T23:30:00-06:00",
                "2026-03-09T09:00:00-05:00",
            ),
            (
                day(10, 30),
                "2026-10-30T00:30:00-05:00",
                "2026-11-02T09:00:00-06:00",
            ),
        ] {
            let rule = Some(("FREQ=DAILY;INTERVAL=3", true));
            let id = add(&store, Due::at(start, 9 * 60), rule, at(done) - 86_400);
            store.complete_reminder(id, at(done), start).unwrap();
            assert_fires(&store, CHICAGO, at(next));
            store.delete_reminders(&[id]).unwrap();
        }
    }

    #[test]
    fn waking_up_gives_one_late_alert_and_forgets_what_is_over_a_day_old() {
        let store = Store::open_in_memory().unwrap();
        let slept = at("2026-03-07T12:00:00-06:00");
        add(&store, Due::at(day(3, 7), 13 * 60), None, slept);
        let daily = Some(("FREQ=DAILY", false));
        add(&store, Due::at(day(3, 8), 9 * 60), daily, slept);
        assert!(
            tick_in_zone(&store, slept, CHICAGO)
                .unwrap()
                .reminder_items
                .is_empty()
        );
        // Two nights later, over the clock change.
        let woke = at("2026-03-09T08:00:00-05:00");
        let pass = tick_in_zone(&store, woke, CHICAGO).unwrap();
        let times: Vec<i64> = pass
            .reminder_items
            .iter()
            .map(|item| item.due_utc)
            .collect();
        assert_eq!(times, [at("2026-03-08T09:00:00-05:00")]);
    }

    #[test]
    fn a_weekly_meeting_alerts_ten_minutes_before_its_wall_time_all_year() {
        let store = Store::open_in_memory().unwrap();
        let start = at("2026-03-02T09:00:00-06:00");
        let calendar = store.create_local_calendar("Work", None, start).unwrap();
        store
            .put_local_event(
                calendar,
                &CalendarEvent {
                    remote_id: "standup".into(),
                    summary: Some("Stand-up".into()),
                    start_utc: Some(start),
                    end_utc: Some(start + 900),
                    tz: Some(CHICAGO.into()),
                    rrule: Some("FREQ=WEEKLY".into()),
                    reminders: vec![CalendarReminder::MinutesBefore(10)],
                    ..Default::default()
                },
            )
            .unwrap();
        for time in ["2026-03-09T08:50:00-05:00", "2026-11-02T08:50:00-06:00"] {
            let when = at(time);
            assert!(tick(&store, when - 1).unwrap().due.is_empty());
            let due = tick(&store, when).unwrap().due;
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].due_utc, when);
            acknowledge(&store, &due, when).unwrap();
        }
    }

    #[test]
    fn an_all_day_alert_at_a_midnight_the_clocks_skip_still_comes() {
        // Chile goes forward at midnight, so 6 September 2026 starts at 1:00 there.
        let midnight = at("2026-09-06T00:00:00Z");
        for kind in [
            ReminderKind::MinutesBefore(0),
            ReminderKind::SameDayMinute(0),
        ] {
            let due = reminder_due(&kind, midnight, Some("America/Santiago"), true).unwrap();
            assert_eq!(due, at("2026-09-06T01:00:00-03:00"));
        }
    }
}

#[cfg(test)]
mod event_snooze_tests {
    use super::*;
    use snail_core::calendar::{CalendarEvent, CalendarReminder};
    use snail_core::paths::Paths;

    #[test]
    fn each_snooze_action_survives_restart_and_preserves_the_other_alarms() {
        let dir = std::env::temp_dir().join(format!(
            "snail-event-snoozes-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let paths = Paths {
            config: dir.join("config"),
            cache: dir.join("cache"),
            log: dir.join("log"),
        };
        let at = 1_797_000_000;
        let start = at + 900;
        let scheduled_events: Vec<_>;
        {
            let store = Store::open(&paths).unwrap();
            let calendar = store.create_local_calendar("Work", None, at).unwrap();
            let choices = [
                ("five", EventSnooze::FiveMinutes, at + 300),
                ("ten", EventSnooze::TenMinutes, at + 600),
                ("start", EventSnooze::UntilStart, start),
            ];
            scheduled_events = choices
                .iter()
                .map(|(name, choice, until)| {
                    let mut event = CalendarEvent {
                        remote_id: (*name).into(),
                        summary: Some((*name).into()),
                        start_utc: Some(start),
                        end_utc: Some(start + 1800),
                        reminders: vec![CalendarReminder::MinutesBefore(15)],
                        ..Default::default()
                    };
                    let id = store.put_local_event(calendar, &event).unwrap();
                    let due = tick(&store, at)
                        .unwrap()
                        .due
                        .into_iter()
                        .find(|item| item.event_id == id)
                        .unwrap();
                    // The action is valid even if it arrives before the delivery acknowledgement.
                    assert!(snooze_event_alert(&store, &due, *choice, at, "Etc/UTC").unwrap());
                    acknowledge(&store, std::slice::from_ref(&due), at).unwrap();
                    assert!(!snooze_event_alert(&store, &due, *choice, at, "Etc/UTC").unwrap());
                    // A title-only store update must not replace an unchanged alarm or its snooze.
                    event.summary = Some(format!("{name} updated"));
                    assert_eq!(store.put_local_event(calendar, &event).unwrap(), id);
                    (id, due.reminder_id, *until)
                })
                .collect();

            // The unrelated alarm on the same event stays at its own originally scheduled time.
            let event_id = scheduled_events[0].0;
            store
                .replace_event_reminders(
                    event_id,
                    &[
                        ReminderKind::MinutesBefore(15),
                        ReminderKind::MinutesBefore(12),
                    ],
                )
                .unwrap();
            let second = tick(&store, at + 180).unwrap().due;
            assert_eq!(second.len(), 1);
            assert_eq!(second[0].event_id, event_id);
            assert_ne!(second[0].reminder_id, scheduled_events[0].1);
            acknowledge(&store, &second, at + 180).unwrap();
        }
        {
            let store = Store::open(&paths).unwrap();
            for (id, original_alarm, until) in scheduled_events {
                assert!(tick(&store, until - 1).unwrap().due.is_empty());
                let due = tick(&store, until).unwrap().due;
                assert_eq!(due.len(), 1);
                assert_eq!(due[0].event_id, id);
                assert_eq!(due[0].reminder_id, original_alarm);
                assert_eq!(due[0].due_utc, until);
                acknowledge(&store, &due, until).unwrap();
                assert!(
                    !snooze_event_alert(&store, &due[0], EventSnooze::UntilStart, start, "Etc/UTC")
                        .unwrap()
                );
                assert!(tick(&store, until + 1).unwrap().due.is_empty());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
