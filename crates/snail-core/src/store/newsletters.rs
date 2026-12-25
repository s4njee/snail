//! Newsletters read in Feeds (backlog-rss R9): which messages are from a list, and Feeds sources
//! that mirror a list's mail as articles.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::{NewFeedItem, Store};
use crate::mime::{self, Body};
use crate::newsletter;
use crate::triage::TriageAction;

/// Mailboxes whose messages never become articles.
const SKIPPED_KINDS: &str = "'trash', 'junk', 'drafts', 'sent'";
/// Messages mirrored per newsletter in one pass; the rest follow on the next.
const MIRROR_BATCH: u32 = 200;

/// A newsletter as Mail and Feeds show it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Newsletter {
    pub key: String,
    /// The list's name, else the sender's, else its address.
    pub name: String,
    pub from_addr: Option<String>,
    /// From its newest issue: `List-Unsubscribe` targets, and whether one-click POST is offered.
    pub unsubscribe: Vec<String>,
    pub one_click: bool,
    /// Issues in the store.
    pub messages: i64,
    /// The Feeds source reading it, when there is one.
    pub feed_id: Option<i64>,
}

/// What one mirror pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailFeedSync {
    pub new_items: usize,
    pub archived: usize,
}

impl Store {
    /// Look at up to `limit` messages not yet classified (newest first), from their cached
    /// headers. Returns how many were looked at; 0 means every message has been.
    pub fn index_mail_lists(&self, limit: u32) -> Result<usize> {
        let pending: Vec<(i64, String)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT m.id, m.raw_hash FROM message m
                 LEFT JOIN message_list l ON l.message_id = m.id
                 WHERE l.message_id IS NULL AND m.raw_hash IS NOT NULL
                 ORDER BY m.id DESC LIMIT ?1",
            )?;
            let rows = statement
                .query_map([limit], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        self.classify_messages(&pending)
    }

