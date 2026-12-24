//! How Snail reaches the internet (backlogv2 S7.9): the computer's own proxy settings, one SOCKS
//! proxy for everything, or neither. The choice is read each time a connection opens, so a change
//! in Settings needs no restart. Servers on this computer, such as Proton Mail Bridge, are always
//! reached directly.

use std::sync::RwLock;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use hyper_util::client::proxy::matcher::Matcher;
use reqwest::Url;
use reqwest::blocking::{Client, ClientBuilder};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    /// Whatever the computer is set to use.
    #[default]
    System,
    /// No proxy, even if the computer has one.
    Direct,
    /// Everything through one SOCKS5 proxy, names looked up there too.
    Socks,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxySettings {
    pub mode: ProxyMode,
    /// `host:port`, kept while another mode is chosen.
    pub socks: String,
}

/// A SOCKS5 proxy. Only one the system names can carry a sign-in.
#[derive(Clone, PartialEq, Eq)]
pub struct Socks {
    pub host: String,
    pub port: u16,
    pub sign_in: Option<(String, String)>,
}

impl std::fmt::Debug for Socks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Socks({}:{})", self.host, self.port)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Choice {
    System,
    Direct,
    Socks(Socks),
    /// SOCKS is chosen but its address is unusable. Nothing goes out, because going direct is
    /// what the person asked Snail not to do.
    Blocked,
}

static CHOICE: RwLock<Choice> = RwLock::new(Choice::System);

/// The system's settings, read again after a while in case they change.
static SYSTEM: RwLock<Option<(Instant, Matcher)>> = RwLock::new(None);
const SYSTEM_FOR: Duration = Duration::from_secs(30);

/// Read `host:port`, with `[::1]:9050` for IPv6.
pub fn parse_socks(text: &str) -> Result<Socks> {
    let text = text.trim();
    let text = ["socks5h://", "socks5://"]
        .iter()
        .find_map(|scheme| text.strip_prefix(scheme))
        .unwrap_or(text);
    let example = "Enter the proxy as host:port, such as 127.0.0.1:9050.";
    let (host, port) = text
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!(example))?;
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| anyhow::anyhow!(example))?;
    let bracketed = host.starts_with('[') && host.ends_with(']');
    let host = host.trim_matches(['[', ']']);
    ensure!(
        !host.is_empty()
            && host.len() <= 253
            && (bracketed || !host.contains(':'))
            && !host.contains(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?' | '#' | '%')
            }),
        example
    );
    Ok(Socks {
        host: host.to_owned(),
        port,
        sign_in: None,
    })
}

/// Use these settings from now on.
pub fn apply(settings: &ProxySettings) {
    let choice = match settings.mode {
        ProxyMode::System => Choice::System,
        ProxyMode::Direct => Choice::Direct,
        ProxyMode::Socks => parse_socks(&settings.socks).map_or(Choice::Blocked, Choice::Socks),
    };
    *CHOICE.write().unwrap_or_else(|error| error.into_inner()) = choice;
}

