//! Changing an event of a CalDAV server without losing what Snail does not show (RFC 4791 §4.1).
//!
//! A resource holds a series and its changed occurrences, the organizer, time zones and whatever
//! other apps keep there. An edit replaces the properties the form shows and leaves the rest.

use super::motion::{date_at, instant, property, recurrence_id, set, write_resource};
use super::*;
use crate::calendar::{EventEditScope, ScopedEventMutation, edited_part};
use calcard::icalendar::timezone::TzResolver;
use calcard::icalendar::{
    ICalendarComponent, ICalendarEntry, ICalendarParameter, ICalendarParameterName,
    ICalendarParameterValue, ICalendarParticipationStatus,
};

/// Save an event as the form has it. `replacement` holds the opened occurrence.
pub fn caldav_event_revision(
    event: &CalendarEvent,
    occurrence: i64,
    replacement: &CalendarEvent,
    scope: EventEditScope,
) -> Result<ScopedEventMutation> {
    let start = replacement.start_utc.context("The event has no start.")?;
    let end = replacement.end_utc.context("The event has no end.")?;
    let mut mutation = caldav_event_motion(event, occurrence, start, end, scope)?;
    let recurring = event.rrule.is_some() || event.rdate.is_some();
    let detached = recurring && scope == EventEditScope::This;
    let new_rule = !detached && replacement.rrule != event.rrule;
    let new_dates = replacement.all_day != event.all_day || replacement.tz != event.tz;
    let edited = edited_part(&mut mutation).context("The edit changed nothing.")?;
    let source = edited
        .raw_ical
        .as_deref()
        .context("The event has no text.")?;
    let mut raw = parse(source)?;
    let resolver = resolver(&raw);
    let events = events(&raw);
    let target = if detached {
        // The motion wrote this occurrence at its new time.
        events
            .iter()
            .copied()
            .find(|id| {
                let component = &raw.components[*id as usize];
                property(component, ICalendarProperty::RecurrenceId).is_some()
                    && property(component, ICalendarProperty::Dtstart)
                        .and_then(|entry| instant(entry, &resolver, None))
                        == Some(start)
            })
            .context("The occurrence is not in the series.")?
    } else {
        base(&raw, &events)?
    };
    let mut overrides: Vec<u32> = events.into_iter().filter(|id| *id != target).collect();
    drop(resolver);

    // The form's values in iCalendar, to copy the properties from.
    let mut wanted = replacement.clone();
    wanted.sequence = edited.sequence;
    if !detached {
        (wanted.start_utc, wanted.end_utc) = (edited.start_utc, edited.end_utc);
    }
    wanted.recurring_event_id = None;
    wanted.original_start = None;
    let form = parse(&serialize_event(&wanted)?)?;
    let form_event = &form.components[1];
    let component = &mut raw.components[target as usize];
    for name in [
        ICalendarProperty::Summary,
        ICalendarProperty::Location,
        ICalendarProperty::Description,
    ] {
        component.entries.retain(|entry| entry.name != name);
        component
            .entries
            .extend(property(form_event, name).cloned());
    }
    stamp(component, form_event);
    replace_attendees(component, form_event);
    if new_dates {
        for name in [ICalendarProperty::Dtstart, ICalendarProperty::Dtend] {
            if let Some(entry) = property(form_event, name) {
                set(component, entry.clone());
            }
        }
    }
    if new_rule {
        component.entries.retain(|entry| {
            !matches!(
                entry.name,
                ICalendarProperty::Rrule | ICalendarProperty::Rdate | ICalendarProperty::Exdate
            )
        });
        component
            .entries
            .extend(property(form_event, ICalendarProperty::Rrule).cloned());
    }
    if detached || !(new_rule || new_dates) {
        // The changed occurrences of the series still belong to it.
        overrides.clear();
    }
    replace_alarms(&mut raw, target, &form, &replacement.reminders);

    edited.summary.clone_from(&replacement.summary);
    edited.location.clone_from(&replacement.location);
    edited.description.clone_from(&replacement.description);
    edited.attendees.clone_from(&replacement.attendees);
    edited.reminders.clone_from(&replacement.reminders);
    if !detached {
        edited.all_day = replacement.all_day;
        edited.tz.clone_from(&replacement.tz);
    }
    if new_rule {
        edited.rrule.clone_from(&replacement.rrule);
        edited.rdate = None;
        edited.exdate = None;
    }
    write_resource(raw, &overrides, edited)?;
    if detached {
        // The row of the series keeps the texts of the series.
        let raw_ical = edited.raw_ical.take();
        let sequence = edited.sequence;
        *edited = CalendarEvent {
            raw_ical,
            sequence,
            ..event.clone()
        };
    }
    Ok(mutation)
}

