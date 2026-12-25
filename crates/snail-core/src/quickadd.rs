//! Quick add (backlog-calendar C3.3, C2.3): plain English to a reminder or an event.
//!
//! "Expense report tomorrow 4pm #Work p2 @admin for 30m" is a reminder titled "Expense report",
//! due tomorrow at 16:00, in the Work project, priority 2, labelled admin, taking 30 minutes.
//! Every recognised part comes back as a [`Span`] so the field can highlight it as it is typed,
//! and the caller passes back the ranges the user turned into plain text (`Backspace` on a
//! highlighted part), which the parser then leaves alone.
//!
//! What it understands:
//! - **Dates:** today, tomorrow (tmr, tmrw), weekdays (the next one after today), next fri,
//!   this fri, next week, this weekend, next weekend, next month, in 3 days / 2 weeks / a month,
//!   dec 25, 25 dec, 25th of december, the 1st, 25/12 (day first; 12/25 works too), 25/12/2027,
//!   2026-12-25. "on" or "starting" may come first.
//! - **Times:** 9am, 9:30 pm, 15:00, noon, midnight, at 9 (1 to 6 mean the afternoon).
//! - **Durations:** for 30m, for 1h30m, for 1.5 hours, for 90 min, for an hour, for half an hour.
//! - **Deadline:** `{friday}` or `{dec 31}`, any date in braces.
//! - **Recurrence:** daily, weekly, monthly, yearly, every day, every weekday, every weekend,
//!   every 2 weeks on mon, thu, every mon and thu, every 1st, every last day, every last fri,
//!   every 3 months on the 15th, every year, every dec 25, every other week, every other tue,
//!   then "until <date>" or "5 times". `every!` counts from completion.
//! - **Project, labels, priority:** `#Work`, `@admin` (any number), `p1` to `p4`.
//! - **Events only:** "at Dishoom" (not a time) is the location, to the end or the next part.

use std::ops::Range;

use chrono::{Datelike, Days, Months, NaiveDate, Weekday};

use crate::reminders::{Due, Repeat, first_due_date};

/// What is being made: events read "at <place>" as the location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Reminder,
    Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Date,
    Time,
    Duration,
    Deadline,
    Repeat,
    Project,
    Label,
    Priority,
    Location,
}

/// A recognised part, by byte range in the typed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub part: Part,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuickAdd {
    /// What is left once the recognised parts are taken out.
    pub title: String,
    pub date: Option<NaiveDate>,
    /// Minutes after midnight.
    pub minute: Option<u16>,
    pub duration_minutes: Option<u32>,
    pub deadline: Option<NaiveDate>,
    pub repeat: Option<Repeat>,
    /// As typed, without the `#`; the caller matches it to a project.
    pub project: Option<String>,
    pub labels: Vec<String>,
    /// 1 (most urgent) to 4 (none).
    pub priority: Option<u8>,
    pub location: Option<String>,
    pub spans: Vec<Span>,
}

impl QuickAdd {
    pub fn due(&self) -> Option<Due> {
        let date = self.date?;
        Some(Due {
            date,
            minute: self.minute,
            tz: None,
        })
    }
}

/// Parse `text` typed on `today`. `literal` holds byte ranges the user asked to keep as text.
pub fn parse(text: &str, today: NaiveDate, mode: Mode, literal: &[Range<usize>]) -> QuickAdd {
    let mut parser = Parser::new(text, today, literal);
    parser.run(mode);
    parser.out
}

/// The `#project` or `@label` being typed at `cursor`, for suggestions: its part, its range and
/// what follows the sigil so far.
pub fn tag_at(text: &str, cursor: usize) -> Option<(Part, Range<usize>, &str)> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let start = text[..cursor].rfind(char::is_whitespace).map_or(0, |at| {
        at + text[at..].chars().next().map_or(1, char::len_utf8)
    });
    let end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |at| cursor + at);
    let word = &text[start..end];
    let part = match word.chars().next()? {
        '#' => Part::Project,
        '@' => Part::Label,
        _ => return None,
    };
    let typed = cursor.checked_sub(start + 1)?;
    Some((part, start..end, &word[1..1 + typed]))
}

