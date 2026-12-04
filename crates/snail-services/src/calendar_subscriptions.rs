//! Calendars subscribed by address (backlog-calendar C1.5): public holidays, fixtures, school
//! terms, a shared team calendar. Read-only, fetched with the same polite client as Feeds
//! (conditional GET, no cookies, redirects followed by hand), on the feed's own refresh interval
//! or once a day.

use anyhow::{Context, Result, anyhow, bail};

use snail_core::ical::parse_calendar_file;
use snail_core::store::{CalendarSubscription, Store};

use crate::feeds::{Fetcher, describe_status};

const ACCEPT: &str = "text/calendar, text/plain;q=0.8, */*;q=0.5";

/// What a refresh did, for the sidebar's status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionReport {
    pub calendar_id: i64,
    /// Events now in the calendar, or `None` when the feed had not changed.
    pub events: Option<usize>,
    pub error: Option<String>,
}

/// `webcal://` is `https://` with a calendar app's name on it. Anything other than a web address
/// is refused.
pub fn normalize_url(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let lower = trimmed.to_ascii_lowercase();
    let url = if let Some(rest) = lower
        .strip_prefix("webcals://")
        .or_else(|| lower.strip_prefix("webcal://"))
    {
        let rest = &trimmed[trimmed.len() - rest.len()..];
        format!("https://{rest}")
    } else if lower.starts_with("https://") || lower.starts_with("http://") {
        trimmed.to_string()
    } else if !trimmed.contains("://") && trimmed.contains('.') {
        format!("https://{trimmed}")
    } else {
        bail!("Enter a calendar address starting with https:// or webcal://");
    };
    let parsed = url::Url::parse(&url).map_err(|_| anyhow!("That is not a web address"))?;
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("That is not a web address");
    }
    Ok(parsed.to_string())
}

