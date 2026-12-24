//! Google Calendar v3 synchronization (plan.md E11.1–E11.11).
//!
//! The client deliberately syncs recurrence masters (`singleEvents=false`) and keeps an independent
//! token per collection. Paging is completed inside a call, so a caller can only persist the
//! terminal page's `nextSyncToken`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use reqwest::blocking::{Client, Response};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::form_urlencoded::byte_serialize;

use super::gmail::TokenSource;
use crate::calendar::{
    CalendarAttendee, CalendarBatch, CalendarCursor, CalendarEvent, CalendarInfo, CalendarProvider,
    CalendarReminder, CalendarWrite, EventChange, EventIdentity, WriteOutcome,
};

const BASE: &str = "https://www.googleapis.com/calendar/v3";
const BIRTHDAYS_PREFIX: &str = "snail:google-birthdays:";

/// The provider's current birthday feed or the older shared Contacts birthdays calendar.
pub fn is_birthday_calendar(remote_id: &str) -> bool {
    remote_id.starts_with(BIRTHDAYS_PREFIX)
        || remote_id
            .to_ascii_lowercase()
            .ends_with("#contacts@group.v.calendar.google.com")
}

/// Google accepts caller-supplied base32hex IDs on inserts. Use a deterministic one so a
/// retry after a lost response cannot create a second event or invite people twice.
fn insert_id(event: &CalendarEvent) -> Option<String> {
    if event.remote_id.starts_with("local-") || event.remote_id.contains("#future-") {
        let hash = Sha256::digest(event.remote_id.as_bytes());
        Some(format!("snail{hash:x}"))
    } else {
        None
    }
}
pub const USER_REQUESTS_PER_MINUTE: usize = 600;
pub const PROJECT_REQUESTS_PER_MINUTE: usize = 10_000;
pub const PROJECT_REQUESTS_PER_DAY: usize = 1_000_000;

#[derive(Debug)]
pub struct GoogleCalendarError {
    pub status: u16,
    pub reason: String,
    pub retryable: bool,
    pub auth: bool,
}

impl std::fmt::Display for GoogleCalendarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Google Calendar {}: {}", self.status, self.reason)
    }
}

impl std::error::Error for GoogleCalendarError {}

/// A per-account request budget. Calendar quota counts requests, not Gmail's weighted units.
#[derive(Default)]
struct RequestBudget {
    recent: Mutex<VecDeque<Instant>>,
}

impl RequestBudget {
    fn charge(&self) -> Result<()> {
        let now = Instant::now();
        let mut recent = self.recent.lock().expect("calendar quota mutex poisoned");
        while recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            recent.pop_front();
        }
        if recent.len() >= USER_REQUESTS_PER_MINUTE {
            bail!(
                "Google Calendar per-user request budget exhausted; retry after the minute window"
            );
        }
        recent.push_back(now);
        Ok(())
    }
}

pub struct GoogleCalendarClient {
    base: String,
    http: Client,
    tokens: Arc<dyn TokenSource>,
    budget: RequestBudget,
}

impl GoogleCalendarClient {
    pub fn new(tokens: Arc<dyn TokenSource>) -> Result<Self> {
        Ok(Self {
            base: BASE.into(),
            http: crate::proxy::http()
                .timeout(Duration::from_secs(30))
                .user_agent("snail/0.1 (calendar)")
                .build()?,
            tokens,
            budget: RequestBudget::default(),
        })
    }

    fn get(&self, url: &str) -> Result<Response> {
        self.budget.charge()?;
        let token = self.tokens.access_token()?;
        Ok(self.http.get(url).bearer_auth(token).send()?)
    }

    fn send(&self, method: Method, url: &str, body: &Value) -> Result<Response> {
        self.budget.charge()?;
        let token = self.tokens.access_token()?;
        Ok(self
            .http
            .request(method, url)
            .bearer_auth(token)
            .json(body)
            .send()?)
    }

    /// Change how a calendar appears in this account's list.
    fn patch_list_entry(&self, id: &str, mut entry: Value, colour: Option<&str>) -> Result<Value> {
        let mut url = format!("{}/users/me/calendarList/{}", self.base, encode(id));
        if let Some(colour) = colour {
            url.push_str("?colorRgbFormat=true");
            entry["backgroundColor"] = colour.into();
            entry["foregroundColor"] = "#ffffff".into();
        }
        Self::checked_json(self.send(Method::PATCH, &url, &entry)?)
    }

    fn checked_json(response: Response) -> Result<Value> {
        let status = response.status();
        let value: Value = response.json().context("decode Google Calendar response")?;
        if status.is_success() {
            return Ok(value);
        }
        let reason = google_error_reason(&value);
        Err(anyhow!(GoogleCalendarError {
            status: status.as_u16(),
            retryable: status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
                || (status == StatusCode::FORBIDDEN
                    && matches!(
                        reason.as_str(),
                        "rateLimitExceeded" | "userRateLimitExceeded" | "quotaExceeded"
                    )),
            auth: status == StatusCode::UNAUTHORIZED,
            reason,
        }))
    }