    /// Classify these messages and record the result, list or not.
    fn classify_messages(&self, pending: &[(i64, String)]) -> Result<usize> {
        if pending.is_empty() {
            return Ok(0);
        }
        // Parsing happens outside the transaction; a raw body the cache lost counts as "not a
        // list" rather than being retried for ever.
        let classified: Vec<(i64, Option<newsletter::ListInfo>)> = pending
            .iter()
            .map(|(id, hash)| {
                let info = self
                    .cache()
                    .get(hash)
                    .ok()
                    .flatten()
                    .and_then(|raw| newsletter::classify(&raw));
                (*id, info)
            })
            .collect();
        self.transaction(|tx| {
            let mut insert = tx.prepare(
                "INSERT OR REPLACE INTO message_list
                     (message_id, list_key, list_name, unsubscribe, one_click)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (id, info) in &classified {
                let unsubscribe = info
                    .as_ref()
                    .filter(|info| !info.unsubscribe.is_empty())
                    .and_then(|info| serde_json::to_string(&info.unsubscribe).ok());
                insert.execute(params![
                    id,
                    info.as_ref().map(|info| info.key.as_str()),
                    info.as_ref().and_then(|info| info.name.as_deref()),
                    unsubscribe,
                    info.as_ref().is_some_and(|info| info.one_click) as i64,
                ])?;
            }
            Ok(())
        })?;
        Ok(classified.len())
    }

    /// The newsletter a message belongs to, if any (R9.1).
    /// A message the background pass has not reached yet is classified now.
    pub fn newsletter_for_message(&self, message_id: i64) -> Result<Option<Newsletter>> {
        let lookup = |store: &Store| -> Result<Option<Option<String>>> {
            store.with_db(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT list_key FROM message_list WHERE message_id = ?1",
                        [message_id],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
        };
        let key = match lookup(self)? {
            Some(key) => key,
            None => {
                let raw_hash: Option<String> = self.with_db(|conn| {
                    Ok(conn
                        .query_row(
                            "SELECT raw_hash FROM message WHERE id = ?1",
                            [message_id],
                            |row| row.get(0),
                        )
                        .optional()?
                        .flatten())
                })?;
                let Some(raw_hash) = raw_hash else {
                    return Ok(None);
                };
                self.classify_messages(&[(message_id, raw_hash)])?;
                lookup(self)?.flatten()
            }
        };
        let Some(key) = key else {
            return Ok(None);
        };
        let Some(mut summary) = self.newsletter(&key)? else {
            return Ok(None);
        };
        // The issue being read supplies the unsubscribe address/token. Another issue with the
        // same List-ID might have been delivered to a different account.
        let headers = self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT unsubscribe,one_click FROM message_list WHERE message_id=?1",
                    [message_id],
                    |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?)
        })?;
        let Some((targets, one_click)) = headers else {
            return Ok(None);
        };
        summary.unsubscribe = targets
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        summary.one_click = one_click;
        Ok(Some(summary))
    }

    /// A newsletter by its list key.
    pub fn newsletter(&self, key: &str) -> Result<Option<Newsletter>> {
        self.with_db(|conn| {
            let newest = conn
                .query_row(
                    "SELECT l.list_name, m.from_name, m.from_addr, l.unsubscribe, l.one_click,
                            (SELECT count(*) FROM message_list WHERE list_key = ?1),
                            (SELECT id FROM feed WHERE mail_list = ?1)
                     FROM message_list l JOIN message m ON m.id = l.message_id
                     WHERE l.list_key = ?1 ORDER BY m.date DESC, m.id DESC LIMIT 1",
                    [key],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, Option<i64>>(6)?,
                        ))
                    },
                )
                .optional()?;
            Ok(newest.map(
                |(list_name, from_name, from_addr, unsubscribe, one_click, messages, feed_id)| {
                    let name = list_name
                        .or(from_name)
                        .filter(|name| !name.trim().is_empty())
                        .or_else(|| from_addr.clone())
                        .unwrap_or_else(|| key.trim_start_matches("from:").to_string());
                    Newsletter {
                        key: key.to_string(),
                        name,
                        from_addr,
                        unsubscribe: unsubscribe
                            .and_then(|json| serde_json::from_str(&json).ok())
                            .unwrap_or_default(),
                        one_click: one_click != 0,
                        messages,
                        feed_id,
                    }
                },
            ))
        })
    }

    /// Start reading a newsletter in Feeds (R9.2). Its pictures stay off until asked for, as in
    /// Mail. Returns the source's id; an existing one is reused.
    pub fn create_mail_feed(
        &self,
        key: &str,
        name: &str,
        folder_id: Option<i64>,
        now: i64,
    ) -> Result<i64> {
        self.with_db(|conn| {
            if let Some(id) = conn
                .query_row("SELECT id FROM feed WHERE mail_list = ?1", [key], |row| {
                    row.get(0)
                })
                .optional()?
            {
                return Ok(id);
            }
            conn.execute(
                "INSERT INTO feed (url, custom_title, folder_id, mail_list, load_images,
                     created_at, next_fetch_at)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, 0)",
                params![format!("mail:{key}"), name, folder_id, key, now],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Mirror new issues into every mail-backed source, archiving them from the Inbox where the
    /// source says so. Issues already read in Mail arrive read.
    pub fn sync_mail_feeds(&self, now: i64) -> Result<MailFeedSync> {
        let feeds: Vec<(i64, String, bool, i64)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, mail_list, mail_archive, mail_through FROM feed
                 WHERE mail_list IS NOT NULL",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get::<_, i64>(2)? != 0,
                        row.get(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        let mut total = MailFeedSync::default();
        for (feed_id, key, archive, mut through) in feeds {
            loop {
                let batch = self.mail_issues(&key, through)?;
                let Some(last) = batch.last().map(|issue| issue.id) else {
                    break;
                };
                let done = (batch.len() as u32) < MIRROR_BATCH;
                let items: Vec<NewFeedItem> =
                    batch.iter().map(|issue| self.issue_item(issue)).collect();
                let applied = self.apply_feed_items(feed_id, &items, now)?;
                total.new_items += applied.new_items;
                self.transaction(|tx| {
                    for issue in &batch {
                        tx.execute(
                            "UPDATE feed_item SET mail_message_id = ?3,
                                 read = CASE WHEN ?4 THEN read ELSE 1 END,
                                 read_at = CASE WHEN ?4 THEN read_at ELSE COALESCE(read_at, ?5) END
                             WHERE feed_id = ?1 AND item_key = ?2 AND mail_message_id IS NULL",
                            params![feed_id, issue_key(issue.id), issue.id, issue.unread, now],
                        )?;
                    }
                    tx.execute(
                        "UPDATE feed SET mail_through = ?2, last_fetch_at = ?3,
                             last_success_at = ?3,
                             last_new_item_at = CASE WHEN ?4 > 0 THEN ?3 ELSE last_new_item_at END
                         WHERE id = ?1",
                        params![feed_id, last, now, applied.new_items as i64],
                    )?;
                    Ok(())
                })?;
                through = last;
                if archive {
                    total.archived += self.archive_mirrored(feed_id, now)?;
                }
                if done {
                    break;
                }
            }
        }
        if total.new_items > 0 {
            log::info!(
                "feeds: mirrored {} newsletter issue(s), archived {}",
                total.new_items,
                total.archived
            );
        }
        Ok(total)
    }

    /// Turn "archive from the Inbox" on or off for a mail-backed source (R9.2). On archives
    /// the issues already in Feeds that are still in the Inbox; off puts back every one this
    /// source archived. Returns how many messages moved.
    pub fn set_mail_feed_archive(&self, feed_id: i64, on: bool, now: i64) -> Result<usize> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE feed SET mail_archive = ?2 WHERE id = ?1 AND mail_list IS NOT NULL",
                params![feed_id, on as i64],
            )?;
            Ok(())
        })?;
        if on {
            self.archive_mirrored(feed_id, now)
        } else {
            self.restore_mail_archives(feed_id, now)
        }
    }

    /// Undo every archive this source made whose message is still in the Archive, so leaving
    /// a newsletter's Feeds source puts its mail back where it was.
    pub fn restore_mail_archives(&self, feed_id: i64, now: i64) -> Result<usize> {
        let ops: Vec<(i64, i64, Option<String>)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT i.id, i.mail_op, b.kind FROM feed_item i
                 JOIN message m ON m.id = i.mail_message_id
                 LEFT JOIN mailbox b ON b.id = m.mailbox_id
                 WHERE i.feed_id = ?1 AND i.mail_op IS NOT NULL",
            )?;
            let rows = statement
                .query_map([feed_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        let mut restored = 0;
        for (item_id, op, kind) in ops {
            // Moved again since (filed elsewhere, deleted): that was the user's doing; keep it.
            if kind.as_deref() == Some("archive") {
                self.undo_triage(op, now)?;
                restored += 1;
            }
            self.with_db(|conn| {
                conn.execute(
                    "UPDATE feed_item SET mail_op = NULL WHERE id = ?1",
                    [item_id],
                )?;
                Ok(())
            })?;
        }
        Ok(restored)
    }

    /// Archive this source's issues that are still in an Inbox, keeping each op for undo.
    fn archive_mirrored(&self, feed_id: i64, now: i64) -> Result<usize> {
        let inbox: Vec<(i64, i64)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT i.id, i.mail_message_id FROM feed_item i
                 JOIN message m ON m.id = i.mail_message_id
                 JOIN mailbox b ON b.id = m.mailbox_id
                 WHERE i.feed_id = ?1 AND i.mail_op IS NULL AND b.kind = 'inbox'",
            )?;
            let rows = statement
                .query_map([feed_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        for (item_id, message_id) in &inbox {
            let key = format!("feeds-archive:{message_id}:{now}");
            let op = self.apply_triage(*message_id, &TriageAction::Archive, &key, now)?;
            self.with_db(|conn| {
                conn.execute(
                    "UPDATE feed_item SET mail_op = ?2 WHERE id = ?1",
                    params![item_id, op],
                )?;
                Ok(())
            })?;
        }
        Ok(inbox.len())
    }

    /// The next issues of a list after message `through`, oldest first.
    fn mail_issues(&self, key: &str, through: i64) -> Result<Vec<Issue>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT m.id, m.subject, m.from_name, m.date, m.raw_hash, m.preview, m.unread
                 FROM message_list l JOIN message m ON m.id = l.message_id
                 LEFT JOIN mailbox b ON b.id = m.mailbox_id
                 WHERE l.list_key = ?1 AND m.id > ?2
                   AND COALESCE(b.kind, '') NOT IN ({SKIPPED_KINDS})
                 ORDER BY m.id LIMIT ?3"
            ))?;
            let rows = statement
                .query_map(params![key, through, MIRROR_BATCH], |row| {
                    Ok(Issue {
                        id: row.get(0)?,
                        subject: row.get(1)?,
                        from_name: row.get(2)?,
                        date: row.get(3)?,
                        raw_hash: row.get(4)?,
                        preview: row.get(5)?,
                        unread: row.get::<_, i64>(6)? != 0,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// An issue as an article: its HTML body as Mail would show it, or its text as paragraphs.
    fn issue_item(&self, issue: &Issue) -> NewFeedItem {
        let body = issue
            .raw_hash
            .as_deref()
            .and_then(|hash| self.cache().get(hash).ok().flatten())
            .and_then(|raw| mime::parse_raw(&raw).ok())
            .and_then(|parsed| match parsed.body {
                Body::Html(html) => Some(html),
                Body::Text(text) => Some(text_to_html(&text)),
                Body::None => None,
            })
            .or_else(|| issue.preview.as_deref().map(text_to_html));
        NewFeedItem {
            key: issue_key(issue.id),
            title: issue
                .subject
                .clone()
                .filter(|subject| !subject.trim().is_empty()),
            author: issue.from_name.clone(),
            link: None,
            published: issue.date,
            updated: None,
            thumbnail_url: None,
            body_html: body,
            enclosures: Vec::new(),
        }
    }
}

struct Issue {
    id: i64,
    subject: Option<String>,
    from_name: Option<String>,
    date: Option<i64>,
    raw_hash: Option<String>,
    preview: Option<String>,
    unread: bool,
}

fn issue_key(message_id: i64) -> String {
    format!("mail:{message_id}")
}

/// Plain text as HTML paragraphs, escaped.
fn text_to_html(text: &str) -> String {
    let escape = |line: &str| {
        line.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    text.split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
        .map(|paragraph| {
            let lines: Vec<String> = paragraph.lines().map(escape).collect();
            format!("<p>{}</p>", lines.join("<br>"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FeedItemQuery, FeedScope, NewMessage, ProviderRef};

    const NOW: i64 = 1_764_806_400;

    fn issue(store: &Store, inbox: i64, n: u32, unread: bool) -> i64 {
        let raw = format!(
            "From: Jane <jane@notes.test>\r\nList-Id: Jane's Notes <notes.test>\r\n\
             List-Unsubscribe: <https://notes.test/u>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\nSubject: Issue {n}\r\n\
             Content-Type: text/html\r\n\r\n<p>Issue {n} body</p>"
        );
        let raw_hash = store.cache().put(raw.as_bytes()).unwrap();
        store
            .insert_message(&NewMessage {
                account_id: 1,
                mailbox_id: Some(inbox),
                provider: Some(ProviderRef::Gmail {
                    id: format!("m{n}"),
                    thread_id: None,
                    history_id: None,
                }),
                subject: Some(format!("Issue {n}")),
                from_name: Some("Jane".into()),
                from_addr: Some("jane@notes.test".into()),
                date: Some(NOW - 1000 + n as i64),
                unread,
                raw_hash: Some(raw_hash),
                ..Default::default()
            })
            .unwrap()
    }

    fn kind_of(store: &Store, message: i64) -> String {
        store
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT b.kind FROM message m JOIN mailbox b ON b.id = m.mailbox_id
                     WHERE m.id = ?1",
                    [message],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
    }

    #[test]
    fn unsubscribe_targets_are_from_the_issue_being_read() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account("gmail", "first@example.com", None, 0)
            .unwrap();
        let other = store
            .insert_account("imap", "second@example.com", None, 0)
            .unwrap();
        let first = store.ensure_mailbox(1, "Inbox", "inbox").unwrap();
        let second = store.ensure_mailbox(other, "Inbox", "inbox").unwrap();
        let old = issue(&store, first, 1, false);
        let newer = store.insert_message(&NewMessage {
            account_id: other, mailbox_id: Some(second), date: Some(NOW),
            raw_hash: Some(store.cache().put(b"From: Jane <jane@notes.test>\r\nList-Id: Jane's Notes <notes.test>\r\nList-Unsubscribe: <mailto:leave-second@notes.test>\r\n\r\nHi").unwrap()),
            ..Default::default()
        }).unwrap();
        store.index_mail_lists(100).unwrap();
        let old = store.newsletter_for_message(old).unwrap().unwrap();
        let newer = store.newsletter_for_message(newer).unwrap().unwrap();
        assert_eq!(old.unsubscribe, ["https://notes.test/u"]);
        assert!(old.one_click);
        assert_eq!(newer.unsubscribe, ["mailto:leave-second@notes.test"]);
        assert!(!newer.one_click);
        assert_eq!(newer.messages, 2);
    }

    #[test]
    fn a_newsletter_reads_in_feeds_archives_from_the_inbox_and_undo_puts_it_back() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(1, "Inbox", "inbox").unwrap();
        store.ensure_mailbox(1, "Archive", "archive").unwrap();
        let first = issue(&store, inbox, 1, false);
        let personal = store
            .insert_message(&NewMessage {
                account_id: 1,
                mailbox_id: Some(inbox),
                subject: Some("Lunch?".into()),
                raw_hash: Some(store.cache().put(b"From: pal@x.test\r\n\r\nhi").unwrap()),
                ..Default::default()
            })
            .unwrap();
        // Opening a message classifies it ahead of the background pass.
        assert!(store.newsletter_for_message(first).unwrap().is_some());
        assert_eq!(store.index_mail_lists(100).unwrap(), 1);
        assert_eq!(
            store.index_mail_lists(100).unwrap(),
            0,
            "each message is looked at once"
        );
        assert!(store.newsletter_for_message(personal).unwrap().is_none());
        let letter = store.newsletter_for_message(first).unwrap().unwrap();
        assert_eq!(letter.name, "Jane's Notes");
        assert_eq!(letter.unsubscribe, ["https://notes.test/u"]);
        assert!(letter.one_click);
        assert_eq!(letter.feed_id, None);

        let feed = store
            .create_mail_feed(&letter.key, &letter.name, None, NOW)
            .unwrap();
        assert_eq!(
            store
                .create_mail_feed(&letter.key, "again", None, NOW)
                .unwrap(),
            feed
        );
        // Never fetched over HTTP.
        assert!(store.due_feeds(NOW + 1, false, 10).unwrap().is_empty());
        let sync = store.sync_mail_feeds(NOW).unwrap();
        assert_eq!(
            sync,
            MailFeedSync {
                new_items: 1,
                archived: 0
            }
        );
        let items = store
            .feed_items(&FeedItemQuery::new(FeedScope::Feed(feed)), 10)
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("Issue 1"));
        assert!(items[0].read, "read in Mail, read in Feeds");
        let detail = store.feed_item(items[0].id).unwrap().unwrap();
        assert!(detail.body_html.unwrap().contains("Issue 1 body"));

        // Archiving: what is in Feeds leaves the Inbox, and so does the next issue.
        assert_eq!(store.set_mail_feed_archive(feed, true, NOW).unwrap(), 1);
        assert_eq!(kind_of(&store, first), "archive");
        let second = issue(&store, inbox, 2, true);
        store.index_mail_lists(100).unwrap();
        let sync = store.sync_mail_feeds(NOW + 1).unwrap();
        assert_eq!(
            sync,
            MailFeedSync {
                new_items: 1,
                archived: 1
            }
        );
        assert_eq!(kind_of(&store, second), "archive");
        assert_eq!(kind_of(&store, personal), "inbox");
        assert_eq!(
            store.sync_mail_feeds(NOW + 2).unwrap(),
            MailFeedSync::default()
        );

        // Undo puts both back.
        assert_eq!(store.restore_mail_archives(feed, NOW + 3).unwrap(), 2);
        assert_eq!(kind_of(&store, first), "inbox");
        assert_eq!(kind_of(&store, second), "inbox");
        assert_eq!(store.restore_mail_archives(feed, NOW + 4).unwrap(), 0);
    }

    #[test]
    fn plain_text_issues_become_escaped_paragraphs() {
        assert_eq!(
            text_to_html("Hi <you>\nline two\n\n\nSecond & last"),
            "<p>Hi &lt;you&gt;<br>line two</p><p>Second &amp; last</p>"
        );
    }
}
