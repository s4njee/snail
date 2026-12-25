//! CalDAV writes a master and all its recurrence overrides in one resource (RFC 4791 §4.1).

use super::*;
use crate::calendar::{EventEditScope, ScopedEventMutation, scoped_event_motion};
use calcard::common::PartialDateTime;
use calcard::icalendar::timezone::TzResolver;
use calcard::icalendar::{ICalendarComponent, ICalendarEntry};

pub(super) fn recurrence_id(
    component: &ICalendarComponent,
    resolver: &TzResolver<&str>,
) -> Option<i64> {
    let entry = property(component, ICalendarProperty::RecurrenceId)?;
    instant(
        entry,
        resolver,
        property(component, ICalendarProperty::Dtstart)?.tz_id(),
    )
}

pub(super) fn property(
    component: &ICalendarComponent,
    name: ICalendarProperty,
) -> Option<&ICalendarEntry> {
    component.entries.iter().find(|entry| entry.name == name)
}

pub(super) fn instant(
    entry: &ICalendarEntry,
    resolver: &TzResolver<&str>,
    fallback: Option<&str>,
) -> Option<i64> {
    match entry.values.first()? {
        ICalendarValue::PartialDateTime(value) => value
            .to_date_time_with_tz(resolver.resolve_or_default(entry.tz_id().or(fallback)))
            .map(|date| date.timestamp()),
        _ => None,
    }
}

pub(super) fn date_at(
    template: &ICalendarEntry,
    timestamp: i64,
    resolver: &TzResolver<&str>,
    fallback: Option<&str>,
) -> Result<ICalendarEntry> {
    let Some(ICalendarValue::PartialDateTime(value)) = template.values.first() else {
        bail!("Calendar date has no timestamp");
    };
    let mut new = template.clone();
    let date = if value.tz_hour.is_some() {
        PartialDateTime::from_utc_timestamp(timestamp)
    } else {
        let timezone = resolver.resolve_or_default(template.tz_id().or(fallback));
        let local = DateTime::<Utc>::from_timestamp(timestamp, 0)
            .context("Calendar date is out of range")?
            .with_timezone(&timezone)
            .naive_local()
            .and_utc()
            .timestamp();
        if value.hour.is_some() {
            PartialDateTime::from_naive_timestamp(local)
        } else {
            PartialDateTime::from_date_timestamp(local)
        }
    };
    new.values = vec![ICalendarValue::PartialDateTime(Box::new(date))];
    Ok(new)
}

pub(super) fn set(component: &mut ICalendarComponent, entry: ICalendarEntry) {
    component.entries.retain(|old| old.name != entry.name);
    component.entries.push(entry);
}

fn timing(
    component: &mut ICalendarComponent,
    start: i64,
    end: i64,
    resolver: &TzResolver<&str>,
) -> Result<()> {
    let old =
        property(component, ICalendarProperty::Dtstart).context("Calendar event has no start")?;
    let new_start = date_at(old, start, resolver, None)?;
    let mut new_end = date_at(
        property(component, ICalendarProperty::Dtend).unwrap_or(old),
        end,
        resolver,
        old.tz_id(),
    )?;
    new_end.name = ICalendarProperty::Dtend;
    component
        .entries
        .retain(|entry| entry.name != ICalendarProperty::Duration);
    set(component, new_start);
    set(component, new_end);
    Ok(())
}

pub(super) fn write_resource(
    mut raw: ICalendar,
    removals: &[u32],
    event: &mut CalendarEvent,
) -> Result<()> {
    raw.components[0]
        .component_ids
        .retain(|id| !removals.contains(id));
    // CalDAV clients may include SEQUENCE in their recurrence keys. Keep it consistent.
    for index in raw.components[0].component_ids.clone() {
        let component = &mut raw.components[index as usize];
        if component.component_type == ICalendarComponentType::VEvent {
            set(
                component,
                ICalendarEntry {
                    name: ICalendarProperty::Sequence,
                    params: vec![],
                    values: vec![ICalendarValue::Integer(event.sequence.unwrap_or(0))],
                },
            );
        }
    }
    let mut body = String::new();
    raw.write_to(&mut body)?;
    event.raw_ical = Some(body);
    Ok(())
}

