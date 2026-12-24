//! Invitations by mail: iTIP messages (RFC 5546) as iMIP sends them (RFC 6047).
//!
//! A calendar server that schedules sends these itself. Snail writes them for the calendars of
//! this computer and for servers that do not.

use super::edit::{base, copy_component, events, guest, parse, resolver};
use super::motion::{date_at, instant, property, recurrence_id, set};
use super::*;
use calcard::icalendar::{ICalendarComponent, ICalendarEntry, ICalendarParameterName};

/// What a calendar part of a message asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvitationMethod {
    /// An event for whoever wants it.
    Publish,
    /// An invitation, or a change to one.
    Request,
    /// A guest's answer.
    Reply,
    /// The event, or one occurrence, does not take place.
    Cancel,
}

impl InvitationMethod {
    fn read(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_uppercase().as_str() {
            "PUBLISH" => Self::Publish,
            "REQUEST" | "ADD" => Self::Request,
            "REPLY" => Self::Reply,
            "CANCEL" => Self::Cancel,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Publish => "PUBLISH",
            Self::Request => "REQUEST",
            Self::Reply => "REPLY",
            Self::Cancel => "CANCEL",
        }
    }
}

/// A calendar part of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invitation {
    pub method: InvitationMethod,
    /// `raw_ical` is the text as it came.
    pub event: CalendarEvent,
    pub organizer: Option<String>,
    /// The start this occurrence had in its series, when it is about one occurrence only.
    pub occurrence: Option<i64>,
}

/// Read the calendar part of a message. `method` is the one its content type names.
pub fn parse_invitation(text: &str, method: Option<&str>) -> Option<Invitation> {
    let event = parse_event_resource("imip:invite", None, text).ok()?;
    let raw = parse(text).ok()?;
    let named = property_string(raw.components.first()?, ICalendarProperty::Method);
    let method = match named.as_deref().or(method) {
        Some(method) => InvitationMethod::read(method)?,
        None => InvitationMethod::Publish,
    };
    let all = events(&raw);
    let component = &raw.components[base(&raw, &all).ok()? as usize];
    Some(Invitation {
        method,
        organizer: organizer_address(text),
        occurrence: recurrence_id(component, &resolver(&raw)),
        event,
    })
}

/// The address of the organizer. Parameters such as CN are ignored.
pub fn organizer_address(input: &str) -> Option<String> {
    organizer(input).map(|(address, _)| address)
}

/// The organizer's address and name.
pub fn organizer(input: &str) -> Option<(String, Option<String>)> {
    unfold(input).into_iter().find_map(|line| {
        if !line
            .get(..9)
            .is_some_and(|name| name.eq_ignore_ascii_case("ORGANIZER"))
        {
            return None;
        }
        let (parameters, value) = property_line(&line)?;
        let name = parameters.into_iter().find_map(|parameter| {
            let (key, name) = parameter.split_once('=')?;
            key.eq_ignore_ascii_case("CN")
                .then(|| name.trim_matches('"').to_string())
        });
        Some((mail_address(value).to_string(), name))
    })
}

/// Write an event and keep the organizer that an earlier version of it names.
pub fn serialize_event_after(event: &CalendarEvent, earlier: Option<&str>) -> Result<String> {
    let text = serialize_event(event)?;
    match earlier.and_then(organizer) {
        Some((address, name)) if !event.attendees.is_empty() => {
            with_organizer(&text, (&address, name.as_deref()))
        }
        _ => Ok(text),
    }
}

/// The invitation as it goes into the invited person's own calendar, with their answer.
pub fn answer_invitation(text: &str, email: &str, status: &str) -> Result<String> {
    let mut raw = parse(&without_method(text)?)?;
    let answer = partstat(status)?;
    let mut found = false;
    for id in events(&raw) {
        for entry in &mut raw.components[id as usize].entries {
            if entry.name == ICalendarProperty::Attendee
                && guest(entry).is_some_and(|guest| guest.eq_ignore_ascii_case(email))
            {
                set_answer(entry, &answer);
                found = true;
            }
        }
    }
    if !found {
        bail!("{email} is not invited");
    }
    write(&raw)
}

/// The text of an event without the method, which only a message has.
pub fn without_method(text: &str) -> Result<String> {
    let mut raw = parse(text)?;
    raw.components[0]
        .entries
        .retain(|entry| entry.name != ICalendarProperty::Method);
    write(&raw)
}