/// A repeat in the words quick add reads back, for the editor's Repeat field: "every 2 weeks on
/// mon, thu", "every! 3 days", "every last fri until 2027-06-30". `None` for rules quick add
/// cannot make (an imported RRULE), which the editor shows as they are.
pub fn describe_repeat(repeat: &Repeat) -> Option<String> {
    let mut parts = std::collections::HashMap::new();
    for part in repeat.rrule.split(';') {
        let (key, value) = part.split_once('=')?;
        parts.insert(key.to_ascii_uppercase(), value.to_ascii_uppercase());
    }
    let interval: u32 = match parts.remove("INTERVAL") {
        Some(value) => value.parse().ok()?,
        None => 1,
    };
    let every = |unit: &str| match interval {
        1 => format!("every {unit}"),
        n => format!("every {n} {unit}s"),
    };
    let day_names = |list: &str| -> Option<Vec<&'static str>> {
        list.split(',')
            .map(|code| {
                Some(match code {
                    "MO" => "mon",
                    "TU" => "tue",
                    "WE" => "wed",
                    "TH" => "thu",
                    "FR" => "fri",
                    "SA" => "sat",
                    "SU" => "sun",
                    _ => return None,
                })
            })
            .collect()
    };
    let by_day = parts.remove("BYDAY");
    let by_month_day = parts.remove("BYMONTHDAY");
    let by_month = parts.remove("BYMONTH");
    let mut text = match parts.remove("FREQ")?.as_str() {
        "DAILY" if by_day.is_none() && by_month_day.is_none() => every("day"),
        "WEEKLY" if by_month_day.is_none() => match by_day.as_deref() {
            None => every("week"),
            Some("MO,TU,WE,TH,FR") if interval == 1 => "every weekday".into(),
            Some("SA,SU") if interval == 1 => "every weekend".into(),
            Some(list) => {
                let names = day_names(list)?.join(", ");
                match interval {
                    1 => format!("every {names}"),
                    n => format!("every {n} weeks on {names}"),
                }
            }
        },
        "MONTHLY" => {
            let on = match (by_month_day.as_deref(), by_day.as_deref()) {
                (None, None) => None,
                (Some("-1"), None) => Some("last day".to_string()),
                (Some(day), None) => Some(ordinal_text(day.parse().ok()?)),
                (None, Some(code)) if code.len() > 2 => {
                    let (nth, day) = code.split_at(code.len() - 2);
                    let nth = match nth {
                        "1" | "+1" => "first",
                        "2" | "+2" => "second",
                        "3" | "+3" => "third",
                        "4" | "+4" => "fourth",
                        "-1" => "last",
                        _ => return None,
                    };
                    Some(format!("{nth} {}", day_names(day)?[0]))
                }
                _ => return None,
            };
            match (on, interval) {
                (None, _) => every("month"),
                (Some(on), 1) => format!("every {on}"),
                (Some(on), n) => format!("every {n} months on the {on}"),
            }
        }
        "YEARLY" if by_day.is_none() => match (by_month.as_deref(), by_month_day.as_deref()) {
            (None, None) => every("year"),
            (Some(month), Some(day)) if interval == 1 => {
                let month: u32 = month.parse().ok()?;
                let date = NaiveDate::from_ymd_opt(2028, month, day.parse().ok()?)?;
                format!("every {}", date.format("%b %-d").to_string().to_lowercase())
            }
            _ => return None,
        },
        _ => return None,
    };
    if let Some(until) = parts.remove("UNTIL") {
        let date = NaiveDate::parse_from_str(until.get(..8)?, "%Y%m%d").ok()?;
        text.push_str(&format!(" until {}", date.format("%Y-%m-%d")));
    } else if let Some(count) = parts.remove("COUNT") {
        text.push_str(&format!(" {} times", count.parse::<u32>().ok()?));
    }
    parts.remove("WKST");
    if !parts.is_empty() {
        return None;
    }
    if repeat.from_completion {
        text = text.replacen("every", "every!", 1);
    }
    Some(text)
}

/// 1 → "1st", 22 → "22nd", 13 → "13th".
fn ordinal_text(day: u32) -> String {
    let suffix = match (day % 10, day % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{day}{suffix}")
}

struct Word<'a> {
    range: Range<usize>,
    raw: &'a str,
    /// Lowercase, without trailing commas, semicolons or full stops.
    text: String,
}

enum Found {
    Project(String),
    Label(String),
    Priority(u8),
    Deadline(NaiveDate),
    Repeat(Repeat, Option<NaiveDate>),
    Duration(u32),
    Date(NaiveDate),
    Time(u16),
}

