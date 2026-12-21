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
                .is_some_and(|email| email.eq_ignore_ascii_case(&current.account_name)),
        "Choose {} in the Google sign-in window.",
        current.account_name
    );
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Google sign-in was cancelled."
    );
    let gmail = GmailClient::new(Arc::new(FixedToken(tokens.access_token)))?;
    let id = if let Some(id) = current.gmail_filter {
        gmail.delete_sender_trash_filter(&id, &current.address)?;
        None
    } else {
        Some(gmail.create_sender_trash_filter(&current.address)?)
    };
    store.set_block_filter(current.account, &current.address, id.as_deref())
}