/// The answer of one guest, for the organizer. It names no other guest and has no alarms.
pub fn serialize_attendee_reply(
    invite: &CalendarEvent,
    attendee_email: &str,
    status: &str,
    organizer_email: &str,
) -> Result<String> {
    let answer = partstat(status)?;
    let source = match &invite.raw_ical {
        Some(raw) => raw.clone(),
        None => serialize_event(invite)?,
    };
    let mut raw = parse(&source)?;
    let event = base(&raw, &events(&raw))?;
    let component = &mut raw.components[event as usize];
    component.component_ids.clear();
    component.entries.retain(|entry| {
        use ICalendarProperty::*;
        match entry.name {
            Uid | RecurrenceId | Dtstart | Dtend | Duration | Sequence | Summary | Organizer => {
                true
            }
            Attendee => {
                guest(entry).is_some_and(|guest| guest.eq_ignore_ascii_case(attendee_email))
            }
            _ => false,
        }
    });
    let mut answered = false;
    for entry in &mut component.entries {
        if entry.name == ICalendarProperty::Attendee {
            set_answer(entry, &answer);
            hide_own_parameters(entry);
            answered = true;
        }
    }
    if !answered {
        bail!("{attendee_email} is not invited");
    }
    if property(component, ICalendarProperty::Organizer).is_none() {
        component.entries.push(line(&format!(
            "ORGANIZER:mailto:{}",
            organizer_email.trim()
        ))?);
    }
    message(raw, vec![event], InvitationMethod::Reply)
}

/// The message to the guests of an event of the user's own.
///
/// `only` limits it to one occurrence, by the start that one had in its series. A cancellation
/// names just the guests of `event`, so whoever was removed is told and nobody else is.
pub fn invitation_for_guests(
    event: &CalendarEvent,
    method: InvitationMethod,
    organizer: (&str, Option<&str>),
    only: Option<i64>,
) -> Result<String> {
    let source = match &event.raw_ical {
        Some(raw) => raw.clone(),
        None => serialize_event(event)?,
    };
    let mut raw = parse(&source)?;
    let mut kept = events(&raw);
    if let Some(occurrence) = only {
        let zones = resolver(&raw);
        let changed = kept
            .iter()
            .copied()
            .find(|id| recurrence_id(&raw.components[*id as usize], &zones) == Some(occurrence));
        let id = match changed {
            Some(id) => id,
            None => {
                // An occurrence like the others: the series at that time.
                let id = base(&raw, &kept)?;
                let template = &raw.components[id as usize];
                let start = property(template, ICalendarProperty::Dtstart)
                    .context("The event has no start.")?;
                let first = instant(start, &zones, None).context("The event has no start.")?;
                let mut identity = date_at(start, occurrence, &zones, None)?;
                let begins = identity.clone();
                identity.name = ICalendarProperty::RecurrenceId;
                let ends = property(template, ICalendarProperty::Dtend)
                    .map(|end| {
                        let length = instant(end, &zones, start.tz_id()).unwrap_or(first) - first;
                        date_at(end, occurrence + length, &zones, start.tz_id())
                    })
                    .transpose()?;
                let mut one = template.clone();
                one.entries.retain(|entry| {
                    !matches!(
                        entry.name,
                        ICalendarProperty::Rrule
                            | ICalendarProperty::Rdate
                            | ICalendarProperty::Exdate
                    )
                });
                set(&mut one, begins);
                set(&mut one, identity);
                if let Some(ends) = ends {
                    set(&mut one, ends);
                }
                raw.components.push(one);
                (raw.components.len() - 1) as u32
            }
        };
        kept = vec![id];
    }
    let names: Vec<String> = event
        .attendees
        .iter()
        .map(|attendee| attendee.email.to_ascii_lowercase())
        .collect();
    for id in &kept {
        let component = &mut raw.components[*id as usize];
        component.component_ids.clear();
        component.entries.retain(|entry| {
            entry.name != ICalendarProperty::Attendee
                || method != InvitationMethod::Cancel
                || guest(entry).is_some_and(|guest| names.contains(&guest))
        });
        for entry in &mut component.entries {
            if entry.name != ICalendarProperty::Attendee {
                continue;
            }
            hide_own_parameters(entry);
            entry
                .params
                .retain(|parameter| parameter.name != ICalendarParameterName::Rsvp);
            let unanswered = !entry.params.iter().any(|parameter| {
                parameter.name == ICalendarParameterName::Partstat
                    && !matches!(
                        parameter.value,
                        calcard::icalendar::ICalendarParameterValue::Partstat(
                            calcard::icalendar::ICalendarParticipationStatus::NeedsAction
                        )
                    )
            });
            if unanswered {
                entry
                    .params
                    .extend(line("ATTENDEE;RSVP=TRUE:mailto:x")?.params);
            }
        }
        if property(component, ICalendarProperty::Organizer).is_none() {
            component.entries.push(organizer_line(organizer)?);
        }
        if method == InvitationMethod::Cancel {
            set(component, line("STATUS:CANCELLED")?);
            let sequence = event.sequence.unwrap_or(0) + 1;
            set(component, line(&format!("SEQUENCE:{sequence}"))?);
        }
    }
    message(raw, kept, method)
}

