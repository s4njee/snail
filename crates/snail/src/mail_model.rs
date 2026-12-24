//! Mail reads for the shell (plan.md E5). A **model**, not a view: it is the only module in the app
//! crate that touches the store, which is what keeps `store::tests::no_view_module_reaches_the_store`
//! honest.
//!
//! The shell runs list and reading snapshots on the background executor with a generation guard;
//! no SQLite or MIME parsing is performed while GPUI is drawing the mailbox (E5.12).

use snail_ui::words::tr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use snail_core::mime::{BodyPreference, ParsedMessage};
use snail_core::months::{self, Coverage, YearMonth};
use snail_core::pgp::{KeyRing, KeySummary, VerificationState};
use snail_core::pgp_mime::CryptoEnvelope;
use snail_core::store::Store;
use snail_services::pgp::PassphraseManager;
use snail_services::pgp::{DiscoveryResult, WkdClient};
use snail_services::secrets::KeyringStore;

// The shell sees these through the model, so it never names the store.
pub use snail_core::store::Tag;
pub use snail_core::store::{
    AccountRow, AlertAction, BlockedSender, BookContact, ContactAccess, ContactImport,
    ContactSyncState, Correspondent, CountScope, DraftEncryption, MailSort, MailboxRow,
    MessageHygiene, MessageRow, SavedSearch, SearchHit, SearchQuery, SmartMailbox, StuckSend,
    Template,
};

/// An address the user can send from (backlogv2 S7.2), and the account that sends it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FromAddress {
    pub account: i64,
    pub address: String,
    pub name: Option<String>,
    pub reply_to: Option<String>,
}

#[derive(Clone)]
pub struct MailModel {
    store: Arc<Store>,
    pgp: Arc<Mutex<KeyRing>>,
    pgp_passphrases: Arc<PassphraseManager>,
    smime: Arc<Mutex<snail_services::smime::IdentityStore>>,
}

pub struct CryptoReading {
    pub state: VerificationState,
    /// Decrypted RFC822/MIME entity. This value exists in task/UI memory only and never reaches
    /// `Store`, `Cache`, draft autosave, or FTS.
    pub plaintext: Option<Vec<u8>>,
}

pub struct MailListSnapshot {
    pub mailboxes: Vec<MailboxRow>,
    pub account_names: std::collections::HashMap<i64, String>,
    pub selected_mailbox: usize,
    pub rows: Vec<MessageRow>,
    pub rolled_back: usize,
    pub send_failed: i64,
    /// Messages the outbox will not send by itself.
    pub stuck_sends: Vec<StuckSend>,
    pub send_pending: i64,
    pub followup_enabled: bool,
    pub tags: std::collections::HashMap<i64, Vec<Tag>>,
}

pub struct MailReadingSource {
    pub row: MessageRow,
    pub raw: Vec<u8>,
    pub parsed: ParsedMessage,
    pub thread: Vec<MessageRow>,
    pub sender_warning: Option<snail_core::privacy::SenderWarning>,
    pub sender_contact: Option<SenderContact>,
    pub smime: snail_services::smime::Status,
    /// Who asked for a read receipt that has not been answered yet.
    pub receipt: Option<String>,
}

pub struct SenderContact {
    pub address: String,
    pub header_name: Option<String>,
    pub account: Option<AccountRow>,
    pub access: Option<ContactAccess>,
    pub saved: Option<snail_core::contacts::Contact>,
    pub photo: Option<(f32, f32, Vec<u8>)>,
}

impl SenderContact {
    pub fn name(&self) -> Option<&str> {
        self.saved
            .as_ref()
            .and_then(|saved| saved.name.as_deref())
            .or(self.header_name.as_deref())
    }
}

