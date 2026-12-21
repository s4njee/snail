//! RFC 5545 VTODO reminders, for CalDAV and standalone .ics imports.

use anyhow::{Context, Result, anyhow, ensure};
use calcard::common::timezone::Tz;
use calcard::icalendar::timezone::TzResolver;
use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry, ICalendarParameterName,
    ICalendarParameterValue, ICalendarProperty, ICalendarRelated, ICalendarRelationshipType,
    ICalendarValue,
};
use chrono::{DateTime, NaiveDate, Utc};
use std::str::FromStr;

use super::*;
use crate::ical::MAX_ICAL_BYTES;

pub fn parse(input: &str) -> Result<Vec<(String, TaskFields)>> {
    let calendar = ICalendar::parse(input).map_err(|e| anyhow!("Invalid VTODO calendar: {e:?}"))?;
    let resolver = calendar
        .build_tz_resolver()
        .with_default(Tz::from_str("Etc/UTC").unwrap());
    let mut tasks = Vec::new();
    for component in &calendar.components {
        use ICalendarProperty::*;
        if component.component_type != ICalendarComponentType::VTodo
            || entry(component, RecurrenceId).is_some()
        {
            continue;
        }
        let uid = string(component, Uid).context("A VTODO is missing its UID.")?;
        let parent = component
            .entries
            .iter()
            .filter(|e| e.name == RelatedTo)
            .find_map(|e| {
                if e.parameters(&ICalendarParameterName::Reltype)
                    .next()
                    .is_none()
                    || e.parameters(&ICalendarParameterName::Reltype).any(|rel| {
                        matches!(
                            rel,
                            ICalendarParameterValue::Reltype(ICalendarRelationshipType::Parent)
                        )
                    })
                {
                    e.values
                        .first()
                        .and_then(ICalendarValue::as_text)
                        .map(str::to_string)
                } else {
                    None
                }
            });
        let mut labels = component
            .entries
            .iter()
            .filter(|e| e.name == Categories)
            .flat_map(|e| e.values.iter())
            .filter_map(ICalendarValue::as_text)
            .map(str::to_string)
            .collect::<Vec<_>>();
        labels.sort();
        labels.dedup();
        let (mut alerts, mut absolute_alerts) = (Vec::new(), Vec::new());
        for alarm in component
            .component_ids
            .iter()
            .filter_map(|id| calendar.components.get(*id as usize))
        {
            if alarm.component_type != ICalendarComponentType::VAlarm
                || !string(alarm, Action)
                    .is_some_and(|action| action.eq_ignore_ascii_case("DISPLAY"))
            {
                continue;
            }
            let Some(trigger) = entry(alarm, Trigger) else {
                continue;
            };
            match trigger.values.first() {
                Some(ICalendarValue::Duration(value)) => {
                    // A start-related alarm in VTODO is a due-relative alarm only if there's
                    // no distinct start. Preserve other start-relative alarms in the raw body.
                    let relates_end =
                        trigger
                            .parameters(&ICalendarParameterName::Related)
                            .any(|parameter| {
                                matches!(
                                    parameter,
                                    ICalendarParameterValue::Related(ICalendarRelated::End)
                                )
                            });
                    if relates_end || entry(component, Dtstart).is_none() {
                        let seconds = i64::from(value.weeks) * 604800
                            + i64::from(value.days) * 86400
                            + i64::from(value.hours) * 3600
                            + i64::from(value.minutes) * 60
                            + i64::from(value.seconds);
                        alerts.push(if value.neg {
                            seconds / 60
                        } else {
                            -seconds / 60
                        });
                    }
                }
                Some(ICalendarValue::PartialDateTime(value)) => {
                    if let Some(at) =
                        value.to_date_time_with_tz(resolver.resolve_or_default(trigger.tz_id()))
                    {
                        absolute_alerts.push(at.timestamp());
                    }
                }
                _ => {}
            }
        }
        alerts.sort_unstable();
        alerts.dedup();
        absolute_alerts.sort_unstable();
        absolute_alerts.dedup();
        let completed_at = entry(component, Completed)
            .and_then(|e| match e.values.first()? {
                ICalendarValue::PartialDateTime(value) => value
                    .to_date_time_with_tz(resolver.resolve_or_default(e.tz_id()))
                    .map(|date| date.timestamp()),
                _ => None,
            })
            .or_else(|| {
                string(component, Status)
                    .filter(|status| status.eq_ignore_ascii_case("COMPLETED"))?;
                Some(0)
            });
        tasks.push((
            uid,
            TaskFields {
                title: string(component, Summary)
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| "Untitled reminder".into()),
                notes: string(component, Description).filter(|s| !s.is_empty()),
                due: entry(component, Due).and_then(|e| date(e, &resolver)),
                start: entry(component, Dtstart).and_then(|e| date(e, &resolver)),
                priority: match entry(component, Priority).and_then(|e| e.values.first()) {
                    Some(ICalendarValue::Integer(1..=4)) => Some(1),
                    Some(ICalendarValue::Integer(5)) => Some(2),
                    Some(ICalendarValue::Integer(6..=9)) => Some(3),
                    _ => None,
                },
                labels,
                alerts,
                absolute_alerts,
                completed_at,
                parent,
                repeat: string(component, Rrule).map(|rrule| crate::reminders::Repeat {
                    rrule,
                    from_completion: false,
                }),
            },
        ));
    }
    Ok(tasks)
}

