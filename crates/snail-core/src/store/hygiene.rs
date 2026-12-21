//! Local inbox state. Provider folder IDs, labels and flags remain available to the sync layer.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedSender {
    pub account: i64,
    pub account_name: String,
    pub address: String,
    pub local_enabled: bool,
    pub gmail: bool,
    pub gmail_filter: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageHygiene {
    pub sender: Option<String>,
    pub account: i64,
    pub in_inbox: bool,
    pub blocked: bool,
    pub muted: bool,
    pub snoozed_until: Option<i64>,
}

pub(super) const FOLLOWUP_PREF: &str = "mail:follow-up-enabled";

pub(super) const FOLLOWUP_WHERE: &str = "
 AND EXISTS (SELECT 1 FROM meta WHERE key='mail:follow-up-enabled' AND value='1')
 AND b.kind='sent' AND m.date BETWEEN unixepoch()-30*86400 AND unixepoch()-3*86400
 AND m.message_id IS NOT NULL AND m.to_json IS NOT NULL AND m.to_json <> '[]'
 AND NOT EXISTS (SELECT 1 FROM followup_dismissal d
    WHERE d.account_id=m.account_id AND d.message_key=m.message_id)
 AND NOT EXISTS (SELECT 1 FROM muted_thread mt WHERE mt.thread_id=m.thread_id)
 AND NOT EXISTS (SELECT 1 FROM message incoming
    WHERE incoming.account_id=m.account_id AND incoming.in_reply_to=m.message_id
      AND incoming.date>=m.date AND incoming.from_addr IS NOT NULL
      AND incoming.from_addr <> m.from_addr COLLATE NOCASE
      AND EXISTS(SELECT 1 FROM mailbox inbox WHERE inbox.id=incoming.mailbox_id
            AND inbox.kind NOT IN ('sent','drafts')))
 AND NOT EXISTS (SELECT 1 FROM message related JOIN mailbox folder ON folder.id=related.mailbox_id
    WHERE related.thread_id=m.thread_id AND related.account_id=m.account_id
      AND (related.date>m.date OR (related.date=m.date AND related.id>m.id))
      AND (folder.kind='sent' OR (folder.kind <> 'drafts' AND related.from_addr IS NOT NULL
            AND related.from_addr <> m.from_addr COLLATE NOCASE)))";

impl Store {
    pub fn message_hygiene(&self, message: i64) -> Result<Option<MessageHygiene>> {
        self.with_db(|conn| Ok(conn.query_row(
            "SELECT m.from_addr,m.account_id,COALESCE(b.kind='inbox',0),
                    EXISTS(SELECT 1 FROM blocked_sender
                           WHERE account_id=m.account_id AND address=m.from_addr AND local_enabled=1),
                    EXISTS(SELECT 1 FROM muted_thread WHERE thread_id=m.thread_id),
                    m.snoozed_until
               FROM message m LEFT JOIN mailbox b ON b.id=m.mailbox_id WHERE m.id=?1",
            [message], |row| Ok(MessageHygiene {
                sender: row.get(0)?, account: row.get(1)?, in_inbox: row.get(2)?,
                blocked: row.get(3)?, muted: row.get(4)?, snoozed_until: row.get(5)?,
            }),
        ).optional()?))
    }