impl MailModel {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            pgp: Arc::new(Mutex::new(KeyRing::new())),
            pgp_passphrases: Arc::new(PassphraseManager::with_keychain(Arc::new(
                KeyringStore::new(),
            ))),
            smime: Arc::default(),
        }
    }

    pub fn import_smime(
        &self,
        path: &Path,
        password: Option<String>,
    ) -> anyhow::Result<snail_services::smime::Certificate> {
        self.smime.lock().unwrap().import_file(path, password)
    }

    pub fn smime_certificates(&self) -> Vec<snail_services::smime::Certificate> {
        self.smime.lock().unwrap().list()
    }

    pub fn clear_smime(&self) {
        self.smime.lock().unwrap().clear();
    }

    pub fn protect_smime(
        &self,
        raw: &[u8],
        from: &str,
        recipients: &[String],
        sign: bool,
        encrypt: bool,
    ) -> anyhow::Result<Vec<u8>> {
        self.smime
            .lock()
            .unwrap()
            .protect(raw, from, recipients, sign, encrypt)
    }

    pub fn display_smime(
        &self,
        raw: &[u8],
        parsed: &mut ParsedMessage,
    ) -> snail_services::smime::Status {
        let reading = self.smime.lock().unwrap().read(raw);
        set_smime_body(reading, parsed)
    }

    pub fn import_pgp_key(&self, path: &Path) -> anyhow::Result<KeySummary> {
        self.pgp.lock().unwrap().import_file(path)
    }

    /// WKD is a discovery convention, not a trust signal. The client applies the draft's DNS-only
    /// fallback rule and this import still validates the certificate binding chain.
    pub fn discover_pgp_key(&self, email: &str) -> anyhow::Result<Option<KeySummary>> {
        match WkdClient::system()?.lookup(email)? {
            DiscoveryResult::Found(bytes) => self
                .pgp
                .lock()
                .unwrap()
                .import_bytes(format!("wkd-{email}.pgp").into(), &bytes)
                .map(Some),
            DiscoveryResult::NotFound => Ok(None),
        }
    }

    pub fn pgp_keys(&self) -> Vec<KeySummary> {
        self.pgp.lock().unwrap().list()
    }

    pub fn signature_for(&self, address: Option<&str>) -> Option<String> {
        let address = address?.trim();
        if address.is_empty() {
            return None;
        }
        for account in self.store.accounts().unwrap_or_default() {
            for identity in self.store.identities(account.id).unwrap_or_default() {
                if identity.address.eq_ignore_ascii_case(address)
                    && let Some(signature) = identity.signature
                    && !signature.trim().is_empty()
                {
                    return Some(signature);
                }
            }
        }
        None
    }

    pub fn missing_pgp_encryption_keys(&self, recipients: &[String]) -> Vec<String> {
        self.pgp
            .lock()
            .unwrap()
            .missing_encryption_keys(recipients.iter().map(String::as_str), SystemTime::now())
    }

    /// Apply RFC 3156 signing and/or encryption. This is CPU work and must be called from a
    /// background executor. Missing recipient keys are checked before any message is queued.
    pub fn protect_outbound(
        &self,
        raw: &[u8],
        recipients: &[String],
        sign: bool,
        encrypt: bool,
    ) -> anyhow::Result<Vec<u8>> {
        if !sign && !encrypt {
            return Ok(raw.to_vec());
        }
        let (outer, mut entity) = snail_core::pgp_mime::split_rfc822(raw)?;
        let ring = self.pgp.lock().unwrap();
        if sign {
            let secret = ring
                .list()
                .into_iter()
                .find(|key| key.secret)
                .ok_or_else(|| anyhow::anyhow!("no secret OpenPGP key is imported"))?;
            let passphrase = self
                .pgp_passphrases
                .resolve(&secret.fingerprint)?
                .unwrap_or_default();
            let signature = ring.sign_detached(&entity, &secret.fingerprint, &passphrase)?;
            let boundary = format!("snail-signed-{:016x}", rand::random::<u64>());
            entity = snail_core::pgp_mime::multipart_signed(&entity, &signature, &boundary)?;
        }
        if encrypt {
            let missing = ring
                .missing_encryption_keys(recipients.iter().map(String::as_str), SystemTime::now());
            if !missing.is_empty() {
                anyhow::bail!("key missing for {}", missing.join(", "));
            }
            let encrypted = ring.encrypt_for(
                &entity,
                recipients.iter().map(String::as_str),
                SystemTime::now(),
            )?;
            let boundary = format!("snail-encrypted-{:016x}", rand::random::<u64>());
            entity = snail_core::pgp_mime::multipart_encrypted(&encrypted, &boundary)?;
        }
        Ok(snail_core::pgp_mime::join_rfc822(outer, &entity))
    }

    pub fn unlock_pgp_key(
        &self,
        fingerprint: &str,
        passphrase: String,
        remember: bool,
    ) -> anyhow::Result<()> {
        self.pgp_passphrases
            .unlock(fingerprint, passphrase, remember)
    }

    /// Analyze one raw message. Callers must use a background executor; intentionally no store
    /// write is performed even when decryption succeeds.
    pub fn analyze_pgp(&self, raw: &[u8]) -> CryptoReading {
        // Attached certificates are discovery candidates. `import_bytes` checks the complete
        // binding chain before they can enter the local keyring.
        for (index, attached) in snail_core::pgp_mime::attached_public_keys(raw)
            .into_iter()
            .enumerate()
        {
            let source = format!("attached-mail-key-{index}.asc").into();
            if let Err(error) = self.pgp.lock().unwrap().import_bytes(source, &attached) {
                log::warn!("ignored invalid attached OpenPGP key: {error:#}");
            }
        }

        let now = SystemTime::now();
        match snail_core::pgp_mime::envelope(raw) {
            CryptoEnvelope::None => CryptoReading {
                state: VerificationState::NotSigned,
                plaintext: None,
            },
            CryptoEnvelope::DetachedSigned { entity, signature } => CryptoReading {
                state: self.pgp.lock().unwrap().verify_detached(
                    &snail_core::pgp_mime::canonicalize_signed_entity(&entity),
                    &signature,
                    now,
                ),
                plaintext: None,
            },
            CryptoEnvelope::InlineSigned(armored) => CryptoReading {
                state: self.pgp.lock().unwrap().verify_inline(&armored, now),
                plaintext: None,
            },
            CryptoEnvelope::Encrypted(ciphertext) | CryptoEnvelope::InlineEncrypted(ciphertext) => {
                self.decrypt_pgp_payload(&ciphertext)
            }
        }
    }

    fn decrypt_pgp_payload(&self, ciphertext: &[u8]) -> CryptoReading {
        let summaries = self.pgp.lock().unwrap().list();
        if !summaries.iter().any(|key| key.secret) {
            return CryptoReading {
                state: VerificationState::Encrypted {
                    decrypted: false,
                    detail: tr("Encrypted · import the matching secret key").into(),
                },
                plaintext: None,
            };
        }

        // Unprotected secret keys work without a prompt. Protected keys use the per-session cache
        // or, when opted into previously, the OS keychain.
        if let Ok(plaintext) = self.pgp.lock().unwrap().decrypt(ciphertext, "") {
            return CryptoReading {
                state: VerificationState::Encrypted {
                    decrypted: true,
                    detail: tr("Encrypted · decrypted in memory").into(),
                },
                plaintext: Some(plaintext.as_bytes().to_vec()),
            };
        }
        let mut needs_prompt = false;
        for key in summaries.iter().filter(|key| key.secret) {
            match self.pgp_passphrases.resolve(&key.fingerprint) {
                Ok(Some(passphrase)) => {
                    if let Ok(plaintext) = self.pgp.lock().unwrap().decrypt(ciphertext, &passphrase)
                    {
                        return CryptoReading {
                            state: VerificationState::Encrypted {
                                decrypted: true,
                                detail: tr("Encrypted · decrypted in memory").into(),
                            },
                            plaintext: Some(plaintext.as_bytes().to_vec()),
                        };
                    }
                }
                Ok(None) => needs_prompt = true,
                Err(error) => log::warn!("could not read PGP passphrase from keychain: {error:#}"),
            }
        }
        CryptoReading {
            state: if needs_prompt {
                VerificationState::Encrypted {
                    decrypted: false,
                    detail: tr("Encrypted · passphrase required").into(),
                }
            } else {
                VerificationState::DecryptionFailed {
                    detail: tr("Could not decrypt this message").into(),
                }
            },
            plaintext: None,
        }
    }
    pub fn server_mailboxes(&self) -> Vec<MailboxRow> {
        self.store.mailboxes().unwrap_or_default()
    }

    pub fn change_server_mailbox(
        &self,
        accounts: Arc<snail_services::auth::AccountStore>,
        account: &snail_core::store::AccountRow,
        edit: snail_services::mailboxes::Edit,
    ) -> anyhow::Result<()> {
        snail_services::mailboxes::apply(self.store.clone(), accounts, account, edit)
    }

    /// Unread mail in every inbox: the number on the badge.
    pub fn unread_in_inboxes(&self) -> i64 {
        self.mailboxes()
            .iter()
            .filter(|mailbox| mailbox.kind == "inbox")
            .map(|mailbox| mailbox.unread)
            .sum()
    }

    pub fn mailboxes(&self) -> Vec<MailboxRow> {
        self.store.enabled_mailboxes().unwrap_or_default()
    }

    pub fn page(&self, mailbox_id: i64, limit: u32) -> Vec<MessageRow> {
        self.store.page(mailbox_id, limit, 0).unwrap_or_default()
    }

    /// Everything the list needs, fetched under the store boundary on a background thread. A
    /// mailbox may contain hundreds of thousands of rows; the resulting `Arc<Vec<_>>` is retained
    /// by the shell while `uniform_list` constructs only the visible elements.
    pub fn list_snapshot(
        &self,
        selected_mailbox: usize,
        selected_id: Option<i64>,
        group_threads: bool,
        limit: u32,
    ) -> MailListSnapshot {
        let rolled_back = self.rollback_failed_triage();
        let mailboxes = self.mailboxes();
        let selected_mailbox = selected_id
            .and_then(|id| mailboxes.iter().position(|row| row.id == id))
            .unwrap_or_else(|| selected_mailbox.min(mailboxes.len().saturating_sub(1)));
        let account_names = self
            .store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|row| match row.display_name {
                Some(name) if row.kind == "local" => (row.id, name),
                _ => (row.id, row.address),
            })
            .collect();
        let rows = match mailboxes.get(selected_mailbox) {
            Some(mailbox) if group_threads => self
                .thread_page(mailbox.id, limit)
                .into_iter()
                .filter_map(|thread| self.message(thread.newest_id))
                .collect(),
            Some(mailbox) => self.page(mailbox.id, limit),
            None => Vec::new(),
        };
        let (send_failed, send_pending) = self.send_queue();
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        let tags = self.row_tags(&ids, None);
        MailListSnapshot {
            tags,
            mailboxes,
            account_names,
            selected_mailbox,
            rows,
            rolled_back,
            send_failed,
            stuck_sends: self.store.stuck_sends().unwrap_or_default(),
            send_pending,
            followup_enabled: self.followup_enabled(),
        }
    }

    pub fn blocked_senders(&self) -> anyhow::Result<Vec<BlockedSender>> {
        self.store.blocked_senders()
    }

    pub fn message_hygiene(&self, id: i64) -> Option<MessageHygiene> {
        self.store.message_hygiene(id).ok().flatten()
    }

    pub fn block_sender(&self, account: i64, sender: &str, blocked: bool) -> anyhow::Result<()> {
        self.store.set_blocked_sender(account, sender, blocked)
    }

    pub fn mute_thread(&self, id: i64, muted: bool) -> anyhow::Result<()> {
        self.store.set_thread_muted(id, muted)
    }

    pub fn snooze(&self, id: i64, until: i64) -> anyhow::Result<()> {
        self.store.snooze_message(id, until, now_epoch())
    }

    pub fn cancel_snooze(&self, id: i64) -> anyhow::Result<()> {
        self.store.cancel_mail_snooze(id)
    }

    pub fn followup_enabled(&self) -> bool {
        self.store.followup_enabled().unwrap_or_default()
    }

    pub fn set_followup_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.store.set_followup_enabled(enabled)
    }

    pub fn dismiss_followup(&self, id: i64) -> anyhow::Result<()> {
        self.store.dismiss_followup(id)
    }

    pub fn edit_gmail_block_filter(
        &self,
        accounts: &snail_services::auth::AccountStore,
        sender: &BlockedSender,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<()> {
        snail_services::hygiene::edit_gmail_filter(&self.store, accounts, sender, cancel)
    }

    pub fn message(&self, id: i64) -> Option<MessageRow> {
        self.store.message(id).ok().flatten()
    }

    /// Read and parse the open message away from GPUI's render thread. HTML shaping still happens
    /// in the window context, but disk, SQLite and MIME work do not.
    pub fn reading_source(&self, id: i64, preference: BodyPreference) -> Option<MailReadingSource> {
        let row = self.message(id)?;
        let raw = self.raw(id)?;
        let mut parsed = snail_core::mime::parse_raw_with_preference(&raw, preference).ok()?;
        let sender_warning = self.sender_warning(id, &raw);
        let sender_contact = row
            .from_addr
            .as_deref()
            .and_then(|address| self.sender_contact(id, address, row.from_name.clone()));
        let receipt = self.receipt_request(id, &raw, &parsed);
        let smime = self.display_smime(&raw, &mut parsed);
        let thread = self
            .thread_id_of(id)
            .and_then(|thread| self.store.visible_thread_messages(thread, id).ok())
            .unwrap_or_default();
        Some(MailReadingSource {
            row,
            raw,
            parsed,
            thread,
            sender_warning,
            sender_contact,
            smime,
            receipt,
        })
    }

    /// Who to offer a read receipt to (S7.8). Mail the user sent, junk, and requests already
    /// answered are never offered.
    fn receipt_request(&self, id: i64, raw: &[u8], parsed: &ParsedMessage) -> Option<String> {
        let to = snail_core::receipt::requested_by(raw)?;
        let key = parsed.message_id.as_deref()?;
        let mailbox = self.mailbox_of(id)?;
        let kind = self
            .mailboxes()
            .into_iter()
            .find(|row| row.id == mailbox)?
            .kind;
        let mine = parsed
            .from_addr
            .as_deref()
            .is_none_or(|from| self.sender_id(Some(from)).is_some());
        if mine || matches!(kind.as_str(), "junk" | "trash" | "sent" | "drafts") {
            return None;
        }
        // Asked before the answer is known, a failed read must not offer it twice.
        (!self.store.receipt_answered(key).unwrap_or(true)).then_some(to)
    }

    /// Send the read receipt the user chose to send, or record that they said no.
    pub fn answer_receipt(&self, id: i64, to: &str, send: bool) -> anyhow::Result<()> {
        let parsed = self
            .parsed(id)
            .ok_or_else(|| anyhow::anyhow!("The message is no longer here."))?;
        let key = parsed.message_id.clone().unwrap_or_default();
        let outgoing = if send {
            let from = self
                .from_for_message(self.account_of(id), &parsed)
                .ok_or_else(|| anyhow::anyhow!("No account can send it."))?;
            let account = self
                .sender_id(Some(&from))
                .ok_or_else(|| anyhow::anyhow!("No account can send it."))?;
            let name = self
                .from_addresses()
                .into_iter()
                .find(|choice| choice.address.eq_ignore_ascii_case(&from))
                .and_then(|choice| choice.name);
            let raw =
                snail_core::receipt::answer(&parsed, name.as_deref(), &from, to, now_epoch())?;
            Some((raw, account))
        } else {
            None
        };
        if self.store.answer_receipt(&key, send, now_epoch())?
            && let Some((raw, account)) = outgoing
        {
            self.enqueue_send_for(&raw, account)
                .ok_or_else(|| anyhow::anyhow!("The receipt could not be queued."))?;
        }
        Ok(())
    }

    pub fn templates(&self) -> Vec<Template> {
        self.store.templates().unwrap_or_default()
    }

    pub fn save_template(&self, subject: &str, body: &str, rich: bool) -> anyhow::Result<bool> {
        self.store.save_template(subject, body, rich)
    }

    pub fn delete_template(&self, id: i64) -> anyhow::Result<()> {
        self.store.delete_template(id)
    }

    pub fn sender_warning(
        &self,
        id: i64,
        raw: &[u8],
    ) -> Option<snail_core::privacy::SenderWarning> {
        self.store
            .is_received_gmail(id)
            .ok()
            .filter(|trusted| *trusted)?;
        snail_core::privacy::gmail_sender_warning(raw)
    }

    pub fn sender_contact(
        &self,
        id: i64,
        address: &str,
        header_name: Option<String>,
    ) -> Option<SenderContact> {
        snail_core::contacts::email_key(address)?;
        let account = self
            .store
            .message_account(id)
            .ok()
            .flatten()
            .and_then(|account| {
                self.store
                    .accounts()
                    .ok()?
                    .into_iter()
                    .find(|row| row.id == account)
            });
        let access = account.as_ref().and_then(|account| {
            self.store
                .contact_sync_state(account.id)
                .ok()?
                .google_access
        });
        let mut saved = account
            .as_ref()
            .and_then(|account| self.store.saved_contact(account.id, address).ok().flatten());
        let photo = saved
            .as_mut()
            .and_then(|saved| saved.photo.take())
            .and_then(|bytes| contact_photo(&bytes));
        let header_name = header_name
            .as_deref()
            .and_then(snail_core::contacts::field_text);
        Some(SenderContact {
            address: address.trim().into(),
            header_name,
            account,
            access,
            saved,
            photo,
        })
    }

    pub fn add_sender_contact(
        &self,
        account: &AccountRow,
        address: &str,
        name: Option<&str>,
    ) -> anyhow::Result<snail_core::contacts::Contact> {
        let accounts = snail_services::auth::AccountStore::new(
            self.store.clone(),
            Arc::new(KeyringStore::new()),
        );
        snail_services::contacts::add_contact(&accounts, account, address, name)
    }

    /// Parse a message's cached raw MIME. `None` means the cache file is gone (re-fetch is E2.3).
    pub fn parsed_with_preference(
        &self,
        id: i64,
        preference: BodyPreference,
    ) -> Option<ParsedMessage> {
        let raw = self.store.raw_bytes(id).ok().flatten()?;
        snail_core::mime::parse_raw_with_preference(&raw, preference).ok()
    }

    /// The cached raw MIME bytes, for resolving inline `cid:` images (E6.8).
    pub fn indexed_message(&self, token: &str) -> anyhow::Result<Option<i64>> {
        self.store.desktop_search_message(token)
    }

    pub fn raw(&self, id: i64) -> Option<Vec<u8>> {
        self.store.raw_bytes(id).ok().flatten()
    }

    /// Parse a cached message for reply/forward derivation (E7.4).
    pub fn parsed(&self, id: i64) -> Option<ParsedMessage> {
        snail_core::mime::parse_raw(&self.raw(id)?).ok()
    }

    /// The first mail account's address (not local imports or calendars, nor a calendar-only
    /// server), to exclude the user from a reply-all.
    pub fn first_account_address(&self) -> Option<String> {
        self.store
            .accounts()
            .ok()?
            .into_iter()
            .find(|account| !matches!(account.kind.as_str(), "local" | "caldav"))
            .map(|account| account.address)
    }

    pub fn respond_mail_alert(
        &self,
        token: &str,
        action: snail_core::store::AlertAction,
    ) -> anyhow::Result<Option<snail_core::store::AlertResponse>> {
        self.store.respond_to_mail_alert(token, action, now_epoch())
    }

    pub fn reply_to_mail_alert(
        &self,
        sender: &str,
        raw_hash: &str,
    ) -> anyhow::Result<snail_core::compose::Draft> {
        use anyhow::Context as _;
        let raw = self
            .store
            .cache()
            .get(raw_hash)?
            .context("The original message is no longer downloaded.")?;
        let parsed = snail_core::mime::parse_raw(&raw)?;
        let account = self.sender_id(Some(sender));
        let mut draft = self.reply_draft(account, &parsed, false, None);
        self.complete_sender(&mut draft);
        anyhow::ensure!(
            !draft.to.is_empty(),
            "This message doesn’t have a reply address."
        );
        Ok(draft)
    }

    pub fn mail_alert_token(&self, message: i64) -> Option<String> {
        self.store.mail_alert_token(message).ok().flatten()
    }

    /// Apply a triage action optimistically and queue it (E8.4). Returns the op id for undo.
    pub fn triage(
        &self,
        message_id: i64,
        action: &snail_core::triage::TriageAction,
    ) -> Option<i64> {
        let now = now_epoch();
        let key = format!(
            "{}:{}:{:032x}",
            action.operation(),
            message_id,
            rand::random::<u128>()
        );
        self.store.apply_triage(message_id, action, &key, now).ok()
    }

    pub fn mark_matching_read(
        &self,
        criteria: &snail_core::store::SearchQuery,
    ) -> anyhow::Result<Vec<i64>> {
        let ids = self.store.unread_matching(criteria)?;
        self.store.mark_read_many(
            &ids,
            &format!("mark-all:{:032x}", rand::random::<u128>()),
            now_epoch(),
        )
    }

    /// Undo a triage op (E8.5): restore the row and cancel or invert the queued op.
    pub fn undo_triage(&self, op_id: i64) -> bool {
        self.store.undo_triage(op_id, now_epoch()).unwrap_or(false)
    }

    pub fn undo_ops(&self, operations: &[i64]) -> anyhow::Result<()> {
        self.store.undo_mail_operations(operations, now_epoch())
    }

    /// Put back any triage op the provider rejected (E8.4); returns how many were rolled back.
    pub fn rollback_failed_triage(&self) -> usize {
        self.store.rollback_failed_triage(now_epoch()).unwrap_or(0)
    }

    /// Fix previews stored with CSS in them (once per store). Run off the main thread.
    pub fn repair_previews(&self) -> usize {
        self.store.repair_html_previews().unwrap_or_else(|error| {
            log::warn!("preview repair failed: {error:#}");
            0
        })
    }

    /// The mailbox a message is filed in, to open it from a notification.
    pub fn account_of(&self, id: i64) -> Option<i64> {
        self.store.message_account(id).ok().flatten()
    }

    pub fn is_flagged(&self, id: i64) -> bool {
        self.store.message_flagged(id).unwrap_or(false)
    }

    /// The account that folders on this computer belong to.
    pub fn local_mail_account(&self) -> Option<snail_core::store::AccountRow> {
        let id = self.store.local_calendar_account(now_epoch()).ok()?;
        let rows = self.store.accounts().ok()?;
        rows.into_iter().find(|row| row.id == id)
    }

    pub fn is_local_account(&self, account: i64) -> bool {
        self.store.is_local_account(account).unwrap_or(false)
    }

    pub fn has_local_mail(&self) -> bool {
        self.store.has_local_mail().unwrap_or(false)
    }

    /// The folder for mail that is moved to this computer before there is any.
    pub fn saved_mail_folder(&self) -> anyhow::Result<MailboxRow> {
        use anyhow::Context as _;
        let id = self.store.local_folder("Saved", now_epoch())?;
        self.store
            .mailboxes()?
            .into_iter()
            .find(|row| row.id == id)
            .context("The folder was not made.")
    }

    /// Move messages to a folder of any account, or copy them there. Returns the operations, for
    /// Undo.
    pub fn move_to_folder(
        &self,
        ids: &[i64],
        folder: MailboxRow,
        source: Option<i64>,
        copy: bool,
    ) -> anyhow::Result<Vec<i64>> {
        if source == Some(folder.id) {
            return Ok(Vec::new());
        }
        let mut ops = Vec::new();
        for &id in ids {
            let here = self.account_of(id) == Some(folder.account_id);
            if here && copy && folder.kind == "label" {
                ops.extend(self.triage(
                    id,
                    &snail_core::triage::TriageAction::Tag {
                        tag: folder.id,
                        on: true,
                    },
                ));
            } else if copy || !here {
                ops.extend(
                    self.store
                        .transfer_message(id, &folder, !copy, now_epoch())?,
                );
            } else if self.mailbox_of(id) != Some(folder.id) {
                ops.extend(self.triage(
                    id,
                    &snail_core::triage::TriageAction::MoveTo {
                        target: folder.id,
                        source,
                    },
                ));
            }
        }
        Ok(ops)
    }

    /// Tags to show on these rows. The one whose list is open says nothing new.
    pub fn row_tags(
        &self,
        ids: &[i64],
        open: Option<i64>,
    ) -> std::collections::HashMap<i64, Vec<Tag>> {
        let mut tags = self.store.message_tags(ids).unwrap_or_default();
        for list in tags.values_mut() {
            list.retain(|tag| Some(tag.id) != open);
        }
        tags
    }

    /// The account's tags, each with whether all of these messages have it; the messages that
    /// belong to the account; and whether new tags can be made here.
    #[allow(clippy::type_complexity)]
    pub fn tag_choices(
        &self,
        account: i64,
        messages: &[i64],
    ) -> anyhow::Result<(Vec<i64>, Vec<(Tag, bool)>, bool)> {
        let messages: Vec<i64> = messages
            .iter()
            .copied()
            .filter(|id| self.account_of(*id) == Some(account))
            .collect();
        let on = self.store.message_tags(&messages)?;
        let tags = self
            .store
            .tags(account)?
            .into_iter()
            .map(|tag| {
                let everywhere = messages.iter().all(|id| {
                    on.get(id)
                        .is_some_and(|tags| tags.iter().any(|other| other.key == tag.key))
                });
                (tag, everywhere)
            })
            .collect();
        let gmail = self
            .store
            .accounts()?
            .iter()
            .any(|row| row.id == account && row.kind == "gmail");
        Ok((messages, tags, !gmail))
    }

    pub fn tag(&self, account: i64, id: i64) -> Option<Tag> {
        self.store
            .tags(account)
            .ok()?
            .into_iter()
            .find(|tag| tag.id == id)
    }

    pub fn new_tag(&self, account: i64, name: &str) -> anyhow::Result<Tag> {
        use anyhow::Context as _;
        let keyword = snail_core::tags::keyword(name)
            .context("Use at least one letter or digit from A to Z for a tag.")?;
        let id = self.store.ensure_tag(account, &keyword)?;
        self.tag(account, id).context("The tag was not made.")
    }

    /// Put a tag on messages of one account, or take it off. Returns the operations, for Undo.
    pub fn set_tag(
        &self,
        account: i64,
        messages: &[i64],
        tag: &Tag,
        on: bool,
    ) -> anyhow::Result<Vec<i64>> {
        let id = if tag.id == 0 {
            self.store.ensure_tag(account, &tag.key)?
        } else {
            tag.id
        };
        let had = self.store.message_tags(messages)?;
        Ok(messages
            .iter()
            .filter(|message| {
                self.account_of(**message) == Some(account)
                    && had
                        .get(message)
                        .is_some_and(|tags| tags.iter().any(|tag| tag.id == id))
                        != on
            })
            .filter_map(|message| {
                self.triage(
                    *message,
                    &snail_core::triage::TriageAction::Tag { tag: id, on },
                )
            })
            .collect())
    }

    pub fn mailbox_of(&self, message_id: i64) -> Option<i64> {
        self.store.message_mailbox(message_id).ok().flatten()
    }

    pub fn draft_to_resume(
        &self,
        id: i64,
    ) -> Option<(snail_core::compose::Draft, String, Option<DraftEncryption>)> {
        let folder = self.mailbox_of(id)?;
        let account = self
            .mailboxes()
            .into_iter()
            .find(|row| row.id == folder && row.kind == "drafts")?
            .account_id;
        let addresses = self.account_addresses(account);
        let raw = self.raw(id)?;
        let parsed = snail_core::mime::parse_raw(&raw).ok()?;
        let mut draft = snail_core::compose::resume(&parsed, &raw);
        let kept = draft
            .from_addr
            .filter(|from| addresses.iter().any(|own| own.eq_ignore_ascii_case(from)));
        draft.from_addr = Some(kept.or_else(|| addresses.first().cloned())?);
        let private = self.store.draft_encryption(id).ok()?;
        Some((draft, snail_core::cache::hash_bytes(&raw), private))
    }

    pub fn thread_id_of(&self, message_id: i64) -> Option<i64> {
        self.store.thread_id_of(message_id).ok().flatten()
    }

    /// One row per thread, for the "group by thread" list (E8.3).
    pub fn thread_page(&self, mailbox_id: i64, limit: u32) -> Vec<snail_core::store::ThreadRow> {
        self.store
            .thread_page(mailbox_id, limit)
            .unwrap_or_default()
    }

    /// Provider contacts and harvested addresses for the active compose account.
    pub fn suggest_contacts(
        &self,
        sender: Option<&str>,
        prefix: &str,
        limit: u32,
    ) -> Vec<snail_core::store::ContactRow> {
        let Some(account_id) = self.sender_id(sender).or_else(|| self.first_account_id()) else {
            return Vec::new();
        };
        self.store
            .suggest_contacts(account_id, prefix, limit)
            .unwrap_or_default()
    }

    /// A year's twelve month counts, each month's local coverage, and the years the picker can
    /// step through (E21.2/E21.3). Runs on the background executor.
    pub fn year_stats(&self, year: i32, scope: CountScope, tz: chrono_tz::Tz) -> YearStats {
        let boundaries = months::month_boundaries(year, tz);
        let counts = self
            .store
            .mail_counts(&boundaries, &scope)
            .unwrap_or_else(|_| vec![0; 12]);
        let complete_since = self
            .store
            .complete_since(scope.account_id, LOCAL_WINDOW_SECS)
            .ok()
            .flatten();
        let coverage = boundaries
            .windows(2)
            .map(|range| match complete_since {
                Some(since) => months::coverage(range[0], range[1], since),
                None => Coverage::Complete,
            })
            .collect();
        let years = self
            .store
            .mail_date_bounds(&scope)
            .ok()
            .flatten()
            .map(|(oldest, newest)| {
                (
                    months::month_of(oldest, tz).year,
                    months::month_of(newest, tz).year,
                )
            });
        YearStats {
            year,
            counts,
            coverage,
            years,
        }
    }

    /// Everything the month rail shows (E21.5): mail per day, the top correspondents, and the
    /// month's calendar events with who was at them. Runs on the background executor.
    pub fn month_detail(
        &self,
        month: YearMonth,
        scope: CountScope,
        tz: chrono_tz::Tz,
    ) -> MonthDetail {
        let days = self
            .store
            .mail_counts(&months::day_boundaries(month, tz), &scope)
            .unwrap_or_default();
        let (start, end) = months::month_range(month, tz);
        let people = self
            .store
            .top_correspondents(start, end, &scope, 8)
            .unwrap_or_default();
        let events = self.month_events(month, start, end, tz);
        MonthDetail {
            month,
            days,
            people,
            events,
        }
    }

    /// The month's event occurrences, expanded the same way the calendar expands them.
    fn month_events(
        &self,
        month: YearMonth,
        start: i64,
        end: i64,
        tz: chrono_tz::Tz,
    ) -> Vec<MonthEvent> {
        let Some(first) = snail_ui::calendar::CivilDate::new(month.year, month.month, 1) else {
            return Vec::new();
        };
        let plan = snail_ui::calendar::range_plan(snail_ui::calendar::CalendarView::Month, first);
        let calendar = crate::calendar_model::CalendarModel::new(self.store.clone());
        let Ok(load) = calendar.load(plan, tz.name(), true) else {
            return Vec::new();
        };
        let mut events: Vec<MonthEvent> = load
            .occurrences
            .into_iter()
            .filter(|event| event.occurrence_start_utc >= start && event.occurrence_start_utc < end)
            .map(|event| {
                let attendees = self
                    .store
                    .attendees_for_event(event.event_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|attendee| !attendee.is_self)
                    .map(|attendee| attendee.email)
                    .collect();
                MonthEvent {
                    title: event.title,
                    start: event.occurrence_start_utc,
                    attendees,
                }
            })
            .collect();
        events.sort_by_key(|event| event.start);
        events
    }

    /// Whether local mail for `[start, end)` is complete, partial or not downloaded (E21.4).
    pub fn coverage_for(&self, start: i64, end: i64, account_id: Option<i64>) -> Coverage {
        match self
            .store
            .complete_since(account_id, LOCAL_WINDOW_SECS)
            .ok()
            .flatten()
        {
            Some(since) => months::coverage(start, end, since),
            None => Coverage::Complete,
        }
    }

    /// `gmail`, `icloud` or `local`, for choosing what a remote action can offer.
    pub fn account_kind(&self, account_id: i64) -> Option<String> {
        self.store
            .accounts()
            .ok()?
            .into_iter()
            .find(|account| account.id == account_id)
            .map(|account| account.kind)
    }

    /// Full-text search, local only (E9.1/E9.5). Runs on the background executor in the shell.
    pub fn search(&self, query: &snail_core::store::SearchQuery, limit: u32) -> Vec<SearchHit> {
        if query.sort == snail_core::store::MailSort::Size {
            let _ = self.store.index_message_sizes();
        }
        self.store.search(query, limit).unwrap_or_default()
    }

    /// Translate the parsed UI query into the store's criteria (the two crates do not depend on
    /// each other, so the bin is where they meet).
    pub fn search_criteria(query: &snail_ui::search::Query) -> snail_core::store::SearchQuery {
        snail_core::store::SearchQuery {
            terms: query.terms.clone(),
            phrases: query.phrases.clone(),
            from: query.from.clone(),
            to: query.to.clone(),
            subject: query.subject.clone(),
            mailbox: query.mailbox.clone(),
            unread: query.unread,
            starred: query.starred,
            has_attachment: query.has_attachment,
            after: query.after,
            before: query.before,
            mailbox_id: None,
            ..Default::default()
        }
    }

    pub fn saved_searches(&self) -> Vec<SavedSearch> {
        self.store.saved_searches().unwrap_or_default()
    }

    pub fn save_search(&self, name: &str, query: &str) -> anyhow::Result<()> {
        self.store.save_search(name, query)
    }

    pub fn delete_saved_search(&self, id: i64) -> anyhow::Result<()> {
        self.store.delete_saved_search(id)
    }

    pub fn search_suggestions(
        &self,
        context: &snail_ui::search::SuggestionContext,
        account: Option<i64>,
    ) -> Vec<snail_ui::search::Suggestion> {
        let Ok(pool) = self
            .store
            .search_suggestion_pool(&context.fragment, account)
        else {
            return Vec::new();
        };
        snail_ui::search::suggestions(context, &pool.people, &pool.subjects, &pool.mailboxes)
    }

    /// Rebuild the contacts table from the messages already on disk (E7.3).
    pub fn harvest_contacts(&self) -> Option<usize> {
        self.store.harvest_contacts(self.first_account_id()?).ok()
    }

    /// Pending send count, for the sync footer's "N changes pending" (E16.6/E7.12).
    pub fn pending_sends(&self) -> i64 {
        self.store
            .op_counts()
            .map(|counts| counts.outstanding() + counts.dead)
            .unwrap_or(0)
    }

    /// `(failed_or_dead, pending)` send counts for the sidebar footer (E7.12).
    pub fn send_queue(&self) -> (i64, i64) {
        let counts = self.store.op_counts().unwrap_or_default();
        (counts.failed + counts.dead, counts.pending)
    }

    /// Explicit retry: move failed and dead-lettered sends back to pending (E7.12).
    pub fn retry_failed_sends(&self) -> usize {
        self.store.requeue_failed_ops().unwrap_or(0)
    }

    /// The first account, for a first-cut send (E7.11 will pick by identity).
    pub fn first_account_id(&self) -> Option<i64> {
        self.store
            .accounts()
            .ok()?
            .into_iter()
            .find(|account| !matches!(account.kind.as_str(), "local" | "caldav"))
            .map(|account| account.id)
    }

    /// Autosave a draft (E7.6): the raw message goes to the cache, the row to the Drafts mailbox.
    /// Returns the message id to reuse on the next autosave.
    pub fn save_draft(
        &self,
        previous: Option<(i64, &str)>,
        sender: Option<&str>,
        raw: &[u8],
        private: Option<DraftEncryption>,
    ) -> anyhow::Result<(i64, String)> {
        let account = self
            .sender_id(sender)
            .ok_or_else(|| anyhow::anyhow!("No sending account."))?;
        self.store
            .save_draft_encrypted(account, previous, raw, private, now_epoch())
    }

    /// Discard a draft (a sent message, or an explicit delete).
    pub fn discard_draft(&self, id: i64) -> bool {
        self.store.discard_editable_draft(id).unwrap_or(false)
    }

    /// Queue an outbound message (E7.10): the raw bytes go to the cache, and the `pending_op` holds
    /// the hash so nothing large sits in SQLite. Blocked by default (after the undo window).
    pub fn senders(&self) -> Vec<snail_core::store::AccountRow> {
        self.store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| matches!(a.kind.as_str(), "gmail" | "icloud" | "imap" | "microsoft"))
            .collect()
    }

    pub fn enqueue_send(&self, raw: &[u8]) -> Option<String> {
        self.enqueue_send_as(raw, None)
    }

    /// Every address the user can send from, by account, each account's default first. An
    /// address that is an account of its own is sent by that account, not as another's alias.
    pub fn from_addresses(&self) -> Vec<FromAddress> {
        let senders = self.senders();
        let mut choices: Vec<FromAddress> = Vec::new();
        for account in &senders {
            let identities = self.store.identities(account.id).unwrap_or_default();
            let listed = identities
                .iter()
                .any(|row| row.address.eq_ignore_ascii_case(&account.address));
            let own = (!listed).then(|| FromAddress {
                account: account.id,
                address: account.address.clone(),
                name: account.display_name.clone(),
                reply_to: None,
            });
            for choice in own
                .into_iter()
                .chain(identities.into_iter().map(|row| FromAddress {
                    account: account.id,
                    address: row.address,
                    name: row.display_name,
                    reply_to: row.reply_to,
                }))
            {
                let elsewhere = senders.iter().any(|other| {
                    other.id != account.id && other.address.eq_ignore_ascii_case(&choice.address)
                });
                let seen = choices
                    .iter()
                    .any(|known| known.address.eq_ignore_ascii_case(&choice.address));
                if !elsewhere && !seen {
                    choices.push(choice);
                }
            }
        }
        choices
    }

    fn account_addresses(&self, account: i64) -> Vec<String> {
        self.from_addresses()
            .into_iter()
            .filter(|choice| choice.account == account)
            .map(|choice| choice.address)
            .collect()
    }

    /// The address new mail comes from: the first account's default.
    pub fn default_from(&self) -> Option<String> {
        self.from_addresses()
            .into_iter()
            .next()
            .map(|choice| choice.address)
            .or_else(|| self.first_account_address())
    }

    /// The From address for answering or passing on a message: the one it was sent to, else its
    /// account's default.
    pub fn from_for_message(&self, account: Option<i64>, parsed: &ParsedMessage) -> Option<String> {
        let mut own = account
            .map(|id| self.account_addresses(id))
            .unwrap_or_default();
        if own.is_empty() {
            // Mail on this computer: whichever address it was sent to.
            own.extend(self.from_addresses().into_iter().map(|from| from.address));
        }
        snail_core::compose::addressed_to(parsed, &own)
            .map(str::to_owned)
            .or_else(|| own.first().cloned())
            .or_else(|| self.default_from())
    }

    /// A reply from the address the message was sent to, that leaves the user's own addresses
    /// out of a reply-all.
    pub fn reply_draft(
        &self,
        account: Option<i64>,
        parsed: &ParsedMessage,
        all: bool,
        selection: Option<&str>,
    ) -> snail_core::compose::Draft {
        let own: Vec<String> = self
            .from_addresses()
            .into_iter()
            .map(|choice| choice.address)
            .collect();
        let mut draft = snail_core::compose::reply_selected(parsed, &own, all, selection);
        draft.from_addr = self.from_for_message(account, parsed);
        draft
    }

    /// Fill in the name and reply-to that go with the draft's From address.
    pub fn complete_sender(&self, draft: &mut snail_core::compose::Draft) {
        let Some(address) = draft.from_addr.as_deref() else {
            return;
        };
        if let Some(choice) = self
            .from_addresses()
            .into_iter()
            .find(|choice| choice.address.eq_ignore_ascii_case(address))
        {
            draft.from_name = choice.name;
            draft.reply_to = choice.reply_to;
        }
    }

    /// The account that sends mail from this address.
    pub fn sender_account(&self, address: Option<&str>) -> Option<i64> {
        self.sender_id(address)
    }

    fn sender_id(&self, sender: Option<&str>) -> Option<i64> {
        if let Some(sender) = sender {
            self.from_addresses()
                .into_iter()
                .find(|choice| choice.address.eq_ignore_ascii_case(sender))
                .map(|choice| choice.account)
        } else {
            self.first_account_id()
        }
    }

    pub fn enqueue_send_as(&self, raw: &[u8], sender: Option<&str>) -> Option<String> {
        self.enqueue_send_for(raw, self.sender_id(sender)?)
    }

    pub fn queue_compose_delivery(
        &self,
        raw: &[u8],
        sender: Option<&str>,
        draft: Option<(i64, &str)>,
        at: Option<i64>,
        subject: &str,
    ) -> anyhow::Result<()> {
        let id = self
            .sender_id(sender)
            .ok_or_else(|| anyhow::anyhow!("No sending account."))?;
        let hash = self.store.cache().put(raw)?;
        self.store
            .enqueue_delivery(id, &hash, draft, at, subject, now_epoch())
    }

    pub fn scheduled_sends(&self) -> Vec<snail_core::store::ScheduledSend> {
        self.store.scheduled_sends().unwrap_or_default()
    }

    pub fn send_again(&self, id: i64) -> bool {
        self.store.send_again(id, now_epoch()).unwrap_or(false)
    }

    /// The person says a message that may have been sent did arrive.
    pub fn confirm_sent(&self, id: i64) -> bool {
        match snail_services::outbox::confirm_sent(&self.store, id, now_epoch()) {
            Ok(()) => true,
            Err(error) => {
                log::warn!("could not settle a sent message: {error:#}");
                false
            }
        }
    }

    pub fn cancel_scheduled_send(&self, id: i64) -> bool {
        self.store
            .cancel_scheduled_send(id, now_epoch())
            .unwrap_or(false)
    }

    pub fn enqueue_send_for(&self, raw: &[u8], account_id: i64) -> Option<String> {
        let hash = self.store.cache().put(raw).ok()?;
        self.store
            .enqueue_op(&snail_core::store::NewOp {
                account_id,
                target_kind: "message".into(),
                target_id: None,
                operation: "send".into(),
                payload_json: Some(format!("{{\"raw_hash\":\"{hash}\"}}")),
                idempotency_key: format!("send:{hash}"),
                now: now_epoch(),
            })
            .ok()?;
        Some(hash)
    }

    /// Fetch a remote image, served from the content-addressed cache when it has been seen (E6.8).
    /// Runs on whatever thread calls it — the shell calls it from the background executor.
    pub fn fetch_remote_image(&self, url: &str) -> Option<Vec<u8>> {
        use snail_services::feeds::MailResourceFetcher;
        static CLIENT: std::sync::LazyLock<Option<MailResourceFetcher>> =
            std::sync::LazyLock::new(|| MailResourceFetcher::new().ok());
        if !MailResourceFetcher::allows_url(url) || snail_core::privacy::known_open_tracker(url) {
            return None;
        }
        if let Ok(Some(cached)) = self.store.cache().get_alias(url) {
            return Some(cached);
        }
        // Akamai-fronted senders (the Washington Post) reset any request with no
        // `Accept-Language`, so every one of their images failed. Send the language only — no
        // region — and accept only formats `decode_to_bgra` can read, so a CDN that negotiates
        // never answers with one it cannot (AVIF).
        let bytes = CLIENT.as_ref()?.fetch(url, &accept_language()).ok()?;
        let _ = self.store.cache().put_alias(url, &bytes);
        Some(bytes)
    }
}