fn choice() -> Choice {
    CHOICE
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

/// This computer, which no proxy can reach on Snail's behalf.
fn is_here(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// The system's proxy for an address, with its sign-in in the URL.
fn system_proxy(target: &str) -> Option<Url> {
    let ask = |matcher: &Matcher| {
        let intercept = matcher.intercept(&target.parse().ok()?)?;
        let mut url = Url::parse(&intercept.uri().to_string()).ok()?;
        if let Some((user, password)) = intercept.raw_auth() {
            url.set_username(user).ok()?;
            url.set_password(Some(password)).ok()?;
        } else if let Some(value) = intercept.basic_auth() {
            use base64::Engine as _;
            let encoded = value.to_str().ok()?.strip_prefix("Basic ")?;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()?;
            let decoded = String::from_utf8(decoded).ok()?;
            let (user, password) = decoded.split_once(':')?;
            url.set_username(user).ok()?;
            url.set_password(Some(password)).ok()?;
        }
        Some(url)
    };
    if let Ok(cached) = SYSTEM.read()
        && let Some((read, matcher)) = cached.as_ref()
        && read.elapsed() < SYSTEM_FOR
    {
        return ask(matcher);
    }
    let matcher = Matcher::from_system();
    let found = ask(&matcher);
    if let Ok(mut cached) = SYSTEM.write() {
        *cached = Some((Instant::now(), matcher));
    }
    found
}

/// A proxy that refuses everything: port 0 cannot be connected to.
fn blocked() -> Url {
    Url::parse("socks5h://127.0.0.1:0").expect("a fixed address")
}

fn chosen(url: &Url, use_system: bool) -> Option<Url> {
    if is_here(url.host_str().unwrap_or_default()) {
        return None;
    }
    match choice() {
        Choice::Direct => None,
        Choice::System if use_system => system_proxy(url.as_str()),
        Choice::System => None,
        Choice::Socks(proxy) => Url::parse(&format!(
            "socks5h://{}:{}",
            url_host(&proxy.host),
            proxy.port
        ))
        .ok()
        .or_else(|| Some(blocked())),
        Choice::Blocked => Some(blocked()),
    }
}

/// Start an HTTP client. Every client in Snail starts here, so that none goes around the proxy.
pub fn http() -> ClientBuilder {
    Client::builder().proxy(reqwest::Proxy::custom(|url| chosen(url, true)))
}

/// Start a client for what a message asks to load. It never uses the system's HTTP proxy, which
/// would look names up out of reach of the private-address check. A SOCKS proxy the person chose
/// is used all the same: going around it would show the sender where they are.
pub fn http_for_mail_content() -> ClientBuilder {
    Client::builder().proxy(reqwest::Proxy::custom(|url| chosen(url, false)))
}

/// How a mail connection should be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    Socks(Socks),
    Blocked,
}

/// The way to a mail server. A system HTTP proxy is for web pages and usually refuses mail ports,
/// so of the system's settings only a SOCKS proxy counts here.
pub fn mail_route(host: &str, port: u16) -> Route {
    if is_here(host) {
        return Route::Direct;
    }
    match choice() {
        Choice::Direct => Route::Direct,
        Choice::Socks(proxy) => Route::Socks(proxy),
        Choice::Blocked => Route::Blocked,
        Choice::System => system_proxy(&format!("https://{}:{port}/", url_host(host)))
            .and_then(|url| system_socks(&url))
            .map_or(Route::Direct, Route::Socks),
    }
}

fn system_socks(url: &Url) -> Option<Socks> {
    if !matches!(url.scheme(), "socks5" | "socks5h") {
        return None;
    }
    let decode = |text: &str| {
        percent_encoding::percent_decode_str(text)
            .decode_utf8()
            .map(|text| text.into_owned())
            .ok()
    };
    Some(Socks {
        host: url.host_str()?.trim_matches(['[', ']']).to_owned(),
        port: url.port().unwrap_or(1080),
        sign_in: match url.username() {
            "" => None,
            user => Some((decode(user)?, decode(url.password().unwrap_or_default())?)),
        },
    })
}

/// Held by a test that changes the process-wide choice, so that two never overlap.
#[doc(hidden)]
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socks_addresses_are_checked() {
        let read = |text| parse_socks(text).map(|proxy| (proxy.host, proxy.port)).ok();
        assert_eq!(read(" 127.0.0.1:9050 "), Some(("127.0.0.1".into(), 9050)));
        assert_eq!(
            read("socks5://proxy.example:1080"),
            Some(("proxy.example".into(), 1080))
        );
        assert_eq!(read("[::1]:9050"), Some(("::1".into(), 9050)));
        for bad in [
            "",
            "host",
            "host:",
            "host:0",
            "host:99999",
            ":80",
            "a b:1",
            "::1:9050",
            "u@h:1",
            "http://h/:1",
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_system_socks_proxy_carries_mail() {
        let socks = |url: &str| system_socks(&Url::parse(url).unwrap());
        assert_eq!(socks("http://proxy.example:3128"), None);
        let found = socks("socks5h://me:p%40ss@proxy.example").unwrap();
        assert_eq!((found.host.as_str(), found.port), ("proxy.example", 1080));
        assert_eq!(found.sign_in, Some(("me".into(), "p@ss".into())));
        assert_eq!(format!("{found:?}"), "Socks(proxy.example:1080)");
    }

    #[test]
    fn a_chosen_proxy_is_never_gone_around() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let web = Url::parse("https://example.com/").unwrap();
        let use_socks = |socks: &str| {
            apply(&ProxySettings {
                mode: ProxyMode::Socks,
                socks: socks.into(),
            })
        };
        use_socks("10.0.0.1:9050");
        for system in [true, false] {
            assert_eq!(
                chosen(&web, system).unwrap().as_str(),
                "socks5h://10.0.0.1:9050"
            );
        }
        assert!(matches!(
            mail_route("imap.example.com", 993),
            Route::Socks(_)
        ));
        assert_eq!(mail_route("127.0.0.1", 1143), Route::Direct);
        assert_eq!(
            chosen(&Url::parse("http://localhost:1/").unwrap(), true),
            None
        );
        use_socks("nonsense");
        assert_eq!(chosen(&web, true), Some(blocked()));
        assert_eq!(mail_route("imap.example.com", 993), Route::Blocked);
        apply(&ProxySettings {
            mode: ProxyMode::Direct,
            ..Default::default()
        });
        assert_eq!(chosen(&web, true), None);
        assert_eq!(mail_route("imap.example.com", 993), Route::Direct);
        apply(&ProxySettings::default());
    }
}
