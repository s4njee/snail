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

/// Books that serve every mail account: the one on this computer, and those on a server of their
/// own. A Google or iCloud book stays with its account.
const SHARED: &str = "(SELECT id FROM account WHERE kind IN ('local','caldav'))";

/// A contact as the address book lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookContact {
    /// The account's address and name, `None` for the book on this computer, which can be edited.
    pub account: Option<String>,
    /// Without its photo.
    pub contact: Contact,
}

/// What importing a file did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContactImport {
    pub added: usize,
    /// People already in the book who gained an address, number or note.
    pub updated: usize,
    pub unchanged: usize,
}

impl Store {
    /// Contacts from every book whose name, address or number contains `query`, by name, and how
    /// many there are.
    pub fn address_book(&self, query: &str, limit: u32) -> Result<(Vec<BookContact>, usize)> {
        let pattern = format!("%{}%", like_text(query));
        self.with_db(|conn| {
            let matching = "FROM provider_contact p JOIN account a ON a.id=p.account_id
                 WHERE lower(COALESCE(p.name,'')) LIKE ?1 ESCAPE '\\'
                    OR p.phones_json LIKE ?1 ESCAPE '\\'
                    OR EXISTS (SELECT 1 FROM provider_contact_email e
                               WHERE e.account_id=p.account_id AND e.remote_id=p.remote_id
                                 AND e.address_key LIKE ?1 ESCAPE '\\')";
            let total =
                conn.query_row(&format!("SELECT count(*) {matching}"), [&pattern], |row| {
                    row.get::<_, i64>(0)
                })? as usize;
            let mut stmt = conn.prepare(&format!(
                "SELECT a.kind,COALESCE(a.display_name,a.address),p.remote_id,p.name,p.phones_json,
                        p.note,
                        (SELECT json_group_array(address) FROM
                            (SELECT address FROM provider_contact_email e
                             WHERE e.account_id=p.account_id AND e.remote_id=p.remote_id
                             ORDER BY position))
                 {matching}
                 ORDER BY lower(COALESCE(p.name,
                            (SELECT min(address_key) FROM provider_contact_email e
                             WHERE e.account_id=p.account_id AND e.remote_id=p.remote_id),
                            p.phones_json)), p.account_id, p.remote_id LIMIT ?2"
            ))?;
            let rows = stmt
                .query_map(params![pattern, limit], |row| {
                    let list = |index| -> rusqlite::Result<Vec<String>> {
                        Ok(serde_json::from_str(&row.get::<_, String>(index)?).unwrap_or_default())
                    };
                    let local = row.get::<_, String>(0)? == "local";
                    Ok(BookContact {
                        account: if local { None } else { Some(row.get(1)?) },
                        contact: Contact {
                            remote_id: row.get(2)?,
                            name: row.get(3)?,
                            phones: list(4)?,
                            note: row.get(5)?,
                            emails: list(6)?,
                            photo: None,
                        },
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok((rows, total))
        })
    }

    /// Add a contact to the book on this computer, or replace the one with the same id. Returns
    /// it as kept.
    pub fn save_local_contact(&self, mut contact: Contact, now: i64) -> Result<Contact> {
        contact.normalize();
        ensure!(
            !contact.is_empty(),
            "A contact needs a name, an address or a phone number."
        );
        if contact.remote_id.is_empty() {
            contact.remote_id = new_id();
        }
        let account = self.local_calendar_account(now)?;
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            // The editor works without the photo; an imported one stays.
            if contact.photo.is_none() {
                contact.photo = tx
                    .query_row(
                        "SELECT photo FROM provider_contact WHERE account_id=?1 AND remote_id=?2",
                        params![account, contact.remote_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
            }
            upsert(&tx, account, contact.clone(), true)?;
            tx.commit()?;
            Ok(())
        })?;
        Ok(contact)
    }

    pub fn delete_local_contact(&self, id: &str) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "DELETE FROM provider_contact WHERE remote_id=?1
                 AND account_id IN (SELECT id FROM account WHERE kind='local')",
                [id],
            )?;
            Ok(())
        })
    }

