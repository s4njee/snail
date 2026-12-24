//! One authenticated IMAP connection (plan.md E4.10–E4.12, E4.16, E4.21).
//!
//! `async-imap` on Tokio carries the protocol. This module owns what the crate leaves to the
//! caller: the transport (TLS for iCloud, plain only for the local test server), the post-login
//! `CAPABILITY` re-read that iCloud requires, typed errors the sync and the scheduler can act on,
//! backoff after failures, and a per-account ceiling on open connections.

use crate::pinned_tls::{self, Trust};
use std::collections::HashSet;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_imap::imap_proto::{
    AttributeValue, MailboxDatum, Response, ResponseCode, Status, UidSetMember,
};
use async_imap::types::Capability;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// How a connection is secured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    /// Implicit TLS (iCloud: 993).
    Tls,
    /// Mandatory STARTTLS, without plaintext authentication fallback.
    StartTls,
    /// Implicit TLS without certificate checks. Tests against a self-signed server only.
    TlsAcceptInvalid,
    /// No TLS at all. Tests against the local server only; never offered for a real account.
    Plain,
}

/// Everything needed to open a session.
#[derive(Clone)]
pub struct ImapConfig {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub username: String,
    pub password: String,
    pub oauth: Option<Arc<dyn crate::microsoft::AccessToken>>,
    pub trust: crate::pinned_tls::Trust,
    /// Per-command timeout. A stalled server must not hang a sync pass forever.
    pub timeout: Duration,
    /// Ignore an advertised `MOVE` and use COPY + STORE + EXPUNGE, as iCloud requires (E4.19).
    /// The test server advertises MOVE, so this is how the iCloud path is exercised.
    pub disable_move: bool,
}

impl fmt::Debug for ImapConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImapConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("security", &self.security)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

