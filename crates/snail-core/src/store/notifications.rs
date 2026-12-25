//! Delivery preferences and one-time notification responses. Neither depends on a desktop API.

use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};

use super::{MessageRow, Store};
use crate::triage::TriageAction;

const MAIL_ACCOUNT_KINDS: &str = "('gmail','icloud','imap','microsoft')";
const NON_INCOMING: &str = "('sent','trash','junk','spam','drafts','outbox')";

pub fn notification_account_kind(kind: &str) -> bool {
    matches!(kind, "gmail" | "icloud" | "imap" | "microsoft")
}

pub fn notification_mailbox_kind(kind: &str) -> bool {
    !matches!(
        kind,
        "sent" | "trash" | "junk" | "spam" | "drafts" | "outbox" | "tag"
    )
}

pub fn valid_alert_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlertAction {
    Open,
    Archive,
    MarkRead,
    Reply,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AlertResponse {
    Open(i64),
    Triage {
        message: i64,
        operation: Option<i64>,
    },
    Reply {
        sender: String,
        raw_hash: String,
    },
}

pub struct MailAlert {
    pub message: MessageRow,
    pub token: Option<String>,
}

#[derive(Clone, Copy)]
pub struct NotificationRange {
    pub account: i64,
    pub after: i64,
    pub through: i64,
}

impl Store {
    pub fn account_notifications(&self, account: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT mail_notifications FROM account WHERE id=?1",
                [account],
                |row| row.get(0),
            )?)
        })
    }

    pub fn set_account_notifications(&self, account: i64, enabled: bool) -> Result<()> {
        self.with_db(|conn| {
            let sql=format!("UPDATE account SET mail_notifications=?2 WHERE id=?1 AND kind IN {MAIL_ACCOUNT_KINDS}");
            ensure!(conn.execute(&sql,params![account,enabled])?==1,"That mail account is no longer available.");
            Ok(())
        })
    }

    /// Inbox defaults to on. Other incoming folders, including Gmail labels, opt in.
    pub fn mailbox_notifications(&self, mailbox: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT COALESCE(mail_notifications,kind='inbox') FROM mailbox WHERE id=?1",
                [mailbox],
                |row| row.get(0),
            )?)
        })
    }

    pub fn set_mailbox_notifications(
        &self,
        account: i64,
        mailbox: i64,
        enabled: bool,
    ) -> Result<()> {
        self.with_db(|conn| {
            let sql = format!(
                "UPDATE mailbox SET mail_notifications=?3
                WHERE id=?2 AND account_id=?1 AND kind NOT IN {NON_INCOMING}
                AND EXISTS(SELECT 1 FROM account WHERE id=?1 AND kind IN {MAIL_ACCOUNT_KINDS})"
            );
            ensure!(
                conn.execute(&sql, params![account, mailbox, enabled])? == 1,
                "That mailbox does not support new-mail notifications."
            );
            Ok(())
        })
    }

    pub fn notification_watermark(&self) -> Result<i64> {
        self.with_db(|conn| {
            let seq = conn
                .query_row(
                    "SELECT seq FROM sqlite_sequence WHERE name='mail_notification_arrival'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(seq.unwrap_or_default())
        })
    }

    /// Roll all successful account ranges into one batch. Multiple matching Gmail labels still
    /// select the message exactly once. Filter before counting for the desktop summary.
    pub fn collect_mail_alerts(
        &self,
        ranges: &[NotificationRange],
        now: i64,
        max_age: i64,
        limit: u32,
        actionable_at_most: usize,
    ) -> Result<Vec<MailAlert>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let ranges = serde_json::json!(
            ranges
                .iter()
                .map(|range| [range.account, range.after, range.through])
                .collect::<Vec<_>>()
        );
        self.transaction(|tx|{
            tx.execute("DELETE FROM mail_notification_action WHERE expires<=?1",[now])?;
            let sql=format!(
                "SELECT m.id,m.subject,m.from_name,m.from_addr,m.date,m.preview,m.unread,m.body_hash
                 FROM json_each(?1) r JOIN mail_notification_arrival arrival
                   ON arrival.account_id=json_extract(r.value,'$[0]')
                   AND arrival.sequence>json_extract(r.value,'$[1]')
                   AND arrival.sequence<=json_extract(r.value,'$[2]')
                 JOIN message m ON m.id=arrival.message_id
                 JOIN account a ON a.id=m.account_id
                 JOIN mailbox b ON b.id=m.mailbox_id
                 WHERE a.mail_notifications=1 AND a.kind IN {MAIL_ACCOUNT_KINDS} AND b.kind NOT IN {NON_INCOMING}
                   AND m.unread=1 AND COALESCE(m.internal_date,m.date,0)>=?2
                   AND m.local_blocked=0 AND m.snoozed_until IS NULL AND m.inbox_returned_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM muted_thread WHERE thread_id=m.thread_id)
                   AND NOT EXISTS (SELECT 1 FROM mail_notification_action prior WHERE prior.message_id=m.id)
                   AND (m.provider<>'gmail' OR NOT EXISTS (
                       SELECT 1 FROM json_each(CASE WHEN json_valid(m.labels_json) THEN m.labels_json END)
                       WHERE value IN ('SENT','DRAFT','TRASH','SPAM')
                   ))
                   AND (
                     (b.sync_enabled=1 AND COALESCE(b.mail_notifications,b.kind='inbox'))
                     OR (m.provider='gmail' AND EXISTS (
                       SELECT 1 FROM mailbox label
                       JOIN json_each(CASE WHEN json_valid(m.labels_json) THEN m.labels_json END) l
                         ON l.value=label.provider_key
                       WHERE label.account_id=m.account_id AND label.kind='label'
                         AND label.sync_enabled=1 AND label.mail_notifications=1
                     ))
                   )
                 ORDER BY arrival.sequence LIMIT ?3"
            );
            let mut stmt=tx.prepare(&sql)?;
            let rows=stmt.query_map(params![ranges.to_string(),now.saturating_sub(max_age),limit],|row|Ok(MessageRow{
                id:row.get(0)?,subject:row.get(1)?,from_name:row.get(2)?,from_addr:row.get(3)?,
                date:row.get(4)?,preview:row.get(5)?,unread:row.get(6)?,body_hash:row.get(7)?,
            }))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let tokens=rows.len()<=actionable_at_most;
            rows.into_iter().map(|message|{
                let token=tokens.then(||tx.query_row(
                    "INSERT INTO mail_notification_action(token,message_id,expires)
                     VALUES (lower(hex(randomblob(16))),?1,?2) RETURNING token",
                    params![message.id,now.saturating_add(7*86400)],|row|row.get(0)
                )).transpose()?;
                Ok(MailAlert{message,token})
            }).collect()
        })
    }

    pub fn mail_alert_token(&self, id: i64) -> Result<Option<String>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT token FROM mail_notification_action WHERE message_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Claim the action and queue triage in the same transaction. An expired, dismissed or
    /// replayed action is harmless; deletion cascades so the token cannot act on a reused rowid.
    pub fn respond_to_mail_alert(
        &self,
        token: &str,
        action: AlertAction,
        now: i64,
    ) -> Result<Option<AlertResponse>> {
        if !valid_alert_token(token) {
            return Ok(None);
        }
        self.transaction(|tx|{
            let sql=format!(
                "SELECT m.id,m.unread,m.raw_hash,a.address,b.kind
                   FROM mail_notification_action n JOIN message m ON m.id=n.message_id
                   JOIN account a ON a.id=m.account_id JOIN mailbox b ON b.id=m.mailbox_id
                  WHERE n.token=?1 AND n.used=0 AND n.expires>?2
                    AND a.kind IN {MAIL_ACCOUNT_KINDS} AND b.kind NOT IN {NON_INCOMING} AND m.local_blocked=0"
            );
            let found=tx.query_row(&sql,params![token,now],|row|Ok((
                row.get::<_,i64>(0)?,row.get::<_,bool>(1)?,
                row.get::<_,Option<String>>(2)?,row.get::<_,String>(3)?,row.get::<_,String>(4)?,
            ))).optional()?;
            let Some((id,unread,hash,sender,kind))=found else { return Ok(None) };
            let response=match action {
                AlertAction::Open=>AlertResponse::Open(id),
                AlertAction::Reply=>AlertResponse::Reply{
                    sender,raw_hash:hash.ok_or_else(||anyhow::anyhow!("The original message is not downloaded."))?,
                },
                AlertAction::Archive|AlertAction::MarkRead=>{
                    let change=match action {
                        AlertAction::Archive if kind!="archive"=>Some(TriageAction::Archive),
                        AlertAction::MarkRead if unread=>Some(TriageAction::MarkRead(true)),
                        _=>None
                    };
                    let operation=change.as_ref().map(|change|Self::apply_triage_in(tx,id,change,&format!("notification:{token}"),now)).transpose()?;
                    AlertResponse::Triage{message:id,operation}
                }
            };
            tx.execute("UPDATE mail_notification_action SET used=1 WHERE token=?1",[token])?;
            Ok(Some(response))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewMessage, ProviderRef};

    fn gmail(store: &Store, account: i64, mailbox: i64, key: &str, labels: &str) -> i64 {
        store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(mailbox),
                provider: Some(ProviderRef::Gmail {
                    id: key.into(),
                    thread_id: None,
                    history_id: None,
                }),
                subject: Some(key.into()),
                from_addr: Some("sender@example.test".into()),
                labels_json: Some(labels.into()),
                date: Some(100),
                unread: true,
                ..Default::default()
            })
            .unwrap()
    }

    fn imap(store: &Store, account: i64, mailbox: i64, uid: u32, raw_hash: Option<String>) -> i64 {
        store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(mailbox),
                provider: Some(ProviderRef::Imap {
                    uid,
                    uidvalidity: 1,
                    modseq: None,
                }),
                subject: Some(format!("Mail {uid}")),
                from_addr: Some("sender@example.test".into()),
                raw_hash,
                date: Some(100),
                unread: true,
                ..Default::default()
            })
            .unwrap()
    }

    fn ranges(store: &Store, ids: &[i64], after: i64) -> Vec<NotificationRange> {
        let through = store.notification_watermark().unwrap();
        ids.iter()
            .map(|id| NotificationRange {
                account: *id,
                after,
                through,
            })
            .collect()
    }

    #[test]
    fn quiet_accounts_and_folders_are_filtered_before_the_summary_and_labels_do_not_duplicate() {
        let store = Store::open_in_memory().unwrap();
        let personal = store
            .insert_account("icloud", "personal@example.test", None, 0)
            .unwrap();
        let work = store
            .insert_account("gmail", "work@example.test", None, 0)
            .unwrap();
        let private_inbox = store.ensure_mailbox(personal, "INBOX", "inbox").unwrap();
        let inbox = store.ensure_mailbox(work, "INBOX", "inbox").unwrap();
        let archive = store.ensure_mailbox(work, "Archive", "archive").unwrap();
        let sent = store.ensure_mailbox(work, "Sent", "sent").unwrap();
        let projects = store
            .register_gmail_label(work, "Label_1", "Projects")
            .unwrap();
        let team = store.register_gmail_label(work, "Label_2", "Team").unwrap();
        assert!(store.account_notifications(work).unwrap());
        assert!(store.mailbox_notifications(inbox).unwrap());
        assert!(!store.mailbox_notifications(projects).unwrap());
        assert!(
            store
                .set_mailbox_notifications(personal, inbox, false)
                .is_err()
        );
        assert!(store.set_mailbox_notifications(work, sent, true).is_err());
        store.set_account_notifications(personal, false).unwrap();
        store.set_mailbox_notifications(work, inbox, false).unwrap();
        store
            .set_mailbox_notifications(work, projects, true)
            .unwrap();
        store.set_mailbox_notifications(work, team, true).unwrap();

        imap(&store, personal, private_inbox, 1, None);
        gmail(&store, work, inbox, "not-for-inbox", r#"["INBOX"]"#);
        gmail(&store, work, archive, "no-label", r#"[]"#);
        let expected = gmail(
            &store,
            work,
            inbox,
            "two-labels",
            r#"["INBOX","Label_1","Label_2"]"#,
        );
        gmail(&store, work, sent, "sent", r#"["SENT","Label_1"]"#);
        let blocked = gmail(&store, work, inbox, "blocked", r#"["INBOX","Label_1"]"#);
        store
            .with_db(|conn| {
                Ok(conn.execute("UPDATE message SET local_blocked=1 WHERE id=?1", [blocked])?)
            })
            .unwrap();

        let alerts = store
            .collect_mail_alerts(&ranges(&store, &[work, personal], 0), 101, 20, 50, 3)
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].message.id, expected);
        assert!(alerts[0].token.as_deref().is_some_and(valid_alert_token));
        assert!(
            store
                .collect_mail_alerts(&ranges(&store, &[work, personal], 0), 101, 20, 50, 3)
                .unwrap()
                .is_empty()
        );

        let after = store.notification_watermark().unwrap();
        store.set_account_notifications(personal, true).unwrap();
        let next = imap(&store, personal, private_inbox, 2, None);
        let alerts = store
            .collect_mail_alerts(&ranges(&store, &[work, personal], after), 101, 20, 50, 3)
            .unwrap();
        assert_eq!(
            alerts.iter().map(|row| row.message.id).collect::<Vec<_>>(),
            [next]
        );
    }

    #[test]
    fn the_action_is_bound_to_message_and_account_and_cannot_be_replayed() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("icloud", "user@example.test", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "INBOX", "inbox").unwrap();
        let archive = store.ensure_mailbox(account, "Archive", "archive").unwrap();
        let first = imap(&store, account, inbox, 1, None);
        let second = imap(&store, account, inbox, 2, None);
        let hash = store
            .cache()
            .put_loose(b"Subject: Reply\r\n\r\nPayload")
            .unwrap();
        let third = imap(&store, account, inbox, 3, Some(hash.clone()));
        let alerts = store
            .collect_mail_alerts(&ranges(&store, &[account], 0), 101, 20, 50, 3)
            .unwrap();
        let token = |id| {
            alerts
                .iter()
                .find(|row| row.message.id == id)
                .unwrap()
                .token
                .as_deref()
                .unwrap()
        };
        assert_eq!(
            store
                .respond_to_mail_alert(token(first), AlertAction::MarkRead, 102)
                .unwrap(),
            Some(AlertResponse::Triage {
                message: first,
                operation: Some(1)
            })
        );
        assert_eq!(
            store
                .respond_to_mail_alert(token(first), AlertAction::Archive, 103)
                .unwrap(),
            None
        );
        assert_eq!(store.message_mailbox(first).unwrap(), Some(inbox));
        assert!(!store.message(first).unwrap().unwrap().unread);
        assert!(
            matches!(store.respond_to_mail_alert(token(second),AlertAction::Archive,103).unwrap(),
                         Some(AlertResponse::Triage { message, operation:Some(_) }) if message==second)
        );
        assert_eq!(store.message_mailbox(second).unwrap(), Some(archive));
        assert_eq!(
            store
                .respond_to_mail_alert(token(third), AlertAction::Reply, 104)
                .unwrap(),
            Some(AlertResponse::Reply {
                sender: "user@example.test".into(),
                raw_hash: hash
            })
        );
        assert!(store.message(third).unwrap().unwrap().unread);
        assert_eq!(store.op_counts_for_account(account).unwrap().pending, 2);
    }

    #[test]
    fn late_alert_cannot_touch_a_reused_rowid_and_receive_cursor_remains_monotonic() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("icloud", "user@example.test", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "INBOX", "inbox").unwrap();
        let first = imap(&store, account, inbox, 1, None);
        let alerts = store
            .collect_mail_alerts(&ranges(&store, &[account], 0), 101, 20, 50, 3)
            .unwrap();
        let token = alerts[0].token.as_deref().unwrap();
        let through = store.notification_watermark().unwrap();
        store
            .with_db(|conn| Ok(conn.execute("DELETE FROM message WHERE id=?1", [first])?))
            .unwrap();
        assert_eq!(store.notification_watermark().unwrap(), through);
        let replacement = imap(&store, account, inbox, 2, None);
        assert_eq!(first, replacement);
        assert_eq!(
            store
                .respond_to_mail_alert(token, AlertAction::Archive, 102)
                .unwrap(),
            None
        );
        let alerts = store
            .collect_mail_alerts(&ranges(&store, &[account], through), 103, 20, 50, 3)
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert_ne!(alerts[0].token.as_deref(), Some(token));
        let expired = alerts[0].token.as_deref().unwrap();
        assert_eq!(
            store
                .respond_to_mail_alert(expired, AlertAction::MarkRead, 103 + 7 * 86400)
                .unwrap(),
            None
        );
    }
}
