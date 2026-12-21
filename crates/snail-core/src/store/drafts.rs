use super::*;
use crate::mime;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DraftEncryption {
    OpenPgp,
    Smime,
}

#[derive(Clone, Debug)]
pub struct DraftReplica {
    pub id: i64,
    pub message: Option<i64>,
    pub raw_hash: Option<String>,
    pub remote_id: Option<String>,
    pub remote_version: Option<String>,
    pub synced_hash: Option<String>,
    pub private: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteDraft {
    pub id: String,
    pub version: String,
}

impl DraftReplica {
    pub fn dirty(&self) -> bool {
        self.raw_hash != self.synced_hash
    }
    pub fn remote(&self) -> Option<RemoteDraft> {
        Some(RemoteDraft {
            id: self.remote_id.clone()?,
            version: self.remote_version.clone()?,
        })
    }
}

impl Store {
    pub fn draft_encryption(&self, message: i64) -> Result<Option<DraftEncryption>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT encryption FROM draft_replica WHERE message_id=?1 AND private=1",
                    [message],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .map(|kind| {
                    if kind.as_deref() == Some("smime") {
                        DraftEncryption::Smime
                    } else {
                        DraftEncryption::OpenPgp
                    }
                }))
        })
    }

    pub fn discard_editable_draft(&self, id: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "DELETE FROM message WHERE id=?1 AND provider='local' AND
                EXISTS(SELECT 1 FROM draft_replica d WHERE d.message_id=message.id)",
                [id],
            )? == 1)
        })
    }
    pub fn note_draft_sync_attempt(&self, account: i64, now: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "INSERT INTO draft_sync_attempt VALUES (?1,?2) ON CONFLICT(account_id)
                DO UPDATE SET attempted_at=excluded.attempted_at",
                params![account, now],
            )?;
            Ok(())
        })
    }

    pub fn due_draft_accounts(&self, now: i64) -> Result<Vec<i64>> {
        self.with_db(|conn| {
            let mut query = conn.prepare("SELECT DISTINCT d.account_id FROM draft_replica d
                LEFT JOIN message m ON m.id=d.message_id
                LEFT JOIN draft_sync_attempt a ON a.account_id=d.account_id
                WHERE d.changed_at <= ?1-2 AND (a.attempted_at IS NULL OR a.attempted_at <= ?1-20)
                AND EXISTS(SELECT 1 FROM mailbox b WHERE b.account_id=d.account_id AND b.kind='drafts' AND b.sync_enabled=1)
                AND ((d.remote_id IS NOT NULL AND (d.private=1 OR d.message_id IS NULL))
                    OR (d.private=0 AND m.raw_hash IS NOT d.synced_hash))")?;
            let rows = query.query_map([now], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn save_editable_draft(
        &self,
        account: i64,
        previous: Option<(i64, &str)>,
        raw: &[u8],
        private: bool,
        now: i64,
    ) -> Result<(i64, String)> {
        self.save_draft_encrypted(
            account,
            previous,
            raw,
            private.then_some(DraftEncryption::OpenPgp),
            now,
        )
    }

    pub fn save_draft_encrypted(
        &self,
        account: i64,
        previous: Option<(i64, &str)>,
        raw: &[u8],
        encryption: Option<DraftEncryption>,
        now: i64,
    ) -> Result<(i64, String)> {
        let parsed = mime::parse_raw(raw)?;
        let hash = self.cache().put(raw)?;
        let (mailbox, _) = self.mailbox_by_kind(account, "drafts")?.map_or_else(
            || {
                self.ensure_mailbox(account, "Drafts", "drafts")
                    .map(|id| (id, String::new()))
            },
            Ok,
        )?;
        let id = self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let existing = if let Some((id, hash)) = previous {
                tx.query_row("SELECT id FROM message WHERE id=?1 AND account_id=?2
                    AND mailbox_id=?3 AND raw_hash=?4", params![id,account,mailbox,hash], |row| row.get(0)).optional()?
            } else { None };
            let id = put_draft(&tx, account, mailbox, existing, &hash, &parsed, now)?;
            let mode = encryption.map(|kind| match kind {DraftEncryption::OpenPgp=>"openpgp",DraftEncryption::Smime=>"smime"});
            tx.execute("INSERT INTO draft_replica(account_id,message_id,private,changed_at,encryption)
                VALUES (?1,?2,?3,?4,?5)
                ON CONFLICT(message_id) DO UPDATE SET private=excluded.private,changed_at=excluded.changed_at,
                    encryption=excluded.encryption",
                params![account,id,encryption.is_some(),now,mode])?;
            tx.commit()?;
            Ok(id)
        })?;
        Ok((id, hash))
    }

    pub fn draft_replicas(&self, account: i64) -> Result<Vec<DraftReplica>> {
        self.with_db(|conn| {
            let mut query = conn.prepare("SELECT d.id,d.message_id,m.raw_hash,d.remote_id,d.remote_version,d.synced_hash,d.private
                FROM draft_replica d LEFT JOIN message m ON d.message_id=m.id
                WHERE d.account_id=?1 ORDER BY d.id")?;
            let rows = query.query_map([account], |row| Ok(DraftReplica {
                id: row.get(0)?, message: row.get(1)?, raw_hash: row.get(2)?,
                remote_id: row.get(3)?, remote_version: row.get(4)?, synced_hash: row.get(5)?,
                private: row.get(6)?,
            }))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn import_remote_draft(
        &self,
        account: i64,
        mailbox: i64,
        local: Option<&DraftReplica>,
        remote: &RemoteDraft,
        raw: &[u8],
        now: i64,
    ) -> Result<bool> {
        let parsed = mime::parse_raw(raw)?;
        let hash = self.cache().put(raw)?;
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let existing = if let Some(snapshot) = local {
                if !replica_unchanged(&tx, snapshot)? { return Ok(false); }
                snapshot.message
            } else { None };
            let id = put_draft(&tx, account, mailbox, existing, &hash, &parsed, now)?;
            if let Some(local) = local {
                tx.execute("UPDATE draft_replica SET message_id=?2,remote_id=?3,remote_version=?4,synced_hash=?5 WHERE id=?1",
                    params![local.id,id,remote.id,remote.version,hash])?;
            } else {
                tx.execute("INSERT INTO draft_replica(account_id,message_id,remote_id,remote_version,synced_hash,changed_at)
                    VALUES (?1,?2,?3,?4,?5,?6)", params![account,id,remote.id,remote.version,hash,now])?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    /// Record the exact local snapshot written, even when autosave produced a newer local edit
    /// while the request was in flight. That newer edit will still be dirty on the next pass.
    pub fn note_draft_upload(&self, id: i64, remote: &RemoteDraft, hash: &str) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("UPDATE draft_replica SET remote_id=?2,remote_version=?3,synced_hash=?4 WHERE id=?1",
                params![id,remote.id,remote.version,hash])?;
            Ok(())
        })
    }

    pub fn unlink_draft(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("UPDATE draft_replica SET remote_id=NULL,remote_version=NULL,synced_hash=NULL WHERE id=?1", [id])?;
            Ok(())
        })
    }

    pub fn remove_draft_replica(&self, snapshot: &DraftReplica) -> Result<bool> {
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            if !replica_unchanged(&tx, snapshot)? {
                return Ok(false);
            }
            tx.execute("DELETE FROM draft_replica WHERE id=?1", [snapshot.id])?;
            if let Some(id) = snapshot.message {
                tx.execute("DELETE FROM message WHERE id=?1", [id])?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn remove_legacy_draft_copies(&self, account: i64, mailbox: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM message WHERE account_id=?1 AND mailbox_id=?2
                AND provider IN ('gmail','imap') AND NOT EXISTS (SELECT 1 FROM draft_replica d WHERE d.message_id=message.id)", params![account,mailbox])?;
            Ok(())
        })
    }
}

fn replica_unchanged(conn: &Connection, snapshot: &DraftReplica) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM draft_replica d LEFT JOIN message m ON m.id=d.message_id
         WHERE d.id=?1 AND d.message_id IS ?2 AND m.raw_hash IS ?3 AND d.private=?4",
            params![
                snapshot.id,
                snapshot.message,
                snapshot.raw_hash,
                snapshot.private
            ],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub(super) fn put_draft(
    conn: &Connection,
    account: i64,
    mailbox: i64,
    existing: Option<i64>,
    hash: &str,
    parsed: &mime::ParsedMessage,
    now: i64,
) -> Result<i64> {
    let id = if let Some(id) = existing {
        id
    } else {
        conn.execute(
            "INSERT INTO message(account_id,mailbox_id,provider,gmail_id,unread)
            VALUES (?1,?2,'local',?3,0)",
            params![
                account,
                mailbox,
                format!("draft-{:032x}", rand::random::<u128>())
            ],
        )?;
        conn.last_insert_rowid()
    };
    conn.execute(
        "UPDATE message SET subject=?2,from_name=?3,from_addr=?4,to_json=?5,
        date=?6,preview=?7,body_text=?8,raw_hash=?9,message_id=?10,in_reply_to=?11,
        references_header=?12,has_attachments=?13 WHERE id=?1",
        params![
            id,
            parsed.subject,
            parsed.from_name,
            parsed.from_addr,
            serde_json::to_string(&parsed.to)?,
            now,
            parsed.preview,
            parsed.plain.as_deref().map(mime::search_text),
            hash,
            parsed.message_id,
            parsed.in_reply_to,
            parsed.references,
            !parsed.attachments.is_empty()
        ],
    )?;
    Ok(id)
}
