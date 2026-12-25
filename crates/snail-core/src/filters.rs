//! Mail filters (backlogv2 S7.1): what a filter looks for and what it does. Plain "contains"
//! conditions that must all hold; no scripting, no patterns, and the first filter to match wins.
//! Pure: the store finds the messages and applies the result.

use anyhow::Context as _;
use serde_json::{Value, json};

/// Where a matching message goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterPlace {
    #[default]
    Stay,
    Folder(i64),
    Archive,
    Trash,
    /// The chosen folder no longer exists. The filter does nothing until it is given another.
    MissingFolder,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailFilter {
    /// 0 for a filter that has not been saved.
    pub id: i64,
    pub account: i64,
    pub enabled: bool,
    pub from: String,
    /// Matches `To` and `Cc`.
    pub to: String,
    pub subject: String,
    /// The `List-Id`, or the list's name.
    pub list: String,
    pub has_attachment: bool,
    pub place: FilterPlace,
    pub mark_read: bool,
    pub flag: bool,
    /// A tag or Gmail label to add, leaving the message where it is.
    pub tag: Option<i64>,
    /// No new-mail notification.
    pub quiet: bool,
    /// The matching rule Snail made in Gmail, when there is one.
    pub gmail_filter: Option<String>,
}

const MAX_CONDITION: usize = 500;

/// What can be compared without opening the message.
#[derive(Clone, Copy, Debug, Default)]
pub struct Envelope<'a> {
    pub from_name: &'a str,
    pub from_addr: &'a str,
    pub to: &'a str,
    pub subject: &'a str,
    pub has_attachment: bool,
}

/// What only the message's own headers say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    pub cc: String,
    pub list: String,
}

