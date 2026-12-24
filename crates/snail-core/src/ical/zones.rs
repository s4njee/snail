//! Naming the time zones a calendar defines but does not name (S5.5).
//!
//! Outlook writes `TZID:Customized Time Zone`, and some servers write their own labels, with the
//! rules spelled out in a VTIMEZONE. calcard resolves a zone by name only, so an event in one was
//! read as if its local time were UTC, hours out. This finds the IANA zone that follows the same
//! rules in the event's year and notes it in `X-LIC-LOCATION`, which calcard does read.

use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry, ICalendarFrequency,
    ICalendarProperty, ICalendarValue,
};
use chrono::{Datelike as _, Days, NaiveDate, NaiveDateTime, Offset as _, TimeZone as _, Weekday};
use chrono_tz::Tz;

/// Tried first, so the rules of New York are not called `America/Detroit`.
const WELL_KNOWN: [Tz; 27] = [
    Tz::America__New_York,
    Tz::America__Chicago,
    Tz::America__Denver,
    Tz::America__Phoenix,
    Tz::America__Los_Angeles,
    Tz::America__Anchorage,
    Tz::America__Halifax,
    Tz::America__St_Johns,
    Tz::America__Sao_Paulo,
    Tz::Pacific__Honolulu,
    Tz::Etc__UTC,
    Tz::Europe__London,
    Tz::Europe__Berlin,
    Tz::Europe__Helsinki,
    Tz::Europe__Moscow,
    Tz::Africa__Lagos,
    Tz::Africa__Johannesburg,
    Tz::Asia__Dubai,
    Tz::Asia__Karachi,
    Tz::Asia__Kolkata,
    Tz::Asia__Bangkok,
    Tz::Asia__Shanghai,
    Tz::Asia__Tokyo,
    Tz::Australia__Brisbane,
    Tz::Australia__Adelaide,
    Tz::Australia__Sydney,
    Tz::Pacific__Auckland,
];

/// Name every zone calcard could not.
pub(super) fn name_custom_zones(calendar: &mut ICalendar) {
    let year = calendar
        .components
        .iter()
        .filter(|component| component.component_type == ICalendarComponentType::VEvent)
        .find_map(|component| local_time(component)?.year().into())
        .unwrap_or(2025);
    let named: Vec<(usize, Tz)> = calendar
        .components
        .iter()
        .enumerate()
        .filter(|(_, component)| {
            component.component_type == ICalendarComponentType::VTimezone
                && component.timezone().is_none()
        })
        .filter_map(|(index, component)| Some((index, matching_zone(calendar, component, year)?)))
        .collect();
    for (index, zone) in named {
        calendar.components[index].entries.push(
            ICalendarEntry::new(ICalendarProperty::Other("X-LIC-LOCATION".into()))
                .with_value(zone.name().to_string()),
        );
    }
}

fn matching_zone(calendar: &ICalendar, zone: &ICalendarComponent, year: i32) -> Option<Tz> {
    // When each offset begins, in UTC, over the year and the one before it.
    let mut onsets: Vec<(NaiveDateTime, i32)> = Vec::new();
    for id in &zone.component_ids {
        let part = calendar.components.get(*id as usize)?;
        let from = offset(part, ICalendarProperty::Tzoffsetfrom)?;
        let to = offset(part, ICalendarProperty::Tzoffsetto)?;
        for local in onset_times(part, year)? {
            let utc = local.checked_sub_signed(chrono::Duration::seconds(from.into()))?;
            onsets.push((utc, to));
        }
    }
    onsets.sort();
    let first_day = NaiveDate::from_ymd_opt(year, 1, 1)?;
    let wanted: Vec<(NaiveDateTime, i32)> = (0..365)
        .map(|day| {
            let at = first_day
                .checked_add_days(Days::new(day))?
                .and_hms_opt(12, 0, 0)?;
            let (_, offset) = onsets.iter().rev().find(|(onset, _)| *onset <= at)?;
            Some((at, *offset))
        })
        .collect::<Option<_>>()?;
    let follows = |zone: &Tz| {
        wanted.iter().all(|(at, offset)| {
            zone.offset_from_utc_datetime(at).fix().local_minus_utc() == *offset
        })
    };
    WELL_KNOWN
        .into_iter()
        .find(follows)
        .or_else(|| chrono_tz::TZ_VARIANTS.iter().copied().find(follows))
}

