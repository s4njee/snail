//! What a screen reader says for an event or a reminder wherever the calendar draws one (C8.4).
//! The chips and cards show some of this by where they are, their colour or a ring.

use snail_core::store::Reminder;

use crate::calendar_model::CalendarOccurrence;

fn clock(minute: u32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// "1 hour 30 minutes".
fn length(minutes: u32) -> String {
    let part = |count: u32, one: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        _ => Some(format!("{count} {one}s")),
    };
    [part(minutes / 60, "hour"), part(minutes % 60, "minute")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

fn when(minute: u32, minutes: u32) -> String {
    match length(minutes) {
        length if length.is_empty() => clock(minute),
        length => format!("{} for {length}", clock(minute)),
    }
}

pub(super) fn event(event: &CalendarOccurrence) -> String {
    let time = if event.rendered.all_day {
        "all day".to_string()
    } else {
        let seconds = event.occurrence_end_utc - event.occurrence_start_utc;
        when(
            u32::from(event.rendered.local_start_minute),
            u32::try_from(seconds / 60).unwrap_or(0),
        )
    };
    let mut parts = vec![event.title.clone(), time];
    parts.extend(event.location.clone().filter(|place| !place.is_empty()));
    parts.push(event.calendar_name.clone());
    if event.recurring {
        parts.push("repeats".into());
    }
    if event.declined {
        parts.push("declined".into());
    }
    parts.join(", ")
}

/// `at` is the minute of the day it stands at, where the view has a place for one.
pub(super) fn reminder(item: &Reminder, at: Option<u16>, project: Option<&str>) -> String {
    let mut parts = vec![format!("Reminder: {}", item.title)];
    if let Some(minute) = at {
        parts.push(when(
            u32::from(minute),
            item.duration_minutes.unwrap_or_default(),
        ));
    }
    // 4 is no priority.
    if item.priority < 4 {
        parts.push(format!("priority {}", item.priority));
    }
    parts.extend(project.map(str::to_owned));
    if item.is_done() {
        parts.push("done".into());
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_said_in_words() {
        assert_eq!(when(11 * 60, 60), "11:00 for 1 hour");
        assert_eq!(when(9 * 60 + 5, 95), "09:05 for 1 hour 35 minutes");
        assert_eq!(when(0, 0), "00:00");
    }
}
