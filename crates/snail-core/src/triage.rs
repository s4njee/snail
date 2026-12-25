//! Triage actions and their inverses (plan.md E8.4/E8.5/E8.7/E8.8). The action is applied locally
//! immediately (optimistic) and queued remotely; the payload carries enough previous state that an
//! undo can restore the row and either cancel the queued op or issue its inverse.

use serde::{Deserialize, Serialize};

/// The five fixed mailboxes (E8.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mailbox {
    Inbox,
    Sent,
    Drafts,
    Archive,
    Trash,
    Junk,
}

impl Mailbox {
    pub fn name(self) -> &'static str {
        match self {
            Mailbox::Inbox => "Inbox",
            Mailbox::Sent => "Sent",
            Mailbox::Drafts => "Drafts",
            Mailbox::Archive => "Archive",
            Mailbox::Trash => "Trash",
            Mailbox::Junk => "Junk",
        }
    }

    pub fn kind(self) -> &'static str {
        match self {
            Mailbox::Inbox => "inbox",
            Mailbox::Sent => "sent",
            Mailbox::Drafts => "drafts",
            Mailbox::Archive => "archive",
            Mailbox::Trash => "trash",
            Mailbox::Junk => "junk",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriageAction {
    Archive,
    Trash,
    Junk,
    NotJunk,
    /// The target and optional source are local mailbox ids, never foreign-account names.
    MoveTo {
        target: i64,
        source: Option<i64>,
    },
    MarkRead(bool),
    MarkFlagged(bool),
    /// Put a tag (or Gmail label) on the message where it is, or take it off. `tag` is the local
    /// mailbox id behind it.
    Tag {
        tag: i64,
        on: bool,
    },
    /// A move to an arbitrary named mailbox (IMAP folders; Gmail labels, E8.6).
    Move {
        mailbox: String,
    },
}

impl TriageAction {
    pub fn operation(&self) -> &'static str {
        match self {
            TriageAction::Archive => "archive",
            TriageAction::Trash => "trash",
            TriageAction::Junk => "junk",
            TriageAction::NotJunk => "not_junk",
            TriageAction::MoveTo { .. } => "move",
            TriageAction::MarkRead(_) => "mark_read",
            TriageAction::MarkFlagged(_) => "mark_flagged",
            TriageAction::Tag { .. } => "tag",
            TriageAction::Move { .. } => "move",
        }
    }
}

/// Everything an undo needs to put the row back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriagePayload {
    pub action: TriageAction,
    pub previous_mailbox: Option<String>,
    pub previous_unread: bool,
    pub previous_flagged: bool,
    /// Whether the message had the tag already. Absent for other actions and in older operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_tagged: Option<bool>,
}

impl TriagePayload {
    /// The action that puts back what this one changed, once the server has been told. An action
    /// that changed nothing (reading what was read) is repeated, not reversed.
    pub fn inverse(&self) -> Option<TriageAction> {
        match &self.action {
            TriageAction::MarkRead(_) => Some(TriageAction::MarkRead(!self.previous_unread)),
            TriageAction::MarkFlagged(_) => Some(TriageAction::MarkFlagged(self.previous_flagged)),
            TriageAction::Tag { tag, on } => Some(TriageAction::Tag {
                tag: *tag,
                on: self.previous_tagged.unwrap_or(!on),
            }),
            TriageAction::MoveTo {
                target,
                source: Some(source),
            } => Some(TriageAction::MoveTo {
                target: *source,
                source: Some(*target),
            }),
            _ => self
                .previous_mailbox
                .clone()
                .map(|mailbox| TriageAction::Move { mailbox }),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }

    pub fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips() {
        let payload = TriagePayload {
            action: TriageAction::Move {
                mailbox: "Work".into(),
            },
            previous_mailbox: Some("Inbox".into()),
            previous_unread: false,
            previous_flagged: true,
            previous_tagged: None,
        };
        assert_eq!(TriagePayload::from_json(&payload.to_json()), Some(payload));
    }
}