/// Say who invites, in an event of the user's own that has guests and no organizer yet.
pub fn with_organizer(text: &str, organizer: (&str, Option<&str>)) -> Result<String> {
    let mut raw = parse(text)?;
    for id in events(&raw) {
        let component = &mut raw.components[id as usize];
        if property(component, ICalendarProperty::Attendee).is_some()
            && property(component, ICalendarProperty::Organizer).is_none()
        {
            component.entries.push(organizer_line(organizer)?);
        }
    }
    write(&raw)
}

/// Add the rules of each time zone the text names and does not explain, which the standard asks
/// for and Outlook needs.
pub fn with_timezones(text: &str) -> Result<String> {
    let mut raw = parse(text)?;
    add_timezones(&mut raw)?;
    write(&raw)
}

fn organizer_line((address, name): (&str, Option<&str>)) -> Result<ICalendarEntry> {
    line(&match name.filter(|name| !name.trim().is_empty()) {
        Some(name) => format!("ORGANIZER;CN={}:mailto:{address}", ical_param(name.trim())),
        None => format!("ORGANIZER:mailto:{address}"),
    })
}

/// A message with these events and nothing else but the time zones.
fn message(raw: ICalendar, kept: Vec<u32>, method: InvitationMethod) -> Result<String> {
    let mut out = parse(
        "BEGIN:VCALENDAR\r\nPRODID:-//Snail//Invitation//EN\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n",
    )?;
    out.components[0]
        .entries
        .push(line(&format!("METHOD:{}", method.name()))?);
    let zones = raw.components[0]
        .component_ids
        .iter()
        .copied()
        .filter(|id| {
            raw.components[*id as usize].component_type == ICalendarComponentType::VTimezone
        });
    let now = line(&format!(
        "DTSTAMP:{}",
        ical_timestamp(Utc::now().timestamp())
    ))?;
    for id in zones.chain(kept) {
        let id = copy_component(&raw, id, &mut out);
        let component = &mut out.components[id as usize];
        if component.component_type == ICalendarComponentType::VEvent {
            set(component, now.clone());
        }
        out.components[0].component_ids.push(id);
    }
    add_timezones(&mut out)?;
    write(&out)
}

fn write(raw: &ICalendar) -> Result<String> {
    let mut text = String::new();
    raw.write_to(&mut text)?;
    Ok(text)
}

/// One property, read from its text.
fn line(text: &str) -> Result<ICalendarEntry> {
    let calendar = parse(&format!(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\n{text}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    ))?;
    calendar
        .components
        .get(1)
        .and_then(|event| event.entries.first())
        .cloned()
        .with_context(|| format!("not a calendar property: {text}"))
}

fn partstat(status: &str) -> Result<ICalendarEntry> {
    let status = status.to_ascii_uppercase();
    if !matches!(status.as_str(), "ACCEPTED" | "TENTATIVE" | "DECLINED") {
        bail!("invalid RSVP status");
    }
    line(&format!("ATTENDEE;PARTSTAT={status}:mailto:x"))
}

fn set_answer(entry: &mut ICalendarEntry, answer: &ICalendarEntry) {
    entry.params.retain(|parameter| {
        !matches!(
            parameter.name,
            ICalendarParameterName::Partstat | ICalendarParameterName::Rsvp
        )
    });
    entry.params.extend(answer.params.iter().cloned());
}

