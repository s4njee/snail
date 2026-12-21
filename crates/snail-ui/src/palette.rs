//! Pure command-palette matching and natural-language date parsing.

use chrono::Weekday;

use crate::calendar::CivilDate;
use crate::commands::{CommandId, commands};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedTarget {
    pub id: i64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteTarget {
    Command(CommandId),
    Mailbox(i64),
    Calendar(i64),
    Date(CivilDate),
    /// A month of mail (E21.8): year and 1-based month.
    Month(i32, u32),
    /// A feed or a folder of feeds (backlog-rss R6.4).
    Feed(i64),
    FeedFolder(i64),
    /// Search mail or articles for what was typed (R6.1).
    SearchMail(String),
    SearchFeeds(String),
    /// An event found by title (backlog-calendar C2.2): its id and the occurrence to open.
    Event(i64, i64),
    Reminder(i64),
    SearchReminders(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteCandidate {
    pub target: PaletteTarget,
    pub title: String,
    pub detail: &'static str,
    score: u8,
}

pub fn candidates(
    query: &str,
    mailboxes: &[NamedTarget],
    calendars: &[NamedTarget],
    today: CivilDate,
) -> Vec<PaletteCandidate> {
    candidates_with_feeds(query, mailboxes, calendars, None, today)
}

/// Feeds and their folders, offered when the Feeds workspace is shown (backlog-rss R6.4).
#[derive(Clone, Copy, Debug)]
pub struct FeedTargets<'a> {
    pub feeds: &'a [NamedTarget],
    pub folders: &'a [NamedTarget],
}

/// The palette's matches. Typing anything also offers to search for it: in mail, and in
/// articles when there are feeds; those two always come last.
pub fn candidates_with_feeds(
    query: &str,
    mailboxes: &[NamedTarget],
    calendars: &[NamedTarget],
    feeds: Option<FeedTargets<'_>>,
    today: CivilDate,
) -> Vec<PaletteCandidate> {
    let typed = query.trim().to_string();
    let query = typed.to_ascii_lowercase();
    let mut matches = Vec::new();

    for command in commands() {
        if let Some(score) = match_score(&query, command.title, command.name) {
            matches.push(PaletteCandidate {
                target: PaletteTarget::Command(command.id),
                title: command.title.into(),
                detail: "Command",
                score,
            });
        }
    }
    for mailbox in mailboxes {
        if let Some(score) = match_score(&query, &mailbox.title, "mailbox") {
            matches.push(PaletteCandidate {
                target: PaletteTarget::Mailbox(mailbox.id),
                title: mailbox.title.clone(),
                detail: "Mailbox",
                score: score.saturating_add(1),
            });
        }
    }
    for calendar in calendars {
        if let Some(score) = match_score(&query, &calendar.title, "calendar") {
            matches.push(PaletteCandidate {
                target: PaletteTarget::Calendar(calendar.id),
                title: calendar.title.clone(),
                detail: "Calendar",
                score: score.saturating_add(1),
            });
        }
    }
    if let Some(targets) = feeds {
        for feed in targets.feeds {
            if let Some(score) = match_score(&query, &feed.title, "feed") {
                matches.push(PaletteCandidate {
                    target: PaletteTarget::Feed(feed.id),
                    title: feed.title.clone(),
                    detail: "Feed",
                    score: score.saturating_add(1),
                });
            }
        }
        for folder in targets.folders {
            if let Some(score) = match_score(&query, &folder.title, "feed folder") {
                matches.push(PaletteCandidate {
                    target: PaletteTarget::FeedFolder(folder.id),
                    title: folder.title.clone(),
                    detail: "Feed folder",
                    score: score.saturating_add(1),
                });
            }
        }
    }
    if !query.is_empty()
        && let Some(date) = parse_natural_date(&query, today)
    {
        matches.push(PaletteCandidate {
            target: PaletteTarget::Date(date),
            title: format!(
                "Go to {}, {} {}",
                weekday_name(date.weekday()),
                month_name(date.month),
                date.day
            ),
            detail: "Date",
            score: 0,
        });
    }

    matches.sort_by(|left, right| {
        left.score
            .cmp(&right.score)
            .then_with(|| left.title.cmp(&right.title))
    });
    matches.truncate(12);
    if !typed.is_empty() {
        matches.push(PaletteCandidate {
            target: PaletteTarget::SearchMail(typed.clone()),
            title: format!("Search mail for “{typed}”"),
            detail: "Search",
            score: u8::MAX,
        });
        if feeds.is_some() {
            matches.push(PaletteCandidate {
                target: PaletteTarget::SearchFeeds(typed.clone()),
                title: format!("Search articles for “{typed}”"),
                detail: "Search",
                score: u8::MAX,
            });
        }
    }
    matches
}

pub(crate) fn match_score(query: &str, title: &str, alternate: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(4);
    }
    let title = title.to_lowercase();
    let alternate = alternate.to_lowercase();
    if title == query || alternate == query {
        Some(0)
    } else if title.starts_with(query) || alternate.starts_with(query) {
        Some(1)
    } else if title.split_whitespace().any(|word| word.starts_with(query)) {
        Some(2)
    } else if title.contains(query) || alternate.contains(query) {
        Some(3)
    } else if query
        .split_whitespace()
        .all(|term| title.contains(term) || alternate.contains(term))
    {
        Some(4)
    } else {
        None
    }
}

/// An event the palette found by title (backlog-calendar C2.2). The shell places these after
/// the commands and destinations and before "Search mail for…".
pub fn event_candidate(title: String, event_id: i64, occurrence_start: i64) -> PaletteCandidate {
    PaletteCandidate {
        target: PaletteTarget::Event(event_id, occurrence_start),
        title,
        detail: "Event",
        score: 5,
    }
}

pub fn reminder_candidate(title: String, id: i64) -> PaletteCandidate {
    PaletteCandidate {
        target: PaletteTarget::Reminder(id),
        title,
        detail: "Reminder",
        score: 5,
    }
}

pub fn reminder_search_candidate(query: &str) -> PaletteCandidate {
    PaletteCandidate {
        target: PaletteTarget::SearchReminders(query.into()),
        title: format!("Search reminders for “{query}”"),
        detail: "Search",
        score: 6,
    }
}

/// "Mail from March 2021" when the query names a month (E21.8, experimental). The shell adds it
/// only while browsing by month is switched on.
pub fn month_candidate(query: &str, today: CivilDate) -> Option<PaletteCandidate> {
    let (year, month) = parse_month(query, today)?;
    Some(PaletteCandidate {
        target: PaletteTarget::Month(year, month),
        title: format!("Mail from {} {year}", month_name(month)),
        detail: "Month",
        score: 0,
    })
}

/// A month from what people type (E21.8): "mar 2021", "March 2021", "2021-03", "2021/03",
/// "03/2021", "this month", "last month", or "last march" (the most recent March before this
/// month). A bare month name means its most recent occurrence, this one included.
pub fn parse_month(input: &str, today: CivilDate) -> Option<(i32, u32)> {
    let input = input.trim().to_ascii_lowercase();
    let input = input
        .strip_prefix("go to ")
        .or_else(|| input.strip_prefix("mail from "))
        .unwrap_or(&input)
        .trim();
    let back = |months: i32| {
        let index = today.year * 12 + today.month as i32 - 1 - months;
        (index.div_euclid(12), index.rem_euclid(12) as u32 + 1)
    };
    match input {
        "this month" => return Some((today.year, today.month)),
        "last month" => return Some(back(1)),
        _ => {}
    }
    for separator in ['-', '/'] {
        if let Some((left, right)) = input.split_once(separator) {
            let (left, right) = (left.trim(), right.trim());
            if let (Ok(a), Ok(b)) = (left.parse::<i32>(), right.parse::<i32>()) {
                // 2021-03 or 03/2021.
                let (year, month) = if left.len() == 4 { (a, b) } else { (b, a) };
                if (1..=12).contains(&month) && (1000..=9999).contains(&year) {
                    return Some((year, month as u32));
                }
            }
        }
    }
    let words: Vec<&str> = input.split_whitespace().collect();
    match words.as_slice() {
        ["last", name] => {
            let month = month(name)?;
            // The most recent such month strictly before this one.
            let year = if month < today.month {
                today.year
            } else {
                today.year - 1
            };
            Some((year, month))
        }
        [name, year] => {
            let month = month(name)?;
            let year: i32 = year.parse().ok()?;
            (1000..=9999).contains(&year).then_some((year, month))
        }
        [name] => {
            let month = month(name)?;
            let year = if month <= today.month {
                today.year
            } else {
                today.year - 1
            };
            Some((year, month))
        }
        _ => None,
    }
}

pub fn parse_natural_date(input: &str, today: CivilDate) -> Option<CivilDate> {
    let input = input.trim().to_ascii_lowercase();
    match input.as_str() {
        "today" => return Some(today),
        "tomorrow" => return Some(today.add_days(1)),
        "yesterday" => return Some(today.add_days(-1)),
        _ => {}
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(&input, "%Y-%m-%d") {
        return Some(CivilDate::from_naive(date));
    }

    let words: Vec<_> = input.split_whitespace().collect();
    if words.len() == 2 && words[0] == "next" {
        return weekday(words[1]).map(|target| next_weekday(today, target));
    }
    if words.len() == 1
        && let Some(target) = weekday(words[0])
    {
        return Some(next_weekday(today.add_days(-1), target));
    }

    if (2..=3).contains(&words.len()) {
        let month = month(words[0])?;
        let day: u32 = words[1].trim_end_matches(',').parse().ok()?;
        let explicit_year = words.get(2).and_then(|year| year.parse::<i32>().ok());
        let mut year = explicit_year.unwrap_or(today.year);
        let mut date = CivilDate::new(year, month, day)?;
        if explicit_year.is_none() && date < today {
            year += 1;
            date = CivilDate::new(year, month, day)?;
        }
        return Some(date);
    }
    None
}

fn next_weekday(today: CivilDate, target: Weekday) -> CivilDate {
    let current = today.weekday().num_days_from_monday() as i64;
    let target = target.num_days_from_monday() as i64;
    let distance = (target - current).rem_euclid(7);
    today.add_days(if distance == 0 { 7 } else { distance })
}

fn weekday(input: &str) -> Option<Weekday> {
    match input.trim_end_matches(',') {
        "mon" | "monday" => Some(Weekday::Mon),
        "tue" | "tues" | "tuesday" => Some(Weekday::Tue),
        "wed" | "wednesday" => Some(Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" => Some(Weekday::Thu),
        "fri" | "friday" => Some(Weekday::Fri),
        "sat" | "saturday" => Some(Weekday::Sat),
        "sun" | "sunday" => Some(Weekday::Sun),
        _ => None,
    }
}

fn month(input: &str) -> Option<u32> {
    match input.trim_end_matches(',') {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

fn month_name(month: u32) -> &'static str {
    [
        "",
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ][month as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> CivilDate {
        CivilDate::new(2026, 9, 21).unwrap()
    }

    #[test]
    fn parses_relative_weekday_month_and_iso_dates() {
        assert_eq!(
            parse_natural_date("next tuesday", today()),
            CivilDate::new(2026, 9, 22)
        );
        assert_eq!(
            parse_natural_date("aug 17", today()),
            CivilDate::new(2027, 8, 17)
        );
        assert_eq!(
            parse_natural_date("Aug 17 2026", today()),
            CivilDate::new(2026, 8, 17)
        );
        assert_eq!(
            parse_natural_date("2026-12-05", today()),
            CivilDate::new(2026, 12, 5)
        );
        assert_eq!(
            parse_natural_date("tomorrow", today()),
            CivilDate::new(2026, 9, 22)
        );
    }

    #[test]
    fn palette_combines_all_target_kinds() {
        let matches = candidates(
            "work",
            &[NamedTarget {
                id: 1,
                title: "Work mail".into(),
            }],
            &[NamedTarget {
                id: 2,
                title: "Work calendar".into(),
            }],
            today(),
        );
        assert!(
            matches
                .iter()
                .any(|item| matches!(item.target, PaletteTarget::Mailbox(1)))
        );
        assert!(
            matches
                .iter()
                .any(|item| matches!(item.target, PaletteTarget::Calendar(2)))
        );
        assert!(
            candidates("next tuesday", &[], &[], today())
                .iter()
                .any(|item| matches!(item.target, PaletteTarget::Date(_)))
        );
    }

    #[test]
    fn feeds_and_their_folders_are_palette_targets_and_searches_come_last() {
        let feeds = [NamedTarget {
            id: 7,
            title: "BBC World".into(),
        }];
        let folders = [NamedTarget {
            id: 3,
            title: "News".into(),
        }];
        let targets = Some(FeedTargets {
            feeds: &feeds,
            folders: &folders,
        });
        let matches = candidates_with_feeds("bbc", &[], &[], targets, today());
        assert!(matches!(matches[0].target, PaletteTarget::Feed(7)));
        assert!(matches!(
            matches.last().unwrap().target,
            PaletteTarget::SearchFeeds(ref text) if text == "bbc"
        ));
        let all_feeds = candidates_with_feeds("feed", &[], &[], targets, today());
        assert!(
            all_feeds
                .iter()
                .any(|item| matches!(item.target, PaletteTarget::Feed(7)))
        );
        assert!(
            candidates_with_feeds("news", &[], &[], targets, today())
                .iter()
                .any(|item| matches!(item.target, PaletteTarget::FeedFolder(3)))
        );
        assert!(
            !candidates("bbc", &[], &[], today())
                .iter()
                .any(|item| matches!(item.target, PaletteTarget::SearchFeeds(_))),
            "no article search without Feeds"
        );
    }

    #[test]
    fn months_parse_from_what_people_type() {
        let today = CivilDate::new(2026, 12, 3).unwrap();
        assert_eq!(parse_month("mar 2021", today), Some((2021, 3)));
        assert_eq!(parse_month("March 2021", today), Some((2021, 3)));
        assert_eq!(parse_month("2021-03", today), Some((2021, 3)));
        assert_eq!(parse_month("2021/3", today), Some((2021, 3)));
        assert_eq!(parse_month("03/2021", today), Some((2021, 3)));
        assert_eq!(parse_month("last march", today), Some((2026, 3)));
        assert_eq!(parse_month("last december", today), Some((2025, 12)));
        assert_eq!(parse_month("this month", today), Some((2026, 12)));
        assert_eq!(parse_month("last month", today), Some((2026, 11)));
        assert_eq!(parse_month("go to sep 2019", today), Some((2019, 9)));
        assert_eq!(parse_month("february", today), Some((2026, 2)));
        let january = CivilDate::new(2027, 1, 10).unwrap();
        assert_eq!(parse_month("last month", january), Some((2026, 12)));
        assert_eq!(parse_month("march", january), Some((2026, 3)));
        assert_eq!(parse_month("2021-13", today), None);
        assert_eq!(parse_month("tomorrow", today), None);
        assert_eq!(parse_month("mar 21", today), None);
        let candidate = month_candidate("mar 2021", today).unwrap();
        assert_eq!(candidate.title, "Mail from March 2021");
        assert_eq!(candidate.target, PaletteTarget::Month(2021, 3));
    }
}
