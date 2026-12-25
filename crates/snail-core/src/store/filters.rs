//! Mail filters (backlogv2 S7.1): kept per account in order, run over mail as it arrives and, on
//! request, over a folder. What a filter does goes through the same queue as the user's own
//! triage, so the server follows and Undo works.

use std::cell::OnceCell;

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Row, params};

use super::Store;
use crate::filters::{Envelope, FilterPlace, Headers, MailFilter};
use crate::triage::TriageAction;

/// Mail this much older than the account's first filter came from a history download.
const ARRIVAL_SLACK_SECS: i64 = 86_400;
/// A filter leaves a message alone once it has handled it, so mail put back in the Inbox stays
/// there. Copies within this time are separate deliveries of one message (To and a list, say).
const SAME_DELIVERY_SECS: i64 = 600;
const REMEMBER_SECS: i64 = 90 * 86_400;
const BATCH: usize = 200;

const COLUMNS: &str = "id,account_id,enabled,from_text,to_text,subject_text,list_text,
    has_attachment,place,folder_id,mark_read,flag,quiet,gmail_filter,tag_id";

fn read_filter(row: &Row<'_>) -> rusqlite::Result<MailFilter> {
    let place: String = row.get(8)?;
    let folder: Option<i64> = row.get(9)?;
    Ok(MailFilter {
        id: row.get(0)?,
        account: row.get(1)?,
        enabled: row.get(2)?,
        from: row.get(3)?,
        to: row.get(4)?,
        subject: row.get(5)?,
        list: row.get(6)?,
        has_attachment: row.get(7)?,
        place: match (place.as_str(), folder) {
            ("folder", Some(id)) => FilterPlace::Folder(id),
            ("folder", None) => FilterPlace::MissingFolder,
            ("archive", _) => FilterPlace::Archive,
            ("trash", _) => FilterPlace::Trash,
            _ => FilterPlace::Stay,
        },
        mark_read: row.get(10)?,
        flag: row.get(11)?,
        quiet: row.get(12)?,
        gmail_filter: row.get(13)?,
        tag: row.get(14)?,
    })
}

struct Candidate {
    id: i64,
    mailbox: Option<i64>,
    kind: String,
    from_name: String,
    from_addr: String,
    to: String,
    subject: String,
    has_attachment: bool,
    unread: bool,
    flagged: bool,
    raw_hash: Option<String>,
    message_key: Option<String>,
    headers: OnceCell<Headers>,
}

const CANDIDATE: &str = "SELECT m.id,m.mailbox_id,COALESCE(b.kind,''),COALESCE(m.from_name,''),
    COALESCE(m.from_addr,''),COALESCE(m.to_json,''),COALESCE(m.subject,''),m.has_attachments,
    m.unread,m.starred,m.raw_hash,m.message_id";

fn read_candidate(row: &Row<'_>) -> rusqlite::Result<Candidate> {
    Ok(Candidate {
        id: row.get(0)?,
        mailbox: row.get(1)?,
        kind: row.get(2)?,
        from_name: row.get(3)?,
        from_addr: row.get(4)?,
        to: row.get(5)?,
        subject: row.get(6)?,
        has_attachment: row.get(7)?,
        unread: row.get(8)?,
        flagged: row.get(9)?,
        raw_hash: row.get(10)?,
        message_key: row.get(11)?,
        headers: OnceCell::new(),
    })
}

impl Candidate {
    /// What the filter would change, in the order the server should hear it: a move comes last,
    /// because it can give the message a new address there.
    fn actions(&self, filter: &MailFilter, source: Option<i64>) -> Vec<TriageAction> {
        let mut actions = Vec::new();
        if filter.mark_read && self.unread {
            actions.push(TriageAction::MarkRead(true));
        }
        if filter.flag && !self.flagged {
            actions.push(TriageAction::MarkFlagged(true));
        }
        if let Some(tag) = filter.tag {
            actions.push(TriageAction::Tag { tag, on: true });
        }
        match filter.place {
            FilterPlace::Folder(target)
                if source != Some(target) && self.mailbox != Some(target) =>
            {
                actions.push(TriageAction::MoveTo { target, source });
            }
            FilterPlace::Archive if self.kind != "archive" => actions.push(TriageAction::Archive),
            FilterPlace::Trash if self.kind != "trash" => actions.push(TriageAction::Trash),
            _ => {}
        }
        actions
    }
}

