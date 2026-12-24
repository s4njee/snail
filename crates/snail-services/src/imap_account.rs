//! Setup and reconnect for IMAP + SMTP accounts without any calendar side effects.
use std::{
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    auth::{AccountStore, AuthError, Tokens},
    icloud_mail::ICloudMail,
    imap::{
        folder,
        session::{Connection, ConnectionBudget, ImapConfig, ImapError, ImapErrorKind, Security},
    },
    mail_discovery,
    microsoft::{AccessToken, MicrosoftOAuth, SavedToken},
    pinned_tls::{self, Trust, TrustedCertificate, UntrustedCertificate},
    smtp::{self, SmtpConfig, SmtpError, SmtpErrorKind, SmtpSecurity},
};

pub use mail_discovery::{Endpoint, MailServers, TlsMode};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    #[default]
    Other,
    Fastmail,
    Yahoo,
    Bridge,
    Microsoft,
    /// Gmail with an app password, for people who can't use Snail's Google sign-in.
    Gmail,
}

impl Preset {
    pub const ALL: [Self; 6] = [
        Self::Other,
        Self::Fastmail,
        Self::Yahoo,
        Self::Bridge,
        Self::Microsoft,
        Self::Gmail,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Other => "Other IMAP",
            Self::Fastmail => "Fastmail",
            Self::Yahoo => "Yahoo",
            Self::Bridge => "Proton Bridge",
            Self::Microsoft => "Microsoft",
            Self::Gmail => "Gmail",
        }
    }
    pub fn kind(self) -> &'static str {
        if self == Self::Microsoft {
            "microsoft"
        } else {
            "imap"
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
            Self::Other => "Use the password or app password given by your mail provider.",
            Self::Fastmail => {
                "Create an app password with Mail access in Fastmail → Settings → Privacy & Security."
            }
            Self::Yahoo => "Generate an app password in your Yahoo Account Security settings.",
            Self::Bridge => {
                "Open Mailbox details in Proton Mail Bridge and use its password. Export its TLS certificate from Bridge settings."
            }
            Self::Microsoft => {
                "Use your Microsoft 365 work or school account or your personal Outlook.com account. Sign-in opens in your browser."
            }
            Self::Gmail => {
                "Turn on 2-Step Verification for your Google Account, create an app password, and enter it here. Calendars and contacts need Google sign-in instead."
            }
        }
    }
    pub fn suggested(self, address: &str) -> Option<MailServers> {
        use TlsMode::*;
        let (imap, smtp) = match self {
            Self::Other => return None,
            Self::Fastmail => (
                ("imap.fastmail.com", 993, Implicit),
                ("smtp.fastmail.com", 465, Implicit),
            ),
            Self::Yahoo => (
                ("imap.mail.yahoo.com", 993, Implicit),
                ("smtp.mail.yahoo.com", 465, Implicit),
            ),
            Self::Gmail => (
                ("imap.gmail.com", 993, Implicit),
                ("smtp.gmail.com", 465, Implicit),
            ),
            Self::Bridge => (
                (pinned_tls::HOST, 1143, StartTls),
                (pinned_tls::HOST, 1025, StartTls),
            ),
            Self::Microsoft => (
                ("outlook.office365.com", 993, Implicit),
                (
                    if consumer(address) {
                        "smtp-mail.outlook.com"
                    } else {
                        "smtp.office365.com"
                    },
                    587,
                    StartTls,
                ),
            ),
        };
        Some(MailServers::new(address, imap, smtp))
    }

    pub fn for_address(address: &str) -> Self {
        let domain = address
            .rsplit_once('@')
            .map(|(_, domain)| domain.to_ascii_lowercase())
            .unwrap_or_default();
        match domain.as_str() {
            "fastmail.com" | "fastmail.fm" | "fastmail.net" | "fastmail.org" => Self::Fastmail,
            "yahoo.com" | "ymail.com" | "rocketmail.com" => Self::Yahoo,
            "gmail.com" | "googlemail.com" => Self::Gmail,
            _ if consumer(address) => Self::Microsoft,
            _ => Self::Other,
        }
    }
}

fn consumer(address: &str) -> bool {
    let address = address.to_ascii_lowercase();
    address.rsplit_once('@').is_some_and(|(_, domain)| {
        matches!(
            domain,
            "outlook.com"
                | "hotmail.com"
                | "live.com"
                | "msn.com"
                | "outlook.de"
                | "outlook.fr"
                | "outlook.it"
                | "outlook.es"
                | "outlook.jp"
                | "outlook.com.au"
                | "hotmail.co.uk"
                | "hotmail.fr"
                | "hotmail.de"
                | "hotmail.it"
                | "hotmail.es"
                | "hotmail.com.au"
                | "live.co.uk"
                | "live.fr"
                | "live.de"
                | "live.nl"
                | "live.ca"
                | "live.com.au"
        )
    })
}