/// The occurrence shown at this time, when it was changed inside the resource of its series.
pub fn caldav_occurrence(series: &CalendarEvent, at: i64) -> Result<Option<CalendarEvent>> {
    let Some(source) = series.raw_ical.as_deref() else {
        return Ok(None);
    };
    if !source.contains("RECURRENCE-ID") {
        return Ok(None);
    }
    let mut raw = parse(source)?;
    let zones = resolver(&raw);
    let all = events(&raw);
    let found = all.iter().copied().find(|id| {
        let component = &raw.components[*id as usize];
        property(component, ICalendarProperty::RecurrenceId).is_some()
            && property(component, ICalendarProperty::Dtstart)
                .and_then(|entry| instant(entry, &zones, None))
                == Some(at)
    });
    drop(zones);
    let Some(found) = found else { return Ok(None) };
    raw.components[0]
        .component_ids
        .retain(|id| *id == found || !all.contains(id));
    let mut one = series.clone();
    write_resource(raw, &[], &mut one)?;
    parse_event_resource(
        &series.remote_id,
        None,
        one.raw_ical.as_deref().unwrap_or_default(),
    )
    .map(Some)
}

/// Take one occurrence, or it and the later ones, out of a series.
pub fn caldav_event_removal(
    event: &CalendarEvent,
    occurrence: i64,
    scope: EventEditScope,
) -> Result<CalendarEvent> {
    let source = match event.raw_ical.as_deref() {
        Some(source) => source.to_string(),
        None => serialize_event(event)?,
    };
    let mut raw = parse(&source)?;
    let events = events(&raw);
    let base = base(&raw, &events)?;
    let resolver = resolver(&raw);
    let overrides: Vec<(u32, i64, bool)> = events
        .iter()
        .copied()
        .filter(|id| *id != base)
        .filter_map(|id| {
            let component = &raw.components[id as usize];
            let shown = property(component, ICalendarProperty::Dtstart)
                .and_then(|entry| instant(entry, &resolver, None))
                == Some(occurrence);
            Some((id, recurrence_id(component, &resolver)?, shown))
        })
        .collect();
    // An occurrence that was moved is left out by the time it had.
    let nominal = overrides
        .iter()
        .find(|(_, _, shown)| *shown)
        .map_or(occurrence, |(_, identity, _)| *identity);
    let mut edited = event.clone();
    edited.sequence = Some(event.sequence.unwrap_or(0).saturating_add(1));
    let removals: Vec<u32> = overrides
        .iter()
        .filter(|(_, identity, _)| match scope {
            EventEditScope::This => *identity == nominal,
            _ => *identity >= nominal,
        })
        .map(|(id, _, _)| *id)
        .collect();
    if scope == EventEditScope::This {
        let anchor = property(&raw.components[base as usize], ICalendarProperty::Dtstart)
            .context("The event has no start.")?;
        let mut left_out = date_at(anchor, nominal, &resolver, None)?;
        left_out.name = ICalendarProperty::Exdate;
        drop(resolver);
        raw.components[base as usize].entries.push(left_out);
    } else {
        drop(resolver);
        let end = event.end_utc.unwrap_or(nominal + 60) - event.start_utc.unwrap_or(nominal);
        let earlier = crate::calendar::scoped_event_motion(
            event,
            nominal,
            nominal,
            nominal + end.max(60),
            EventEditScope::ThisAndFuture,
        )?
        .master
        .context("The series has no earlier part.")?;
        let form = parse(&serialize_event(&earlier)?)?;
        let component = &mut raw.components[base as usize];
        component
            .entries
            .retain(|entry| entry.name != ICalendarProperty::Rrule);
        component
            .entries
            .extend(property(&form.components[1], ICalendarProperty::Rrule).cloned());
        edited.rrule = earlier.rrule;
    }
    write_resource(raw, &removals, &mut edited)?;
    let read = parse_event_resource(&edited.remote_id, None, edited.raw_ical.as_deref().unwrap())?;
    edited.exdate = read.exdate;
    Ok(edited)
}

