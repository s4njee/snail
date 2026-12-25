//! Calendar reads and range expansion for the shell (plan.md E12.9/E12.11/E12.13).
//!
//! Like `mail_model`, this is a model boundary: views never touch SQLite. A load is synchronous so
//! the shell can move the whole operation to GPUI's background executor and generation-guard it.

mod glance;
pub(crate) use glance::{DaySummary, Glance, NextUp};

use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Timelike};
use chrono_tz::Tz;

use snail_core::calendar::{
    CalendarEvent, CalendarWrite, EventEditScope, scoped_event_delete, scoped_event_revision,
};
use snail_core::ical::{
    caldav_event_motion, caldav_event_removal, caldav_event_revision, caldav_occurrence,
    expand_event_between, serialize_event, serialize_event_after,
};
use snail_core::store::{
    AttendeeRow, LOCAL_PROVIDER, NewReminder, Reminder, ReminderKind, ReminderList, Store,
};
use snail_services::feeds::Fetcher;

use crate::mail_model::MailModel;
use invitations::GuestChange;
use snail_ui::calendar::{CivilDate, RangePlan, RenderedInterval, render_in_zone};

mod invitations;
mod standalone;

use invitations::Told;
pub use invitations::{GuestMail, InvitationView};
pub use standalone::{CalendarKind, ExportRange, ImportPreview, ImportTarget, LOCAL_GROUP};
use standalone::{attendee_rows, calendar_attendee, calendar_reminder, reminder_kind};

#[derive(Clone)]
pub struct CalendarModel {
    store: Arc<Store>,
    /// For subscribed calendars (C1.5). `None` only if the HTTP client could not be built.
    fetcher: Option<Fetcher>,
    /// Invites and answers by mail where the calendar's server does not (backlogv2 S8.4).
    mail: Option<MailModel>,
}

/// The colours an event can have of its own (C2.8): `"swatch:<n>"`, one of the theme's five.
fn event_swatch(color: Option<&str>) -> Option<u8> {
    color?
        .strip_prefix("swatch:")?
        .parse()
        .ok()
        .filter(|swatch| *swatch < 5)
}

pub const GOOGLE_COLOR_BASE: u8 = 10;

/// The editor uses the first five choices for local swatches and a disjoint range for Google IDs.
fn event_color(row: &snail_core::store::EventRow) -> Option<u8> {
    row.event
        .provider_color
        .as_deref()
        .and_then(|id| id.parse::<u8>().ok())
        .filter(|id| (1..=11).contains(id))
        .map(|id| GOOGLE_COLOR_BASE + id)
        .or_else(|| event_swatch(row.color.as_deref()))
}

fn google_color(choice: u8) -> Option<String> {
    let id = match choice {
        0..=4 => [9, 10, 11, 3, 5][usize::from(choice)],
        11..=21 => choice - GOOGLE_COLOR_BASE,
        _ => return None,
    };
    Some(id.to_string())
}

fn local_swatch(choice: u8) -> Option<u8> {
    match choice {
        0..=4 => Some(choice),
        11..=21 => Some([0, 1, 3, 2, 4, 4, 0, 0, 0, 1, 2][usize::from(choice - 11)]),
        _ => None,
    }
}

/// An event found by search (C2.2), placed at the occurrence to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSearchHit {
    pub event_id: i64,
    pub title: String,
    pub location: String,
    pub start_utc: i64,
    pub end_utc: i64,
    pub all_day: bool,
    pub recurring: bool,
    pub calendar: String,
    pub swatch: u8,
}

impl EventSearchHit {
    /// The day it is on in `zone`. All-day events are stored from midnight UTC and keep their
    /// own date wherever you are.
    pub fn date(&self, zone: &str) -> Option<chrono::NaiveDateTime> {
        let at = DateTime::from_timestamp(self.start_utc, 0)?;
        if self.all_day {
            return Some(at.naive_utc());
        }
        let zone: Tz = zone.parse().unwrap_or(chrono_tz::UTC);
        Some(at.with_timezone(&zone).naive_local())
    }

