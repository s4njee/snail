//! iCalendar (backlogv2 S3.3): invitations, CalDAV resources and imported files, expanded over a
//! month as the calendar view does, and written out again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use snail_core::{ical, meeting};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = ical::organizer_address(&text);
    let _ = ical::parse_calendar_file(&text);
    let Ok(event) = ical::parse_event_resource("/fuzz.ics", None, &text) else {
        return;
    };
    let _ = meeting::for_event(&event);
    if let Some(start) = event.start_utc {
        for occurrence in
            ical::expand_event_between(&event, start, start.saturating_add(31 * 86_400))
                .unwrap_or_default()
        {
            assert!(occurrence.start_utc < start.saturating_add(31 * 86_400));
        }
    }
    let _ = ical::serialize_event(&event);
    if let Ok(reply) =
        ical::serialize_attendee_reply(&event, "me@example.com", "accepted", "host@example.com")
    {
        // One reply, whatever the invitation smuggled into its text.
        let methods = reply.lines().filter(|line| line.starts_with("METHOD:"));
        assert_eq!(methods.count(), 1);
        let events = reply.lines().filter(|line| *line == "BEGIN:VEVENT");
        assert_eq!(events.count(), 1);
    }
});