    fn patch_event(
        &self,
        calendar: &CalendarInfo,
        event: &CalendarEvent,
        base_etag: Option<&str>,
    ) -> Result<Response> {
        let instance = self.resolve_new_instance(calendar, event)?;
        self.budget.charge()?;
        let token = self.tokens.access_token()?;
        let new_id = instance.is_none().then(|| insert_id(event)).flatten();
        let inserting = event.remote_id.is_empty() || new_id.is_some();
        let mut patch = event_patch(event);
        if let Some(id) = &new_id {
            patch["id"] = json!(id);
        }
        let mut request = if inserting {
            self.http
                .post(format!(
                    "{}/calendars/{}/events",
                    self.base,
                    encode(&calendar.remote_id)
                ))
                .bearer_auth(token)
                .query(&[(
                    "sendUpdates",
                    if event.attendees.is_empty() {
                        "none"
                    } else {
                        "all"
                    },
                )])
                .json(&patch)
        } else {
            let id = instance
                .as_ref()
                .map_or(event.remote_id.as_str(), |(id, _)| id.as_str());
            let url = self.event_url(&calendar.remote_id, id);
            self.http.patch(url).bearer_auth(token).json(&patch)
        };
        if !inserting
            && let Some(etag) =
                base_etag.or_else(|| instance.as_ref().and_then(|(_, etag)| etag.as_deref()))
        {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        let response = request.send()?;
        if response.status() == StatusCode::CONFLICT
            && let Some(id) = new_id
        {
            return self.get(&self.event_url(&calendar.remote_id, &id));
        }
        Ok(response)
    }

    /// Offline overrides have a local identity until Google returns the real instance ID.
    fn resolve_new_instance(
        &self,
        calendar: &CalendarInfo,
        event: &CalendarEvent,
    ) -> Result<Option<(String, Option<String>)>> {
        let (Some(series), Some(original)) = (&event.recurring_event_id, &event.original_start)
        else {
            return Ok(None);
        };
        if event.remote_id != format!("{series}#{original}") {
            return Ok(None);
        }
        let original_start = google_original_start(original)
            .context("Invalid original time for the recurring event")?;
        let series = insert_id(&CalendarEvent {
            remote_id: series.clone(),
            ..Default::default()
        })
        .unwrap_or_else(|| series.clone());
        let url = format!(
            "{}/instances?originalStart={}",
            self.event_url(&calendar.remote_id, &series),
            encode(&original_start)
        );
        let value = Self::checked_json(self.get(&url)?)?;
        let mut matches = array(&value, "items")
            .into_iter()
            .filter(|item| {
                item["recurringEventId"].as_str() == Some(series.as_str())
                    && item["status"].as_str() != Some("cancelled")
                    && item
                        .get("originalStartTime")
                        .and_then(event_time_identity)
                        .and_then(|value| google_original_start(&value))
                        .as_deref()
                        == Some(original_start.as_str())
            })
            .filter_map(|item| Some((text(&item, "id")?, text(&item, "etag"))));
        let instance = matches
            .next()
            .context("Google Calendar no longer has that occurrence")?;
        anyhow::ensure!(
            matches.next().is_none(),
            "Google Calendar returned more than one matching occurrence"
        );
        Ok(Some(instance))
    }

    fn delete_event(
        &self,
        calendar: &CalendarInfo,
        event: &CalendarEvent,
        base_etag: Option<&str>,
    ) -> Result<Response> {
        self.budget.charge()?;
        let token = self.tokens.access_token()?;
        let url = self.event_url(&calendar.remote_id, &event.remote_id);
        let mut request = self.http.delete(url).bearer_auth(token);
        if let Some(etag) = base_etag {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        Ok(request.send()?)
    }

    fn fetch_event(
        &self,
        calendar: &CalendarInfo,
        event: &CalendarEvent,
    ) -> Result<Option<CalendarEvent>> {
        if event.remote_id.is_empty() {
            return Ok(None);
        }
        let instance = self.resolve_new_instance(calendar, event)?;
        let id = instance
            .as_ref()
            .map_or(event.remote_id.as_str(), |(id, _)| id.as_str());
        let response = self.get(&self.event_url(&calendar.remote_id, id))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(parse_google_event(&Self::checked_json(response)?)))
    }

    fn event_url(&self, calendar_id: &str, event_id: &str) -> String {
        format!(
            "{}/calendars/{}/events/{}",
            self.base,
            encode(calendar_id),
            encode(event_id)
        )
    }
}

fn google_original_start(original: &str) -> Option<String> {
    if NaiveDate::parse_from_str(original, "%Y-%m-%d").is_ok() {
        return Some(original.into());
    }
    let at = if let Ok(seconds) = original.parse::<i64>() {
        DateTime::<Utc>::from_timestamp(seconds, 0)?
    } else {
        DateTime::parse_from_rfc3339(original)
            .ok()?
            .with_timezone(&Utc)
    };
    Some(at.to_rfc3339_opts(SecondsFormat::Secs, true))
}

impl CalendarProvider for GoogleCalendarClient {
    fn discover_calendars(&self, cursor: Option<&str>) -> Result<CalendarBatch> {
        let mut page_token = None;
        let mut batch = CalendarBatch::default();
        loop {
            let url = calendar_list_url(&self.base, cursor, page_token.as_deref());
            let response = self.get(&url)?;
            if response.status() == StatusCode::GONE {
                batch.full_resync_required = true;
                return Ok(batch);
            }
            let value = Self::checked_json(response)?;
            for item in array(&value, "items") {
                let calendar = parse_calendar(&item);
                if calendar.remote_id.is_empty() {
                    continue;
                }
                if calendar.subscribed {
                    if let Some(birthdays) = birthday_feed(&calendar) {
                        batch.calendars.push(birthdays);
                    }
                    batch.calendars.push(calendar);
                } else {
                    batch
                        .unsubscribed
                        .push(format!("{BIRTHDAYS_PREFIX}{}", calendar.remote_id));
                    batch.unsubscribed.push(calendar.remote_id);
                }
            }
            page_token = text(&value, "nextPageToken");
            if page_token.is_none() {
                batch.next_sync_token = terminal_sync_token(&value);
                break;
            }
            debug_assert!(value.get("nextSyncToken").is_none());
        }
        Ok(batch)
    }