/// The local times one STANDARD or DAYLIGHT part begins at. `None` for a rule in a form no
/// calendar app writes, since a guess would put events at the wrong time.
fn onset_times(part: &ICalendarComponent, year: i32) -> Option<Vec<NaiveDateTime>> {
    let start = local_time(part)?;
    let rule = part
        .entries
        .iter()
        .find_map(|entry| match entry.values.first() {
            Some(ICalendarValue::RecurrenceRule(rule)) => Some(rule),
            _ => None,
        });
    let Some(rule) = rule else {
        return Some(vec![start]);
    };
    let ([month], [day]) = (rule.bymonth.as_slice(), rule.byday.as_slice()) else {
        return None;
    };
    if rule.freq != ICalendarFrequency::Yearly || rule.interval.is_some_and(|years| years > 1) {
        return None;
    }
    let weekday = Weekday::from(day.weekday);
    let last_year = match rule.until.as_ref().and_then(|until| until.year) {
        Some(until) => i32::from(until).min(year),
        None => year,
    };
    Some(
        [last_year - 1, last_year]
            .into_iter()
            .filter(|year| *year >= start.year())
            .filter_map(|year| nth_weekday(year, month.month(), weekday, day.ordwk?))
            .map(|date| date.and_time(start.time()))
            .collect(),
    )
}

/// The second Sunday of March (`nth` 2), the last Sunday of October (`nth` -1).
fn nth_weekday(year: i32, month: u8, weekday: Weekday, nth: i16) -> Option<NaiveDate> {
    if nth > 0 {
        return NaiveDate::from_weekday_of_month_opt(
            year,
            month.into(),
            weekday,
            nth.try_into().ok()?,
        );
    }
    let back = usize::from(nth.unsigned_abs().checked_sub(1)?);
    (1..=5)
        .rev()
        .filter_map(|n| NaiveDate::from_weekday_of_month_opt(year, month.into(), weekday, n))
        .nth(back)
}

fn local_time(component: &ICalendarComponent) -> Option<NaiveDateTime> {
    component
        .entries
        .iter()
        .find(|entry| entry.name == ICalendarProperty::Dtstart)
        .and_then(|entry| match entry.values.first() {
            Some(ICalendarValue::PartialDateTime(value)) => {
                NaiveDate::from_ymd_opt(value.year?.into(), value.month?.into(), value.day?.into())?
                    .and_hms_opt(
                        value.hour.unwrap_or(0).into(),
                        value.minute.unwrap_or(0).into(),
                        value.second.unwrap_or(0).into(),
                    )
            }
            _ => None,
        })
}

fn offset(part: &ICalendarComponent, name: ICalendarProperty) -> Option<i32> {
    part.entries
        .iter()
        .find(|entry| entry.name == name)
        .and_then(|entry| match entry.values.first() {
            Some(ICalendarValue::PartialDateTime(value)) => {
                let seconds =
                    i32::from(value.tz_hour?) * 3600 + i32::from(value.tz_minute.unwrap_or(0)) * 60;
                Some(if value.tz_minus { -seconds } else { seconds })
            }
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::super::parse_event_resource;

    fn event(rules: &str, day: &str) -> (Option<i64>, Option<String>) {
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTIMEZONE\r\nTZID:Our Office\r\n{rules}END:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:1\r\nDTSTART;TZID=Our Office:{day}T120000\r\nDTEND;TZID=Our Office:{day}T130000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let event = parse_event_resource("x", None, &ics).unwrap();
        (event.start_utc, event.tz)
    }

    fn part(kind: &str, start: &str, from: &str, to: &str, rule: &str) -> String {
        format!(
            "BEGIN:{kind}\r\nDTSTART:{start}\r\nTZOFFSETFROM:{from}\r\nTZOFFSETTO:{to}\r\n{rule}END:{kind}\r\n"
        )
    }

    #[test]
    fn a_zone_known_only_by_its_rules_is_named() {
        let central_europe = part(
            "DAYLIGHT",
            "19700329T020000",
            "+0100",
            "+0200",
            "RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\n",
        ) + &part(
            "STANDARD",
            "19701025T030000",
            "+0200",
            "+0100",
            "RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\n",
        );
        // Noon in summer is 10:00 UTC, in winter 11:00.
        let berlin = Some("Europe/Berlin".to_string());
        assert_eq!(
            event(&central_europe, "20260701"),
            (Some(1_782_900_000), berlin.clone())
        );
        assert_eq!(
            event(&central_europe, "20260101"),
            (Some(1_767_265_200), berlin)
        );

        let india = part("STANDARD", "16010101T000000", "+0530", "+0530", "");
        assert_eq!(
            event(&india, "20260101"),
            (Some(1_767_249_000), Some("Asia/Kolkata".into()))
        );
    }

    #[test]
    fn rules_no_zone_follows_are_left_alone() {
        let nowhere = part("STANDARD", "16010101T000000", "+0107", "+0107", "");
        assert_eq!(event(&nowhere, "20260101").1, None);
    }
}
