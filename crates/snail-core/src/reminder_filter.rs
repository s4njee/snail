//! Saved local reminder queries (C4.4). Relative dates are resolved each time a filter opens,
//! so a saved `today & p1` still means today tomorrow. No account/team predicates.

use anyhow::{Result, bail, ensure};
use chrono::NaiveDate;

use crate::quickadd::{self, Mode};
use crate::reminders::Postpone;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    Today,
    Overdue,
    Undated,
    Priority(u8),
    Project(String),
    Label(String),
    Due(DateTest, DateExpr),
    Not(Box<Filter>),
    And(Box<Filter>, Box<Filter>),
    Or(Box<Filter>, Box<Filter>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateTest {
    Before,
    On,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateExpr {
    Fixed(NaiveDate),
    Today,
    Tomorrow,
    Weekend,
    NextWeek,
    Weekday(chrono::Weekday),
}

impl DateExpr {
    pub fn resolve(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Fixed(on) => Some(on),
            Self::Today => Some(today),
            Self::Tomorrow => Postpone::Tomorrow.date(today),
            Self::Weekend => Postpone::Weekend.date(today),
            Self::NextWeek => Postpone::NextWeek.date(today),
            Self::Weekday(day) => {
                let sample = day.to_string();
                quickadd::parse(&sample, today, Mode::Reminder, &[]).date
            }
        }
    }
}

/// Fields the filter can see. A timed item's due date is already in the viewing zone.
pub struct Fields<'a> {
    pub due: Option<NaiveDate>,
    pub priority: u8,
    pub project: Option<&'a str>,
    pub labels: &'a [String],
}

impl Filter {
    pub fn matches(&self, row: &Fields<'_>, today: NaiveDate) -> bool {
        match self {
            Self::Today => row.due == Some(today),
            Self::Overdue => row.due.is_some_and(|due| due < today),
            Self::Undated => row.due.is_none(),
            Self::Priority(priority) => row.priority == *priority,
            Self::Project(name) => row.project.is_some_and(|project| same_name(project, name)),
            Self::Label(name) => row.labels.iter().any(|label| same_name(label, name)),
            Self::Due(test, expr) => {
                row.due
                    .zip(expr.resolve(today))
                    .is_some_and(|(due, limit)| match test {
                        DateTest::Before => due < limit,
                        DateTest::On => due == limit,
                        DateTest::After => due > limit,
                    })
            }
            Self::Not(term) => !term.matches(row, today),
            Self::And(a, b) => a.matches(row, today) && b.matches(row, today),
            Self::Or(a, b) => a.matches(row, today) || b.matches(row, today),
        }
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
        || a.replace('_', " ").to_lowercase() == b.replace('_', " ").to_lowercase()
}

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Atom(&'a str),
    Not,
    And,
    Or,
    Open,
    Close,
}

fn tokenize(input: &str) -> Result<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let atom = |start, end| match input.get(start..end).map(str::trim) {
        Some(text) if !text.is_empty() => Some(Token::Atom(text)),
        _ => None,
    };
    for (index, ch) in input.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        }
        if quoted {
            continue;
        }
        let token = match ch {
            '&' => Token::And,
            '|' => Token::Or,
            '!' => Token::Not,
            '(' => Token::Open,
            ')' => Token::Close,
            _ => continue,
        };
        tokens.extend(atom(start, index));
        tokens.push(token);
        start = index + 1;
    }
    ensure!(!quoted, "Close the quoted name with a double quote.");
    tokens.extend(atom(start, input.len()));
    ensure!(tokens.len() <= 128, "This filter has too many terms.");
    Ok(tokens)
}

pub fn parse(input: &str) -> Result<Filter> {
    ensure!(input.len() <= 2048, "This filter is too long.");
    let tokens = tokenize(input)?;
    let mut reader = Reader(&tokens);
    let filter = reader.or()?;
    ensure!(
        reader.0.is_empty(),
        "Unexpected text after the filter. Combine terms with & or |."
    );
    Ok(filter)
}

