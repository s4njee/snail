//! Explicit server-side folder and label management. The cache changes only after server success.
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use base64::{
    Engine, alphabet,
    engine::{GeneralPurpose, GeneralPurposeConfig},
};
use snail_core::store::{AccountRow, MailboxRow, Store};

use crate::{
    auth::AccountStore,
    icloud_mail::ICloudMail,
    sync::{GmailAccount, GoogleTokens},
};

#[derive(Clone)]
pub enum Edit {
    Create { name: String },
    Rename { folder: MailboxRow, name: String },
    Delete { folder: MailboxRow },
}
impl Edit {
    fn validate(&self, account: &AccountRow) -> Result<()> {
        if let Self::Rename { folder, .. } | Self::Delete { folder } = self {
            ensure!(
                folder.account_id == account.id,
                "Choose a folder from this account."
            );
            ensure!(
                matches!(folder.kind.as_str(), "other" | "label")
                    || account.kind == "local" && folder.kind == "archive",
                "Built-in folders can’t be renamed or deleted here."
            );
        }
        if let Self::Create { name } | Self::Rename { name, .. } = self {
            ensure!(
                !name.trim().is_empty() && name.len() <= 250 && !name.chars().any(char::is_control),
                "Enter a folder or label name without control characters."
            );
        }
        Ok(())
    }
}

pub fn apply(
    store: Arc<Store>,
    accounts: Arc<AccountStore>,
    account: &AccountRow,
    edit: Edit,
) -> Result<()> {
    edit.validate(account)?;
    match account.kind.as_str() {
        "gmail" => {
            let oauth = accounts
                .google_client()?
                .context("Reconnect Gmail before managing labels.")?;
            let provider = GmailAccount::new(
                account,
                GoogleTokens::new(oauth, accounts, &account.address),
            )?;
            provider.change_label(&store, edit)?;
        }
        "icloud" => {
            let password = accounts
                .icloud_app_password(&account.address)?
                .context("Reconnect iCloud before managing folders.")?;
            let username = accounts
                .icloud_imap_username(&account.address)?
                .unwrap_or_else(|| account.address.clone());
            let endpoints = crate::icloud_imap::discover_endpoints(&account.address)?;
            ICloudMail::new(
                store,
                account.id,
                &account.address,
                &endpoints,
                &username,
                &password,
            )?
            .change_mailbox(edit)?;
        }
        "imap" | "microsoft" => {
            crate::imap_account::open(store, accounts, account)?.change_mailbox(edit)?
        }
        "local" => match edit {
            Edit::Create { name } => {
                store.local_folder(&name, chrono::Utc::now().timestamp())?;
            }
            Edit::Rename { folder, name } => store.rename_local_folder(&folder, &name)?,
            Edit::Delete { folder } => store.delete_local_folder(&folder)?,
        },
        _ => anyhow::bail!("This account does not have server mailboxes."),
    }
    Ok(())
}

/// Whether a mailbox is pulled on its own and so can be switched off. A tag, or a Gmail label
/// read over IMAP, comes with the messages that carry it.
pub fn synced(account_kind: &str, mailbox_kind: &str) -> bool {
    mailbox_kind != "tag" && (mailbox_kind != "label" || account_kind == "gmail")
}

fn imap_base64() -> GeneralPurpose {
    GeneralPurpose::new(
        &alphabet::Alphabet::new(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,",
        )
        .unwrap(),
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    )
}

/// IMAP4rev1 mailbox names use modified UTF-7 (RFC 3501 §5.1.3).
pub fn imap_wire_name(name: &str) -> String {
    let mut out = String::new();
    let mut run = Vec::new();
    let flush = |run: &mut Vec<u8>, out: &mut String| {
        if !run.is_empty() {
            out.push('&');
            out.push_str(&imap_base64().encode(&run));
            out.push('-');
            run.clear();
        }
    };
    for ch in name.chars() {
        if ch.is_ascii() {
            flush(&mut run, &mut out);
            out.push(ch);
            if ch == '&' {
                out.push('-');
            }
        } else {
            let mut bytes = [0; 2];
            for unit in ch.encode_utf16(&mut bytes) {
                run.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

pub fn display_imap_name(wire: &str) -> String {
    let mut input = wire;
    let mut out = String::new();
    while let Some((before, candidate)) = input.split_once('&') {
        out.push_str(before);
        let Some((encoded, rest)) = candidate.split_once('-') else {
            out.push('&');
            out.push_str(candidate);
            return out;
        };
        if encoded.is_empty() {
            out.push('&');
        } else if let Ok(bytes) = imap_base64().decode(encoded)
            && bytes.len().is_multiple_of(2)
        {
            let units = bytes
                .chunks_exact(2)
                .map(|b| u16::from_be_bytes([b[0], b[1]]))
                .collect::<Vec<_>>();
            if let Ok(decoded) = String::from_utf16(&units) {
                out.push_str(&decoded);
            } else {
                out.push('&');
                out.push_str(encoded);
                out.push('-');
            }
        } else {
            out.push('&');
            out.push_str(encoded);
            out.push('-');
        }
        input = rest;
    }
    out.push_str(input);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn international_folder_names_round_trip() {
        for name in ["Projects/旅行", "Work & Home", "Projet/été 😺", "INBOX"] {
            assert_eq!(display_imap_name(&imap_wire_name(name)), name);
        }
        assert_eq!(imap_wire_name("台北"), "&U,BTFw-");
    }
}
