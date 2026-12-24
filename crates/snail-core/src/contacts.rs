//! Address-book records, kept separate from addresses harvested from mail.

mod import;
mod thunderbird;
pub use import::{parse_address_book, read_file};
pub use thunderbird::thunderbird_book;

pub const MAX_PHOTO_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contact {
    pub remote_id: String,
    pub name: Option<String>,
    pub emails: Vec<String>,
    pub phones: Vec<String>,
    pub photo: Option<Vec<u8>>,
    /// Free text, which may have several lines.
    pub note: Option<String>,
}

#[derive(Default)]
pub struct ContactBatch {
    pub full: bool,
    pub cursor: Option<String>,
    pub contacts: Vec<Contact>,
    pub deleted: Vec<String>,
}

/// An address suitable for exact comparisons, lookup and outbound contact creation.
pub fn email_key(value: &str) -> Option<String> {
    let value = value.trim();
    let (local, domain) = value.split_once('@')?;
    (value.len() <= 320
        && !local.is_empty()
        && !domain.is_empty()
        && !value.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\\')
        })
        && !domain.contains(['@', '/', '?', '#', ':']))
    .then(|| value.to_lowercase())
}

pub fn field_text(value: &str) -> Option<String> {
    let value: String = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect();
    (!value.is_empty()).then_some(value)
}

/// A note as kept: line breaks stay, other control characters go.
fn note_text(value: &str) -> Option<String> {
    let value: String = value
        .replace("\r\n", "\n")
        .chars()
        .filter(|ch| matches!(ch, '\n' | '\t') || !ch.is_control())
        .take(8192)
        .collect();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

impl Contact {
    /// Nothing that could be shown or used.
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.emails.is_empty() && self.phones.is_empty()
    }

    pub fn normalize(&mut self) {
        self.name = self.name.as_deref().and_then(field_text);
        self.note = self.note.as_deref().and_then(note_text);
        let mut seen = std::collections::HashSet::new();
        self.emails.retain_mut(|email| {
            *email = email.trim().to_owned();
            email_key(email).is_some_and(|key| seen.insert(key))
        });
        self.emails.truncate(100);
        seen.clear();
        self.phones = self
            .phones
            .iter()
            .filter_map(|number| field_text(number))
            .filter(|number| seen.insert(number.clone()))
            .take(100)
            .collect();
        if self.photo.as_ref().is_some_and(|photo| {
            photo.len() > MAX_PHOTO_BYTES
                || !(photo.starts_with(b"\x89PNG\r\n\x1a\n")
                    || photo.starts_with(b"\xff\xd8\xff")
                    || (photo.starts_with(b"RIFF") && photo.get(8..12) == Some(b"WEBP")))
        }) {
            self.photo = None;
        }
    }
}
