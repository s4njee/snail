//! One transactional-ish iCloud account setup path shared by first run and Settings (E3.4/E14.3).

use anyhow::{Result, ensure};

use snail_core::calendar::CalendarProvider;

use crate::auth::{AccountStore, AuthError};
use crate::icloud_imap::{ICloudDiscovery, discover_account};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedICloud {
    pub account_id: i64,
    pub address: String,
    pub username: String,
}

pub fn connect(
    accounts: &AccountStore,
    address: &str,
    password: &str,
    username_override: Option<&str>,
    now: i64,
) -> Result<ConnectedICloud> {
    let address = address.trim().to_ascii_lowercase();
    let password = password.trim();
    ensure!(
        address.contains('@') && !address.starts_with('@') && !address.ends_with('@'),
        "Enter the full iCloud email address."
    );
    ensure!(!password.is_empty(), "Enter an app-specific password.");

    let calendar = snail_core::providers::caldav::CalDavClient::new(&address, password)?;
    let calendars = calendar.discover_calendars(None).map_err(map_caldav_auth)?;
    let ICloudDiscovery {
        username,
        mailboxes,
        ..
    } = discover_account(&address, password, username_override)?;
    ensure!(
        !mailboxes.is_empty(),
        "iCloud connected but returned no selectable mailboxes."
    );

    let store = accounts.store();
    let existed = store.account_by_address("icloud", &address)?.is_some();
    accounts.set_icloud_app_password(&address, password)?;
    accounts.set_icloud_imap_username(&address, &username)?;
    let result = (|| {
        let account_id = accounts.add_account("icloud", &address, None, now)?;
        store.apply_calendar_discovery(account_id, "caldav", &calendars, now)?;
        for mailbox in mailboxes {
            store.ensure_mailbox(account_id, &mailbox.name, &mailbox.kind)?;
        }
        Ok(ConnectedICloud {
            account_id,
            address: address.clone(),
            username,
        })
    })();
    if result.is_err() && !existed {
        let _ = accounts.forget("icloud", &address);
        if let Ok(Some(row)) = store.account_by_address("icloud", &address) {
            let _ = store.delete_account(row.id);
        }
    }
    result
}

fn map_caldav_auth(error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<snail_core::providers::caldav::CalDavError>()
        .is_some_and(|error| {
            error.kind == snail_core::providers::caldav::CalDavErrorKind::CredentialRevoked
        })
    {
        AuthError::WrongAppPassword.into()
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::secrets::MemoryStore;

    #[test]
    fn invalid_address_is_rejected_before_any_network_work() {
        let store = snail_core::store::Store::open_in_memory().unwrap();
        let accounts = AccountStore::new(store, Arc::new(MemoryStore::new()));
        let error = connect(&accounts, "not-an-address", "app-password", None, 0).unwrap_err();
        assert_eq!(error.to_string(), "Enter the full iCloud email address.");
    }

    #[test]
    fn empty_app_password_is_rejected_before_any_network_work() {
        let store = snail_core::store::Store::open_in_memory().unwrap();
        let accounts = AccountStore::new(store, Arc::new(MemoryStore::new()));
        let error = connect(&accounts, "me@icloud.com", "  ", None, 0).unwrap_err();
        assert_eq!(error.to_string(), "Enter an app-specific password.");
    }
}