struct Parser<'a> {
    source: &'a str,
    words: Vec<Word<'a>>,
    used: Vec<bool>,
    literal: &'a [Range<usize>],
    today: NaiveDate,
    out: QuickAdd,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str, today: NaiveDate, literal: &'a [Range<usize>]) -> Self {
        let mut words = Vec::new();
        let mut start = None;
        for (at, ch) in source.char_indices().chain([(source.len(), ' ')]) {
            match (ch.is_whitespace(), start) {
                (false, None) => start = Some(at),
                (true, Some(from)) => {
                    let raw = &source[from..at];
                    words.push(Word {
                        range: from..at,
                        raw,
                        text: raw.trim_end_matches([',', ';', '.']).to_lowercase(),
                    });
                    start = None;
                }
                _ => {}
            }
        }
        let used = vec![false; words.len()];
        Self {
            source,
            words,
            used,
            literal,
            today,
            out: QuickAdd::default(),
        }
    }

    fn w(&self, index: usize) -> Option<&str> {
        self.words.get(index).map(|word| word.text.as_str())
    }

    /// Whether words `index..index + len` are still text the parser may take.
    fn free(&self, index: usize, len: usize) -> bool {
        if len == 0 || index + len > self.words.len() {
            return false;
        }
        if self.used[index..index + len].iter().any(|used| *used) {
            return false;
        }
        let range = self.words[index].range.start..self.words[index + len - 1].range.end;
        !self
            .literal
            .iter()
            .any(|kept| kept.start < range.end && range.start < kept.end)
    }

    fn run(&mut self, mode: Mode) {
        let mut index = 0;
        while index < self.words.len() {
            index += self.take_at(index).unwrap_or(1);
        }
        if mode == Mode::Event {
            self.location();
        }
        if self.out.date.is_none() {
            if let Some(repeat) = &self.out.repeat {
                self.out.date = first_due_date(&repeat.rrule, self.today).ok().flatten();
            } else if self.out.minute.is_some() {
                self.out.date = Some(self.today);
            }
        }
        let title: Vec<&str> = self
            .words
            .iter()
            .zip(&self.used)
            .filter(|(_, used)| !**used)
            .map(|(word, _)| word.raw)
            .collect();
        self.out.title = title
            .join(" ")
            .trim_end_matches([',', ';', ' '])
            .to_string();
        self.out.spans.sort_by_key(|span| span.range.start);
    }

    /// Try every kind of part at `index`; on a match, record it and return the words it took.
    fn take_at(&mut self, index: usize) -> Option<usize> {
        let matchers: [fn(&Self, usize) -> Option<(usize, Found)>; 6] = [
            Self::tag_at,
            Self::deadline_at,
            Self::repeat_at,
            Self::duration_at,
            Self::date_at,
            Self::time_at,
        ];
        for matcher in matchers {
            let Some((len, found)) = matcher(self, index) else {
                continue;
            };
            if !self.free(index, len) {
                continue;
            }
            let range = self.words[index].range.start..self.words[index + len - 1].range.end;
            if !self.apply(found, range) {
                continue;
            }
            for used in &mut self.used[index..index + len] {
                *used = true;
            }
            return Some(len);
        }
        None
    }

    /// Record a part unless one of its kind is already set (the first one typed wins).
    fn apply(&mut self, found: Found, range: Range<usize>) -> bool {
        let out = &mut self.out;
        let part = match found {
            Found::Project(name) if out.project.is_none() => {
                out.project = Some(name);
                Part::Project
            }
            Found::Label(name) => {
                if !out
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case(&name))
                {
                    out.labels.push(name);
                }
                Part::Label
            }
            Found::Priority(level) if out.priority.is_none() => {
                out.priority = Some(level);
                Part::Priority
            }
            Found::Deadline(date) if out.deadline.is_none() => {
                out.deadline = Some(date);
                Part::Deadline
            }
            Found::Repeat(repeat, date) if out.repeat.is_none() => {
                out.repeat = Some(repeat);
                if out.date.is_none() {
                    out.date = date;
                }
                Part::Repeat
            }
            Found::Duration(minutes) if out.duration_minutes.is_none() => {
                out.duration_minutes = Some(minutes);
                Part::Duration
            }
            Found::Date(date) if out.date.is_none() => {
                out.date = Some(date);
                Part::Date
            }
            Found::Time(minute) if out.minute.is_none() => {
                out.minute = Some(minute);
                Part::Time
            }
            _ => return false,
        };
        out.spans.push(Span { range, part });
        true
    }

    // ---- Matchers. Each returns how many words it would take and what it found. ----

    fn tag_at(&self, index: usize) -> Option<(usize, Found)> {
        let word = &self.words[index];
        let raw = word.raw.trim_end_matches([',', ';', '.']);
        let mut chars = raw.chars();
        let found = match (chars.next()?, chars.next()) {
            ('#', Some(first)) if first.is_alphabetic() => Found::Project(raw[1..].to_string()),
            ('@', Some(first)) if first.is_alphanumeric() => Found::Label(raw[1..].to_string()),
            ('p' | 'P', Some(level @ '1'..='4')) if raw.len() == 2 => {
                Found::Priority(level as u8 - b'0')
            }
            _ => return None,
        };
        Some((1, found))
    }

    fn deadline_at(&self, index: usize) -> Option<(usize, Found)> {
        if !self.words[index].raw.starts_with('{') {
            return None;
        }
        let last = (index..self.words.len()).find(|at| self.words[*at].raw.ends_with('}'))?;
        let inner = &self.source[self.words[index].range.start + 1..self.words[last].range.end - 1];
        let sub = Parser::new(inner, self.today, &[]);
        let (len, date) = sub
            .date_core(0, true)
            .and_then(|(len, found)| match found {
                Found::Date(date) => Some((len, date)),
                _ => None,
            })?;
        (len == sub.words.len()).then_some(())?;
        Some((last - index + 1, Found::Deadline(date)))
    }

    fn repeat_at(&self, index: usize) -> Option<(usize, Found)> {
        let first = self.w(index)?;
        let simple = match first {
            "daily" => Some("FREQ=DAILY"),
            "weekly" => Some("FREQ=WEEKLY"),
            "monthly" => Some("FREQ=MONTHLY"),
            "yearly" | "annually" => Some("FREQ=YEARLY"),
            _ => None,
        };
        let from_completion = first == "every!";
        let (mut next, mut rule, date) = match simple {
            Some(rule) => (index + 1, rule.to_string(), None),
            None if first == "every" || from_completion => {
                let (len, rule, date) = self.repeat_body(index + 1)?;
                (index + 1 + len, rule, date)
            }
            None => return None,
        };
        // An end: "until <date>" or "<n> times".
        if self.w(next) == Some("until")
            && let Some((len, Found::Date(until))) = self.date_core(next + 1, true)
        {
            rule.push_str(&format!(";UNTIL={}", until.format("%Y%m%d")));
            next += 1 + len;
        } else if let (Some(count), Some("times")) = (
            self.w(next).and_then(|word| word.parse::<u32>().ok()),
            self.w(next + 1),
        ) && count > 0
        {
            rule.push_str(&format!(";COUNT={count}"));
            next += 2;
        }
        Some((
            next - index,
            Found::Repeat(
                Repeat {
                    rrule: rule,
                    from_completion,
                },
                date,
            ),
        ))
    }

    /// What follows "every": the words taken, the RRULE, and a start date when the rule names
    /// one ("every dec 25").
    fn repeat_body(&self, index: usize) -> Option<(usize, String, Option<NaiveDate>)> {
        let word = self.w(index)?;
        // every <n> / every other <unit> [on ...]
        let (interval, at) = match word {
            "other" => (Some(2), index + 1),
            _ => match word.parse::<u32>() {
                Ok(n) if n > 0 => (Some(n), index + 1),
                _ => (None, index),
            },
        };
        let unit = self.w(at);
        let freq = match unit {
            Some("day" | "days") => Some("DAILY"),
            Some("week" | "weeks") => Some("WEEKLY"),
            Some("month" | "months") => Some("MONTHLY"),
            Some("year" | "years") => Some("YEARLY"),
            _ => None,
        };
        if let Some(freq) = freq {
            let mut rule = format!("FREQ={freq}");
            if let Some(n) = interval.filter(|n| *n > 1) {
                rule.push_str(&format!(";INTERVAL={n}"));
            }
            let mut end = at + 1;
            if self.w(end) == Some("on") {
                let by = match freq {
                    "WEEKLY" => self
                        .weekday_list(end + 1)
                        .map(|(len, days)| (len, format!(";BYDAY={days}"))),
                    "MONTHLY" => self.month_on(end + 1),
                    _ => None,
                };
                if let Some((len, by)) = by {
                    rule.push_str(&by);
                    end += 1 + len;
                }
            }
            return Some((end - index, rule, None));
        }
        // "every other tuesday"
        if word == "other"
            && let Some((len, days)) = self.weekday_list(at)
        {
            return Some((
                1 + len,
                format!("FREQ=WEEKLY;INTERVAL=2;BYDAY={days}"),
                None,
            ));
        }
        // every dec 25 / every 25 dec
        if let Some((len, month, day)) = self.month_and_day(index) {
            let date = self.next_month_day(month, day);
            return Some((
                len,
                format!("FREQ=YEARLY;BYMONTH={month};BYMONTHDAY={day}"),
                date,
            ));
        }
        if interval.is_some() {
            return None;
        }
        match word {
            "weekday" | "weekdays" | "workday" | "workdays" => {
                return Some((1, "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR".into(), None));
            }
            "weekend" | "weekends" => return Some((1, "FREQ=WEEKLY;BYDAY=SA,SU".into(), None)),
            _ => {}
        }
        if let Some((len, days)) = self.weekday_list(index) {
            return Some((len, format!("FREQ=WEEKLY;BYDAY={days}"), None));
        }
        if let Some((len, by)) = self.month_on(index) {
            return Some((len, format!("FREQ=MONTHLY{by}"), None));
        }
        None
    }

    /// "mon, thu" or "mon and thu": the words taken and the BYDAY list.
    fn weekday_list(&self, index: usize) -> Option<(usize, String)> {
        let mut days = vec![weekday(self.w(index)?)?];
        let mut at = index + 1;
        loop {
            let joined = matches!(self.w(at), Some("and" | "&"));
            let next = if joined { at + 1 } else { at };
            match self.w(next).and_then(weekday) {
                Some(day) => {
                    if !days.contains(&day) {
                        days.push(day);
                    }
                    at = next + 1;
                }
                None => break,
            }
        }
        days.sort_by_key(Weekday::num_days_from_monday);
        let list: Vec<&str> = days.into_iter().map(rrule_day).collect();
        Some((at - index, list.join(",")))
    }

    /// A day of the month for a monthly rule: "the 15th", "1st", "the last day", "last fri",
    /// "the first monday". The words taken and the BY part.
    fn month_on(&self, index: usize) -> Option<(usize, String)> {
        let (the, at) = match self.w(index)? {
            "the" => (1, index + 1),
            _ => (0, index),
        };
        let word = self.w(at)?;
        if let Some(day) = ordinal(word).filter(|day| (1..=31).contains(day)) {
            return Some((the + 1, format!(";BYMONTHDAY={day}")));
        }
        let nth = match word {
            "first" | "1st" => 1,
            "second" | "2nd" => 2,
            "third" | "3rd" => 3,
            "fourth" | "4th" => 4,
            "last" => -1,
            _ => return None,
        };
        let next = self.w(at + 1)?;
        if nth == -1 && next == "day" {
            return Some((the + 2, ";BYMONTHDAY=-1".into()));
        }
        let day = weekday(next)?;
        Some((the + 2, format!(";BYDAY={nth}{}", rrule_day(day))))
    }

    fn duration_at(&self, index: usize) -> Option<(usize, Found)> {
        if self.w(index)? != "for" {
            return None;
        }
        let (len, minutes) = self.duration_core(index + 1)?;
        Some((1 + len, Found::Duration(minutes)))
    }

    fn duration_core(&self, index: usize) -> Option<(usize, u32)> {
        let word = self.w(index)?;
        match (word, self.w(index + 1), self.w(index + 2)) {
            ("an" | "a" | "one", Some("hour"), _) => return Some((2, 60)),
            ("half", Some("an" | "a"), Some("hour")) => return Some((3, 30)),
            _ => {}
        }
        if let Some(minutes) = compact_duration(word) {
            return Some((1, minutes));
        }
        // "30 minutes", "1.5 hours"
        let amount: f64 = word.parse().ok()?;
        let scale = unit_minutes(self.w(index + 1)?)?;
        let minutes = (amount * scale).round();
        (1.0..=MAX_MINUTES)
            .contains(&minutes)
            .then_some((2, minutes as u32))
    }

    fn date_at(&self, index: usize) -> Option<(usize, Found)> {
        match self.w(index)? {
            "on" | "starting" => {
                let (len, found) = self.date_core(index + 1, true)?;
                Some((1 + len, found))
            }
            _ => self.date_core(index, false),
        }
    }

    /// A date at `index`. Unless `prefixed` ("on sat", "until sun", in braces), "sat" and "sun"
    /// are words, not days: "the sat nav", "sun cream".
    fn date_core(&self, index: usize, prefixed: bool) -> Option<(usize, Found)> {
        let today = self.today;
        let word = self.w(index)?;
        let one = |date: NaiveDate| Some((1, Found::Date(date)));
        match word {
            "today" | "tod" => return one(today),
            "tomorrow" | "tmr" | "tmrw" => return one(today.succ_opt()?),
            _ => {}
        }
        if let Some(day) = weekday(word)
            && (prefixed || !matches!(word, "sat" | "sun"))
        {
            return one(upcoming(today, day));
        }
        if matches!(word, "next" | "this") {
            let next = word == "next";
            let then = self.w(index + 1)?;
            let date = if let Some(day) = weekday(then) {
                let date = upcoming(today, day);
                if next && week_start(date) == week_start(today) {
                    date + Days::new(7)
                } else {
                    date
                }
            } else {
                match (next, then) {
                    (true, "week") => week_start(today) + Days::new(7),
                    (false, "weekend") => {
                        if matches!(today.weekday(), Weekday::Sat | Weekday::Sun) {
                            today
                        } else {
                            upcoming(today, Weekday::Sat)
                        }
                    }
                    (true, "weekend") => week_start(today) + Days::new(12),
                    (true, "month") => (today.with_day(1)? + Months::new(1)).with_day(1)?,
                    _ => return None,
                }
            };
            return Some((2, Found::Date(date)));
        }
        if word == "in" {
            let count = match self.w(index + 1)? {
                "a" | "an" | "one" => 1,
                other => number_word(other).or_else(|| other.parse().ok())?,
            };
            let date = match self.w(index + 2)? {
                "day" | "days" => today.checked_add_days(Days::new(count.into()))?,
                "week" | "weeks" => today.checked_add_days(Days::new(7 * u64::from(count)))?,
                "month" | "months" => today.checked_add_months(Months::new(count))?,
                "year" | "years" => {
                    today.checked_add_months(Months::new(count.checked_mul(12)?))?
                }
                _ => return None,
            };
            return Some((3, Found::Date(date)));
        }
        // "24/7 support" means always, not 24 July, unless "on" says it is a date.
        if let Some(date) = (prefixed || word != "24/7")
            .then(|| numeric_date(word, today))
            .flatten()
        {
            return one(date);
        }
        if let Some((len, month, day)) = self.month_and_day(index) {
            // An explicit year may follow: "dec 25 2027".
            if let Some(year) = self.w(index + len).and_then(|word| {
                (word.len() == 4)
                    .then(|| word.parse::<i32>().ok())
                    .flatten()
            }) && let Some(date) = NaiveDate::from_ymd_opt(year, month, day)
            {
                return Some((len + 1, Found::Date(date)));
            }
            return Some((len, Found::Date(self.next_month_day(month, day)?)));
        }
        // "the 1st": the next date with that day of the month.
        if word == "the"
            && let Some(day) = self.w(index + 1).and_then(ordinal_suffixed)
        {
            let mut month = today.with_day(1)?;
            for _ in 0..13 {
                if let Some(date) = month.with_day(day)
                    && date >= today
                {
                    return Some((2, Found::Date(date)));
                }
                month = month + Months::new(1);
            }
        }
        None
    }

    /// "dec 25", "december 25th", "25 dec", "25th of december": words taken, month, day.
    fn month_and_day(&self, index: usize) -> Option<(usize, u32, u32)> {
        let word = self.w(index)?;
        if let Some(month) = month(word) {
            let day = self.w(index + 1).and_then(ordinal)?;
            return valid_month_day(month, day).then_some((2, month, day));
        }
        let skip_the = usize::from(word == "the");
        let day = ordinal(self.w(index + skip_the)?)?;
        let skip_of = usize::from(self.w(index + skip_the + 1) == Some("of"));
        let month = month(self.w(index + skip_the + 1 + skip_of)?)?;
        valid_month_day(month, day).then_some((skip_the + 2 + skip_of, month, day))
    }

    /// This year's `month`/`day`, or next year's once it has passed.
    fn next_month_day(&self, month: u32, day: u32) -> Option<NaiveDate> {
        let year = self.today.year();
        (year..year + 8)
            .filter_map(|year| NaiveDate::from_ymd_opt(year, month, day))
            .find(|date| *date >= self.today)
    }

    fn time_at(&self, index: usize) -> Option<(usize, Found)> {
        let (skip, after_at) = match self.w(index)? {
            "at" => (1, true),
            _ => (0, false),
        };
        let (len, minute) = self.time_core(index + skip, after_at)?;
        Some((skip + len, Found::Time(minute)))
    }

    fn time_core(&self, index: usize, after_at: bool) -> Option<(usize, u16)> {
        let word = self.w(index)?;
        match word {
            "noon" | "midday" => return Some((1, 12 * 60)),
            "midnight" => return Some((1, 0)),
            _ => {}
        }
        let (clock, mut meridiem) = split_meridiem(word);
        let mut len = 1;
        if meridiem.is_none()
            && let Some(next) = self.w(index + 1)
            && let (rest, Some(found)) = split_meridiem(next)
            && rest.is_empty()
        {
            meridiem = Some(found);
            len = 2;
        }
        let (hour, minute, separated) = match clock.split_once([':', '.']) {
            Some((hour, minute)) if minute.len() == 2 => {
                (hour.parse::<u16>().ok()?, minute.parse::<u16>().ok()?, true)
            }
            Some(_) => return None,
            None if !clock.is_empty() && clock.len() <= 2 => (clock.parse::<u16>().ok()?, 0, false),
            None => return None,
        };
        if minute >= 60 {
            return None;
        }
        let hour = match meridiem {
            Some(pm) => {
                if !(1..=12).contains(&hour) {
                    return None;
                }
                (hour % 12) + if pm { 12 } else { 0 }
            }
            // "15:00" stands alone; a bare "9" is a time only after "at", where 1 to 6 are the
            // afternoon.
            None if separated && clock.contains(':') && hour < 24 => hour,
            None if after_at && !separated && (1..=6).contains(&hour) => hour + 12,
            None if after_at && hour < 24 => hour,
            None => return None,
        };
        Some((len, hour * 60 + minute))
    }

    /// Events: the first free "at <place>" is the location, up to the next recognised part.
    fn location(&mut self) {
        let Some(at) = (0..self.words.len().saturating_sub(1))
            .find(|index| self.w(*index) == Some("at") && self.free(*index, 2))
        else {
            return;
        };
        let mut end = at + 1;
        while end + 1 < self.words.len() && self.free(end + 1, 1) {
            end += 1;
        }
        let range = self.words[at + 1].range.start..self.words[end].range.end;
        self.out.location = Some(
            self.source[range]
                .trim_end_matches([',', ';', '.'])
                .to_string(),
        );
        self.out.spans.push(Span {
            range: self.words[at].range.start..self.words[end].range.end,
            part: Part::Location,
        });
        for used in &mut self.used[at..=end] {
            *used = true;
        }
    }
}

