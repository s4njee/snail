//! Mail kept on this computer only (backlogv2 S6.2), and moving or copying mail between accounts
//! (S7.5). Local mail hangs off the same `kind = 'local'` account as local calendars and contacts.
//! Its rows use the `import-` ids that the archive packs and that no sync touches.

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension as _, params};

use super::{MailboxRow, NewMessage, ProviderRef, Store, recount_touch, resolve_target_mailbox};
use crate::mime;
use crate::triage::TriageAction;

/// The `pending_op` that puts a message into another account's folder.
const TRANSFER: &str = "transfer";
/// The finished operation that recorded a local copy, so that Undo can take it away again.
const COPIED: &str = "copied";
/// Tries before a transfer is given up and left for the user to retry.
const MAX_ATTEMPTS: i64 = 8;

/// A message to file on this computer.
#[derive(Clone, Debug, Default)]
pub struct LocalMessage<'a> {
    pub raw: &'a [u8],
    pub unread: bool,
    pub starred: bool,
    pub received: Option<i64>,
    /// Tag keywords, as IMAP and Thunderbird have them.
    pub tags: Vec<String>,
}

/// A message on its way to another account's server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub op: i64,
    pub raw: Vec<u8>,
    pub folder: MailboxRow,
    /// The Gmail label id, or the key of a label read over IMAP.
    pub label: Option<String>,
    pub unread: bool,
    pub starred: bool,
    pub received: Option<i64>,
    pub tags: Vec<String>,
    /// An earlier try may have reached the server.
    pub retry: bool,
}