pub fn discover(address: &str) -> Result<(Preset, Option<MailServers>)> {
    mail_discovery::address_parts(address)?;
    let preset = Preset::for_address(address);
    let servers = if preset == Preset::Other {
        mail_discovery::discover(address)?
    } else {
        preset.suggested(address)
    };
    Ok((preset, servers))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub preset: Preset,
    pub servers: MailServers,
    pub bridge_certificate: Option<String>,
    pub microsoft_client_id: Option<String>,
    /// Certificates the user trusted for these servers (backlogv2 S2.5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted: Vec<TrustedCertificate>,
}

impl Settings {
    pub fn load(store: &snail_core::store::Store, account_id: i64) -> Result<Self> {
        let json = store
            .mail_account_settings(account_id)?
            .context("This account’s mail server settings could not be found.")?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn import_bridge_certificate(path: &Path) -> Result<String> {
        use std::io::Read as _;
        let mut certificate = String::new();
        std::fs::File::open(path)
            .context("Could not open the Bridge certificate export.")?
            .take(32 * 1024 + 1)
            .read_to_string(&mut certificate)
            .context("Could not read the Bridge certificate export.")?;
        pinned_tls::certificate(&certificate)?;
        Ok(certificate)
    }

    pub(crate) fn protocol_configs(
        &self,
        secret: &str,
        oauth: Option<Arc<dyn AccessToken>>,
    ) -> Result<(ImapConfig, SmtpConfig)> {
        self.servers.validate()?;
        let bridge = if self.preset == Preset::Bridge {
            ensure!(
                self.servers.imap.host == pinned_tls::HOST
                    && self.servers.smtp.host == pinned_tls::HOST,
                "Proton Bridge must use 127.0.0.1 for both servers."
            );
            Some(pinned_tls::certificate(
                self.bridge_certificate.as_deref().context(
                    "Export the TLS certificate from Proton Mail Bridge and select it in Snail.",
                )?,
            )?)
        } else {
            None
        };
        // A hosted provider's certificate comes from a public authority, so another one is
        // never offered or used there.
        let trust = |endpoint: &Endpoint| -> Result<Trust> {
            if let Some(certificate) = &bridge {
                return Ok(Trust::Pinned(certificate.clone()));
            }
            if self.preset != Preset::Other {
                return Ok(Trust::System);
            }
            pinned_tls::trusted(&self.trusted, &endpoint.host, endpoint.port)
                .map_or(Ok(Trust::System), |entry| Ok(Trust::Pinned(entry.der()?)))
        };
        let imap = &self.servers.imap;
        let smtp = &self.servers.smtp;
        Ok((
            ImapConfig {
                host: imap.host.clone(),
                port: imap.port,
                username: imap.username.clone(),
                password: secret.into(),
                security: match imap.security {
                    TlsMode::Implicit => Security::Tls,
                    TlsMode::StartTls => Security::StartTls,
                },
                timeout: Duration::from_secs(25),
                disable_move: false,
                trust: trust(imap)?,
                oauth: oauth.clone(),
            },
            SmtpConfig {
                host: smtp.host.clone(),
                port: smtp.port,
                username: smtp.username.clone(),
                password: secret.into(),
                security: match smtp.security {
                    TlsMode::Implicit => SmtpSecurity::ImplicitTls,
                    TlsMode::StartTls => SmtpSecurity::StartTls,
                },
                timeout: Duration::from_secs(25),
                trust: trust(smtp)?,
                oauth,
            },
        ))
    }
}

pub struct Connected {
    pub id: i64,
    pub address: String,
    pub existing: bool,
}

struct InitialToken(String);
impl AccessToken for InitialToken {
    fn token(&self) -> Result<String> {
        Ok(self.0.clone())
    }
}

/// Sign in to both servers and list the folders.
async fn check(
    imap: &ImapConfig,
    smtp: &SmtpConfig,
    preset: Preset,
) -> Result<Vec<(String, String)>> {
    let refused = || {
        anyhow::Error::new(if preset == Preset::Microsoft {
            AuthError::MicrosoftPolicy
        } else {
            AuthError::MailPasswordRefused
        })
    };
    let budget = ConnectionBudget::default();
    let mut client = Connection::open(imap, &budget).await.map_err(|error| {
        if error.kind == ImapErrorKind::Auth {
            refused()
        } else {
            anyhow::Error::new(error).context("Could not connect to the receiving server")
        }
    })?;
    let mailboxes = folder::list_folders(&mut client).await?;
    ensure!(
        mailboxes.iter().any(|(_, kind)| kind == "inbox"),
        "The receiving server did not return an Inbox."
    );
    drop(client);
    smtp::probe(smtp).await.map_err(|error| {
        if error.kind == SmtpErrorKind::Auth {
            refused().context("Could not sign in to the sending server")
        } else {
            anyhow::Error::new(error).context("Could not connect to the sending server")
        }
    })?;
    Ok(mailboxes)
}

/// After a TLS failure, the certificate that the failing server presents. The second connection
/// ends during the handshake, so neither the username nor the password is sent on it.
async fn presented(
    error: &anyhow::Error,
    mut imap: ImapConfig,
    mut smtp: SmtpConfig,
) -> Option<TrustedCertificate> {
    let seen = pinned_tls::Presented::default();
    let (host, port) = if error
        .downcast_ref::<ImapError>()
        .is_some_and(|error| error.kind == ImapErrorKind::Tls)
    {
        imap.trust = Trust::Inspect(seen.clone());
        let _ = Connection::open(&imap, &ConnectionBudget::default()).await;
        (imap.host, imap.port)
    } else if error
        .downcast_ref::<SmtpError>()
        .is_some_and(|error| error.kind == SmtpErrorKind::Tls)
    {
        smtp.trust = Trust::Inspect(seen.clone());
        let _ = smtp::probe(&smtp).await;
        (smtp.host, smtp.port)
    } else {
        return None;
    };
    let certificate = seen.lock().ok()?.take()?;
    Some(TrustedCertificate::new(&host, port, &certificate))
}

pub fn connect(
    accounts: &AccountStore,
    address: &str,
    mut settings: Settings,
    password: &str,
    reconnect: Option<i64>,
    cancel: &AtomicBool,
    now: i64,
) -> Result<Connected> {
    let address = address.trim();
    let (local, domain) = mail_discovery::address_parts(address)?;
    let address = format!("{local}@{}", domain.to_ascii_lowercase());
    let store = accounts.store();
    let kind = settings.preset.kind();
    let existing = store.account_by_address(kind, &address)?;
    if let Some(id) = reconnect {
        ensure!(
            existing.as_ref().is_some_and(|account| account.id == id),
            "Reconnect the original email address."
        );
    } else {
        ensure!(
            existing.is_none(),
            "That mail account already exists. Use Reconnect to update its settings."
        );
    }
    if settings.preset == Preset::Gmail {
        ensure!(
            store.account_by_address("gmail", &address)?.is_none(),
            "This address is already connected through Google sign-in."
        );
    }
    let (secret, source) = if settings.preset == Preset::Microsoft {
        // Never send a Microsoft bearer token to a configured/discovered server.
        settings.servers = settings.preset.suggested(&address).unwrap();
        let oauth = match settings
            .microsoft_client_id
            .as_deref()
            .map(MicrosoftOAuth::new)
            .transpose()?
        {
            Some(oauth) => oauth,
            None => MicrosoftOAuth::configured().ok_or(AuthError::MicrosoftClientMissing)?,
        };
        settings.microsoft_client_id = Some(oauth.client_id().into());
        let Tokens {
            access_token,
            refresh_token,
            ..
        } = oauth.authorize(&address, cancel)?;
        let refresh = refresh_token.context("Microsoft did not grant offline mail access.")?;
        (
            refresh,
            Some(Arc::new(InitialToken(access_token)) as Arc<dyn AccessToken>),
        )
    } else {
        ensure!(
            !password.is_empty(),
            "Enter the password from your mail provider."
        );
        let password = if settings.preset == Preset::Gmail {
            // Google shows an app password in groups of four letters.
            password.split_whitespace().collect()
        } else {
            password.to_string()
        };
        (password, None)
    };
    let password = if settings.preset == Preset::Microsoft {
        ""
    } else {
        &secret
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mailboxes = loop {
        let (imap, smtp) = settings.protocol_configs(password, source.clone())?;
        let error = match runtime.block_on(check(&imap, &smtp, settings.preset)) {
            Ok(mailboxes) => break mailboxes,
            Err(error) => error,
        };
        let untrusted =
            settings.preset == Preset::Other && !cancel.load(std::sync::atomic::Ordering::Relaxed);
        let Some(found) = untrusted
            .then(|| runtime.block_on(presented(&error, imap, smtp)))
            .flatten()
        else {
            return Err(error);
        };
        // Both mail servers of a small installation usually share one certificate, so a second
        // port of the same machine does not ask again.
        let known = settings
            .trusted
            .iter()
            .any(|entry| entry.host == found.host && entry.certificate == found.certificate);
        let current = pinned_tls::trusted(&settings.trusted, &found.host, found.port);
        if known && current != Some(&found) {
            pinned_tls::trust(&mut settings.trusted, found);
            continue;
        }
        if current == Some(&found) {
            return Err(error);
        }
        let changed = current.is_some();
        return Err(UntrustedCertificate {
            certificate: found,
            changed,
        }
        .into());
    };
    settings.trusted.retain(|entry| {
        [&settings.servers.imap, &settings.servers.smtp]
            .into_iter()
            .any(|server| {
                pinned_tls::trusted(std::slice::from_ref(entry), &server.host, server.port)
                    .is_some()
            })
    });
    ensure!(
        !cancel.load(std::sync::atomic::Ordering::Relaxed),
        AuthError::Cancelled
    );
    let was_existing = existing.is_some();
    let previous_secret = if was_existing {
        accounts.imap_secret(kind, &address)?
    } else {
        None
    };
    accounts.set_imap_secret(kind, &address, &secret)?;
    let persist = (|| {
        let id = accounts.add_account(kind, &address, None, now)?;
        folder::register(store, id, &mailboxes)?;
        store.set_mail_account_settings(id, &serde_json::to_string(&settings)?)?;
        store.record_account_connection(id, None, None, false)?;
        Ok(Connected {
            id,
            address: address.clone(),
            existing: was_existing,
        })
    })();
    if persist.is_err() && !was_existing {
        let _ = accounts.forget(kind, &address);
        if let Ok(Some(row)) = store.account_by_address(kind, &address) {
            let _ = store.delete_account(row.id);
        }
    } else if persist.is_err() {
        if let Some(previous) = previous_secret {
            let _ = accounts.set_imap_secret(kind, &address, &previous);
        } else {
            let _ = accounts.forget(kind, &address);
        }
    }
    persist
}

pub fn open(
    store: Arc<snail_core::store::Store>,
    accounts: Arc<AccountStore>,
    row: &snail_core::store::AccountRow,
) -> Result<ICloudMail> {
    let settings = Settings::load(&store, row.id)?;
    ensure!(
        settings.preset.kind() == row.kind,
        "The saved mail account type does not match its settings."
    );
    let (secret, source, auth) = if row.kind == "microsoft" {
        let oauth = settings
            .microsoft_client_id
            .as_deref()
            .map(MicrosoftOAuth::new)
            .transpose()?
            .or_else(MicrosoftOAuth::configured)
            .ok_or(AuthError::MicrosoftClientMissing)?;
        let source = Arc::new(SavedToken {
            accounts: accounts.clone(),
            oauth,
            address: row.address.clone(),
            cached: Mutex::new(None),
        });
        (
            String::new(),
            Some(source as Arc<dyn AccessToken>),
            AuthError::MicrosoftSignInRequired,
        )
    } else {
        let password = accounts
            .imap_secret(&row.kind, &row.address)
            .map_err(|_| {
                AuthError::KeychainUnavailable("Mail credentials could not be read".into())
            })?
            .ok_or(AuthError::MailPasswordRefused)?;
        (password, None, AuthError::MailPasswordRefused)
    };
    let mut settings = settings;
    if row.kind == "microsoft" {
        settings.servers = Preset::Microsoft.suggested(&row.address).unwrap();
    }
    let (imap, smtp) = settings.protocol_configs(&secret, source)?;
    Ok(ICloudMail::with_configs(store, row.id, &row.address, imap, smtp)?.for_imap(auth))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_defaults_use_distinct_microsoft_submission_hosts_and_bridge_loopback() {
        assert_eq!(
            Preset::Microsoft
                .suggested("test@outlook.com")
                .unwrap()
                .smtp
                .host,
            "smtp-mail.outlook.com"
        );
        assert_eq!(
            Preset::Microsoft
                .suggested("test@example.com")
                .unwrap()
                .smtp
                .host,
            "smtp.office365.com"
        );
        let bridge = Preset::Bridge.suggested("test@proton.me").unwrap();
        assert_eq!(
            (
                bridge.imap.host.as_str(),
                bridge.imap.port,
                bridge.smtp.port
            ),
            ("127.0.0.1", 1143, 1025)
        );
        assert_eq!(Preset::for_address("test@yahoo.com"), Preset::Yahoo);
    }
}