fn entry(c: &ICalendarComponent, key: ICalendarProperty) -> Option<&ICalendarEntry> {
    c.entries.iter().find(|e| e.name == key)
}

fn string(c: &ICalendarComponent, key: ICalendarProperty) -> Option<String> {
    entry(c, key)?
        .values
        .first()?
        .clone()
        .into_text()
        .map(|v| v.into_owned())
}

fn date(e: &ICalendarEntry, resolver: &TzResolver<&str>) -> Option<Due> {
    use chrono::Timelike;
    let ICalendarValue::PartialDateTime(value) = e.values.first()? else {
        return None;
    };
    let day = NaiveDate::from_ymd_opt(value.year?.into(), value.month?.into(), value.day?.into())?;
    let Some(hour) = value.hour else {
        return Some(Due::on(day));
    };
    let minute = u16::from(hour) * 60 + u16::from(value.minute.unwrap_or(0));
    if value.tz_hour.is_some() {
        let utc = value
            .to_date_time_with_tz(resolver.resolve_or_default(None))?
            .with_timezone(&Utc);
        return Some(Due {
            date: utc.date_naive(),
            minute: Some((utc.hour() * 60 + utc.minute()) as u16),
            tz: Some("Etc/UTC".into()),
        });
    }
    let tz = e
        .tz_id()
        .and_then(|tz| resolver.resolve(tz))
        .and_then(|tz| tz.name().map(|name| name.into_owned()));
    if e.tz_id().is_some()
        && tz
            .as_deref()
            .is_none_or(|tz| tz.parse::<chrono_tz::Tz>().is_err())
    {
        let at = value
            .to_date_time_with_tz(resolver.resolve_or_default(e.tz_id()))?
            .with_timezone(&Utc);
        return Some(Due {
            date: at.date_naive(),
            minute: Some((at.hour() * 60 + at.minute()) as u16),
            tz: Some("Etc/UTC".into()),
        });
    }
    Some(Due {
        date: day,
        minute: Some(minute),
        tz,
    })
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace("\r\n", "\n")
        .replace(['\r', '\n'], "\\n")
        .replace(',', "\\,")
        .replace(';', "\\;")
}

fn date_line(name: &str, due: &Due) -> Result<String> {
    let day = due.date.format("%Y%m%d");
    let Some(minute) = due.minute else {
        return Ok(format!("{name};VALUE=DATE:{day}"));
    };
    ensure!(minute < 1440, "Invalid reminder time");
    let time = format!("{day}T{:02}{:02}00", minute / 60, minute % 60);
    Ok(match due.tz.as_deref() {
        Some("UTC" | "Etc/UTC") => format!("{name}:{time}Z"),
        Some(zone) => {
            ensure!(
                zone.parse::<chrono_tz::Tz>().is_ok(),
                "Invalid reminder time zone"
            );
            format!("{name};TZID={zone}:{time}")
        }
        None => format!("{name}:{time}"),
    })
}