impl Store {
    /// The kinds that matter for local mail: where Delete and Archive put things. A local Inbox is
    /// an ordinary folder, so old mail does not count as new.
    fn local_kind(name: &str) -> &'static str {
        match name.to_ascii_lowercase().as_str() {
            "trash" => "trash",
            "archive" | "archives" => "archive",
            _ => "other",
        }
    }

    pub fn is_local_account(&self, account: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT kind='local' FROM account WHERE id=?1",
                    [account],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(false))
        })
    }

    /// A folder on this computer, made when it is not there.
    pub fn local_folder(&self, name: &str, now: i64) -> Result<i64> {
        let name = name.trim().trim_matches('/');
        ensure!(!name.is_empty(), "Enter a folder name.");
        let account = self.local_calendar_account(now)?;
        self.ensure_mailbox(account, name, Self::local_kind(name))
    }

    pub fn rename_local_folder(&self, folder: &MailboxRow, name: &str) -> Result<()> {
        let name = name.trim().trim_matches('/').to_owned();
        ensure!(
            self.is_local_account(folder.account_id)?,
            "Choose a folder on this computer."
        );
        self.transaction(|tx| {
            let nested = format!("{}/", folder.name);
            let rows: Vec<(i64, String)> = tx
                .prepare(
                    "SELECT id, name FROM mailbox
                     WHERE account_id=?1 AND (id=?2 OR substr(name,1,length(?3))=?3)",
                )?
                .query_map(params![folder.account_id, folder.id, nested], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (id, old) in rows {
                let moved = format!("{name}{}", &old[folder.name.len()..]);
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox WHERE account_id=?1 AND name=?2 AND id<>?3)",
                    params![folder.account_id, moved, id],
                    |row| row.get(0),
                )?;
                ensure!(!taken, "There is already a folder named “{moved}”.");
                tx.execute(
                    "UPDATE mailbox SET name=?2, kind=?3 WHERE id=?1",
                    params![id, moved, Self::local_kind(&moved)],
                )?;
            }
            Ok(())
        })
    }

    /// Remove a folder on this computer. Its mail goes to the local Trash.
    pub fn delete_local_folder(&self, folder: &MailboxRow) -> Result<()> {
        ensure!(
            self.is_local_account(folder.account_id)?,
            "Choose a folder on this computer."
        );
        ensure!(folder.kind != "trash", "The Trash can only be emptied.");
        self.transaction(|tx| {
            let trash = resolve_target_mailbox(tx, folder.account_id, "Trash")?;
            tx.execute(
                "UPDATE message SET mailbox_id=?2 WHERE mailbox_id=?1",
                params![folder.id, trash],
            )?;
            tx.execute("DELETE FROM mailbox WHERE id=?1", [folder.id])?;
            recount_touch(tx, trash)
        })
    }

    pub fn local_trash_count(&self) -> Result<usize> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM message m JOIN mailbox b ON b.id=m.mailbox_id
                 JOIN account a ON a.id=b.account_id WHERE a.kind='local' AND b.kind='trash'",
                [],
                |row| row.get::<_, i64>(0),
            )? as usize)
        })
    }

    /// Whether there are mail folders on this computer.
    pub fn has_local_mail(&self) -> Result<bool> {
        self.with_db(read_has_local_mail)
    }

    /// The same, or `None` while something else is using the store: for drawing.
    pub fn has_local_mail_if_free(&self) -> Option<Result<bool>> {
        self.conn
            .try_lock()
            .ok()
            .map(|conn| read_has_local_mail(&conn))
    }

    /// Delete what is in the local Trash for good. Returns how many messages went.
    pub fn empty_local_trash(&self) -> Result<usize> {
        self.transaction(|tx| {
            let folders: Vec<i64> = tx
                .prepare(
                    "SELECT b.id FROM mailbox b JOIN account a ON a.id=b.account_id
                     WHERE a.kind='local' AND b.kind='trash'",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut gone = 0;
            for folder in folders {
                gone += tx.execute("DELETE FROM message WHERE mailbox_id=?1", [folder])?;
                recount_touch(tx, folder)?;
            }
            Ok(gone)
        })
    }

    /// File a message in a folder on this computer. `None` when an earlier import did already,
    /// wherever the message has been moved to since. Recount the folder afterwards.
    pub fn import_local(&self, folder: i64, message: &LocalMessage<'_>) -> Result<Option<i64>> {
        let hash = crate::cache::hash_bytes(message.raw);
        self.file_local(folder, message, format!("import-{folder}-{hash}"))
    }

    fn file_local(
        &self,
        folder: i64,
        message: &LocalMessage<'_>,
        id: String,
    ) -> Result<Option<i64>> {
        let account: i64 = self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT account_id FROM mailbox WHERE id=?1",
                [folder],
                |row| row.get(0),
            )?)
        })?;
        if self.gmail_message_exists(account, &id)? {
            return Ok(None);
        }
        // Keep a message that can't be read: its bytes are all there is of it.
        let parsed = mime::parse_raw(message.raw).unwrap_or_default();
        let thread = self.thread_by_headers(
            account,
            parsed.message_id.as_deref(),
            parsed.references.as_deref(),
            parsed.in_reply_to.as_deref(),
            parsed.subject.as_deref(),
        )?;
        let raw_hash = self.cache().put(message.raw)?;
        let mut tags = Vec::new();
        for tag in &message.tags {
            if crate::tags::is_tag(tag) {
                self.ensure_tag(account, tag)?;
                tags.push(crate::tags::normalize(tag));
            }
        }
        self.insert_message(&NewMessage {
            account_id: account,
            mailbox_id: Some(folder),
            thread_id: Some(thread),
            provider: Some(ProviderRef::Gmail {
                id,
                thread_id: None,
                history_id: None,
            }),
            message_id: parsed.message_id,
            in_reply_to: parsed.in_reply_to,
            references: parsed.references,
            subject: parsed.subject,
            from_name: parsed.from_name,
            from_addr: parsed.from_addr,
            to_json: Some(serde_json::to_string(&parsed.to)?),
            date: parsed.date.or(message.received),
            internal_date: message.received,
            preview: parsed.preview,
            unread: message.unread,
            starred: message.starred,
            has_attachments: !parsed.attachments.is_empty(),
            body_text: parsed.plain.map(|plain| mime::search_text(&plain)),
            raw_hash: Some(raw_hash),
            labels_json: (!tags.is_empty())
                .then(|| serde_json::to_string(&tags))
                .transpose()?,
            ..Default::default()
        })
        .map(Some)
    }

    /// Move or copy a message to a folder of another account. A folder on this computer has it at
    /// once; for a server's folder this queues the upload, and a moved original stays where it is
    /// until the server has the copy. Returns the operations, for Undo.
    pub fn transfer_message(
        &self,
        message: i64,
        folder: &MailboxRow,
        remove: bool,
        now: i64,
    ) -> Result<Vec<i64>> {
        let raw = self
            .raw_bytes(message)?
            .context("This message’s original is not on this computer yet.")?;
        if !self.is_local_account(folder.account_id)? {
            return self.queue_transfer(message, folder, remove, now);
        }
        let hash = crate::cache::hash_bytes(&raw);
        let source = self.transfer_source(message)?;
        let there: bool = self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM message WHERE mailbox_id=?1 AND raw_hash=?2)",
                params![folder.id, hash],
                |row| row.get(0),
            )?)
        })?;
        let mut ops = Vec::new();
        if !there {
            let copy = LocalMessage {
                raw: &raw,
                unread: source.unread,
                starred: source.starred,
                received: source.received,
                tags: source.tags,
            };
            let id = format!("import-{}-{hash}-{message}-{now}", folder.id);
            let copied = self
                .file_local(folder.id, &copy, id)?
                .context("This message is being copied already.")?;
            self.recount_mailbox(folder.id)?;
            ops.push(self.with_db(|conn| {
                conn.execute(
                    "INSERT INTO pending_op(account_id,target_kind,target_id,operation,
                        idempotency_key,attempts,state,created_at,updated_at)
                     VALUES(?1,'message',?2,?3,?4,0,'done',?5,?5)",
                    params![
                        folder.account_id,
                        copied,
                        COPIED,
                        format!("{COPIED}:{copied}"),
                        now
                    ],
                )?;
                Ok(conn.last_insert_rowid())
            })?);
        }
        if remove {
            let key = format!("moved:{message}:{}:{now}", folder.id);
            ops.push(self.apply_triage(message, &TriageAction::Trash, &key, now)?);
        }
        Ok(ops)
    }

    fn queue_transfer(
        &self,
        message: i64,
        folder: &MailboxRow,
        remove: bool,
        now: i64,
    ) -> Result<Vec<i64>> {
        ensure!(
            !matches!(folder.kind.as_str(), "tag" | "drafts"),
            "Choose a mail folder."
        );
        let payload = serde_json::json!({ "mailbox": folder.id, "remove": remove }).to_string();
        self.transaction(|tx| {
            // Doing it twice does not make two copies.
            let queued: Option<i64> = tx
                .query_row(
                    "SELECT id FROM pending_op WHERE target_kind=?1 AND target_id=?2
                     AND account_id=?3 AND payload_json=?4 AND state='pending'",
                    params![TRANSFER, message, folder.account_id, payload],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(queued) = queued {
                return Ok(vec![queued]);
            }
            tx.execute(
                "INSERT INTO pending_op(account_id,target_kind,target_id,operation,payload_json,
                    idempotency_key,attempts,state,created_at,updated_at)
                 VALUES(?1,?2,?3,?2,?4,?5,0,'pending',?6,?6)",
                params![
                    folder.account_id,
                    TRANSFER,
                    message,
                    payload,
                    format!("{TRANSFER}:{message}:{}:{now}", folder.id),
                    now
                ],
            )?;
            Ok(vec![tx.last_insert_rowid()])
        })
    }

    fn transfer_source(&self, message: i64) -> Result<Source> {
        let tags = self
            .message_tags(&[message])?
            .remove(&message)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|tag| {
                // A Gmail label has an id for a key: go by its name.
                let own = crate::tags::is_tag(&tag.key) && tag.key.starts_with("$label");
                if own {
                    Some(tag.key)
                } else {
                    crate::tags::keyword(&tag.name)
                }
            })
            .collect();
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT unread, starred, COALESCE(internal_date, date) FROM message WHERE id=?1",
                [message],
                |row| {
                    Ok(Source {
                        unread: row.get(0)?,
                        starred: row.get(1)?,
                        received: row.get(2)?,
                        tags,
                    })
                },
            )?)
        })
    }

    /// The next message waiting to go to this account's server. One whose original or folder has
    /// gone in the meantime is closed.
    pub fn next_transfer(&self, account: i64, after: i64, now: i64) -> Result<Option<Transfer>> {
        let mut after = after;
        loop {
            let next: Option<(i64, i64, String, i64)> = self.with_db(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT id,target_id,payload_json,attempts FROM pending_op
                         WHERE account_id=?1 AND target_kind=?2 AND state='pending' AND id>?3
                         ORDER BY id LIMIT 1",
                        params![account, TRANSFER, after],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?)
            })?;
            let Some((op, message, payload, attempts)) = next else {
                return Ok(None);
            };
            after = op;
            let payload: serde_json::Value = serde_json::from_str(&payload)?;
            let folder = payload["mailbox"].as_i64().unwrap_or_default();
            let folder = self.mailboxes()?.into_iter().find(|row| row.id == folder);
            let raw = self.raw_bytes(message)?;
            let (Some(folder), Some(raw)) = (folder, raw) else {
                self.set_op_state(op, "dead", Some("The message or the folder is gone."), now)?;
                continue;
            };
            let source = self.transfer_source(message)?;
            let label = self
                .gmail_folder_target(account, folder.id)?
                .and_then(|(_, key)| key);
            // Counted before the upload, so that a try cut short is known to have happened.
            self.with_db(|conn| {
                conn.execute(
                    "UPDATE pending_op SET attempts=attempts+1, updated_at=?2 WHERE id=?1",
                    params![op, now],
                )?;
                Ok(())
            })?;
            return Ok(Some(Transfer {
                op,
                raw,
                folder,
                label,
                unread: source.unread,
                starred: source.starred,
                received: source.received,
                tags: source.tags,
                retry: attempts > 0,
            }));
        }
    }

    /// The server has the copy: close the operation, and trash a moved original.
    pub fn finish_transfer(&self, op: i64, now: i64) -> Result<()> {
        let (message, payload): (i64, String) = self.with_db(|conn| {
            conn.execute(
                "UPDATE pending_op SET state='done', last_error=NULL, updated_at=?2 WHERE id=?1",
                params![op, now],
            )?;
            Ok(conn.query_row(
                "SELECT target_id,payload_json FROM pending_op WHERE id=?1",
                [op],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })?;
        let payload: serde_json::Value = serde_json::from_str(&payload)?;
        if payload["remove"].as_bool() == Some(true) && self.message(message)?.is_some() {
            self.apply_triage(message, &TriageAction::Trash, &format!("moved:{op}"), now)?;
        }
        Ok(())
    }

    /// The upload did not work. A refusal ends it; anything else is tried again.
    pub fn fail_transfer(&self, op: i64, error: &str, refused: bool, now: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE pending_op SET last_error=?2, updated_at=?3,
                    state=CASE WHEN ?4 OR attempts>=?5 THEN 'dead' ELSE 'pending' END
                 WHERE id=?1",
                params![op, error, now, refused, MAX_ATTEMPTS],
            )?;
            Ok(())
        })
    }
}