    /// Put imported people into the book on this computer. Someone already there, by any address
    /// or by the same name and number, gains what is new and loses nothing, so importing a file
    /// twice changes nothing.
    pub fn import_local_contacts(&self, people: Vec<Contact>, now: i64) -> Result<ContactImport> {
        let account = self.local_calendar_account(now)?;
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut done = ContactImport::default();
            for mut person in people {
                person.normalize();
                if person.is_empty() {
                    continue;
                }
                let mut known = None;
                for email in &person.emails {
                    known = known.or(find(&tx, account, email)?);
                }
                if known.is_none() && person.emails.is_empty() {
                    known = tx
                        .query_row(
                            "SELECT remote_id FROM provider_contact
                             WHERE account_id=?1 AND name IS ?2 AND phones_json=?3",
                            params![account, person.name, serde_json::to_string(&person.phones)?],
                            |row| row.get(0),
                        )
                        .optional()?;
                }
                let Some(id) = known else {
                    person.remote_id = new_id();
                    upsert(&tx, account, person, true)?;
                    done.added += 1;
                    continue;
                };
                let old = load(&tx, account, &id)?;
                let mut merged = old.clone();
                merged.name = merged.name.or(person.name);
                merged.note = merged.note.or(person.note);
                merged.photo = merged.photo.or(person.photo);
                merged.emails.extend(person.emails);
                merged.phones.extend(person.phones);
                merged.normalize();
                if merged == old {
                    done.unchanged += 1;
                } else {
                    upsert(&tx, account, merged, true)?;
                    done.updated += 1;
                }
            }
            tx.commit()?;
            Ok(done)
        })
    }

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
                upsert(&tx, account_id, contact, false)?;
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
            upsert(&tx, account.id, contact, false)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Only match a provider contact belonging to the account receiving the message.
    /// The saved contact with this address, from the account's own book first and then from the
    /// shared ones.
    pub fn saved_contact(&self, account_id: i64, address: &str) -> Result<Option<Contact>> {
        let Some(key) = email_key(address) else {
            return Ok(None);
        };
        self.with_db(|conn| {
            let found: Option<(i64, String)> = conn
                .query_row(
                    &format!(
                        "SELECT account_id,remote_id
                         FROM provider_contact_email e JOIN provider_contact p
                              USING(account_id,remote_id)
                         WHERE (account_id=?1 OR account_id IN {SHARED}) AND e.address_key=?2
                         ORDER BY account_id<>?1, p.name IS NULL, remote_id LIMIT 1"
                    ),
                    params![account_id, key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            found
                .map(|(account, id)| load(conn, account, &id))
                .transpose()
        })
    }

    pub(super) fn contact_suggestions(
        &self,
        account_id: i64,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<ContactRow>> {
        let pattern = format!("{}%", like_text(prefix));
        self.with_db(|conn| {
            let mut stmt = conn.prepare(&format!(
                "WITH saved AS (
                    SELECT e.address_key,e.address,p.name,
                           ROW_NUMBER() OVER (PARTITION BY e.address_key ORDER BY account_id<>?1,p.name IS NULL,p.remote_id) AS rn
                    FROM provider_contact_email e JOIN provider_contact p USING(account_id,remote_id)
                    WHERE account_id=?1 OR account_id IN {SHARED}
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
            ))?;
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

/// Text for a LIKE pattern, compared in lower case.
fn like_text(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn new_id() -> String {
    format!("local-{:032x}", rand::random::<u128>())
}

fn find(conn: &rusqlite::Connection, account: i64, address: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT remote_id FROM provider_contact_email WHERE account_id=?1 AND address_key=?2
             ORDER BY remote_id LIMIT 1",
            params![account, email_key(address)],
            |row| row.get(0),
        )
        .optional()?)
}

fn load(conn: &rusqlite::Connection, account: i64, id: &str) -> Result<Contact> {
    let mut contact = conn.query_row(
        "SELECT name,phones_json,photo,note FROM provider_contact
         WHERE account_id=?1 AND remote_id=?2",
        params![account, id],
        |row| {
            Ok(Contact {
                remote_id: id.to_owned(),
                name: row.get(0)?,
                phones: serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or_default(),
                photo: row.get(2)?,
                note: row.get(3)?,
                emails: Vec::new(),
            })
        },
    )?;
    let mut stmt = conn.prepare(
        "SELECT address FROM provider_contact_email WHERE account_id=?1 AND remote_id=?2
         ORDER BY position",
    )?;
    contact.emails = stmt
        .query_map(params![account, id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(contact)
}

/// `keep_all` is for the book on this computer, where someone with only a phone number stays.
fn upsert(
    tx: &rusqlite::Transaction<'_>,
    account: i64,
    mut contact: Contact,
    keep_all: bool,
) -> Result<()> {
    ensure!(
        !contact.remote_id.is_empty() && contact.remote_id.len() <= 2048,
        "Invalid contact ID"
    );
    contact.normalize();
    // People with no usable email cannot participate in Snail's mail features.
    if contact.emails.is_empty() && !keep_all {
        tx.execute(
            "DELETE FROM provider_contact WHERE account_id=?1 AND remote_id=?2",
            params![account, contact.remote_id],
        )?;
        return Ok(());
    }
    tx.execute(
        "INSERT INTO provider_contact (account_id,remote_id,name,phones_json,photo,note)
         VALUES (?1,?2,?3,?4,?5,?6)
         ON CONFLICT(account_id,remote_id) DO UPDATE SET name=excluded.name,
            phones_json=excluded.phones_json,photo=excluded.photo,note=excluded.note",
        params![
            account,
            contact.remote_id,
            contact.name,
            serde_json::to_string(&contact.phones)?,
            contact.photo,
            contact.note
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
    fn the_local_book_is_edited_searched_and_offered_to_every_account() {
        let store = Store::open_in_memory().unwrap();
        let mail = store
            .insert_account("imap", "me@example.test", None, 0)
            .unwrap();
        let hana = store.save_local_contact(contact(""), 1).unwrap();
        assert!(hana.remote_id.starts_with("local-"));
        let plumber = Contact {
            name: Some("Plumber".into()),
            phones: vec!["555 0199".into()],
            note: Some("Ask for Jo\nMornings only".into()),
            ..Default::default()
        };
        let plumber = store.save_local_contact(plumber, 1).unwrap();
        assert!(store.save_local_contact(Contact::default(), 1).is_err());

        let (all, total) = store.address_book("", 10).unwrap();
        assert_eq!(total, 2);
        assert_eq!(all[0].contact, plumber);
        assert_eq!(all[0].account, None);
        assert_eq!(store.address_book("0199", 10).unwrap().1, 1);
        assert_eq!(store.address_book("ALIAS@", 10).unwrap().1, 1);
        assert_eq!(store.address_book("100%", 10).unwrap().1, 0);

        assert_eq!(store.suggest_contacts(mail, "saved", 10).unwrap().len(), 2);
        assert_eq!(
            store.saved_contact(mail, "hana@example.test").unwrap(),
            Some(hana.clone())
        );
        let edited = Contact {
            emails: vec!["new@example.test".into()],
            ..hana.clone()
        };
        store.save_local_contact(edited, 2).unwrap();
        assert!(
            store
                .saved_contact(mail, "hana@example.test")
                .unwrap()
                .is_none()
        );
        store.delete_local_contact(&hana.remote_id).unwrap();
        assert_eq!(store.address_book("", 10).unwrap().1, 1);
    }

    #[test]
    fn importing_twice_adds_nothing_and_loses_nothing() {
        let store = Store::open_in_memory().unwrap();
        store.save_local_contact(contact(""), 1).unwrap();
        let people = || {
            vec![
                Contact {
                    name: Some("Another spelling".into()),
                    emails: vec!["Alias@example.test".into(), "third@example.test".into()],
                    note: Some("From the old book".into()),
                    ..Default::default()
                },
                Contact {
                    name: Some("Plumber".into()),
                    phones: vec!["555".into()],
                    ..Default::default()
                },
            ]
        };
        let count = |added, updated, unchanged| ContactImport {
            added,
            updated,
            unchanged,
        };
        assert_eq!(
            store.import_local_contacts(people(), 2).unwrap(),
            count(1, 1, 0)
        );
        assert_eq!(
            store.import_local_contacts(people(), 3).unwrap(),
            count(0, 0, 2)
        );
        let (found, _) = store.address_book("third@", 5).unwrap();
        assert_eq!(found[0].contact.name.as_deref(), Some("Saved Hana"));
        assert_eq!(found[0].contact.emails.len(), 3);
        assert_eq!(found[0].contact.note.as_deref(), Some("From the old book"));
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
