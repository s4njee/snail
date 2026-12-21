//! Meeting links (backlog-calendar C2.6): the Google Meet, Zoom, Microsoft Teams, Webex or Jitsi
//! link in an event, for a **Join** button.
//!
//! Only `https:` links whose host is one of those services count, so a look-alike such as
//! `https://meet.google.com@example.net/` or `http://zoom.us/j/1` never gets a Join button.

use crate::calendar::CalendarEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingLink {
    pub url: String,
    /// "Google Meet", "Zoom", "Microsoft Teams", "Webex" or "Jitsi".
    pub service: &'static str,
}

/// The service a host belongs to, if it is a meeting service.
fn service(host: &str) -> Option<&'static str> {
    let host = host.trim_end_matches('.');
    let under = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    if host == "meet.google.com" {
        Some("Google Meet")
    } else if under("zoom.us") || under("zoomgov.com") {
        Some("Zoom")
    } else if host == "teams.microsoft.com" || host == "teams.live.com" {
        Some("Microsoft Teams")
    } else if under("webex.com") {
        Some("Webex")
    } else if host == "meet.jit.si" || host == "8x8.vc" {
        Some("Jitsi")
    } else {
        None
    }
}

/// One `https:` link, checked: its host, with no user name or password before it.
pub fn for_uri(uri: &str) -> Option<MeetingLink> {
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(MeetingLink {
        service: service(url.host_str()?)?,
        url: url.into(),
    })
}

/// The first meeting link in some text.
pub fn find(text: &str) -> Option<MeetingLink> {
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find("https://") {
        let start = from + at;
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
            .map_or(text.len(), |len| start + len);
        let url = text[start..end].trim_end_matches(['.', ',', ';', ':', ')', ']', '!', '?']);
        if let Some(link) = for_uri(url) {
            return Some(link);
        }
        from = end.max(start + 8);
    }
    None
}

/// Conference links an iCalendar event carries in their own properties: `CONFERENCE`
/// (RFC 7986), Google's `X-GOOGLE-CONFERENCE` and Microsoft's Teams properties.
fn conference_properties(ical: &str) -> impl Iterator<Item = String> + '_ {
    // Unfold continuation lines first.
    let unfolded = ical
        .replace("\r\n ", "")
        .replace("\n ", "")
        .replace("\r\n\t", "");
    unfolded
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let name = name.split(';').next()?.to_ascii_uppercase();
            matches!(
                name.as_str(),
                "CONFERENCE"
                    | "X-GOOGLE-CONFERENCE"
                    | "X-MICROSOFT-SKYPETEAMSMEETINGURL"
                    | "X-MICROSOFT-ONLINEMEETINGCONFLINK"
            )
            .then(|| value.trim().to_string())
        })
        .collect::<Vec<_>>()
        .into_iter()
}

/// The meeting link for an event: its conference properties first, then its location, then its
/// notes.
pub(crate) fn ical_conference(ical: &str) -> Option<MeetingLink> {
    conference_properties(ical).find_map(|value| find(&value))
}

pub fn for_event(event: &CalendarEvent) -> Option<MeetingLink> {
    event
        .conference_url
        .as_deref()
        .and_then(for_uri)
        .or_else(|| event.raw_ical.as_deref().and_then(ical_conference))
        .or_else(|| event.location.as_deref().and_then(find))
        .or_else(|| event.description.as_deref().and_then(find))
}

#[cfg(test)]
mod tests {
    use super::{find, for_event};
    use crate::calendar::CalendarEvent;

    #[test]
    fn each_service_is_found() {
        let cases = [
            ("Join: https://meet.google.com/abc-defg-hij.", "Google Meet"),
            ("https://us02web.zoom.us/j/8123456789?pwd=xyz", "Zoom"),
            (
                "<https://teams.microsoft.com/l/meetup-join/19%3ameeting_x/0>",
                "Microsoft Teams",
            ),
            ("(https://acme.webex.com/meet/sam)", "Webex"),
            ("https://meet.jit.si/SnailStandup", "Jitsi"),
        ];
        for (text, service) in cases {
            assert_eq!(find(text).map(|link| link.service), Some(service), "{text}");
        }
        assert_eq!(
            find("Join: https://meet.google.com/abc-defg-hij.")
                .unwrap()
                .url,
            "https://meet.google.com/abc-defg-hij"
        );
    }

    #[test]
    fn only_https_links_to_those_hosts_count() {
        assert!(find("http://zoom.us/j/1").is_none());
        assert!(find("https://meet.google.com@evil.example/x").is_none());
        assert!(find("https://zoom.us.evil.example/j/1").is_none());
        assert!(find("https://notzoom.us/j/1").is_none());
        assert!(find("https://example.com/?u=https").is_none());
        // The first real one wins, past a look-alike.
        assert_eq!(
            find("https://evil.example/meet.google.com then https://zoom.us/j/2")
                .unwrap()
                .url,
            "https://zoom.us/j/2"
        );
    }

    #[test]
    fn conference_properties_come_before_the_notes() {
        let event = CalendarEvent {
            location: Some("Room 4".into()),
            description: Some("Old link: https://zoom.us/j/1".into()),
            raw_ical: Some(
                "BEGIN:VEVENT\r\nX-GOOGLE-CONFERENCE:https://meet.google.com/abc-\r\n defg-hij\r\nEND:VEVENT\r\n"
                    .into(),
            ),
            ..Default::default()
        };
        let link = for_event(&event).unwrap();
        assert_eq!(link.url, "https://meet.google.com/abc-defg-hij");
        let plain = CalendarEvent {
            description: Some("Dial in: https://zoom.us/j/1".into()),
            ..Default::default()
        };
        assert_eq!(for_event(&plain).unwrap().service, "Zoom");
    }
}