struct Reader<'a>(&'a [Token<'a>]);

impl Reader<'_> {
    fn eat(&mut self, token: Token<'_>) -> bool {
        if self.0.first() != Some(&token) {
            return false;
        }
        self.0 = &self.0[1..];
        true
    }

    fn or(&mut self) -> Result<Filter> {
        let mut value = self.and()?;
        while self.eat(Token::Or) {
            value = Filter::Or(Box::new(value), Box::new(self.and()?));
        }
        Ok(value)
    }

    fn and(&mut self) -> Result<Filter> {
        let mut value = self.term()?;
        while self.eat(Token::And) {
            value = Filter::And(Box::new(value), Box::new(self.term()?));
        }
        Ok(value)
    }

    fn term(&mut self) -> Result<Filter> {
        if self.eat(Token::Not) {
            return Ok(Filter::Not(Box::new(self.term()?)));
        }
        if self.eat(Token::Open) {
            let inner = self.or()?;
            ensure!(
                self.eat(Token::Close),
                "Add a closing parenthesis to the filter."
            );
            return Ok(inner);
        }
        let Some(Token::Atom(value)) = self.0.first() else {
            bail!("Expected a term such as today, p1, #Work or @deep.");
        };
        self.0 = &self.0[1..];
        parse_atom(value)
    }
}

fn parse_atom(text: &str) -> Result<Filter> {
    let lower = text.to_lowercase();
    Ok(match lower.as_str() {
        "today" => Filter::Today,
        "overdue" => Filter::Overdue,
        "no date" => Filter::Undated,
        "p1" | "p2" | "p3" | "p4" => Filter::Priority(lower.as_bytes()[1] - b'0'),
        _ if text.starts_with(['#', '@']) => {
            let name = text[1..].trim();
            let name = name
                .strip_prefix('"')
                .and_then(|name| name.strip_suffix('"'))
                .unwrap_or(name);
            ensure!(
                !name.is_empty() && !name.contains('"'),
                "Name a project or label after # or @."
            );
            if text.starts_with('#') {
                Filter::Project(name.into())
            } else {
                Filter::Label(name.into())
            }
        }
        _ if lower.starts_with("assigned to:") => {
            bail!("This is a local reminders list. It has no assignees.")
        }
        _ => {
            let Some((field, date)) = lower.split_once(':') else {
                bail!("Unknown filter term “{text}”.");
            };
            let test = match field.trim_end() {
                "due before" => DateTest::Before,
                "due after" => DateTest::After,
                "due" | "due on" => DateTest::On,
                _ => bail!("Unknown filter term “{field}”."),
            };
            Filter::Due(test, parse_date(date.trim())?)
        }
    })
}

fn parse_date(text: &str) -> Result<DateExpr> {
    Ok(match text {
        "today" => DateExpr::Today,
        "tomorrow" => DateExpr::Tomorrow,
        "next week" => DateExpr::NextWeek,
        "this weekend" => DateExpr::Weekend,
        "mon" | "monday" => DateExpr::Weekday(chrono::Weekday::Mon),
        "tue" | "tuesday" => DateExpr::Weekday(chrono::Weekday::Tue),
        "wed" | "wednesday" => DateExpr::Weekday(chrono::Weekday::Wed),
        "thu" | "thursday" => DateExpr::Weekday(chrono::Weekday::Thu),
        "fri" | "friday" => DateExpr::Weekday(chrono::Weekday::Fri),
        "sat" | "saturday" => DateExpr::Weekday(chrono::Weekday::Sat),
        "sun" | "sunday" => DateExpr::Weekday(chrono::Weekday::Sun),
        _ => DateExpr::Fixed(NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| {
            anyhow::anyhow!(
                "Use an ISO date, weekday, today, tomorrow, or next week, not “{text}”."
            )
        })?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todoist_style_filters_evaluate_in_the_current_view_date() {
        let friday = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let monday = Postpone::NextWeek.date(friday).unwrap();
        let labels = vec!["Deep".into()];
        let eval = |text, due, priority, today| {
            parse(text).unwrap().matches(
                &Fields {
                    due,
                    priority,
                    project: Some("Home Reno"),
                    labels: &labels,
                },
                today,
            )
        };
        assert!(eval("today & p1", Some(friday), 1, friday));
        assert!(!eval("today & p1", Some(friday), 1, monday));
        assert!(eval("overdue | no date", None, 4, friday));
        assert!(eval(
            "#\"Home Reno\" & @deep & !(p3 | p4)",
            Some(friday),
            2,
            friday
        ));
        assert!(eval("due before: next week", Some(friday), 3, friday));
        assert!(!eval("due before: next week", Some(monday), 3, friday));
        assert!(eval("p1 | p2 & today", None, 1, friday));
        assert!(parse("assigned to: me").is_err());
        assert!(parse("today &").is_err());
        assert!(parse("(p1 | p4").is_err());
    }
}
