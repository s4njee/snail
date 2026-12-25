//! Tags on IMAP mail (backlogv2 S7.3): a tag is an IMAP keyword on the message, so other clients
//! see it. Thunderbird's five built-in tags carry fixed keywords and are known here by name.

/// Thunderbird's built-in tags: keyword, name and colour, in its own order.
pub const BUILT_IN: [(&str, &str, u32); 5] = [
    ("$label1", "Important", 0xFF0000),
    ("$label2", "Work", 0xFF9900),
    ("$label3", "Personal", 0x009900),
    ("$label4", "To Do", 0x3333FF),
    ("$label5", "Later", 0x993399),
];

/// Colours for other tags, chosen by keyword so a tag looks the same on every computer.
const OTHER: [u32; 6] = [0x1F8A9E, 0xB05A2C, 0x5C7A29, 0xA83268, 0x6A5ACD, 0x7A6A53];

/// Keywords that mail programs set for themselves. Any other `$` keyword is one too.
const NOT_TAGS: [&str; 8] = [
    "junk",
    "nonjunk",
    "notjunk",
    "junkrecorded",
    "forwarded",
    "redirected",
    "old",
    "receipthandled",
];

fn built_in(keyword: &str) -> Option<&'static (&'static str, &'static str, u32)> {
    BUILT_IN
        .iter()
        .find(|(key, ..)| key.eq_ignore_ascii_case(keyword))
}

/// Whether an IMAP flag is a tag somebody gave the message.
pub fn is_tag(flag: &str) -> bool {
    built_in(flag).is_some()
        || !(flag.starts_with(['\\', '$'])
            || NOT_TAGS.iter().any(|name| name.eq_ignore_ascii_case(flag)))
}

/// Marks a Gmail label read over IMAP among a message's keywords. A keyword has no spaces.
const LABEL: &str = "label ";

/// The key of a Gmail label, from its IMAP folder name.
pub fn label_key(wire: &str) -> String {
    format!("{LABEL}{wire}")
}

/// The IMAP folder name of a Gmail label, when the key is one.
pub fn label_name(key: &str) -> Option<&str> {
    key.strip_prefix(LABEL)
}

/// Keywords have no case (RFC 9051 2.3.2), so Snail keeps one spelling. Labels do.
pub fn normalize(keyword: &str) -> String {
    if label_name(keyword).is_some() {
        return keyword.to_owned();
    }
    keyword.to_ascii_lowercase()
}

/// How a keyword is shown.
pub fn name(keyword: &str) -> String {
    match built_in(keyword) {
        Some((_, name, _)) => (*name).to_owned(),
        None => {
            let name = keyword.replace('_', " ");
            let mut letters = name.chars();
            match letters.next() {
                Some(first) => first.to_uppercase().chain(letters).collect(),
                None => name,
            }
        }
    }
}

pub fn colour(keyword: &str) -> u32 {
    match built_in(keyword) {
        Some((_, _, colour)) => *colour,
        None => {
            let sum = keyword
                .bytes()
                .fold(0_usize, |sum, byte| sum.wrapping_mul(31) + byte as usize);
            OTHER[sum % OTHER.len()]
        }
    }
}

/// The keyword for a tag the user names, the way Thunderbird makes one: lower case, with `_` for
/// what a keyword cannot contain. `None` when nothing usable is left.
pub fn keyword(name: &str) -> Option<String> {
    if let Some((key, ..)) = BUILT_IN
        .iter()
        .find(|(_, built_in, _)| built_in.eq_ignore_ascii_case(name.trim()))
    {
        return Some((*key).to_owned());
    }
    let keyword: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|letter| match letter {
            '(' | ')' | '{' | '%' | '*' | '"' | '\\' | ']' | '/' | '<' | '>' | ' ' | '$' => '_',
            letter if letter.is_ascii_graphic() => letter,
            _ => '_',
        })
        .take(64)
        .collect();
    (keyword.chars().any(|letter| letter.is_ascii_alphanumeric()) && is_tag(&keyword))
        .then_some(keyword)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thunderbirds_tags_have_names_and_program_flags_are_not_tags() {
        assert_eq!(name("$Label1"), "Important");
        assert_eq!(name("trip_to_rome"), "Trip to rome");
        assert!(is_tag("$label5") && is_tag("receipts"));
        for flag in [
            "\\Seen",
            "$Forwarded",
            "$MDNSent",
            "NonJunk",
            "Junk",
            "$label9",
        ] {
            assert!(!is_tag(flag), "{flag}");
        }
    }

    #[test]
    fn a_named_tag_becomes_a_keyword_a_server_accepts() {
        assert_eq!(keyword(" Trip to Rome ").as_deref(), Some("trip_to_rome"));
        assert_eq!(keyword("work").as_deref(), Some("$label2"));
        assert_eq!(keyword("a\"b(c)\r\nd").as_deref(), Some("a_b_c___d"));
        assert_eq!(keyword("$$"), None);
        assert_eq!(keyword("Junk"), None);
        assert_eq!(keyword("日本"), None);
    }
}