pub fn encode(uid: &str, f: &TaskFields, original: Option<&str>, now: i64) -> Result<String> {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".into(),
        "PRODID:-//Snail//Reminder Sync//EN".into(),
        "BEGIN:VTODO".into(),
        format!("UID:{}", escape(uid)),
        format!("DTSTAMP:{}", stamp(now)?),
        format!("SUMMARY:{}", escape(&f.title)),
    ];
    if let Some(notes) = &f.notes {
        lines.push(format!("DESCRIPTION:{}", escape(notes)));
    }
    if let Some(due) = &f.due {
        lines.push(date_line("DUE", due)?);
    }
    if let Some(start) = &f.start {
        lines.push(date_line("DTSTART", start)?);
    }
    if let Some(priority) = f.priority {
        lines.push(format!(
            "PRIORITY:{}",
            match priority {
                1 => 1,
                2 => 5,
                3 => 9,
                _ => 0,
            }
        ));
    }
    if !f.labels.is_empty() {
        lines.push(format!(
            "CATEGORIES:{}",
            f.labels
                .iter()
                .map(|label| escape(label))
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if let Some(repeat) = &f.repeat {
        ensure!(!repeat.rrule.contains(['\r', '\n']), "Invalid recurrence");
        lines.push(format!("RRULE:{}", repeat.rrule));
    }
    if let Some(parent) = &f.parent {
        lines.push(format!("RELATED-TO;RELTYPE=PARENT:{}", escape(parent)));
    }
    if let Some(at) = f.completed_at {
        lines.extend([
            "STATUS:COMPLETED".into(),
            format!("COMPLETED:{}", stamp(at)?),
            "PERCENT-COMPLETE:100".into(),
        ]);
    } else {
        lines.push("STATUS:NEEDS-ACTION".into());
    }
    for trigger in f
        .alerts
        .iter()
        .map(|minute| {
            if *minute >= 0 {
                format!("TRIGGER;RELATED=END:-PT{minute}M")
            } else {
                format!("TRIGGER;RELATED=END:PT{}M", minute.unsigned_abs())
            }
        })
        .map(Ok::<_, anyhow::Error>)
        .chain(
            f.absolute_alerts
                .iter()
                .map(|at| Ok(format!("TRIGGER;VALUE=DATE-TIME:{}", stamp(*at)?))),
        )
    {
        lines.extend([
            "BEGIN:VALARM".into(),
            "ACTION:DISPLAY".into(),
            format!("DESCRIPTION:{}", escape(&f.title)),
            trigger?,
            "END:VALARM".into(),
        ]);
    }
    lines.extend(["END:VTODO".into(), "END:VCALENDAR".into()]);
    let mut calendar = ICalendar::parse(&(lines.join("\r\n") + "\r\n"))
        .map_err(|error| anyhow!("Could not encode the reminder: {error:?}"))?;
    if let Some(raw) = original {
        // Preserve server-only metadata and exception components when we know the resource's ETag.
        let mut existing =
            ICalendar::parse(raw).map_err(|e| anyhow!("Invalid server VTODO: {e:?}"))?;
        let original_id = existing
            .components
            .iter()
            .position(|component| {
                component.component_type == ICalendarComponentType::VTodo
                    && entry(component, ICalendarProperty::RecurrenceId).is_none()
            })
            .context("No editable VTODO in the server resource")?;
        let generated = &calendar.components[1];
        let original_children = existing.components[original_id].component_ids.clone();
        let kept = original_children
            .into_iter()
            .filter(|id| {
                use ICalendarProperty::*;
                let alarm = &existing.components[*id as usize];
                if alarm.component_type != ICalendarComponentType::VAlarm {
                    return true;
                }
                // Leave email/audio alerts and alarms tied to the start untouched.
                if !string(alarm, Action)
                    .is_some_and(|action| action.eq_ignore_ascii_case("DISPLAY"))
                {
                    return true;
                }
                entry(&existing.components[original_id], Dtstart).is_some()
                    && entry(alarm, Trigger).is_some_and(|e| {
                        matches!(e.values.first(), Some(ICalendarValue::Duration(_)))
                            && !e.parameters(&ICalendarParameterName::Related).any(|p| {
                                matches!(p, ICalendarParameterValue::Related(ICalendarRelated::End))
                            })
                    })
            })
            .collect::<Vec<_>>();
        let mut children = kept;
        for child in &generated.component_ids {
            children.push(existing.components.len() as u32);
            existing
                .components
                .push(calendar.components[*child as usize].clone());
        }
        let master = &mut existing.components[original_id];
        master.component_ids = children;
        master.entries.retain(|e| {
            use ICalendarProperty::*;
            if e.name == RelatedTo {
                return e
                    .parameters(&ICalendarParameterName::Reltype)
                    .next()
                    .is_some_and(|rel| {
                        !matches!(
                            rel,
                            ICalendarParameterValue::Reltype(ICalendarRelationshipType::Parent)
                        )
                    });
            }
            !matches!(
                e.name,
                Summary
                    | Description
                    | Dtstamp
                    | Dtstart
                    | Due
                    | Categories
                    | Priority
                    | Rrule
                    | Status
                    | Completed
                    | PercentComplete
            ) && !(e.name == Duration && f.due.is_some())
        });
        master.entries.extend(
            generated
                .entries
                .iter()
                .filter(|e| e.name != ICalendarProperty::Uid)
                .cloned(),
        );
        calendar = existing;
    }
    for date in [&f.start, &f.due].into_iter().flatten() {
        if let Some(zone) = date
            .tz
            .as_deref()
            .filter(|z| *z != "UTC" && *z != "Etc/UTC")
            && !calendar
                .timezones()
                .any(|c| string(c, ICalendarProperty::Tzid).as_deref() == Some(zone))
            && let Some(at) = date.instant(zone)
        {
            calendar.add_timezone(
                zone,
                at.saturating_sub(366 * 86400),
                at.saturating_add(5 * 366 * 86400),
            );
        }
    }
    let mut result = String::new();
    calendar.write_to(&mut result)?;
    Ok(result)
}

fn stamp(seconds: i64) -> Result<String> {
    Ok(DateTime::<Utc>::from_timestamp(seconds, 0)
        .context("Calendar timestamp is out of range")?
        .format("%Y%m%dT%H%M%SZ")
        .to_string())
}

pub fn import(input: &str, name: &str) -> Result<ImportPlan> {
    ensure!(
        input.len() <= MAX_ICAL_BYTES,
        "The VTODO file is larger than 8 MB."
    );
    let tasks = parse(input)?
        .into_iter()
        .map(|(uid, fields)| ImportTask {
            parent: fields.parent.clone(),
            key: format!("vtodo:{uid}"),
            fields,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    ensure!(!tasks.is_empty(), "The file contains no VTODO reminders.");
    let ids = tasks
        .iter()
        .map(|item| item.key.as_str())
        .collect::<Vec<_>>();
    use sha2::{Digest, Sha256};
    let key = format!("vtodo:{:x}", Sha256::digest(ids.join("\0")));
    let tasks = tasks
        .into_iter()
        .map(|mut task| {
            task.parent = task.parent.map(|uid| format!("vtodo:{uid}"));
            task
        })
        .collect();
    Ok(ImportPlan {
        projects: vec![ImportProject {
            key,
            name: name.to_string(),
            tasks,
            ..Default::default()
        }],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_dates_repeat_related_links_and_alarms_round_trip() {
        let deserialized=parse(concat!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\nBEGIN:VTODO\r\n",
            "UID:task-1\r\nDTSTAMP:20261201T150000Z\r\nSUMMARY:Send receipts\r\nDESCRIPTION:Line one\\nLine two\r\n",
            "DTSTART;TZID=America/Chicago:20261204T080000\r\nDUE;TZID=America/Chicago:20261204T160000\r\n",
            "RELATED-TO;RELTYPE=PARENT:parent\r\nCATEGORIES:Work,Finance\r\nPRIORITY:5\r\n",
            "RRULE:FREQ=WEEKLY;BYDAY=FR\r\nSTATUS:COMPLETED\r\nCOMPLETED:20261204T150000Z\r\n",
            "BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:Task\r\nTRIGGER;RELATED=END:-PT10M\r\nEND:VALARM\r\n",
            "BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:Task\r\nTRIGGER;VALUE=DATE-TIME:20261203T170000Z\r\nEND:VALARM\r\n",
            "X-LOCAL-OTHER:Keep\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
        )).unwrap();
        let (uid, task) = &deserialized[0];
        assert_eq!(task.title, "Send receipts");
        assert_eq!(task.priority, Some(2));
        assert_eq!(task.parent.as_deref(), Some("parent"));
        assert_eq!(task.labels, ["Finance", "Work"]);
        assert_eq!(task.start.as_ref().unwrap().minute, Some(8 * 60));
        assert_eq!(task.due.as_ref().unwrap().minute, Some(16 * 60));
        assert_eq!(task.alerts, [10]);
        assert_eq!(task.absolute_alerts.len(), 1);
        assert!(task.notes.as_deref().unwrap().contains('\n'));
        assert!(task.repeat.is_some() && task.completed_at.is_some());
        let raw = encode(uid, task, None, 1_796_000_000).unwrap();
        assert!(raw.contains("BEGIN:VTIMEZONE"));
        assert_eq!(parse(&raw).unwrap(), deserialized);
        let raw = raw.replace("END:VTODO", "X-LOCAL-OTHER:Keep\r\nEND:VTODO");
        let updated = encode(uid, task, Some(&raw), 1_796_000_001).unwrap();
        assert!(updated.contains("X-LOCAL-OTHER:Keep"));
        assert_eq!(parse(&updated).unwrap(), deserialized);
    }
}