    fn sync_calendar(
        &self,
        calendar: &CalendarInfo,
        cursor: &CalendarCursor,
    ) -> Result<CalendarBatch> {
        let mut page_token = None;
        let mut batch = CalendarBatch::default();
        loop {
            let url = events_url(
                &self.base,
                &calendar.remote_id,
                cursor.sync_token.as_deref(),
                page_token.as_deref(),
            );
            let response = self.get(&url)?;
            if response.status() == StatusCode::GONE {
                batch.full_resync_required = true;
                return Ok(batch);
            }
            let value = Self::checked_json(response)?;
            batch.changes.extend(
                array(&value, "items")
                    .iter()
                    .filter_map(|event| change_for_collection(calendar, event)),
            );
            page_token = text(&value, "nextPageToken");
            if page_token.is_none() {
                // Google only returns this on the final page. Never surface an intermediate token.
                batch.next_sync_token = terminal_sync_token(&value);
                break;
            }
            debug_assert!(value.get("nextSyncToken").is_none());
        }
        Ok(batch)
    }

    fn apply(&self, writes: &[CalendarWrite]) -> Result<Vec<WriteOutcome>> {
        let mut outcomes = Vec::with_capacity(writes.len());
        for write in writes {
            let calendar = match write {
                CalendarWrite::Put { calendar, .. } | CalendarWrite::Delete { calendar, .. } => {
                    calendar
                }
            };
            if calendar.read_only || is_birthday_calendar(&calendar.remote_id) {
                bail!("That calendar is read-only.");
            }
            match write {
                CalendarWrite::Put {
                    calendar,
                    event,
                    base_etag,
                } => {
                    let response = self.patch_event(calendar, event, base_etag.as_deref())?;
                    if response.status() == StatusCode::PRECONDITION_FAILED {
                        outcomes.push(WriteOutcome::Conflict {
                            local: Box::new(event.clone()),
                            server: self.fetch_event(calendar, event)?.map(Box::new),
                        });
                    } else {
                        let value = Self::checked_json(response)?;
                        outcomes.push(WriteOutcome::Applied(Box::new(parse_google_event(&value))));
                    }
                }
                CalendarWrite::Delete {
                    calendar,
                    event,
                    base_etag,
                } => {
                    let response = self.delete_event(calendar, event, base_etag.as_deref())?;
                    if response.status() == StatusCode::PRECONDITION_FAILED {
                        outcomes.push(WriteOutcome::Conflict {
                            local: Box::new(event.clone()),
                            server: self.fetch_event(calendar, event)?.map(Box::new),
                        });
                    } else if response.status().is_success()
                        || response.status() == StatusCode::NOT_FOUND
                    {
                        outcomes.push(WriteOutcome::Deleted(event.identity()));
                    } else {
                        let _ = Self::checked_json(response)?;
                    }
                }
            }
        }
        Ok(outcomes)
    }

    fn create_calendar(&self, name: &str, colour: &str) -> Result<CalendarInfo> {
        let made = Self::checked_json(self.send(
            Method::POST,
            &format!("{}/calendars", self.base),
            &serde_json::json!({ "summary": name }),
        )?)?;
        let id = text(&made, "id").context("Google made a calendar without an id")?;
        // The colour is a separate request; without it the calendar is still made.
        let entry =
            self.patch_list_entry(&id, serde_json::json!({ "selected": true }), Some(colour));
        let mut calendar = match entry {
            Ok(entry) => parse_calendar(&entry),
            Err(error) => {
                log::warn!("the new Google calendar has no colour yet: {error:#}");
                parse_calendar(&made)
            }
        };
        calendar.read_only = false;
        calendar.access_role = Some("owner".into());
        Ok(calendar)
    }

