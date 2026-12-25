//! Reading an address book exported by another program (backlogv2 S6.3): vCard, CSV as written by
//! Thunderbird, Google and Outlook, and Thunderbird's LDIF.

use std::collections::HashMap;

use anyhow::{Result, bail, ensure};
use base64::Engine as _;

use super::Contact;
use crate::providers::caldav::carddav::parse_card;

const MAX_IMPORT_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONTACTS: usize = 50_000;

/// An exported file's bytes, refusing one too large before reading it.
pub fn read_file(path: &std::path::Path) -> Result<Vec<u8>> {
    ensure!(
        std::fs::metadata(path)?.len() <= MAX_IMPORT_BYTES as u64,
        "That file is too large to be an address book."
    );
    Ok(std::fs::read(path)?)
}

/// The people in an exported file. Entries with nothing usable are left out.
pub fn parse_address_book(bytes: &[u8]) -> Result<Vec<Contact>> {
    ensure!(
        bytes.len() <= MAX_IMPORT_BYTES,
        "That file is too large to be an address book."
    );
    let text = decode(bytes);
    let start = text.trim_start();
    let mut contacts = if start
        .get(..11)
        .is_some_and(|line| line.eq_ignore_ascii_case("BEGIN:VCARD"))
    {
        vcards(&text)
    } else if start.lines().take(20).any(|line| {
        line.get(..3)
            .is_some_and(|key| key.eq_ignore_ascii_case("dn:"))
    }) {
        ldif(&text)
    } else {
        csv_contacts(&text)?
    };
    for contact in &mut contacts {
        contact.normalize();
    }
    contacts.retain(|contact| !contact.is_empty());
    ensure!(
        contacts.len() <= MAX_CONTACTS,
        "That file has too many contacts."
    );
    if contacts.is_empty() {
        bail!("Snail found no contacts in that file. It reads vCard, CSV and LDIF.");
    }
    Ok(contacts)
}

/// Exports are UTF-8, UTF-16 with a mark, or on older Windows systems the local code page.
fn decode(bytes: &[u8]) -> String {
    if let Some((encoding, mark)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding
            .decode_without_bom_handling(&bytes[mark..])
            .0
            .into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned(),
    }
}

fn vcards(text: &str) -> Vec<Contact> {
    let mut contacts = Vec::new();
    let mut card = String::new();
    for line in text.lines() {
        card.push_str(line);
        card.push_str("\r\n");
        if line.trim_end().eq_ignore_ascii_case("END:VCARD") {
            match parse_card(String::new(), &card) {
                Ok(contact) => contacts.push(contact),
                Err(_) => log::warn!("skipped an unreadable card while importing contacts"),
            }
            card.clear();
        }
    }
    contacts
}

fn ldif(text: &str) -> Vec<Contact> {
    // A line starting with one space carries on the line before it.
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        match line.strip_prefix(' ') {
            Some(rest) if lines.last().is_some_and(|last| !last.is_empty()) => {
                lines.last_mut().expect("checked").push_str(rest);
            }
            _ => lines.push(line.to_owned()),
        }
    }
    let mut contacts = Vec::new();
    for entry in lines.split(|line| line.trim().is_empty()) {
        let mut contact = Contact::default();
        let (mut given, mut family, mut group) = (None, None, false);
        for line in entry {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = match value.strip_prefix(':') {
                Some(encoded) => base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map(|bytes| decode(&bytes))
                    .unwrap_or_default(),
                None => value.trim().to_owned(),
            };
            match key.to_ascii_lowercase().as_str() {
                "objectclass" if value.eq_ignore_ascii_case("groupOfNames") => group = true,
                "cn" => contact.name = Some(value),
                "givenname" => given = Some(value),
                "sn" => family = Some(value),
                "mail" => contact.emails.insert(0, value),
                "mozillasecondemail" => contact.emails.push(value),
                "telephonenumber" | "homephone" | "mobile" => contact.phones.push(value),
                "description" => contact.note = Some(value),
                _ => {}
            }
        }
        if group {
            continue;
        }
        contact.name = contact.name.or_else(|| join_name(given, family));
        contacts.push(contact);
    }
    contacts
}

fn join_name(given: Option<String>, family: Option<String>) -> Option<String> {
    let parts: Vec<String> = [given, family]
        .into_iter()
        .flatten()
        .filter(|part| !part.trim().is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Name,
    Given,
    Family,
    Email,
    Phone,
    Note,
}

/// What a column holds, by the headings Thunderbird, Google Contacts and Outlook write.
fn column(heading: &str) -> Option<Column> {
    let heading = heading.trim().to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| heading.contains(word));
    match heading.as_str() {
        "name" | "display name" | "full name" => return Some(Column::Name),
        "first name" | "given name" => return Some(Column::Given),
        "last name" | "family name" | "surname" => return Some(Column::Family),
        "notes" | "note" => return Some(Column::Note),
        _ => {}
    }
    // Google writes "E-mail 1 - Label" and Outlook "E-mail Display Name" beside the address.
    if has(&["type", "label", "display"]) {
        None
    } else if has(&["email", "e-mail"]) {
        Some(Column::Email)
    } else if has(&["phone", "mobile"]) && !has(&["fax"]) {
        Some(Column::Phone)
    } else {
        None
    }
}

