//! iCalendar parsing through exactly pinned `calcard` (plan.md E11.20).
//!
//! `calcard` is not used merely as a syntax checker: its `TzResolver` consumes VTIMEZONE and its
//! Windows/Exchange aliases, and its date engine resolves DTSTART/DTEND before normalized rows are
//! stored. Recurrence masters and their raw rules remain intact for local expansion in E13.

use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use calcard::common::PartialDateTime;
use calcard::common::timezone::Tz;
use calcard::icalendar::dates::TimeOrDelta;
use calcard::icalendar::{ICalendar, ICalendarComponentType, ICalendarProperty, ICalendarValue};
use chrono::{DateTime, Datelike, Timelike, Utc};
use chrono_tz::Tz as ChronoTz;

use crate::calendar::{CalendarAttendee, CalendarEvent, CalendarReminder};
mod motion;
mod zones;
pub use motion::caldav_event_motion;

pub const MAX_ICAL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_EXPANSION_PROBE: usize = 2;
pub const MAX_RANGE_OCCURRENCES: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedOccurrence {
    pub start_utc: i64,
    pub end_utc: i64,
    pub original_start: String,
}

/// Expand one stored master for a buffered UI range. The cap is deliberately high enough for old
/// daily series while still making malformed minutely rules fail closed off the UI thread.
pub fn expand_event_between(
    event: &CalendarEvent,
    range_start_utc: i64,
    range_end_utc: i64,
) -> Result<Vec<ExpandedOccurrence>> {
    if range_end_utc <= range_start_utc {
        bail!("calendar occurrence range is empty");
    }
    let (Some(base_start), Some(base_end)) = (event.start_utc, event.end_utc) else {
        return Ok(Vec::new());
    };
    if event.rrule.is_none() && event.rdate.is_none() {
        return Ok((base_start < range_end_utc && base_end > range_start_utc)
            .then(|| ExpandedOccurrence {
                start_utc: base_start,
                end_utc: base_end,
                original_start: event
                    .original_start
                    .clone()
                    .unwrap_or_else(|| base_start.to_string()),
            })
            .into_iter()
            .collect());
    }

    let source = match event.raw_ical.as_deref() {
        Some(raw) if raw.contains("RRULE") || raw.contains("RDATE") => raw.to_string(),
        _ => synthetic_calendar(event)?,
    };
    let mut calendar = ICalendar::parse(&source)
        .map_err(|error| anyhow!("invalid recurring iCalendar: {error:?}"))?;
    zones::name_custom_zones(&mut calendar);
    let utc = Tz::from_str("Etc/UTC").expect("calcard knows UTC");
    let mut bounded = calendar.clone();
    end_rules_after(&mut bounded, range_end_utc.max(base_start));
    let mut expanded = bounded.expand_dates(utc, MAX_RANGE_OCCURRENCES);
    if !expanded.errors.is_empty() {
        // The early end can be before the start of another event in the same file. What the file
        // itself says decides whether that is an error.
        expanded = calendar.expand_dates(utc, MAX_RANGE_OCCURRENCES);
    }
    if !expanded.errors.is_empty() {
        bail!(
            "recurrence expansion failed: {:?}",
            expanded.errors[0].error
        );
    }
    let expanded_count = expanded.events.len();
    let last_expanded_start = expanded.events.last().map(|event| event.start.timestamp());
    let resolver = calendar.build_tz_resolver().with_default(utc);
    let mut occurrences = Vec::new();
    for occurrence in expanded.events {
        let start = occurrence.start.timestamp();
        let end = match occurrence.end {
            TimeOrDelta::Time(end) => end.timestamp(),
            TimeOrDelta::Delta(delta) => start + delta.num_seconds(),
        };
        if start < range_end_utc && end > range_start_utc {
            occurrences.push(ExpandedOccurrence {
                start_utc: start,
                end_utc: end,
                original_start: motion::recurrence_id(
                    &calendar.components[occurrence.comp_id as usize],
                    &resolver,
                )
                .unwrap_or(start)
                .to_string(),
            });
        }
    }
    occurrences.sort_by_key(|occurrence| occurrence.start_utc);
    if occurrences.is_empty()
        && expanded_count == MAX_RANGE_OCCURRENCES
        && last_expanded_start.is_some_and(|start| start < range_start_utc)
    {
        bail!("recurrence expansion exceeded {MAX_RANGE_OCCURRENCES} occurrences before range");
    }
    Ok(occurrences)
}

/// End every event's rule soon after `range_end_utc`. Without an end, expansion runs to its cap
/// however short the range is, which takes about a hundred times as long as a year of a series.
///
/// Rules are compared in the event's local time, so two days are added: more than any zone's
/// distance from UTC. A rule that already ends sooner, or after a count, keeps its own end.
fn end_rules_after(calendar: &mut ICalendar, range_end_utc: i64) {
    let end = range_end_utc.saturating_add(2 * 86_400);
    // Only events: a VTIMEZONE's rules say when its clocks change.
    let events = calendar
        .components
        .iter_mut()
        .filter(|component| component.component_type == ICalendarComponentType::VEvent);
    for value in events
        .flat_map(|event| &mut event.entries)
        .flat_map(|entry| &mut entry.values)
    {
        let ICalendarValue::RecurrenceRule(rule) = value else {
            continue;
        };
        let ends_sooner = rule
            .until
            .as_ref()
            .and_then(|until| until.to_date_time())
            .is_some_and(|until| until.date_time.and_utc().timestamp() < end);
        if rule.count.is_none() && !ends_sooner {
            rule.until = Some(PartialDateTime::from_utc_timestamp(end));
        }
    }
}