/// Put one invited occurrence into the series it belongs to, in place of an older version of it.
pub fn caldav_series_with(series: &CalendarEvent, one: &str) -> Result<CalendarEvent> {
    let mut raw = parse(
        series
            .raw_ical
            .as_deref()
            .context("The event has no text.")?,
    )?;
    let one = parse(one)?;
    let one_event = *events(&one).first().context("The invitation is empty.")?;
    let identity = recurrence_id(&one.components[one_event as usize], &resolver(&one))
        .context("The invitation is not for one occurrence.")?;
    let zones = resolver(&raw);
    let old: Vec<u32> = events(&raw)
        .into_iter()
        .filter(|id| recurrence_id(&raw.components[*id as usize], &zones) == Some(identity))
        .collect();
    drop(zones);
    let known: Vec<String> = raw
        .components
        .iter()
        .filter_map(|component| text_property(component, ICalendarProperty::Tzid))
        .collect();
    let brought: Vec<u32> = one.components[0]
        .component_ids
        .iter()
        .copied()
        .filter(|id| {
            let component = &one.components[*id as usize];
            *id == one_event
                || component.component_type == ICalendarComponentType::VTimezone
                    && text_property(component, ICalendarProperty::Tzid)
                        .is_some_and(|zone| !known.contains(&zone))
        })
        .collect();
    for id in brought {
        let id = copy_component(&one, id, &mut raw);
        raw.components[0].component_ids.push(id);
    }
    let mut merged = series.clone();
    write_resource(raw, &old, &mut merged)?;
    Ok(merged)
}

pub(super) fn parse(source: &str) -> Result<ICalendar> {
    let mut raw =
        ICalendar::parse(source).map_err(|error| anyhow!("invalid CalDAV event: {error:?}"))?;
    super::zones::name_custom_zones(&mut raw);
    Ok(raw)
}

pub(super) fn resolver(raw: &ICalendar) -> TzResolver<&str> {
    raw.build_tz_resolver()
        .with_default(Tz::from_str("Etc/UTC").expect("calcard knows UTC"))
}

pub(super) fn events(raw: &ICalendar) -> Vec<u32> {
    raw.components[0]
        .component_ids
        .iter()
        .copied()
        .filter(|id| raw.components[*id as usize].component_type == ICalendarComponentType::VEvent)
        .collect()
}

/// The series itself, or the only event.
pub(super) fn base(raw: &ICalendar, events: &[u32]) -> Result<u32> {
    events
        .iter()
        .copied()
        .find(|id| {
            property(
                &raw.components[*id as usize],
                ICalendarProperty::RecurrenceId,
            )
            .is_none()
        })
        .or_else(|| events.first().copied())
        .context("Missing CalDAV event")
}

/// Copy a component with what is inside it, such as the alarms of an event.
pub(super) fn copy_component(from: &ICalendar, id: u32, into: &mut ICalendar) -> u32 {
    let mut component = from.components[id as usize].clone();
    let children = std::mem::take(&mut component.component_ids);
    component.component_ids = children
        .into_iter()
        .map(|child| copy_component(from, child, into))
        .collect();
    into.components.push(component);
    (into.components.len() - 1) as u32
}

fn stamp(component: &mut ICalendarComponent, form: &ICalendarComponent) {
    let Some(now) = property(form, ICalendarProperty::Dtstamp) else {
        return;
    };
    set(component, now.clone());
    if property(component, ICalendarProperty::LastModified).is_some() {
        let mut changed = now.clone();
        changed.name = ICalendarProperty::LastModified;
        set(component, changed);
    }
}

pub(super) fn guest(entry: &ICalendarEntry) -> Option<String> {
    let value = entry.values.first()?.clone().into_text()?.into_owned();
    Some(mail_address(&value).to_ascii_lowercase())
}