fn csv_contacts(text: &str) -> Result<Vec<Contact>> {
    let first = text.lines().next().unwrap_or_default();
    // European exports use semicolons; some use tabs.
    let separator = [',', ';', '\t']
        .into_iter()
        .max_by_key(|separator| first.matches(*separator).count())
        .unwrap_or(',');
    let mut rows = csv_rows(text, separator).into_iter();
    let columns: HashMap<usize, Column> = rows
        .next()
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter_map(|(index, heading)| Some((index, column(heading)?)))
        .collect();
    if !columns
        .values()
        .any(|kind| matches!(kind, Column::Email | Column::Phone))
    {
        bail!(
            "Snail found no contacts in that file. A CSV file needs a first row that names its columns, with one for email addresses."
        );
    }
    Ok(rows
        .map(|row| {
            let mut contact = Contact::default();
            let (mut given, mut family) = (None, None);
            for (index, value) in row.into_iter().enumerate() {
                if value.trim().is_empty() {
                    continue;
                }
                // Google puts several values of one label into a cell.
                let values = || value.split(" ::: ").map(str::to_owned);
                match columns.get(&index) {
                    Some(Column::Name) => contact.name = Some(value),
                    Some(Column::Given) => given = Some(value),
                    Some(Column::Family) => family = Some(value),
                    Some(Column::Email) => contact.emails.extend(values()),
                    Some(Column::Phone) => contact.phones.extend(values()),
                    Some(Column::Note) => contact.note = Some(value),
                    None => {}
                }
            }
            contact.name = contact.name.or_else(|| join_name(given, family));
            contact
        })
        .collect())
}

/// RFC 4180 rows: quoted cells may hold separators, doubled quotes and line breaks.
fn csv_rows(text: &str, separator: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let (mut row, mut cell, mut quoted) = (Vec::new(), String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            '"' if cell.is_empty() => quoted = true,
            _ if quoted => cell.push(ch),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            _ if ch == separator => row.push(std::mem::take(&mut cell)),
            _ => cell.push(ch),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thunderbird_google_and_outlook_csv_are_read() {
        let thunderbird = "First Name,Last Name,Display Name,Nickname,Primary Email,Secondary Email,Screen Name,Work Phone,Home Phone,Fax Number,Pager Number,Mobile Number,Notes\r\n\
            Ada,Lovelace,\"Lovelace, Ada\",,ada@example.test,ada@home.test,,+1 555 1,,+1 555 9,,+1 555 2,\"Met in\nLondon \"\"1843\"\"\"\r\n\
            Bob,Stone,,,bob@example.test,,,,,,,,\r\n,,,,,,,,,,,,\r\n";
        let people = parse_address_book(thunderbird.as_bytes()).unwrap();
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].name.as_deref(), Some("Lovelace, Ada"));
        assert_eq!(people[0].emails, ["ada@example.test", "ada@home.test"]);
        assert_eq!(people[0].phones, ["+1 555 1", "+1 555 2"]);
        assert_eq!(people[0].note.as_deref(), Some("Met in\nLondon \"1843\""));
        assert_eq!(people[1].name.as_deref(), Some("Bob Stone"));

        let google = "First Name,Last Name,Notes,E-mail 1 - Label,E-mail 1 - Value,Phone 1 - Label,Phone 1 - Value\nCy,Young,,* Work,cy@a.test ::: cy@b.test,Mobile,555\n";
        let people = parse_address_book(google.as_bytes()).unwrap();
        assert_eq!(people[0].emails, ["cy@a.test", "cy@b.test"]);
        assert_eq!(people[0].phones, ["555"]);

        // An older Outlook on a German Windows: semicolons and a Windows code page.
        let outlook = b"First Name;Last Name;E-mail Address;E-mail Display Name\nJ\xfcrgen;M;j@example.test;J (j@example.test)\n";
        let people = parse_address_book(outlook).unwrap();
        assert_eq!(people[0].name.as_deref(), Some("J\u{fc}rgen M"));
        assert_eq!(people[0].emails, ["j@example.test"]);

        assert!(parse_address_book(b"colour,size\nred,4\n").is_err());
        assert!(parse_address_book(b"").is_err());
    }

    #[test]
    fn several_cards_in_one_file_are_read_and_a_broken_one_is_skipped() {
        let cards = "BEGIN:VCARD\nVERSION:3.0\nFN:Ada\nEMAIL:ada@example.test\nNOTE:Two\\nlines\nEND:VCARD\n\
            BEGIN:VCARD\nVERSION:4.0\nFN:No Address\nTEL:+44 20\nEND:VCARD\n\
            BEGIN:VCARD\nVERSION:3.0\nEND:VCARD\n";
        let people = parse_address_book(cards.as_bytes()).unwrap();
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].note.as_deref(), Some("Two\nlines"));
        assert_eq!(people[1].phones, ["+44 20"]);
    }

    #[test]
    fn thunderbird_ldif_is_read_without_its_lists() {
        let ldif = "dn: cn=Ada,mail=ada@example.test\nobjectclass: person\ngivenName: Ada\nsn: Love\n lace\ncn:: QWRhIEzDtnZlbGFjZQ==\nmail: ada@example.test\nmozillaSecondEmail: ada@home.test\nmobile: 555\ndescription: A note\n\n\
            dn: cn=Friends\nobjectclass: groupOfNames\ncn: Friends\nmember: cn=Ada\n\n";
        let people = parse_address_book(ldif.as_bytes()).unwrap();
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].name.as_deref(), Some("Ada L\u{f6}velace"));
        assert_eq!(people[0].emails, ["ada@example.test", "ada@home.test"]);
        assert_eq!(people[0].note.as_deref(), Some("A note"));
    }
}