/// For protected mail, display the authenticated/decrypted textual part in memory only. No
/// remote images, active HTML or decrypted attachments enter the ordinary reading/cache paths.
pub fn set_smime_body(
    reading: snail_services::smime::Reading,
    parsed: &mut ParsedMessage,
) -> snail_services::smime::Status {
    if reading.status != snail_services::smime::Status::None {
        let text = reading.content.as_deref().and_then(|data| {
            snail_core::mime::parse_raw(data)
                .ok()
                .and_then(|part| part.plain)
        });
        parsed.body = text
            .clone()
            .map_or(snail_core::mime::Body::None, snail_core::mime::Body::Text);
        parsed.plain = text;
    }
    reading.status
}

/// The `Accept-Language` sent with remote content: the user's language from the POSIX locale
/// variables (`fr_CA.UTF-8` → `fr`), else `en`. Only the language, to reveal as little as a
/// server needs.
fn accept_language() -> String {
    language_of(
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .find(|value| !value.is_empty())
            .as_deref(),
    )
}

fn language_of(locale: Option<&str>) -> String {
    locale
        .map(|locale| {
            locale
                .split(['_', '-', '.', '@'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .filter(|language| {
            (2..=3).contains(&language.len())
                && language.chars().all(|c| c.is_ascii_alphabetic())
                && language != "c"
        })
        .unwrap_or_else(|| "en".to_string())
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::store::NewIdentity;

    #[test]
    fn accept_language_is_only_the_language() {
        assert_eq!(language_of(Some("fr_CA.UTF-8")), "fr");
        assert_eq!(language_of(Some("de-DE")), "de");
        assert_eq!(language_of(Some("C")), "en");
        assert_eq!(language_of(Some("POSIX")), "en");
        assert_eq!(language_of(Some("")), "en");
        assert_eq!(language_of(None), "en");
    }

    #[test]
    fn signatures_are_resolved_per_identity_case_insensitively() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let account = store
            .insert_account("gmail", "me@example.com", Some("Me"), 0)
            .unwrap();
        store
            .insert_identity(&NewIdentity {
                account_id: account,
                address: "Alias@Example.com".into(),
                display_name: Some("Alias".into()),
                signature: Some("Regards,\nAlias".into()),
                is_default: true,
                reply_to: None,
            })
            .unwrap();
        let model = MailModel::new(store);
        assert_eq!(
            model.signature_for(Some("alias@example.COM")).as_deref(),
            Some("Regards,\nAlias")
        );
        assert_eq!(model.signature_for(Some("other@example.com")), None);
    }

    #[test]
    fn replies_come_from_the_address_the_mail_was_sent_to() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let gmail = store
            .insert_account("gmail", "me@example.com", Some("Me"), 0)
            .unwrap();
        let work = store
            .insert_account("imap", "work@example.com", None, 0)
            .unwrap();
        store
            .add_identity(
                gmail,
                "shop@example.com",
                Some("Shop"),
                Some("help@example.com"),
            )
            .unwrap();
        // An alias that is also an account is sent by that account.
        store
            .add_identity(gmail, "work@example.com", None, None)
            .unwrap();
        let model = MailModel::new(store);
        let addresses: Vec<(i64, String)> = model
            .from_addresses()
            .into_iter()
            .map(|choice| (choice.account, choice.address))
            .collect();
        assert_eq!(
            addresses,
            [
                (gmail, "me@example.com".to_string()),
                (gmail, "shop@example.com".into()),
                (work, "work@example.com".into())
            ]
        );
        assert_eq!(model.sender_id(Some("SHOP@example.com")), Some(gmail));
        assert_eq!(model.sender_id(Some("work@example.com")), Some(work));
        assert_eq!(model.sender_id(Some("nobody@example.com")), None);

        let parsed = snail_core::mime::parse_raw(
            b"From: a@example.net\r\nTo: Shop@example.com, work@example.com\r\n\
              Cc: b@example.net\r\nSubject: Hi\r\n\r\nHello\r\n",
        )
        .unwrap();
        let mut draft = model.reply_draft(Some(gmail), &parsed, true, None);
        model.complete_sender(&mut draft);
        assert_eq!(draft.from_addr.as_deref(), Some("shop@example.com"));
        assert_eq!(draft.from_name.as_deref(), Some("Shop"));
        assert_eq!(draft.reply_to.as_deref(), Some("help@example.com"));
        assert_eq!(draft.cc.len(), 1);
        assert_eq!(draft.cc[0].address, "b@example.net");
    }
}

/// How far back a freshly connected account fetches (plan.md §8 question 3): mail older than this
/// is only local if something else put it there, so months before it are "not downloaded".
pub const LOCAL_WINDOW_SECS: i64 =
    snail_services::sync::SyncOptions::DEFAULT_BACKFILL_DAYS as i64 * 86_400;

fn contact_photo(bytes: &[u8]) -> Option<(f32, f32, Vec<u8>)> {
    use std::io::Cursor;
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(20 * 1024 * 1024);
    reader.limits(limits);
    let mut thumb = reader.decode().ok()?.thumbnail(96, 96).to_rgba8();
    for pixel in thumb.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some((
        thumb.width() as f32,
        thumb.height() as f32,
        thumb.into_raw(),
    ))
}

/// The user's time zone, for local month and day boundaries (E21.1). UTC if the system will not
/// say.
pub fn local_zone() -> chrono_tz::Tz {
    iana_time_zone::get_timezone()
        .ok()
        .and_then(|name| name.parse().ok())
        .unwrap_or(chrono_tz::Tz::UTC)
}

/// One year of the month picker (E21.3).
#[derive(Clone, Debug, PartialEq)]
pub struct YearStats {
    pub year: i32,
    /// Messages in each month, January first.
    pub counts: Vec<i64>,
    pub coverage: Vec<Coverage>,
    /// The first and last years with local mail, if any.
    pub years: Option<(i32, i32)>,
}

/// The month rail's contents (E21.5).
#[derive(Clone, Debug, PartialEq)]
pub struct MonthDetail {
    pub month: YearMonth,
    /// Messages on each day of the month, the 1st first.
    pub days: Vec<i64>,
    pub people: Vec<Correspondent>,
    pub events: Vec<MonthEvent>,
}

/// One calendar occurrence in the month, and the other people at it (E21.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonthEvent {
    pub title: String,
    pub start: i64,
    pub attendees: Vec<String>,
}