fn synthetic_calendar(event: &CalendarEvent) -> Result<String> {
    serialize_event(event)
}

pub fn serialize_event(event: &CalendarEvent) -> Result<String> {
    let start = event.start_utc.context("recurring event has no DTSTART")?;
    let end = event.end_utc.context("recurring event has no DTEND")?;
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        "PRODID:-//Snail//Calendar range expansion//EN".to_string(),
        "BEGIN:VEVENT".to_string(),
        format!(
            "UID:{}",
            ical_text(event.ical_uid.as_deref().unwrap_or(&event.remote_id))
        ),
        calendar_date_line("DTSTART", start, event.tz.as_deref(), event.all_day)?,
        calendar_date_line("DTEND", end, event.tz.as_deref(), event.all_day)?,
    ];
    for (name, value) in [
        ("SUMMARY", event.summary.as_deref()),
        ("LOCATION", event.location.as_deref()),
        ("DESCRIPTION", event.description.as_deref()),
        ("STATUS", event.status.as_deref()),
    ] {
        if let Some(value) = value {
            lines.push(format!("{name}:{}", ical_text(value)));
        }
    }
    if let Some(sequence) = event.sequence {
        lines.push(format!("SEQUENCE:{sequence}"));
    }
    if let Some(link) = event
        .conference_url
        .as_deref()
        .and_then(crate::meeting::for_uri)
    {
        lines.push(format!("CONFERENCE;VALUE=URI:{}", link.url));
    }
    if let Some(original) = event.original_start.as_deref() {
        let value = original
            .parse::<i64>()
            .ok()
            .map(ical_timestamp)
            .unwrap_or_else(|| original.to_string());
        lines.push(format!("RECURRENCE-ID:{value}"));
    }
    if let Some(rrule) = event.rrule.as_deref() {
        let rule = one_ical_value(rrule)?;
        lines.push(format!("RRULE:{rule}"));
    }
    for (name, values) in [("RDATE", &event.rdate), ("EXDATE", &event.exdate)] {
        for value in values.as_deref().into_iter().flat_map(str::lines) {
            lines.push(format!("{name}:{}", one_ical_value(value)?));
        }
    }
    for attendee in &event.attendees {
        let mut params = vec![format!("ROLE={}", attendee.role.to_ascii_uppercase())];
        params.push(format!("PARTSTAT={}", attendee.status.to_ascii_uppercase()));
        if let Some(name) = attendee.display_name.as_deref() {
            params.push(format!("CN={}", ical_param(name)));
        }
        if attendee.is_self {
            params.push("X-SNAIL-SELF=TRUE".into());
        }
        lines.push(format!(
            "ATTENDEE;{}:mailto:{}",
            params.join(";"),
            attendee.email
        ));
    }
    for reminder in &event.reminders {
        lines.push("BEGIN:VALARM".into());
        lines.push("ACTION:DISPLAY".into());
        lines.push("DESCRIPTION:Event reminder".into());
        match reminder {
            CalendarReminder::MinutesBefore(minutes) => {
                lines.push(format!("TRIGGER:-PT{minutes}M"));
            }
            CalendarReminder::SameDayMinute(minute) => {
                lines.push(format!("X-SNAIL-SAME-DAY-MINUTE:{minute}"));
            }
            CalendarReminder::Absolute(timestamp) => {
                lines.push(format!(
                    "TRIGGER;VALUE=DATE-TIME:{}",
                    ical_timestamp(*timestamp)
                ));
            }
        }
        lines.push("END:VALARM".into());
    }
    lines.extend(["END:VEVENT".into(), "END:VCALENDAR".into()]);
    Ok(lines.join("\r\n") + "\r\n")
}

/// Build an iTIP REPLY without the other attendees or local alarms.  CalDAV collections which do
/// not advertise RFC 6638 use this payload through regular mail instead of risking both the server
/// and Snail sending a response.
pub fn serialize_attendee_reply(
    invite: &CalendarEvent,
    attendee_email: &str,
    status: &str,
    organizer_email: &str,
) -> Result<String> {
    let status = match status.to_ascii_lowercase().as_str() {
        "accepted" => "accepted",
        "tentative" => "tentative",
        "declined" => "declined",
        _ => bail!("invalid RSVP status"),
    };
    let mut reply = invite.clone();
    reply.remote_id = invite
        .ical_uid
        .clone()
        .unwrap_or_else(|| invite.remote_id.clone());
    reply.href = None;
    reply.etag = None;
    reply.recurring_event_id = None;
    reply.original_start = None;
    reply.rrule = None;
    reply.rdate = None;
    reply.exdate = None;
    reply.reminders.clear();
    let display_name = invite
        .attendees
        .iter()
        .find(|attendee| attendee.email.eq_ignore_ascii_case(attendee_email))
        .and_then(|attendee| attendee.display_name.clone());
    reply.attendees = vec![CalendarAttendee {
        email: attendee_email.into(),
        display_name,
        role: "required".into(),
        status: status.into(),
        is_self: true,
    }];
    let mut raw = serialize_event(&reply)?;
    raw = raw.replacen(
        "PRODID:-//Snail//Calendar range expansion//EN\r\n",
        "PRODID:-//Snail//Calendar range expansion//EN\r\nMETHOD:REPLY\r\n",
        1,
    );
    raw = raw.replacen(
        "BEGIN:VEVENT\r\n",
        &format!(
            "BEGIN:VEVENT\r\nORGANIZER:mailto:{}\r\n",
            organizer_email.trim()
        ),
        1,
    );
    Ok(raw)
}

