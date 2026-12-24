//! Calendar without an account (backlog-calendar C1): local calendars, subscriptions, moving and
//! copying events between calendars, ICS import and export, and exporting everything.

use snail_ui::tr;
use snail_ui::words::tr;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;

use snail_core::calendar::{
    CalendarAttendee, CalendarEvent, CalendarReminder, CalendarWrite, EventEditScope,
    ScopedEventMutation, nearest_swatch, scoped_event_delete,
};
use snail_core::ical::{
    ParsedCalendar, caldav_series_with, expand_event_between, parse_calendar_file,
    serialize_calendar, serialize_event_after,
};
use snail_core::store::{
    AttendeeRow, CalendarRow, EventRow, LOCAL_PROVIDER, ReminderKind, SUBSCRIPTION_PROVIDER,
};
use snail_services::calendar_management;
use snail_services::calendar_subscriptions::{self, SubscriptionReport};
use snail_ui::calendar::CivilDate;

use super::invitations::GuestChange;
use super::{CalendarListItem, CalendarModel};

/// The calendar a new user starts with when nothing is connected (C1.2).
pub const STANDALONE_CALENDAR_NAME: &str = "Personal";
/// What the sidebar calls the calendars kept on this computer.
pub const LOCAL_GROUP: &str = "On this computer";

/// Where a calendar's events live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarKind {
    /// On this computer only.
    Local,
    /// Read from an address and refreshed (C1.5).
    Subscription,
    /// Synced with an account's provider.
    Provider,
}

impl CalendarKind {
    fn of(provider: &str) -> Self {
        match provider {
            LOCAL_PROVIDER => Self::Local,
            SUBSCRIPTION_PROVIDER => Self::Subscription,
            _ => Self::Provider,
        }
    }
}

/// A calendar file read and checked, waiting for the user to pick where it goes (C1.4).
#[derive(Clone, Debug)]
pub struct ImportPreview {
    pub path: PathBuf,
    pub parsed: ParsedCalendar,
}

impl ImportPreview {
    /// Events the user would see: masters, not the moved occurrences of a series.
    pub fn event_count(&self) -> usize {
        self.parsed
            .events
            .iter()
            .filter(|event| event.recurring_event_id.is_none())
            .count()
    }

    /// The file's own name for itself, or its file name.
    pub fn suggested_name(&self) -> String {
        self.parsed.name.clone().unwrap_or_else(|| {
            self.path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| tr("Imported").into())
        })
    }
}

/// The days an export covers, both included. A missing side is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportRange {
    pub from: Option<CivilDate>,
    pub to: Option<CivilDate>,
    /// Where the days begin and end for events with a time.
    pub timezone: String,
}

