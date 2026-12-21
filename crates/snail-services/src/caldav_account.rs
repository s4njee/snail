//! Any CalDAV server as a calendar-only account (backlog-calendar C1.6): Fastmail, Nextcloud,
//! Radicale, a company server. The account's address is the server with the username in it
//! (`https://me@dav.example.com/`), so one field says where and who; the password is kept in the
//! system keychain.

use anyhow::{Context, Result, anyhow, bail, ensure};
use url::Url;

use snail_core::calendar::CalendarProvider;
use snail_core::providers::caldav::{CalDavClient, CalDavError, CalDavErrorKind};

use crate::auth::AccountStore;

/// The account kind on `account.kind`.
pub const CALDAV_KIND: &str = "caldav";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedCalDav {
    pub account_id: i64,
    pub address: String,
    pub calendars: usize,
}

/// The server root the user typed, made into an `https://` address. Plain `http://` is refused:
/// the password would cross the network readable.
pub fn normalize_server(input: &str) -> Result<Url> {
    let trimmed = input.trim();
    ensure!(!trimmed.is_empty(), "Enter the server address.");
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let mut url = Url::parse(&with_scheme).map_err(|_| anyhow!("That is not a server address."))?;
    if url.scheme() != "https" {
        bail!("Snail only connects to calendar servers over https://.");
    }
    ensure!(
        url.host_str().is_some_and(|host| !host.is_empty()),
        "That is not a server address."
    );
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

/// The stored address for a server and username.
pub fn account_address(server: &Url, username: &str) -> Result<String> {
    let mut url = server.clone();
    url.set_username(username)
        .map_err(|_| anyhow!("That username cannot be used in a server address."))?;
    Ok(url.to_string())
}

/// The server and username back out of a stored address.
pub fn split_address(address: &str) -> Result<(String, String)> {
    let mut url = Url::parse(address).context("unreadable CalDAV account address")?;
    let username = percent_decode(url.username());
    let _ = url.set_username("");
    Ok((url.to_string(), username))
}

/// How the account is shown: "me · dav.example.com".
pub fn display_name(server: &Url, username: &str) -> String {
    format!("{username} · {}", server.host_str().unwrap_or_default())
}

fn percent_decode(value: &str) -> String {
    url::form_urlencoded::parse(format!("x={value}").as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| value.to_string())
}

/// A client for a stored account.
pub fn client(accounts: &AccountStore, address: &str) -> Result<CalDavClient> {
    let (server, username) = split_address(address)?;
    let password = accounts
        .caldav_password(address)?
        .context("The password for this calendar server is missing; connect it again.")?;
    CalDavClient::with_root(&username, &password, &server)
}

/// Check the server, find its calendars, and keep the account. Connecting the same server and
/// username again updates the password.
pub fn connect(
    accounts: &AccountStore,
    server: &str,
    username: &str,
    password: &str,
    now: i64,
) -> Result<ConnectedCalDav> {
    let server = normalize_server(server)?;
    let username = username.trim();
    ensure!(!username.is_empty(), "Enter your username.");
    ensure!(!password.is_empty(), "Enter your password.");
    let client = CalDavClient::with_root(username, password, server.as_str())?;
    let batch = client.discover_calendars(None).map_err(|error| {
        if error
            .downcast_ref::<CalDavError>()
            .is_some_and(|error| error.kind == CalDavErrorKind::CredentialRevoked)
        {
            anyhow!("The server refused that username or password.")
        } else {
            error.context("Snail couldn't find calendars at that address")
        }
    })?;
    if batch.calendars.is_empty() {
        use snail_core::reminder_sync::TaskProvider;
        ensure!(
            !client.lists()?.is_empty(),
            "The server answered, but has no calendars or writable task lists for this user."
        );
    }

    let address = account_address(&server, username)?;
    let store = accounts.store();
    let existed = store.account_by_address(CALDAV_KIND, &address)?.is_some();
    accounts.set_caldav_password(&address, password)?;
    let result = (|| {
        let account_id = accounts.add_account(
            CALDAV_KIND,
            &address,
            Some(&display_name(&server, username)),
            now,
        )?;
        store.apply_calendar_discovery(account_id, "caldav", &batch, now)?;
        Ok(ConnectedCalDav {
            account_id,
            address: address.clone(),
            calendars: batch.calendars.len(),
        })
    })();
    if result.is_err() && !existed {
        let _ = accounts.forget(CALDAV_KIND, &address);
        if let Ok(Some(row)) = store.account_by_address(CALDAV_KIND, &address) {
            let _ = store.delete_account(row.id);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_addresses_are_https_and_keep_their_path() {
        assert_eq!(
            normalize_server("dav.example.com").unwrap().as_str(),
            "https://dav.example.com/"
        );
        assert_eq!(
            normalize_server(" https://cloud.example.com/remote.php/dav ")
                .unwrap()
                .as_str(),
            "https://cloud.example.com/remote.php/dav/"
        );
        assert!(normalize_server("http://dav.example.com").is_err());
        assert!(normalize_server("").is_err());
    }

    #[test]
    fn the_address_round_trips_server_and_username() {
        let server = normalize_server("https://cloud.example.com/remote.php/dav/").unwrap();
        let address = account_address(&server, "me@example.com").unwrap();
        assert_eq!(
            address,
            "https://me%40example.com@cloud.example.com/remote.php/dav/"
        );
        let (root, username) = split_address(&address).unwrap();
        assert_eq!(root, "https://cloud.example.com/remote.php/dav/");
        assert_eq!(username, "me@example.com");
        assert_eq!(display_name(&server, "me"), "me · cloud.example.com");
    }
}