/// Extract the organizer mailbox from an iCalendar entity. Parameters such as CN are ignored;
/// callers only need the routing address for an iMIP response.
pub fn organizer_address(input: &str) -> Option<String> {
    unfold(input).into_iter().find_map(|line| {
        let upper = line.to_ascii_uppercase();
        if !upper.starts_with("ORGANIZER") {
            return None;
        }
        let (_, value) = split_line(&line)?;
        Some(
            value
                .strip_prefix("mailto:")
                .or_else(|| value.strip_prefix("MAILTO:"))
                .unwrap_or(value)
                .trim()
                .to_string(),
        )
    })
}

fn ical_timestamp(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp(timestamp, 0)
        .map(|date| date.format("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|| "19700101T000000Z".into())
}

fn ical_param(value: &str) -> String {
    if value
        .bytes()
        .any(|value| matches!(value, b':' | b';' | b',' | b' '))
    {
        format!("\"{}\"", value.replace(['\r', '\n', '"'], ""))
    } else {
        value.to_string()
    }
}

fn calendar_date_line(
    name: &str,
    timestamp: i64,
    timezone: Option<&str>,
    all_day: bool,
) -> Result<String> {
    let utc = DateTime::<Utc>::from_timestamp(timestamp, 0).context("invalid event timestamp")?;
    if all_day {
        return Ok(format!("{name};VALUE=DATE:{}", utc.format("%Y%m%d")));
    }
    if let Some(timezone) = timezone {
        let zone: ChronoTz = timezone
            .parse()
            .with_context(|| format!("invalid IANA timezone {timezone}"))?;
        let local = utc.with_timezone(&zone);
        Ok(format!(
            "{name};TZID={timezone}:{:04}{:02}{:02}T{:02}{:02}{:02}",
            local.year(),
            local.month(),
            local.day(),
            local.hour(),
            local.minute(),
            local.second()
        ))
    } else {
        Ok(format!("{name}:{}", utc.format("%Y%m%dT%H%M%SZ")))
    }
}

fn one_ical_value(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.contains(['\r', '\n']) {
        bail!("invalid multiline iCalendar recurrence value");
    }
    Ok(value)
}

fn ical_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(['\r', '\n'], "")
        .replace(',', "\\,")
        .replace(';', "\\;")
}

pub fn parse_event_resource(href: &str, etag: Option<&str>, input: &str) -> Result<CalendarEvent> {
    if input.len() > MAX_ICAL_BYTES {
        bail!("iCalendar resource exceeds {MAX_ICAL_BYTES} bytes");
    }
    let mut calendar =
        ICalendar::parse(input).map_err(|error| anyhow!("invalid iCalendar: {error:?}"))?;
    zones::name_custom_zones(&mut calendar);
    let component_id = calendar
        .components
        .iter()
        .position(|component| {
            component.component_type == ICalendarComponentType::VEvent
                && !component
                    .entries
                    .iter()
                    .any(|entry| entry.name == ICalendarProperty::RecurrenceId)
        })
        .or_else(|| {
            calendar
                .components
                .iter()
                .position(|component| component.component_type == ICalendarComponentType::VEvent)
        })
        .context("iCalendar resource contains no VEVENT")? as u32;
    let component = &calendar.components[component_id as usize];

    // Building the resolver is load-bearing: custom VTIMEZONE and Exchange TZIDs are resolved by
    // calcard rather than treated as untrusted strings.
    let resolver = calendar.build_tz_resolver();
    let tz = component
        .entries
        .iter()
        .find(|entry| entry.name == ICalendarProperty::Dtstart)
        .and_then(|entry| entry.tz_id())
        .and_then(|name| resolver.resolve(name))
        .and_then(|tz| tz.name().map(|name| name.into_owned()));
    let utc = Tz::from_str("Etc/UTC").expect("calcard knows UTC");
    // An override of the first occurrence must not change the series' normalized DTSTART.
    let mut just_event = calendar.clone();
    for (i, item) in just_event.components.iter_mut().enumerate() {
        if item.component_type == ICalendarComponentType::VEvent {
            if i == component_id as usize {
                item.entries.retain(|entry| {
                    !matches!(
                        entry.name,
                        ICalendarProperty::Rrule
                            | ICalendarProperty::Rdate
                            | ICalendarProperty::Exdate
                    )
                });
            } else {
                item.entries.clear();
            }
        }
    }
    just_event.components[0].component_ids.retain(|id| {
        *id == component_id
            || calendar.components[*id as usize].component_type != ICalendarComponentType::VEvent
    });
    let expanded = just_event.expand_dates(utc, MAX_EXPANSION_PROBE);
    let dates = expanded
        .events
        .iter()
        .find(|event| event.comp_id == component_id);
    let start_utc = dates.map(|event| event.start.timestamp());
    let end_utc = dates.and_then(|event| match &event.end {
        TimeOrDelta::Time(end) => Some(end.timestamp()),
        TimeOrDelta::Delta(delta) => start_utc.map(|start| start + delta.num_seconds()),
    });

    let uid = text_property(component, ICalendarProperty::Uid);
    let recurrence_id = property_string(component, ICalendarProperty::RecurrenceId);
    let mut event_details = String::new();
    just_event.write_to(&mut event_details)?;
    Ok(CalendarEvent {
        // The href is the stable CalDAV resource identity. It is never synthesized from UID.
        remote_id: href.to_string(),
        href: Some(href.to_string()),
        etag: etag.map(str::to_string),
        ical_uid: uid,
        recurring_event_id: recurrence_id.as_ref().map(|_| {
            text_property(component, ICalendarProperty::Uid).unwrap_or_else(|| href.to_string())
        }),
        original_start: recurrence_id,
        summary: text_property(component, ICalendarProperty::Summary),
        location: text_property(component, ICalendarProperty::Location),
        description: text_property(component, ICalendarProperty::Description),
        start_utc,
        end_utc,
        all_day: component.entries.iter().find(|entry| entry.name == ICalendarProperty::Dtstart)
            .is_some_and(|entry| matches!(entry.values.first(), Some(ICalendarValue::PartialDateTime(value)) if value.hour.is_none())),
        tz,
        rrule: property_string(component, ICalendarProperty::Rrule),
        rdate: date_properties(component, ICalendarProperty::Rdate),
        exdate: date_properties(component, ICalendarProperty::Exdate),
        status: text_property(component, ICalendarProperty::Status),
        provider_color: None,
        conference_url: crate::meeting::ical_conference(&event_details).map(|link| link.url),
        sequence: component
            .entries
            .iter()
            .find(|entry| entry.name == ICalendarProperty::Sequence)
            .and_then(|entry| entry.values.first())
            .and_then(|value| match value {
                ICalendarValue::Integer(value) => Some(*value),
                _ => None,
            }),
        attendees: parse_attendees(&event_details),
        reminders: parse_reminders(&event_details),
        // Keep the exact canonical body returned by the server. Re-serializing through the parser
        // would make a later server-state comparison partly a comparison with our own formatter.
        raw_ical: Some(input.to_string()),
    })
}

/// A content line's name and parameters, and its value. A `:` inside a quoted parameter
/// (`CN="Lee, Sam: Ops"`) is not the one between them.
fn split_line(line: &str) -> Option<(&str, &str)> {
    let head = split_unquoted(line, ':').next()?;
    Some((head, line.get(head.len() + 1..)?))
}

fn split_unquoted(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    text.split(move |ch| {
        quoted ^= ch == '"';
        !quoted && ch == separator
    })
}

fn parse_attendees(input: &str) -> Vec<CalendarAttendee> {
    unfold(input)
        .into_iter()
        .filter(|line| line.to_ascii_uppercase().starts_with("ATTENDEE"))
        .filter_map(|line| {
            let (head, value) = split_line(&line)?;
            let mut attendee = CalendarAttendee {
                email: value
                    .strip_prefix("mailto:")
                    .or_else(|| value.strip_prefix("MAILTO:"))
                    .unwrap_or(value)
                    .to_string(),
                display_name: None,
                role: "required".into(),
                status: "needs-action".into(),
                is_self: false,
            };
            for parameter in split_unquoted(head, ';').skip(1) {
                let Some((key, value)) = parameter.split_once('=') else {
                    continue;
                };
                match key.to_ascii_uppercase().as_str() {
                    "CN" => attendee.display_name = Some(value.trim_matches('"').into()),
                    "ROLE" => attendee.role = value.to_ascii_lowercase(),
                    "PARTSTAT" => attendee.status = value.to_ascii_lowercase(),
                    "X-SNAIL-SELF" => attendee.is_self = value.eq_ignore_ascii_case("TRUE"),
                    _ => {}
                }
            }
            Some(attendee)
        })
        .collect()
}

fn parse_reminders(input: &str) -> Vec<CalendarReminder> {
    let mut inside = false;
    let mut reminders = Vec::new();
    for line in unfold(input) {
        match line.to_ascii_uppercase().as_str() {
            "BEGIN:VALARM" => inside = true,
            "END:VALARM" => inside = false,
            _ if inside => {
                if let Some(value) = line
                    .strip_prefix("TRIGGER:-PT")
                    .and_then(|value| value.strip_suffix('M'))
                    && let Ok(minutes) = value.parse()
                {
                    reminders.push(CalendarReminder::MinutesBefore(minutes));
                } else if let Some(value) = line.strip_prefix("X-SNAIL-SAME-DAY-MINUTE:")
                    && let Ok(minute) = value.parse()
                {
                    reminders.push(CalendarReminder::SameDayMinute(minute));
                } else if let Some((head, value)) = line.split_once(':')
                    && head.eq_ignore_ascii_case("TRIGGER;VALUE=DATE-TIME")
                    && let Ok(date) = chrono::NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%SZ")
                {
                    reminders.push(CalendarReminder::Absolute(date.and_utc().timestamp()));
                }
            }
            _ => {}
        }
    }
    reminders
}

fn text_property(
    component: &calcard::icalendar::ICalendarComponent,
    property: ICalendarProperty,
) -> Option<String> {
    component
        .entries
        .iter()
        .find(|entry| entry.name == property)
        .and_then(|entry| entry.values.first())
        .and_then(ICalendarValue::as_text)
        .map(str::to_string)
}

fn property_string(
    component: &calcard::icalendar::ICalendarComponent,
    property: ICalendarProperty,
) -> Option<String> {
    component
        .entries
        .iter()
        .find(|entry| entry.name == property)
        .and_then(|entry| entry.values.first())
        .and_then(|value| value.clone().into_text())
        .map(|value| value.into_owned())
}

fn date_properties(
    component: &calcard::icalendar::ICalendarComponent,
    name: ICalendarProperty,
) -> Option<String> {
    let values = component
        .entries
        .iter()
        .filter(|entry| entry.name == name)
        .flat_map(|entry| &entry.values)
        .filter_map(|value| value.clone().into_text())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join("\n"))
}