impl ExportRange {
    fn bounds(&self, all_day: bool) -> Result<(i64, i64)> {
        // All-day events are stored on UTC midnights, wherever the user is.
        let zone = if all_day {
            chrono_tz::UTC
        } else {
            self.timezone.parse().unwrap_or(chrono_tz::UTC)
        };
        let start = match self.from {
            Some(date) => super::local_midnight(date, zone)?,
            None => i64::MIN,
        };
        let end = match self.to {
            Some(date) => super::local_midnight(date.add_days(1), zone)?,
            None => i64::MAX,
        };
        Ok((start, end))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportTarget {
    Calendar(i64),
    NewCalendar(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportReport {
    pub calendar_id: i64,
    pub added: usize,
    /// Events whose UID was already in the calendar, so importing a file twice adds nothing.
    pub duplicates: usize,
    /// Events the file had that could not be read.
    pub skipped: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportReport {
    pub folder: PathBuf,
    pub calendars: usize,
    pub events: usize,
    pub tasks: usize,
}

#[derive(Serialize)]
struct TaskExport<'a> {
    title: &'a str,
    notes: Option<&'a str>,
    due: Option<String>,
    start: Option<&'a snail_core::reminders::Due>,
    done: bool,
    created: Option<String>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// An id no other event has: time, process and a counter.
fn fresh_id(now: i64) -> String {
    format!(
        "{now}-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

/// Give a series (master and its moved occurrences) new store identities, keeping the links
/// between them. With `new_uid` the copy is a different event to every calendar app too.
fn fresh_identities(events: &mut [CalendarEvent], new_uid: bool, now: i64) {
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut uids: HashMap<String, String> = HashMap::new();
    for event in events.iter_mut() {
        if event.recurring_event_id.is_none() {
            ids.insert(event.remote_id.clone(), format!("local-{}", fresh_id(now)));
        }
    }
    for event in events.iter_mut() {
        event.remote_id = match &event.recurring_event_id {
            None => ids[&event.remote_id].clone(),
            Some(_) => format!("local-{}", fresh_id(now)),
        };
        if let Some(series) = &event.recurring_event_id
            && let Some(new_series) = ids.get(series)
        {
            event.recurring_event_id = Some(new_series.clone());
        }
        if new_uid && let Some(uid) = &event.ical_uid {
            let replacement = uids
                .entry(uid.clone())
                .or_insert_with(|| format!("{}@snail.local", fresh_id(now)))
                .clone();
            event.ical_uid = Some(replacement);
        }
        event.href = None;
        event.etag = None;
        event.status = None;
    }
}

pub(super) fn calendar_reminder(kind: &ReminderKind) -> CalendarReminder {
    match *kind {
        ReminderKind::MinutesBefore(value) => CalendarReminder::MinutesBefore(value),
        ReminderKind::SameDayMinute(value) => CalendarReminder::SameDayMinute(value),
        ReminderKind::Absolute(value) => CalendarReminder::Absolute(value),
    }
}

pub(super) fn reminder_kind(reminder: &CalendarReminder) -> ReminderKind {
    match *reminder {
        CalendarReminder::MinutesBefore(value) => ReminderKind::MinutesBefore(value),
        CalendarReminder::SameDayMinute(value) => ReminderKind::SameDayMinute(value),
        CalendarReminder::Absolute(value) => ReminderKind::Absolute(value),
    }
}

pub(super) fn calendar_attendee(attendee: &AttendeeRow) -> CalendarAttendee {
    CalendarAttendee {
        email: attendee.email.clone(),
        display_name: attendee.display_name.clone(),
        role: attendee.role.clone(),
        status: attendee.status.clone(),
        is_self: attendee.is_self,
    }
}

/// Guests read from an event's text, in the shape of the stored ones.
pub(super) fn attendee_rows(
    guests: &[CalendarAttendee],
    known: &[AttendeeRow],
) -> Vec<AttendeeRow> {
    guests
        .iter()
        .map(|guest| AttendeeRow {
            id: 0,
            event_id: 0,
            email: guest.email.clone(),
            display_name: guest.display_name.clone(),
            role: guest.role.clone(),
            status: guest.status.clone(),
            is_self: guest.is_self
                || known
                    .iter()
                    .any(|row| row.is_self && row.email.eq_ignore_ascii_case(&guest.email)),
        })
        .collect()
}

fn rfc3339(epoch: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp(epoch, 0).map(|date| date.to_rfc3339())
}

/// A name that is safe as a file name on every system.
fn file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        tr("Calendar").into()
    } else {
        cleaned
    }
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

impl CalendarModel {
    /// Every calendar for the sidebar, grouped by account, with how each can be changed.
    pub(super) fn list_items(&self) -> Result<Vec<CalendarListItem>> {
        let mut items = Vec::new();
        for account in self.store.accounts()? {
            let group = match account.kind.as_str() {
                "local" => tr(LOCAL_GROUP).to_string(),
                // "me · dav.example.com" rather than the address with the username in it.
                "caldav" => account
                    .display_name
                    .clone()
                    .unwrap_or_else(|| account.address.clone()),
                _ => account.address.clone(),
            };
            for calendar in self.store.calendars_for_account(account.id)? {
                let kind = CalendarKind::of(&calendar.provider);
                let error = match kind {
                    CalendarKind::Subscription => self
                        .store
                        .calendar_subscription(calendar.id)?
                        .and_then(|subscription| subscription.error),
                    _ => None,
                };
                // C2.10: Google's own birthday calendar, read-only, in the birthdays colour.
                let birthdays = calendar.provider == "google"
                    && snail_core::providers::google_calendar::is_birthday_calendar(
                        &calendar.info.remote_id,
                    );
                let guest_mail = self.guest_mail(&calendar);
                items.push(CalendarListItem {
                    id: calendar.id,
                    name: if birthdays {
                        tr("Birthdays").into()
                    } else {
                        calendar.info.name.unwrap_or_else(|| tr("Calendar").into())
                    },
                    color: calendar
                        .info
                        .color
                        .clone()
                        .unwrap_or_else(|| "#2c5fb8".into()),
                    visible: calendar.visible,
                    event_count: calendar.event_count,
                    supports_scheduling: calendar.info.supports_scheduling,
                    guest_mail,
                    google_colors: calendar.provider == "google" && !birthdays,
                    swatch: calendar.swatch.unwrap_or(if birthdays {
                        3
                    } else {
                        calendar
                            .info
                            .color
                            .as_deref()
                            .and_then(nearest_swatch)
                            .unwrap_or(calendar.id.rem_euclid(5) as u8)
                    }),
                    read_only: calendar.info.read_only || birthdays,
                    kind,
                    group: group.clone(),
                    error,
                });
            }
        }
        Ok(items)
    }

    /// With no calendar to write to, Calendar still works: it keeps a Personal calendar on this
    /// computer (C1.2). Returns the calendar made, if one was.
    pub fn ensure_standalone_calendar(&self, now: i64) -> Result<Option<i64>> {
        if self
            .store
            .all_calendars()?
            .iter()
            .any(|calendar| !calendar.info.read_only)
        {
            return Ok(None);
        }
        self.store
            .create_local_calendar(tr(STANDALONE_CALENDAR_NAME), Some(1), now)
            .map(Some)
    }

    /// Whether the user runs Calendar without an account: nothing connected, but calendars kept
    /// on this computer. Snail then opens on Calendar rather than the connect screen.
    pub fn standalone_in_use(&self) -> bool {
        let no_mail = self.store.accounts().is_ok_and(|accounts| {
            accounts
                .iter()
                .all(|account| matches!(account.kind.as_str(), "local" | "caldav"))
        });
        no_mail
            && self
                .store
                .all_calendars()
                .is_ok_and(|calendars| !calendars.is_empty())
    }

    pub fn create_calendar(&self, name: &str, swatch: Option<u8>, now: i64) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            bail!("A calendar needs a name.");
        }
        self.store.create_local_calendar(name, swatch, now)
    }

    /// The accounts a calendar can be made in, besides this computer.
    pub fn calendar_accounts(&self) -> Vec<(i64, String)> {
        self.store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .filter(|account| calendar_management::can_create(&account.kind))
            .map(|account| {
                let shown = (account.kind == "caldav")
                    .then_some(account.display_name)
                    .flatten();
                (account.id, shown.unwrap_or(account.address))
            })
            .collect()
    }

    /// Delete a local calendar or end a subscription.
    pub fn delete_calendar(&self, calendar_id: i64) -> Result<()> {
        self.store.delete_local_calendar(calendar_id)
    }

    /// Subscribe to a calendar address (C1.5), named `name` or as the feed names itself.
    /// Returns the calendar's id.
    pub fn subscribe(&self, address: &str, name: Option<&str>, now: i64) -> Result<i64> {
        let fetcher = self
            .fetcher
            .as_ref()
            .context("Snail has no network client")?;
        calendar_subscriptions::subscribe(&self.store, fetcher, address, name, now)
    }

    /// Refresh subscriptions that are due, or all of them with `force`.
    pub fn refresh_subscriptions(&self, now: i64, force: bool) -> Vec<SubscriptionReport> {
        match &self.fetcher {
            Some(fetcher) => calendar_subscriptions::refresh_due(&self.store, fetcher, now, force),
            None => Vec::new(),
        }
    }

    /// Refresh one subscription now.
    pub fn refresh_subscription(&self, calendar_id: i64, now: i64) -> Result<SubscriptionReport> {
        let fetcher = self
            .fetcher
            .as_ref()
            .context("Snail has no network client")?;
        let subscription = self
            .store
            .calendar_subscription(calendar_id)?
            .context("That calendar is not a subscription.")?;
        Ok(calendar_subscriptions::refresh_one(
            &self.store,
            fetcher,
            &subscription,
            now,
        ))
    }

    fn writable_calendar(&self, calendar_id: i64) -> Result<CalendarRow> {
        let calendar = self
            .store
            .calendar_by_id(calendar_id)?
            .context("That calendar no longer exists.")?;
        if calendar.info.read_only {
            bail!("That calendar is read-only.");
        }
        Ok(calendar)
    }

    /// Put new events into a calendar: straight in for a local one, queued for the provider
    /// otherwise. The events must already have identities of their own in that calendar, and a
    /// series' master must come before its occurrences. Of an earlier text only the organizer
    /// is kept. Returns the stored ids in order.
    pub(super) fn add_events(
        &self,
        calendar: &CalendarRow,
        events: Vec<CalendarEvent>,
        now: i64,
    ) -> Result<Vec<i64>> {
        let mut ready: Vec<CalendarEvent> = Vec::new();
        for mut event in events {
            event.raw_ical = Some(serialize_event_after(&event, event.raw_ical.as_deref())?);
            self.name_organizer(calendar, &mut event)?;
            if calendar.provider == "caldav"
                && let Some(series) = &event.recurring_event_id
                && let Some(master) = ready.iter_mut().find(|other| other.remote_id == *series)
            {
                // On such a server a series and its changed occurrences are one resource.
                *master = caldav_series_with(master, event.raw_ical.as_deref().unwrap_or(""))?;
                continue;
            }
            ready.push(event);
        }
        let mut ids = Vec::new();
        for event in ready {
            let id = if calendar.provider == LOCAL_PROVIDER {
                self.store.put_local_event(calendar.id, &event)?
            } else {
                let write = CalendarWrite::Put {
                    calendar: calendar.info.clone(),
                    base_etag: None,
                    event: event.clone(),
                };
                self.store.queue_calendar_write(
                    calendar.account_id,
                    calendar.id,
                    &event,
                    &write,
                    &format!("event:{}:add", event.remote_id),
                    now,
                )?
            };
            ids.push(id);
        }
        Ok(ids)
    }

    /// Move an event (its whole series) to another calendar, or copy it there (C1.7). A copy
    /// is a new event: new UID, no attendees, so nobody is invited twice. Returns the new id.
    pub fn move_event(
        &self,
        event_id: i64,
        target_calendar_id: i64,
        copy: bool,
        now: i64,
    ) -> Result<i64> {
        let row = self
            .store
            .event_by_id(event_id)?
            .context("That event no longer exists.")?;
        // An occurrence moves with its series.
        let row = match &row.event.recurring_event_id {
            Some(series) => self
                .store
                .events_in_calendar(row.calendar_id)?
                .into_iter()
                .find(|candidate| {
                    candidate.event.remote_id == *series
                        && candidate.event.recurring_event_id.is_none()
                })
                .unwrap_or(row),
            None => row,
        };
        if row.calendar_id == target_calendar_id && !copy {
            return Ok(row.id);
        }
        let source = self
            .store
            .calendar_by_id(row.calendar_id)?
            .context("That calendar no longer exists.")?;
        if !copy && source.info.read_only {
            bail!("Events in a read-only calendar can only be copied.");
        }
        let target = self.writable_calendar(target_calendar_id)?;

        let exceptions = self
            .store
            .event_exceptions(row.calendar_id, &row.event.remote_id)?;
        // Master first, so the occurrences have a series to point at.
        let mut series = Vec::with_capacity(exceptions.len() + 1);
        for stored in std::iter::once(&row).chain(exceptions.iter()) {
            series.push(self.whole_event(stored)?);
        }
        if source.provider == "caldav"
            && let Some(text) = row.event.raw_ical.as_deref()
            && text.contains("RECURRENCE-ID")
        {
            for mut changed in parse_calendar_file(text)?.events {
                if changed.recurring_event_id.is_some() {
                    changed.recurring_event_id = Some(row.event.remote_id.clone());
                    series.push(changed);
                }
            }
        }
        for event in &mut series {
            if copy {
                event.attendees.clear();
            } else if source.provider == "google" && target.provider != "google" {
                // Google has the organizer among the guests; the others name them on their own.
                let host = event.attendees.iter().find(|guest| guest.role == "chair");
                match host.map(|guest| guest.email.clone()) {
                    Some(host) => event.raw_ical = Some(format!("ORGANIZER:mailto:{host}\r\n")),
                    // Unknown until the next sync. Guests nobody invited must not get mail.
                    None => event.attendees.clear(),
                }
            }
        }
        fresh_identities(&mut series, copy, now);
        let ids = self.add_events(&target, series, now)?;
        if !copy {
            self.remove_series(&source, &row, now)?;
        }
        let id = ids.first().copied().context("nothing was moved")?;
        if !copy
            && source.info.supports_scheduling
            && !target.info.supports_scheduling
            && let Some(moved) = self.store.event_by_id(id)?
        {
            // The server they were invited by calls the event off, so they are invited anew.
            let moved = self.whole_event(&moved)?;
            self.tell_guests(
                GuestChange {
                    calendar: &target,
                    before: None,
                    after: &moved,
                    scope: EventEditScope::All,
                    mutation: &mut ScopedEventMutation {
                        master: Some(moved.clone()),
                        ..Default::default()
                    },
                },
                now,
            );
        }
        Ok(id)
    }

    /// Take a whole series out of a calendar: gone at once from a local one, queued for the
    /// provider otherwise.
    fn remove_series(&self, calendar: &CalendarRow, row: &EventRow, now: i64) -> Result<()> {
        if calendar.provider == LOCAL_PROVIDER {
            return self.store.delete_local_event(row.id);
        }
        let mut hidden = row.event.clone();
        hidden.status = Some("cancelled".into());
        let write = CalendarWrite::Delete {
            calendar: calendar.info.clone(),
            event: row.event.clone(),
            base_etag: row.event.etag.clone(),
        };
        self.store.queue_calendar_write(
            calendar.account_id,
            calendar.id,
            &hidden,
            &write,
            &format!("event:{}:delete:{now}", row.event.remote_id),
            now,
        )?;
        Ok(())
    }

    /// Delete from a local calendar. A moved occurrence is struck from its series too, or the
    /// series would show it again at its old time; "this and following" also drops the moved
    /// occurrences after the cut.
    pub(super) fn delete_local_occurrence(
        &self,
        row: &EventRow,
        occurrence_start_utc: i64,
        scope: EventEditScope,
    ) -> Result<()> {
        let (master, occurrence) = match &row.event.recurring_event_id {
            Some(series) => {
                let master = self
                    .store
                    .events_in_calendar(row.calendar_id)?
                    .into_iter()
                    .find(|candidate| {
                        candidate.event.remote_id == *series
                            && candidate.event.recurring_event_id.is_none()
                    });
                let original = row
                    .event
                    .original_start
                    .as_deref()
                    .and_then(super::original_timestamp)
                    .unwrap_or(occurrence_start_utc);
                (master, original)
            }
            None => (Some(row.clone()), occurrence_start_utc),
        };
        let Some(master) = master else {
            return self.store.delete_local_event(row.id);
        };
        let recurring = master.event.rrule.is_some() || master.event.rdate.is_some();
        if !recurring || scope == EventEditScope::All {
            return self.store.delete_local_event(master.id);
        }
        let series = self.whole_event(&master)?;
        if let Some(mut event) = scoped_event_delete(&series, occurrence, scope).master {
            event.raw_ical = Some(serialize_event_after(&event, series.raw_ical.as_deref())?);
            self.store.put_local_event(master.calendar_id, &event)?;
        }
        for exception in self
            .store
            .event_exceptions(master.calendar_id, &master.event.remote_id)?
        {
            let original = exception
                .event
                .original_start
                .as_deref()
                .and_then(super::original_timestamp);
            let gone = match scope {
                EventEditScope::ThisAndFuture => original.is_some_and(|at| at >= occurrence),
                _ => original == Some(occurrence),
            };
            if gone {
                self.store.delete_local_event(exception.id)?;
            }
        }
        Ok(())
    }

    /// Read a calendar file to show what it holds before anything is imported (C1.4).
    pub fn read_import(&self, path: &Path) -> Result<ImportPreview> {
        let metadata = std::fs::metadata(path)
            .with_context(|| tr!("Snail couldn't open {path}", path = path.display()))?;
        if metadata.len() > snail_core::ical::MAX_CALENDAR_FILE_BYTES as u64 {
            bail!("That file is too large to be a calendar.");
        }
        let bytes = std::fs::read(path)
            .with_context(|| tr!("Snail couldn't read {path}", path = path.display()))?;
        self.read_import_bytes(path, &bytes)
    }

    /// The same preview for a calendar that is already in memory, such as a mail attachment.
    /// `name` is only its file name; nothing is read from disk.
    pub fn read_import_bytes(&self, name: &Path, bytes: &[u8]) -> Result<ImportPreview> {
        if bytes.len() > snail_core::ical::MAX_CALENDAR_FILE_BYTES {
            bail!("That file is too large to be a calendar.");
        }
        let parsed = parse_calendar_file(&String::from_utf8_lossy(bytes))?;
        Ok(ImportPreview {
            path: name.to_path_buf(),
            parsed,
        })
    }

    /// Import a file read with [`Self::read_import`]. Events whose UID the calendar already has
    /// are skipped, so importing the same file twice adds nothing.
    pub fn import(
        &self,
        preview: &ImportPreview,
        target: &ImportTarget,
        now: i64,
    ) -> Result<ImportReport> {
        let calendar_id = match target {
            ImportTarget::Calendar(id) => *id,
            ImportTarget::NewCalendar(name) => self.create_calendar(name, None, now)?,
        };
        let calendar = self.writable_calendar(calendar_id)?;
        let existing = self.store.calendar_uids(calendar_id)?;
        let duplicate = |event: &CalendarEvent| {
            event
                .ical_uid
                .as_ref()
                .is_some_and(|uid| existing.contains(uid))
        };
        let duplicates = preview
            .parsed
            .events
            .iter()
            .filter(|event| event.recurring_event_id.is_none() && duplicate(event))
            .count();
        let mut events: Vec<CalendarEvent> = preview
            .parsed
            .events
            .iter()
            .filter(|event| !duplicate(event))
            .cloned()
            .collect();
        // A series' master goes in before the occurrences that point at it.
        events.sort_by_key(|event| event.recurring_event_id.is_some());
        let added = events
            .iter()
            .filter(|event| event.recurring_event_id.is_none())
            .count();
        if calendar.provider != LOCAL_PROVIDER {
            // A provider makes its own identities; the UIDs stay so the events stay themselves.
            fresh_identities(&mut events, false, now);
            // Google and CalDAV servers email the guests of an event they are given. Importing a
            // file is not inviting anyone.
            for event in &mut events {
                event.attendees.clear();
            }
        }
        self.add_events(&calendar, events, now)?;
        Ok(ImportReport {
            calendar_id,
            added,
            duplicates,
            skipped: preview.parsed.skipped,
        })
    }

    /// One calendar as an ICS file, or only what happens in `range`. Returns how many events it
    /// holds.
    pub fn export_calendar(
        &self,
        calendar_id: i64,
        range: Option<&ExportRange>,
        path: &Path,
    ) -> Result<usize> {
        let (text, count) = self.calendar_ics(calendar_id, range)?;
        std::fs::write(path, text)
            .with_context(|| tr!("Snail couldn't write {path}", path = path.display()))?;
        Ok(count)
    }

    /// A repeating event with any occurrence in the range is exported as its whole series: cutting
    /// the rule would change what the event is.
    fn calendar_ics(
        &self,
        calendar_id: i64,
        range: Option<&ExportRange>,
    ) -> Result<(String, usize)> {
        let calendar = self
            .store
            .calendar_by_id(calendar_id)?
            .context("That calendar no longer exists.")?;
        let mut rows = self.store.events_in_calendar(calendar_id)?;
        if let Some(range) = range {
            // A series counts if its rule, or an occurrence moved into the range, falls inside.
            let mut kept = HashSet::new();
            for row in &rows {
                let (start, end) = range.bounds(row.event.all_day)?;
                if !expand_event_between(&row.event, start, end)?.is_empty() {
                    let series = row.event.recurring_event_id.as_ref();
                    kept.insert(series.unwrap_or(&row.event.remote_id).clone());
                }
            }
            rows.retain(|row| {
                let series = row.event.recurring_event_id.as_ref();
                kept.contains(series.unwrap_or(&row.event.remote_id))
            });
        }
        let events: Vec<CalendarEvent> = rows
            .into_iter()
            .filter(|row| {
                !row.event
                    .status
                    .as_deref()
                    .is_some_and(|status| status.eq_ignore_ascii_case("cancelled"))
            })
            .map(|row| -> Result<CalendarEvent> {
                let mut event = row.event;
                event.reminders = self
                    .store
                    .reminders_for_event(row.id)?
                    .iter()
                    .map(|reminder| calendar_reminder(&reminder.kind))
                    .collect();
                event.attendees = self
                    .store
                    .attendees_for_event(row.id)?
                    .iter()
                    .map(calendar_attendee)
                    .collect();
                Ok(event)
            })
            .collect::<Result<_>>()?;
        let count = events
            .iter()
            .filter(|event| event.recurring_event_id.is_none())
            .count();
        Ok((
            serialize_calendar(calendar.info.name.as_deref(), &events)?,
            count,
        ))
    }

    /// Everything in Calendar, in files any app can read (C1.8): one ICS file per calendar, and
    /// reminders as JSON and CSV. Written into a new folder inside `parent`.
    pub fn export_everything(&self, parent: &Path, now: i64) -> Result<ExportReport> {
        let stamp = DateTime::<Utc>::from_timestamp(now, 0)
            .map(|date| date.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let mut folder = parent.join(tr!("Snail calendar export {stamp}", stamp = stamp));
        let mut counter = 2;
        while folder.exists() {
            folder = parent.join(tr!(
                "Snail calendar export {stamp} ({counter})",
                stamp = stamp,
                counter = counter
            ));
            counter += 1;
        }
        std::fs::create_dir_all(&folder)
            .with_context(|| tr!("Snail couldn't make {folder}", folder = folder.display()))?;

        let mut used = HashMap::<String, usize>::new();
        let mut events = 0;
        let calendars = self.store.all_calendars()?;
        for calendar in &calendars {
            let (text, count) = self.calendar_ics(calendar.id, None)?;
            let base = file_name(calendar.info.name.as_deref().unwrap_or(tr("Calendar")));
            let seen = used.entry(base.to_lowercase()).or_insert(0);
            *seen += 1;
            let name = if *seen == 1 {
                format!("{base}.ics")
            } else {
                format!("{base} ({seen}).ics")
            };
            std::fs::write(folder.join(name), text)?;
            events += count;
        }

        let reminders = self
            .store
            .reminders(&snail_core::store::ReminderList::All, true)?;
        let exported: Vec<TaskExport> = reminders
            .iter()
            .map(|reminder| TaskExport {
                title: &reminder.title,
                notes: reminder.notes.as_deref(),
                due: reminder.due.as_ref().map(|due| match due.minute {
                    Some(minute) => format!(
                        "{}T{:02}:{:02}",
                        due.date.format("%Y-%m-%d"),
                        minute / 60,
                        minute % 60
                    ),
                    None => due.date.format("%Y-%m-%d").to_string(),
                }),
                start: reminder.start.as_ref(),
                done: reminder.is_done(),
                created: rfc3339(reminder.created_at),
            })
            .collect();
        std::fs::write(
            folder.join("reminders.json"),
            serde_json::to_string_pretty(&exported)?,
        )?;
        let mut csv = String::from("title,notes,due,done,created,start,start_time_zone\r\n");
        for task in &exported {
            csv.push_str(&format!(
                "{},{},{},{},{},{},{}\r\n",
                csv_field(task.title),
                csv_field(task.notes.unwrap_or_default()),
                task.due.as_deref().unwrap_or_default(),
                task.done,
                task.created.as_deref().unwrap_or_default(),
                task.start
                    .map(|start| match start.minute {
                        Some(minute) =>
                            format!("{}T{:02}:{:02}", start.date, minute / 60, minute % 60),
                        None => start.date.to_string(),
                    })
                    .unwrap_or_default(),
                csv_field(
                    task.start
                        .and_then(|start| start.tz.as_deref())
                        .unwrap_or_default()
                ),
            ));
        }
        std::fs::write(folder.join("reminders.csv"), csv)?;
        Ok(ExportReport {
            folder,
            calendars: calendars.len(),
            events,
            tasks: exported.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use snail_core::store::Store;

    use snail_ui::calendar::CivilDate;

    use super::*;
    use crate::calendar_model::EventDraft;

    fn model() -> CalendarModel {
        CalendarModel::new(Arc::new(Store::open_in_memory().unwrap()))
    }

    fn draft(calendar_id: i64, title: &str, start: i64) -> EventDraft {
        EventDraft {
            event_id: None,
            occurrence_start_utc: None,
            calendar_id,
            title: title.into(),
            location: String::new(),
            notes: String::new(),
            start_utc: start,
            end_utc: start + 3600,
            all_day: false,
            timezone: "Europe/London".into(),
            rrule: None,
            reminders: vec![ReminderKind::MinutesBefore(10)],
            attendees: Vec::new(),
            scope: EventEditScope::All,
        }
    }

    const MONDAY_9AM: i64 = 1_798_189_200; // 2026-12-14 09:00 UTC

    #[test]
    fn a_follow_up_is_linked_to_the_occurrence_and_due_when_it_ends() {
        let model = model();
        let calendar = model.ensure_standalone_calendar(0).unwrap().unwrap();
        let mut event = draft(calendar, "Standup", MONDAY_9AM);
        event.rrule = Some("FREQ=WEEKLY;COUNT=3".into());
        let event_id = model.save_event(&event, 1).unwrap()[0];
        let occurrence = MONDAY_9AM + 7 * 86_400;
        let (id, title, due) = model
            .capture_event_reminder(event_id, occurrence, "America/Chicago", 2)
            .unwrap();
        assert_eq!(title, "Send notes from Standup");
        assert_eq!(
            due.unwrap().instant("America/Chicago"),
            Some(occurrence + 3600)
        );
        let reminder = model.store.reminder(id).unwrap().unwrap();
        assert_eq!(reminder.event_id, Some(event_id));
        assert_eq!(reminder.event_occurrence_start, Some(occurrence));
    }

    #[test]
    fn event_search_jumps_to_a_real_occurrence_after_a_cancellation() {
        let model = model();
        let calendar = model.ensure_standalone_calendar(0).unwrap().unwrap();
        let mut event = draft(calendar, "Weekly review", MONDAY_9AM);
        event.rrule = Some("FREQ=WEEKLY;COUNT=6".into());
        let id = model.save_event(&event, 10).unwrap()[0];
        let second = MONDAY_9AM + 7 * 86_400;
        model
            .delete_event(id, second, EventEditScope::This, 11)
            .unwrap();
        let hits = model
            .search_event_titles("weekly review", second - 3_600, 5)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].start_utc, second + 7 * 86_400);
    }

    #[test]
    fn local_event_colours_stay_local_and_can_be_reset() {
        let model = model();
        let calendar = model.ensure_standalone_calendar(0).unwrap().unwrap();
        let event = draft(calendar, "Review", MONDAY_9AM);
        let id = model
            .save_event_with_color(&event, Some(Some(4)), 10)
            .unwrap()[0];
        let details = model.event_details(id, MONDAY_9AM).unwrap().unwrap();
        assert_eq!(details.color, Some(4));
        model
            .save_event_with_color(&details.draft, Some(None), 11)
            .unwrap();
        assert_eq!(
            model.event_details(id, MONDAY_9AM).unwrap().unwrap().color,
            None
        );
        assert!(model.store.pending_ops(10).unwrap().is_empty());
    }

    #[test]
    fn a_new_user_gets_a_personal_calendar_that_saves_without_an_account() {
        let model = model();
        let id = model.ensure_standalone_calendar(0).unwrap().unwrap();
        assert_eq!(model.ensure_standalone_calendar(0).unwrap(), None);
        let calendars = model.calendars();
        assert_eq!(calendars.len(), 1);
        assert_eq!(calendars[0].name, STANDALONE_CALENDAR_NAME);
        assert_eq!(calendars[0].kind, CalendarKind::Local);
        assert_eq!(calendars[0].group, LOCAL_GROUP);

        let ids = model
            .save_event(&draft(id, "Dentist", MONDAY_9AM), 10)
            .unwrap();
        // Nothing is queued for a provider: there is none.
        assert!(model.store.pending_ops(10).unwrap().is_empty());
        let row = model.store.event_by_id(ids[0]).unwrap().unwrap();
        assert_eq!(row.event.summary.as_deref(), Some("Dentist"));
        assert!(row.event.raw_ical.is_some());

        model
            .delete_event(ids[0], MONDAY_9AM, EventEditScope::All, 20)
            .unwrap();
        assert!(model.store.event_by_id(ids[0]).unwrap().is_none());
    }

    fn occurrences_in(model: &CalendarModel, calendar_id: i64) -> Vec<i64> {
        let plan = snail_ui::calendar::range_plan(
            snail_ui::calendar::CalendarView::Month,
            CivilDate::new(2026, 12, 20).unwrap(),
        );
        model
            .load(plan, "Europe/London", true)
            .unwrap()
            .occurrences
            .iter()
            .filter(|occurrence| occurrence.calendar_id == calendar_id)
            .map(|occurrence| occurrence.occurrence_start_utc)
            .collect()
    }

    #[test]
    fn events_move_and_copy_between_local_calendars() {
        const WEEK: i64 = 7 * 86_400;
        let model = model();
        let home = model.create_calendar("Home", Some(4), 0).unwrap();
        let work = model.create_calendar("Work", Some(2), 0).unwrap();
        let mut weekly = draft(home, "Gym", MONDAY_9AM);
        weekly.rrule = Some("FREQ=WEEKLY;COUNT=4".into());
        let id = model.save_event(&weekly, 1).unwrap()[0];
        // Move the second occurrence an hour later: a series with an exception.
        let mut moved = model
            .event_details(id, MONDAY_9AM + WEEK)
            .unwrap()
            .unwrap()
            .draft;
        moved.start_utc += 3600;
        moved.end_utc += 3600;
        moved.scope = EventEditScope::This;
        model.save_event(&moved, 2).unwrap();
        assert_eq!(model.store.events_in_calendar(home).unwrap().len(), 2);
        let expected = vec![
            MONDAY_9AM,
            MONDAY_9AM + WEEK + 3600,
            MONDAY_9AM + 2 * WEEK,
            MONDAY_9AM + 3 * WEEK,
        ];
        let mut shown = occurrences_in(&model, home);
        shown.sort();
        assert_eq!(shown, expected);

        let copy = model.move_event(id, work, true, 3).unwrap();
        assert_eq!(model.store.events_in_calendar(home).unwrap().len(), 2);
        let copied = model.store.events_in_calendar(work).unwrap();
        assert_eq!(copied.len(), 2);
        let original_uid = model.store.event_by_id(id).unwrap().unwrap().event.ical_uid;
        let copy_row = model.store.event_by_id(copy).unwrap().unwrap();
        assert_ne!(copy_row.event.ical_uid, original_uid);
        // The copied exception still belongs to the copied series.
        let mut shown = occurrences_in(&model, work);
        shown.sort();
        assert_eq!(shown, expected);
        assert_eq!(model.store.reminders_for_event(copy).unwrap().len(), 1);

        // Deleting the moved occurrence must not bring back its old time.
        let exception = copied
            .iter()
            .find(|row| row.event.recurring_event_id.is_some())
            .unwrap();
        model
            .delete_event(
                exception.id,
                MONDAY_9AM + WEEK + 3600,
                EventEditScope::This,
                3,
            )
            .unwrap();
        assert_eq!(occurrences_in(&model, work).len(), 3);

        let moved = model.move_event(id, work, false, 4).unwrap();
        assert!(model.store.events_in_calendar(home).unwrap().is_empty());
        assert_eq!(model.store.events_in_calendar(work).unwrap().len(), 3);
        let moved_row = model.store.event_by_id(moved).unwrap().unwrap();
        assert_eq!(moved_row.event.ical_uid, original_uid);
        assert_eq!(occurrences_in(&model, work).len(), 7);
    }

    #[test]
    fn a_date_range_export_keeps_whole_series_that_touch_it() {
        const DAY: i64 = 86_400;
        let model = model();
        let home = model.create_calendar("Home", None, 0).unwrap();
        model
            .save_event(&draft(home, "Before", MONDAY_9AM - DAY), 1)
            .unwrap();
        model
            .save_event(&draft(home, "Inside", MONDAY_9AM), 1)
            .unwrap();
        model
            .save_event(&draft(home, "After", MONDAY_9AM + DAY), 1)
            .unwrap();
        // Starts long before the range, and one occurrence falls in it.
        let mut weekly = draft(home, "Weekly", MONDAY_9AM - 14 * DAY);
        weekly.rrule = Some("FREQ=WEEKLY;COUNT=3".into());
        model.save_event(&weekly, 1).unwrap();
        // Over before the range begins.
        let mut ended = draft(home, "Ended", MONDAY_9AM - 14 * DAY);
        ended.rrule = Some("FREQ=WEEKLY;COUNT=2".into());
        model.save_event(&ended, 1).unwrap();

        let monday = CivilDate::from_naive(
            DateTime::<Utc>::from_timestamp(MONDAY_9AM, 0)
                .unwrap()
                .date_naive(),
        );
        let names = |from, to| {
            let range = ExportRange {
                from,
                to,
                timezone: "Europe/London".into(),
            };
            let (text, count) = model.calendar_ics(home, Some(&range)).unwrap();
            let mut names: Vec<String> = parse_calendar_file(&text)
                .unwrap()
                .events
                .into_iter()
                .filter_map(|event| event.summary)
                .collect();
            names.sort();
            assert_eq!(names.len(), count);
            names
        };
        assert_eq!(names(Some(monday), Some(monday)), ["Inside", "Weekly"]);
        assert_eq!(names(Some(monday), None), ["After", "Inside", "Weekly"]);
        assert_eq!(
            names(None, Some(monday.add_days(-1))),
            ["Before", "Ended", "Weekly"]
        );
    }

    #[test]
    fn importing_into_a_provider_calendar_invites_nobody() {
        let model = model();
        let account = model
            .store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let discovered = snail_core::calendar::CalendarBatch {
            calendars: vec![snail_core::calendar::CalendarInfo {
                remote_id: "work".into(),
                name: Some("Work".into()),
                subscribed: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        model
            .store
            .apply_calendar_discovery(account, "google", &discovered, 0)
            .unwrap();
        let work = model.store.calendars_for_account(account).unwrap()[0].id;
        let file = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:planning@example.com\r\n\
            DTSTART:20261221T090000Z\r\nDTEND:20261221T100000Z\r\nSUMMARY:Planning\r\n\
            ORGANIZER:mailto:host@example.com\r\nATTENDEE:mailto:guest@example.com\r\n\
            END:VEVENT\r\nEND:VCALENDAR\r\n";
        let preview = model
            .read_import_bytes(Path::new("invite.ics"), file.as_bytes())
            .unwrap();
        assert_eq!(preview.parsed.events[0].attendees.len(), 1);
        model
            .import(&preview, &ImportTarget::Calendar(work), 1)
            .unwrap();
        let queued = model.store.pending_ops(10).unwrap();
        assert_eq!(queued.len(), 1);
        let payload = queued[0].payload_json.as_deref().unwrap();
        assert!(payload.contains("Planning"));
        assert!(!payload.contains("guest@example.com"), "{payload}");
    }

    #[test]
    fn export_then_import_is_lossless_and_import_twice_adds_nothing() {
        let model = model();
        let home = model.create_calendar("Home", None, 0).unwrap();
        model
            .save_event(&draft(home, "Boiler service", MONDAY_9AM), 1)
            .unwrap();
        let folder = std::env::temp_dir().join(format!("snail-calendar-test-{}", fresh_id(0)));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("home.ics");
        assert_eq!(model.export_calendar(home, None, &file).unwrap(), 1);

        let preview = model.read_import(&file).unwrap();
        assert_eq!(preview.event_count(), 1);
        assert_eq!(preview.suggested_name(), "Home");
        let other = model
            .import(&preview, &ImportTarget::NewCalendar("Copy".into()), 2)
            .unwrap();
        assert_eq!((other.added, other.duplicates), (1, 0));
        let again = model
            .import(&preview, &ImportTarget::Calendar(other.calendar_id), 3)
            .unwrap();
        assert_eq!((again.added, again.duplicates), (0, 1));
        let imported = model.store.events_in_calendar(other.calendar_id).unwrap();
        assert_eq!(imported[0].event.summary.as_deref(), Some("Boiler service"));
        assert_eq!(imported[0].event.start_utc, Some(MONDAY_9AM));
        assert_eq!(
            model
                .store
                .reminders_for_event(imported[0].id)
                .unwrap()
                .len(),
            1
        );

        model
            .store()
            .insert_reminder(
                &snail_core::store::NewReminder {
                    title: "Renew passport".into(),
                    due: Some(snail_core::reminders::Due::at(
                        chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
                        9 * 60,
                    )),
                    ..Default::default()
                },
                5,
            )
            .unwrap();
        let report = model.export_everything(&folder, MONDAY_9AM).unwrap();
        assert_eq!((report.calendars, report.events, report.tasks), (2, 2, 1));
        let csv = std::fs::read_to_string(report.folder.join("reminders.csv")).unwrap();
        assert!(csv.contains("Renew passport,,2026-12-14T09:00,false"));
        assert!(report.folder.join("Home.ics").exists());
        assert!(report.folder.join("Copy.ics").exists());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn google_birthdays_are_read_only_and_recur_on_the_same_civil_date() {
        use snail_core::calendar::{CalendarBatch, CalendarInfo, EventChange};
        use snail_core::providers::google_calendar::parse_google_event;
        use snail_ui::calendar::{CalendarView, range_plan};

        let model = model();
        let account = model
            .store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        model
            .store
            .apply_calendar_discovery(
                account,
                "google",
                &CalendarBatch {
                    calendars: vec![CalendarInfo {
                        remote_id: "snail:google-birthdays:me@example.com".into(),
                        name: Some("Birthdays".into()),
                        subscribed: true,
                        read_only: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let calendar = model
            .store
            .calendars_for_account(account)
            .unwrap()
            .remove(0);
        let birthday = parse_google_event(&serde_json::json!({
            "id": "sam", "eventType": "birthday", "summary": "Sam's birthday",
            "start": {"date": "2026-05-01"}, "end": {"date": "2026-05-02"},
            "recurrence": ["RRULE:FREQ=YEARLY"]
        }));
        model
            .store
            .apply_calendar_batch(
                account,
                "google",
                &calendar,
                &CalendarBatch {
                    changes: vec![EventChange::Upsert(Box::new(birthday))],
                    ..Default::default()
                },
                0,
            )
            .unwrap();

        let may = CivilDate::new(2027, 5, 1).unwrap();
        let plan = range_plan(CalendarView::Month, may);
        let loaded = model.load(plan, "America/Chicago", false).unwrap();
        let item = &loaded.calendars[0];
        assert_eq!(item.name, "Birthdays");
        assert!(item.read_only && !item.supports_scheduling);
        assert_eq!(item.swatch, 3);
        assert_eq!(loaded.occurrences.len(), 1);
        let occurrence = &loaded.occurrences[0];
        assert_eq!(occurrence.rendered.local_date, may);
        assert!(occurrence.rendered.all_day);
        assert!(
            model
                .delete_event(
                    occurrence.event_id,
                    occurrence.occurrence_start_utc,
                    EventEditScope::All,
                    1
                )
                .is_err()
        );

        model
            .store
            .set_calendar_visible(calendar.id, false)
            .unwrap();
        assert!(
            model
                .load(plan, "America/Chicago", false)
                .unwrap()
                .occurrences
                .is_empty()
        );
    }

    #[test]
    fn subscribed_calendars_are_read_only_but_copyable() {
        let model = model();
        let home = model.create_calendar("Home", None, 0).unwrap();
        let holidays = model
            .store
            .create_calendar_subscription("https://example.test/h.ics", "Holidays", 0)
            .unwrap();
        let mut event = CalendarEvent {
            remote_id: "ny@x".into(),
            ical_uid: Some("ny@x".into()),
            summary: Some("New Year".into()),
            start_utc: Some(MONDAY_9AM),
            end_utc: Some(MONDAY_9AM + 3600),
            ..Default::default()
        };
        event.raw_ical = Some(serialize_event_after(&event, None).unwrap());
        model
            .store
            .apply_subscription_events(holidays, &[event], None, None, None, None, 0)
            .unwrap();
        let id = model.store.events_in_calendar(holidays).unwrap()[0].id;
        assert!(
            model
                .save_event(&draft(holidays, "x", MONDAY_9AM), 1)
                .is_err()
        );
        assert!(model.move_event(id, home, false, 1).is_err());
        model.move_event(id, home, true, 1).unwrap();
        assert_eq!(model.store.events_in_calendar(home).unwrap().len(), 1);
        assert_eq!(model.store.events_in_calendar(holidays).unwrap().len(), 1);
    }
}