fn hide_own_parameters(entry: &mut ICalendarEntry) {
    entry.params.retain(|parameter| {
        !matches!(&parameter.name, ICalendarParameterName::Other(name)
            if name.to_ascii_uppercase().starts_with("X-SNAIL-"))
    });
}

fn add_timezones(raw: &mut ICalendar) -> Result<()> {
    let explained: Vec<String> = raw
        .components
        .iter()
        .filter(|component| component.component_type == ICalendarComponentType::VTimezone)
        .filter_map(|component| text_property(component, ICalendarProperty::Tzid))
        .collect();
    let mut missing: Vec<(String, i32)> = Vec::new();
    for id in events(raw) {
        let component: &ICalendarComponent = &raw.components[id as usize];
        for entry in &component.entries {
            let Some(zone) = entry.tz_id() else { continue };
            if explained.iter().any(|known| known == zone)
                || missing.iter().any(|(known, _)| known == zone)
            {
                continue;
            }
            let year = match entry.values.first() {
                Some(ICalendarValue::PartialDateTime(date)) => date.year.map(i32::from),
                _ => None,
            };
            missing.push((zone.to_string(), year.unwrap_or(2000)));
        }
    }
    let mut ids = Vec::new();
    for (zone, year) in missing {
        let Ok(known) = zone.parse::<ChronoTz>() else {
            continue;
        };
        let rules = parse(&format!(
            "BEGIN:VCALENDAR\r\n{}END:VCALENDAR\r\n",
            timezone_text(known, year)
        ))?;
        ids.push(copy_component(&rules, 1, raw));
    }
    ids.append(&mut raw.components[0].component_ids);
    raw.components[0].component_ids = ids;
    Ok(())
}

/// The two clock changes of a zone in the year before `year`, as yearly rules. A zone whose
/// changes follow no such rule gets the offset it has at the start of `year`.
fn timezone_text(zone: ChronoTz, year: i32) -> String {
    let changes = clock_changes(zone, year - 1);
    let next = clock_changes(zone, year);
    let regular = changes.len() == 2
        && next.len() == 2
        && changes
            .iter()
            .zip(&next)
            .all(|(one, other)| one.rule() == other.rule() && one.to == other.to);
    let mut text = format!("BEGIN:VTIMEZONE\r\nTZID:{}\r\n", zone.name());
    if regular {
        let standard = changes.iter().map(|change| change.to).min();
        for change in &changes {
            let kind = if Some(change.to) == standard {
                "STANDARD"
            } else {
                "DAYLIGHT"
            };
            text += &format!(
                "BEGIN:{kind}\r\nDTSTART:{}\r\nRRULE:{}\r\nTZOFFSETFROM:{}\r\nTZOFFSETTO:{}\r\nEND:{kind}\r\n",
                change.local.format("%Y%m%dT%H%M%S"),
                change.rule(),
                offset_text(change.from),
                offset_text(change.to),
            );
        }
    } else {
        let offset = offset_text(offset_at(zone, year_start(year)));
        text += &format!(
            "BEGIN:STANDARD\r\nDTSTART:19700101T000000\r\nTZOFFSETFROM:{offset}\r\nTZOFFSETTO:{offset}\r\nEND:STANDARD\r\n"
        );
    }
    text + "END:VTIMEZONE\r\n"
}

struct ClockChange {
    /// The wall clock at the moment before it changes.
    local: chrono::NaiveDateTime,
    from: i32,
    to: i32,
}

impl ClockChange {
    fn rule(&self) -> String {
        let day = self.local.day();
        let last = self.local.date() + chrono::Duration::days(7);
        let nth = if last.month() != self.local.month() {
            -1
        } else {
            (day as i32 - 1) / 7 + 1
        };
        let weekday = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
            [self.local.weekday().num_days_from_monday() as usize];
        format!(
            "FREQ=YEARLY;BYMONTH={};BYDAY={nth}{weekday}",
            self.local.month()
        )
    }
}

fn year_start(year: i32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(year, 1, 1)
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .map_or(0, |time| time.and_utc().timestamp())
}