impl ImapConfig {
    pub fn icloud(host: &str, port: u16, username: &str, password: &str) -> Self {
        Self {
            host: host.to_string(),
            port,
            security: Security::Tls,
            username: username.to_string(),
            password: password.to_string(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(60),
            disable_move: false,
        }
    }
}

/// What went wrong, in the terms the caller acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImapErrorKind {
    /// The server refused the connection or closed it at the greeting. Distinct from a network
    /// failure because it means "too many connections" or throttling: back off harder (E4.21).
    Refused,
    /// Login rejected: the app-specific password was revoked or is wrong.
    Auth,
    /// The HTTPS token exchange failed temporarily, rather than IMAP rejecting access.
    TokenUnavailable,
    /// The server could not establish a trusted TLS session.
    Tls,
    /// The network or the connection failed; retry later.
    Network,
    /// The server answered `NO`/`BAD` to a command: this request is refused, retrying won't help.
    Rejected,
    /// The connection is in backoff after earlier failures; nothing was attempted.
    Backoff,
    /// The per-account connection ceiling is reached (E4.16).
    Busy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImapError {
    pub kind: ImapErrorKind,
    pub message: String,
}

impl ImapError {
    pub fn new(kind: ImapErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for ImapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "IMAP {:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ImapError {}

pub type ImapResult<T> = Result<T, ImapError>;

/// Classify an `async-imap` error from a command on an established session.
pub fn classify(error: async_imap::error::Error, context: &str) -> ImapError {
    use async_imap::error::Error;
    let kind = match &error {
        Error::No(_) | Error::Bad(_) | Error::Validate(_) | Error::Append => {
            ImapErrorKind::Rejected
        }
        Error::Io(_) | Error::ConnectionLost | Error::Parse(_) => ImapErrorKind::Network,
        _ => ImapErrorKind::Network,
    };
    ImapError::new(kind, format!("{context}: {error}"))
}

/// The capabilities that change what the client does. Read **after** login (E4.12): iCloud's
/// greeting advertises none of these, and a client that trusts it falls back to polling forever.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub idle: bool,
    pub condstore: bool,
    pub qresync: bool,
    pub uidplus: bool,
    pub r#move: bool,
    pub special_use: bool,
    /// Gmail's extensions: labels on messages and its own search (`X-GM-EXT-1`).
    pub gmail: bool,
    pub all: HashSet<String>,
}

impl Capabilities {
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let all: HashSet<String> = names
            .into_iter()
            .map(|name| name.to_ascii_uppercase())
            .collect();
        Self {
            idle: all.contains("IDLE"),
            condstore: all.contains("CONDSTORE") || all.contains("QRESYNC"),
            qresync: all.contains("QRESYNC"),
            uidplus: all.contains("UIDPLUS"),
            r#move: all.contains("MOVE"),
            special_use: all.contains("SPECIAL-USE"),
            gmail: all.contains("X-GM-EXT-1"),
            all,
        }
    }
}

/// TLS or plain TCP behind one type, since `async-imap`'s session is generic over its stream.
#[derive(Debug)]
pub enum ImapStream {
    Tls(Box<async_native_tls::TlsStream<TcpStream>>),
    Plain(TcpStream),
    Pinned(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for ImapStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            ImapStream::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            ImapStream::Pinned(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ImapStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ImapStream::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            ImapStream::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            ImapStream::Pinned(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            ImapStream::Plain(stream) => Pin::new(stream).poll_flush(cx),
            ImapStream::Pinned(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            ImapStream::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            ImapStream::Pinned(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

pub type Session = async_imap::Session<ImapStream>;

/// A logged-in session, its capabilities, and the slot it holds under the account's ceiling.
pub struct Connection {
    pub session: Session,
    pub caps: Capabilities,
    pub config: ImapConfig,
    _slot: Slot,
}

impl fmt::Debug for Connection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("host", &self.config.host)
            .field("caps", &self.caps)
            .finish()
    }
}

pub(crate) async fn secure(config: &ImapConfig, tcp: TcpStream) -> ImapResult<ImapStream> {
    let pinned = !matches!(config.trust, Trust::System);
    let result = if pinned {
        let unusable =
            |_| ImapError::new(ImapErrorKind::Tls, "Could not use the trusted certificate.");
        let connector = pinned_tls::connector(&config.host, &config.trust).map_err(unusable)?;
        let name = pinned_tls::server_name(&config.host).map_err(unusable)?;
        with_timeout(config.timeout, connector.connect(name, tcp), "TLS")
            .await?
            .map(|stream| ImapStream::Pinned(Box::new(stream)))
            .map_err(|error| error.to_string())
    } else {
        let connector = async_native_tls::TlsConnector::new()
            .danger_accept_invalid_certs(config.security == Security::TlsAcceptInvalid);
        with_timeout(config.timeout, connector.connect(&config.host, tcp), "TLS")
            .await?
            .map(|stream| ImapStream::Tls(Box::new(stream)))
            .map_err(|error| error.to_string())
    };
    result.map_err(|_| {
        ImapError::new(
            ImapErrorKind::Tls,
            if pinned {
                "The server's certificate is not the one you trusted for this account. Reconnect \
                 the account in Settings to look at the new one."
            } else {
                "Could not verify the IMAP server's TLS connection."
            },
        )
    })
}

async fn read_greeting<T: AsyncRead + AsyncWrite + Unpin + fmt::Debug + Send>(
    client: &mut async_imap::Client<T>,
    timeout: Duration,
) -> ImapResult<()> {
    let greeting = with_timeout(timeout, client.read_response(), "greeting")
        .await?
        .map_err(|_| {
            ImapError::new(
                ImapErrorKind::Refused,
                "The IMAP server refused the connection.",
            )
        })?
        .ok_or_else(|| {
            ImapError::new(
                ImapErrorKind::Refused,
                "The IMAP server closed before its greeting.",
            )
        })?;
    if matches!(
        greeting.parsed(),
        Response::Data {
            status: Status::Bye | Status::No,
            ..
        }
    ) {
        return Err(ImapError::new(
            ImapErrorKind::Refused,
            "The IMAP server refused the connection.",
        ));
    }
    Ok(())
}

struct Xoauth2(Option<String>);
impl Xoauth2 {
    fn new(user: &str, token: &str) -> Self {
        Self(Some(format!("user={user}\x01auth=Bearer {token}\x01\x01")))
    }
}
impl async_imap::Authenticator for Xoauth2 {
    type Response = String;
    fn process(&mut self, _: &[u8]) -> String {
        // A second challenge is an OAuth error, not a request to send the token again.
        self.0.take().unwrap_or_default()
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use async_imap::Authenticator as _;

    #[test]
    fn xoauth2_uses_the_mailbox_and_does_not_resend_the_token_on_error() {
        let mut auth = Xoauth2::new("user@example.test", "fake-token");
        assert_eq!(
            auth.process(b"").as_bytes(),
            b"user=user@example.test\x01auth=Bearer fake-token\x01\x01"
        );
        assert!(auth.process(b"oauth error").is_empty());
    }
}

impl Connection {
    /// Server-search operations use EXAMINE to guarantee read-only selection.
    pub async fn examine(&mut self, folder: &str) -> ImapResult<u32> {
        let mailbox = with_timeout(self.config.timeout, self.session.examine(folder), "EXAMINE")
            .await?
            .map_err(|error| classify(error, "EXAMINE"))?;
        mailbox
            .uid_validity
            .filter(|validity| *validity != 0)
            .ok_or_else(|| {
                ImapError::new(ImapErrorKind::Network, "EXAMINE returned no UIDVALIDITY")
            })
    }

    /// Open, greet, log in and read the real capabilities. Holds a slot of `budget` for as long
    /// as the connection lives.
    pub async fn open(config: &ImapConfig, budget: &ConnectionBudget) -> ImapResult<Self> {
        let slot = budget.acquire()?;
        let timeout = config.timeout;
        let tcp = with_timeout(
            timeout,
            crate::tcp::connect(&config.host, config.port),
            "connect",
        )
        .await?
        .map_err(|error| {
            let kind = if error.kind() == std::io::ErrorKind::ConnectionRefused {
                ImapErrorKind::Refused
            } else {
                ImapErrorKind::Network
            };
            ImapError::new(kind, format!("connect to {}: {error}", config.host))
        })?;
        let client = if config.security == Security::StartTls {
            let mut plain = async_imap::Client::new(tcp);
            read_greeting(&mut plain, timeout).await?;
            with_timeout(
                timeout,
                plain.run_command_and_check_ok("STARTTLS", None),
                "STARTTLS",
            )
            .await?
            .map_err(|_| {
                ImapError::new(
                    ImapErrorKind::Tls,
                    "The IMAP server did not accept STARTTLS.",
                )
            })?;
            async_imap::Client::new(secure(config, plain.into_inner()).await?)
        } else {
            let stream = if config.security == Security::Plain {
                ImapStream::Plain(tcp)
            } else {
                secure(config, tcp).await?
            };
            let mut client = async_imap::Client::new(stream);
            read_greeting(&mut client, timeout).await?;
            client
        };
        let mut session = if let Some(source) = config.oauth.clone() {
            let token = tokio::task::spawn_blocking(move || source.token())
                .await
                .map_err(|_| {
                    ImapError::new(
                        ImapErrorKind::TokenUnavailable,
                        "Could not refresh Microsoft sign-in.",
                    )
                })?
                .map_err(|error| {
                    ImapError::new(
                        if error.downcast_ref::<crate::auth::AuthError>().is_some() {
                            ImapErrorKind::Auth
                        } else {
                            ImapErrorKind::TokenUnavailable
                        },
                        "Could not refresh Microsoft sign-in.",
                    )
                })?;
            with_timeout(
                timeout,
                client.authenticate("XOAUTH2", Xoauth2::new(&config.username, &token)),
                "OAuth login",
            )
            .await?
        } else {
            with_timeout(
                timeout,
                client.login(&config.username, &config.password),
                "login",
            )
            .await?
        }
        .map_err(|(error, _)| {
            let kind = match error {
                async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_) => {
                    ImapErrorKind::Auth
                }
                _ => ImapErrorKind::Network,
            };
            ImapError::new(kind, "The IMAP sign-in did not complete.")
        })?;
        let capabilities = with_timeout(timeout, session.capabilities(), "CAPABILITY")
            .await?
            .map_err(|error| classify(error, "CAPABILITY"))?;
        let caps =
            Capabilities::from_names(capabilities.iter().filter_map(
                |capability| match capability {
                    Capability::Atom(name) => Some(name.as_ref()),
                    Capability::Imap4rev1 => Some("IMAP4rev1"),
                    _ => None,
                },
            ));
        Ok(Self {
            session,
            caps,
            config: config.clone(),
            _slot: slot,
        })
    }

    /// Whether moves use `UID MOVE` rather than COPY + STORE + EXPUNGE.
    pub fn use_move(&self) -> bool {
        self.caps.r#move && !self.config.disable_move
    }

    /// Run a command and collect every response code the server attached to it, tagged or not.
    /// `async-imap` discards the tagged OK's code, which is where UIDPLUS puts `COPYUID` (and
    /// MOVE puts it on an untagged OK), so moves read their responses here.
    pub async fn command_codes(&mut self, command: &str) -> ImapResult<Vec<OwnedCode>> {
        let timeout = self.config.timeout;
        let session = &mut self.session;
        with_timeout(
            timeout,
            async move {
                let id = session
                    .run_command(command)
                    .await
                    .map_err(|error| classify(error, command))?;
                let mut codes = Vec::new();
                loop {
                    let response = session
                        .read_response()
                        .await
                        .map_err(|error| {
                            ImapError::new(ImapErrorKind::Network, format!("{command}: {error}"))
                        })?
                        .ok_or_else(|| {
                            ImapError::new(
                                ImapErrorKind::Network,
                                format!("{command}: connection lost"),
                            )
                        })?;
                    match response.parsed() {
                        Response::Done {
                            tag,
                            status,
                            code,
                            information,
                        } if *tag == id => {
                            if let Some(code) = code.as_ref().and_then(OwnedCode::from_proto) {
                                codes.push(code);
                            }
                            return match status {
                                Status::Ok => Ok(codes),
                                _ => Err(ImapError::new(
                                    ImapErrorKind::Rejected,
                                    format!(
                                        "{command}: {}",
                                        information.as_deref().unwrap_or("refused")
                                    ),
                                )),
                            };
                        }
                        Response::Data {
                            code: Some(code), ..
                        } => {
                            if let Some(code) = OwnedCode::from_proto(code) {
                                codes.push(code);
                            }
                        }
                        _ => {}
                    }
                }
            },
            command,
        )
        .await?
    }

    /// Log out politely; errors are irrelevant at this point.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.session.logout()).await;
    }

    /// Enter IDLE on the selected mailbox (E4.15). The connection keeps its slot while idling.
    pub async fn idle(self) -> ImapResult<IdleConnection> {
        let Connection {
            session,
            caps,
            config,
            _slot,
        } = self;
        let mut handle = session.idle();
        with_timeout(config.timeout, handle.init(), "IDLE")
            .await?
            .map_err(|error| classify(error, "IDLE"))?;
        Ok(IdleConnection {
            handle,
            caps,
            config,
            _slot,
        })
    }
}

/// A connection in IDLE. [`IdleConnection::done`] leaves IDLE and hands the connection back.
pub struct IdleConnection {
    pub handle: async_imap::extensions::idle::Handle<ImapStream>,
    caps: Capabilities,
    config: ImapConfig,
    _slot: Slot,
}

impl IdleConnection {
    pub async fn done(self) -> ImapResult<Connection> {
        let IdleConnection {
            handle,
            caps,
            config,
            _slot,
        } = self;
        let session = with_timeout(config.timeout, handle.done(), "DONE")
            .await?
            .map_err(|error| classify(error, "DONE"))?;
        Ok(Connection {
            session,
            caps,
            config,
            _slot,
        })
    }
}

/// One message from a strict [`Connection::uid_fetch`], detached from the response buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    pub uid: u32,
    pub seen: bool,
    pub flagged: bool,
    /// The tags among the other keywords, normalized and sorted.
    pub keywords: Vec<String>,
    pub body: Option<Vec<u8>>,
    /// `INTERNALDATE` as epoch seconds.
    pub internal_date: Option<i64>,
}

impl Connection {
    /// `SELECT` (with CONDSTORE when the server has it), insisting on a UIDVALIDITY. RFC 3501
    /// requires one; `async-imap` returns an empty mailbox when the connection drops mid-reply,
    /// so a missing one means the connection, not the folder, is the problem.
    pub async fn select(&mut self, folder: &str) -> ImapResult<async_imap::types::Mailbox> {
        let timeout = self.config.timeout;
        let selected = if self.caps.condstore {
            with_timeout(timeout, self.session.select_condstore(folder), "SELECT").await?
        } else {
            with_timeout(timeout, self.session.select(folder), "SELECT").await?
        }
        .map_err(|error| classify(error, &format!("SELECT {folder}")))?;
        if selected.uid_validity.is_none() {
            return Err(ImapError::new(
                ImapErrorKind::Network,
                format!("SELECT {folder}: no UIDVALIDITY (connection closed mid-reply?)"),
            ));
        }
        Ok(selected)
    }

    /// `UID SEARCH` that fails unless the server completes it with OK. `async-imap`'s own returns
    /// whatever it had read on a dropped connection or a `NO` — an empty set that a deletion
    /// check would read as "the folder is empty" and act on.
    pub async fn uid_search(&mut self, query: &str) -> ImapResult<HashSet<u32>> {
        let command = format!("UID SEARCH {query}");
        let mut ids = HashSet::new();
        self.strict(&command, |response| {
            if let Response::MailboxData(MailboxDatum::Search(found)) = response {
                ids.extend(found.iter().copied());
            }
        })
        .await?;
        Ok(ids)
    }

    /// `UID FETCH` that fails unless the server completes it with OK, for the same reason.
    pub async fn uid_fetch(&mut self, set: &str, items: &str) -> ImapResult<Vec<Fetched>> {
        let command = format!("UID FETCH {set} {items}");
        let mut fetched = Vec::new();
        self.strict(&command, |response| {
            if let Response::Fetch(_, attributes) = response {
                let mut message = Fetched::default();
                for attribute in attributes {
                    match attribute {
                        AttributeValue::Uid(uid) => message.uid = *uid,
                        AttributeValue::Flags(flags) => {
                            for flag in flags {
                                if flag.eq_ignore_ascii_case("\\Seen") {
                                    message.seen = true;
                                } else if flag.eq_ignore_ascii_case("\\Flagged") {
                                    message.flagged = true;
                                } else if snail_core::tags::is_tag(flag) {
                                    message.keywords.push(snail_core::tags::normalize(flag));
                                }
                            }
                        }
                        AttributeValue::GmailLabels(labels) => {
                            message.keywords.extend(
                                labels
                                    .iter()
                                    .filter_map(|label| super::gmail::label(label))
                                    .map(|wire| snail_core::tags::label_key(&wire)),
                            );
                        }
                        AttributeValue::BodySection {
                            data: Some(data), ..
                        }
                        | AttributeValue::Rfc822(Some(data)) => {
                            message.body = Some(data.to_vec());
                        }
                        AttributeValue::InternalDate(date) => {
                            message.internal_date = parse_internal_date(date);
                        }
                        _ => {}
                    }
                }
                message.keywords.sort();
                message.keywords.dedup();
                if message.uid != 0 {
                    fetched.push(message);
                }
            }
        })
        .await?;
        Ok(fetched)
    }

    /// Run a command, hand every untagged response to `each`, and succeed only on its tagged OK.
    async fn strict(
        &mut self,
        command: &str,
        mut each: impl FnMut(&Response<'_>),
    ) -> ImapResult<()> {
        let timeout = self.config.timeout;
        let session = &mut self.session;
        with_timeout(
            timeout,
            async move {
                let id = session
                    .run_command(command)
                    .await
                    .map_err(|error| classify(error, command))?;
                loop {
                    let response = session
                        .read_response()
                        .await
                        .map_err(|error| {
                            ImapError::new(ImapErrorKind::Network, format!("{command}: {error}"))
                        })?
                        .ok_or_else(|| {
                            ImapError::new(
                                ImapErrorKind::Network,
                                format!("{command}: connection lost"),
                            )
                        })?;
                    match response.parsed() {
                        Response::Done {
                            tag,
                            status,
                            information,
                            ..
                        } if *tag == id => {
                            return match status {
                                Status::Ok => Ok(()),
                                _ => Err(ImapError::new(
                                    ImapErrorKind::Rejected,
                                    format!(
                                        "{command}: {}",
                                        information.as_deref().unwrap_or("refused")
                                    ),
                                )),
                            };
                        }
                        Response::Data {
                            status: Status::Bye,
                            information,
                            ..
                        } => {
                            return Err(ImapError::new(
                                ImapErrorKind::Network,
                                format!(
                                    "{command}: server closed the connection: {}",
                                    information.as_deref().unwrap_or("")
                                ),
                            ));
                        }
                        other => each(other),
                    }
                }
            },
            command,
        )
        .await?
    }
}

/// `INTERNALDATE` (`" 3-Dec-2026 09:00:00 +0000"`) as epoch seconds.
pub fn parse_internal_date(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_str(value.trim(), "%d-%b-%Y %H:%M:%S %z")
        .ok()
        .map(|date| date.timestamp())
}

/// The response codes moves care about, detached from the response buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedCode {
    /// `COPYUID <uidvalidity> <source uids> <destination uids>` (RFC 4315).
    CopyUid {
        uidvalidity: u32,
        source: Vec<u32>,
        destination: Vec<u32>,
    },
    /// `APPENDUID <uidvalidity> <uid>`.
    AppendUid { uidvalidity: u32, uids: Vec<u32> },
}

impl OwnedCode {
    fn from_proto(code: &ResponseCode<'_>) -> Option<Self> {
        match code {
            ResponseCode::CopyUid(uidvalidity, source, destination) => Some(OwnedCode::CopyUid {
                uidvalidity: *uidvalidity,
                source: expand_uid_set(source),
                destination: expand_uid_set(destination),
            }),
            ResponseCode::AppendUid(uidvalidity, uids) => Some(OwnedCode::AppendUid {
                uidvalidity: *uidvalidity,
                uids: expand_uid_set(uids),
            }),
            _ => None,
        }
    }
}

fn expand_uid_set(set: &[UidSetMember]) -> Vec<u32> {
    let mut out = Vec::new();
    for member in set {
        match member {
            UidSetMember::Uid(uid) => out.push(*uid),
            UidSetMember::UidRange(range) => out.extend(range.clone()),
        }
    }
    out
}

/// Bound any IMAP future by the per-command timeout.
pub async fn with_timeout<F: std::future::Future>(
    timeout: Duration,
    future: F,
    what: &str,
) -> ImapResult<F::Output> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ImapError::new(ImapErrorKind::Network, format!("{what} timed out")))
}

/// The per-account connection ceiling (E4.16/E4.21). Apple documents no limit and the folklore
/// figure of ~5 has no source, so Snail stays well under it: one for the sync pass, one for IDLE,
/// one spare for a send's sent-copy check.
#[derive(Clone, Debug)]
pub struct ConnectionBudget {
    open: Arc<AtomicUsize>,
    max: usize,
}

pub const DEFAULT_MAX_CONNECTIONS: usize = 3;

impl Default for ConnectionBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CONNECTIONS)
    }
}