    /// "Fri 25 Dec 2026", or "Fri 4 Dec 2026 · 12:30".
    pub fn when(&self, zone: &str) -> String {
        self.date(zone)
            .map(|at| {
                if self.all_day {
                    words::date(&at, "%a %-d %b %Y")
                } else {
                    words::date(&at, "%a %-d %b %Y · %H:%M")
                }
            })
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarListItem {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub visible: bool,
    pub event_count: i64,
    pub supports_scheduling: bool,
    pub guest_mail: GuestMail,
    pub google_colors: bool,
    /// One of the theme's five calendar colours (C1.3).
    pub swatch: u8,
    pub read_only: bool,
    pub kind: CalendarKind,
    /// The sidebar heading it sits under: an account address, or "On this computer".
    pub group: String,
    /// Why a subscription last failed to refresh.
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarOccurrence {
    pub event_id: i64,
    pub occurrence_start_utc: i64,
    pub occurrence_end_utc: i64,
    pub calendar_id: i64,
    pub calendar_name: String,
    pub color: String,
    pub swatch: u8,
    pub event_color: Option<u8>,
    pub title: String,
    pub location: Option<String>,
    pub timezone: Option<String>,
    pub rendered: RenderedInterval,
    /// The Meet, Zoom, Teams, Webex or Jitsi link to join by (C2.6).
    pub meeting: Option<snail_core::meeting::MeetingLink>,
    /// You said no; it does not count as a conflict (C2.9).
    pub declined: bool,
    /// Owned or accepted events are considered busy when checking overlaps.
    pub accepted: bool,
    pub recurring: bool,
}

#[derive(Clone, Debug)]
pub struct CalendarLoad {
    pub plan: RangePlan,
    pub local_timezone: String,
    pub calendars: Vec<CalendarListItem>,
    pub occurrences: Vec<CalendarOccurrence>,
    /// Reminders due in the loaded range, done ones included (C3).
    pub reminders: Vec<Reminder>,
}

#[derive(Clone, Debug)]
pub struct EventDraft {
    pub event_id: Option<i64>,
    pub occurrence_start_utc: Option<i64>,
    pub calendar_id: i64,
    pub title: String,
    pub location: String,
    pub notes: String,
    pub start_utc: i64,
    pub end_utc: i64,
    pub all_day: bool,
    pub timezone: String,
    pub rrule: Option<String>,
    pub reminders: Vec<ReminderKind>,
    pub attendees: Vec<AttendeeRow>,
    pub scope: EventEditScope,
}

#[derive(Clone, Debug)]
pub struct EventDetails {
    pub draft: EventDraft,
    pub is_recurring: bool,
    pub color: Option<u8>,
    pub conference: Option<snail_core::meeting::MeetingLink>,
}

impl CalendarModel {
    pub fn new(store: Arc<Store>) -> Self {
        let fetcher = Fetcher::new()
            .map_err(|error| log::warn!("calendar: no HTTP client: {error}"))
            .ok();
        Self {
            store,
            fetcher,
            mail: None,
        }
    }

    pub fn with_mail(mut self, mail: MailModel) -> Self {
        self.mail = Some(mail);
        self
    }

    pub fn local_timezone() -> String {
        iana_time_zone::get_timezone().unwrap_or_else(|_| "Etc/UTC".into())
    }

    pub fn set_visible(&self, calendar_id: i64, visible: bool) -> Result<()> {
        self.store.set_calendar_visible(calendar_id, visible)
    }

    pub fn calendars(&self) -> Vec<CalendarListItem> {
        self.list_items().unwrap_or_else(|error| {
            log::warn!("calendar list failed: {error:#}");
            Vec::new()
        })
    }

    /// Save a reminder immediately from a Mail message, then let Quick Add edit that same row.
    pub fn capture_message_reminder(
        &self,
        message_id: i64,
        now: i64,
    ) -> Result<(i64, String, Option<String>)> {
        let (subject, key) = self
            .store
            .message_for_reminder(message_id)?
            .context("That message is no longer available.")?;
        let title = if subject.trim().is_empty() {
            "Follow up"
        } else {
            subject.trim()
        }
        .to_owned();
        let id = self.store.insert_reminder(
            &NewReminder {
                title: title.clone(),
                message_id: Some(message_id),
                message_key: key.clone(),
                ..Default::default()
            },
            now,
        )?;
        Ok((id, title, key))
    }

    pub fn capture_event_reminder(
        &self,
        event_id: i64,
        occurrence: i64,
        zone: &str,
        now: i64,
    ) -> Result<(i64, String, Option<snail_core::reminders::Due>)> {
        let draft = self
            .event_details(event_id, occurrence)?
            .context("That event is no longer available.")?
            .draft;
        let due = follow_up_due(draft.end_utc, draft.all_day, zone);
        let title = tr!(
            "Send notes from {event}",
            event = if draft.title.trim().is_empty() {
                "the event"
            } else {
                draft.title.trim()
            }
        );
        let id = self.store.insert_reminder(
            &NewReminder {
                title: title.clone(),
                due: due.clone(),
                event_id: Some(event_id),
                event_occurrence_start: Some(occurrence),
                ..Default::default()
            },
            now,
        )?;
        Ok((id, title, due))
    }

    pub fn event_details(
        &self,
        event_id: i64,
        occurrence_start_utc: i64,
    ) -> Result<Option<EventDetails>> {
        let Some(row) = self.store.event_by_id(event_id)? else {
            return Ok(None);
        };
        let is_recurring = row.event.rrule.is_some() || row.event.rdate.is_some();
        let color = event_color(&row);
        let mut attendees = self.store.attendees_for_event(row.id)?;
        let mut reminders: Vec<ReminderKind> = self
            .store
            .reminders_for_event(row.id)?
            .into_iter()
            .map(|reminder| reminder.kind)
            .collect();
        let mut row = row;
        let mut scope = EventEditScope::All;
        if let Some(changed) = caldav_occurrence(&row.event, occurrence_start_utc)? {
            attendees = attendee_rows(&changed.attendees, &attendees);
            reminders = changed.reminders.iter().map(reminder_kind).collect();
            row.event.summary = changed.summary;
            row.event.location = changed.location;
            row.event.description = changed.description;
            row.event.start_utc = changed.start_utc;
            row.event.end_utc = changed.end_utc;
            scope = EventEditScope::This;
        }
        let duration = row
            .event
            .end_utc
            .unwrap_or(occurrence_start_utc + 3600)
            .saturating_sub(row.event.start_utc.unwrap_or(occurrence_start_utc));
        let mut conference = row.event.clone();
        conference.location = None;
        conference.description = None;
        Ok(Some(EventDetails {
            draft: EventDraft {
                event_id: Some(row.id),
                occurrence_start_utc: Some(occurrence_start_utc),
                calendar_id: row.calendar_id,
                title: row.event.summary.unwrap_or_default(),
                location: row.event.location.unwrap_or_default(),
                notes: row.event.description.unwrap_or_default(),
                start_utc: occurrence_start_utc,
                end_utc: occurrence_start_utc.saturating_add(duration.max(60)),
                all_day: row.event.all_day,
                timezone: row.event.tz.unwrap_or_else(Self::local_timezone),
                rrule: row.event.rrule,
                reminders,
                attendees,
                scope,
            },
            is_recurring,
            color,
            conference: snail_core::meeting::for_event(&conference),
        }))
    }

    pub fn save_event(&self, draft: &EventDraft, now: i64) -> Result<Vec<i64>> {
        self.save_event_with_color(draft, None, now)
    }

    pub fn move_timeline_occurrence(
        &self,
        id: i64,
        occurrence: i64,
        start: i64,
        end: i64,
        scope: EventEditScope,
        now: i64,
    ) -> Result<Vec<i64>> {
        let row = self
            .store
            .event_by_id(id)?
            .context("That event is no longer available.")?;
        let calendar = self
            .store
            .calendar_by_id(row.calendar_id)?
            .context("That calendar is no longer available.")?;
        // Stored rows omit the normalized children. The time-only write must keep them.
        let original = self.whole_event(&row)?;
        let mut mutation = if calendar.provider == "caldav" {
            caldav_event_motion(&original, occurrence, start, end, scope)?
        } else {
            snail_core::calendar::scoped_event_motion(&original, occurrence, start, end, scope)?
        };
        for event in [
            &mut mutation.master,
            &mut mutation.exception,
            &mut mutation.successor,
        ]
        .into_iter()
        .flatten()
        {
            if event.raw_ical.is_none() || calendar.provider != "caldav" {
                event.raw_ical = Some(serialize_event_after(event, original.raw_ical.as_deref())?);
            }
        }
        let ids =
            self.store
                .put_calendar_motion(&calendar, &mutation, row.color.as_deref(), now)?;
        let before = opened_part(&original, occurrence, scope)?;
        let mut after = before.clone();
        (after.start_utc, after.end_utc) = (Some(start), Some(end));
        self.tell_guests(
            GuestChange {
                calendar: &calendar,
                before: Some(&before),
                after: &after,
                scope,
                mutation: &mut mutation,
            },
            now,
        );
        Ok(ids)
    }

    /// A stored event with its guests and alarms, which have tables of their own.
    fn whole_event(&self, row: &snail_core::store::EventRow) -> Result<CalendarEvent> {
        let mut event = row.event.clone();
        event.attendees = self
            .store
            .attendees_for_event(row.id)?
            .iter()
            .map(calendar_attendee)
            .collect();
        event.reminders = self
            .store
            .reminders_for_event(row.id)?
            .iter()
            .map(|reminder| calendar_reminder(&reminder.kind))
            .collect();
        Ok(event)
    }

    pub fn save_event_with_color(
        &self,
        draft: &EventDraft,
        color_change: Option<Option<u8>>,
        now: i64,
    ) -> Result<Vec<i64>> {
        self.write_event(draft, color_change, Told::Mail, now)
    }

    /// `told` says whether guests or the organizer still have to hear about it by mail.
    fn write_event(
        &self,
        draft: &EventDraft,
        color_change: Option<Option<u8>>,
        told: Told,
        now: i64,
    ) -> Result<Vec<i64>> {
        let calendar = self
            .store
            .calendar_by_id(draft.calendar_id)?
            .context("calendar no longer exists")?;
        if calendar.info.read_only {
            anyhow::bail!("calendar is read-only");
        }
        let uid = format!("{now:x}-{:016x}", rand::random::<u64>());
        let mut replacement = CalendarEvent {
            remote_id: format!("local-{uid}"),
            ical_uid: Some(format!("{uid}@snail.local")),
            summary: Some(draft.title.trim().to_string()),
            location: (!draft.location.trim().is_empty()).then(|| draft.location.trim().into()),
            description: (!draft.notes.trim().is_empty()).then(|| draft.notes.trim().into()),
            start_utc: Some(draft.start_utc),
            end_utc: Some(draft.end_utc.max(draft.start_utc + 60)),
            all_day: draft.all_day,
            tz: Some(draft.timezone.clone()),
            rrule: draft.rrule.clone(),
            sequence: Some(0),
            provider_color: (calendar.provider == "google")
                .then(|| {
                    color_change.map(|choice| choice.and_then(google_color).unwrap_or_default())
                })
                .flatten(),
            attendees: draft.attendees.iter().map(calendar_attendee).collect(),
            reminders: draft.reminders.iter().map(calendar_reminder).collect(),
            ..Default::default()
        };
        let mut before = None;
        let mut earlier_text = None;
        let mut mutation = if let Some(event_id) = draft.event_id {
            let mut original = self
                .store
                .event_by_id(event_id)?
                .context("event no longer exists")?;
            if original.calendar_id != draft.calendar_id {
                // A new calendar for the event: move the series there first (C1.7), then save
                // the edit against the moved copy.
                let moved = self.move_event(event_id, draft.calendar_id, false, now)?;
                original = self
                    .store
                    .event_by_id(moved)?
                    .context("event no longer exists")?;
            }
            let original = self.whole_event(&original)?;
            if original.tz.is_none() && draft.timezone == Self::local_timezone() {
                // The form shows the local zone for an event that has none.
                replacement.tz = None;
            }
            replacement.remote_id.clone_from(&original.remote_id);
            replacement.href.clone_from(&original.href);
            replacement.etag.clone_from(&original.etag);
            replacement.ical_uid.clone_from(&original.ical_uid);
            replacement.sequence = Some(original.sequence.unwrap_or(0) + 1);
            replacement
                .conference_url
                .clone_from(&original.conference_url);
            if color_change.is_none() {
                replacement
                    .provider_color
                    .clone_from(&original.provider_color);
            }
            let occurrence = draft.occurrence_start_utc.unwrap_or(draft.start_utc);
            before = Some(opened_part(&original, occurrence, draft.scope)?);
            earlier_text.clone_from(&original.raw_ical);
            if calendar.provider == "caldav" {
                caldav_event_revision(&original, occurrence, &replacement, draft.scope)?
            } else {
                scoped_event_revision(&original, occurrence, &replacement, draft.scope)?
            }
        } else {
            snail_core::calendar::ScopedEventMutation {
                master: Some(replacement.clone()),
                ..Default::default()
            }
        };
        let mut ids = Vec::new();
        for (suffix, event) in [
            ("master", &mut mutation.master),
            ("exception", &mut mutation.exception),
            ("successor", &mut mutation.successor),
        ] {
            let Some(event) = event else { continue };
            if event.raw_ical.is_none() || calendar.provider != "caldav" {
                event.raw_ical = Some(serialize_event_after(event, earlier_text.as_deref())?);
            }
            self.name_organizer(&calendar, event)?;
            let event = &*event;
            if calendar.provider == LOCAL_PROVIDER {
                let id = self.store.put_local_event(draft.calendar_id, event)?;
                ids.push(id);
                continue;
            }
            let write = CalendarWrite::Put {
                calendar: calendar.info.clone(),
                base_etag: event.etag.clone(),
                event: event.clone(),
            };
            let id = self.store.queue_calendar_write(
                calendar.account_id,
                draft.calendar_id,
                event,
                &write,
                &format!(
                    "event:{}:{suffix}:{}",
                    event.remote_id,
                    event.sequence.unwrap_or(0)
                ),
                now,
            )?;
            ids.push(id);
        }
        if told == Told::Mail {
            self.tell_guests(
                GuestChange {
                    calendar: &calendar,
                    before: before.as_ref(),
                    after: &replacement,
                    scope: draft.scope,
                    mutation: &mut mutation,
                },
                now,
            );
        }
        if let Some(choice) = color_change {
            let color = if calendar.provider == "google" {
                None
            } else {
                choice
                    .and_then(local_swatch)
                    .map(|swatch| format!("swatch:{swatch}"))
            };
            // When splitting, the earlier occurrences keep their original colour.
            for id in ids.iter().rev().take(1) {
                self.store.set_event_color(*id, color.as_deref())?;
            }
        }
        Ok(ids)
    }

    pub fn delete_event(
        &self,
        event_id: i64,
        occurrence_start_utc: i64,
        scope: EventEditScope,
        now: i64,
    ) -> Result<()> {
        let row = self
            .store
            .event_by_id(event_id)?
            .context("event no longer exists")?;
        let calendar = self
            .store
            .calendar_by_id(row.calendar_id)?
            .context("calendar no longer exists")?;
        if calendar.info.read_only {
            anyhow::bail!("calendar is read-only");
        }
        let original = self.whole_event(&row)?;
        self.remove_event(&calendar, &row, occurrence_start_utc, scope, now)?;
        self.tell_guests_of_removal(&calendar, &original, occurrence_start_utc, scope, now);
        Ok(())
    }

    fn remove_event(
        &self,
        calendar: &snail_core::store::CalendarRow,
        row: &snail_core::store::EventRow,
        occurrence_start_utc: i64,
        scope: EventEditScope,
        now: i64,
    ) -> Result<()> {
        if calendar.provider == LOCAL_PROVIDER {
            return self.delete_local_occurrence(row, occurrence_start_utc, scope);
        }
        let recurring = row.event.rrule.is_some() || row.event.rdate.is_some();
        if recurring && scope != EventEditScope::All {
            let left = if calendar.provider == "caldav" {
                Some(caldav_event_removal(
                    &self.whole_event(row)?,
                    occurrence_start_utc,
                    scope,
                )?)
            } else {
                scoped_event_delete(&self.whole_event(row)?, occurrence_start_utc, scope).master
            };
            if let Some(mut event) = left {
                if calendar.provider != "caldav" {
                    event.raw_ical = Some(serialize_event(&event)?);
                }
                let write = CalendarWrite::Put {
                    calendar: calendar.info.clone(),
                    base_etag: row.event.etag.clone(),
                    event: event.clone(),
                };
                self.store.queue_calendar_write(
                    calendar.account_id,
                    row.calendar_id,
                    &event,
                    &write,
                    &format!(
                        "event:{}:delete-scope:{occurrence_start_utc}",
                        event.remote_id
                    ),
                    now,
                )?;
            }
        } else {
            let mut hidden = row.event.clone();
            hidden.status = Some("cancelled".into());
            let write = CalendarWrite::Delete {
                calendar: calendar.info.clone(),
                event: row.event.clone(),
                base_etag: row.event.etag.clone(),
            };
            self.store.queue_calendar_write(
                calendar.account_id,
                row.calendar_id,
                &hidden,
                &write,
                &format!("event:{}:delete", row.event.remote_id),
                now,
            )?;
        }
        Ok(())
    }

    /// Events matching `text` (C2.2), nearest first, with their calendar. A repeating event
    /// opens at its next occurrence after `now` (or its last within the year before, if it has
    /// ended).
    pub fn search_events(&self, text: &str, now: i64, limit: usize) -> Result<Vec<EventSearchHit>> {
        let hits = self
            .store
            .search_events(text, now, limit.saturating_mul(4))?;
        self.place_search_hits(hits, now, limit)
    }

    pub fn search_reminders(
        &self,
        text: &str,
        limit: usize,
    ) -> Result<Vec<snail_core::store::ReminderSearchHit>> {
        self.store.search_reminders(text, limit)
    }

    pub fn search_event_titles(
        &self,
        text: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<EventSearchHit>> {
        let hits = self
            .store
            .search_event_titles(text, now, limit.saturating_mul(4))?;
        self.place_search_hits(hits, now, limit)
    }

    fn place_search_hits(
        &self,
        stored: Vec<snail_core::store::EventHit>,
        now: i64,
        limit: usize,
    ) -> Result<Vec<EventSearchHit>> {
        if stored.is_empty() {
            return Ok(Vec::new());
        }
        let calendars: HashMap<i64, CalendarListItem> = self
            .list_items()?
            .into_iter()
            .map(|item| (item.id, item))
            .collect();
        let mut hits = Vec::new();
        for hit in stored {
            let Some(calendar) = calendars.get(&hit.calendar_id) else {
                continue;
            };
            let mut start_utc = hit.start_utc;
            let mut end_utc = hit.end_utc;
            if hit.recurring
                && let Some(row) = self.store.event_by_id(hit.event_id)?
            {
                let excluded: HashSet<_> = self
                    .store
                    .cancelled_occurrences(row.id)?
                    .into_iter()
                    .chain(
                        self.store
                            .event_exceptions(row.calendar_id, &row.event.remote_id)?
                            .into_iter()
                            .filter_map(|exception| exception.event.original_start),
                    )
                    .filter_map(|original| original_timestamp(&original))
                    .collect();
                const YEAR: i64 = 366 * 86_400;
                let next = expand_event_between(&row.event, now, now.saturating_add(YEAR))
                    .ok()
                    .and_then(|occurrences| {
                        occurrences
                            .into_iter()
                            .find(|occurrence| !excluded.contains(&occurrence.start_utc))
                    })
                    .or_else(|| {
                        expand_event_between(&row.event, now.saturating_sub(YEAR), now)
                            .ok()
                            .and_then(|occurrences| {
                                occurrences
                                    .into_iter()
                                    .rev()
                                    .find(|occurrence| !excluded.contains(&occurrence.start_utc))
                            })
                    });
                if let Some(next) = next {
                    start_utc = next.start_utc;
                    end_utc = next.end_utc;
                } else if excluded.contains(&start_utc) {
                    continue;
                }
            }
            hits.push(EventSearchHit {
                event_id: hit.event_id,
                title: if hit.title.is_empty() {
                    tr("Untitled event").into()
                } else {
                    hit.title
                },
                location: hit.location,
                start_utc,
                end_utc,
                all_day: hit.all_day,
                recurring: hit.recurring,
                calendar: calendar.name.clone(),
                swatch: calendar.swatch,
            });
        }
        hits.sort_by_key(|hit| (hit.start_utc.abs_diff(now), hit.event_id));
        hits.truncate(limit);
        Ok(hits)
    }

    /// Reminders (C3) live on this computer and need no account; the reminders view works on
    /// the store directly.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn toggle_timeline_reply_mark(&self, id: i64) -> Result<bool> {
        self.store.toggle_message_reply_mark(id)
    }

    pub fn timeline_reply_mark(&self, id: i64) -> bool {
        self.store.message_reply_mark(id).unwrap_or_else(|error| {
            log::warn!("could not read the reply marker: {error:#}");
            false
        })
    }

    pub fn load(
        &self,
        plan: RangePlan,
        local_timezone: &str,
        show_declined: bool,
    ) -> Result<CalendarLoad> {
        let zone: Tz = local_timezone
            .parse()
            .with_context(|| format!("invalid local timezone {local_timezone}"))?;
        let start_utc = local_midnight(plan.load_start, zone)?;
        let end_utc = local_midnight(plan.load_end, zone)?;

        let calendars = self.list_items()?;
        let occurrences = self.load_occurrences(
            start_utc,
            end_utc,
            local_timezone,
            show_declined,
            &calendars,
        )?;
        let reminders = self.store.reminders_in_view(
            &ReminderList::Between(plan.load_start.to_naive(), plan.load_end.to_naive()),
            true,
            plan.visible_start.to_naive(),
            local_timezone,
        )?;
        Ok(CalendarLoad {
            plan,
            local_timezone: local_timezone.into(),
            calendars,
            occurrences,
            reminders,
        })
    }

    fn load_occurrences(
        &self,
        start_utc: i64,
        end_utc: i64,
        local_timezone: &str,
        show_declined: bool,
        calendars: &[CalendarListItem],
    ) -> Result<Vec<CalendarOccurrence>> {
        let calendar_meta: HashMap<_, _> = calendars
            .iter()
            .map(|calendar| (calendar.id, calendar))
            .collect();

        let rows = self
            .store
            .calendar_events_for_range(start_utc, end_utc, true)?;
        let mut overridden: HashMap<i64, HashMap<String, HashSet<i64>>> = HashMap::new();
        if rows
            .iter()
            .any(|row| row.event.rrule.is_some() || row.event.rdate.is_some())
        {
            for (calendar, series, original) in self.store.visible_calendar_overrides()? {
                if let Some(at) = original_timestamp(&original) {
                    overridden
                        .entry(calendar)
                        .or_default()
                        .entry(series)
                        .or_default()
                        .insert(at);
                }
            }
        }

        let responses = self.store.event_responses()?;
        let mut occurrences = Vec::new();
        for row in &rows {
            let response = responses.get(&row.id).map(String::as_str);
            let declined = response == Some("declined");
            if row
                .event
                .status
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("cancelled"))
                || (!show_declined && declined)
            {
                continue;
            }
            let Some(calendar) = calendar_meta.get(&row.calendar_id) else {
                continue;
            };
            let mut excluded = HashSet::new();
            if row.event.recurring_event_id.is_none() {
                excluded.extend(
                    overridden
                        .get(&row.calendar_id)
                        .and_then(|calendar| calendar.get(&row.event.remote_id))
                        .into_iter()
                        .flatten()
                        .copied(),
                );
                for original in self.store.cancelled_occurrences(row.id)? {
                    if let Some(timestamp) = original_timestamp(&original) {
                        excluded.insert(timestamp);
                    }
                }
            }
            let meeting = snail_core::meeting::for_event(&row.event);
            let expanded = match expand_event_between(&row.event, start_utc, end_utc) {
                Ok(expanded) => expanded,
                Err(error) => {
                    log::warn!(
                        "could not expand calendar event {}: {error:#}",
                        row.event.remote_id
                    );
                    continue;
                }
            };
            for occurrence in expanded {
                if excluded.contains(&occurrence.start_utc) {
                    continue;
                }
                let Some(rendered) = render_in_zone(
                    occurrence.start_utc,
                    occurrence.end_utc,
                    row.event.tz.as_deref(),
                    local_timezone,
                    row.event.all_day,
                ) else {
                    continue;
                };
                occurrences.push(CalendarOccurrence {
                    event_id: row.id,
                    occurrence_start_utc: occurrence.start_utc,
                    occurrence_end_utc: occurrence.end_utc,
                    calendar_id: row.calendar_id,
                    calendar_name: calendar.name.clone(),
                    color: calendar.color.clone(),
                    // C2.8: the event's own colour, over its calendar's.
                    swatch: calendar.swatch,
                    event_color: event_color(&row),
                    title: match &occurrence.changed {
                        Some(changed) => changed.summary.clone(),
                        None => row.event.summary.clone(),
                    }
                    .unwrap_or_else(|| tr("Untitled event").into()),
                    location: match occurrence.changed {
                        Some(changed) => changed.location,
                        None => row.event.location.clone(),
                    },
                    timezone: row.event.tz.clone(),
                    rendered,
                    meeting: meeting.clone(),
                    declined,
                    accepted: !matches!(response, Some(status) if status != "accepted"),
                    recurring: row.event.rrule.is_some() || row.event.rdate.is_some(),
                });
            }
        }
        occurrences.sort_by_key(|event| {
            (
                event.rendered.local_date,
                event.rendered.local_start_minute,
                event.event_id,
                event.occurrence_start_utc,
            )
        });
        Ok(occurrences)
    }
}

/// The part of an event that was opened and is about to be changed: one occurrence, or the
/// series as seen from the opened occurrence.
fn opened_part(
    event: &CalendarEvent,
    occurrence: i64,
    scope: EventEditScope,
) -> Result<CalendarEvent> {
    if scope == EventEditScope::This
        && let Some(changed) = caldav_occurrence(event, occurrence)?
    {
        return Ok(changed);
    }
    let mut part = event.clone();
    let length = event
        .end_utc
        .zip(event.start_utc)
        .map_or(3600, |(end, start)| end - start);
    part.start_utc = Some(occurrence);
    part.end_utc = Some(occurrence.saturating_add(length));
    Ok(part)
}

fn follow_up_due(
    end_utc: i64,
    all_day: bool,
    timezone: &str,
) -> Option<snail_core::reminders::Due> {
    use snail_core::reminders::Due;
    let round_up = if all_day {
        end_utc
    } else {
        end_utc.saturating_add((60 - end_utc.rem_euclid(60)) % 60)
    };
    let end = DateTime::from_timestamp(round_up, 0)?;
    if all_day {
        // The exclusive end of an all-day event is the next civil date.
        return Some(Due::on(end.date_naive()));
    }
    let zone: Tz = timezone.parse().ok()?;
    let at = end.with_timezone(&zone);
    Some(Due {
        date: at.date_naive(),
        minute: Some((at.hour() * 60 + at.minute()) as u16),
        tz: Some(zone.name().into()),
    })
}

fn local_midnight(date: CivilDate, zone: Tz) -> Result<i64> {
    let naive = date
        .to_naive()
        .and_hms_opt(0, 0, 0)
        .context("invalid local midnight")?;
    zone.from_local_datetime(&naive)
        .earliest()
        .context("local midnight does not exist")
        .map(|date| date.timestamp())
}

fn original_timestamp(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp())
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| date.and_utc().timestamp())
        })
        .or_else(|| value.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_instance_identity_accepts_google_date_shapes() {
        assert_eq!(
            original_timestamp("2026-08-13T09:00:00-05:00"),
            DateTime::parse_from_rfc3339("2026-08-13T09:00:00-05:00")
                .ok()
                .map(|date| date.timestamp())
        );
        assert_eq!(
            original_timestamp("2026-08-13"),
            NaiveDate::from_ymd_opt(2026, 8, 13)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .map(|date| date.and_utc().timestamp())
        );
    }

    #[test]
    fn buffered_date_bounds_respect_dst_midnights() {
        let zone: Tz = "America/Chicago".parse().unwrap();
        let first = local_midnight(CivilDate::new(2026, 3, 8).unwrap(), zone).unwrap();
        let next = local_midnight(CivilDate::new(2026, 3, 9).unwrap(), zone).unwrap();
        assert_eq!(next - first, 23 * 60 * 60);
    }
}
