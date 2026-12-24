//! SMTP submission for IMAP accounts (plan.md E4.17, E4.20).
//!
//! `mail-send` carries the protocol (it also speaks XOAUTH2/OAUTHBEARER, which matters if Gmail
//! over SMTP ever becomes the fallback from E3.2). This module owns the envelope (SMTP delivers to
//! the envelope, never the headers, so Bcc lives only here and is stripped from the bytes), the
//! provider's limits checked before anything is sent, and a classification of SMTP replies that
//! tells a quota rejection — never retried — from a passing failure.

use std::time::Duration;

use crate::pinned_tls::{self, Trust};
use mail_send::smtp::AssertReply as _;
use mail_send::smtp::message::{Address, Message, Parameters};
use mail_send::{Credentials, SmtpClient, SmtpClientBuilder};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use snail_core::mime;
use snail_core::providers::TerminalSendError;
use snail_core::store::Store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmtpSecurity {
    /// Submission on 587 with STARTTLS (iCloud).
    StartTls,
    /// Implicit TLS on 465.
    ImplicitTls,
    /// No TLS. Tests against a local sink only.
    Plain,
}

#[derive(Clone)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub security: SmtpSecurity,
    pub username: String,
    pub password: String,
    pub oauth: Option<std::sync::Arc<dyn crate::microsoft::AccessToken>>,
    pub trust: crate::pinned_tls::Trust,
    pub timeout: Duration,
}

impl std::fmt::Debug for SmtpConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SmtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("security", &self.security)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

impl SmtpConfig {
    pub fn icloud(host: &str, port: u16, username: &str, password: &str) -> Self {
        Self {
            host: host.to_string(),
            port,
            security: if port == 465 {
                SmtpSecurity::ImplicitTls
            } else {
                SmtpSecurity::StartTls
            },
            username: username.to_string(),
            password: password.to_string(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(60),
        }
    }
}

/// A provider's sending limits (E4.20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_message_bytes: usize,
    pub max_recipients_per_message: usize,
    pub max_messages_per_day: usize,
    pub max_recipients_per_day: usize,
}

/// iCloud Mail's published limits: 1,000 messages and 1,000 recipients a day, 500 recipients a
/// message, 20 MB a message.
pub const ICLOUD_LIMITS: Limits = Limits {
    max_message_bytes: 20 * 1024 * 1024,
    max_recipients_per_message: 500,
    max_messages_per_day: 1000,
    max_recipients_per_day: 1000,
};

/// Sends in the last 24 hours, per account, kept in `meta`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyUsage {
    /// `(sent at, recipient count)`.
    pub sends: Vec<(i64, usize)>,
}

const DAY: i64 = 86_400;

impl DailyUsage {
    fn key(account_id: i64) -> String {
        format!("smtp_usage:{account_id}")
    }

    pub fn load(store: &Store, account_id: i64, now: i64) -> anyhow::Result<Self> {
        let mut usage: DailyUsage = store
            .meta(&Self::key(account_id))?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        usage.sends.retain(|(at, _)| now - at < DAY);
        Ok(usage)
    }

    pub fn record(
        store: &Store,
        account_id: i64,
        recipients: usize,
        now: i64,
    ) -> anyhow::Result<()> {
        let mut usage = Self::load(store, account_id, now)?;
        usage.sends.push((now, recipients));
        store.set_meta(&Self::key(account_id), &serde_json::to_string(&usage)?)
    }

    pub fn messages(&self) -> usize {
        self.sends.len()
    }

    pub fn recipients(&self) -> usize {
        self.sends.iter().map(|(_, count)| count).sum()
    }
}