    fn update_calendar(
        &self,
        calendar: &CalendarInfo,
        name: Option<&str>,
        colour: Option<&str>,
    ) -> Result<()> {
        if is_birthday_calendar(&calendar.remote_id) {
            bail!("Google keeps the name and colour of its birthday calendar.");
        }
        let mut entry = serde_json::json!({});
        if let Some(name) = name {
            if calendar.access_role.as_deref() == Some("owner") {
                let url = format!("{}/calendars/{}", self.base, encode(&calendar.remote_id));
                Self::checked_json(self.send(
                    Method::PATCH,
                    &url,
                    &serde_json::json!({ "summary": name }),
                )?)?;
                // A name given earlier for this account alone would hide the new one.
                entry["summaryOverride"] = Value::Null;
            } else {
                // Someone else's calendar: the name is changed for this account.
                entry["summaryOverride"] = name.into();
            }
        }
        self.patch_list_entry(&calendar.remote_id, entry, colour)?;
        Ok(())
    }
}

fn calendar_list_url(base: &str, sync_token: Option<&str>, page_token: Option<&str>) -> String {
    let mut url = format!("{base}/users/me/calendarList?maxResults=250&showDeleted=true");
    if let Some(token) = sync_token {
        url.push_str("&syncToken=");
        url.push_str(&encode(token));
    }
    if let Some(token) = page_token {
        url.push_str("&pageToken=");
        url.push_str(&encode(token));
    }
    url
}

/// Initial and incremental calls keep every non-cursor parameter identical (E11.5).
fn events_url(
    base: &str,
    calendar_id: &str,
    sync_token: Option<&str>,
    page_token: Option<&str>,
) -> String {
    let birthday_source = calendar_id.strip_prefix(BIRTHDAYS_PREFIX);
    let mut url = format!(
        "{base}/calendars/{}/events?maxResults=2500&showDeleted=true&singleEvents=false",
        encode(birthday_source.unwrap_or(calendar_id))
    );
    if birthday_source.is_some() {
        url.push_str("&eventTypes=birthday");
    }
    if let Some(token) = sync_token {
        url.push_str("&syncToken=");
        url.push_str(&encode(token));
    }
    if let Some(token) = page_token {
        url.push_str("&pageToken=");
        url.push_str(&encode(token));
    }
    url
}

fn parse_calendar(value: &Value) -> CalendarInfo {
    let access_role = text(value, "accessRole");
    let remote_id = text(value, "id").unwrap_or_default();
    let birthdays = is_birthday_calendar(&remote_id);
    CalendarInfo {
        remote_id,
        name: if birthdays {
            Some("Birthdays".into())
        } else {
            text(value, "summaryOverride").or_else(|| text(value, "summary"))
        },
        color: text(value, "backgroundColor"),
        selected: value
            .get("selected")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        read_only: birthdays || !matches!(access_role.as_deref(), Some("writer" | "owner")),
        access_role,
        supports_scheduling: !birthdays,
        primary: value["primary"].as_bool() == Some(true),
        subscribed: !value
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ..Default::default()
    }
}

fn birthday_feed(calendar: &CalendarInfo) -> Option<CalendarInfo> {
    calendar.primary.then(|| CalendarInfo {
        remote_id: format!("{BIRTHDAYS_PREFIX}{}", calendar.remote_id),
        name: Some("Birthdays".into()),
        selected: true,
        read_only: true,
        subscribed: true,
        ..Default::default()
    })
}

fn change_for_collection(calendar: &CalendarInfo, value: &Value) -> Option<EventChange> {
    let change = parse_event_change(value)?;
    match change {
        EventChange::Upsert(event)
            if calendar.primary && value["eventType"].as_str() == Some("birthday") =>
        {
            // A full pull also removes rows imported before the separate birthday feed.
            Some(EventChange::Delete(event.identity()))
        }
        EventChange::Upsert(_)
            if calendar.remote_id.starts_with(BIRTHDAYS_PREFIX)
                && value["eventType"].as_str() != Some("birthday") =>
        {
            None
        }
        // Google may omit the event type from a cancelled event or recurring exception.
        change => Some(change),
    }
}

pub fn parse_event_change(value: &Value) -> Option<EventChange> {
    let status = text(value, "status");
    if status.as_deref() == Some("cancelled") {
        return match (
            text(value, "recurringEventId"),
            value.get("originalStartTime").and_then(event_time_identity),
        ) {
            (Some(recurring_event_id), Some(original_start)) => Some(EventChange::CancelInstance {
                recurring_event_id,
                original_start,
            }),
            _ => text(value, "id").map(|id| EventChange::Delete(EventIdentity::Event(id))),
        };
    }
    Some(EventChange::Upsert(Box::new(parse_google_event(value))))
}

pub fn parse_google_event(value: &Value) -> CalendarEvent {
    let (start_utc, all_day, tz) = value.get("start").map(parse_event_time).unwrap_or_default();
    let (end_utc, _, _) = value.get("end").map(parse_event_time).unwrap_or_default();
    let recurrence = value
        .get("recurrence")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    CalendarEvent {
        remote_id: text(value, "id").unwrap_or_default(),
        etag: text(value, "etag"),
        ical_uid: text(value, "iCalUID"),
        recurring_event_id: text(value, "recurringEventId"),
        original_start: value.get("originalStartTime").and_then(event_time_identity),
        summary: text(value, "summary"),
        location: text(value, "location"),
        description: text(value, "description"),
        start_utc,
        end_utc,
        all_day,
        tz: value
            .pointer("/extendedProperties/private/snailAllDayZone")
            .and_then(Value::as_str)
            .filter(|zone| all_day && zone.parse::<chrono_tz::Tz>().is_ok())
            .map(str::to_owned)
            .or(tz),
        rrule: recurrence_value(&recurrence, "RRULE:"),
        rdate: recurrence_value(&recurrence, "RDATE:"),
        exdate: recurrence_value(&recurrence, "EXDATE:"),
        status: text(value, "status"),
        sequence: value.get("sequence").and_then(Value::as_i64),
        provider_color: text(value, "colorId"),
        conference_url: value
            .pointer("/conferenceData/entryPoints")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|point| point["entryPointType"].as_str() == Some("video"))
            .filter_map(|point| text(point, "uri"))
            .chain(text(value, "hangoutLink"))
            .find(|uri| crate::meeting::for_uri(uri).is_some()),
        attendees: value
            .get("attendees")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|attendee| {
                Some(CalendarAttendee {
                    email: text(attendee, "email")?,
                    display_name: text(attendee, "displayName"),
                    role: if flag(attendee, "organizer") {
                        "chair".into()
                    } else if flag(attendee, "optional") {
                        "optional".into()
                    } else {
                        "required".into()
                    },
                    status: match text(attendee, "responseStatus") {
                        Some(status) if status != "needsAction" => status,
                        _ => "needs-action".into(),
                    },
                    is_self: flag(attendee, "self"),
                })
            })
            .collect(),
        reminders: google_reminders(value),
        ..Default::default()
    }
}

fn flag(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool).unwrap_or(false)
}