impl Store {
    /// What was last put on the account's server as its filters (S7.10), as the service wrote it.
    pub fn sieve_state(&self, account: i64) -> Result<Option<String>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT sieve_state FROM account WHERE id=?1",
                    [account],
                    |row| row.get(0),
                )
                .optional()?
                .flatten())
        })
    }

    pub fn set_sieve_state(&self, account: i64, state: Option<&str>) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE account SET sieve_state=?2 WHERE id=?1",
                params![account, state],
            )?;
            Ok(())
        })
    }

    /// Every filter, in the order they are tried within each account.
    pub fn mail_filters(&self) -> Result<Vec<MailFilter>> {
        self.with_db(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM mail_filter ORDER BY account_id,position,id"
            ))?;
            let rows = stmt.query_map([], read_filter)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Add a filter at the end of its account's list, or change one. Returns its id.
    pub fn save_mail_filter(&self, filter: &MailFilter, now: i64) -> Result<i64> {
        let filter = filter.clone().validated()?;
        let (place, folder) = match filter.place {
            FilterPlace::Folder(id) => ("folder", Some(id)),
            FilterPlace::Archive => ("archive", None),
            FilterPlace::Trash => ("trash", None),
            FilterPlace::Stay | FilterPlace::MissingFolder => ("stay", None),
        };
        self.transaction(|tx| {
            if let Some(folder) = folder {
                let owns: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox WHERE id=?1 AND account_id=?2)",
                    params![folder, filter.account],
                    |row| row.get(0),
                )?;
                ensure!(owns, "Choose a folder on the same account.");
            }
            if let Some(tag) = filter.tag {
                let owns: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox WHERE id=?1 AND account_id=?2
                        AND kind IN ('tag','label'))",
                    params![tag, filter.account],
                    |row| row.get(0),
                )?;
                ensure!(owns, "Choose a tag on the same account.");
            }
            if filter.id != 0 {
                let changed = tx.execute(
                    "UPDATE mail_filter SET enabled=?3,from_text=?4,to_text=?5,subject_text=?6,
                        list_text=?7,has_attachment=?8,place=?9,folder_id=?10,mark_read=?11,
                        flag=?12,quiet=?13,tag_id=?14
                     WHERE id=?1 AND account_id=?2 AND gmail_filter IS NULL",
                    params![
                        filter.id,
                        filter.account,
                        filter.enabled,
                        filter.from,
                        filter.to,
                        filter.subject,
                        filter.list,
                        filter.has_attachment,
                        place,
                        folder,
                        filter.mark_read,
                        filter.flag,
                        filter.quiet,
                        filter.tag
                    ],
                )?;
                ensure!(
                    changed == 1,
                    "Remove this filter from Gmail before changing it."
                );
                return Ok(filter.id);
            }
            // A first filter starts with the mail that arrives after it.
            tx.execute(
                "UPDATE account SET filters_through=COALESCE(
                    (SELECT seq FROM sqlite_sequence WHERE name='mail_notification_arrival'),0)
                 WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM mail_filter WHERE account_id=?1)",
                [filter.account],
            )?;
            tx.execute(
                "INSERT INTO mail_filter(account_id,enabled,from_text,to_text,subject_text,
                    list_text,has_attachment,place,folder_id,mark_read,flag,quiet,created_at,
                    tag_id,position)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,
                    (SELECT COALESCE(max(position),0)+1 FROM mail_filter WHERE account_id=?1))",
                params![
                    filter.account,
                    filter.enabled,
                    filter.from,
                    filter.to,
                    filter.subject,
                    filter.list,
                    filter.has_attachment,
                    place,
                    folder,
                    filter.mark_read,
                    filter.flag,
                    filter.quiet,
                    now,
                    filter.tag
                ],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }

    pub fn set_mail_filter_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE mail_filter SET enabled=?2 WHERE id=?1",
                params![id, enabled],
            )?;
            Ok(())
        })
    }

    pub fn delete_mail_filter(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            let changed = conn.execute(
                "DELETE FROM mail_filter WHERE id=?1 AND gmail_filter IS NULL",
                [id],
            )?;
            ensure!(
                changed == 1,
                "Remove this filter from Gmail before deleting it."
            );
            Ok(())
        })
    }

    /// Swap a filter with the one tried just before it.
    pub fn raise_mail_filter(&self, id: i64) -> Result<()> {
        self.transaction(|tx| {
            let above: Option<(i64, i64, i64)> = tx
                .query_row(
                    "SELECT above.id,above.position,this.position
                     FROM mail_filter this JOIN mail_filter above
                       ON above.account_id=this.account_id AND above.position<this.position
                     WHERE this.id=?1 ORDER BY above.position DESC LIMIT 1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((above, higher, lower)) = above {
                tx.execute(
                    "UPDATE mail_filter SET position=CASE id WHEN ?1 THEN ?3 ELSE ?4 END
                     WHERE id IN (?1,?2)",
                    params![id, above, higher, lower],
                )?;
            }
            Ok(())
        })
    }

    /// Remember, or forget, the rule Snail made in Gmail for this filter.
    pub fn set_mail_filter_gmail(&self, id: i64, gmail: Option<&str>) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE mail_filter SET gmail_filter=?2 WHERE id=?1",
                params![id, gmail],
            )?;
            Ok(())
        })
    }

    /// Run the account's filters over what reached its Inbox since the last time. Returns how
    /// many messages a filter handled. Call after a sync, before notifications are collected.
    pub fn filter_new_mail(&self, account: i64, now: i64) -> Result<usize> {
        let (after, through): (i64, i64) = self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT filters_through,COALESCE((SELECT seq FROM sqlite_sequence
                    WHERE name='mail_notification_arrival'),0) FROM account WHERE id=?1",
                [account],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })?;
        if after >= through {
            return Ok(0);
        }
        let filters = self.enabled_filters(account)?;
        let mut handled = 0;
        if !filters.is_empty() {
            let fresh = self.with_db(|conn| {
                let mut stmt = conn.prepare(&format!(
                    "{CANDIDATE} FROM mail_notification_arrival a
                     JOIN message m ON m.id=a.message_id JOIN mailbox b ON b.id=m.mailbox_id
                     WHERE a.account_id=?1 AND a.sequence>?2 AND a.sequence<=?3
                       AND b.kind='inbox' AND m.local_blocked=0
                       AND COALESCE(m.internal_date,m.date,0)>=
                           (SELECT min(created_at) FROM mail_filter WHERE account_id=?1)-?4
                       AND NOT EXISTS(SELECT 1 FROM mail_filter_handled h
                           WHERE h.account_id=?1 AND h.message_key=m.message_id AND h.at<?5)
                     ORDER BY a.sequence"
                ))?;
                let rows = stmt.query_map(
                    params![
                        account,
                        after,
                        through,
                        ARRIVAL_SLACK_SECS,
                        now - SAME_DELIVERY_SECS
                    ],
                    read_candidate,
                )?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })?;
            for batch in fresh.chunks(BATCH) {
                handled += self
                    .apply_filters(account, &filters, batch, None, true, now)?
                    .0;
            }
        }
        self.with_db(|conn| {
            conn.execute(
                "UPDATE account SET filters_through=?2 WHERE id=?1",
                params![account, through],
            )?;
            conn.execute(
                "DELETE FROM mail_filter_handled WHERE account_id=?1 AND at<?2",
                params![account, now - REMEMBER_SECS],
            )?;
            Ok(())
        })?;
        Ok(handled)
    }

    /// Run the account's filters over a folder now. Returns how many messages changed and the
    /// queued operations, for Undo.
    pub fn filter_folder(&self, mailbox: i64, now: i64) -> Result<(usize, Vec<i64>)> {
        let (account, kind, label): (i64, String, Option<String>) = self.with_db(|conn| {
            conn.query_row(
                "SELECT account_id,kind,provider_key FROM mailbox WHERE id=?1",
                [mailbox],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .context("That folder is no longer available.")
        })?;
        let filters = self.enabled_filters(account)?;
        if filters.is_empty() {
            return Ok((0, Vec::new()));
        }
        // A Gmail label is a folder whose messages are stored under Inbox or Archive.
        let label = label.filter(|_| kind == "label");
        let messages = self.with_db(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{CANDIDATE} FROM message m LEFT JOIN mailbox b ON b.id=m.mailbox_id
                 WHERE m.account_id=?1 AND m.local_blocked=0 AND m.snoozed_until IS NULL
                   AND (m.mailbox_id=?2 OR (?3 IS NOT NULL AND m.provider='gmail' AND EXISTS(
                       SELECT 1 FROM json_each(CASE WHEN json_valid(m.labels_json)
                           THEN m.labels_json END) WHERE value=?3)))
                 ORDER BY m.id"
            ))?;
            let rows = stmt.query_map(params![account, mailbox, label], read_candidate)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut changed = 0;
        let mut operations = Vec::new();
        for batch in messages.chunks(BATCH) {
            let (count, mut ops) =
                self.apply_filters(account, &filters, batch, Some(mailbox), false, now)?;
            changed += count;
            operations.append(&mut ops);
        }
        Ok((changed, operations))
    }

    fn enabled_filters(&self, account: i64) -> Result<Vec<MailFilter>> {
        Ok(self
            .mail_filters()?
            .into_iter()
            .filter(|filter| {
                filter.account == account
                    && filter.enabled
                    && filter.place != FilterPlace::MissingFolder
            })
            .collect())
    }

    /// First match wins. Messages are opened outside the transaction, and only when needed.
    fn apply_filters(
        &self,
        account: i64,
        filters: &[MailFilter],
        messages: &[Candidate],
        folder: Option<i64>,
        arriving: bool,
        now: i64,
    ) -> Result<(usize, Vec<i64>)> {
        let matched: Vec<(&Candidate, &MailFilter)> = messages
            .iter()
            .filter_map(|message| {
                let envelope = Envelope {
                    from_name: &message.from_name,
                    from_addr: &message.from_addr,
                    to: &message.to,
                    subject: &message.subject,
                    has_attachment: message.has_attachment,
                };
                let headers = || {
                    message.headers.get_or_init(|| {
                        message
                            .raw_hash
                            .as_deref()
                            .and_then(|hash| self.cache().get(hash).ok().flatten())
                            .map(|raw| Headers::read(&raw))
                            .unwrap_or_default()
                    })
                };
                filters
                    .iter()
                    .find(|filter| filter.matches(envelope, headers))
                    .map(|filter| (message, filter))
            })
            .collect();
        if matched.is_empty() {
            return Ok((0, Vec::new()));
        }
        self.transaction(|tx| {
            let mut handled = 0;
            let mut operations = Vec::new();
            for (message, filter) in &matched {
                let mut actions = message.actions(filter, folder.or(message.mailbox));
                if let Some(tag) = filter.tag
                    && super::tags::has_tag(tx, message.id, tag)?
                {
                    actions.retain(|action| !matches!(action, TriageAction::Tag { .. }));
                }
                for action in &actions {
                    let key: String =
                        tx.query_row("SELECT 'filter:'||lower(hex(randomblob(16)))", [], |row| {
                            row.get(0)
                        })?;
                    operations.push(Self::apply_triage_in(tx, message.id, action, &key, now)?);
                }
                if arriving {
                    if filter.quiet {
                        tx.execute(
                            "DELETE FROM mail_notification_arrival WHERE message_id=?1",
                            [message.id],
                        )?;
                    }
                    tx.execute(
                        "INSERT INTO mail_filter_handled(account_id,message_key,at)
                         SELECT ?1,?2,?3 WHERE ?2 IS NOT NULL
                         ON CONFLICT(account_id,message_key) DO NOTHING",
                        params![account, message.message_key, now],
                    )?;
                }
                if arriving || !actions.is_empty() {
                    handled += 1;
                }
            }
            Ok((handled, operations))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewMessage, NotificationRange, ProviderRef};

    const NOW: i64 = 1_800_000_000;

    struct Fixture {
        store: Store,
        account: i64,
        inbox: i64,
        folder: i64,
        uid: std::cell::Cell<u32>,
    }

    fn fixture() -> Fixture {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("imap", "me@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "INBOX", "inbox").unwrap();
        let folder = store.ensure_mailbox(account, "Shops", "other").unwrap();
        Fixture {
            store,
            account,
            inbox,
            folder,
            uid: std::cell::Cell::new(1),
        }
    }

    impl Fixture {
        fn arrive(&self, from: &str, message_id: &str, date: i64) -> i64 {
            let uid = self.uid.get();
            self.uid.set(uid + 1);
            self.store
                .insert_message(&NewMessage {
                    account_id: self.account,
                    mailbox_id: Some(self.inbox),
                    provider: Some(ProviderRef::Imap {
                        uid,
                        uidvalidity: 1,
                        modseq: None,
                    }),
                    message_id: Some(message_id.into()),
                    from_addr: Some(from.into()),
                    subject: Some("Order".into()),
                    date: Some(date),
                    unread: true,
                    ..Default::default()
                })
                .unwrap()
        }

        fn filter(&self) -> MailFilter {
            MailFilter {
                account: self.account,
                enabled: true,
                from: "shop".into(),
                place: FilterPlace::Folder(self.folder),
                mark_read: true,
                ..Default::default()
            }
        }

        fn state(&self, id: i64) -> (i64, bool) {
            self.store
                .with_db(|conn| {
                    Ok(conn.query_row(
                        "SELECT mailbox_id,unread FROM message WHERE id=?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?)
                })
                .unwrap()
        }
    }

    #[test]
    fn new_mail_is_filed_once_and_mail_put_back_stays() {
        let f = fixture();
        let before = f.arrive("shop@example.net", "a@x", NOW - 10);
        f.store.save_mail_filter(&f.filter(), NOW).unwrap();
        let shop = f.arrive("shop@example.net", "b@x", NOW - 3 * 3600);
        let friend = f.arrive("friend@example.net", "c@x", NOW);
        let old = f.arrive("shop@example.net", "d@x", NOW - 40 * 86_400);
        assert_eq!(f.store.filter_new_mail(f.account, NOW).unwrap(), 1);
        assert_eq!(f.state(shop), (f.folder, false));
        for id in [before, friend, old] {
            assert_eq!(f.state(id), (f.inbox, true));
        }
        // The read change is queued before the move, for the server.
        let queued: Vec<String> = f
            .store
            .settled_ops(f.account, NOW, 10)
            .unwrap()
            .into_iter()
            .map(|op| op.operation)
            .collect();
        assert_eq!(queued, ["mark_read", "move"]);
        assert_eq!(f.store.filter_new_mail(f.account, NOW).unwrap(), 0);

        // Moved back from another device: the same message arrives in the Inbox again.
        let again = f.arrive("shop@example.net", "b@x", NOW - 3 * 3600);
        assert_eq!(f.store.filter_new_mail(f.account, NOW + 3600).unwrap(), 0);
        assert_eq!(f.state(again), (f.inbox, true));
    }

    #[test]
    fn the_first_match_wins_and_order_can_change() {
        let f = fixture();
        let first = f.store.save_mail_filter(&f.filter(), NOW).unwrap();
        let second = f
            .store
            .save_mail_filter(
                &MailFilter {
                    place: FilterPlace::Stay,
                    mark_read: false,
                    flag: true,
                    ..f.filter()
                },
                NOW,
            )
            .unwrap();
        let one = f.arrive("shop@example.net", "a@x", NOW);
        f.store.filter_new_mail(f.account, NOW).unwrap();
        assert_eq!(f.state(one).0, f.folder);
        assert!(!f.store.message_flagged(one).unwrap());

        f.store.raise_mail_filter(second).unwrap();
        f.store.raise_mail_filter(second).unwrap();
        let order: Vec<i64> = f
            .store
            .mail_filters()
            .unwrap()
            .iter()
            .map(|filter| filter.id)
            .collect();
        assert_eq!(order, [second, first]);
        let two = f.arrive("shop@example.net", "b@x", NOW);
        f.store.filter_new_mail(f.account, NOW).unwrap();
        assert_eq!(f.state(two).0, f.inbox);
        assert!(f.store.message_flagged(two).unwrap());
    }

    #[test]
    fn a_quiet_filter_only_stops_the_notification() {
        let f = fixture();
        f.store
            .save_mail_filter(
                &MailFilter {
                    place: FilterPlace::Stay,
                    mark_read: false,
                    quiet: true,
                    ..f.filter()
                },
                NOW,
            )
            .unwrap();
        let quiet = f.arrive("shop@example.net", "a@x", NOW);
        let loud = f.arrive("friend@example.net", "b@x", NOW);
        assert_eq!(f.store.filter_new_mail(f.account, NOW).unwrap(), 1);
        assert_eq!(f.state(quiet), (f.inbox, true));
        let range = NotificationRange {
            account: f.account,
            after: 0,
            through: f.store.notification_watermark().unwrap(),
        };
        let alerts = f
            .store
            .collect_mail_alerts(&[range], NOW, 86_400, 10, 3)
            .unwrap();
        assert_eq!(
            alerts.iter().map(|a| a.message.id).collect::<Vec<_>>(),
            [loud]
        );
    }

    #[test]
    fn a_folder_run_covers_old_mail_and_can_be_undone() {
        let f = fixture();
        let old = f.arrive("shop@example.net", "a@x", NOW - 90 * 86_400);
        f.store.save_mail_filter(&f.filter(), NOW).unwrap();
        let (count, ops) = f.store.filter_folder(f.inbox, NOW).unwrap();
        assert_eq!((count, ops.len()), (1, 2));
        assert_eq!(f.state(old), (f.folder, false));
        // Nothing left to change, there or in the folder it was filed into.
        assert_eq!(f.store.filter_folder(f.inbox, NOW).unwrap().0, 0);
        assert_eq!(f.store.filter_folder(f.folder, NOW).unwrap().0, 0);
        f.store.undo_mail_operations(&ops, NOW).unwrap();
        assert_eq!(f.state(old), (f.inbox, true));
    }

    #[test]
    fn a_gmail_label_run_finds_mail_stored_under_inbox() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        store
            .register_gmail_label(account, "Label_1", "News")
            .unwrap();
        let label = store
            .mailboxes()
            .unwrap()
            .into_iter()
            .find(|row| row.kind == "label")
            .unwrap()
            .id;
        let id = store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(inbox),
                provider: Some(ProviderRef::Gmail {
                    id: "m1".into(),
                    thread_id: None,
                    history_id: None,
                }),
                from_addr: Some("shop@example.net".into()),
                labels_json: Some(r#"["INBOX","Label_1"]"#.into()),
                date: Some(NOW),
                ..Default::default()
            })
            .unwrap();
        store
            .save_mail_filter(
                &MailFilter {
                    account,
                    enabled: true,
                    from: "shop".into(),
                    flag: true,
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        assert_eq!(store.filter_folder(label, NOW).unwrap().0, 1);
        assert!(store.message_flagged(id).unwrap());
    }

    #[test]
    fn a_deleted_folder_and_a_gmail_rule_are_both_respected() {
        let f = fixture();
        let id = f.store.save_mail_filter(&f.filter(), NOW).unwrap();
        f.store
            .set_mail_filter_gmail(id, Some("remote-rule"))
            .unwrap();
        assert!(f.store.delete_mail_filter(id).is_err());
        assert!(
            f.store
                .save_mail_filter(&MailFilter { id, ..f.filter() }, NOW)
                .is_err()
        );
        f.store.set_mail_filter_gmail(id, None).unwrap();
        f.store
            .with_db(|conn| Ok(conn.execute("DELETE FROM mailbox WHERE id=?1", [f.folder])?))
            .unwrap();
        assert_eq!(
            f.store.mail_filters().unwrap()[0].place,
            FilterPlace::MissingFolder
        );
        let message = f.arrive("shop@example.net", "a@x", NOW);
        assert_eq!(f.store.filter_new_mail(f.account, NOW).unwrap(), 0);
        assert_eq!(f.state(message), (f.inbox, true));
        f.store.delete_mail_filter(id).unwrap();
        assert!(f.store.mail_filters().unwrap().is_empty());
    }

    #[test]
    fn a_filter_tags_mail_and_a_refused_tag_comes_off_again() {
        let f = fixture();
        let tag = f.store.ensure_tag(f.account, "$label2").unwrap();
        f.store
            .save_mail_filter(
                &MailFilter {
                    tag: Some(tag),
                    place: FilterPlace::Stay,
                    mark_read: false,
                    ..f.filter()
                },
                NOW,
            )
            .unwrap();
        let message = f.arrive("shop@example.net", "a@x", NOW);
        let names = || -> Vec<String> {
            let mut tags = f.store.message_tags(&[message]).unwrap();
            let tags = tags.remove(&message).unwrap_or_default();
            tags.into_iter().map(|tag| tag.name).collect()
        };
        assert_eq!(f.store.filter_new_mail(f.account, NOW).unwrap(), 1);
        assert_eq!(names(), ["Work"]);
        assert_eq!(f.state(message), (f.inbox, true));
        // Running it again finds nothing to do.
        assert_eq!(f.store.filter_folder(f.inbox, NOW).unwrap().0, 0);

        let op = f.store.settled_ops(f.account, NOW, 10).unwrap().remove(0);
        f.store
            .set_op_state(op.id, "dead", Some("no tags here"), NOW)
            .unwrap();
        assert_eq!(f.store.rollback_failed_triage(NOW).unwrap(), 1);
        assert!(names().is_empty());

        // A server folder with the tag's name keeps the name.
        f.store
            .register_imap_folder(f.account, "Work", "other")
            .unwrap();
        let names: Vec<_> = f.store.tags(f.account).unwrap();
        assert!(names.iter().any(|tag| tag.name == "Work (tag)"));
    }
}