fn unfold(input: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in input.replace("\r\n", "\n").split('\n') {
        if (line.starts_with(' ') || line.starts_with('\t')) && !lines.is_empty() {
            lines.last_mut().unwrap().push_str(&line[1..]);
        } else {
            lines.push(line.to_string());
        }
    }
    lines
}

/// The most a calendar file may be, for import and subscriptions (backlog-calendar C1.4, C1.5).
pub const MAX_CALENDAR_FILE_BYTES: usize = 64 * 1024 * 1024;

/// A whole calendar file, read into events (C1.4, C1.5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedCalendar {
    /// `X-WR-CALNAME`, the name calendar apps show.
    pub name: Option<String>,
    /// `REFRESH-INTERVAL` or `X-PUBLISHED-TTL`: how often a subscription asks to be read.
    pub refresh_secs: Option<i64>,
    /// Masters and moved occurrences. A master's `remote_id` is its UID; a moved occurrence's
    /// `recurring_event_id` is that UID and its `original_start` the epoch it replaces.
    pub events: Vec<CalendarEvent>,
    /// VEVENTs that could not be read, so the caller can say so.
    pub skipped: usize,
}

/// Read a calendar file with any number of events.
pub fn parse_calendar_file(input: &str) -> Result<ParsedCalendar> {
    if input.len() > MAX_CALENDAR_FILE_BYTES {
        bail!(
            "The calendar file is larger than {} MB",
            MAX_CALENDAR_FILE_BYTES >> 20
        );
    }
    let lines = unfold(input);
    if !lines
        .iter()
        .any(|line| line.trim().eq_ignore_ascii_case("BEGIN:VCALENDAR"))
    {
        bail!("This is not a calendar file.");
    }
    let header_value = |name: &str| {
        lines
            .iter()
            .take_while(|line| !line.to_ascii_uppercase().starts_with("BEGIN:VEVENT"))
            .find(|line| {
                let upper = line.to_ascii_uppercase();
                upper.starts_with(&format!("{name}:")) || upper.starts_with(&format!("{name};"))
            })
            .and_then(|line| line.split_once(':'))
            .map(|(_, value)| unescape_text(value.trim()))
            .filter(|value| !value.is_empty())
    };
    let name = header_value("X-WR-CALNAME");
    let refresh_secs = header_value("REFRESH-INTERVAL")
        .or_else(|| header_value("X-PUBLISHED-TTL"))
        .and_then(|value| iso_duration_secs(&value));

    let mut events = Vec::new();
    let mut skipped = 0;
    for (index, chunk) in split_calendar(&lines).into_iter().enumerate() {
        match parse_file_event(index, &chunk) {
            Ok(event) => events.push(event),
            Err(error) => {
                log::debug!("calendar file: skipped an event: {error:#}");
                skipped += 1;
            }
        }
    }
    Ok(ParsedCalendar {
        name,
        refresh_secs,
        events,
        skipped,
    })
}