fn google_reminders(value: &Value) -> Vec<CalendarReminder> {
    let mut reminders: Vec<_> = value
        .pointer("/reminders/overrides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| text(item, "method").as_deref() == Some("popup"))
        .filter_map(|item| item.get("minutes").and_then(Value::as_i64))
        .map(CalendarReminder::MinutesBefore)
        .collect();
    if let Some(encoded) = value
        .pointer("/extendedProperties/private/snailReminders")
        .and_then(Value::as_str)
        && let Ok(extra) = serde_json::from_str::<Vec<CalendarReminder>>(encoded)
    {
        reminders.extend(
            extra
                .into_iter()
                .filter(|item| !matches!(item, CalendarReminder::MinutesBefore(_))),
        );
    }
    reminders
}

fn parse_event_time(value: &Value) -> (Option<i64>, bool, Option<String>) {
    if let Some(date_time) = text(value, "dateTime") {
        return (
            DateTime::parse_from_rfc3339(&date_time)
                .ok()
                .map(|date| date.timestamp()),
            false,
            text(value, "timeZone"),
        );
    }
    let date = text(value, "date");
    (
        date.as_deref()
            .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .map(|date| date.and_utc().timestamp()),
        date.is_some(),
        text(value, "timeZone"),
    )
}

fn event_time_identity(value: &Value) -> Option<String> {
    text(value, "dateTime").or_else(|| text(value, "date"))
}

fn recurrence_value(values: &[Value], prefix: &str) -> Option<String> {
    let values = values
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|value| value.strip_prefix(prefix))
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join("\n"))
}