/// A month: longer than any reminder needs to take.
const MAX_MINUTES: f64 = 60.0 * 24.0 * 31.0;

fn weekday(word: &str) -> Option<Weekday> {
    Some(match word {
        "mon" | "monday" | "mondays" => Weekday::Mon,
        "tue" | "tues" | "tuesday" | "tuesdays" => Weekday::Tue,
        "wed" | "weds" | "wednesday" | "wednesdays" => Weekday::Wed,
        "thu" | "thur" | "thurs" | "thursday" | "thursdays" => Weekday::Thu,
        "fri" | "friday" | "fridays" => Weekday::Fri,
        "sat" | "saturday" | "saturdays" => Weekday::Sat,
        "sun" | "sunday" | "sundays" => Weekday::Sun,
        _ => return None,
    })
}

fn rrule_day(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "MO",
        Weekday::Tue => "TU",
        Weekday::Wed => "WE",
        Weekday::Thu => "TH",
        Weekday::Fri => "FR",
        Weekday::Sat => "SA",
        Weekday::Sun => "SU",
    }
}

fn month(word: &str) -> Option<u32> {
    Some(match word {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    })
}

fn number_word(word: &str) -> Option<u32> {
    Some(match word {
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        _ => return None,
    })
}

/// "25" or "25th".
fn ordinal(word: &str) -> Option<u32> {
    ordinal_suffixed(word).or_else(|| {
        (word.len() <= 2)
            .then(|| word.parse().ok())
            .flatten()
            .filter(|day| (1..=31).contains(day))
    })
}