/// One event of a file, keyed for storage outside CalDAV: by UID, not by resource address.
fn parse_file_event(index: usize, chunk: &str) -> Result<CalendarEvent> {
    let mut event = parse_event_resource("", None, chunk)?;
    let uid = event
        .ical_uid
        .clone()
        .unwrap_or_else(|| format!("snail-import-{index}-{}", stable_hash(chunk)));
    event.href = None;
    event.etag = None;
    event.ical_uid = Some(uid.clone());
    match recurrence_instant(chunk, event.tz.as_deref()) {
        Some(original) => {
            event.remote_id = format!("{uid}#{original}");
            event.recurring_event_id = Some(uid);
            event.original_start = Some(original.to_string());
        }
        None if event.original_start.is_some() => bail!("unreadable RECURRENCE-ID"),
        None => {
            event.remote_id = uid;
            event.recurring_event_id = None;
            event.original_start = None;
        }
    }
    event
        .start_utc
        .context("the event has no start")
        .map(|_| event)
}

/// One VCALENDAR per VEVENT, each carrying the file's VTIMEZONEs so its times still resolve.
fn split_calendar(lines: &[String]) -> Vec<String> {
    let mut timezones: Vec<String> = Vec::new();
    let mut events: Vec<Vec<String>> = Vec::new();
    let mut current: Option<(&str, Vec<String>)> = None;
    let mut depth = 0usize;
    for line in lines {
        let upper = line.trim_end().to_ascii_uppercase();
        if current.is_none() {
            let kind = match upper.as_str() {
                "BEGIN:VEVENT" => "VEVENT",
                "BEGIN:VTIMEZONE" => "VTIMEZONE",
                _ => continue,
            };
            current = Some((kind, vec![line.trim_end().to_string()]));
            depth = 1;
            continue;
        }
        let Some((kind, block)) = current.as_mut() else {
            continue;
        };
        block.push(line.trim_end().to_string());
        if upper.starts_with("BEGIN:") {
            depth += 1;
        } else if upper.starts_with("END:") {
            depth -= 1;
            if depth == 0 {
                let done = std::mem::take(block);
                if *kind == "VEVENT" {
                    events.push(done);
                } else {
                    timezones.extend(done);
                }
                current = None;
            }
        }
    }
    let zones = timezones.join("\r\n");
    events
        .into_iter()
        .map(|event| {
            let mut out =
                String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Snail//Import//EN\r\n");
            if !zones.is_empty() {
                out.push_str(&zones);
                out.push_str("\r\n");
            }
            out.push_str(&event.join("\r\n"));
            out.push_str("\r\nEND:VCALENDAR\r\n");
            out
        })
        .collect()
}