impl ConnectionBudget {
    pub fn new(max: usize) -> Self {
        Self {
            open: Arc::new(AtomicUsize::new(0)),
            max: max.max(1),
        }
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    fn acquire(&self) -> ImapResult<Slot> {
        let mut current = self.open.load(Ordering::SeqCst);
        loop {
            if current >= self.max {
                return Err(ImapError::new(
                    ImapErrorKind::Busy,
                    format!("{current} of {} connections already open", self.max),
                ));
            }
            match self.open.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Ok(Slot {
                        open: self.open.clone(),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// One counted connection; released when the connection drops.
#[derive(Debug)]
struct Slot {
    open: Arc<AtomicUsize>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// When to try connecting again after failures (E4.16). A refusal backs off much harder than a
/// network blip: hammering a server that is counting our connections is how accounts get locked.
#[derive(Clone, Debug, Default)]
pub struct Backoff {
    failures: u32,
    not_before: Option<Instant>,
}

impl Backoff {
    pub fn check(&self, now: Instant) -> ImapResult<()> {
        match self.not_before {
            Some(at) if at > now => Err(ImapError::new(
                ImapErrorKind::Backoff,
                format!("retrying in {}s", (at - now).as_secs().max(1)),
            )),
            _ => Ok(()),
        }
    }

    pub fn failed(&mut self, kind: ImapErrorKind, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let delay = backoff_delay(kind, self.failures);
        self.not_before = Some(now + delay);
    }

    pub fn succeeded(&mut self) {
        self.failures = 0;
        self.not_before = None;
    }
}

pub fn backoff_delay(kind: ImapErrorKind, failures: u32) -> Duration {
    let exponent = failures.saturating_sub(1).min(6);
    let (base, cap) = match kind {
        ImapErrorKind::Refused => (Duration::from_secs(60), Duration::from_secs(30 * 60)),
        _ => (Duration::from_secs(5), Duration::from_secs(5 * 60)),
    };
    (base * 2_u32.pow(exponent)).min(cap)
}

/// An IMAP `date` for `SEARCH SINCE` (RFC 3501: `d-Mon-yyyy`).
pub fn imap_date(epoch: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let date = chrono::DateTime::from_timestamp(epoch, 0)
        .unwrap_or_default()
        .date_naive();
    use chrono::Datelike as _;
    format!(
        "{}-{}-{}",
        date.day(),
        MONTHS[date.month0() as usize],
        date.year()
    )
}

/// An IMAP quoted string, escaped for a `SEARCH HEADER` value or a mailbox name.
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value
        .chars()
        .filter(|character| *character != '\r' && *character != '\n')
    {
        if character == '"' || character == '\\' {
            out.push('\\');
        }
        out.push(character);
    }
    out.push('"');
    out
}

/// A compact UID set (`1:4,7,9:10`) for one command.
pub fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut index = 0;
    while index < sorted.len() {
        let start = sorted[index];
        let mut end = start;
        while index + 1 < sorted.len() && sorted[index + 1] == end + 1 {
            index += 1;
            end = sorted[index];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
        index += 1;
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_read_case_insensitively() {
        let caps = Capabilities::from_names(["imap4rev1", "Idle", "CONDSTORE", "UIDPLUS"]);
        assert!(caps.idle && caps.condstore && caps.uidplus);
        assert!(!caps.r#move, "iCloud has no MOVE");
        // QRESYNC implies CONDSTORE (RFC 7162 §3.2.3).
        assert!(Capabilities::from_names(["QRESYNC"]).condstore);
    }

    #[test]
    fn the_ceiling_counts_open_connections_and_frees_them_on_drop() {
        let budget = ConnectionBudget::new(2);
        let first = budget.acquire().unwrap();
        let _second = budget.acquire().unwrap();
        assert_eq!(budget.acquire().unwrap_err().kind, ImapErrorKind::Busy);
        drop(first);
        assert_eq!(budget.open(), 1);
        assert!(budget.acquire().is_ok());
    }

    #[test]
    fn a_refusal_backs_off_harder_than_a_network_blip() {
        assert_eq!(
            backoff_delay(ImapErrorKind::Network, 1),
            Duration::from_secs(5)
        );
        assert_eq!(
            backoff_delay(ImapErrorKind::Network, 3),
            Duration::from_secs(20)
        );
        assert_eq!(
            backoff_delay(ImapErrorKind::Network, 50),
            Duration::from_secs(300)
        );
        assert_eq!(
            backoff_delay(ImapErrorKind::Refused, 1),
            Duration::from_secs(60)
        );
        assert_eq!(
            backoff_delay(ImapErrorKind::Refused, 50),
            Duration::from_secs(1800)
        );
        let mut backoff = Backoff::default();
        let now = Instant::now();
        backoff.failed(ImapErrorKind::Network, now);
        assert_eq!(backoff.check(now).unwrap_err().kind, ImapErrorKind::Backoff);
        assert!(backoff.check(now + Duration::from_secs(6)).is_ok());
        backoff.succeeded();
        assert!(backoff.check(now).is_ok());
    }

    #[test]
    fn internal_dates_parse_with_and_without_a_leading_space() {
        assert_eq!(
            parse_internal_date(" 3-Dec-2026 00:00:00 +0000"),
            Some(1_796_256_000)
        );
        assert_eq!(
            parse_internal_date("03-Dec-2026 01:00:00 +0100"),
            Some(1_796_256_000)
        );
        assert_eq!(parse_internal_date("nonsense"), None);
    }

    #[test]
    fn uid_sets_compress_runs() {
        assert_eq!(uid_set(&[9, 1, 2, 3, 7, 10, 2]), "1:3,7,9:10");
        assert_eq!(uid_set(&[5]), "5");
    }

    #[test]
    fn search_values_are_quoted_and_dates_are_rfc3501() {
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(quote("x\r\ny"), "\"xy\"");
        // 2026-12-03T00:00:00Z
        assert_eq!(imap_date(1_796_256_000), "3-Dec-2026");
    }
}