fn event_patch(event: &CalendarEvent) -> Value {
    let mut object = serde_json::Map::new();
    if let Some(color) = &event.provider_color {
        object.insert(
            "colorId".into(),
            if color.is_empty() {
                Value::Null
            } else {
                json!(color)
            },
        );
    }
    for (key, value) in [
        ("summary", event.summary.as_ref()),
        ("location", event.location.as_ref()),
        ("description", event.description.as_ref()),
        ("status", event.status.as_ref()),
    ] {
        if let Some(value) = value {
            object.insert(key.into(), json!(value));
        }
    }
    if let Some(sequence) = event.sequence {
        object.insert("sequence".into(), json!(sequence));
    }
    if let Some(start) = event
        .start_utc
        .and_then(|value| DateTime::from_timestamp(value, 0))
    {
        object.insert(
            "start".into(),
            if event.all_day {
                json!({"date": start.format("%Y-%m-%d").to_string()})
            } else {
                json!({
                    "dateTime": start.to_rfc3339(),
                    "timeZone": event.tz.as_deref().unwrap_or("Etc/UTC")
                })
            },
        );
    }
    if let Some(end) = event
        .end_utc
        .and_then(|value| DateTime::from_timestamp(value, 0))
    {
        object.insert(
            "end".into(),
            if event.all_day {
                json!({"date": end.format("%Y-%m-%d").to_string()})
            } else {
                json!({
                    "dateTime": end.to_rfc3339(),
                    "timeZone": event.tz.as_deref().unwrap_or("Etc/UTC")
                })
            },
        );
    }
    let recurrence: Vec<String> = [
        ("RRULE:", event.rrule.as_deref()),
        ("RDATE:", event.rdate.as_deref()),
        ("EXDATE:", event.exdate.as_deref()),
    ]
    .into_iter()
    .flat_map(|(prefix, values)| {
        values
            .into_iter()
            .flat_map(str::lines)
            .map(move |value| format!("{prefix}{value}"))
    })
    .collect();
    if !recurrence.is_empty() {
        object.insert("recurrence".into(), json!(recurrence));
    }
    // A PATCH without the field would keep guests that were all removed.
    if event.raw_ical.is_some() || !event.attendees.is_empty() {
        object.insert(
            "attendees".into(),
            json!(
                event
                    .attendees
                    .iter()
                    .map(|attendee| json!({
                        "email": attendee.email,
                        "displayName": attendee.display_name,
                        "optional": attendee.role.eq_ignore_ascii_case("optional"),
                        "responseStatus": match attendee.status.as_str() {
                            "needs-action" => "needsAction",
                            status => status,
                        },
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if event.raw_ical.is_some() || !event.reminders.is_empty() {
        let overrides: Vec<_> = event
            .reminders
            .iter()
            .filter_map(|item| match item {
                CalendarReminder::MinutesBefore(minutes) => {
                    Some(json!({"method": "popup", "minutes": minutes}))
                }
                _ => None,
            })
            .collect();
        object.insert(
            "reminders".into(),
            json!({"useDefault": false, "overrides": overrides}),
        );
        let mut private = json!({
            "snailReminders": serde_json::to_string(&event.reminders).unwrap_or_default()
        });
        if event.all_day
            && let Some(zone) = &event.tz
        {
            private["snailAllDayZone"] = json!(zone);
        }
        object.insert("extendedProperties".into(), json!({"private": private}));
    }
    Value::Object(object)
}

fn google_error_reason(value: &Value) -> String {
    value
        .pointer("/error/errors/0/reason")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
        .unwrap_or("unknown Google Calendar error")
        .to_string()
}

fn encode(value: &str) -> String {
    byte_serialize(value.as_bytes()).collect()
}

fn array(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn terminal_sync_token(value: &Value) -> Option<String> {
    value
        .get("nextPageToken")
        .is_none()
        .then(|| text(value, "nextSyncToken"))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn birthday_events_have_a_separate_read_only_feed() {
        let value = json!({"id": "me@example.com", "primary": true, "accessRole": "owner"});
        let primary = parse_calendar(&value);
        let birthdays = birthday_feed(&primary).unwrap();
        assert!(!primary.read_only);
        assert!(birthdays.read_only && !birthdays.supports_scheduling);
        assert!(is_birthday_calendar(&birthdays.remote_id));
        let legacy = parse_calendar(&json!({
            "id": "addressbook#contacts@group.v.calendar.google.com",
            "accessRole": "owner"
        }));
        assert_eq!(legacy.name.as_deref(), Some("Birthdays"));
        assert!(legacy.read_only && !legacy.supports_scheduling);
        assert!(birthday_feed(&legacy).is_none());
        let birthday =
            json!({"id": "sam", "eventType": "birthday", "start": {"date": "2026-05-01"}});
        assert!(matches!(change_for_collection(&birthdays, &birthday),
            Some(EventChange::Upsert(event)) if event.all_day));
        assert_eq!(
            change_for_collection(&primary, &birthday),
            Some(EventChange::Delete(EventIdentity::Event("sam".into())))
        );
        let secondary =
            parse_calendar(&json!({"id": "me-team@example.com", "accessRole": "owner"}));
        assert!(birthday_feed(&secondary).is_none());
        assert!(matches!(
            change_for_collection(&secondary, &birthday),
            Some(EventChange::Upsert(_))
        ));
        let ordinary = json!({"id": "meeting", "eventType": "default"});
        assert!(change_for_collection(&birthdays, &ordinary).is_none());
        assert!(matches!(
            change_for_collection(&legacy, &ordinary),
            Some(EventChange::Upsert(_))
        ));
    }

    #[test]
    fn birthday_sync_uses_its_own_cursor_and_applies_deletions() {
        use crate::providers::gmail::FixedToken;
        use crate::store::Store;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let birthday = json!({
            "id": "sam", "eventType": "birthday", "summary": "Sam's birthday",
            "start": {"date": "2026-05-01"}, "end": {"date": "2026-05-02"},
            "recurrence": ["RRULE:FREQ=YEARLY"]
        });
        let responses = [
            (
                "/users/me/calendarList?maxResults=250&showDeleted=true",
                json!({
                    "items": [{"id": "me@example.com", "primary": true, "accessRole": "owner"}],
                    "nextSyncToken": "list"
                }),
            ),
            (
                "/calendars/me%40example.com/events?maxResults=2500&showDeleted=true&singleEvents=false",
                json!({
                    "items": [birthday.clone(), {"id": "meeting", "summary": "Team meeting"}],
                    "nextSyncToken": "regular"
                }),
            ),
            (
                "/calendars/me%40example.com/events?maxResults=2500&showDeleted=true&singleEvents=false&eventTypes=birthday",
                json!({
                    "items": [birthday.clone()], "nextPageToken": "page 2"
                }),
            ),
            (
                "/calendars/me%40example.com/events?maxResults=2500&showDeleted=true&singleEvents=false&eventTypes=birthday&pageToken=page+2",
                json!({
                    "nextSyncToken": "birthday token"
                }),
            ),
            (
                "/calendars/me%40example.com/events?maxResults=2500&showDeleted=true&singleEvents=false&eventTypes=birthday&syncToken=birthday+token",
                json!({
                    "items": [{"id": "sam", "status": "cancelled"}], "nextSyncToken": "after-delete"
                }),
            ),
        ];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = GoogleCalendarClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (target, response) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&mut stream);
                let mut line = String::new();
                lines.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), format!("GET {target} HTTP/1.1"));
                while !line.trim_end().is_empty() {
                    line.clear();
                    assert_ne!(lines.read_line(&mut line).unwrap(), 0);
                }
                let body = response.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let discovery = client.discover_calendars(None).unwrap();
        store
            .apply_calendar_discovery(account, "google", &discovery, 1)
            .unwrap();
        let calendars = store.calendars_for_account(account).unwrap();
        let primary = calendars.iter().find(|row| row.info.primary).unwrap();
        let birthdays = calendars.iter().find(|row| row.info.read_only).unwrap();
        assert!(
            store
                .calendar_by_id(primary.id)
                .unwrap()
                .unwrap()
                .info
                .primary
        );

        // A pre-split cached birthday must move to the new feed without a duplicate.
        let old = CalendarBatch {
            changes: vec![parse_event_change(&birthday).unwrap()],
            ..Default::default()
        };
        store
            .apply_calendar_batch(account, "google", primary, &old, 1)
            .unwrap();
        let pull = |calendar, now| {
            let cursor = store.calendar_cursor(account, "google", calendar).unwrap();
            let batch = client.sync_calendar(&calendar.info, &cursor).unwrap();
            store
                .apply_calendar_batch(account, "google", calendar, &batch, now)
                .unwrap();
        };
        pull(primary, 2);
        pull(birthdays, 2);
        let regular = store.events_in_calendar(primary.id).unwrap();
        assert_eq!(regular.len(), 1);
        assert_eq!(regular[0].event.remote_id, "meeting");
        let recurring = store.events_in_calendar(birthdays.id).unwrap();
        assert_eq!(recurring.len(), 1);
        assert!(recurring[0].event.all_day);
        assert_eq!(recurring[0].event.rrule.as_deref(), Some("FREQ=YEARLY"));
        let write = CalendarWrite::Delete {
            calendar: birthdays.info.clone(),
            event: recurring[0].event.clone(),
            base_etag: None,
        };
        assert_eq!(
            client.apply(&[write]).unwrap_err().to_string(),
            "That calendar is read-only."
        );

        pull(birthdays, 3);
        assert!(store.events_in_calendar(birthdays.id).unwrap().is_empty());
        assert_eq!(
            store
                .calendar_cursor(account, "google", primary)
                .unwrap()
                .sync_token
                .as_deref(),
            Some("regular")
        );
        assert_eq!(
            store
                .calendar_cursor(account, "google", birthdays)
                .unwrap()
                .sync_token
                .as_deref(),
            Some("after-delete")
        );
        server.join().unwrap();
    }

    #[test]
    fn making_and_renaming_a_calendar_sends_what_google_expects() {
        use crate::providers::gmail::FixedToken;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = GoogleCalendarClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.base = format!("http://{}", listener.local_addr().unwrap());
        let entry = json!({"id": "new@group", "summary": "Trips", "backgroundColor": "#1e7b34",
            "selected": true, "accessRole": "owner"});
        let exchanges = [
            (
                "POST /calendars HTTP/1.1",
                json!({"summary": "Trips"}),
                json!({"id": "new@group", "summary": "Trips"}),
            ),
            (
                "PATCH /users/me/calendarList/new%40group?colorRgbFormat=true HTTP/1.1",
                json!({"selected": true, "backgroundColor": "#1e7b34",
                    "foregroundColor": "#ffffff"}),
                entry.clone(),
            ),
            (
                "PATCH /calendars/new%40group HTTP/1.1",
                json!({"summary": "Travel"}),
                json!({"id": "new@group", "summary": "Travel"}),
            ),
            (
                "PATCH /users/me/calendarList/new%40group HTTP/1.1",
                json!({"summaryOverride": null}),
                entry.clone(),
            ),
            (
                "PATCH /users/me/calendarList/shared HTTP/1.1",
                json!({"summaryOverride": "Theirs"}),
                entry,
            ),
        ];
        let server = std::thread::spawn(move || {
            for (first, sent, response) in exchanges {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&mut stream);
                let mut line = String::new();
                lines.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), first);
                let mut size = 0;
                while !line.trim_end().is_empty() {
                    line.clear();
                    assert_ne!(lines.read_line(&mut line).unwrap(), 0);
                    let header = line.trim().to_ascii_lowercase();
                    if let Some(value) = header.strip_prefix("content-length: ") {
                        size = value.parse().unwrap();
                    }
                }
                let mut raw = vec![0; size];
                lines.read_exact(&mut raw).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), sent);
                let body = response.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let made = client.create_calendar("Trips", "#1e7b34").unwrap();
        assert_eq!(made.remote_id, "new@group");
        assert_eq!(made.color.as_deref(), Some("#1e7b34"));
        assert!(!made.read_only && made.subscribed);
        client.update_calendar(&made, Some("Travel"), None).unwrap();
        let shared = CalendarInfo {
            remote_id: "shared".into(),
            access_role: Some("reader".into()),
            ..Default::default()
        };
        client
            .update_calendar(&shared, Some("Theirs"), None)
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn timeline_override_resolves_an_original_start_then_patches_the_instance() {
        use crate::providers::gmail::FixedToken;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = GoogleCalendarClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.base = format!("http://{}", listener.local_addr().unwrap());
        let original = DateTime::parse_from_rfc3339("2026-12-04T15:00:00Z")
            .unwrap()
            .timestamp();
        let local_series = "local-test";
        let series = insert_id(&CalendarEvent {
            remote_id: local_series.into(),
            ..Default::default()
        })
        .unwrap();
        let server = std::thread::spawn(move || {
            let instance = json!({
                "id":"canonical-instance", "recurringEventId":series,
                "originalStartTime":{"dateTime":"2026-12-04T09:00:00-06:00"}, "etag":"\"instance\""
            });
            for (first, response) in [
                (
                    format!(
                        "GET /calendars/team/events/{series}/instances?originalStart=2026-12-04T15%3A00%3A00Z HTTP/1.1"
                    ),
                    json!({"items":[instance.clone()]}),
                ),
                (
                    "PATCH /calendars/team/events/canonical-instance HTTP/1.1".into(),
                    instance,
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&mut stream);
                let mut line = String::new();
                lines.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), first);
                let mut size = 0;
                let mut matched = false;
                loop {
                    line.clear();
                    assert!(lines.read_line(&mut line).unwrap() > 0);
                    let normalized = line.trim().to_ascii_lowercase();
                    if let Some(value) = normalized.strip_prefix("content-length: ") {
                        size = value.parse().unwrap();
                    }
                    matched |= normalized == "if-match: \"instance\"";
                    if normalized.is_empty() {
                        break;
                    }
                }
                if first.starts_with("PATCH") {
                    assert!(matched);
                    let mut raw = vec![0; size];
                    lines.read_exact(&mut raw).unwrap();
                    let body: Value = serde_json::from_slice(&raw).unwrap();
                    assert_eq!(body["summary"], "Shifted appointment");
                    assert_eq!(body["start"]["dateTime"], "2026-12-04T15:15:00+00:00");
                    assert!(body.get("recurrence").is_none());
                }
                let body = response.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let result = client
            .apply(&[CalendarWrite::Put {
                calendar: CalendarInfo {
                    remote_id: "team".into(),
                    ..Default::default()
                },
                event: CalendarEvent {
                    remote_id: format!("{local_series}#{original}"),
                    recurring_event_id: Some(local_series.into()),
                    original_start: Some(original.to_string()),
                    start_utc: Some(original + 900),
                    end_utc: Some(original + 2700),
                    summary: Some("Shifted appointment".into()),
                    ..Default::default()
                },
                base_etag: None,
            }])
            .unwrap();
        server.join().unwrap();
        assert!(
            matches!(&result[..], [WriteOutcome::Applied(event)] if event.remote_id == "canonical-instance")
        );
    }

    #[test]
    fn event_colours_and_video_join_links_round_trip_at_the_wire_boundary() {
        let mut event = parse_google_event(&json!({
            "id": "planning",
            "colorId": "6",
            "conferenceData": {"entryPoints": [
                {"entryPointType": "phone", "uri": "tel:+15555550100"},
                {"entryPointType": "video", "uri": "https://meet.google.com/abc-defg-hij"}
            ]}
        }));
        assert_eq!(event_patch(&event)["colorId"], "6");
        assert_eq!(
            crate::meeting::for_event(&event).unwrap().service,
            "Google Meet"
        );
        // Never rewrite or clone the provider's conference details as part of a normal patch.
        assert!(event_patch(&event).get("conferenceData").is_none());
        event.provider_color = Some(String::new());
        assert_eq!(event_patch(&event).get("colorId"), Some(&Value::Null));
        event.provider_color = None;
        assert!(event_patch(&event).get("colorId").is_none());
    }

    #[test]
    fn optimistic_new_events_get_stable_valid_google_insert_ids() {
        let event = CalendarEvent {
            remote_id: "local-some-event".into(),
            ..Default::default()
        };
        let id = insert_id(&event).unwrap();
        assert_eq!(insert_id(&event).as_deref(), Some(id.as_str()));
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'v').contains(&b))
        );
        assert!(
            insert_id(&CalendarEvent {
                remote_id: id,
                ..event
            })
            .is_none()
        );
    }

    #[test]
    fn event_queries_are_master_only_and_cursor_compatible() {
        let initial = events_url(BASE, "team@example.com", None, None);
        let incremental = events_url(BASE, "team@example.com", Some("sync token"), None);
        for url in [&initial, &incremental] {
            assert!(url.contains("singleEvents=false"));
            assert!(url.contains("showDeleted=true"));
            for forbidden in [
                "timeMin=",
                "timeMax=",
                "updatedMin=",
                "orderBy=",
                "iCalUID=",
                "q=",
            ] {
                assert!(!url.contains(forbidden));
            }
        }
        assert!(incremental.contains("syncToken=sync+token"));
    }

    #[test]
    fn only_the_terminal_page_can_advance_a_sync_token() {
        assert_eq!(
            terminal_sync_token(&json!({
                "nextPageToken": "page-2",
                "nextSyncToken": "must-not-commit"
            })),
            None
        );
        assert_eq!(
            terminal_sync_token(&json!({"nextSyncToken": "commit-me"})).as_deref(),
            Some("commit-me")
        );
    }

    #[test]
    fn calendar_list_keeps_subscription_metadata() {
        let calendar = parse_calendar(&json!({
            "id": "team",
            "summary": "Team",
            "backgroundColor": "#336699",
            "selected": true,
            "accessRole": "reader"
        }));
        assert_eq!(calendar.color.as_deref(), Some("#336699"));
        assert!(calendar.selected);
        assert!(calendar.read_only);
        assert_eq!(calendar.access_role.as_deref(), Some("reader"));
    }

    #[test]
    fn request_quota_constants_match_google_calendar_not_gmail_units() {
        assert_eq!(USER_REQUESTS_PER_MINUTE, 600);
        assert_eq!(PROJECT_REQUESTS_PER_MINUTE, 10_000);
        assert_eq!(PROJECT_REQUESTS_PER_DAY, 1_000_000);
    }

    #[test]
    fn a_cancelled_exception_never_deletes_its_series() {
        let value = json!({
            "id": "instance",
            "status": "cancelled",
            "recurringEventId": "series",
            "originalStartTime": {"dateTime": "2026-05-01T09:00:00-05:00"}
        });
        assert_eq!(
            parse_event_change(&value),
            Some(EventChange::CancelInstance {
                recurring_event_id: "series".into(),
                original_start: "2026-05-01T09:00:00-05:00".into(),
            })
        );
    }

    #[test]
    fn a_nearly_empty_cancelled_event_is_a_delete() {
        let value = json!({"id": "gone", "status": "cancelled"});
        assert_eq!(
            parse_event_change(&value),
            Some(EventChange::Delete(EventIdentity::Event("gone".into())))
        );
    }

    #[test]
    fn masters_keep_rrule_and_cross_system_uid() {
        let value = json!({
            "id": "google-id",
            "iCalUID": "same-everywhere@example.com",
            "start": {"dateTime": "2026-01-01T09:00:00-06:00", "timeZone": "America/Chicago"},
            "end": {"dateTime": "2026-01-01T10:00:00-06:00", "timeZone": "America/Chicago"},
            "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=TH"]
        });
        let event = parse_google_event(&value);
        assert_eq!(
            event.ical_uid.as_deref(),
            Some("same-everywhere@example.com")
        );
        assert_eq!(event.rrule.as_deref(), Some("FREQ=WEEKLY;BYDAY=TH"));
        assert_eq!(event.tz.as_deref(), Some("America/Chicago"));
    }

    #[test]
    fn patches_include_times_and_recurrence_without_updated_field() {
        let patch = event_patch(&CalendarEvent {
            start_utc: Some(1_767_283_200),
            end_utc: Some(1_767_286_800),
            tz: Some("America/Chicago".into()),
            rrule: Some("FREQ=WEEKLY".into()),
            ..Default::default()
        });
        assert!(patch.get("start").is_some());
        assert!(patch.get("end").is_some());
        assert_eq!(patch["recurrence"][0], "RRULE:FREQ=WEEKLY");
        assert!(patch.get("updated").is_none());
    }

    #[test]
    fn all_recurrence_exclusions_survive_parse_and_patch() {
        let value = json!({
            "id": "series",
            "recurrence": [
                "RRULE:FREQ=WEEKLY",
                "EXDATE:20260108T150000Z",
                "EXDATE:20260115T150000Z"
            ]
        });
        let event = parse_google_event(&value);
        assert_eq!(
            event.exdate.as_deref(),
            Some("20260108T150000Z\n20260115T150000Z")
        );
        assert_eq!(event_patch(&event)["recurrence"], value["recurrence"]);
    }

    #[test]
    fn deleted_calendar_is_only_unsubscribed() {
        let calendar = parse_calendar(&json!({"id": "old", "deleted": true}));
        assert!(!calendar.subscribed);
    }
}
