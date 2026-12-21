use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};

use super::{AccountRow, ContactRow, Store};
use crate::contacts::{Contact, ContactBatch, email_key};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactAccess {
    Read,
    Create,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContactSyncState {
    pub google_access: Option<ContactAccess>,
    pub cursor: Option<String>,
    pub last_success: Option<i64>,
    pub last_attempt: Option<i64>,
    pub last_error: Option<String>,
}

impl Store {
    pub fn contact_sync_state(&self, account_id: i64) -> Result<ContactSyncState> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT google_access,cursor,last_success,last_attempt,last_error
                 FROM provider_contact_sync WHERE account_id=?1",
                    [account_id],
                    |row| {
                        Ok(ContactSyncState {
                            google_access: match row.get::<_, Option<String>>(0)?.as_deref() {
                                Some("read") => Some(ContactAccess::Read),
                                Some("create") => Some(ContactAccess::Create),
                                _ => None,
                            },
                            cursor: row.get(1)?,
                            last_success: row.get(2)?,
                            last_attempt: row.get(3)?,
                            last_error: row.get(4)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_default())
        })
    }

    pub fn set_google_contact_access(
        &self,
        account: &AccountRow,
        access: ContactAccess,
    ) -> Result<()> {
        self.with_db(|conn| {
            ensure_owner(conn, account)?;
            conn.execute(
                "INSERT INTO provider_contact_sync (account_id,google_access) VALUES (?1,?2)
                 ON CONFLICT(account_id) DO UPDATE SET google_access=excluded.google_access,
                      last_attempt=NULL,last_error=NULL",
                params![
                    account.id,
                    match access {
                        ContactAccess::Read => "read",
                        ContactAccess::Create => "create",
                    }
                ],
            )?;
            Ok(())
        })
    }

    pub fn record_contact_sync_failure(
        &self,
        account: &AccountRow,
        now: i64,
        message: &str,
    ) -> Result<()> {
        self.with_db(|conn| {
            ensure_owner(conn, account)?;
            conn.execute(
                "INSERT INTO provider_contact_sync (account_id,last_attempt,last_error) VALUES (?1,?2,?3)
                 ON CONFLICT(account_id) DO UPDATE SET last_attempt=excluded.last_attempt,
                                                       last_error=excluded.last_error",
                params![account.id,now,message],
            )?;
            Ok(())
        })
    }

    /// Commit the cursor only once a complete successful provider batch has been applied.
    pub fn apply_contact_batch(
        &self,
        account: &AccountRow,
        batch: ContactBatch,
        now: i64,
    ) -> Result<()> {
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            ensure_owner(&tx, account)?;
            let account_id = account.id;
            if batch.full {
                tx.execute(
                    "DELETE FROM provider_contact WHERE account_id=?1",
                    [account_id],
                )?;
            }
            for id in batch.deleted {
                tx.execute(
                    "DELETE FROM provider_contact WHERE account_id=?1 AND remote_id=?2",
                    params![account_id, id],
                )?;
            }
            for contact in batch.contacts {
                upsert(&tx, account_id, contact)?;
            }
            tx.execute(
                "INSERT INTO provider_contact_sync (account_id,cursor,last_success,last_attempt)
                 VALUES (?1,?2,?3,?3) ON CONFLICT(account_id) DO UPDATE
                 SET cursor=excluded.cursor,last_success=excluded.last_success,
                     last_attempt=excluded.last_attempt,last_error=NULL",
                params![account_id, batch.cursor, now],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Make an explicitly created contact visible immediately without advancing the pull cursor.
    pub fn record_created_contact(&self, account: &AccountRow, contact: Contact) -> Result<()> {
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            ensure_owner(&tx, account)?;
            upsert(&tx, account.id, contact)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Only match a provider contact belonging to the account receiving the message.
    pub fn saved_contact(&self, account_id: i64, address: &str) -> Result<Option<Contact>> {
        let Some(key) = email_key(address) else {
            return Ok(None);
        };
        self.with_db(|conn| {
            let found = conn
                .query_row(
                    "SELECT p.remote_id,p.name,p.phones_json,p.photo
                 FROM provider_contact_email e JOIN provider_contact p USING(account_id,remote_id)
                 WHERE e.account_id=?1 AND e.address_key=?2
                 ORDER BY p.name IS NULL, p.remote_id LIMIT 1",
                    params![account_id, key],
                    |row| {
                        Ok(Contact {
                            remote_id: row.get(0)?,
                            name: row.get(1)?,
                            phones: serde_json::from_str::<Vec<String>>(&row.get::<_, String>(2)?)
                                .unwrap_or_default(),
                            photo: row.get(3)?,
                            emails: Vec::new(),
                        })
                    },
                )
                .optional()?;
            let Some(mut contact) = found else {
                return Ok(None);
            };
            let mut stmt = conn.prepare(
                "SELECT address FROM provider_contact_email WHERE account_id=?1 AND remote_id=?2
                 ORDER BY position",
            )?;
            contact.emails = stmt
                .query_map(params![account_id, contact.remote_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(Some(contact))
        })
    }

    pub(super) fn contact_suggestions(
        &self,
        account_id: i64,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<ContactRow>> {
        let pattern = format!(
            "{}%",
            prefix
                .trim()
                .to_lowercase()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        self.with_db(|conn| {
            let mut stmt = conn.prepare(
                "WITH saved AS (
                    SELECT e.address_key,e.address,p.name,
                           ROW_NUMBER() OVER (PARTITION BY e.address_key ORDER BY p.name IS NULL,p.remote_id) AS rn
                    FROM provider_contact_email e JOIN provider_contact p USING(account_id,remote_id)
                    WHERE e.account_id=?1
                ), observed AS (
                    SELECT lower(address) AS address_key, address, name,
                           (sent*2+received) AS score,last_seen,
                           ROW_NUMBER() OVER (PARTITION BY lower(address)
                                              ORDER BY sent*2+received DESC,last_seen DESC,address) AS rn
                    FROM contact WHERE account_id=?1
                ), candidates AS (
                    SELECT s.address,COALESCE(s.name,o.name) AS name,COALESCE(o.score,0) AS score,
                           COALESCE(o.last_seen,0) AS last_seen,1 AS in_book
                    FROM saved s LEFT JOIN observed o ON o.address_key=s.address_key AND o.rn=1
                    WHERE s.rn=1
                    UNION ALL SELECT o.address,o.name,o.score,o.last_seen,0
                    FROM observed o WHERE o.rn=1 AND NOT EXISTS
                        (SELECT 1 FROM saved WHERE address_key=o.address_key)
                )
                SELECT address,name,score FROM candidates
                WHERE lower(address) LIKE ?2 ESCAPE '\\' OR lower(COALESCE(name,'')) LIKE ?2 ESCAPE '\\'
                ORDER BY in_book DESC, score DESC, last_seen DESC, address COLLATE NOCASE LIMIT ?3"
            )?;
            Ok(stmt.query_map(params![account_id,pattern,limit], |row| {
                Ok(ContactRow { address: row.get(0)?, name: row.get(1)?, score: row.get(2)? })
            })?.collect::<rusqlite::Result<_>>()?)
        })
    }
}

fn ensure_owner(conn: &rusqlite::Connection, account: &AccountRow) -> Result<()> {
    let own = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM account WHERE id=?1 AND kind=?2 AND address=?3)",
        params![account.id, account.kind, account.address],
        |row| row.get::<_, bool>(0),
    )?;
    ensure!(own, "That contacts account is no longer connected.");
    Ok(())
}

fn upsert(tx: &rusqlite::Transaction<'_>, account: i64, mut contact: Contact) -> Result<()> {
    ensure!(
        !contact.remote_id.is_empty() && contact.remote_id.len() <= 2048,
        "Invalid contact ID"
    );
    contact.normalize();
    // People with no usable email cannot participate in Snail's mail features.
    if contact.emails.is_empty() {
        tx.execute(
            "DELETE FROM provider_contact WHERE account_id=?1 AND remote_id=?2",
            params![account, contact.remote_id],
        )?;
        return Ok(());
    }
    tx.execute(
        "INSERT INTO provider_contact (account_id,remote_id,name,phones_json,photo)
         VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(account_id,remote_id) DO UPDATE SET name=excluded.name,
            phones_json=excluded.phones_json,photo=excluded.photo",
        params![
            account,
            contact.remote_id,
            contact.name,
            serde_json::to_string(&contact.phones)?,
            contact.photo
        ],
    )?;
    tx.execute(
        "DELETE FROM provider_contact_email WHERE account_id=?1 AND remote_id=?2",
        params![account, contact.remote_id],
    )?;
    for (position, email) in contact.emails.iter().enumerate() {
        if let Some(key) = email_key(email) {
            tx.execute("INSERT INTO provider_contact_email (account_id,remote_id,position,address,address_key)
                        VALUES (?1,?2,?3,?4,?5)", params![account,contact.remote_id,position as i64,email,key])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: &str) -> Contact {
        Contact {
            remote_id: id.into(),
            name: Some("Saved Hana".into()),
            emails: vec![
                "hana@example.test".into(),
                "alias@example.test".into(),
                "ALIAS@example.test".into(),
            ],
            phones: vec!["+1 555 0100".into()],
            ..Contact::default()
        }
    }

    #[test]
    fn snapshots_are_atomic_and_account_scoped() {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .insert_account("gmail", "me@example.test", None, 0)
            .unwrap();
        let b = store
            .insert_account("icloud", "other@example.test", None, 0)
            .unwrap();
        let owner = store
            .account_by_address("gmail", "me@example.test")
            .unwrap()
            .unwrap();
        store
            .set_google_contact_access(&owner, ContactAccess::Read)
            .unwrap();
        store
            .apply_contact_batch(
                &owner,
                ContactBatch {
                    full: true,
                    cursor: Some("one".into()),
                    contacts: vec![contact("a")],
                    ..Default::default()
                },
                10,
            )
            .unwrap();
        let found = store
            .saved_contact(a, "ALIAS@example.test")
            .unwrap()
            .unwrap();
        assert_eq!(found.emails.len(), 2);
        assert_eq!(found.phones, ["+1 555 0100"]);
        assert!(
            store
                .saved_contact(b, "alias@example.test")
                .unwrap()
                .is_none()
        );
        assert_eq!(store.suggest_contacts(a, "saved", 10).unwrap().len(), 2);
        assert!(store.suggest_contacts(a, "%", 10).unwrap().is_empty());
        assert!(store.suggest_contacts(b, "saved", 10).unwrap().is_empty());
        let unrelated = AccountRow {
            id: a,
            kind: "gmail".into(),
            address: "wrong@example.test".into(),
            display_name: None,
        };
        assert!(
            store
                .record_created_contact(&unrelated, contact("other"))
                .is_err()
        );
        let broken = ContactBatch {
            full: true,
            cursor: Some("bad".into()),
            contacts: vec![contact("")],
            ..Default::default()
        };
        assert!(store.apply_contact_batch(&owner, broken, 20).is_err());
        assert_eq!(
            store.contact_sync_state(a).unwrap().cursor.as_deref(),
            Some("one")
        );
        assert!(
            store
                .saved_contact(a, "alias@example.test")
                .unwrap()
                .is_some()
        );
        store
            .record_contact_sync_failure(&owner, 30, "Offline")
            .unwrap();
        assert_eq!(store.contact_sync_state(a).unwrap().last_success, Some(10));
        store
            .apply_contact_batch(
                &owner,
                ContactBatch {
                    deleted: vec!["a".into()],
                    ..Default::default()
                },
                31,
            )
            .unwrap();
        assert_eq!(
            store.contact_sync_state(a).unwrap().google_access,
            Some(ContactAccess::Read)
        );
        assert!(
            store
                .saved_contact(a, "alias@example.test")
                .unwrap()
                .is_none()
        );
    }
}