    pub fn blocked_senders(&self) -> Result<Vec<BlockedSender>> {
        self.with_db(|conn| {
            let mut stmt = conn.prepare(
                "SELECT b.account_id,a.address,b.address,b.local_enabled,a.kind='gmail',b.gmail_filter
                 FROM blocked_sender b JOIN account a ON a.id=b.account_id ORDER BY a.address,b.address",
            )?;
            let rows = stmt.query_map([], |row| Ok(BlockedSender {
                account: row.get(0)?, account_name: row.get(1)?, address: row.get(2)?,
                local_enabled: row.get(3)?, gmail: row.get(4)?, gmail_filter: row.get(5)?,
            }))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn set_blocked_sender(&self, account: i64, address: &str, enabled: bool) -> Result<()> {
        let address = address.trim();
        anyhow::ensure!(
            !address.is_empty()
                && address.len() <= 320
                && address.contains('@')
                && !address.contains(char::is_control),
            "This sender does not have a usable address."
        );
        self.transaction(|tx| {
            tx.execute(
                "INSERT INTO blocked_sender(account_id,address,local_enabled) VALUES (?1,?2,?3)
                 ON CONFLICT(account_id,address) DO UPDATE SET local_enabled=excluded.local_enabled",
                params![account,address,enabled],
            )?;
            tx.execute(
                "DELETE FROM blocked_sender WHERE account_id=?1 AND address=?2 AND local_enabled=0 AND gmail_filter IS NULL",
                params![account,address],
            )?;
            let folders = {
                let mut stmt = tx.prepare("UPDATE message SET local_blocked=?3
                    WHERE account_id=?1 AND from_addr=?2 COLLATE NOCASE AND local_blocked<>?3
                      AND mailbox_id IN (SELECT id FROM mailbox WHERE account_id=?1 AND kind NOT IN ('sent','drafts','trash'))
                    RETURNING mailbox_id")?;
                let rows = stmt.query_map(params![account,address,enabled], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<std::collections::HashSet<i64>>>()?
            };
            for mailbox in folders { recount_touch(tx, mailbox)?; }
            Ok(())
        })
    }

    pub fn set_block_filter(&self, account: i64, sender: &str, id: Option<&str>) -> Result<()> {
        self.transaction(|tx| {
            if let Some(id) = id {
                tx.execute("INSERT INTO blocked_sender(account_id,address,local_enabled,gmail_filter)
                    VALUES (?1,?2,0,?3) ON CONFLICT(account_id,address) DO UPDATE SET gmail_filter=excluded.gmail_filter",
                    params![account,sender,id])?;
            } else {
                tx.execute("UPDATE blocked_sender SET gmail_filter=NULL WHERE account_id=?1 AND address=?2",
                    params![account,sender])?;
                tx.execute("DELETE FROM blocked_sender WHERE account_id=?1 AND address=?2 AND local_enabled=0",
                    params![account,sender])?;
            }
            Ok(())
        })
    }

    pub fn set_thread_muted(&self, message: i64, muted: bool) -> Result<()> {
        self.transaction(|tx| {
            let (account, thread, subject): (i64, Option<i64>, Option<String>) = tx.query_row(
                "SELECT account_id,thread_id,subject FROM message WHERE id=?1",
                [message],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            if muted {
                let thread = if let Some(thread) = thread {
                    thread
                } else {
                    tx.execute(
                        "INSERT INTO thread(account_id,subject) VALUES (?1,?2)",
                        params![account, subject],
                    )?;
                    let id = tx.last_insert_rowid();
                    tx.execute(
                        "UPDATE message SET thread_id=?2 WHERE id=?1",
                        params![message, id],
                    )?;
                    id
                };
                tx.execute("INSERT OR IGNORE INTO muted_thread VALUES (?1)", [thread])?;
            } else if let Some(thread) = thread {
                tx.execute("DELETE FROM muted_thread WHERE thread_id=?1", [thread])?;
            }
            Ok(())
        })
    }

    pub fn snooze_message(&self, message: i64, until: i64, now: i64) -> Result<()> {
        anyhow::ensure!(until > now, "Choose a time in the future.");
        self.transaction(|tx| {
            let mailbox = tx.query_row(
                "UPDATE message SET snoozed_until=?2,inbox_returned_at=NULL WHERE id=?1 AND local_blocked=0
                 AND mailbox_id IN (SELECT id FROM mailbox WHERE kind='inbox') RETURNING mailbox_id",
                params![message,until], |row| row.get::<_, i64>(0),
            ).optional()?.context("Only Inbox messages can be snoozed.")?;
            recount_touch(tx, mailbox)
        })
    }

    pub fn cancel_mail_snooze(&self, message: i64) -> Result<()> {
        self.transaction(|tx| {
            let mailbox = tx.query_row(
                "UPDATE message SET snoozed_until=NULL WHERE id=?1 AND snoozed_until IS NOT NULL RETURNING mailbox_id",
                [message], |row| row.get::<_, Option<i64>>(0),
            ).optional()?.flatten();
            if let Some(mailbox) = mailbox { recount_touch(tx, mailbox)?; }
            Ok(())
        })
    }

    pub fn next_mail_snooze(&self) -> Result<Option<i64>> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT min(snoozed_until) FROM message
            WHERE snoozed_until IS NOT NULL",
                [],
                |row| row.get(0),
            )?)
        })
    }

    pub fn wake_mail_snoozes(&self, now: i64) -> Result<usize> {
        self.transaction(|tx| {
            let (count, folders) = {
                let mut stmt = tx.prepare(
                    "UPDATE message SET inbox_returned_at=?1,
                    snoozed_until=NULL,unread=1,local_read_override=1
                    WHERE snoozed_until<=?1 RETURNING mailbox_id",
                )?;
                let rows = stmt.query_map([now], |row| row.get::<_, Option<i64>>(0))?;
                let mut count = 0;
                let mut folders = std::collections::HashSet::new();
                for row in rows {
                    count += 1;
                    folders.extend(row?);
                }
                (count, folders)
            };
            for mailbox in folders {
                recount_touch(tx, mailbox)?;
            }
            Ok(count)
        })
    }

    pub fn followup_enabled(&self) -> Result<bool> {
        Ok(self.meta(FOLLOWUP_PREF)?.as_deref() == Some("1"))
    }

    pub fn set_followup_enabled(&self, enabled: bool) -> Result<()> {
        self.set_meta(FOLLOWUP_PREF, if enabled { "1" } else { "0" })
    }

    pub fn dismiss_followup(&self, message: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO followup_dismissal
                SELECT account_id,message_id FROM message WHERE id=?1 AND message_id IS NOT NULL",
                [message],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Store, i64, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        let sent = store.ensure_mailbox(account, "Sent", "sent").unwrap();
        (store, account, inbox, sent)
    }

    fn inbox(
        store: &Store,
        account: i64,
        folder: i64,
        addr: &str,
        date: i64,
        thread: Option<i64>,
    ) -> i64 {
        store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(folder),
                thread_id: thread,
                from_addr: Some(addr.into()),
                date: Some(date),
                unread: true,
                ..Default::default()
            })
            .unwrap()
    }

    fn smart(store: &Store, scope: SmartMailbox) -> Vec<i64> {
        store
            .search(
                &SearchQuery {
                    smart: Some(scope),
                    sort: MailSort::Date,
                    ..Default::default()
                },
                50,
            )
            .unwrap()
            .into_iter()
            .map(|hit| hit.id)
            .collect()
    }

    #[test]
    fn block_projects_arrivals_and_old_matches_locally_without_touching_the_provider() {
        let (store, account, folder, sent) = fixture();
        let first = inbox(&store, account, folder, "Spam@Example.com", 100, None);
        store
            .set_blocked_sender(account, "spam@example.com", true)
            .unwrap();
        let next = inbox(&store, account, folder, "SPAM@EXAMPLE.COM", 101, None);
        let unrelated = inbox(&store, account, folder, "sender@example.com", 102, None);
        let sent_copy = inbox(&store, account, sent, "spam@example.com", 103, None);
        store.recount_account(account).unwrap();
        assert_eq!(smart(&store, SmartMailbox::Blocked), [next, first]);
        assert_eq!(smart(&store, SmartMailbox::Inboxes), [unrelated]);
        assert_eq!(store.message_mailbox(next).unwrap(), Some(folder));
        assert_eq!(store.page(sent, 10, 0).unwrap()[0].id, sent_copy);
        assert_eq!(store.unread_count(folder).unwrap(), 1);
        assert_eq!(store.new_unread_inbox(0, 0, 10).unwrap()[0].id, unrelated);
        assert!(store.pending_ops(10).unwrap().is_empty());
        store
            .set_blocked_sender(account, "SPAM@example.com", false)
            .unwrap();
        assert_eq!(
            smart(&store, SmartMailbox::Inboxes),
            [unrelated, next, first]
        );
        assert_eq!(store.unread_count(folder).unwrap(), 3);
    }

    #[test]
    fn mute_reads_only_new_replies_and_ignores_provider_unread_echo() {
        let (store, account, folder, _) = fixture();
        let thread = store
            .ensure_thread(account, Some("conversation"), None)
            .unwrap();
        let original = inbox(
            &store,
            account,
            folder,
            "sender@example.com",
            100,
            Some(thread),
        );
        store.set_thread_muted(original, true).unwrap();
        let reply = inbox(
            &store,
            account,
            folder,
            "sender@example.com",
            101,
            Some(thread),
        );
        let unrelated = inbox(&store, account, folder, "sender@example.com", 102, None);
        store
            .set_gmail_labels(reply, &["UNREAD".into(), "STARRED".into()], folder)
            .unwrap();
        store.set_message_flags(reply, true, true).unwrap();
        assert!(store.message(original).unwrap().unwrap().unread);
        assert!(!store.message(reply).unwrap().unwrap().unread);
        assert_eq!(
            store
                .new_unread_inbox(original, 0, 10)
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [unrelated]
        );
        store.set_thread_muted(original, false).unwrap();
        let next = inbox(
            &store,
            account,
            folder,
            "sender@example.com",
            103,
            Some(thread),
        );
        assert!(store.message(next).unwrap().unwrap().unread);
        assert!(store.pending_ops(10).unwrap().is_empty());
    }

    #[test]
    fn snooze_survives_restart_and_returns_an_old_message_to_the_top_unread() {
        let dir = std::env::temp_dir().join(format!("snail-d5-{:016x}", rand::random::<u64>()));
        let paths = crate::paths::Paths {
            config: dir.join("config"),
            cache: dir.join("cache"),
            log: dir.join("log"),
        };
        let store = Store::open(&paths).unwrap();
        let account = store
            .insert_account("imap", "me@example.com", None, 0)
            .unwrap();
        let folder = store.ensure_mailbox(account, "INBOX", "inbox").unwrap();
        let old = inbox(&store, account, folder, "old@example.com", 100, None);
        let new = inbox(&store, account, folder, "new@example.com", 120, None);
        store.set_unread(old, false).unwrap();
        store.snooze_message(old, 160, 130).unwrap();
        assert_eq!(smart(&store, SmartMailbox::Snoozed), [old]);
        assert_eq!(smart(&store, SmartMailbox::Inboxes), [new]);
        drop(store);
        let store = Store::open(&paths).unwrap();
        assert_eq!(store.next_mail_snooze().unwrap(), Some(160));
        assert_eq!(store.wake_mail_snoozes(159).unwrap(), 0);
        assert_eq!(store.wake_mail_snoozes(200).unwrap(), 1);
        assert_eq!(store.wake_mail_snoozes(201).unwrap(), 0);
        assert_eq!(smart(&store, SmartMailbox::Inboxes), [old, new]);
        assert_eq!(store.page(folder, 10, 0).unwrap()[0].id, old);
        assert_eq!(store.thread_page(folder, 10).unwrap()[0].newest_id, old);
        assert_eq!(store.page(folder, 10, 0).unwrap()[0].date, Some(100));
        store.set_message_flags(old, false, false).unwrap();
        assert!(store.message(old).unwrap().unwrap().unread);
        assert_eq!(
            store
                .mailboxes()
                .unwrap()
                .iter()
                .find(|row| row.id == folder)
                .unwrap()
                .unread,
            2
        );
        assert_eq!(
            store
                .new_unread_inbox(0, 0, 20)
                .unwrap()
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [new]
        );
        assert!(store.pending_ops(10).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn followup_needs_opt_in_and_excludes_answered_recent_and_dismissed_mail() {
        let (store, account, folder, sent) = fixture();
        let now = chrono::Utc::now().timestamp();
        let sent_message = |key: &str, date: i64| {
            store
                .insert_message(&NewMessage {
                    account_id: account,
                    mailbox_id: Some(sent),
                    message_id: Some(key.into()),
                    date: Some(date),
                    from_addr: Some("me@example.com".into()),
                    to_json: Some(r#"[{"address":"you@example.com","name":null}]"#.into()),
                    ..Default::default()
                })
                .unwrap()
        };
        let waiting = sent_message("waiting@x", now - 4 * 86400);
        let answered = sent_message("answered@x", now - 5 * 86400);
        let dismissed = sent_message("dismissed@x", now - 6 * 86400);
        sent_message("recent@x", now - 86400);
        store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(folder),
                in_reply_to: Some("answered@x".into()),
                from_addr: Some("you@example.com".into()),
                date: Some(now - 3 * 86400),
                ..Default::default()
            })
            .unwrap();
        assert!(smart(&store, SmartMailbox::FollowUp).is_empty());
        store.set_followup_enabled(true).unwrap();
        assert_eq!(smart(&store, SmartMailbox::FollowUp), [waiting, dismissed]);
        assert!(!smart(&store, SmartMailbox::FollowUp).contains(&answered));
        store.dismiss_followup(dismissed).unwrap();
        assert_eq!(smart(&store, SmartMailbox::FollowUp), [waiting]);
        store.set_followup_enabled(false).unwrap();
        assert!(smart(&store, SmartMailbox::FollowUp).is_empty());
    }
}
