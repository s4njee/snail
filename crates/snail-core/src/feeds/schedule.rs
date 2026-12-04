//! When to fetch a feed next (R3.2, R3.3), as a pure state machine over epoch seconds.
//!
//! The schedule is kept in the store, not in `SyncScheduler`: that one is keyed by account and
//! by `Instant`, and a feed's next fetch must survive a restart so a relaunch does not refetch a
//! thousand feeds at once.

use serde::{Deserialize, Serialize};

/// Never fetch a feed more often than this, whatever it asks for.
pub const MIN_INTERVAL: i64 = 15 * 60;
/// The interval for a feed that changes regularly.
pub const DEFAULT_INTERVAL: i64 = 30 * 60;
/// The longest gap between checks, for a feed that rarely changes or keeps failing.
pub const MAX_INTERVAL: i64 = 24 * 3600;
/// First retry after an error; doubled per consecutive error up to [`MAX_INTERVAL`].
const ERROR_BACKOFF: i64 = 5 * 60;
/// Unchanged fetches in a row before the interval doubles.
const QUIET_STEP: u32 = 4;

/// What a feed says about how often to fetch it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleHints {
    /// RSS `<ttl>`, minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_minutes: Option<u32>,
    /// RSS `<skipHours>`: hours of the day (0–23, GMT) not to fetch in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_hours: Vec<u8>,
    /// RSS `<skipDays>`: days not to fetch on, 0 = Monday … 6 = Sunday (GMT).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_days: Vec<u8>,
    /// `sy:updatePeriod` / `sy:updateFrequency`, as seconds between updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_period_secs: Option<i64>,
}

/// A feed's fetch bookkeeping, as stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FetchState {
    pub next_fetch_at: i64,
    pub error_count: u32,
    pub unchanged_streak: u32,
    /// 410 Gone: never fetched again until the user re-adds it.
    pub dead: bool,
}

/// How one fetch went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Parsed; `new_items` were not seen before.
    Fetched { new_items: usize },
    /// 304, or a body identical to the last one.
    NotModified,
    /// 410 Gone.
    Gone,
    /// 429 or 503; `retry_after` seconds when the server said.
    Throttled { retry_after: Option<i64> },
    /// Anything else: network, TLS, 4xx/5xx, unparseable.
    Failed,
}

/// The state after a fetch at `now`. `user_minutes` is the per-feed refresh setting, if any.
pub fn after_fetch(
    state: FetchState,
    outcome: Outcome,
    hints: &ScheduleHints,
    user_minutes: Option<u32>,
    now: i64,
) -> FetchState {
    match outcome {
        Outcome::Gone => FetchState {
            next_fetch_at: i64::MAX,
            error_count: state.error_count + 1,
            unchanged_streak: 0,
            dead: true,
        },
        Outcome::Throttled { retry_after } => {
            let errors = state.error_count + 1;
            let wait = retry_after
                .filter(|seconds| *seconds > 0)
                .unwrap_or_else(|| backoff(errors))
                .clamp(MIN_INTERVAL, MAX_INTERVAL);
            FetchState {
                next_fetch_at: now + wait,
                error_count: errors,
                unchanged_streak: state.unchanged_streak,
                dead: false,
            }
        }
        Outcome::Failed => {
            let errors = state.error_count + 1;
            FetchState {
                next_fetch_at: now + backoff(errors),
                error_count: errors,
                unchanged_streak: state.unchanged_streak,
                dead: false,
            }
        }
        Outcome::Fetched { new_items } if new_items > 0 => FetchState {
            next_fetch_at: next_time(now, interval(0, hints, user_minutes), hints),
            error_count: 0,
            unchanged_streak: 0,
            dead: false,
        },
        Outcome::Fetched { .. } | Outcome::NotModified => {
            let streak = state.unchanged_streak.saturating_add(1);
            FetchState {
                next_fetch_at: next_time(now, interval(streak, hints, user_minutes), hints),
                error_count: 0,
                unchanged_streak: streak,
                dead: false,
            }
        }
    }
}

/// Seconds between checks: the user's setting when there is one; otherwise the default,
/// doubling with each [`QUIET_STEP`] unchanged fetches, and never sooner than the feed asks.
pub fn interval(unchanged_streak: u32, hints: &ScheduleHints, user_minutes: Option<u32>) -> i64 {
    if let Some(minutes) = user_minutes {
        return (minutes as i64 * 60).clamp(MIN_INTERVAL, MAX_INTERVAL * 7);
    }
    let doublings = (unchanged_streak / QUIET_STEP).min(8);
    let mut seconds = DEFAULT_INTERVAL.saturating_mul(1 << doublings);
    if let Some(ttl) = hints.ttl_minutes {
        seconds = seconds.max(ttl as i64 * 60);
    }
    if let Some(period) = hints.update_period_secs {
        seconds = seconds.max(period);
    }
    seconds.clamp(MIN_INTERVAL, MAX_INTERVAL)
}