impl Headers {
    pub fn read(raw: &[u8]) -> Self {
        let cc = mail_parser::MessageParser::default()
            .parse_headers(raw)
            .and_then(|message| {
                message.cc().map(|people| {
                    people
                        .iter()
                        .map(|person| {
                            format!(
                                "{} <{}>",
                                person.name().unwrap_or_default(),
                                person.address().unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
            })
            .unwrap_or_default();
        let list = crate::newsletter::classify(raw)
            .map(|info| format!("{} <{}>", info.name.unwrap_or_default(), info.key))
            .unwrap_or_default();
        Self { cc, list }
    }
}

fn contains(text: &str, wanted: &str) -> bool {
    text.to_lowercase().contains(&wanted.trim().to_lowercase())
}

impl MailFilter {
    /// Tidy the conditions, and say what is wrong with a filter that would do nothing or would
    /// match everything.
    pub fn validated(mut self) -> anyhow::Result<Self> {
        for text in [
            &mut self.from,
            &mut self.to,
            &mut self.subject,
            &mut self.list,
        ] {
            *text = text.trim().to_owned();
            anyhow::ensure!(
                text.len() <= MAX_CONDITION && !text.contains(char::is_control),
                "One of the conditions is too long or contains a line break."
            );
        }
        anyhow::ensure!(
            self.has_attachment
                || [&self.from, &self.to, &self.subject, &self.list]
                    .iter()
                    .any(|text| !text.is_empty()),
            "Fill in at least one condition."
        );
        anyhow::ensure!(
            self.place != FilterPlace::MissingFolder,
            "Choose another folder. The one this filter used is gone."
        );
        anyhow::ensure!(
            self.place != FilterPlace::Stay
                || self.mark_read
                || self.flag
                || self.tag.is_some()
                || self.quiet,
            "Choose at least one thing for the filter to do."
        );
        Ok(self)
    }

    /// Whether every condition holds. `headers` is only read when the envelope alone cannot say.
    pub fn matches<'a>(
        &self,
        envelope: Envelope<'_>,
        headers: impl FnOnce() -> &'a Headers,
    ) -> bool {
        if self.place == FilterPlace::MissingFolder
            || (self.has_attachment && !envelope.has_attachment)
            || !(contains(envelope.from_addr, &self.from)
                || contains(envelope.from_name, &self.from))
            || !contains(envelope.subject, &self.subject)
        {
            return false;
        }
        let to = contains(envelope.to, &self.to);
        if to && self.list.is_empty() {
            return true;
        }
        let headers = headers();
        (to || contains(&headers.cc, &self.to)) && contains(&headers.list, &self.list)
    }

    /// The conditions in words: `from “shop@example.com” and has an attachment`.
    pub fn conditions(&self) -> String {
        let mut parts = Vec::new();
        for (label, text) in [
            ("from", &self.from),
            ("to", &self.to),
            ("subject", &self.subject),
            ("list", &self.list),
        ] {
            if !text.is_empty() {
                parts.push(format!("{label} contains “{text}”"));
            }
        }
        if self.has_attachment {
            parts.push("has an attachment".into());
        }
        parts.join(" and ")
    }

    /// This filter as a Gmail one. `label` is the Gmail label ID of the folder it files into.
    /// Gmail matches whole words where Snail matches any part of the text.
    pub fn gmail_rule(&self, label: Option<&str>, tag: Option<&str>) -> anyhow::Result<Value> {
        let mut criteria = serde_json::Map::new();
        let quoted = |text: &str| -> anyhow::Result<String> {
            anyhow::ensure!(
                !text.contains(['"', '(', ')', '{', '}']),
                "Gmail can’t match quotes or brackets. Take them out of the filter first."
            );
            Ok(if text.contains(char::is_whitespace) {
                format!("\"{text}\"")
            } else {
                text.to_owned()
            })
        };
        for (key, text) in [
            ("from", &self.from),
            ("to", &self.to),
            ("subject", &self.subject),
        ] {
            if !text.is_empty() {
                criteria.insert(key.into(), quoted(text)?.into());
            }
        }
        if !self.list.is_empty() {
            criteria.insert(
                "query".into(),
                format!("list:({})", quoted(&self.list)?).into(),
            );
        }
        if self.has_attachment {
            criteria.insert("hasAttachment".into(), true.into());
        }
        let mut add = Vec::new();
        let mut remove = Vec::new();
        match self.place {
            FilterPlace::Stay => {}
            FilterPlace::Folder(_) => {
                add.push(label.ok_or_else(|| {
                    anyhow::anyhow!("Gmail filters can only file mail into a label.")
                })?);
                remove.push("INBOX");
            }
            FilterPlace::Archive => remove.push("INBOX"),
            FilterPlace::Trash => add.push("TRASH"),
            FilterPlace::MissingFolder => anyhow::bail!("This filter’s folder is gone."),
        }
        if self.tag.is_some() {
            add.push(tag.context("This filter’s label is gone.")?);
        }
        if self.mark_read {
            remove.push("UNREAD");
        }
        if self.flag {
            add.push("STARRED");
        }
        anyhow::ensure!(
            !add.is_empty() || !remove.is_empty(),
            "Gmail has no filter that only skips the notification."
        );
        let mut action = serde_json::Map::new();
        if !add.is_empty() {
            action.insert("addLabelIds".into(), json!(add));
        }
        if !remove.is_empty() {
            action.insert("removeLabelIds".into(), json!(remove));
        }
        Ok(json!({ "criteria": criteria, "action": action }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> MailFilter {
        MailFilter {
            enabled: true,
            mark_read: true,
            ..Default::default()
        }
    }

    fn envelope() -> Envelope<'static> {
        Envelope {
            from_name: "Corner Shop",
            from_addr: "Orders@Shop.example",
            to: r#"[{"name":null,"address":"me+shop@example.com"}]"#,
            subject: "Your ÉTÉ order",
            has_attachment: false,
        }
    }

    #[test]
    fn every_condition_must_hold_and_case_does_not_matter() {
        let none = Headers::default();
        let check = |filter: &MailFilter| filter.matches(envelope(), || &none);
        assert!(check(&MailFilter {
            from: "shop.EXAMPLE".into(),
            to: "me+shop".into(),
            subject: "été".into(),
            ..filter()
        }));
        assert!(check(&MailFilter {
            from: "corner".into(),
            ..filter()
        }));
        assert!(!check(&MailFilter {
            from: "shop".into(),
            subject: "invoice".into(),
            ..filter()
        }));
        assert!(!check(&MailFilter {
            from: "shop".into(),
            has_attachment: true,
            ..filter()
        }));
        assert!(!check(&MailFilter {
            from: "shop".into(),
            place: FilterPlace::MissingFolder,
            ..filter()
        }));
    }

    #[test]
    fn cc_and_list_come_from_the_headers_and_only_when_needed() {
        let headers = Headers::read(
            b"From: a@b.example\r\nTo: x@b.example\r\nCc: Team <team@b.example>\r\n\
              List-Id: \"Rust news\" <news.rust.example>\r\nSubject: Hi\r\n\r\nHello",
        );
        assert!(
            MailFilter {
                to: "team@".into(),
                list: "news.rust".into(),
                ..filter()
            }
            .matches(envelope(), || &headers)
        );
        assert!(
            !MailFilter {
                list: "python".into(),
                ..filter()
            }
            .matches(envelope(), || &headers)
        );
        assert!(
            MailFilter {
                from: "shop".into(),
                ..filter()
            }
            .matches(envelope(), || panic!("the envelope is enough"))
        );
    }

    #[test]
    fn a_filter_needs_a_condition_and_something_to_do() {
        assert!(filter().validated().is_err());
        assert!(
            MailFilter {
                from: "  ".into(),
                ..filter()
            }
            .validated()
            .is_err()
        );
        assert!(
            MailFilter {
                from: "a".into(),
                mark_read: false,
                ..filter()
            }
            .validated()
            .is_err()
        );
        let saved = MailFilter {
            from: " a ".into(),
            ..filter()
        }
        .validated()
        .unwrap();
        assert_eq!(saved.from, "a");
    }

    #[test]
    fn gmail_rules_carry_the_same_conditions_and_actions() {
        let rule = MailFilter {
            from: "shop@example.com".into(),
            subject: "big sale".into(),
            list: "news.example".into(),
            has_attachment: true,
            place: FilterPlace::Folder(4),
            flag: true,
            ..filter()
        };
        assert_eq!(
            rule.gmail_rule(Some("Label_7"), None).unwrap(),
            json!({
                "criteria": {
                    "from": "shop@example.com",
                    "subject": "\"big sale\"",
                    "query": "list:(news.example)",
                    "hasAttachment": true
                },
                "action": {
                    "addLabelIds": ["Label_7", "STARRED"],
                    "removeLabelIds": ["INBOX", "UNREAD"]
                }
            })
        );
        assert!(rule.gmail_rule(None, None).is_err());
        let injected = MailFilter {
            from: "a\") OR (b".into(),
            ..filter()
        };
        assert!(injected.gmail_rule(None, None).is_err());
        let quiet = MailFilter {
            from: "a".into(),
            mark_read: false,
            quiet: true,
            ..filter()
        };
        assert!(quiet.gmail_rule(None, None).is_err());
    }
}