/// "1st", "2nd", "23rd", "25th" only.
fn ordinal_suffixed(word: &str) -> Option<u32> {
    let digits = ["st", "nd", "rd", "th"]
        .into_iter()
        .find_map(|suffix| word.strip_suffix(suffix))?;
    let day: u32 = (digits.len() <= 2).then(|| digits.parse().ok()).flatten()?;
    (1..=31).contains(&day).then_some(day)
}

fn valid_month_day(month: u32, day: u32) -> bool {
    // 2028 is a leap year, so 29 February counts.
    NaiveDate::from_ymd_opt(2028, month, day).is_some()
}

/// "25/12", "25/12/27", "25/12/2027" (day first; month first when that is the only reading),
/// and "2026-12-25".
fn numeric_date(word: &str, today: NaiveDate) -> Option<NaiveDate> {
    if let Some(date) = (word.len() == 10)
        .then(|| NaiveDate::parse_from_str(word, "%Y-%m-%d").ok())
        .flatten()
    {
        return Some(date);
    }
    let parts: Vec<&str> = word.split('/').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let first: u32 = parts[0].parse().ok()?;
    let second: u32 = parts[1].parse().ok()?;
    let year = match parts.get(2) {
        Some(year) if year.len() == 2 => Some(2000 + year.parse::<i32>().ok()?),
        Some(year) if year.len() == 4 => Some(year.parse::<i32>().ok()?),
        Some(_) => return None,
        None => None,
    };
    let (day, month) = if valid_month_day(second, first) {
        (first, second)
    } else {
        (second, first)
    };
    match year {
        Some(year) => NaiveDate::from_ymd_opt(year, month, day),
        None => (today.year()..today.year() + 8)
            .filter_map(|year| NaiveDate::from_ymd_opt(year, month, day))
            .find(|date| *date >= today),
    }
}

