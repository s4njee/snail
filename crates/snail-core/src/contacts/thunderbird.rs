//! Thunderbird's own address book file (backlogv2 S6.1).

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;

use super::{Contact, parse_address_book};

/// Everyone in an `abook.sqlite`.
pub fn thunderbird_book(path: &Path) -> Result<Vec<Contact>> {
    let conn = rusqlite::Connection::open(path)?;
    let mut statement = conn.prepare("SELECT card, name, value FROM properties ORDER BY card")?;
    let mut rows = statement.query([])?;
    let mut cards: Vec<(String, HashMap<String, String>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let card: String = row.get(0)?;
        // Flags and counts are kept beside the text; they are not needed.
        let (Ok(name), Ok(value)) = (row.get(1), row.get(2)) else {
            continue;
        };
        if cards.last().is_none_or(|(last, _)| *last != card) {
            cards.push((card, HashMap::new()));
        }
        if let Some((_, values)) = cards.last_mut() {
            values.insert(name, value);
        }
    }
    Ok(cards
        .into_iter()
        .filter_map(|(_, values)| contact(values))
        .collect())
}

fn contact(mut values: HashMap<String, String>) -> Option<Contact> {
    // Since Thunderbird 102 the whole card is a vCard; before, one row for each field.
    if let Some(card) = values.remove("_vCard") {
        return parse_address_book(card.as_bytes()).ok()?.pop();
    }
    let mut take = |key: &str| values.remove(key).filter(|value| !value.is_empty());
    let mut contact = Contact {
        name: take("DisplayName").or_else(|| {
            let parts: Vec<_> = [take("FirstName"), take("LastName")]
                .into_iter()
                .flatten()
                .collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        }),
        emails: ["PrimaryEmail", "SecondEmail"]
            .into_iter()
            .filter_map(&mut take)
            .collect(),
        phones: ["CellularNumber", "HomePhone", "WorkPhone"]
            .into_iter()
            .filter_map(&mut take)
            .collect(),
        note: take("Notes"),
        ..Default::default()
    };
    contact.normalize();
    (!contact.is_empty()).then_some(contact)
}
