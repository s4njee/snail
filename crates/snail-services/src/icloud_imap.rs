//! Authenticated iCloud mail discovery (E3.4/E3.5/E14.3).
//!
//! RFC 6186 SRV records are preferred for IMAP and SMTP, with Apple's documented endpoints only
//! as fallbacks. Setup proves the app password, records the username variant that succeeded,
//! re-issues CAPABILITY after login, and lists the real mailbox hierarchy before the first pull.

use anyhow::{Context, Result, anyhow};
use futures::TryStreamExt;
use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::RData;

use crate::auth::{AuthError, imap_usernames_to_try};

pub const FALLBACK_IMAP_HOST: &str = "imap.mail.me.com";
pub const FALLBACK_IMAP_PORT: u16 = 993;
pub const FALLBACK_SMTP_HOST: &str = "smtp.mail.me.com";
pub const FALLBACK_SMTP_PORT: u16 = 587;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailEndpoint {
    pub host: String,
    pub port: u16,
    pub discovered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ICloudEndpoints {
    pub imap: MailEndpoint,
    pub smtp: MailEndpoint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredMailbox {
    pub name: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ICloudDiscovery {
    pub endpoints: ICloudEndpoints,
    pub username: String,
    pub mailboxes: Vec<DiscoveredMailbox>,
}

/// Authenticate and list every selectable mailbox. This synchronous facade is deliberately used
/// only from Snail's background executor; the protocol implementation itself is Tokio-based.
pub fn discover_mailboxes(address: &str, password: &str) -> Result<Vec<DiscoveredMailbox>> {
    Ok(discover_account(address, password, None)?.mailboxes)
}

pub fn discover_account(
    address: &str,
    password: &str,
    username_override: Option<&str>,
) -> Result<ICloudDiscovery> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start iCloud IMAP runtime")?;
    runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(45),
            discover_account_async(address, password, username_override),
        )
        .await
        .map_err(|_| anyhow!("iCloud IMAP discovery timed out"))?
    })
}

pub fn discover_endpoints(address: &str) -> Result<ICloudEndpoints> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start iCloud endpoint-discovery runtime")?;
    Ok(runtime.block_on(discover_endpoints_async(address)))
}