/// The instant a `RECURRENCE-ID` names, as an epoch: UTC, a date, or a time in its `TZID` (else
/// the event's zone, else UTC).
fn recurrence_instant(chunk: &str, event_tz: Option<&str>) -> Option<i64> {
    let line = unfold(chunk)
        .into_iter()
        .find(|line| line.to_ascii_uppercase().starts_with("RECURRENCE-ID"))?;
    let (params, value) = line.split_once(':')?;
    let value = value.trim();
    if value.len() == 8 {
        let date = chrono::NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp());
    }
    if let Some(utc) = value.strip_suffix('Z').or_else(|| value.strip_suffix('z')) {
        let naive = chrono::NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%S").ok()?;
        return Some(naive.and_utc().timestamp());
    }
    let naive = chrono::NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    let tzid = params
        .split(';')
        .find_map(|param| {
            param
                .split_once('=')
                .filter(|(key, _)| key.eq_ignore_ascii_case("TZID"))
        })
        .map(|(_, zone)| zone.trim_matches('"').to_string());
    let zone: Option<ChronoTz> = tzid
        .as_deref()
        .and_then(|zone| zone.parse().ok())
        .or_else(|| event_tz.and_then(|zone| zone.parse().ok()));
    match zone {
        Some(zone) => {
            use chrono::TimeZone as _;
            zone.from_local_datetime(&naive)
                .earliest()
                .map(|time| time.timestamp())
        }
        None => Some(naive.and_utc().timestamp()),
    }
}

/// Write events as one calendar file (C1.4). Moved occurrences follow their series.
pub fn serialize_calendar(name: Option<&str>, events: &[CalendarEvent]) -> Result<String> {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        "PRODID:-//Snail//Calendar export//EN".to_string(),
        "CALSCALE:GREGORIAN".to_string(),
    ];
    if let Some(name) = name {
        lines.push(format!("X-WR-CALNAME:{}", ical_text(name)));
    }
    for event in events {
        if event.start_utc.is_none() || event.end_utc.is_none() {
            continue;
        }
        let one = serialize_event(event)?;
        lines.extend(
            one.split("\r\n")
                .skip_while(|line| *line != "BEGIN:VEVENT")
                .take_while(|line| *line != "END:VCALENDAR")
                .map(str::to_string),
        );
    }
    lines.push("END:VCALENDAR".into());
    let mut out = String::new();
    for line in lines {
        out.push_str(&fold_line(&line));
        out.push_str("\r\n");
    }
    Ok(out)
}

/// RFC 5545 §3.1: lines longer than 75 octets continue on the next line after a space.
fn fold_line(line: &str) -> String {
    if line.len() <= 75 {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + line.len() / 74 * 3);
    let mut width = 0;
    for ch in line.chars() {
        let size = ch.len_utf8();
        let limit = if out.is_empty() || width == 0 { 75 } else { 74 };
        if width + size > limit && width > 0 {
            out.push_str("\r\n ");
            width = 0;
        }
        out.push(ch);
        width += size;
    }
    out
}

fn unescape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// `PT12H`, `P1D`, `P1W`, `PT1H30M` in seconds.
fn iso_duration_secs(value: &str) -> Option<i64> {
    let value = value.trim().to_ascii_uppercase();
    let rest = value.strip_prefix('P')?;
    let mut total = 0i64;
    let mut number = String::new();
    let mut in_time = false;
    for ch in rest.chars() {
        match ch {
            'T' => in_time = true,
            '0'..='9' => number.push(ch),
            unit => {
                let amount: i64 = number.parse().ok()?;
                number.clear();
                total += amount
                    * match (unit, in_time) {
                        ('W', false) => 7 * 86_400,
                        ('D', false) => 86_400,
                        ('H', true) => 3_600,
                        ('M', true) => 60,
                        ('S', true) => 1,
                        _ => return None,
                    };
            }
        }
    }
    (total > 0).then_some(total)
}