struct Source {
    unread: bool,
    starred: bool,
    received: Option<i64>,
    tags: Vec<String>,
}

/// Undo for the two operations of this module. `None` when `op` is another kind.
pub(super) fn undo(tx: &rusqlite::Transaction<'_>, op: i64, now: i64) -> Result<Option<()>> {
    let (operation, state, target): (String, String, Option<i64>) = tx.query_row(
        "SELECT operation,state,target_id FROM pending_op WHERE id=?1",
        [op],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    match operation.as_str() {
        TRANSFER => {
            ensure!(
                state != "done",
                "The other account already has the message."
            );
        }
        COPIED => {
            let folder: Option<i64> = tx
                .query_row(
                    "DELETE FROM message WHERE id=?1 RETURNING mailbox_id",
                    [target],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if let Some(folder) = folder {
                recount_touch(tx, folder)?;
            }
        }
        _ => return Ok(None),
    }
    tx.execute(
        "UPDATE pending_op SET state='cancelled', updated_at=?2 WHERE id=?1",
        params![op, now],
    )?;
    Ok(Some(()))
}

/// Mail on this computer has no server to tell, so its changes are final at once.
pub(super) fn settle(tx: &rusqlite::Transaction<'_>, account: i64) -> Result<()> {
    tx.execute(
        "UPDATE pending_op SET state='done' WHERE account_id=?1 AND state='pending'
            AND target_kind='message' AND operation<>'send'
            AND account_id IN (SELECT id FROM account WHERE kind='local')",
        [account],
    )?;
    Ok(())
}

fn read_has_local_mail(conn: &rusqlite::Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM mailbox b JOIN account a ON a.id=b.account_id
         WHERE a.kind='local' AND b.kind<>'tag')",
        [],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &[u8] = b"From: a@b.test\r\nSubject: Plans\r\nMessage-ID: <1@b.test>\r\n\
        Date: Tue, 22 Dec 2026 10:00:00 +0000\r\n\r\nHello\r\n";

    struct Fixture {
        store: Store,
        imap: i64,
        inbox: i64,
        message: i64,
    }

    impl Fixture {
        /// A flagged, tagged message in an IMAP account's Inbox.
        fn new() -> Self {
            let store = Store::open_in_memory().unwrap();
            let imap = store.insert_account("imap", "me@b.test", None, 0).unwrap();
            for (name, kind) in [("INBOX", "inbox"), ("Trash", "trash")] {
                store.register_imap_folder(imap, name, kind).unwrap();
            }
            let inbox = store.mailbox_id(imap, "INBOX").unwrap().unwrap();
            let message = store
                .insert_message(&NewMessage {
                    account_id: imap,
                    mailbox_id: Some(inbox),
                    provider: Some(ProviderRef::Imap {
                        uid: 1,
                        uidvalidity: 1,
                        modseq: None,
                    }),
                    subject: Some("Plans".into()),
                    starred: true,
                    raw_hash: Some(store.cache().put(RAW).unwrap()),
                    ..Default::default()
                })
                .unwrap();
            store
                .set_message_keywords(message, &["$label2".into()])
                .unwrap();
            Self {
                store,
                imap,
                inbox,
                message,
            }
        }

        fn folder(&self, id: i64) -> MailboxRow {
            let rows = self.store.mailboxes().unwrap();
            rows.into_iter().find(|row| row.id == id).unwrap()
        }

        /// The kind of the folder a message is in, and how many messages a folder has.
        fn place(&self) -> String {
            let id = self.store.message_mailbox(self.message).unwrap().unwrap();
            self.folder(id).kind
        }

        fn count(&self, folder: i64) -> usize {
            self.store.page(folder, 10, 0).unwrap().len()
        }
    }

    #[test]
    fn a_message_moves_to_this_computer_and_undo_brings_it_back() {
        let f = Fixture::new();
        let saved = f.store.local_folder("Projects/Old", 1).unwrap();
        let ops = f
            .store
            .transfer_message(f.message, &f.folder(saved), true, 5)
            .unwrap();
        assert_eq!((f.place(), f.count(saved)), ("trash".into(), 1));
        let copy = f.store.page(saved, 10, 0).unwrap().remove(0);
        assert!(f.store.message_flagged(copy.id).unwrap());
        assert_eq!(
            f.store.message_tags(&[copy.id]).unwrap()[&copy.id][0].name,
            "Work"
        );
        assert_eq!(f.store.raw_bytes(copy.id).unwrap().unwrap(), RAW);

        f.store.undo_mail_operations(&ops, 6).unwrap();
        assert_eq!((f.place(), f.count(saved)), ("inbox".into(), 0));
    }

    #[test]
    fn an_upload_trashes_the_original_only_once_the_server_has_it() {
        let f = Fixture::new();
        let local = f.store.local_folder("Saved", 1).unwrap();
        let copy = LocalMessage {
            raw: RAW,
            ..Default::default()
        };
        let id = f.store.import_local(local, &copy).unwrap().unwrap();
        assert_eq!(f.store.import_local(local, &copy).unwrap(), None);
        let inbox = f.folder(f.inbox);
        let first = f.store.transfer_message(id, &inbox, true, 5).unwrap();
        assert_eq!(
            f.store.transfer_message(id, &inbox, true, 6).unwrap(),
            first
        );

        let next = f.store.next_transfer(f.imap, 0, 7).unwrap().unwrap();
        assert_eq!(
            (next.op, next.retry, next.raw.as_slice()),
            (first[0], false, RAW)
        );
        f.store.fail_transfer(next.op, "offline", false, 7).unwrap();
        assert_eq!(f.count(local), 1);
        assert!(f.store.next_transfer(f.imap, 0, 8).unwrap().unwrap().retry);
        f.store.finish_transfer(next.op, 9).unwrap();
        assert_eq!(f.count(local), 0);
        assert_eq!(f.store.next_transfer(f.imap, 0, 9).unwrap(), None);
        assert_eq!(f.store.empty_local_trash().unwrap(), 1);
    }

    #[test]
    fn local_folders_are_renamed_with_what_is_in_them_and_deleted_into_the_trash() {
        let f = Fixture::new();
        let parent = f.store.local_folder("Old", 1).unwrap();
        let child = f.store.local_folder("Old/2019", 1).unwrap();
        let copy = LocalMessage {
            raw: RAW,
            ..Default::default()
        };
        f.store.import_local(child, &copy).unwrap();
        f.store
            .rename_local_folder(&f.folder(parent), "Older")
            .unwrap();
        assert_eq!(f.folder(child).name, "Older/2019");
        f.store.delete_local_folder(&f.folder(child)).unwrap();
        let account = f.folder(parent).account_id;
        let (trash, _) = f.store.mailbox_by_kind(account, "trash").unwrap().unwrap();
        assert_eq!(f.count(trash), 1);
        assert!(f.store.delete_local_folder(&f.folder(trash)).is_err());
        assert!(
            f.store
                .rename_local_folder(&f.folder(f.inbox), "x")
                .is_err()
        );
    }

    #[test]
    fn changes_to_local_mail_wait_for_no_server() {
        let f = Fixture::new();
        let folder = f.store.local_folder("Saved", 1).unwrap();
        let copy = LocalMessage {
            raw: RAW,
            unread: true,
            ..Default::default()
        };
        let id = f.store.import_local(folder, &copy).unwrap().unwrap();
        let account = f.folder(folder).account_id;
        let op = f
            .store
            .apply_triage(id, &TriageAction::Archive, "a", 2)
            .unwrap();
        f.store.mark_read_many(&[id], "r", 2).unwrap();
        assert!(f.store.settled_ops(account, 99, 10).unwrap().is_empty());
        f.store.undo_triage(op, 3).unwrap();
        assert_eq!(f.count(folder), 1);
        assert!(f.store.settled_ops(account, 99, 10).unwrap().is_empty());
    }
}