/// Subscribe: fetch once to check it is a calendar and learn its name, then store it. `name`
/// is what to call it when the caller knows better than the feed (a built-in holiday calendar).
/// Returns the calendar's id.
pub fn subscribe(
    store: &Store,
    fetcher: &Fetcher,
    input: &str,
    name: Option<&str>,
    now: i64,
) -> Result<i64> {
    let url = normalize_url(input)?;
    let response = fetcher
        .get(&url, None, None, ACCEPT)
        .context("Snail couldn't reach that address")?;
    if !(200..300).contains(&response.status) {
        bail!("{}", describe_status(response.status));
    }
    let text = String::from_utf8_lossy(&response.body);
    let parsed = parse_calendar_file(&text)?;
    let name = name
        .map(str::to_string)
        .or_else(|| parsed.name.clone())
        .or_else(|| {
            url::Url::parse(&url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
        })
        .unwrap_or_else(|| "Subscribed calendar".into());
    let calendar_id = store.create_calendar_subscription(&url, &name, now)?;
    store.apply_subscription_events(
        calendar_id,
        &parsed.events,
        Some(&name),
        response.etag.as_deref(),
        response.last_modified.as_deref(),
        parsed.refresh_secs,
        now,
    )?;
    Ok(calendar_id)
}

/// Refresh the subscriptions that are due (all of them with `force`).
pub fn refresh_due(
    store: &Store,
    fetcher: &Fetcher,
    now: i64,
    force: bool,
) -> Vec<SubscriptionReport> {
    let due = match store.due_calendar_subscriptions(now, force) {
        Ok(due) => due,
        Err(error) => {
            log::warn!("calendar subscriptions: {error:#}");
            return Vec::new();
        }
    };
    due.iter()
        .map(|subscription| refresh_one(store, fetcher, subscription, now))
        .collect()
}

pub fn refresh_one(
    store: &Store,
    fetcher: &Fetcher,
    subscription: &CalendarSubscription,
    now: i64,
) -> SubscriptionReport {
    let calendar_id = subscription.calendar_id;
    let outcome = (|| -> Result<Option<usize>> {
        let response = fetcher.get(
            &subscription.url,
            subscription.etag.as_deref(),
            subscription.last_modified.as_deref(),
            ACCEPT,
        )?;
        match response.status {
            304 => {
                store.record_subscription_check(calendar_id, None, None, now)?;
                Ok(None)
            }
            200..=299 => {
                let parsed = parse_calendar_file(&String::from_utf8_lossy(&response.body))?;
                store.apply_subscription_events(
                    calendar_id,
                    &parsed.events,
                    parsed.name.as_deref(),
                    response.etag.as_deref(),
                    response.last_modified.as_deref(),
                    parsed.refresh_secs,
                    now,
                )?;
                Ok(Some(parsed.events.len()))
            }
            status => {
                let message = describe_status(status);
                store.record_subscription_check(
                    calendar_id,
                    Some(&message),
                    response.retry_after,
                    now,
                )?;
                Err(anyhow!(message))
            }
        }
    })();
    match outcome {
        Ok(events) => SubscriptionReport {
            calendar_id,
            events,
            error: None,
        },
        Err(error) => {
            let message = format!("{error:#}");
            // A network failure is recorded too, so the next try waits.
            if store
                .calendar_subscription(calendar_id)
                .ok()
                .flatten()
                .is_some_and(|subscription| subscription.fetched_at != Some(now))
            {
                let _ = store.record_subscription_check(calendar_id, Some(&message), None, now);
            }
            SubscriptionReport {
                calendar_id,
                events: None,
                error: Some(message),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn webcal_addresses_become_https() {
        assert_eq!(
            normalize_url(" webcal://example.test/holidays.ics ").unwrap(),
            "https://example.test/holidays.ics"
        );
        assert_eq!(
            normalize_url("WEBCALS://Example.test/A.ics").unwrap(),
            "https://example.test/A.ics"
        );
        assert_eq!(
            normalize_url("example.test/a.ics").unwrap(),
            "https://example.test/a.ics"
        );
        assert!(normalize_url("ftp://example.test/a.ics").is_err());
        assert!(normalize_url("holidays").is_err());
    }

    /// Answers each connection in turn with the next canned response.
    fn serve(responses: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        format!("http://{address}/cal.ics")
    }

    #[test]
    fn subscribing_reads_the_feed_and_a_304_keeps_it() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Holidays\r\n\
BEGIN:VEVENT\r\nUID:ny@x\r\nDTSTART;VALUE=DATE:20270101\r\nDTEND;VALUE=DATE:20270102\r\n\
SUMMARY:New Year\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let url = serve(vec![
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/calendar\r\nETag: \"1\"\r\n\
Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".into(),
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        ]);
        let store = Store::open_in_memory().unwrap();
        let fetcher = Fetcher::new().unwrap();
        let id = subscribe(&store, &fetcher, &url, None, 100).unwrap();
        let calendar = store.calendar_by_id(id).unwrap().unwrap();
        assert_eq!(calendar.info.name.as_deref(), Some("Holidays"));
        assert!(calendar.info.read_only);
        assert_eq!(store.events_in_calendar(id).unwrap().len(), 1);

        let reports = refresh_due(&store, &fetcher, 100, true);
        assert_eq!(reports[0].events, None);
        assert_eq!(reports[0].error, None);
        assert_eq!(store.events_in_calendar(id).unwrap().len(), 1);

        let reports = refresh_due(&store, &fetcher, 200, true);
        assert!(reports[0].error.is_some());
        // A failed refresh keeps the events it had.
        assert_eq!(store.events_in_calendar(id).unwrap().len(), 1);
        let subscription = store.calendar_subscription(id).unwrap().unwrap();
        assert!(subscription.error.is_some());
        assert!(subscription.next_fetch_at > 200);
    }

    #[test]
    fn a_web_page_is_not_a_calendar() {
        let body = "<html>hello</html>";
        let url = serve(vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n{body}",
            body.len()
        )]);
        let store = Store::open_in_memory().unwrap();
        let error = subscribe(&store, &Fetcher::new().unwrap(), &url, None, 0).unwrap_err();
        assert_eq!(error.to_string(), "This is not a calendar file.");
        assert!(store.all_calendars().unwrap().is_empty());
    }
}
