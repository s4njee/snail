//! Reminder provider setup and per-account sync. No reminder is published until a list is linked.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use snail_core::reminder_sync::{TaskProvider, google::GoogleTasks};
use snail_core::store::AccountRow;

use crate::{
    auth::{AccountStore, GOOGLE_TASKS_SCOPES, LOOPBACK_TIMEOUT},
    sync::GoogleTokens,
};

pub fn client(accounts: &Arc<AccountStore>, row: &AccountRow) -> Result<Box<dyn TaskProvider>> {
    match row.kind.as_str() {
        "caldav" => Ok(Box::new(crate::caldav_account::client(
            accounts,
            &row.address,
        )?)),
        "gmail" => {
            let oauth = accounts
                .google_client()?
                .context("No Google OAuth client is configured.")?;
            ensure!(
                accounts.google_tasks_refresh_token(&row.address)?.is_some(),
                "Grant Google Tasks access for this account before choosing a list."
            );
            Ok(Box::new(GoogleTasks::new(Arc::new(
                GoogleTokens::for_tasks(oauth, accounts.clone(), &row.address),
            ))?))
        }
        _ => bail!("That account does not support reminder sync."),
    }
}

pub fn grant_google_tasks(
    accounts: &AccountStore,
    address: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let client = accounts
        .google_client()?
        .context("No Google OAuth client is configured.")?;
    let tokens = client.authorize_scoped_loopback(cancel, LOOPBACK_TIMEOUT, GOOGLE_TASKS_SCOPES)?;
    let refresh = tokens
        .refresh_token
        .context("Google did not provide offline Tasks permission.")?;
    let identity: reqwest::blocking::Response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get("https://openidconnect.googleapis.com/v1/userinfo")
        .bearer_auth(tokens.access_token)
        .send()?
        .error_for_status()?;
    let identity: serde_json::Value = identity.json()?;
    ensure!(
        identity["email_verified"].as_bool() == Some(true)
            && identity["email"]
                .as_str()
                .is_some_and(|email| email.eq_ignore_ascii_case(address)),
        "You signed in to a different Google account. Choose the account shown in Calendar settings."
    );
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Google Tasks sign-in was cancelled."
    );
    accounts.set_google_tasks_refresh_token(address, &refresh)
}

pub fn sync_account(accounts: &Arc<AccountStore>, row: &AccountRow) {
    let store = accounts.store();
    let lists = match store.task_lists_linked() {
        Ok(lists) => lists
            .into_iter()
            .filter(|list| list.enabled && list.account_id == row.id)
            .collect::<Vec<_>>(),
        Err(error) => {
            log::warn!("Could not load reminder sync settings: {error:#}");
            return;
        }
    };
    if lists.is_empty() {
        return;
    }
    let client = client(accounts, row);
    for list in lists {
        let now = chrono::Utc::now().timestamp();
        let error = match &client {
            Ok(client) => store
                .sync_task_list(&list, client.as_ref(), now)
                .err()
                .map(|error| format!("{error:#}")),
            Err(error) => Some(format!("{error:#}")),
        };
        if let Err(error) = store.task_list_result(list.id, now, error.as_deref()) {
            log::warn!("Could not store reminder sync status: {error:#}");
        }
    }
}
