//! The language of the app (backlogv2 S4.6).
//!
//! The English text is the key: a view says `tr("Archive")` or `tr!("Moved to {name}", name = x)`
//! and gets the text of the chosen language, or the English one where a translation is missing.
//! The translations are gettext files, `locales/de.po` and `locales/fr.po`, which Poedit and
//! Weblate can edit.
//!
//! The formats of dates are texts too: `date(&day, "%A, %B %-d")` is "%A, %-d. %B" in German.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{Display, Write as _};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use chrono::format::{DelayedFormat, StrftimeItems};
use chrono::{DateTime, Datelike, Days, Locale, NaiveDate, NaiveDateTime, TimeZone, Weekday};

/// The languages Snail has texts for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Language {
    #[default]
    English = 0,
    German = 1,
    French = 2,
}

impl Language {
    pub const ALL: [Self; 3] = [Self::English, Self::German, Self::French];

    /// What its speakers call it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::German => "Deutsch",
            Self::French => "Français",
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::German => "de",
            Self::French => "fr",
        }
    }

    /// From a tag such as "de", "de_AT.UTF-8" or "fr-CA".
    pub fn from_tag(tag: &str) -> Option<Self> {
        let tag = tag.trim().to_ascii_lowercase();
        let code = tag.split(['-', '_', '.', '@']).next()?;
        Self::ALL.into_iter().find(|it| it.code() == code)
    }

    const fn locale(self) -> Locale {
        match self {
            Self::English => Locale::en_US,
            Self::German => Locale::de_DE,
            Self::French => Locale::fr_FR,
        }
    }

    fn catalogue(self) -> Option<&'static Catalogue> {
        static GERMAN: OnceLock<Catalogue> = OnceLock::new();
        static FRENCH: OnceLock<Catalogue> = OnceLock::new();
        match self {
            Self::English => None,
            Self::German => Some(GERMAN.get_or_init(|| parse(include_str!("../locales/de.po")))),
            Self::French => Some(FRENCH.get_or_init(|| parse(include_str!("../locales/fr.po")))),
        }
    }

    /// Which of the two forms counts `count` things. English and German keep the singular for
    /// one; in French nothing is singular too.
    const fn plural(self, count: u64) -> usize {
        match self {
            Self::English | Self::German => (count != 1) as usize,
            Self::French => (count > 1) as usize,
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Language::English as u8);

pub fn set_language(language: Language) {
    CURRENT.store(language as u8, Ordering::Relaxed);
}

pub fn language() -> Language {
    let current = CURRENT.load(Ordering::Relaxed);
    Language::ALL
        .into_iter()
        .find(|language| *language as u8 == current)
        .unwrap_or_default()
}

/// Between a `msgctxt` and its text in a [`Catalogue`], as gettext writes it.
const CONTEXT: char = '\u{4}';

/// The translations by their English text. A counted text has two.
type Catalogue = HashMap<Cow<'static, str>, [Option<Cow<'static, str>>; 2]>;

fn lookup(english: &str, form: usize) -> Option<&'static str> {
    language().catalogue()?.get(english)?[form].as_deref()
}

/// The text in the chosen language.
pub fn tr(english: &'static str) -> &'static str {
    lookup(english, 0).unwrap_or(english)
}

/// [`tr`] for a text that did not come from a literal, such as an error's.
pub fn tr_known(english: &str) -> Cow<'_, str> {
    lookup(english, 0).map_or(Cow::Borrowed(english), Cow::Borrowed)
}

/// The name of a mailbox. The fixed ones are kept in English ("Archive"), where the same word is
/// also a button; a folder of the user's own keeps its name.
pub fn mailbox(name: &str) -> String {
    lookup(&format!("mailbox{CONTEXT}{name}"), 0)
        .unwrap_or(name)
        .into()
}

/// An error in the chosen language, as far as the parts of it are known: "Could not reach the
/// server: connection refused".
pub fn error_text(error: &anyhow::Error) -> String {
    let parts: Vec<_> = error
        .chain()
        .map(|part| tr_known(&part.to_string()).into_owned())
        .collect();
    parts.join(": ")
}

/// [`error_text`] for an error that was kept as text, such as why the last sync failed.
pub fn kept_error_text(error: &str) -> String {
    let parts: Vec<_> = error.split(": ").map(tr_known).collect();
    parts.join(": ")
}

/// Put values into a text, for [`tr!`](crate::tr).
pub fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open + 1..];
        let value = rest.split_once('}').and_then(|(name, after)| {
            let value = values.iter().find(|(key, _)| *key == name)?;
            Some((value.1, after))
        });
        match value {
            Some((value, after)) => {
                let _ = write!(out, "{value}");
                rest = after;
            }
            // Not a name we were given: leave it in sight.
            None => out.push('{'),
        }
    }
    out.push_str(rest);
    out
}

/// The form of a text that fits `count`, for [`trn!`](crate::trn).
pub fn counted(count: u64, one: &'static str, many: &'static str) -> &'static str {
    let form = language().plural(count);
    lookup(one, form).unwrap_or(if count == 1 { one } else { many })
}

