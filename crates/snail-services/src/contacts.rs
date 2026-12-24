//! Optional provider contacts sync and the explicit add-to-contacts action.

mod google;

use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use snail_core::{
    contacts::{Contact, ContactBatch, email_key},
    providers::caldav::carddav::{DavContacts, NoAddressBook},
    store::{AccountRow, ContactAccess, ContactSyncState},
};

use crate::auth::{AccountStore, LOOPBACK_TIMEOUT};

const READ: &str = "https://www.googleapis.com/auth/contacts.readonly";
const CREATE: &str = "https://www.googleapis.com/auth/contacts";

fn scopes(access: ContactAccess) -> &'static [&'static str] {
    match access {
        ContactAccess::Read => &["openid", "email", READ],
        ContactAccess::Create => &["openid", "email", CREATE],
    }
}
fn has_access(scope: &str, access: ContactAccess) -> bool {
    scope
        .split_ascii_whitespace()
        .any(|scope| scope == CREATE || (access == ContactAccess::Read && scope == READ))
}

pub fn grant_google_contacts(
    accounts: &AccountStore,
    row: &AccountRow,
    access: ContactAccess,
    cancel: &AtomicBool,
) -> Result<()> {
    ensure!(
        row.kind == "gmail",
        "Only a Gmail account can grant Google Contacts access."
    );
    let oauth = accounts
        .google_client()?
        .context("No Google OAuth client is configured.")?;
    let tokens = oauth.authorize_scoped_loopback(cancel, LOOPBACK_TIMEOUT, scopes(access))?;
    ensure!(
        has_access(&tokens.scope, access),
        "Google did not grant the requested Contacts access."
    );
    let refresh = tokens
        .refresh_token
        .context("Google did not provide offline Contacts access.")?;
    let identity: serde_json::Value = google::client()?
        .get("https://openidconnect.googleapis.com/v1/userinfo")
        .bearer_auth(tokens.access_token)
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        identity["email_verified"].as_bool() == Some(true)
            && identity["email"]
                .as_str()
                .is_some_and(|mail| mail.eq_ignore_ascii_case(&row.address)),
        "You signed in to a different Google account. Choose the address shown in Accounts settings."
    );
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Google Contacts sign-in was cancelled."
    );
    let job = account_lock(row.id);
    let _guard = job.lock().unwrap();
    ensure!(
        accounts
            .store()
            .account_by_address("gmail", &row.address)?
            .is_some_and(|account| account.id == row.id),
        "That Gmail account was removed."
    );
    accounts.set_google_contacts_refresh_token(&row.address, &refresh)?;
    accounts.store().set_google_contact_access(row, access)
}

fn google(
    accounts: &AccountStore,
    row: &AccountRow,
    access: ContactAccess,
) -> Result<google::GoogleContacts> {
    let oauth = accounts
        .google_client()?
        .context("No Google OAuth client is configured.")?;
    let token = accounts
        .google_contacts_refresh_token(&row.address)?
        .context("Reconnect Google Contacts in Accounts settings.")?;
    let refreshed = oauth.refresh(&token)?;
    ensure!(
        refreshed.scope.is_empty() || has_access(&refreshed.scope, access),
        "Reconnect Google Contacts in Accounts settings."
    );
    if let Some(new) = refreshed.refresh_token.filter(|rotated| rotated != &token) {
        accounts.set_google_contacts_refresh_token(&row.address, &new)?;
    }
    google::GoogleContacts::new(refreshed.access_token)
}

/// Kinds of account whose contacts are kept in step.
pub fn has_contacts(account_kind: &str) -> bool {
    matches!(account_kind, "gmail" | "icloud" | "caldav")
}

fn dav(accounts: &AccountStore, row: &AccountRow) -> Result<DavContacts> {
    if row.kind == "caldav" {
        return Ok(DavContacts::on_server(crate::caldav_account::client(
            accounts,
            &row.address,
        )?));
    }
    let password = accounts
        .icloud_app_password(&row.address)?
        .context("Reconnect iCloud in Accounts settings.")?;
    DavContacts::icloud(&row.address, &password)
}

fn account_lock(id: i64) -> Arc<Mutex<()>> {
    static JOBS: OnceLock<Mutex<std::collections::HashMap<i64, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut jobs = JOBS.get_or_init(Default::default).lock().unwrap();
    if let Some(job) = jobs.get(&id).and_then(Weak::upgrade) {
        return job;
    }
    jobs.retain(|_, weak| weak.strong_count() > 0);
    let job = Arc::new(Mutex::new(()));
    jobs.insert(id, Arc::downgrade(&job));
    job
}

