//! Public desktop-client PKCE and delegated Exchange Online IMAP/SMTP access.
use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use url::Url;

use crate::auth::{AccountStore, AuthError, LOOPBACK_TIMEOUT, Tokens, loopback, now_epoch};

const AUTH: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const TOKEN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const SCOPE: &str = "offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send";

pub trait AccessToken: Send + Sync {
    fn token(&self) -> Result<String>;
}

#[derive(Clone)]
pub struct MicrosoftOAuth {
    client_id: String,
}

impl MicrosoftOAuth {
    pub fn configured() -> Option<Self> {
        option_env!("SNAIL_MICROSOFT_CLIENT_ID").and_then(|id| Self::new(id).ok())
    }

    pub fn new(client_id: &str) -> Result<Self> {
        let id = client_id.trim();
        ensure!(
            id.len() == 36
                && id.bytes().enumerate().all(|(index, byte)| {
                    if matches!(index, 8 | 13 | 18 | 23) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_hexdigit()
                    }
                }),
            "Enter the Microsoft Entra application (client) ID."
        );
        Ok(Self {
            client_id: id.to_string(),
        })
    }

    pub(crate) fn client_id(&self) -> &str {
        &self.client_id
    }

    fn authorize_url(&self, address: &str, redirect: &str, state: &str, challenge: &str) -> Url {
        let mut url = Url::parse(AUTH).unwrap();
        url.query_pairs_mut().extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("response_type", "code"),
            ("response_mode", "query"),
            ("redirect_uri", redirect),
            ("scope", SCOPE),
            ("state", state),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
            ("login_hint", address),
            ("prompt", "select_account"),
        ]);
        url
    }

    pub fn authorize(&self, address: &str, cancel: &AtomicBool) -> Result<Tokens> {
        let (params, redirect, verifier) = loopback(
            cancel,
            LOOPBACK_TIMEOUT,
            "localhost",
            "Microsoft",
            |redirect, state, challenge| {
                self.authorize_url(address, redirect, state, challenge)
                    .into()
            },
        )?;
        if let Some(error) = params.get("error") {
            return Err(oauth_error(error).into());
        }
        let code = params
            .get("code")
            .context("Microsoft did not return an authorization code.")?;
        self.exchange(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
        ])
    }

    fn refresh(&self, token: &str) -> Result<Tokens> {
        self.exchange(&[("grant_type", "refresh_token"), ("refresh_token", token)])
    }

    fn exchange(&self, fields: &[(&str, &str)]) -> Result<Tokens> {
        let mut form = vec![("client_id", self.client_id.as_str()), ("scope", SCOPE)];
        form.extend_from_slice(fields);
        let response = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .post(TOKEN)
            .form(&form)
            .send()?;
        if !response.status().is_success() {
            if response.status().is_server_error() || response.status().as_u16() == 429 {
                anyhow::bail!("Microsoft's sign-in service is temporarily unavailable.");
            }
            #[derive(Deserialize)]
            struct Rejected {
                error: String,
            }
            let code = response
                .json::<Rejected>()
                .map(|body| body.error)
                .unwrap_or_default();
            return Err(oauth_error(&code).into());
        }
        #[derive(Deserialize)]
        struct Issued {
            access_token: String,
            refresh_token: Option<String>,
            expires_in: u64,
        }
        let issued: Issued = response.json()?;
        ensure!(
            !issued.access_token.is_empty() && !issued.access_token.chars().any(char::is_control),
            "Microsoft did not issue a usable mail access token."
        );
        Ok(Tokens {
            access_token: issued.access_token,
            refresh_token: issued.refresh_token.filter(|token| !token.is_empty()),
            scope: SCOPE.into(),
            token_type: "Bearer".into(),
            expires_at: now_epoch().saturating_add(issued.expires_in),
        })
    }
}

fn oauth_error(code: &str) -> AuthError {
    match code {
        "invalid_client" | "unauthorized_client" | "invalid_scope" => {
            AuthError::MicrosoftClientMissing
        }
        "invalid_grant" | "interaction_required" | "login_required" => {
            AuthError::MicrosoftSignInRequired
        }
        _ => AuthError::MicrosoftPolicy,
    }
}

pub(crate) struct SavedToken {
    pub accounts: Arc<AccountStore>,
    pub oauth: MicrosoftOAuth,
    pub address: String,
    pub cached: Mutex<Option<Tokens>>,
}

impl AccessToken for SavedToken {
    fn token(&self) -> Result<String> {
        let mut cached = self.cached.lock().unwrap();
        if let Some(tokens) = cached
            .as_ref()
            .filter(|tokens| tokens.expires_at > now_epoch() + 90)
        {
            return Ok(tokens.access_token.clone());
        }
        let refresh = self
            .accounts
            .imap_secret("microsoft", &self.address)
            .map_err(|_| {
                AuthError::KeychainUnavailable("Microsoft credentials could not be read".into())
            })?
            .ok_or(AuthError::MicrosoftSignInRequired)?;
        let tokens = self.oauth.refresh(&refresh)?;
        if let Some(new_refresh) = &tokens.refresh_token {
            self.accounts
                .set_imap_secret("microsoft", &self.address, new_refresh)
                .map_err(|_| {
                    AuthError::KeychainUnavailable(
                        "Microsoft credentials could not be saved".into(),
                    )
                })?;
        }
        let access = tokens.access_token.clone();
        *cached = Some(tokens);
        Ok(access)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_authorization_requests_pkce_and_both_delegated_mail_scopes() {
        let oauth = MicrosoftOAuth::new("63cbf5e5-b329-4121-887a-37a14217c774").unwrap();
        let url = oauth.authorize_url(
            "mail@example.test",
            "http://localhost:54321/oauth2callback",
            "nonce",
            "challenge",
        );
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs["scope"], SCOPE);
        assert_eq!(pairs["state"], "nonce");
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["login_hint"], "mail@example.test");
        assert!(!pairs.contains_key("client_secret"));
        assert_eq!(url.host_str(), Some("login.microsoftonline.com"));
    }
}