/// The guests of `form`. One who was there before keeps every parameter but a changed answer.
fn replace_attendees(component: &mut ICalendarComponent, form: &ICalendarComponent) {
    let is_guest = |entry: &&ICalendarEntry| entry.name == ICalendarProperty::Attendee;
    let answer = |entry: &ICalendarEntry| {
        entry
            .params
            .iter()
            .find(|parameter| parameter.name == ICalendarParameterName::Partstat)
            .cloned()
    };
    let old: Vec<ICalendarEntry> = component.entries.iter().filter(is_guest).cloned().collect();
    component
        .entries
        .retain(|entry| entry.name != ICalendarProperty::Attendee);
    let unanswered = Some(ICalendarParameter {
        name: ICalendarParameterName::Partstat,
        value: ICalendarParameterValue::Partstat(ICalendarParticipationStatus::NeedsAction),
    });
    for new in form.entries.iter().filter(is_guest) {
        let known = old.iter().find(|entry| guest(entry) == guest(new));
        let mut entry = known.unwrap_or(new).clone();
        entry.params.retain(|parameter| {
            !matches!(&parameter.name, ICalendarParameterName::Other(name)
                if name.eq_ignore_ascii_case("X-SNAIL-SELF"))
        });
        // No answer in the text means "not answered yet".
        let had = answer(&entry).or_else(|| unanswered.clone());
        if known.is_some() && had != answer(new) {
            entry.params.retain(|parameter| {
                !matches!(
                    parameter.name,
                    ICalendarParameterName::Partstat | ICalendarParameterName::Rsvp
                )
            });
            entry.params.extend(answer(new));
        }
        component.entries.push(entry);
    }
}