fn offset_at(zone: ChronoTz, at: i64) -> i32 {
    use chrono::Offset;
    DateTime::<Utc>::from_timestamp(at, 0)
        .unwrap_or_default()
        .with_timezone(&zone)
        .offset()
        .fix()
        .local_minus_utc()
}

fn clock_changes(zone: ChronoTz, year: i32) -> Vec<ClockChange> {
    const DAY: i64 = 86_400;
    let (start, end) = (year_start(year), year_start(year + 1));
    let mut changes = Vec::new();
    let mut day = start;
    while day < end {
        let (from, to) = (offset_at(zone, day), offset_at(zone, day + DAY));
        if from != to {
            // The first second with the new offset.
            let (mut before, mut after) = (day, day + DAY);
            while after - before > 1 {
                let middle = (before + after) / 2;
                if offset_at(zone, middle) == from {
                    before = middle;
                } else {
                    after = middle;
                }
            }
            if let Some(at) = DateTime::<Utc>::from_timestamp(after + i64::from(from), 0) {
                changes.push(ClockChange {
                    local: at.naive_utc(),
                    from,
                    to,
                });
            }
        }
        day += DAY;
    }
    changes
}

fn offset_text(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.abs() / 60;
    format!("{sign}{:02}{:02}", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guest_of(email: &str) -> CalendarAttendee {
        CalendarAttendee {
            email: email.into(),
            display_name: None,
            role: "required".into(),
            status: "needs-action".into(),
            is_self: false,
        }
    }

    /// 1 January 2026, noon to one in New York, each week.
    fn own_event() -> CalendarEvent {
        CalendarEvent {
            remote_id: "local".into(),
            ical_uid: Some("lunch@snail.local".into()),
            summary: Some("Lunch, together".into()),
            description: Some("Bring\nsoup".into()),
            start_utc: Some(1_767_286_800),
            end_utc: Some(1_767_290_400),
            tz: Some("America/New_York".into()),
            rrule: Some("FREQ=WEEKLY;COUNT=4".into()),
            sequence: Some(2),
            attendees: vec![guest_of("ann@example.test"), guest_of("bob@example.test")],
            reminders: vec![CalendarReminder::MinutesBefore(10)],
            ..Default::default()
        }
    }

    const HOST: (&str, Option<&str>) = ("host@example.test", Some("Host, the"));

    #[test]
    fn an_invitation_says_who_what_and_in_which_zone() {
        let text =
            invitation_for_guests(&own_event(), InvitationMethod::Request, HOST, None).unwrap();
        let read = parse_invitation(&text, None).unwrap();
        assert_eq!(read.method, InvitationMethod::Request);
        assert_eq!(read.organizer.as_deref(), Some("host@example.test"));
        assert_eq!(read.event.start_utc, own_event().start_utc);
        assert_eq!(read.event.description.as_deref(), Some("Bring\nsoup"));
        assert_eq!(read.event.attendees.len(), 2);
        let flat = text.replace("\r\n ", "");
        assert!(flat.contains("CN=\"Host, the\""), "{flat}");
        assert_eq!(flat.matches("RSVP=TRUE").count(), 2);
        assert!(!flat.contains("VALARM") && !flat.contains("X-SNAIL"));
        assert!(flat.contains("BEGIN:VTIMEZONE"));
        assert!(flat.contains("FREQ=YEARLY;BYDAY=2SU;BYMONTH=3"), "{flat}");
        assert!(flat.contains("FREQ=YEARLY;BYDAY=1SU;BYMONTH=11"));
        assert!(flat.contains("TZOFFSETFROM:-0500") && flat.contains("DTSTAMP:"));
    }

    #[test]
    fn an_answer_goes_back_and_forth() {
        let request =
            invitation_for_guests(&own_event(), InvitationMethod::Request, HOST, None).unwrap();
        let invite = parse_invitation(&request, None).unwrap();
        let reply = serialize_attendee_reply(
            &invite.event,
            "Bob@example.test",
            "accepted",
            "host@example.test",
        )
        .unwrap();
        let answer = parse_invitation(&reply, None).unwrap();
        assert_eq!(answer.method, InvitationMethod::Reply);
        assert_eq!(answer.event.ical_uid.as_deref(), Some("lunch@snail.local"));
        assert_eq!(answer.event.sequence, Some(2));
        assert_eq!(answer.event.attendees.len(), 1);
        assert_eq!(answer.event.attendees[0].status, "accepted");
        assert!(!reply.contains("ann@example.test") && !reply.contains("RSVP"));

        let kept = answer_invitation(&request, "bob@example.test", "tentative").unwrap();
        assert!(!kept.contains("METHOD"));
        let kept = parse_event_resource("x", None, &kept).unwrap();
        let states: Vec<_> = kept.attendees.iter().map(|one| &*one.status).collect();
        assert_eq!(states, ["needs-action", "tentative"]);
        assert!(answer_invitation(&request, "nobody@example.test", "accepted").is_err());
        assert!(answer_invitation(&request, "bob@example.test", "perhaps").is_err());
    }

    #[test]
    fn one_occurrence_can_be_called_off() {
        let second = 1_767_286_800 + 7 * 86_400;
        let mut event = own_event();
        event.raw_ical = Some(serialize_event(&event).unwrap());
        event.attendees.truncate(1);
        let text =
            invitation_for_guests(&event, InvitationMethod::Cancel, HOST, Some(second)).unwrap();
        let read = parse_invitation(&text, None).unwrap();
        assert_eq!(read.method, InvitationMethod::Cancel);
        assert_eq!(read.occurrence, Some(second));
        assert_eq!(read.event.start_utc, Some(second));
        assert_eq!(read.event.sequence, Some(3));
        assert!(read.event.rrule.is_none());
        let text = text.replace("\r\n ", "");
        // Bob is not on the list of whom to tell.
        assert!(text.contains("ann@example.test") && !text.contains("bob@example.test"));
        assert!(text.contains("STATUS:CANCELLED"));
    }

    #[test]
    fn an_invited_occurrence_joins_its_series() {
        let mut series = own_event();
        series.raw_ical = Some(serialize_event(&series).unwrap());
        let second = 1_767_286_800 + 7 * 86_400;
        let one = invitation_for_guests(&series, InvitationMethod::Request, HOST, Some(second))
            .unwrap()
            .replace("SUMMARY:Lunch\\, together", "SUMMARY:Dinner");
        let one = without_method(&one).unwrap();
        let merged = caldav_series_with(&series, &one).unwrap();
        let merged = caldav_series_with(&merged, &one).unwrap();
        let raw = merged.raw_ical.unwrap();
        assert_eq!(raw.matches("BEGIN:VEVENT").count(), 2, "{raw}");
        assert_eq!(raw.matches("BEGIN:VTIMEZONE").count(), 1);
        assert!(raw.contains("SUMMARY:Dinner") && raw.contains("RRULE"));
    }

    #[test]
    fn zones_without_clock_changes_have_one_offset() {
        let text = timezone_text(chrono_tz::Asia::Kolkata, 2026);
        assert!(text.contains("TZOFFSETTO:+0530") && !text.contains("DAYLIGHT"));
        let berlin = timezone_text(chrono_tz::Europe::Berlin, 2026);
        assert!(
            berlin.contains("DTSTART:20250330T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU")
        );
        assert!(berlin.contains("DTSTART:20251026T030000"));
    }

    #[test]
    fn other_messages_are_not_invitations() {
        let text = |method: &str| {
            format!(
                "BEGIN:VCALENDAR\r\n{method}BEGIN:VEVENT\r\nUID:a\r\nDTSTART:20260101T100000Z\r\nDTEND:20260101T110000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            )
        };
        assert!(parse_invitation(&text("METHOD:COUNTER\r\n"), None).is_none());
        let method = |text: &str, hint| parse_invitation(text, hint).unwrap().method;
        assert_eq!(method(&text(""), None), InvitationMethod::Publish);
        assert_eq!(method(&text(""), Some("cancel")), InvitationMethod::Cancel);
        assert_eq!(
            organizer_address(
                "ORGANIZER;SENT-BY=\"mailto:x@y\";CN=Host:MAILTO:host@example.com\r\n"
            ),
            Some("host@example.com".into())
        );
        let kept = serialize_event_after(
            &own_event(),
            Some("ORGANIZER;CN=\"Host, the\":mailto:host@example.test\r\n"),
        )
        .unwrap();
        assert_eq!(
            organizer(&kept),
            Some(("host@example.test".into(), Some("Host, the".into())))
        );
    }
}