/// `tr!("Moved to {name}", name = folder)`: a text with values, in the chosen language.
#[macro_export]
macro_rules! tr {
    ($text:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::words::fill(
            $crate::words::tr($text),
            &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*],
        )
    };
}

/// `trn!(n, "{count} message", "{count} messages")`: a text about `n` things. `{count}` is there
/// without being passed; pass it to write the number in another way.
#[macro_export]
macro_rules! trn {
    ($count:expr, $one:literal, $many:literal $(, $name:ident = $value:expr)* $(,)?) => {{
        let count = $count as u64;
        $crate::words::fill(
            $crate::words::counted(count, $one, $many),
            &[
                $((stringify!($name), &$value as &dyn ::std::fmt::Display),)*
                ("count", &count as &dyn ::std::fmt::Display),
            ],
        )
    }};
}

/// Something with a day or a time that can be written in a language.
pub trait Dated {
    fn in_locale<'a>(&self, format: &'a str, locale: Locale) -> DelayedFormat<StrftimeItems<'a>>;
}

impl<Tz: TimeZone> Dated for DateTime<Tz>
where
    Tz::Offset: Display,
{
    fn in_locale<'a>(&self, format: &'a str, locale: Locale) -> DelayedFormat<StrftimeItems<'a>> {
        self.format_localized(format, locale)
    }
}

impl Dated for NaiveDate {
    fn in_locale<'a>(&self, format: &'a str, locale: Locale) -> DelayedFormat<StrftimeItems<'a>> {
        self.format_localized(format, locale)
    }
}

impl Dated for NaiveDateTime {
    fn in_locale<'a>(&self, format: &'a str, locale: Locale) -> DelayedFormat<StrftimeItems<'a>> {
        // Only a time with a zone knows languages. None of the formats writes the zone.
        self.and_utc().format_localized(format, locale)
    }
}

/// A date or time for people, in the names and the order of the chosen language.
pub fn date(at: &impl Dated, format: &'static str) -> String {
    at.in_locale(tr(format), language().locale()).to_string()
}

/// The first letter of a weekday, for the head of a small calendar.
pub fn weekday_letter(day: Weekday) -> String {
    let ahead = day.days_since(NaiveDate::default().weekday());
    let short = date(&(NaiveDate::default() + Days::new(ahead.into())), "%a");
    short.chars().take(1).flat_map(char::to_uppercase).collect()
}

/// A number with the decimal sign of the chosen language.
pub fn decimal(value: f64, digits: usize) -> String {
    let text = format!("{value:.digits$}");
    match language() {
        Language::English => text,
        Language::German | Language::French => text.replace('.', ","),
    }
}

/// Read a gettext file. Entries marked fuzzy and empty translations count as missing.
fn parse(source: &'static str) -> Catalogue {
    let mut catalogue = Catalogue::new();
    let mut entry = Entry::default();
    for line in source.lines().chain([""]) {
        let line = line.trim();
        if line.is_empty() {
            std::mem::take(&mut entry).add_to(&mut catalogue);
        } else if let Some(flags) = line.strip_prefix("#,") {
            entry.fuzzy |= flags.contains("fuzzy");
        } else if !line.starts_with('#') {
            entry.read(line);
        }
    }
    catalogue
}

#[derive(Default)]
struct Entry {
    fuzzy: bool,
    /// `msgid`, `msgid_plural`, `msgstr` or `msgstr[0]`, `msgstr[1]`, `msgctxt`.
    fields: [Option<Cow<'static, str>>; 5],
    current: usize,
}

impl Entry {
    fn read(&mut self, line: &'static str) {
        let Some((keyword, text)) = line.split_once('"') else {
            return;
        };
        let text = unescape(text.strip_suffix('"').unwrap_or(text));
        match keyword.trim() {
            // The text goes on.
            "" => {
                if let Some(field) = &mut self.fields[self.current] {
                    field.to_mut().push_str(&text);
                }
                return;
            }
            "msgid" => self.current = 0,
            "msgid_plural" => self.current = 1,
            "msgstr" | "msgstr[0]" => self.current = 2,
            "msgstr[1]" => self.current = 3,
            "msgctxt" => self.current = 4,
            _ => return,
        }
        self.fields[self.current] = Some(text);
    }

    fn add_to(self, catalogue: &mut Catalogue) {
        let [id, _, one, many, context] = self.fields;
        let Some(id) = id.filter(|id| !id.is_empty() && !self.fuzzy) else {
            return;
        };
        let given = |text: Option<Cow<'static, str>>| text.filter(|text| !text.is_empty());
        let id = match context {
            Some(context) => format!("{context}{CONTEXT}{id}").into(),
            None => id,
        };
        catalogue.insert(id, [given(one), given(many)]);
    }
}

fn unescape(text: &'static str) -> Cow<'static, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        out.push(match letter {
            '\\' => match letters.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some(other) => other,
                None => break,
            },
            letter => letter,
        });
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests;