/// The alarms of `form`, unless the event has the same ones already. Kinds of alarm Snail does
/// not show, such as by mail, go only when the reminders are changed.
fn replace_alarms(raw: &mut ICalendar, target: u32, form: &ICalendar, wanted: &[CalendarReminder]) {
    // `parse_reminders` reads text.
    let mut only = ICalendar {
        components: vec![ICalendarComponent {
            component_type: ICalendarComponentType::VCalendar,
            entries: Vec::new(),
            component_ids: Vec::new(),
        }],
    };
    let id = copy_component(raw, target, &mut only);
    only.components[0].component_ids.push(id);
    let mut text = String::new();
    if only.write_to(&mut text).is_ok() && parse_reminders(&text) == wanted {
        return;
    }
    let is_alarm = |raw: &ICalendar, id: u32| {
        raw.components[id as usize].component_type == ICalendarComponentType::VAlarm
    };
    let kept: Vec<u32> = raw.components[target as usize]
        .component_ids
        .iter()
        .copied()
        .filter(|id| !is_alarm(raw, *id))
        .collect();
    raw.components[target as usize].component_ids = kept;
    for id in form.components[1].component_ids.clone() {
        if is_alarm(form, id) {
            let id = copy_component(form, id, raw);
            raw.components[target as usize].component_ids.push(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:series\r\nDTSTAMP:20261201T000000Z\r\nDTSTART;TZID=Europe/Berlin:20261204T090000\r\nDTEND;TZID=Europe/Berlin:20261204T093000\r\nRRULE:FREQ=DAILY;COUNT=5\r\nSUMMARY:Check-in\r\nCATEGORIES:Work\r\nX-OTHER-APP:keep\r\nORGANIZER;CN=\"Host: Team\":mailto:host@example.test\r\nATTENDEE;CUTYPE=INDIVIDUAL;PARTSTAT=NEEDS-ACTION;CN=Me:mailto:me@example.test\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:host@example.test\r\nBEGIN:VALARM\r\nACTION:AUDIO\r\nTRIGGER:-PT1H\r\nX-SOUND:bell\r\nEND:VALARM\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:series\r\nDTSTAMP:20261201T000000Z\r\nRECURRENCE-ID;TZID=Europe/Berlin:20261206T090000\r\nDTSTART;TZID=Europe/Berlin:20261206T110000\r\nDTEND;TZID=Europe/Berlin:20261206T113000\r\nSUMMARY:Later today\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    /// 4 December 2026, 9:00 in Berlin.
    const START: i64 = 1_796_371_200;
    const DAY: i64 = 86_400;

    fn series() -> CalendarEvent {
        parse_event_resource("/series.ics", Some("1"), SERIES).unwrap()
    }

    fn form(occurrence: i64) -> CalendarEvent {
        let mut form = series();
        form.start_utc = Some(occurrence);
        form.end_utc = Some(occurrence + 1800);
        form.raw_ical = None;
        form
    }

    fn times(event: &CalendarEvent) -> Vec<i64> {
        expand_event_between(event, START - DAY, START + 30 * DAY)
            .unwrap()
            .into_iter()
            .map(|one| one.start_utc)
            .collect()
    }

    #[test]
    fn renaming_a_series_keeps_what_the_form_does_not_show() {
        assert_eq!(series().start_utc, Some(START));
        let mut form = form(START + 3 * DAY);
        form.summary = Some("Stand-up".into());
        form.description = Some("One\nTwo, three".into());
        let edited = caldav_event_revision(&series(), START + 3 * DAY, &form, EventEditScope::All)
            .unwrap()
            .master
            .unwrap();
        let raw = edited.raw_ical.clone().unwrap();
        for kept in [
            "CATEGORIES:Work",
            "X-OTHER-APP:keep",
            "mailto:host@example.test",
            "CUTYPE=INDIVIDUAL",
            "X-SOUND:bell",
            "BEGIN:VTIMEZONE",
            "SUMMARY:Later today",
            "DESCRIPTION:One\\nTwo\\, three",
        ] {
            assert!(raw.contains(kept), "{kept} is missing from\n{raw}");
        }
        assert!(!raw.contains("SUMMARY:Check-in"));
        // Opened on the fourth day, saved for all: the first days stay.
        assert_eq!(times(&edited), times(&series()));
        let read = parse_event_resource("/series.ics", None, &raw).unwrap();
        assert_eq!(read.description.as_deref(), Some("One\nTwo, three"));
        assert_eq!(read.reminders, [CalendarReminder::MinutesBefore(60)]);
        assert_eq!(read.sequence, Some(1));
    }

    #[test]
    fn editing_one_occurrence_stays_in_the_same_resource() {
        let mut form = form(START + DAY + 3600);
        form.summary = Some("With guests".into());
        form.reminders = vec![CalendarReminder::MinutesBefore(5)];
        let mutation =
            caldav_event_revision(&series(), START + DAY, &form, EventEditScope::This).unwrap();
        assert!(mutation.exception.is_none() && mutation.successor.is_none());
        let edited = mutation.master.unwrap();
        assert_eq!(edited.summary.as_deref(), Some("Check-in"));
        let raw = edited.raw_ical.as_deref().unwrap();
        assert_eq!(raw.matches("BEGIN:VEVENT").count(), 3);
        assert!(raw.contains("SUMMARY:With guests") && raw.contains("SUMMARY:Check-in"));
        assert!(raw.contains("TRIGGER:-PT5M") && raw.contains("X-SOUND:bell"));
        assert!(times(&edited).contains(&(START + DAY + 3600)));
        assert!(!times(&edited).contains(&(START + DAY)));
        let shown = expand_event_between(&edited, START + DAY, START + 2 * DAY).unwrap();
        let changed = shown[0].changed.as_ref().unwrap();
        assert_eq!(changed.summary.as_deref(), Some("With guests"));
        let read = caldav_occurrence(&edited, START + DAY + 3600)
            .unwrap()
            .unwrap();
        assert_eq!(read.summary.as_deref(), Some("With guests"));
        assert_eq!(read.reminders, [CalendarReminder::MinutesBefore(5)]);
        assert!(caldav_occurrence(&edited, START).unwrap().is_none());
    }

    #[test]
    fn a_new_rule_drops_the_changes_to_the_old_one() {
        let mut form = form(START);
        form.rrule = None;
        let edited = caldav_event_revision(&series(), START, &form, EventEditScope::All)
            .unwrap()
            .master
            .unwrap();
        assert_eq!(times(&edited), [START]);
        assert!(!edited.raw_ical.unwrap().contains("Later today"));
    }

    #[test]
    fn deleting_occurrences_leaves_the_others_alone() {
        // The moved one, by the time it is shown at.
        let moved = START + 2 * DAY + 2 * 3600;
        let one = caldav_event_removal(&series(), moved, EventEditScope::This).unwrap();
        assert_eq!(
            times(&one),
            [START, START + DAY, START + 3 * DAY, START + 4 * DAY]
        );
        assert!(one.raw_ical.as_ref().unwrap().contains("X-OTHER-APP:keep"));
        let rest =
            caldav_event_removal(&series(), START + DAY, EventEditScope::ThisAndFuture).unwrap();
        assert_eq!(times(&rest), [START]);
    }

    #[test]
    fn an_answer_changes_only_the_answer() {
        let mut form = form(START);
        form.attendees[0].status = "accepted".into();
        let edited = caldav_event_revision(&series(), START, &form, EventEditScope::All)
            .unwrap()
            .master
            .unwrap();
        let raw = edited.raw_ical.unwrap().replace("\r\n ", "");
        assert!(!raw.contains("NEEDS-ACTION"), "{raw}");
        assert_eq!(raw.matches("PARTSTAT=ACCEPTED").count(), 2);
        assert!(raw.contains("CUTYPE=INDIVIDUAL"));
    }
}
