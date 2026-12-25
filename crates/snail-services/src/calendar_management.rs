//! Making, renaming and recolouring calendars where they live (backlog-calendar C1.3). The change
//! is made at the provider first. When the provider refuses it, a new name or colour is kept for
//! this computer alone and the caller says so.

use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use snail_core::calendar::{CalendarBatch, CalendarProvider, SWATCH_COLOURS};
use snail_core::providers::caldav::CalDavClient;
use snail_core::providers::google_calendar::GoogleCalendarClient;
use snail_core::store::{AccountRow, LOCAL_PROVIDER, SUBSCRIPTION_PROVIDER, Store};

use crate::auth::AccountStore;
use crate::sync::GoogleTokens;

/// Whether calendars can be made in an account of this kind. iCloud's server refuses.
pub fn can_create(account_kind: &str) -> bool {
    matches!(account_kind, "gmail" | "caldav")
}

fn client(
    accounts: &Arc<AccountStore>,
    account: &AccountRow,
) -> Result<(&'static str, Box<dyn CalendarProvider>)> {
    Ok(match account.kind.as_str() {
        "gmail" => {
            let oauth = accounts
                .google_client()?
                .context("No Google OAuth client is configured.")?;
            let tokens = GoogleTokens::new(oauth, accounts.clone(), &account.address);
            (
                "google",
                Box::new(GoogleCalendarClient::new(Arc::new(tokens))?),
            )
        }
        "caldav" => (
            "caldav",
            Box::new(crate::caldav_account::client(accounts, &account.address)?),
        ),
        "icloud" => {
            let password = accounts
                .icloud_app_password(&account.address)?
                .context("Reconnect iCloud in Settings first.")?;
            (
                "caldav",
                Box::new(CalDavClient::new(&account.address, &password)?),
            )
        }
        _ => bail!("That account has no calendars."),
    })
}

fn colour(swatch: u8) -> &'static str {
    SWATCH_COLOURS[usize::from(swatch) % SWATCH_COLOURS.len()]
}

/// Make a calendar in an account. Returns its local id.
pub fn create(
    accounts: &Arc<AccountStore>,
    account: i64,
    name: &str,
    swatch: u8,
    now: i64,
) -> Result<i64> {
    let name = name.trim();
    ensure!(!name.is_empty(), "A calendar needs a name.");
    let store = accounts.store();
    let account = store
        .accounts()?
        .into_iter()
        .find(|row| row.id == account && can_create(&row.kind))
        .context("Calendars can’t be made in that account.")?;
    let (provider, client) = client(accounts, &account)?;
    let calendar = client.create_calendar(name, colour(swatch))?;
    let remote_id = calendar.remote_id.clone();
    let batch = CalendarBatch {
        calendars: vec![calendar],
        ..Default::default()
    };
    store.apply_calendar_discovery(account.id, provider, &batch, now)?;
    store
        .calendars_for_account(account.id)?
        .into_iter()
        .find(|row| row.provider == provider && row.info.remote_id == remote_id)
        .map(|row| row.id)
        .context("The calendar was made and will appear after the next sync.")
}

/// Give a calendar another name or colour. `Some` when the provider kept its own and the change
/// only shows on this computer, with why.
pub fn edit(
    accounts: &Arc<AccountStore>,
    calendar: i64,
    name: Option<&str>,
    swatch: Option<u8>,
) -> Result<Option<String>> {
    let name = name.map(str::trim);
    ensure!(name != Some(""), "A calendar needs a name.");
    let store: &Store = accounts.store();
    let row = store
        .calendar_by_id(calendar)?
        .context("That calendar is no longer here.")?;
    let mut refused = None;
    if !matches!(
        row.provider.as_str(),
        LOCAL_PROVIDER | SUBSCRIPTION_PROVIDER
    ) {
        let account = store
            .accounts()?
            .into_iter()
            .find(|account| account.id == row.account_id)
            .context("That calendar’s account is no longer here.")?;
        let result = client(accounts, &account)
            .and_then(|(_, client)| client.update_calendar(&row.info, name, swatch.map(colour)));
        match result {
            Ok(()) => {
                return store
                    .set_provider_calendar(calendar, name, swatch.map(colour))
                    .map(|()| None);
            }
            Err(error) => refused = Some(format!("{error:#}")),
        }
    }
    if let Some(name) = name {
        store.rename_calendar(calendar, name)?;
    }
    if let Some(swatch) = swatch {
        store.set_calendar_swatch(calendar, Some(swatch))?;
    }
    Ok(refused)
}
