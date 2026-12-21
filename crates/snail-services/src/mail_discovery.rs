//! Credential-free server discovery. Only verified TLS mail endpoints are offered.
use std::io::Read;
use std::time::Duration;

use anyhow::{Result, ensure};
use hickory_resolver::{TokioResolver, proto::rr::RData};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TlsMode {
    Implicit,
    StartTls,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub security: TlsMode,
    pub username: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailServers {
    pub imap: Endpoint,
    pub smtp: Endpoint,
}

impl MailServers {
    pub fn new(address: &str, imap: (&str, u16, TlsMode), smtp: (&str, u16, TlsMode)) -> Self {
        let endpoint = |(host, port, security): (&str, u16, TlsMode)| Endpoint {
            host: host.into(),
            port,
            security,
            username: address.into(),
        };
        Self {
            imap: endpoint(imap),
            smtp: endpoint(smtp),
        }
    }

    pub fn validate(&self) -> Result<()> {
        for endpoint in [&self.imap, &self.smtp] {
            ensure!(
                endpoint.port != 0
                    && host_valid(&endpoint.host)
                    && !endpoint.username.trim().is_empty()
                    && endpoint.username.len() <= 320
                    && !endpoint.username.chars().any(char::is_control),
                "Enter a server hostname, a valid port and a username for both receiving and sending."
            );
        }
        Ok(())
    }
}

pub fn address_parts(address: &str) -> Result<(&str, &str)> {
    let (local, domain) = address.rsplit_once('@').unwrap_or_default();
    ensure!(
        !local.is_empty()
            && !local.contains('@')
            && address.len() <= 320
            && !address.chars().any(|c| c.is_whitespace() || c.is_control())
            && host_valid(domain)
            && domain.contains('.')
            && !domain.ends_with('.'),
        "Enter a full email address, such as name@example.com."
    );
    Ok((local, domain))
}

fn host_valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub fn discover(address: &str) -> Result<Option<MailServers>> {
    let (_, domain) = address_parts(address)?;
    let domain = domain.to_ascii_lowercase();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (mut imap, mut smtp) = runtime.block_on(async {
        let Some(resolver) = TokioResolver::builder_tokio()
            .and_then(|builder| builder.build())
            .ok()
        else {
            return (None, None);
        };
        let lookup = async {
            tokio::join!(
                srv_pair(&resolver, &domain, address, ("imaps", "imap")),
                srv_pair(&resolver, &domain, address, ("submissions", "submission")),
            )
        };
        tokio::time::timeout(Duration::from_secs(5), lookup)
            .await
            .unwrap_or_default()
    });
    if imap.is_some() && smtp.is_some() {
        return Ok(imap
            .zip(smtp)
            .map(|(imap, smtp)| MailServers { imap, smtp }));
    }
    // Never supply an address, password, or token to these requests. Restrict URLs to HTTPS
    // and don't follow provider-controlled redirects to unrelated domains.
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    for url in [
        format!("https://autoconfig.thunderbird.net/v1.1/{domain}"),
        format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
        format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
    ] {
        if let Some(found) = fetch(&client, &url, address) {
            imap = imap.or(found.0);
            smtp = smtp.or(found.1);
            if imap.is_some() && smtp.is_some() {
                break;
            }
        }
    }
    Ok(imap
        .zip(smtp)
        .map(|(imap, smtp)| MailServers { imap, smtp }))
}

async fn srv_pair(
    resolver: &TokioResolver,
    domain: &str,
    address: &str,
    services: (&str, &str),
) -> Option<Endpoint> {
    let (implicit, starttls) = tokio::join!(
        srv(resolver, domain, address, services.0, TlsMode::Implicit),
        srv(resolver, domain, address, services.1, TlsMode::StartTls)
    );
    // RFC 8314 prefers implicit TLS. Both variants require TLS before authentication.
    implicit.or(starttls)
}

async fn srv(
    resolver: &TokioResolver,
    domain: &str,
    address: &str,
    name: &str,
    security: TlsMode,
) -> Option<Endpoint> {
    let result = resolver
        .srv_lookup(format!("_{name}._tcp.{domain}."))
        .await
        .ok()?;
    let mut records: Vec<_> = result
        .answers()
        .iter()
        .filter_map(|r| match &r.data {
            RData::SRV(record)
                if record.port != 0
                    && host_valid(record.target.to_utf8().trim_end_matches('.')) =>
            {
                Some(record)
            }
            _ => None,
        })
        .collect();
    let priority = records.iter().map(|record| record.priority).min()?;
    records.retain(|record| record.priority == priority);
    use rand::Rng as _;
    let mut rng = rand::thread_rng();
    let total: u32 = records.iter().map(|record| u32::from(record.weight)).sum();
    let record = if total == 0 {
        records[rng.gen_range(0..records.len())]
    } else {
        let mut pick = rng.gen_range(0..total);
        *records.iter().find(|record| {
            let weight = u32::from(record.weight);
            if pick < weight {
                true
            } else {
                pick -= weight;
                false
            }
        })?
    };
    Some(Endpoint {
        host: record.target.to_utf8().trim_end_matches('.').into(),
        port: record.port,
        security,
        username: address.into(),
    })
}

const MAX_XML: u64 = 128 * 1024;

fn fetch(
    client: &reqwest::blocking::Client,
    url: &str,
    address: &str,
) -> Option<(Option<Endpoint>, Option<Endpoint>)> {
    let response = client.get(url).send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut xml = String::new();
    response.take(MAX_XML + 1).read_to_string(&mut xml).ok()?;
    if xml.len() as u64 > MAX_XML {
        return None;
    }
    parse_autoconfig(&xml, address)
}

fn parse_autoconfig(xml: &str, address: &str) -> Option<(Option<Endpoint>, Option<Endpoint>)> {
    let (local, domain) = address_parts(address).ok()?;
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("clientConfig") {
        return None;
    }
    let provider = root.children().find(|n| n.has_tag_name("emailProvider"))?;
    let parse = |element, kind| {
        provider
            .children()
            .filter(|node| node.has_tag_name(element) && node.attribute("type") == Some(kind))
            .find_map(|node| {
                let field = |name| {
                    node.children()
                        .find(|child| child.has_tag_name(name))?
                        .text()
                        .map(str::trim)
                };
                let host = field("hostname")?.replace("%EMAILDOMAIN%", domain);
                let username = field("username")?
                    .replace("%EMAILADDRESS%", address)
                    .replace("%EMAILLOCALPART%", local)
                    .replace("%EMAILDOMAIN%", domain);
                let port = field("port")?.parse::<u16>().ok()?;
                let security = match field("socketType")? {
                    "SSL" | "TLS" => TlsMode::Implicit,
                    "STARTTLS" => TlsMode::StartTls,
                    _ => return None,
                };
                if !node.children().any(|child| {
                    child.has_tag_name("authentication")
                        && matches!(
                            child.text().map(str::trim),
                            Some("password-cleartext" | "plain" | "login")
                        )
                }) {
                    return None;
                }
                (host_valid(&host)
                    && port != 0
                    && !username.is_empty()
                    && !username.contains('%')
                    && !username.chars().any(char::is_control))
                .then_some(Endpoint {
                    host,
                    port,
                    security,
                    username,
                })
            })
    };
    Some((
        parse("incomingServer", "imap"),
        parse("outgoingServer", "smtp"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ispdb_uses_secure_imap_and_submission_and_expands_placeholders() {
        let xml = r#"<clientConfig><emailProvider>
            <incomingServer type="imap"><hostname>ignore.test</hostname><port>143</port><socketType>plain</socketType><authentication>password-cleartext</authentication><username>%EMAILADDRESS%</username></incomingServer>
            <incomingServer type="imap"><hostname>imap.%EMAILDOMAIN%</hostname><port>993</port><socketType>SSL</socketType><authentication>password-cleartext</authentication><username>%EMAILLOCALPART%</username></incomingServer>
            <outgoingServer type="smtp"><hostname>smtp.example.com</hostname><port>587</port><socketType>STARTTLS</socketType><authentication>OAuth2</authentication><authentication>password-cleartext</authentication><username>%EMAILADDRESS%</username></outgoingServer>
            </emailProvider></clientConfig>"#;
        let (imap, smtp) = parse_autoconfig(xml, "Name@example.test").unwrap();
        assert_eq!(
            imap.unwrap(),
            Endpoint {
                host: "imap.example.test".into(),
                port: 993,
                security: TlsMode::Implicit,
                username: "Name".into()
            }
        );
        assert_eq!(smtp.unwrap().username, "Name@example.test");
        assert!(
            parse_autoconfig(
                "<!DOCTYPE clientConfig SYSTEM 'https://example.test/dtd'><clientConfig/>",
                "a@example.test"
            )
            .is_none()
        );
        assert!(address_parts("me@evil.test/").is_err());
    }
}