async fn discover_account_async(
    address: &str,
    password: &str,
    username_override: Option<&str>,
) -> Result<ICloudDiscovery> {
    let endpoints = discover_endpoints_async(address).await;
    let tcp = tokio::net::TcpStream::connect((&*endpoints.imap.host, endpoints.imap.port))
        .await
        .context("connect to iCloud IMAP")?;
    let tls = async_native_tls::TlsConnector::new()
        .connect(&endpoints.imap.host, tcp)
        .await
        .context("secure the iCloud IMAP connection")?;
    let mut client = async_imap::Client::new(tls);
    client
        .read_response()
        .await
        .context("read iCloud IMAP greeting")?
        .ok_or_else(|| anyhow!("iCloud IMAP closed before its greeting"))?;

    // Apple accepts the full address for some accounts and only the name part for others. A
    // failed LOGIN returns the client, so the documented fallback does not reconnect needlessly.
    let candidates = username_override
        .map(str::trim)
        .filter(|username| !username.is_empty())
        .map(|username| vec![username.to_string()])
        .unwrap_or_else(|| imap_usernames_to_try(address));
    let mut client = client;
    let mut authenticated = None;
    let mut last_error = None;
    for username in candidates {
        match client.login(&username, password).await {
            Ok(session) => {
                authenticated = Some((username, session));
                break;
            }
            Err((error, returned)) => {
                last_error = Some(error.to_string());
                client = returned;
            }
        }
    }
    let (username, mut session) = authenticated.ok_or_else(|| {
        AuthError::from_icloud(last_error.as_deref().unwrap_or("iCloud rejected the login"))
    })?;

    // iCloud's useful capabilities appear only after authentication.
    let _post_auth_capabilities = session
        .capabilities()
        .await
        .context("read post-auth iCloud IMAP capabilities")?;
    let names = {
        let stream = session
            .list(None, Some("*"))
            .await
            .context("list iCloud mailboxes")?;
        stream
            .try_collect::<Vec<_>>()
            .await
            .context("read iCloud mailbox list")?
    };
    let mut mailboxes = names
        .into_iter()
        .map(|name| {
            let name = name.name().to_string();
            DiscoveredMailbox {
                kind: mailbox_kind(&name).into(),
                name,
            }
        })
        .collect::<Vec<_>>();
    mailboxes.sort_by(|left, right| {
        mailbox_rank(&left.kind)
            .cmp(&mailbox_rank(&right.kind))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    mailboxes.dedup_by(|left, right| left.name.eq_ignore_ascii_case(&right.name));
    let _ = session.logout().await;
    Ok(ICloudDiscovery {
        endpoints,
        username,
        mailboxes,
    })
}

async fn discover_endpoints_async(address: &str) -> ICloudEndpoints {
    let domain = address
        .rsplit_once('@')
        .map(|(_, domain)| domain.trim().trim_end_matches('.'))
        .filter(|domain| !domain.is_empty())
        .unwrap_or("icloud.com");
    let resolver = TokioResolver::builder_tokio()
        .ok()
        .and_then(|builder| builder.build().ok());
    let imap = match &resolver {
        Some(resolver) => lookup_srv(resolver, &format!("_imaps._tcp.{domain}")).await,
        None => None,
    }
    .unwrap_or_else(|| fallback(FALLBACK_IMAP_HOST, FALLBACK_IMAP_PORT));
    let smtp = match &resolver {
        Some(resolver) => lookup_srv(resolver, &format!("_submission._tcp.{domain}")).await,
        None => None,
    }
    .unwrap_or_else(|| fallback(FALLBACK_SMTP_HOST, FALLBACK_SMTP_PORT));
    ICloudEndpoints { imap, smtp }
}

async fn lookup_srv(resolver: &TokioResolver, name: &str) -> Option<MailEndpoint> {
    let lookup = resolver.srv_lookup(name).await.ok()?;
    let record = lookup
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            RData::SRV(srv) => Some(srv),
            _ => None,
        })
        .min_by_key(|srv| srv.priority)?;
    Some(MailEndpoint {
        host: record.target.to_utf8().trim_end_matches('.').to_string(),
        port: record.port,
        discovered: true,
    })
}

fn fallback(host: &str, port: u16) -> MailEndpoint {
    MailEndpoint {
        host: host.into(),
        port,
        discovered: false,
    }
}

fn mailbox_kind(name: &str) -> &'static str {
    let leaf = name
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    match leaf.as_str() {
        "inbox" => "inbox",
        "sent" | "sent messages" => "sent",
        "draft" | "drafts" => "drafts",
        "archive" | "all mail" => "archive",
        "trash" | "deleted" | "deleted messages" => "trash",
        "junk" | "spam" => "junk",
        _ => "other",
    }
}

fn mailbox_rank(kind: &str) -> u8 {
    match kind {
        "inbox" => 0,
        "sent" => 1,
        "drafts" => 2,
        "archive" => 3,
        "trash" => 4,
        _ => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovered_names_map_to_stable_mailbox_kinds() {
        assert_eq!(mailbox_kind("INBOX"), "inbox");
        assert_eq!(mailbox_kind("Sent Messages"), "sent");
        assert_eq!(mailbox_kind("Archive.Receipts"), "other");
        assert_eq!(mailbox_kind("Deleted Messages"), "trash");
        assert_eq!(mailbox_kind("Newsletters"), "other");
    }

    #[test]
    fn documented_endpoints_are_explicit_fallbacks() {
        assert_eq!(
            fallback(FALLBACK_IMAP_HOST, FALLBACK_IMAP_PORT),
            MailEndpoint {
                host: "imap.mail.me.com".into(),
                port: 993,
                discovered: false,
            }
        );
        assert_eq!(fallback(FALLBACK_SMTP_HOST, FALLBACK_SMTP_PORT).port, 587);
    }
}