fn due(state: &ContactSyncState, id: i64, now: i64, on_battery: bool) -> bool {
    let jitter = (id.unsigned_abs().wrapping_mul(7919) % 1000) as f64 / 999.0;
    let cadence = snail_core::calendar::poll_interval_secs(600, jitter, on_battery) as i64;
    state
        .last_attempt
        .is_none_or(|last| now.saturating_sub(last) >= cadence || last > now)
}

pub fn sync_account(
    accounts: &AccountStore,
    row: &AccountRow,
    now: i64,
    force: bool,
) -> Result<bool> {
    if !has_contacts(&row.kind) {
        return Ok(false);
    }
    let store = accounts.store();
    let job = account_lock(row.id);
    let _guard = job.lock().unwrap();
    let state = store.contact_sync_state(row.id)?;
    if row.kind == "gmail" && state.google_access.is_none() {
        return Ok(false);
    }
    if !force
        && !due(
            &state,
            row.id,
            now,
            crate::calendar_sync::system_on_battery(),
        )
    {
        return Ok(false);
    }
    let result = (|| {
        let cursor = state.cursor.as_deref();
        let batch = match (row.kind.as_str(), state.google_access) {
            ("gmail", Some(access)) => google(accounts, row, access)?.pull(cursor)?,
            ("icloud" | "caldav", _) => match dav(accounts, row)?.pull(cursor) {
                // Most calendar servers also keep contacts; one that never did is not a failure.
                Err(error)
                    if row.kind == "caldav"
                        && cursor.is_none()
                        && error.downcast_ref::<NoAddressBook>().is_some() =>
                {
                    ContactBatch::default()
                }
                batch => batch?,
            },
            _ => return Ok(()),
        };
        store.apply_contact_batch(row, batch, now)
    })();
    if let Err(error) = &result {
        // Show the failure separately from mail/calendar health. Do not record returned content,
        // URLs with identifiers, or contact names in status/logs.
        let message = if error.downcast_ref::<crate::auth::AuthError>().is_some() {
            "Contact access needs reconnecting."
        } else {
            "Contacts could not sync. Check your connection or reconnect contact access."
        };
        store.record_contact_sync_failure(row, now, message)?;
    }
    result.map(|()| true)
}

pub fn add_contact(
    accounts: &AccountStore,
    row: &AccountRow,
    address: &str,
    name: Option<&str>,
) -> Result<Contact> {
    ensure!(
        email_key(address).is_some(),
        "This message does not have a usable sender address."
    );
    let job = account_lock(row.id);
    let _guard = job.lock().unwrap();
    let store = accounts.store();
    ensure!(
        store
            .account_by_address(&row.kind, &row.address)?
            .is_some_and(|active| active.id == row.id),
        "That contacts account is no longer connected."
    );
    if let Some(contact) = store.saved_contact(row.id, address)? {
        return Ok(contact);
    }
    let contact = match row.kind.as_str() {
        "gmail" => {
            ensure!(
                store.contact_sync_state(row.id)?.google_access == Some(ContactAccess::Create),
                "Allow adding Google contacts in Settings → Accounts."
            );
            google(accounts, row, ContactAccess::Create)?.add(address, name)?
        }
        "icloud" | "caldav" => dav(accounts, row)?.add(address, name)?,
        // Mail accounts without contacts of their own use the book on this computer.
        _ => {
            return store.save_local_contact(
                Contact {
                    name: name.map(str::to_owned),
                    emails: vec![address.to_owned()],
                    ..Default::default()
                },
                chrono::Utc::now().timestamp(),
            );
        }
    };
    store.record_created_contact(row, contact.clone())?;
    Ok(contact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_is_separate_and_create_requires_its_own_scope() {
        assert!(
            !scopes(ContactAccess::Read)
                .iter()
                .any(|s| s.contains("gmail.") || s.contains("calendar"))
        );
        assert!(has_access(READ, ContactAccess::Read));
        assert!(!has_access(READ, ContactAccess::Create));
        assert!(has_access(CREATE, ContactAccess::Create));
    }

    #[test]
    fn contacts_follow_the_calendar_cadence_even_after_failure() {
        let state = ContactSyncState {
            last_attempt: Some(100),
            ..Default::default()
        };
        for battery in [false, true] {
            let id: u64 = 7;
            let jitter = (id.wrapping_mul(7919) % 1000) as f64 / 999.0;
            let period = snail_core::calendar::poll_interval_secs(600, jitter, battery) as i64;
            assert!(!due(&state, id as i64, 100 + period - 1, battery));
            assert!(due(&state, id as i64, 100 + period, battery));
        }
    }
}
