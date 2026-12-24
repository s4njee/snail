//! Gmail over IMAP (backlogv2 S2.3), for people who can't use Snail's Google sign-in.
//!
//! Gmail shows one message in several folders: All Mail has everything, and each label is a folder
//! too. Snail stores a message once. All Mail serves as the Archive and holds only what is in no
//! other synced folder, and labels are read as tags from the message (`X-GM-LABELS`) and never
//! synced as folders.

use snail_core::labels::{MailboxKind, special_use};

use super::session::Connection;

/// The search criterion that keeps a folder to its own share of the mail, with a leading space.
pub fn only(conn: &Connection, kind: &str) -> &'static str {
    match kind {
        _ if !conn.caps.gmail => "",
        "archive" => r#" X-GM-RAW "-in:inbox -in:sent -in:drafts -in:chats""#,
        // Mail to yourself.
        "sent" => r#" X-GM-RAW "-in:inbox""#,
        _ => "",
    }
}

/// What to add to a `FETCH` so that it returns labels.
pub fn fetch_item(conn: &Connection) -> &'static str {
    if conn.caps.gmail { " X-GM-LABELS" } else { "" }
}

/// What a listed folder is, or `None` for one that only repeats other folders' mail.
pub(super) fn kind(name: &str, attributes: &[String]) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("INBOX") {
        return Some(MailboxKind::Inbox.as_str());
    }
    if let Some(kind) = special_use(attributes) {
        return Some(kind.as_str());
    }
    let has = |wanted: &str| attributes.iter().any(|a| a.eq_ignore_ascii_case(wanted));
    if has("\\All") {
        return Some(MailboxKind::Archive.as_str());
    }
    // Starred, Important and Chats, under names in the account's language.
    let system = ["[Gmail]/", "[Google Mail]/"]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    (!system).then_some("label")
}

/// A label the user made, from `X-GM-LABELS`. Gmail's own start with a backslash.
pub(super) fn label(raw: &str) -> Option<String> {
    let label = raw.replace("\\\\", "\\").replace("\\\"", "\"");
    (!label.is_empty() && !label.starts_with('\\')).then_some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmails_folders_in_any_language() {
        let kind = |name: &str, attributes: &[&str]| {
            let attributes: Vec<String> = attributes.iter().map(|a| a.to_string()).collect();
            super::kind(name, &attributes)
        };
        assert_eq!(kind("INBOX", &[]), Some("inbox"));
        assert_eq!(
            kind("[Gmail]/Alle Nachrichten", &["\\All"]),
            Some("archive")
        );
        assert_eq!(kind("[Gmail]/Gesendet", &["\\Sent"]), Some("sent"));
        assert_eq!(kind("[Gmail]/Markiert", &["\\Flagged"]), None);
        assert_eq!(kind("[Google Mail]/Wichtig", &["\\Important"]), None);
        // A label that happens to have a mailbox's name is still a label.
        assert_eq!(kind("Archive", &[]), Some("label"));
    }

    #[test]
    fn only_the_users_labels_count() {
        assert_eq!(label("\\\\Inbox"), None);
        assert_eq!(label("\\Sent"), None);
        assert_eq!(label("Work/Q1").as_deref(), Some("Work/Q1"));
        assert_eq!(label("say \\\"hi\\\"").as_deref(), Some("say \"hi\""));
    }
}