/// Refuse a send the provider would refuse, before it reaches the server — with a message that
/// says what to do instead of a bare SMTP code.
pub fn check_limits(
    bytes: usize,
    recipients: usize,
    usage: &DailyUsage,
    limits: &Limits,
) -> Result<(), TerminalSendError> {
    if recipients == 0 {
        return Err(TerminalSendError("The message has no recipients.".into()));
    }
    if bytes > limits.max_message_bytes {
        return Err(TerminalSendError(format!(
            "The message is {:.1} MB; this account accepts at most {} MB. Remove or shrink an attachment.",
            bytes as f64 / (1024.0 * 1024.0),
            limits.max_message_bytes / (1024 * 1024)
        )));
    }
    if recipients > limits.max_recipients_per_message {
        return Err(TerminalSendError(format!(
            "The message has {recipients} recipients; this account allows {} per message.",
            limits.max_recipients_per_message
        )));
    }
    if usage.messages() + 1 > limits.max_messages_per_day
        || usage.recipients() + recipients > limits.max_recipients_per_day
    {
        return Err(TerminalSendError(format!(
            "This account’s daily sending limit ({} messages or {} recipients) would be exceeded. \
             Try again tomorrow.",
            limits.max_messages_per_day, limits.max_recipients_per_day
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmtpErrorKind {
    /// Over a sending quota. Never retried automatically (E4.20).
    Quota,
    /// This message or recipient is refused; retrying will not help.
    Rejected,
    /// The app-specific password was refused.
    Auth,
    /// The server's certificate is not trusted. Nothing was sent; the outbox retries.
    Tls,
    /// A transient failure; the outbox retries.
    Temporary,
    /// The server had the whole message and then went quiet. It may have been delivered, so the
    /// outbox does not retry (backlogv2 S3.4).
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmtpError {
    pub kind: SmtpErrorKind,
    pub message: String,
}

impl std::fmt::Display for SmtpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "SMTP {:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for SmtpError {}

/// Classify an SMTP reply. Apple does not document the code it uses for quota exhaustion
/// (E4.20), so quota is recognised from the enhanced status code (`5.7.x` / `4.7.x` policy, or
/// `x.2.2` mailbox full) together with the wording every major provider uses.
pub fn classify_reply(code: u16, text: &str) -> SmtpErrorKind {
    let lower = text.to_ascii_lowercase();
    let quota_words = ["quota", "limit", "exceeded", "too many", "daily", "rate"];
    if quota_words.iter().any(|word| lower.contains(word)) {
        return SmtpErrorKind::Quota;
    }
    match code {
        530 | 534 | 535 => SmtpErrorKind::Auth,
        400..=499 => SmtpErrorKind::Temporary,
        _ => SmtpErrorKind::Rejected,
    }
}

fn from_mail_send(error: mail_send::Error) -> SmtpError {
    use mail_send::Error;
    match error {
        Error::AuthenticationFailed(reply) => SmtpError {
            kind: if (400..500).contains(&reply.code) {
                SmtpErrorKind::Temporary
            } else {
                SmtpErrorKind::Auth
            },
            message: "The sending server refused the sign-in.".into(),
        },
        Error::UnexpectedReply(reply) => {
            let code = reply.code;
            let text = reply.message.clone();
            SmtpError {
                kind: classify_reply(code, &text),
                message: format!("{code} {text}"),
            }
        }
        Error::Tls(_) => SmtpError {
            kind: SmtpErrorKind::Tls,
            message: "The sending server’s certificate is not one this computer trusts, or not \
                      the one you trusted for this account."
                .into(),
        },
        Error::InvalidTLSName | Error::MissingStartTls => SmtpError {
            kind: SmtpErrorKind::Temporary,
            message: "Could not verify the sending server’s TLS connection.".into(),
        },
        Error::MissingRcptTo | Error::MissingMailFrom => SmtpError {
            kind: SmtpErrorKind::Rejected,
            message: error.to_string(),
        },
        Error::UnsupportedAuthMechanism | Error::MissingCredentials => SmtpError {
            kind: SmtpErrorKind::Auth,
            message: error.to_string(),
        },
        other => SmtpError {
            kind: SmtpErrorKind::Temporary,
            message: other.to_string(),
        },
    }
}

async fn builder(config: &SmtpConfig) -> Result<SmtpClientBuilder<String>, SmtpError> {
    let configuration = |message| SmtpError {
        kind: SmtpErrorKind::Rejected,
        message,
    };
    let builder = if !matches!(config.trust, Trust::System) {
        if config.security == SmtpSecurity::Plain {
            return Err(configuration("This sending server must use TLS.".into()));
        }
        let connector = pinned_tls::connector(&config.host, &config.trust)
            .map_err(|_| configuration("Could not use the trusted certificate.".into()))?;
        SmtpClientBuilder::new_with_tls_connector(config.host.clone(), config.port, connector)
    } else {
        SmtpClientBuilder::new(config.host.clone(), config.port).map_err(configuration)?
    };
    let credentials = if let Some(source) = config.oauth.clone() {
        let token = tokio::task::spawn_blocking(move || source.token())
            .await
            .map_err(|_| SmtpError {
                kind: SmtpErrorKind::Temporary,
                message: "Could not refresh Microsoft sign-in.".into(),
            })?
            .map_err(|error| SmtpError {
                kind: if error.downcast_ref::<crate::auth::AuthError>().is_some() {
                    SmtpErrorKind::Auth
                } else {
                    SmtpErrorKind::Temporary
                },
                message: "Could not refresh Microsoft sign-in.".into(),
            })?;
        Credentials::XOauth2 {
            username: config.username.clone(),
            secret: token,
        }
    } else {
        Credentials::Plain {
            username: config.username.clone(),
            secret: config.password.clone(),
        }
    };
    Ok(builder.credentials(credentials).timeout(config.timeout))
}

/// [`SmtpClientBuilder::connect`] opens its own socket, which knows no proxy. This is the same
/// conversation on a connection made by [`crate::tcp`].
async fn connect_tls(
    builder: &SmtpClientBuilder<String>,
    config: &SmtpConfig,
) -> mail_send::Result<SmtpClient<TlsStream<TcpStream>>> {
    tokio::time::timeout(config.timeout, async {
        let mut client = SmtpClient {
            stream: crate::tcp::connect(&config.host, config.port).await?,
            timeout: config.timeout,
        };
        let mut client = if config.security == SmtpSecurity::ImplicitTls {
            let mut client = client
                .into_tls(&builder.tls_connector, &builder.tls_hostname)
                .await?;
            client.read().await?.assert_positive_completion()?;
            client
        } else {
            client.read().await?.assert_positive_completion()?;
            client.ehlo(&builder.local_host).await?;
            // A server that does not offer STARTTLS refuses the command, and nothing else is
            // said to it.
            client
                .start_tls(&builder.tls_connector, &builder.tls_hostname)
                .await
                .map_err(|error| match error {
                    mail_send::Error::UnexpectedReply(_) => mail_send::Error::MissingStartTls,
                    other => other,
                })?
        };
        sign_in(&mut client, builder).await?;
        Ok(client)
    })
    .await
    .map_err(|_| mail_send::Error::Timeout)?
}

async fn connect_plain(
    builder: &SmtpClientBuilder<String>,
    config: &SmtpConfig,
) -> mail_send::Result<SmtpClient<TcpStream>> {
    tokio::time::timeout(config.timeout, async {
        let mut client = SmtpClient {
            stream: crate::tcp::connect(&config.host, config.port).await?,
            timeout: config.timeout,
        };
        client.read().await?.assert_positive_completion()?;
        sign_in(&mut client, builder).await?;
        Ok(client)
    })
    .await
    .map_err(|_| mail_send::Error::Timeout)?
}

async fn sign_in<T: AsyncRead + AsyncWrite + Unpin>(
    client: &mut SmtpClient<T>,
    builder: &SmtpClientBuilder<String>,
) -> mail_send::Result<()> {
    let capabilities = client.ehlo(&builder.local_host).await?;
    if let Some(credentials) = &builder.credentials {
        client.authenticate(credentials, &capabilities).await?;
    }
    Ok(())
}

/// Check SMTP authentication without submitting any messages.
pub async fn probe(config: &SmtpConfig) -> Result<(), SmtpError> {
    let builder = builder(config).await?;
    if config.security == SmtpSecurity::Plain {
        let client = connect_plain(&builder, config)
            .await
            .map_err(from_mail_send)?;
        let _ = client.quit().await;
    } else {
        let client = connect_tls(&builder, config)
            .await
            .map_err(from_mail_send)?;
        let _ = client.quit().await;
    }
    Ok(())
}

/// How long to wait for the verdict on a message the server has all of. Giving up early is what
/// makes duplicates, so RFC 5321 asks for ten minutes. Two is where a sync gives up.
const VERDICT: std::time::Duration = std::time::Duration::from_secs(120);

/// `SmtpClient::send`, telling apart a connection lost before the end of the message, which the
/// server then throws away, from one lost after it (backlogv2 S3.4).
async fn hand_over<T: AsyncRead + AsyncWrite + Unpin>(
    client: &mut SmtpClient<T>,
    message: Message<'_>,
    timeout: std::time::Duration,
) -> Result<(), SmtpError> {
    let lost = |message: String| SmtpError {
        kind: SmtpErrorKind::Uncertain,
        message,
    };
    client
        .mail_from(
            message.mail_from.email.as_ref(),
            &message.mail_from.parameters,
        )
        .await
        .map_err(from_mail_send)?;
    for to in &message.rcpt_to {
        client
            .rcpt_to(to.email.as_ref(), &to.parameters)
            .await
            .map_err(from_mail_send)?;
    }
    client
        .cmd(b"DATA\r\n")
        .await
        .and_then(|reply| reply.assert_code(354))
        .map_err(from_mail_send)?;
    // The line that ends the message goes out last, so a failure here means it did not.
    tokio::time::timeout(timeout, client.write_message(message.body.as_ref()))
        .await
        .map_err(|_| from_mail_send(mail_send::Error::Timeout))?
        .map_err(|error| from_mail_send(error.into()))?;
    let verdict = tokio::time::timeout(timeout.max(VERDICT), client.read())
        .await
        .map_err(|_| lost("The server did not say whether it accepted the message.".into()))?
        .map_err(|error| lost(error.to_string()))?;
    verdict.assert_positive_completion().map_err(from_mail_send)
}

/// Send raw RFC 822 bytes. The envelope comes from the headers; `Bcc:` is stripped from what goes
/// on the wire. Returns the envelope it used.
pub async fn send(config: &SmtpConfig, raw: &[u8]) -> Result<mime::SmtpEnvelope, SmtpError> {
    let envelope = mime::smtp_envelope(raw).map_err(|error| SmtpError {
        kind: SmtpErrorKind::Rejected,
        message: format!("{error:#}"),
    })?;
    let wire = mime::without_bcc(raw);
    let message = Message {
        mail_from: Address::new(envelope.from.as_str(), Parameters::default()),
        rcpt_to: envelope
            .recipients
            .iter()
            .map(|recipient| Address::new(recipient.as_str(), Parameters::default()))
            .collect(),
        body: wire.into(),
    };
    let builder = builder(config).await?;
    match config.security {
        SmtpSecurity::Plain => {
            let mut client = connect_plain(&builder, config)
                .await
                .map_err(from_mail_send)?;
            hand_over(&mut client, message, config.timeout).await?;
            let _ = client.quit().await;
        }
        SmtpSecurity::StartTls | SmtpSecurity::ImplicitTls => {
            let mut client = connect_tls(&builder, config)
                .await
                .map_err(from_mail_send)?;
            hand_over(&mut client, message, config.timeout).await?;
            let _ = client.quit().await;
        }
    }
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_refuse_before_the_server_does() {
        let empty = DailyUsage::default();
        assert!(check_limits(1000, 1, &empty, &ICLOUD_LIMITS).is_ok());
        assert!(check_limits(1000, 0, &empty, &ICLOUD_LIMITS).is_err());
        let big = check_limits(21 * 1024 * 1024, 1, &empty, &ICLOUD_LIMITS).unwrap_err();
        assert!(big.0.contains("20 MB"), "{}", big.0);
        assert!(check_limits(1000, 501, &empty, &ICLOUD_LIMITS).is_err());
        let busy = DailyUsage {
            sends: vec![(0, 2); 999],
        };
        assert!(
            check_limits(1000, 1, &busy, &ICLOUD_LIMITS).is_err(),
            "1,000 recipients"
        );
        let quiet = DailyUsage {
            sends: vec![(0, 1); 999],
        };
        assert!(check_limits(1000, 1, &quiet, &ICLOUD_LIMITS).is_ok());
    }

    #[test]
    fn daily_usage_forgets_sends_older_than_a_day() {
        let store = Store::open_in_memory().unwrap();
        DailyUsage::record(&store, 1, 3, 1_000).unwrap();
        DailyUsage::record(&store, 1, 2, 50_000).unwrap();
        DailyUsage::record(&store, 2, 9, 50_000).unwrap();
        let usage = DailyUsage::load(&store, 1, 1_000 + DAY + 1).unwrap();
        assert_eq!((usage.messages(), usage.recipients()), (1, 2));
    }

    #[test]
    fn quota_rejections_are_told_apart_from_other_failures() {
        assert_eq!(
            classify_reply(550, "5.7.1 Daily message quota exceeded"),
            SmtpErrorKind::Quota
        );
        assert_eq!(
            classify_reply(452, "4.5.3 Too many recipients"),
            SmtpErrorKind::Quota
        );
        assert_eq!(
            classify_reply(535, "5.7.8 Authentication failed"),
            SmtpErrorKind::Auth
        );
        assert_eq!(
            classify_reply(451, "4.3.0 Try again later"),
            SmtpErrorKind::Temporary
        );
        assert_eq!(
            classify_reply(550, "5.1.1 No such user"),
            SmtpErrorKind::Rejected
        );
    }
}
