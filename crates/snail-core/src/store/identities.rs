//! The addresses each account can send from (backlogv2 S7.2), with a name, signature and
//! reply-to of their own. They hang off an account (E3.4c), not the other way around.

use anyhow::{Result, ensure};
use rusqlite::params;

use super::Store;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewIdentity {
    pub account_id: i64,
    pub address: String,
    pub display_name: Option<String>,
    pub signature: Option<String>,
    pub reply_to: Option<String>,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IdentityRow {
    pub id: i64,
    pub account_id: i64,
    pub address: String,
    pub display_name: Option<String>,
    pub signature: Option<String>,
    pub reply_to: Option<String>,
    pub is_default: bool,
}

fn checked_address(address: &str) -> Result<String> {
    let address = address.trim();
    let usable = address.len() <= 320
        && address
            .split_once('@')
            .is_some_and(|(name, domain)| !name.is_empty() && !domain.is_empty())
        && address.matches('@').count() == 1
        && !address.contains(|c: char| {
            c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | ',')
        });
    ensure!(usable, "Enter one full address, such as name@example.com.");
    Ok(address.to_owned())
}

fn optional(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

impl Store {
    pub fn insert_identity(&self, identity: &NewIdentity) -> Result<i64> {
        self.with_db(|conn| {
            conn.execute(
                "INSERT INTO identity
                    (account_id, address, display_name, signature, is_default, reply_to)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    identity.account_id,
                    identity.address,
                    identity.display_name,
                    identity.signature,
                    identity.is_default as i64,
                    identity.reply_to,
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// The account's From addresses, the one used by default first.
    pub fn identities(&self, account_id: i64) -> Result<Vec<IdentityRow>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, account_id, address, display_name, signature, is_default, reply_to
                 FROM identity WHERE account_id = ?1 ORDER BY is_default DESC, id",
            )?;
            let rows = statement.query_map([account_id], |row| {
                Ok(IdentityRow {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    address: row.get(2)?,
                    display_name: row.get(3)?,
                    signature: row.get(4)?,
                    is_default: row.get::<_, i64>(5)? != 0,
                    reply_to: row.get(6)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn set_identity_signature(&self, identity_id: i64, signature: &str) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE identity SET signature = ?2 WHERE id = ?1",
                params![identity_id, signature],
            )?;
            Ok(())
        })
    }

    /// Add an address the account can send from, unless it has it already. Returns its id and
    /// whether it is new.
    pub fn add_identity(
        &self,
        account: i64,
        address: &str,
        name: Option<&str>,
        reply_to: Option<&str>,
    ) -> Result<(i64, bool)> {
        let address = checked_address(address)?;
        let reply_to = optional(reply_to)
            .map(|address| checked_address(&address))
            .transpose()?;
        if let Some(existing) = self
            .identities(account)?
            .into_iter()
            .find(|row| row.address.eq_ignore_ascii_case(&address))
        {
            return Ok((existing.id, false));
        }
        let id = self.insert_identity(&NewIdentity {
            account_id: account,
            address,
            display_name: optional(name),
            reply_to,
            ..Default::default()
        })?;
        Ok((id, true))
    }

    pub fn update_identity(
        &self,
        id: i64,
        name: Option<&str>,
        reply_to: Option<&str>,
    ) -> Result<()> {
        let name = optional(name);
        ensure!(
            !name
                .as_deref()
                .is_some_and(|name| name.contains(char::is_control)),
            "The name can’t contain a line break."
        );
        let reply_to = optional(reply_to)
            .map(|address| checked_address(&address))
            .transpose()?;
        self.with_db(|conn| {
            conn.execute(
                "UPDATE identity SET display_name=?2, reply_to=?3 WHERE id=?1",
                params![id, name, reply_to],
            )?;
            Ok(())
        })
    }

    /// Use this address for new mail from its account.
    pub fn set_default_identity(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE identity SET is_default=(id=?1)
                 WHERE account_id=(SELECT account_id FROM identity WHERE id=?1)",
                [id],
            )?;
            Ok(())
        })
    }

    /// Remove an added address. The account's own address always stays.
    pub fn delete_identity(&self, id: i64) -> Result<()> {
        self.transaction(|tx| {
            let deleted = tx.execute(
                "DELETE FROM identity WHERE id=?1 AND address <> (SELECT address FROM account
                    WHERE account.id=identity.account_id) COLLATE NOCASE",
                [id],
            )?;
            ensure!(deleted == 1, "The account’s own address can’t be removed.");
            tx.execute(
                "UPDATE identity SET is_default=1 WHERE id IN (
                    SELECT i.id FROM identity i JOIN account a ON a.id=i.account_id
                    WHERE i.address=a.address COLLATE NOCASE AND NOT EXISTS(
                        SELECT 1 FROM identity d WHERE d.account_id=a.id AND d.is_default=1))",
                [],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_added_once_and_the_accounts_own_stays() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("imap", "me@example.com", None, 0)
            .unwrap();
        let own = store
            .insert_identity(&NewIdentity {
                account_id: account,
                address: "me@example.com".into(),
                is_default: true,
                ..Default::default()
            })
            .unwrap();
        for bad in ["", "me", "a@b, c@d", "Me <me@example.com>", "@example.com"] {
            assert!(store.add_identity(account, bad, None, None).is_err());
        }
        assert_eq!(
            store
                .add_identity(account, "ME@example.com", None, None)
                .unwrap(),
            (own, false)
        );
        let (alias, new) = store
            .add_identity(account, " shop@example.com ", Some("Shop"), Some(" "))
            .unwrap();
        assert!(new);
        store
            .update_identity(alias, Some("The shop"), Some("help@example.com"))
            .unwrap();
        store.set_default_identity(alias).unwrap();
        let rows = store.identities(account).unwrap();
        assert_eq!(rows[0].address, "shop@example.com");
        assert_eq!(rows[0].display_name.as_deref(), Some("The shop"));
        assert_eq!(rows[0].reply_to.as_deref(), Some("help@example.com"));
        assert_eq!(rows.iter().filter(|row| row.is_default).count(), 1);

        assert!(store.delete_identity(own).is_err());
        store.delete_identity(alias).unwrap();
        let rows = store.identities(account).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_default);
    }
}
