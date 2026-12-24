//! Gmail filter access is separate from normal mail authentication and only requested on demand.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use snail_core::{
    filters::FilterPlace,
    providers::gmail::{FixedToken, GmailClient},
    store::{BlockedSender, Store},
};

use crate::auth::{AccountStore, LOOPBACK_TIMEOUT};

pub const FILTER_SCOPES: &[&str] = &[
    "openid",
    "email",
    "https://www.googleapis.com/auth/gmail.settings.basic",
];

pub fn edit_gmail_filter(
    store: &Store,
    accounts: &AccountStore,
    sender: &BlockedSender,
    cancel: &AtomicBool,
) -> Result<()> {
    let current = store
        .blocked_senders()?
        .into_iter()
        .find(|row| {
            row.account == sender.account && row.address.eq_ignore_ascii_case(&sender.address)
        })
        .context("This sender is no longer managed by Snail.")?;
    ensure!(
        current.gmail
            && current.gmail_filter == sender.gmail_filter
            && (current.local_enabled || current.gmail_filter.is_some()),
        "The block changed. Reopen Inbox hygiene and try again."
    );
    let gmail = filter_client(accounts, &current.account_name, cancel)?;
    let id = if let Some(id) = current.gmail_filter {
        gmail.delete_sender_trash_filter(&id, &current.address)?;
        None
    } else {
        Some(gmail.create_sender_trash_filter(&current.address)?)
    };
    store.set_block_filter(current.account, &current.address, id.as_deref())
}

/// Create or remove the Gmail version of a Snail filter (backlogv2 S7.1).
pub fn edit_gmail_rule(
    store: &Store,
    accounts: &AccountStore,
    filter: i64,
    cancel: &AtomicBool,
) -> Result<()> {
    let filter = store
        .mail_filters()?
        .into_iter()
        .find(|row| row.id == filter)
        .context("This filter was deleted.")?;
    let account = store
        .accounts()?
        .into_iter()
        .find(|row| row.id == filter.account && row.kind == "gmail")
        .context("Gmail filters need a Gmail account.")?;
    // Say what Gmail can't do before asking anyone to sign in.
    let rule = if filter.gmail_filter.is_none() {
        let label = match filter.place {
            FilterPlace::Folder(id) => store
                .gmail_folder_target(account.id, id)?
                .filter(|(kind, _)| kind == "label")
                .and_then(|(_, label)| label),
            _ => None,
        };
        let tag = match filter.tag {
            Some(id) => store
                .gmail_folder_target(account.id, id)?
                .and_then(|(_, label)| label),
            None => None,
        };
        Some(filter.gmail_rule(label.as_deref(), tag.as_deref())?)
    } else {
        None
    };
    let gmail = filter_client(accounts, &account.address, cancel)?;
    let created = match (&rule, &filter.gmail_filter) {
        (Some(rule), _) => Some(gmail.create_filter(rule)?),
        (None, Some(id)) => {
            gmail.delete_filter(id)?;
            None
        }
        (None, None) => None,
    };
    store.set_mail_filter_gmail(filter.id, created.as_deref())
}

/// Ask Google for permission to change this account's filters, for this one change.
fn filter_client(
    accounts: &AccountStore,
    address: &str,
    cancel: &AtomicBool,
) -> Result<GmailClient> {
    let oauth = accounts
        .google_client()?
        .context("Connect this Gmail account first.")?;
    let tokens = oauth.authorize_scoped_loopback(cancel, LOOPBACK_TIMEOUT, FILTER_SCOPES)?;
    let identity: serde_json::Value = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get("https://openidconnect.googleapis.com/v1/userinfo")
        .bearer_auth(&tokens.access_token)
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        identity["email_verified"].as_bool() == Some(true)
            && identity["email"]
                .as_str()
                .is_some_and(|email| email.eq_ignore_ascii_case(address)),
        "Choose {} in the Google sign-in window.",
        address
    );
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Google sign-in was cancelled."
    );
    GmailClient::new(Arc::new(FixedToken(tokens.access_token)))
}