/// Rewrite the canonical iCalendar resource, leaving unrelated properties and VTIMEZONE intact.
pub fn caldav_event_motion(
    event: &CalendarEvent,
    occurrence: i64,
    start: i64,
    end: i64,
    scope: EventEditScope,
) -> Result<ScopedEventMutation> {
    use ICalendarProperty::*;
    let source = match event.raw_ical.as_deref() {
        Some(source) => source.to_string(),
        None => serialize_event(event)?,
    };
    let mut raw =
        ICalendar::parse(&source).map_err(|error| anyhow!("invalid CalDAV event: {error:?}"))?;
    zones::name_custom_zones(&mut raw);
    let resolver = raw
        .build_tz_resolver()
        .with_default(Tz::from_str("Etc/UTC").unwrap());
    let siblings: Vec<_> = raw.components[0]
        .component_ids
        .iter()
        .copied()
        .filter(|id| raw.components[*id as usize].component_type == ICalendarComponentType::VEvent)
        .collect();
    let master = siblings
        .iter()
        .copied()
        .find(|id| property(&raw.components[*id as usize], RecurrenceId).is_none());
    let base = master
        .or_else(|| siblings.first().copied())
        .context("Missing CalDAV event")?;
    let template = &raw.components[base as usize];
    let anchor = property(template, Dtstart).context("Missing CalDAV start")?;
    let overrides: Vec<_> = siblings
        .iter()
        .copied()
        .filter(|id| *id != base)
        .filter_map(|id| {
            let component = &raw.components[id as usize];
            Some((id, recurrence_id(component, &resolver)?))
        })
        .collect();
    let selected_override = overrides.iter().copied().find(|(id, _)| {
        property(&raw.components[*id as usize], Dtstart)
            .and_then(|entry| instant(entry, &resolver, None))
            == Some(occurrence)
    });
    let nominal = selected_override.map_or(occurrence, |(_, nominal)| nominal);
    let delta = start - occurrence;
    let recurring = event.rrule.is_some() || event.rdate.is_some();
    if recurring && scope == EventEditScope::This {
        let mut rewritten = raw.clone();
        let mut revised = event.clone();
        revised.sequence = Some(event.sequence.unwrap_or(0).saturating_add(1));
        let oid = if let Some((id, _)) = selected_override {
            id
        } else {
            let mut detached = template.clone();
            detached
                .entries
                .retain(|entry| !matches!(entry.name, Rrule | Rdate | Exdate));
            let mut identity = date_at(anchor, nominal, &resolver, None)?;
            identity.name = RecurrenceId;
            set(&mut detached, identity);
            let id = rewritten.components.len() as u32;
            rewritten.components.push(detached);
            rewritten.components[0].component_ids.push(id);
            id
        };
        timing(
            &mut rewritten.components[oid as usize],
            start,
            end,
            &resolver,
        )?;
        write_resource(rewritten, &[], &mut revised)?;
        return Ok(ScopedEventMutation {
            master: Some(revised),
            ..Default::default()
        });
    }

    let mut mutation = scoped_event_motion(
        event,
        nominal,
        nominal + delta,
        nominal + delta + (end - start),
        scope,
    )?;
    let split = mutation.successor.is_some();
    for (later, part) in [
        (false, &mut mutation.master),
        (true, &mut mutation.successor),
    ] {
        let Some(part) = part else {
            continue;
        };
        let mut rewritten = raw.clone();
        let parsed = ICalendar::parse(&serialize_event(part)?)
            .map_err(|error| anyhow!("invalid edited CalDAV event: {error:?}"))?;
        let generated = &parsed.components[1];
        let component = &mut rewritten.components[base as usize];
        if later {
            set(
                component,
                property(generated, Uid)
                    .context("Missing split event UID")?
                    .clone(),
            );
        }
        timing(
            component,
            part.start_utc.unwrap(),
            part.end_utc.unwrap(),
            &resolver,
        )?;
        component
            .entries
            .retain(|entry| !matches!(entry.name, Rrule | Rdate | Exdate));
        component.entries.extend(
            generated
                .entries
                .iter()
                .filter(|entry| matches!(entry.name, Rrule | Rdate | Exdate))
                .map(|entry| {
                    let mut entry = entry.clone();
                    if matches!(entry.name, Rdate | Exdate)
                        && let Some(original) = property(template, entry.name.clone())
                    {
                        entry.params.clone_from(&original.params);
                    }
                    entry
                }),
        );
        let mut removals = Vec::new();
        let adjustment = if split && !later { 0 } else { delta };
        for (id, identity) in overrides.iter().copied() {
            if split && (identity >= nominal) != later {
                removals.push(id);
                continue;
            }
            let old = &raw.components[id as usize];
            let component = &mut rewritten.components[id as usize];
            if later {
                set(component, property(generated, Uid).unwrap().clone());
            }
            if adjustment != 0 {
                let identity_entry = property(old, RecurrenceId).unwrap();
                set(
                    component,
                    date_at(
                        identity_entry,
                        identity + adjustment,
                        &resolver,
                        anchor.tz_id(),
                    )?,
                );
                if let Some(old_start) = property(old, Dtstart) {
                    if let Some(old_start_ts) = instant(old_start, &resolver, None) {
                        set(
                            component,
                            date_at(old_start, old_start_ts + adjustment, &resolver, None)?,
                        );
                    }
                    if let Some(old_end) = property(old, Dtend)
                        && let Some(old_end_ts) = instant(old_end, &resolver, old_start.tz_id())
                    {
                        set(
                            component,
                            date_at(
                                old_end,
                                old_end_ts + adjustment,
                                &resolver,
                                old_start.tz_id(),
                            )?,
                        );
                    }
                }
            }
        }
        write_resource(rewritten, &removals, part)?;
    }
    Ok(mutation)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESOURCE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\nBEGIN:VEVENT\r\nUID:series\r\nDTSTART;TZID=America/Chicago:20261204T090000\r\nDTEND;TZID=America/Chicago:20261204T093000\r\nRRULE:FREQ=DAILY;COUNT=5\r\nSUMMARY:Team check-in\r\nORGANIZER:mailto:team@example.test\r\nSEQUENCE:2\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn caldav_first_occurrence_can_move_twice_in_the_same_resource_and_split_later() {
        let href = "/team/resource.ics";
        let original = parse_event_resource(href, Some("\"original\""), RESOURCE).unwrap();
        let first = original.start_utc.unwrap();
        let day = 86400;
        let moved = caldav_event_motion(
            &original,
            first,
            first + 900,
            first + 2700,
            EventEditScope::This,
        )
        .unwrap();
        assert!(moved.exception.is_none());
        let moved = moved.master.unwrap();
        assert_eq!(moved.href.as_deref(), Some(href));
        assert_eq!(moved.etag, original.etag);
        let raw = moved.raw_ical.as_deref().unwrap();
        assert!(raw.contains("RECURRENCE-ID;TZID=America/Chicago:20261204T090000"));
        assert!(raw.contains("ORGANIZER:mailto:team@example.test"));
        let reread = parse_event_resource(href, None, raw).unwrap();
        assert_eq!(reread.start_utc, Some(first));
        let instances = expand_event_between(&reread, first - day, first + 6 * day).unwrap();
        assert_eq!(instances.len(), 5);
        assert_eq!(instances[0].start_utc, first + 900);
        assert_eq!(instances[0].original_start, first.to_string());
        let moved_again = caldav_event_motion(
            &reread,
            first + 900,
            first + 1800,
            first + 3600,
            EventEditScope::This,
        )
        .unwrap()
        .master
        .unwrap();
        let instances = expand_event_between(&moved_again, first - day, first + 6 * day).unwrap();
        assert_eq!(instances.len(), 5);
        assert_eq!(instances[0].start_utc, first + 1800);
        let split = caldav_event_motion(
            &moved_again,
            first + 2 * day,
            first + 2 * day + 600,
            first + 2 * day + 2400,
            EventEditScope::ThisAndFuture,
        )
        .unwrap();
        let earlier = split.master.unwrap();
        let later = split.successor.unwrap();
        let instances = |part| expand_event_between(part, first - day, first + 6 * day).unwrap();
        assert_eq!(
            instances(&earlier)
                .iter()
                .map(|instance| instance.start_utc)
                .collect::<Vec<_>>(),
            vec![first + 1800, first + day]
        );
        assert_eq!(instances(&later).len(), 3);
        assert_eq!(instances(&later)[0].start_utc, first + 2 * day + 600);
        assert!(later.href.is_none());
        assert!(!later.raw_ical.as_deref().unwrap().contains("RECURRENCE-ID"));
    }
}