fn backoff(errors: u32) -> i64 {
    let shift = errors.saturating_sub(1).min(16);
    ERROR_BACKOFF
        .saturating_mul(1 << shift)
        .clamp(ERROR_BACKOFF, MAX_INTERVAL)
}

/// `now + seconds`, pushed past any hours or days the feed asked to be skipped.
fn next_time(now: i64, seconds: i64, hints: &ScheduleHints) -> i64 {
    let mut at = now + seconds;
    if hints.skip_hours.len() >= 24 || hints.skip_days.len() >= 7 {
        return at; // A feed that skips everything is ignored, not obeyed.
    }
    // At most a week of hourly steps.
    for _ in 0..(7 * 24) {
        let hour = ((at.rem_euclid(86_400)) / 3600) as u8;
        // 1970-01-01 was a Thursday (3, counting Monday as 0).
        let day = ((at.div_euclid(86_400) + 3).rem_euclid(7)) as u8;
        if !hints.skip_hours.contains(&hour) && !hints.skip_days.contains(&day) {
            return at;
        }
        at = (at.div_euclid(3600) + 1) * 3600;
    }
    at
}

/// Read RSS scheduling hints straight from the document; feed-rs keeps only `ttl`.
pub fn hints_from_xml(bytes: &[u8], ttl: Option<u32>) -> ScheduleHints {
    use quick_xml::events::Event;
    let mut hints = ScheduleHints {
        ttl_minutes: ttl.filter(|minutes| *minutes > 0),
        ..Default::default()
    };
    if bytes.first().is_some_and(|byte| *byte == b'{') {
        return hints;
    }
    let mut reader = quick_xml::Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    let mut path: Vec<String> = Vec::new();
    let mut period: Option<i64> = None;
    let mut frequency: Option<i64> = None;
    let mut buffer = Vec::new();
    // Hints live in the channel header; stop at the first item so a large feed is not walked.
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(element)) => {
                let name = String::from_utf8_lossy(element.local_name().as_ref()).to_lowercase();
                if name == "item" || name == "entry" {
                    break;
                }
                path.push(name);
            }
            Ok(Event::End(_)) => {
                path.pop();
            }
            Ok(Event::Text(text)) => {
                let value = String::from_utf8_lossy(text.as_ref()).trim().to_string();
                match path.last().map(String::as_str) {
                    Some("hour") if path.iter().any(|name| name == "skiphours") => {
                        if let Ok(hour) = value.parse::<u8>() {
                            let hour = if hour == 24 { 0 } else { hour };
                            if hour < 24 && !hints.skip_hours.contains(&hour) {
                                hints.skip_hours.push(hour);
                            }
                        }
                    }
                    Some("day") if path.iter().any(|name| name == "skipdays") => {
                        let day = match value.to_lowercase().as_str() {
                            "monday" => Some(0),
                            "tuesday" => Some(1),
                            "wednesday" => Some(2),
                            "thursday" => Some(3),
                            "friday" => Some(4),
                            "saturday" => Some(5),
                            "sunday" => Some(6),
                            _ => None,
                        };
                        if let Some(day) = day.filter(|day| !hints.skip_days.contains(day)) {
                            hints.skip_days.push(day);
                        }
                    }
                    Some("updateperiod") => {
                        period = match value.to_lowercase().as_str() {
                            "hourly" => Some(3600),
                            "daily" => Some(86_400),
                            "weekly" => Some(7 * 86_400),
                            "monthly" => Some(30 * 86_400),
                            "yearly" => Some(365 * 86_400),
                            _ => None,
                        };
                    }
                    Some("updatefrequency") => frequency = value.parse().ok(),
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buffer.clear();
    }
    hints.update_period_secs = period.map(|period| period / frequency.unwrap_or(1).max(1));
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_806_400; // 2025-12-04 00:00:00 UTC, a Thursday

    fn fresh() -> FetchState {
        FetchState::default()
    }

    #[test]
    fn a_lively_feed_is_checked_every_half_hour() {
        let next = after_fetch(
            fresh(),
            Outcome::Fetched { new_items: 3 },
            &ScheduleHints::default(),
            None,
            NOW,
        );
        assert_eq!(next.next_fetch_at, NOW + DEFAULT_INTERVAL);
        assert_eq!(next.unchanged_streak, 0);
    }

    #[test]
    fn a_quiet_feed_slows_down_to_once_a_day() {
        let hints = ScheduleHints::default();
        let mut state = fresh();
        for _ in 0..4 {
            state = after_fetch(state, Outcome::NotModified, &hints, None, NOW);
        }
        assert_eq!(state.next_fetch_at - NOW, 2 * DEFAULT_INTERVAL);
        for _ in 0..100 {
            state = after_fetch(state, Outcome::NotModified, &hints, None, NOW);
        }
        assert_eq!(state.next_fetch_at - NOW, MAX_INTERVAL);
        // One new item and it is lively again.
        state = after_fetch(state, Outcome::Fetched { new_items: 1 }, &hints, None, NOW);
        assert_eq!(state.next_fetch_at - NOW, DEFAULT_INTERVAL);
    }

    #[test]
    fn the_feeds_own_hints_are_respected_but_never_below_the_floor() {
        let hints = ScheduleHints {
            ttl_minutes: Some(120),
            ..Default::default()
        };
        assert_eq!(interval(0, &hints, None), 7200);
        let hints = ScheduleHints {
            ttl_minutes: Some(1),
            ..Default::default()
        };
        assert_eq!(interval(0, &hints, None), DEFAULT_INTERVAL);
        assert_eq!(
            interval(0, &ScheduleHints::default(), Some(5)),
            MIN_INTERVAL
        );
        assert_eq!(interval(0, &ScheduleHints::default(), Some(240)), 4 * 3600);
    }

    #[test]
    fn errors_back_off_exponentially_to_a_day() {
        let hints = ScheduleHints::default();
        let mut state = fresh();
        let mut waits = Vec::new();
        for _ in 0..12 {
            state = after_fetch(state, Outcome::Failed, &hints, None, NOW);
            waits.push(state.next_fetch_at - NOW);
        }
        assert_eq!(&waits[..4], &[300, 600, 1200, 2400]);
        assert_eq!(*waits.last().unwrap(), MAX_INTERVAL);
        state = after_fetch(state, Outcome::NotModified, &hints, None, NOW);
        assert_eq!(state.error_count, 0, "a success clears the error count");
    }

    #[test]
    fn gone_is_final_and_retry_after_is_honoured() {
        let hints = ScheduleHints::default();
        let gone = after_fetch(fresh(), Outcome::Gone, &hints, None, NOW);
        assert!(gone.dead);
        assert_eq!(gone.next_fetch_at, i64::MAX);
        let throttled = after_fetch(
            fresh(),
            Outcome::Throttled {
                retry_after: Some(7200),
            },
            &hints,
            None,
            NOW,
        );
        assert_eq!(throttled.next_fetch_at, NOW + 7200);
        let tiny = after_fetch(
            fresh(),
            Outcome::Throttled {
                retry_after: Some(1),
            },
            &hints,
            None,
            NOW,
        );
        assert_eq!(tiny.next_fetch_at, NOW + MIN_INTERVAL);
    }

    #[test]
    fn skip_hours_and_days_push_the_next_fetch_later() {
        // 00:30 would be next; hours 0–5 are skipped, so 06:00.
        let hints = ScheduleHints {
            skip_hours: vec![0, 1, 2, 3, 4, 5],
            ..Default::default()
        };
        let next = after_fetch(
            fresh(),
            Outcome::Fetched { new_items: 1 },
            &hints,
            None,
            NOW,
        );
        assert_eq!(next.next_fetch_at, NOW + 6 * 3600);
        // Thursday skipped: Friday 00:00.
        let hints = ScheduleHints {
            skip_days: vec![3],
            ..Default::default()
        };
        let next = after_fetch(
            fresh(),
            Outcome::Fetched { new_items: 1 },
            &hints,
            None,
            NOW,
        );
        assert_eq!(next.next_fetch_at, NOW + 86_400);
    }

    #[test]
    fn hints_are_read_from_the_channel_header() {
        let xml = br#"<rss version="2.0" xmlns:sy="http://purl.org/rss/1.0/modules/syndication/"><channel>
<title>t</title><sy:updatePeriod>daily</sy:updatePeriod><sy:updateFrequency>4</sy:updateFrequency>
<skipHours><hour>1</hour><hour>24</hour></skipHours><skipDays><day>Sunday</day></skipDays>
<item><title>x</title></item></channel></rss>"#;
        let hints = hints_from_xml(xml, Some(30));
        assert_eq!(hints.ttl_minutes, Some(30));
        assert_eq!(hints.skip_hours, vec![1, 0]);
        assert_eq!(hints.skip_days, vec![6]);
        assert_eq!(hints.update_period_secs, Some(21_600));
    }
}