/// The next `day` strictly after `today`: "fri" typed on a Friday is next week's.
fn upcoming(today: NaiveDate, day: Weekday) -> NaiveDate {
    let ahead = (7 + day.num_days_from_monday() - today.weekday().num_days_from_monday()) % 7;
    today + Days::new(u64::from(if ahead == 0 { 7 } else { ahead }))
}

fn week_start(date: NaiveDate) -> NaiveDate {
    date - Days::new(u64::from(date.weekday().num_days_from_monday()))
}

/// "am" → false, "pm" → true, split off the end of a word: ("9", Some(true)) for "9pm".
fn split_meridiem(word: &str) -> (&str, Option<bool>) {
    for (suffix, pm) in [("a.m", false), ("p.m", true), ("am", false), ("pm", true)] {
        if let Some(rest) = word.strip_suffix(suffix) {
            return (rest, Some(pm));
        }
    }
    (word, None)
}

fn unit_minutes(word: &str) -> Option<f64> {
    match word {
        "m" | "min" | "mins" | "minute" | "minutes" => Some(1.0),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(60.0),
        _ => None,
    }
}

/// "30m", "1h", "1h30m", "1h30", "1.5h", "90min".
fn compact_duration(word: &str) -> Option<u32> {
    let mut total = 0.0;
    let mut rest = word;
    let mut last_hours = false;
    while !rest.is_empty() {
        let number_len = rest
            .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
            .unwrap_or(rest.len());
        if number_len == 0 {
            return None;
        }
        let amount: f64 = rest[..number_len].parse().ok()?;
        rest = &rest[number_len..];
        let unit_len = rest
            .find(|ch: char| ch.is_ascii_digit() || ch == '.')
            .unwrap_or(rest.len());
        let unit = &rest[..unit_len];
        rest = &rest[unit_len..];
        let scale = match unit {
            // "1h30": minutes after hours.
            "" if last_hours => 1.0,
            "" => return None,
            unit => unit_minutes(unit)?,
        };
        last_hours = scale == 60.0;
        total += amount * scale;
    }
    let minutes = total.round();
    (1.0..=MAX_MINUTES)
        .contains(&minutes)
        .then_some(minutes as u32)
}

#[cfg(test)]
mod tests {
    use super::{Mode, Part, QuickAdd, Span, describe_repeat, parse, tag_at};
    use chrono::NaiveDate;