fn stable_hash(value: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_calendar_file_splits_into_events_with_their_timezones_and_overrides() {
        let input = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Team\\, shared\r\n\
REFRESH-INTERVAL;VALUE=DURATION:PT12H\r\n\
BEGIN:VTIMEZONE\r\nTZID:Pacific Standard Time\r\nX-MICROSOFT-CDO-TZID:4\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:weekly@x\r\nDTSTART;TZID=Pacific Standard Time:20260105T090000\r\n\
DTEND;TZID=Pacific Standard Time:20260105T093000\r\nRRULE:FREQ=WEEKLY\r\nSUMMARY:Standup\r\n\
BEGIN:VALARM\r\nTRIGGER:-PT10M\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:weekly@x\r\nRECURRENCE-ID;TZID=Pacific Standard Time:20260112T090000\r\n\
DTSTART;TZID=Pacific Standard Time:20260112T100000\r\n\
DTEND;TZID=Pacific Standard Time:20260112T103000\r\nSUMMARY:Standup (moved)\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:day@x\r\nDTSTART;VALUE=DATE:20260201\r\nDTEND;VALUE=DATE:20260202\r\n\
SUMMARY:Holiday\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:No start\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_calendar_file(input).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Team, shared"));
        assert_eq!(parsed.refresh_secs, Some(12 * 3600));
        assert_eq!(parsed.skipped, 1);
        assert_eq!(parsed.events.len(), 3);
        let master = &parsed.events[0];
        assert_eq!(master.remote_id, "weekly@x");
        assert_eq!(master.tz.as_deref(), Some("America/Los_Angeles"));
        assert_eq!(master.reminders, vec![CalendarReminder::MinutesBefore(10)]);
        let moved = &parsed.events[1];
        assert_eq!(moved.recurring_event_id.as_deref(), Some("weekly@x"));
        // 09:00 Pacific on 12 January is 17:00 UTC.
        assert_eq!(moved.original_start.as_deref(), Some("1768237200"));
        assert_eq!(moved.start_utc, Some(1_768_240_800));
        assert!(parsed.events[2].all_day);

        let exported = serialize_calendar(Some("Team"), &parsed.events).unwrap();
        let again = parse_calendar_file(&exported).unwrap();
        assert_eq!(again.name.as_deref(), Some("Team"));
        assert_eq!(again.events.len(), 3);
        assert_eq!(again.events[1].original_start, moved.original_start);
        assert_eq!(again.events[0].start_utc, master.start_utc);
        assert!(exported.lines().all(|line| line.len() <= 76));
    }

    #[test]
    fn durations_and_non_calendars() {
        assert_eq!(iso_duration_secs("P1W"), Some(604_800));
        assert_eq!(iso_duration_secs("PT1H30M"), Some(5_400));
        assert_eq!(iso_duration_secs("P1DT12H"), Some(129_600));
        assert_eq!(iso_duration_secs("junk"), None);
        assert!(parse_calendar_file("<html>not here</html>").is_err());
        let long = format!("DESCRIPTION:{}", "é".repeat(100));
        assert!(fold_line(&long).split("\r\n").all(|line| line.len() <= 75));
        assert_eq!(fold_line(&long).replace("\r\n ", ""), long);
    }

    #[test]
    fn exchange_timezone_resolves_through_vtimezone() {
        let input = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTIMEZONE\r\nTZID:Pacific Standard Time\r\nX-MICROSOFT-CDO-TZID:4\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:exchange@example.com\r\nDTSTART;TZID=Pacific Standard Time:20260115T090000\r\nDTEND;TZID=Pacific Standard Time:20260115T100000\r\nSUMMARY:West coast call\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let event = parse_event_resource("/cal/a.ics", Some("\"1\""), input).unwrap();
        assert_eq!(event.ical_uid.as_deref(), Some("exchange@example.com"));
        assert_eq!(event.tz.as_deref(), Some("America/Los_Angeles"));
        assert_eq!(event.start_utc, Some(1_768_496_400));
        assert_eq!(event.href.as_deref(), Some("/cal/a.ics"));
    }

    #[test]
    fn recurrence_master_is_not_replaced_by_unbounded_instances() {
        let input = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:weekly@example.com\r\nDTSTART:20260101T150000Z\r\nDTEND:20260101T160000Z\r\nRRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let event = parse_event_resource("/opaque-name.ics", None, input).unwrap();
        assert_eq!(event.remote_id, "/opaque-name.ics");
        assert_eq!(event.rrule.as_deref(), Some("FREQ=WEEKLY"));
    }

    #[test]
    fn range_expansion_keeps_a_wall_clock_time_across_dst() {
        let zone: ChronoTz = "America/New_York".parse().unwrap();
        let local = |year, month, day, hour| {
            use chrono::TimeZone as _;
            zone.with_ymd_and_hms(year, month, day, hour, 0, 0)
                .single()
                .unwrap()
                .timestamp()
        };
        let event = CalendarEvent {
            remote_id: "weekly".into(),
            ical_uid: Some("weekly@example.com".into()),
            start_utc: Some(local(2026, 3, 1, 9)),
            end_utc: Some(local(2026, 3, 1, 10)),
            tz: Some("America/New_York".into()),
            rrule: Some("FREQ=WEEKLY;COUNT=4".into()),
            ..Default::default()
        };
        let occurrences =
            expand_event_between(&event, local(2026, 3, 1, 0), local(2026, 3, 31, 0)).unwrap();
        assert_eq!(occurrences.len(), 4);
        let utc_hours: Vec<_> = occurrences
            .iter()
            .map(|event| {
                DateTime::<Utc>::from_timestamp(event.start_utc, 0)
                    .unwrap()
                    .hour()
            })
            .collect();
        assert_eq!(utc_hours, vec![14, 13, 13, 13]);
    }

    /// What `expand_event_between` answered when it expanded every rule to the cap first.
    fn expanded_to_the_cap(event: &CalendarEvent, start: i64, end: i64) -> Vec<(i64, i64)> {
        let calendar = ICalendar::parse(synthetic_calendar(event).unwrap()).unwrap();
        let utc = Tz::from_str("Etc/UTC").unwrap();
        let mut found: Vec<_> = calendar
            .expand_dates(utc, 20_000)
            .events
            .into_iter()
            .map(|occurrence| {
                let starts = occurrence.start.timestamp();
                let ends = match occurrence.end {
                    TimeOrDelta::Time(ends) => ends.timestamp(),
                    TimeOrDelta::Delta(delta) => starts + delta.num_seconds(),
                };
                (starts, ends)
            })
            .filter(|(starts, ends)| *starts < end && *ends > start)
            .collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn ending_rules_after_the_range_changes_no_occurrence_in_it() {
        const DAY: i64 = 86_400;
        // 1 January 2026, 04:30 UTC: still New Year's Eve in the Americas.
        let base = 1_767_241_800;
        for rule in [
            "FREQ=DAILY",
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,TH",
            "FREQ=MONTHLY;BYMONTHDAY=-1",
            "FREQ=MONTHLY;BYDAY=2TU",
            "FREQ=YEARLY",
            "FREQ=DAILY;COUNT=20",
            "FREQ=DAILY;UNTIL=20260120T120000Z",
        ] {
            for zone in ["UTC", "Pacific/Kiritimati", "America/Los_Angeles"] {
                for all_day in [false, true] {
                    let start = if all_day { base - base % DAY } else { base };
                    let event = CalendarEvent {
                        remote_id: "series".into(),
                        start_utc: Some(start),
                        end_utc: Some(start + if all_day { DAY } else { 3_600 }),
                        tz: (!all_day).then(|| zone.into()),
                        all_day,
                        rrule: Some(rule.into()),
                        ..Default::default()
                    };
                    for (from, days) in [(-30, 10), (-1, 2), (0, 1), (10, 31), (400, 7)] {
                        let from = start + from * DAY;
                        let to = from + days * DAY;
                        let found: Vec<_> = expand_event_between(&event, from, to)
                            .unwrap()
                            .into_iter()
                            .map(|occurrence| (occurrence.start_utc, occurrence.end_utc))
                            .collect();
                        assert_eq!(
                            found,
                            expanded_to_the_cap(&event, from, to),
                            "{rule} in {zone}, all day {all_day}, from {from} for {days} days"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn one_off_events_are_filtered_to_the_requested_range() {
        let event = CalendarEvent {
            remote_id: "one".into(),
            start_utc: Some(100),
            end_utc: Some(200),
            ..Default::default()
        };
        assert_eq!(expand_event_between(&event, 150, 300).unwrap().len(), 1);
        assert!(expand_event_between(&event, 200, 300).unwrap().is_empty());
    }

    #[test]
    fn rrule_count_until_byday_bymonthday_and_bysetpos_expand() {
        let event = CalendarEvent {
            remote_id: "monthly".into(),
            start_utc: DateTime::parse_from_rfc3339("2026-01-05T15:00:00Z")
                .ok()
                .map(|date| date.timestamp()),
            end_utc: DateTime::parse_from_rfc3339("2026-01-05T16:00:00Z")
                .ok()
                .map(|date| date.timestamp()),
            rrule: Some(
                "FREQ=MONTHLY;COUNT=3;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=1;BYMONTHDAY=1,2,3,4,5,6,7"
                    .into(),
            ),
            ..Default::default()
        };
        let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .timestamp();
        let end = DateTime::parse_from_rfc3339("2026-05-01T00:00:00Z")
            .unwrap()
            .timestamp();
        let occurrences = expand_event_between(&event, start, end).unwrap();
        assert_eq!(occurrences.len(), 3);
        assert_eq!(
            DateTime::<Utc>::from_timestamp(occurrences[1].start_utc, 0)
                .unwrap()
                .day(),
            2
        );
    }

    #[test]
    fn rdate_adds_and_exdate_removes_occurrences() {
        let event = CalendarEvent {
            remote_id: "dates".into(),
            start_utc: Some(1_767_268_800), // 2026-01-01 12:00Z
            end_utc: Some(1_767_272_400),
            rrule: Some("FREQ=DAILY;COUNT=3".into()),
            rdate: Some("20260110T120000Z".into()),
            exdate: Some("20260102T120000Z".into()),
            ..Default::default()
        };
        let occurrences = expand_event_between(&event, 1_767_225_600, 1_768_176_000).unwrap();
        let starts: Vec<_> = occurrences.iter().map(|item| item.start_utc).collect();
        assert_eq!(starts.len(), 3);
        assert!(!starts.contains(&1_767_355_200));
        assert!(starts.contains(&1_768_046_400));
    }

    #[test]
    fn attendee_reply_is_a_single_recipient_imip_payload_without_alarms() {
        let invite = CalendarEvent {
            remote_id: "invite".into(),
            ical_uid: Some("invite@example.com".into()),
            summary: Some("Planning".into()),
            start_utc: Some(1_767_268_800),
            end_utc: Some(1_767_272_400),
            attendees: vec![
                CalendarAttendee {
                    email: "me@example.com".into(),
                    display_name: Some("Me".into()),
                    role: "required".into(),
                    status: "needs-action".into(),
                    is_self: true,
                },
                CalendarAttendee {
                    email: "other@example.com".into(),
                    display_name: None,
                    role: "required".into(),
                    status: "accepted".into(),
                    is_self: false,
                },
            ],
            reminders: vec![CalendarReminder::MinutesBefore(10)],
            ..Default::default()
        };
        let raw =
            serialize_attendee_reply(&invite, "me@example.com", "accepted", "host@example.com")
                .unwrap();
        assert!(raw.contains("METHOD:REPLY"));
        assert!(raw.contains("ORGANIZER:mailto:host@example.com"));
        assert!(raw.contains("ATTENDEE;ROLE=REQUIRED;PARTSTAT=ACCEPTED"));
        assert!(!raw.contains("other@example.com"));
        assert!(!raw.contains("VALARM"));
        assert_eq!(
            organizer_address("ORGANIZER;CN=Host:MAILTO:host@example.com\r\n"),
            Some("host@example.com".into())
        );
    }
}
