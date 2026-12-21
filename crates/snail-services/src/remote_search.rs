//! One-off, read-only server searches. Results and opened originals are never put in the store.

use anyhow::{Result, ensure};
use snail_core::store::{MailboxRow, SearchQuery, SmartMailbox};

pub const PAGE_SIZE: usize = 36;
pub const MAX_OPEN_BYTES: usize = 64 * 1024 * 1024;
const MAX_QUERY_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Gmail,
    ICloud,
}
impl Provider {
    pub fn for_kind(kind: &str) -> Option<Self> {
        match kind {
            "gmail" => Some(Self::Gmail),
            "icloud" => Some(Self::ICloud),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Gmail => "Gmail",
            Self::ICloud => "iCloud",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub account: i64,
    pub address: String,
    pub provider: Provider,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Gmail(String),
    ICloud {
        folder: String,
        uidvalidity: u32,
        uid: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub key: Key,
    pub subject: Option<String>,
    pub from: Option<String>,
    pub epoch: Option<i64>,
    pub folder: Option<String>,
}

#[derive(Default)]
pub struct Listing {
    pub hits: Vec<Hit>,
    /// Only Gmail provides a server cursor. iCloud is a bounded sample of metadata.
    pub next: Option<String>,
    pub limited: bool,
}

pub struct Opened {
    pub bytes: Vec<u8>,
    pub provider: Provider,
    pub received_gmail: bool,
}

fn text(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(1024)
        .collect::<String>()
}

fn quoted_gmail(value: &str) -> String {
    let value = text(value).replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{value}\"")
}

pub fn unsupported(criteria: &SearchQuery, provider: Provider) -> Option<&'static str> {
    if matches!(
        criteria.smart,
        Some(SmartMailbox::Blocked | SmartMailbox::Snoozed | SmartMailbox::FollowUp)
    ) {
        Some("This mailbox is available only in Snail.")
    } else if criteria.has_attachment && provider == Provider::ICloud {
        Some("iCloud search can’t filter by attachments. Remove that filter to search iCloud.")
    } else if matches!((criteria.after,criteria.before),(Some(after),Some(before)) if after>=before)
    {
        Some("The end date must be after the start date.")
    } else {
        None
    }
}

fn validate(query: &SearchQuery, provider: Provider) -> Result<()> {
    if let Some(why) = unsupported(query, provider) {
        anyhow::bail!("{why}");
    }
    let words = [
        &query.terms,
        &query.phrases,
        &query.from,
        &query.to,
        &query.subject,
        &query.participants,
    ];
    ensure!(
        words
            .iter()
            .flat_map(|part| part.iter())
            .map(String::len)
            .sum::<usize>()
            <= MAX_QUERY_BYTES,
        "This search is too long to send to the server."
    );
    ensure!(
        words
            .iter()
            .flat_map(|part| part.iter())
            .all(|s| !s.chars().any(char::is_control)),
        "This search contains an invalid character."
    );
    Ok(())
}

pub struct GmailQuery {
    pub query: String,
    pub label: Option<String>,
    pub include_trash_spam: bool,
}

pub fn gmail_query(
    criteria: &SearchQuery,
    folder: Option<&MailboxRow>,
    label: Option<&str>,
) -> Result<GmailQuery> {
    validate(criteria, Provider::Gmail)?;
    let mut terms = Vec::new();
    for (field, values) in [
        ("", &criteria.terms),
        ("", &criteria.phrases),
        ("from:", &criteria.from),
        ("to:", &criteria.to),
        ("subject:", &criteria.subject),
    ] {
        terms.extend(
            values
                .iter()
                .map(|value| format!("{field}{}", quoted_gmail(value))),
        );
    }
    if let Some(unread) = criteria.unread {
        terms.push(if unread { "is:unread" } else { "is:read" }.into());
    }
    if criteria.quick_unread && criteria.unread != Some(true) {
        terms.push("is:unread".into());
    }
    if let Some(starred) = criteria.starred {
        terms.push(if starred { "is:starred" } else { "-is:starred" }.into());
    }
    if (criteria.flagged_only || criteria.smart == Some(SmartMailbox::Flagged))
        && criteria.starred != Some(true)
    {
        terms.push("is:starred".into());
    }
    if criteria.has_attachment {
        terms.push("has:attachment".into());
    }
    if let Some(after) = criteria.after {
        terms.push(format!("after:{}", after.saturating_sub(1)));
    }
    if let Some(before) = criteria.before {
        terms.push(format!("before:{before}"));
    }
    if !criteria.participants.is_empty() {
        let alternatives = criteria
            .participants
            .iter()
            .flat_map(|address| {
                let address = quoted_gmail(address);
                ["from", "to", "cc", "bcc"]
                    .into_iter()
                    .map(move |field| format!("{field}:{address}"))
            })
            .collect::<Vec<_>>();
        terms.push(format!("{{{}}}", alternatives.join(" ")));
    }

    let mut scope = label.map(str::to_owned);
    let mut include_trash_spam = false;
    if let Some(folder) = folder {
        match folder.kind.as_str() {
            "trash" => {
                scope = Some("TRASH".into());
                include_trash_spam = true;
            }
            "junk" | "spam" => {
                scope = Some("SPAM".into());
                include_trash_spam = true;
            }
            "inbox" => scope = Some("INBOX".into()),
            "sent" => scope = Some("SENT".into()),
            "drafts" => scope = Some("DRAFT".into()),
            "archive" => {
                scope = None;
                terms.push("-in:inbox -in:sent -in:drafts".into());
            }
            "all" => scope = None,
            _ => ensure!(
                scope.is_some(),
                "This mailbox has no searchable Gmail label."
            ),
        }
    }
    if criteria.smart == Some(SmartMailbox::Inboxes) {
        if scope.as_deref().is_some_and(|label| label != "INBOX") {
            terms.push("in:inbox".into());
        } else {
            scope = Some("INBOX".into());
        }
    }
    Ok(GmailQuery {
        query: terms.join(" "),
        label: scope,
        include_trash_spam,
    })
}

pub fn imap_query(criteria: &SearchQuery) -> Result<String> {
    use crate::imap::session::{imap_date, quote};
    validate(criteria, Provider::ICloud)?;
    let mut keys = Vec::new();
    for (key, values) in [
        ("TEXT", &criteria.terms),
        ("TEXT", &criteria.phrases),
        ("FROM", &criteria.from),
        ("TO", &criteria.to),
        ("SUBJECT", &criteria.subject),
    ] {
        keys.extend(values.iter().map(|value| format!("{key} {}", quote(value))));
    }
    if let Some(unread) = criteria.unread {
        keys.push(if unread { "UNSEEN" } else { "SEEN" }.into());
    }
    if criteria.quick_unread && criteria.unread != Some(true) {
        keys.push("UNSEEN".into());
    }
    if let Some(starred) = criteria.starred {
        keys.push(if starred { "FLAGGED" } else { "UNFLAGGED" }.into());
    }
    if (criteria.flagged_only || criteria.smart == Some(SmartMailbox::Flagged))
        && criteria.starred != Some(true)
    {
        keys.push("FLAGGED".into());
    }
    // IMAP's SINCE/BEFORE compare calendar days at the server. Search one day on either side
    // to allow for offsets, then test the exact epoch on FETCH metadata.
    if let Some(after) = criteria.after {
        keys.push(format!("SINCE {}", imap_date(after.saturating_sub(86400))));
    }
    if let Some(before) = criteria.before {
        keys.push(format!(
            "BEFORE {}",
            imap_date(before.saturating_add(2 * 86400))
        ));
    }
    if !criteria.participants.is_empty() {
        let mut alternatives = criteria.participants.iter().flat_map(|address| {
            let address = quote(address);
            ["FROM", "TO", "CC", "BCC"]
                .into_iter()
                .map(move |field| format!("{field} {address}"))
        });
        if let Some(first) = alternatives.next() {
            // OR has exactly two operands. Keep the tree balanced so a contact with several
            // aliases does not create a deeply nested IMAP search expression.
            let mut branches = vec![first];
            branches.extend(alternatives);
            while branches.len() > 1 {
                branches = branches
                    .chunks(2)
                    .map(|pair| {
                        if pair.len() == 2 {
                            format!("(OR {} {})", pair[0], pair[1])
                        } else {
                            pair[0].clone()
                        }
                    })
                    .collect();
            }
            keys.extend(branches);
        }
    }
    if keys.is_empty() {
        keys.push("ALL".into());
    }
    let expression = keys.join(" ");
    Ok(if expression.is_ascii() {
        expression
    } else {
        format!("CHARSET UTF-8 {expression}")
    })
}

pub fn within_dates(criteria: &SearchQuery, date: Option<i64>) -> bool {
    criteria
        .after
        .is_none_or(|after| date.is_some_and(|date| date >= after))
        && criteria
            .before
            .is_none_or(|before| date.is_some_and(|date| date < before))
}

/// A criterion scoped by explicit name rather than a local folder id applies to every account.
/// An id, however, can only be resolved against its own account.
pub fn scope_folder<'a>(
    criteria: &SearchQuery,
    folders: &'a [MailboxRow],
) -> Option<&'a MailboxRow> {
    if let Some(name) = &criteria.mailbox {
        folders
            .iter()
            .find(|folder| folder.name.eq_ignore_ascii_case(name) && folder.kind != "outbox")
    } else {
        criteria.mailbox_id.and_then(|id| {
            folders
                .iter()
                .find(|folder| folder.id == id && folder.kind != "outbox")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmail_maps_filters_and_quotes_unknown_operators_as_text() {
        let criteria = SearchQuery {
            terms: vec!["is:spam".into()],
            phrases: vec!["expense report".into()],
            from: vec!["alice@example.test".into()],
            subject: vec!["July".into()],
            unread: Some(true),
            has_attachment: true,
            after: Some(1751328000),
            before: Some(1754006400),
            participants: vec!["alias@example.test".into()],
            ..Default::default()
        };
        let query = gmail_query(&criteria, None, Some("Label_77")).unwrap();
        assert_eq!(
            query.query,
            r#""is:spam" "expense report" from:"alice@example.test" subject:"July" is:unread has:attachment after:1751327999 before:1754006400 {from:"alias@example.test" to:"alias@example.test" cc:"alias@example.test" bcc:"alias@example.test"}"#
        );
        assert_eq!(query.label.as_deref(), Some("Label_77"));
        assert!(!query.include_trash_spam);
    }

    #[test]
    fn imap_escapes_values_and_does_not_silently_relax_unsupported_filters() {
        let mut criteria = SearchQuery {
            subject: vec!["a \"quote\" \\ test".into()],
            unread: Some(false),
            starred: Some(true),
            ..Default::default()
        };
        assert_eq!(
            imap_query(&criteria).unwrap(),
            r#"SUBJECT "a \"quote\" \\ test" SEEN FLAGGED"#
        );
        criteria.subject = vec!["résumé".into()];
        assert!(imap_query(&criteria).unwrap().starts_with("CHARSET UTF-8 "));
        criteria.subject = vec!["abc\r\nUID FETCH".into()];
        assert!(imap_query(&criteria).is_err());
        criteria.subject.clear();
        criteria.has_attachment = true;
        assert!(imap_query(&criteria).is_err());
    }

    #[test]
    fn exact_date_check_does_not_drop_the_inclusive_bound() {
        let criteria = SearchQuery {
            after: Some(10),
            before: Some(20),
            ..Default::default()
        };
        assert!(within_dates(&criteria, Some(10)));
        assert!(!within_dates(&criteria, Some(20)));
        assert!(!within_dates(&criteria, None));
    }
}