    /// Friday 4 December 2026.
    fn today() -> NaiveDate {
        date(2026, 12, 4)
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn reminder(text: &str) -> QuickAdd {
        parse(text, today(), Mode::Reminder, &[])
    }

    fn rule(text: &str) -> (String, bool, Option<NaiveDate>, String) {
        let parsed = reminder(text);
        let repeat = parsed
            .repeat
            .unwrap_or_else(|| panic!("no repeat in {text:?}"));
        (
            repeat.rrule,
            repeat.from_completion,
            parsed.date,
            parsed.title,
        )
    }

    #[test]
    fn the_backlog_example() {
        let text = "Expense report tomorrow 4pm #Work p2 @admin for 30m";
        let parsed = reminder(text);
        assert_eq!(parsed.title, "Expense report");
        assert_eq!(parsed.date, Some(date(2026, 12, 5)));
        assert_eq!(parsed.minute, Some(16 * 60));
        assert_eq!(parsed.project.as_deref(), Some("Work"));
        assert_eq!(parsed.priority, Some(2));
        assert_eq!(parsed.labels, vec!["admin".to_string()]);
        assert_eq!(parsed.duration_minutes, Some(30));
        let parts: Vec<(&str, Part)> = parsed
            .spans
            .iter()
            .map(|span| (&text[span.range.clone()], span.part))
            .collect();
        assert_eq!(
            parts,
            vec![
                ("tomorrow", Part::Date),
                ("4pm", Part::Time),
                ("#Work", Part::Project),
                ("p2", Part::Priority),
                ("@admin", Part::Label),
                ("for 30m", Part::Duration),
            ]
        );
    }

    #[test]
    fn dates() {
        let cases = [
            ("today", date(2026, 12, 4)),
            ("tmrw", date(2026, 12, 5)),
            ("mon", date(2026, 12, 7)),
            ("fri", date(2026, 12, 11)),
            ("on wednesday", date(2026, 12, 9)),
            ("next mon", date(2026, 12, 7)),
            ("this sat", date(2026, 12, 5)),
            ("next week", date(2026, 12, 7)),
            ("this weekend", date(2026, 12, 5)),
            ("next weekend", date(2026, 12, 12)),
            ("next month", date(2027, 1, 1)),
            ("in 3 days", date(2026, 12, 7)),
            ("in a week", date(2026, 12, 11)),
            ("in two months", date(2027, 2, 4)),
            ("dec 25", date(2026, 12, 25)),
            ("december 25th", date(2026, 12, 25)),
            ("25 dec", date(2026, 12, 25)),
            ("25th of december", date(2026, 12, 25)),
            ("jan 3", date(2027, 1, 3)),
            ("dec 1", date(2027, 12, 1)),
            ("dec 25 2027", date(2027, 12, 25)),
            ("25/12", date(2026, 12, 25)),
            ("12/25", date(2026, 12, 25)),
            ("3/1", date(2027, 1, 3)),
            ("25/12/27", date(2027, 12, 25)),
            ("2026-12-31", date(2026, 12, 31)),
            ("on the 1st", date(2027, 1, 1)),
            ("the 4th", date(2026, 12, 4)),
        ];
        for (text, expected) in cases {
            let parsed = reminder(&format!("Pay rent {text}"));
            assert_eq!(parsed.date, Some(expected), "{text}");
            assert_eq!(parsed.title, "Pay rent", "{text}");
        }
        // Thursday: "next fri" is the Friday of next week, not tomorrow.
        let thursday = parse("x next fri", date(2026, 12, 3), Mode::Reminder, &[]);
        assert_eq!(thursday.date, Some(date(2026, 12, 11)));
        let thursday = parse("x fri", date(2026, 12, 3), Mode::Reminder, &[]);
        assert_eq!(thursday.date, Some(date(2026, 12, 4)));
    }

    #[test]
    fn times() {
        let cases = [
            ("9am", 9 * 60),
            ("9:30 pm", 21 * 60 + 30),
            ("12am", 0),
            ("12pm", 12 * 60),
            ("15:00", 15 * 60),
            ("at 9", 9 * 60),
            ("at 3", 15 * 60),
            ("at 18:45", 18 * 60 + 45),
            ("noon", 12 * 60),
            ("at midnight", 0),
            ("9.30am", 9 * 60 + 30),
        ];
        for (text, expected) in cases {
            let parsed = reminder(&format!("Call mum {text}"));
            assert_eq!(parsed.minute, Some(expected), "{text}");
            assert_eq!(parsed.title, "Call mum", "{text}");
            // A time alone is today.
            assert_eq!(parsed.date, Some(today()), "{text}");
        }
        // Plain numbers stay in the title.
        let parsed = reminder("Buy 3 apples");
        assert_eq!(parsed.title, "Buy 3 apples");
        assert_eq!(parsed.minute, None);
    }

    #[test]
    fn durations() {
        for (text, minutes) in [
            ("for 30m", 30),
            ("for 1h", 60),
            ("for 1h30m", 90),
            ("for 1h30", 90),
            ("for 1.5 hours", 90),
            ("for 90 min", 90),
            ("for an hour", 60),
            ("for half an hour", 30),
            ("for 2 hrs", 120),
        ] {
            let parsed = reminder(&format!("Deep work {text}"));
            assert_eq!(parsed.duration_minutes, Some(minutes), "{text}");
            assert_eq!(parsed.title, "Deep work", "{text}");
        }
        assert_eq!(reminder("Shop for dinner").title, "Shop for dinner");
    }

    #[test]
    fn deadlines() {
        let parsed = reminder("Tax return mon {dec 31} p1");
        assert_eq!(parsed.title, "Tax return");
        assert_eq!(parsed.date, Some(date(2026, 12, 7)));
        assert_eq!(parsed.deadline, Some(date(2026, 12, 31)));
        assert_eq!(parsed.priority, Some(1));
        let parsed = reminder("Essay {next fri}");
        assert_eq!(parsed.deadline, Some(date(2026, 12, 11)));
        assert_eq!(parsed.date, None);
        // Not a date: braces stay in the title.
        assert_eq!(reminder("Fix {braces}").title, "Fix {braces}");
    }

    #[test]
    fn recurrence() {
        let cases = [
            ("Standup every day", "FREQ=DAILY", date(2026, 12, 4)),
            ("Standup daily", "FREQ=DAILY", date(2026, 12, 4)),
            (
                "Standup every weekday",
                "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
                date(2026, 12, 4),
            ),
            (
                "Standup every weekend",
                "FREQ=WEEKLY;BYDAY=SA,SU",
                date(2026, 12, 5),
            ),
            (
                "Standup every 2 weeks on mon, thu",
                "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,TH",
                date(2026, 12, 7),
            ),
            (
                "Standup every mon and thu",
                "FREQ=WEEKLY;BYDAY=MO,TH",
                date(2026, 12, 7),
            ),
            (
                "Standup every other week",
                "FREQ=WEEKLY;INTERVAL=2",
                date(2026, 12, 4),
            ),
            (
                "Standup every 1st",
                "FREQ=MONTHLY;BYMONTHDAY=1",
                date(2027, 1, 1),
            ),
            (
                "Standup every last day",
                "FREQ=MONTHLY;BYMONTHDAY=-1",
                date(2026, 12, 31),
            ),
            (
                "Standup every last fri",
                "FREQ=MONTHLY;BYDAY=-1FR",
                date(2026, 12, 25),
            ),
            (
                "Standup every 3 months on the 15th",
                "FREQ=MONTHLY;INTERVAL=3;BYMONTHDAY=15",
                date(2026, 12, 15),
            ),
            ("Standup every year", "FREQ=YEARLY", date(2026, 12, 4)),
            (
                "Standup every dec 25",
                "FREQ=YEARLY;BYMONTH=12;BYMONTHDAY=25",
                date(2026, 12, 25),
            ),
            (
                "Standup every day until dec 31",
                "FREQ=DAILY;UNTIL=20261231",
                date(2026, 12, 4),
            ),
            (
                "Standup every day 5 times",
                "FREQ=DAILY;COUNT=5",
                date(2026, 12, 4),
            ),
        ];
        for (text, expected, first) in cases {
            let (rrule, from_completion, due, title) = rule(text);
            assert_eq!(rrule, expected, "{text}");
            assert!(!from_completion, "{text}");
            assert_eq!(due, Some(first), "{text}");
            assert_eq!(title, "Standup", "{text}");
        }
        let (rrule, from_completion, _, title) = rule("Water plants every! 3 days");
        assert_eq!(rrule, "FREQ=DAILY;INTERVAL=3");
        assert!(from_completion);
        assert_eq!(title, "Water plants");
        // A time and a repeat together.
        let parsed = reminder("Pills every day at 8am");
        assert_eq!(parsed.repeat.unwrap().rrule, "FREQ=DAILY");
        assert_eq!(parsed.minute, Some(8 * 60));
        assert_eq!(parsed.title, "Pills");
        // "every" alone is a word.
        assert_eq!(reminder("Read every book").title, "Read every book");
    }

    #[test]
    fn repeats_read_back_as_words_quick_add_understands() {
        for text in [
            "every day",
            "every 3 days",
            "every weekday",
            "every weekend",
            "every week",
            "every 2 weeks on mon, thu",
            "every mon, thu",
            "every month",
            "every 1st",
            "every 22nd",
            "every last day",
            "every last fri",
            "every first mon",
            "every 3 months on the 15th",
            "every year",
            "every dec 25",
            "every day until 2027-06-30",
            "every week 5 times",
            "every! 3 days",
        ] {
            let parsed = reminder(&format!("x {text}"));
            let repeat = parsed.repeat.unwrap_or_else(|| panic!("{text}"));
            assert_eq!(
                describe_repeat(&repeat).as_deref(),
                Some(text),
                "{}",
                repeat.rrule
            );
        }
        let imported = crate::reminders::Repeat {
            rrule: "FREQ=HOURLY".into(),
            from_completion: false,
        };
        assert_eq!(describe_repeat(&imported), None);
    }

    #[test]
    fn events_read_the_place() {
        let text = "Lunch with Sam wed 12:30 for 1h at Dishoom Shoreditch";
        let parsed = parse(text, today(), Mode::Event, &[]);
        assert_eq!(parsed.title, "Lunch with Sam");
        assert_eq!(parsed.date, Some(date(2026, 12, 9)));
        assert_eq!(parsed.minute, Some(12 * 60 + 30));
        assert_eq!(parsed.duration_minutes, Some(60));
        assert_eq!(parsed.location.as_deref(), Some("Dishoom Shoreditch"));
        assert_eq!(
            parsed.spans.last(),
            Some(&Span {
                range: text.find("at Dishoom").unwrap()..text.len(),
                part: Part::Location
            })
        );
        // The place stops at the next part, and a reminder keeps "at" in its title.
        let parsed = parse("Drinks at The Crown fri 6pm", today(), Mode::Event, &[]);
        assert_eq!(parsed.location.as_deref(), Some("The Crown"));
        assert_eq!(parsed.title, "Drinks");
        assert_eq!(reminder("Drinks at The Crown").title, "Drinks at The Crown");
    }

    #[test]
    fn literal_ranges_stay_text() {
        let text = "Call May about the sat nav tomorrow";
        let parsed = reminder(text);
        assert_eq!(
            parsed.title, "Call May about the sat nav",
            "sat is not a date here"
        );
        assert_eq!(parsed.date, Some(date(2026, 12, 5)));
        assert_eq!(reminder("x on sat").date, Some(date(2026, 12, 5)));
        // The user turns "tomorrow" back into text.
        let at = text.find("tomorrow").unwrap();
        let parsed = parse(text, today(), Mode::Reminder, &[at..at + 8]);
        assert_eq!(parsed.date, None);
        assert_eq!(parsed.title, text);
    }

    #[test]
    fn first_of_a_kind_wins() {
        let parsed = reminder("Move meeting from mon to tue p1 p3");
        assert_eq!(parsed.date, Some(date(2026, 12, 7)));
        assert_eq!(parsed.title, "Move meeting from to tue p3");
        assert_eq!(parsed.priority, Some(1));
        let parsed = reminder("Sort photos #Home @quick @Quick @phone,");
        assert_eq!(parsed.project.as_deref(), Some("Home"));
        assert_eq!(
            parsed.labels,
            vec!["quick".to_string(), "phone".to_string()]
        );
        assert_eq!(parsed.title, "Sort photos");
        // "#1" and a bare "@" are text.
        assert_eq!(reminder("Ship #1 @ noon").title, "Ship #1 @");
    }

    #[test]
    fn the_tag_under_the_cursor() {
        let text = "Plan trip #Hol @fa";
        assert_eq!(tag_at(text, 13), Some((Part::Project, 10..14, "Ho")));
        assert_eq!(tag_at(text, 14), Some((Part::Project, 10..14, "Hol")));
        assert_eq!(tag_at(text, text.len()), Some((Part::Label, 15..18, "fa")));
        assert_eq!(tag_at(text, 3), None);
    }
}
