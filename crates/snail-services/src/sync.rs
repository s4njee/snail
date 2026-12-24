//! The Gmail sync pass (plan.md E4.7, E8.4, E7.11, E16.9): push the user's local changes, then
//! pull Gmail's. One pass is synchronous and self-contained so the app can run it on its
//! background executor on whatever schedule it likes; nothing here knows about GPUI.
//!
//! Order matters. Local changes go **up first**, so the pull that follows sees the server already
//! agreeing with them; and the history cursor is committed only after its batch is applied, so a
//! pass that dies half way re-runs from the last good point (E4.4, E4.23).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};

use snail_core::calendar::CalendarProvider;
use snail_core::providers::gmail::{GmailClient, TokenSource};
use snail_core::providers::google_calendar::GoogleCalendarClient;
use snail_core::providers::{MailProvider, RemoteOp};
use snail_core::store::{AccountRow, DamagedMessage, OfflineHistory, Store, SyncState};
use snail_core::triage::{TriageAction, TriagePayload};

use crate::auth::{AccountStore, AuthError, GoogleOAuth, Tokens, now_epoch};
use crate::outbox::{self, MAX_ATTEMPTS};

// --- Tokens (E3.3) --------------------------------------------------------------------------

/// Access tokens for one Google account, refreshed from the keychain's refresh token shortly
/// before they expire. A rotated refresh token is written back. An auth failure is kept, typed,
/// because by the time it surfaces through a Gmail call it is only a string.
pub struct GoogleTokens {
    oauth: GoogleOAuth,
    accounts: Arc<AccountStore>,
    address: String,
    cached: Mutex<Option<Tokens>>,
    tasks_only: bool,
    failure: Mutex<Option<AuthError>>,
}

impl GoogleTokens {
    pub fn new(oauth: GoogleOAuth, accounts: Arc<AccountStore>, address: &str) -> Self {
        Self {
            oauth,
            accounts,
            address: address.to_string(),
            cached: Mutex::new(None),
            tasks_only: false,
            failure: Mutex::new(None),
        }
    }

    pub fn for_tasks(oauth: GoogleOAuth, accounts: Arc<AccountStore>, address: &str) -> Self {
        let mut source = Self::new(oauth, accounts, address);
        source.tasks_only = true;
        source
    }

    /// Seed with tokens just obtained from a sign-in, saving the refresh round trip.
    pub fn with_tokens(self, tokens: Tokens) -> Self {
        *self.cached.lock().unwrap() = Some(tokens);
        self
    }

    /// The last auth failure, if the most recent refresh failed.
    pub fn failure(&self) -> Option<AuthError> {
        self.failure.lock().unwrap().clone()
    }

    fn fail(&self, error: AuthError) -> anyhow::Error {
        *self.failure.lock().unwrap() = Some(error.clone());
        error.into()
    }
}

impl TokenSource for GoogleTokens {
    fn access_token(&self) -> Result<String> {
        let mut cached = self.cached.lock().unwrap();
        if let Some(tokens) = cached.as_ref().filter(|tokens| tokens.is_fresh()) {
            return Ok(tokens.access_token.clone());
        }
        let saved = if self.tasks_only {
            self.accounts.google_tasks_refresh_token(&self.address)
        } else {
            self.accounts.google_refresh_token(&self.address)
        };
        let refresh_token = match saved {
            Ok(Some(token)) => token,
            Ok(None) => return Err(self.fail(AuthError::TokenRevoked)),
            Err(error) => {
                return Err(self.fail(AuthError::KeychainUnavailable(format!("{error:#}"))));
            }
        };
        let tokens = match self.oauth.refresh(&refresh_token) {
            Ok(tokens) => tokens,
            Err(error) => {
                return Err(match error.downcast::<AuthError>() {
                    Ok(auth) => self.fail(auth),
                    // A network failure is not an auth state; the next pass retries (E16).
                    Err(other) => other,
                });
            }
        };
        if let Some(rotated) = tokens
            .refresh_token
            .as_deref()
            .filter(|new| *new != refresh_token)
        {
            let saved = if self.tasks_only {
                self.accounts
                    .set_google_tasks_refresh_token(&self.address, rotated)
            } else {
                self.accounts
                    .set_google_refresh_token(&self.address, rotated)
            };
            if let Err(error) = saved {
                log::warn!("could not save the rotated refresh token: {error:#}");
            }
        }
        *self.failure.lock().unwrap() = None;
        let access = tokens.access_token.clone();
        *cached = Some(tokens);
        Ok(access)
    }
}

// --- Sign-in (E3.1, E14.3) ------------------------------------------------------------------

/// A freshly connected account.
pub struct Connected {
    pub account_id: i64,
    pub address: String,
    pub tokens: Tokens,
}

/// The whole Google sign-in: browser consent, then the profile to learn which address this is,
/// then the refresh token into the keychain and the account into the store. Re-connecting an
/// account that already exists replaces its token and keeps its mail.
pub fn connect_google(
    accounts: &Arc<AccountStore>,
    oauth: &GoogleOAuth,
    cancel: &AtomicBool,
) -> Result<Connected> {
    connect_google_account(accounts, oauth, cancel, None)
}

pub fn connect_google_account(
    accounts: &Arc<AccountStore>,
    oauth: &GoogleOAuth,
    cancel: &AtomicBool,
    expected_address: Option<&str>,
) -> Result<Connected> {
    let tokens = oauth.authorize_loopback_until(cancel, crate::auth::LOOPBACK_TIMEOUT)?;
    let refresh_token = tokens.refresh_token.clone().ok_or_else(|| {
        anyhow!(AuthError::Other(
            "Google returned no refresh token, so Snail could not stay signed in. Remove Snail at \
             myaccount.google.com → Security → Third-party connections, then sign in again."
                .into()
        ))
    })?;
    let client = GmailClient::new(Arc::new(snail_core::providers::gmail::FixedToken(
        tokens.access_token.clone(),
    )))?;
    let profile = client.profile()?;
    if profile.email.is_empty() {
        return Err(anyhow!("Gmail did not say which address this account is"));
    }
    anyhow::ensure!(
        expected_address.is_none_or(|address| address.eq_ignore_ascii_case(&profile.email)),
        "Google signed into a different mailbox. Choose the original account to reconnect."
    );
    anyhow::ensure!(
        !cancel.load(std::sync::atomic::Ordering::Relaxed),
        AuthError::Cancelled
    );
    accounts.set_google_refresh_token(&profile.email, &refresh_token)?;
    let account_id = accounts.add_account("gmail", &profile.email, None, now_epoch() as i64)?;
    log::info!("connected Gmail account {} (#{account_id})", profile.email);
    Ok(Connected {
        account_id,
        address: profile.email,
        tokens,
    })
}

// --- The sync pass --------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct SyncOptions {
    /// The backfill window (plan.md §8 open question 3: the last 30 days).
    pub backfill_days: u32,
    /// How much Gmail history to keep offline (backlog E20.1). "All mail" adds a separate,
    /// slower historical job once the live cursor exists.
    pub history: OfflineHistory,
    /// Messages fetched in one historical slice (E20.3).
    pub history_limit: usize,
    /// Message bodies fetched in one resumable first-sync slice. Further slices are scheduled
    /// immediately, keeping interaction responsive without truncating a large mailbox.
    pub backfill_limit: usize,
    /// How long a local change waits before it is pushed, so the undo bar can still cancel it
    /// locally (E8.5). Longer than the bar's six seconds.
    pub settle_secs: i64,
}

impl SyncOptions {
    /// The backfill window (plan.md §8 open question 3): the last 30 days.
    pub const DEFAULT_BACKFILL_DAYS: u32 = 30;

    /// The options for an account's chosen history policy (E20.1).
    pub fn for_history(history: OfflineHistory) -> Self {
        Self {
            backfill_days: history.recent_days(),
            history,
            ..Self::default()
        }
    }
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            backfill_days: Self::DEFAULT_BACKFILL_DAYS,
            history: OfflineHistory::default(),
            history_limit: 50,
            backfill_limit: 32,
            settle_secs: 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// This pass was a first sync (or a full resync after the history window expired).
    pub backfilled: bool,
    /// More persisted first-sync pages remain and should be scheduled promptly.
    pub backfill_more: bool,
    /// Older messages the historical job stored this pass (E20.3). Not new mail: no alerts.
    pub history_inserted: usize,
    /// The historical job has more to do and is running: schedule another slice soon.
    pub history_more: bool,
    pub inserted: usize,
    pub deleted: usize,
    pub relabelled: usize,
    pub pushed: usize,
    pub rejected: usize,
    pub sent: usize,
    pub send_failed: usize,
    pub calendar_upserted: usize,
    pub calendar_deleted: usize,
    pub calendar_conflicts: usize,
    pub calendar_full_resyncs: usize,
}

impl SyncReport {
    /// Whether the pass changed anything the UI shows.
    pub fn changed(&self) -> bool {
        self.inserted
            + self.deleted
            + self.relabelled
            + self.pushed
            + self.rejected
            + self.sent
            + self.send_failed
            + self.calendar_upserted
            + self.calendar_deleted
            + self.calendar_conflicts
            + self.calendar_full_resyncs
            + self.history_inserted
            > 0
            || self.backfilled
    }
}

/// Why a pass stopped. Auth is its own case: it needs the user, and retrying will not help.
#[derive(Debug)]
pub enum SyncError {
    Auth(AuthError),
    Other(anyhow::Error),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Auth(error) => write!(formatter, "{error}"),
            SyncError::Other(error) => write!(formatter, "{error:#}"),
        }
    }
}

/// What Repair did (backlog E23.10).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepairReport {
    /// Messages fetched again whose bytes matched what was stored.
    pub repaired: u64,
    /// Packs rewritten with the repaired messages.
    pub repacked: u64,
    /// Messages that could not be repaired: gone from the provider, changed there, or from a
    /// provider Repair cannot fetch by id.
    pub unrepaired: Vec<DamagedMessage>,
}

/// Repair (E23.10) for one account: `fetch` returns the provider's candidate copies of a damaged
/// message, and the first whose SHA-256 matches the stored identity is kept as a loose object,
/// so Repair never swaps one message for another. Packs that held a repaired message are then
/// rewritten with it. Messages of other accounts are left as they are.
pub fn repair_with(
    store: &Store,
    account_id: i64,
    damaged: &[DamagedMessage],
    now: i64,
    mut fetch: impl FnMut(&DamagedMessage) -> Result<Vec<Vec<u8>>, SyncError>,
) -> Result<RepairReport, SyncError> {
    let mut report = RepairReport::default();
    let mut packs = std::collections::BTreeSet::new();
    for message in damaged {
        if message.account_id != Some(account_id) {
            continue;
        }
        let good = fetch(message)?
            .into_iter()
            .find(|bytes| snail_core::cache::hash_bytes(bytes) == message.hash);
        match good {
            Some(bytes) => {
                store.cache().put_loose(&bytes).map_err(SyncError::Other)?;
                report.repaired += 1;
                if let Some(pack) = &message.pack {
                    packs.insert(pack.clone());
                }
            }
            None => report.unrepaired.push(message.clone()),
        }
    }
    for pack in packs {
        if !matches!(
            store.repack(&pack, now).map_err(SyncError::Other)?,
            snail_core::store::ArchiveWork::Idle
        ) {
            report.repacked += 1;
        }
    }
    Ok(report)
}

/// One Gmail account, ready to sync.
pub struct GmailAccount {
    pub account_id: i64,
    pub address: String,
    tokens: Arc<GoogleTokens>,
    client: GmailClient,
    calendar: GoogleCalendarClient,
}

impl GmailAccount {
    pub fn new(account: &AccountRow, tokens: GoogleTokens) -> Result<Self> {
        let tokens = Arc::new(tokens);
        Ok(Self {
            account_id: account.id,
            address: account.address.clone(),
            client: GmailClient::new(tokens.clone())?,
            calendar: GoogleCalendarClient::new(tokens.clone())?,
            tokens,
        })
    }

    /// Fetch this account's damaged messages again from Gmail and rewrite the packs that held
    /// them (E23.10). Other accounts' entries are left as they are.
    pub fn repair_damaged(
        &self,
        store: &Store,
        damaged: &[DamagedMessage],
        now: i64,
    ) -> Result<RepairReport, SyncError> {
        repair_with(store, self.account_id, damaged, now, |message| {
            let Some(id) = message
                .gmail_id
                .as_deref()
                .filter(|id| !id.starts_with("sent-"))
            else {
                return Ok(Vec::new());
            };
            match self.client.raw_message(id) {
                Ok(bytes) => Ok(vec![bytes]),
                Err(error) => {
                    if let Some(auth) = self.tokens.failure() {
                        return Err(SyncError::Auth(auth));
                    }
                    log::warn!("repair: Gmail message {id}: {error:#}");
                    Ok(Vec::new())
                }
            }
        })
    }

    /// Refresh ahead of expiry even when no collection is otherwise due. [`Tokens::is_fresh`]
    /// keeps a one-minute safety window, and typed hard failures flow to the account state once.
    pub fn refresh_tokens(&self) -> Result<(), SyncError> {
        self.tokens.access_token().map(|_| ()).map_err(|error| {
            match self
                .tokens
                .failure()
                .or_else(|| error.downcast_ref::<AuthError>().cloned())
            {
                Some(auth) => SyncError::Auth(auth),
                None => SyncError::Other(error),
            }
        })
    }

    /// The first `limit` messages of `[after, before)` on the server, headers only and not stored
    /// (E21.4): browsing a month older than the local backfill.
    pub fn remote_range(
        &self,
        after: i64,
        before: i64,
        limit: usize,
    ) -> Result<snail_core::providers::gmail::RemoteListing, SyncError> {
        self.client
            .remote_headers(
                &snail_core::providers::gmail::range_query(after, before),
                limit,
            )
            .map_err(|error| {
                match self
                    .tokens
                    .failure()
                    .or_else(|| error.downcast_ref::<AuthError>().cloned())
                {
                    Some(auth) => SyncError::Auth(auth),
                    None => SyncError::Other(error),
                }
            })
    }

    pub fn search_remote(
        &self,
        store: &Store,
        criteria: &snail_core::store::SearchQuery,
        cursor: Option<&str>,
    ) -> Result<crate::remote_search::Listing> {
        use crate::remote_search as rs;
        let folders = store
            .mailboxes()?
            .into_iter()
            .filter(|folder| folder.account_id == self.account_id)
            .collect::<Vec<_>>();
        let folder = rs::scope_folder(criteria, &folders);
        if folder.is_none() && (criteria.mailbox.is_some() || criteria.mailbox_id.is_some()) {
            return Ok(rs::Listing::default());
        }
        let label = folder
            .map(|row| store.gmail_folder_target(self.account_id, row.id))
            .transpose()?
            .flatten()
            .and_then(|(_, key)| key);
        let request = rs::gmail_query(criteria, folder, label.as_deref())?;
        let page = self.client.search_page(
            &request.query,
            request.label.as_deref(),
            request.include_trash_spam,
            cursor,
            rs::PAGE_SIZE,
        )?;
        let local = store.cached_gmail_search_ids(self.account_id, &page.ids)?;
        let mut hits = Vec::new();
        for id in page
            .ids
            .iter()
            .filter(|id| !local.contains(*id))
            .take(rs::PAGE_SIZE)
        {
            let Some(header) = self.client.search_header(id)? else {
                continue;
            };
            if !rs::within_dates(criteria, header.date) && header.date.is_some() {
                continue;
            }
            hits.push(rs::Hit {
                key: rs::Key::Gmail(header.id),
                subject: header.subject,
                from: header.from,
                epoch: header.date,
                folder: folder.map(|row| row.name.clone()),
            });
        }
        let next = page.next_page_token.filter(|token| {
            !token.is_empty() && token.len() <= 8192 && Some(token.as_str()) != cursor
        });
        Ok(rs::Listing {
            hits,
            next,
            limited: false,
        })
    }

    pub fn open_remote(&self, id: &str) -> Result<crate::remote_search::Opened> {
        use crate::remote_search as rs;
        anyhow::ensure!(
            snail_core::providers::gmail::valid_message_id(id),
            "Invalid Gmail result."
        );
        let (meta, bytes) = self.client.raw_message_with_meta(id)?;
        anyhow::ensure!(
            meta.id == id && bytes.len() <= rs::MAX_OPEN_BYTES,
            "This Gmail message is unavailable or larger than 64 MB."
        );
        Ok(rs::Opened {
            bytes,
            provider: rs::Provider::Gmail,
            received_gmail: !meta
                .label_ids
                .iter()
                .any(|label| matches!(label.as_str(), "SENT" | "DRAFT")),
        })
    }

    pub fn change_label(&self, store: &Store, edit: crate::mailboxes::Edit) -> Result<()> {
        use crate::mailboxes::Edit;
        match edit {
            Edit::Create { name } => {
                let label = self.client.create_label(&name)?;
                store.register_gmail_label(self.account_id, &label.id, &label.name)?;
            }
            Edit::Rename { folder, name } => {
                let (_, key) = store
                    .gmail_folder_target(self.account_id, folder.id)?
                    .context("Gmail label not found")?;
                let label = self
                    .client
                    .rename_label(&key.context("The label has not synced yet")?, &name)?;
                store.register_gmail_label(self.account_id, &label.id, &label.name)?;
            }
            Edit::Delete { folder } => {
                let (_, key) = store
                    .gmail_folder_target(self.account_id, folder.id)?
                    .context("Gmail label not found")?;
                self.client
                    .delete_label(&key.context("The label has not synced yet")?)?;
                store.remove_server_folder(self.account_id, &folder, false)?;
            }
        }
        Ok(())
    }

    /// Discover the account's selectable collections without pulling message bodies or events.
    /// This is the boundary between successful OAuth and the user's first-sync choices.
    /// Add the addresses Gmail lets this account send from (backlogv2 S7.2). Names and reply-to
    /// addresses already set in Snail stay. Returns the addresses added, and those Snail has that
    /// Gmail does not: Gmail replaces such a From with the account's own address.
    pub fn read_send_as(&self, store: &Store) -> Result<(Vec<String>, Vec<String>)> {
        let listed = self.client.send_as();
        if let Some(auth) = self.tokens.failure() {
            return Err(auth.into());
        }
        let listed = listed?;
        let mut added = Vec::new();
        for row in &listed {
            let (_, new) = store.add_identity(
                self.account_id,
                &row.address,
                row.name.as_deref(),
                row.reply_to.as_deref(),
            )?;
            if new {
                added.push(row.address.clone());
            }
        }
        let unknown = store
            .identities(self.account_id)?
            .into_iter()
            .map(|row| row.address)
            .filter(|address| {
                !listed
                    .iter()
                    .any(|row| row.address.eq_ignore_ascii_case(address))
            })
            .collect();
        Ok((added, unknown))
    }

    pub fn discover_collections(&self, store: &Store, now: i64) -> Result<()> {
        for (name, kind) in [
            ("Inbox", "inbox"),
            ("Sent", "sent"),
            ("Drafts", "drafts"),
            ("Archive", "archive"),
            ("Trash", "trash"),
            ("Junk", "junk"),
        ] {
            store.ensure_mailbox(self.account_id, name, kind)?;
        }
        for label in self.client.labels()?.into_iter().filter(|label| label.user) {
            store.register_gmail_label(self.account_id, &label.id, &label.name)?;
        }
        let discovery = self.calendar.discover_calendars(None)?;
        store.apply_calendar_discovery(self.account_id, "google", &discovery, now)?;
        Ok(())
    }

    /// One full pass: push, send, pull. `progress` reports `(done, total)` while messages are
    /// being fetched, which on a first sync is most of the pass.
    pub fn sync(
        &self,
        store: &Store,
        options: &SyncOptions,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<SyncReport, SyncError> {
        self.sync_inner(store, options, progress).map_err(|error| {
            match self
                .tokens
                .failure()
                .or_else(|| error.downcast_ref::<AuthError>().cloned())
            {
                Some(auth) => SyncError::Auth(auth),
                None => SyncError::Other(error),
            }
        })
    }

    fn sync_inner(
        &self,
        store: &Store,
        options: &SyncOptions,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<SyncReport> {
        let mut report = SyncReport::default();
        let now = now_epoch() as i64;

        if store
            .meta(&format!("gmail-label-discovery-v1:{}", self.account_id))?
            .is_none()
        {
            store.ensure_mailbox(self.account_id, "Junk", "junk")?;
            for label in self.client.labels()?.into_iter().filter(|label| label.user) {
                store.register_gmail_label(self.account_id, &label.id, &label.name)?;
            }
            store.set_meta(
                &format!("gmail-label-discovery-v1:{}", self.account_id),
                "1",
            )?;
        }

        // 1. Up: settled triage, then queued sends.
        let (pushed, rejected) = self.push_triage(store, now - options.settle_secs, now)?;
        report.pushed = pushed;
        report.rejected = rejected;
        report.pushed += crate::transfer::push(store, self.account_id, now, |transfer| {
            if let Some(id) = crate::transfer::sent_before(transfer)
                && !self
                    .client
                    .list_ids(&format!("in:anywhere rfc822msgid:{id}"), None)?
                    .ids
                    .is_empty()
            {
                return Ok(None);
            }
            match self
                .client
                .insert_message(&transfer.raw, &gmail_transfer_labels(transfer))
            {
                Ok(()) => Ok(None),
                Err(error) if is_rejection(&error.to_string()) => Ok(Some(error.to_string())),
                Err(error) => Err(error),
            }
        })?;
        let sends = outbox::drain_sends_for(store, &self.client, Some(self.account_id), 20, now)?;
        if let Some(auth) = self.tokens.failure() {
            // A send that failed only because the token did is not the message's fault.
            return Err(auth.into());
        }
        report.sent = sends.sent;
        report.send_failed = sends.failed + sends.dead;

        // 2. Down: history since the cursor, or a selection-aware backfill when there is none.
        // With every mailbox disabled, mail pulling pauses while calendar and outbound work keep
        // functioning. A later re-enable still has no cursor and therefore receives a backfill.
        let enabled_mailboxes = store.enabled_mailbox_filters(self.account_id)?;
        let drafts = if enabled_mailboxes.iter().any(|(_, kind)| kind == "drafts") {
            let mailbox = store.ensure_mailbox(self.account_id, "Drafts", "drafts")?;
            match crate::drafts::reconcile(store, self.account_id, mailbox, &mut &self.client, now)
            {
                Ok(count) => count,
                Err(error) => {
                    log::warn!("Gmail Drafts sync: {error:#}");
                    0
                }
            }
        } else {
            0
        };
        let junk_seed = format!("gmail-junk-seed-v1:{}", self.account_id);
        if enabled_mailboxes.iter().any(|(_, kind)| kind == "junk")
            && store.meta(&junk_seed)?.is_none()
        {
            // Existing cursors may have skipped SPAM on their original backfill. Import one bounded
            // recent page without replacing that account's live history checkpoint.
            if store
                .get_sync_state(self.account_id, "gmail", "")?
                .and_then(|s| s.history_id)
                .is_some()
            {
                let query = format!("newer_than:{}d in:spam", options.backfill_days);
                let ids = self.client.list_ids(&query, None)?.ids;
                let take = ids.len().min(options.backfill_limit.max(1));
                report.inserted +=
                    self.client
                        .import_ids(store, self.account_id, None, &ids[..take], progress)?;
            }
            store.set_meta(&junk_seed, "1")?;
        }
        let mut live_ready = false;
        if !enabled_mailboxes.is_empty() {
            let state = store
                .get_sync_state(self.account_id, "gmail", "")?
                .filter(|state| !state.full_resync_needed && state.history_id.is_some());
            let changes = match &state {
                Some(state) => Some(self.client.list_changes(state)?),
                None => None,
            };
            live_ready = changes.as_ref().is_some_and(|changes| !changes.full_resync);
            match changes {
                Some(changes) if !changes.full_resync => {
                    let applied =
                        self.client
                            .apply_changes(store, self.account_id, &changes, progress)?;
                    report.inserted = applied.inserted;
                    report.deleted = applied.deleted;
                    report.relabelled = applied.relabelled;
                    let history_id = changes
                        .next_cursor
                        .as_deref()
                        .and_then(|cursor| cursor.parse::<i64>().ok())
                        .or(state.as_ref().and_then(|state| state.history_id));
                    store.set_sync_state(&SyncState {
                        account_id: self.account_id,
                        kind: "gmail".into(),
                        collection: String::new(),
                        history_id,
                        last_sync: Some(now),
                        ..Default::default()
                    })?;
                }
                _ => {
                    let days = self.start_over(store, options.backfill_days, now)?;
                    let query = selected_mail_query(days, &enabled_mailboxes);
                    let backfill = self.client.backfill_step(
                        store,
                        self.account_id,
                        None,
                        &query,
                        options.backfill_limit,
                        progress,
                    )?;
                    report.backfilled = true;
                    report.backfill_more = !backfill.complete;
                    report.inserted = backfill.inserted;
                    live_ready = backfill.complete;
                }
            }
            if live_ready {
                self.finish_catch_up(store, &mut report)?;
            }
        }
        report.relabelled += drafts;
        // Calendar shares the OAuth account but has independent per-collection cursors and quota.
        // A transient calendar failure does not roll back mail already committed in this pass.
        let calendar = crate::calendar_sync::sync_account(
            store,
            self.account_id,
            "google",
            &self.calendar,
            now,
        )?;
        report.calendar_upserted = calendar.upserted;
        report.calendar_deleted = calendar.deleted;
        report.calendar_conflicts = calendar.conflicts;
        report.calendar_full_resyncs = calendar.full_resyncs;

        // 3. Last and lowest: one slice of the complete history (E20.3), only once live change
        // tracking is established, so new mail never waits for the archive. Its failure is kept
        // on its own state and does not fail the pass, except a sign-in problem.
        if options.history.is_all() && live_ready {
            self.history_slice(store, options, &enabled_mailboxes, &mut report)?;
        }
        Ok(report)
    }

    /// Only the complete-history job (E20.3): one slice, when the policy is All mail and live
    /// change tracking is established. The app runs this between live passes, at the lowest
    /// priority, without touching the live cursor.
    pub fn sync_history(
        &self,
        store: &Store,
        options: &SyncOptions,
    ) -> Result<SyncReport, SyncError> {
        let result = (|| {
            let mut report = SyncReport::default();
            let enabled_mailboxes = store.enabled_mailbox_filters(self.account_id)?;
            let live_ready = store
                .get_sync_state(self.account_id, "gmail", "")?
                .is_some_and(|state| !state.full_resync_needed && state.history_id.is_some());
            if options.history.is_all() && live_ready && !enabled_mailboxes.is_empty() {
                self.history_slice(store, options, &enabled_mailboxes, &mut report)?;
            }
            Ok(report)
        })();
        result.map_err(|error: anyhow::Error| {
            match self
                .tokens
                .failure()
                .or_else(|| error.downcast_ref::<AuthError>().cloned())
            {
                Some(auth) => SyncError::Auth(auth),
                None => SyncError::Other(error),
            }
        })
    }

    /// How many days to fetch when there is no usable history cursor. When there was one, this
    /// also notes that the stored mail has to be compared with Gmail once a new cursor exists:
    /// history is what would have said what was deleted or moved meanwhile.
    fn start_over(&self, store: &Store, days: u32, now: i64) -> Result<u32> {
        let key = catch_up_key(self.account_id);
        let state = store.get_sync_state(self.account_id, "gmail", "")?;
        let started = state
            .as_ref()
            .is_some_and(|state| state.cursor_json.is_some());
        if !started && !store.gmail_ids(self.account_id)?.is_empty() {
            let last = state.and_then(|state| state.last_sync);
            store.set_meta(&key, &days_since(last, now).max(days).to_string())?;
        }
        // The same answer for every step of one backfill: the query is part of its cursor.
        let noted = store.meta(&key)?.and_then(|days| days.parse().ok());
        Ok(noted.unwrap_or(days))
    }

    /// Compare the stored mail with Gmail if [`Self::start_over`] asked for it. A failure is
    /// tried again on the next pass and does not fail this one, except a sign-in problem.
    fn finish_catch_up(&self, store: &Store, report: &mut SyncReport) -> Result<()> {
        let key = catch_up_key(self.account_id);
        if store.meta(&key)?.is_none_or(|days| days.is_empty()) {
            return Ok(());
        }
        match self.client.catch_up(store, self.account_id) {
            Ok(done) => {
                report.deleted += done.applied.deleted;
                report.relabelled += done.applied.relabelled;
                if !done.more {
                    store.set_meta(&key, "")?;
                }
            }
            Err(error) => {
                if let Some(auth) = self.tokens.failure() {
                    return Err(auth.into());
                }
                log::warn!("catching up account {}: {error:#}", self.account_id);
            }
        }
        Ok(())
    }

    /// One historical slice into `report`. Its failure is kept on the job's own state and does
    /// not fail the pass, except a sign-in problem.
    fn history_slice(
        &self,
        store: &Store,
        options: &SyncOptions,
        enabled_mailboxes: &[(String, String)],
        report: &mut SyncReport,
    ) -> Result<()> {
        let query = history_mail_query(enabled_mailboxes);
        match self.client.history_step(
            store,
            self.account_id,
            &query,
            options.history_limit,
            &mut |_, _| {},
        ) {
            Ok(step) => {
                report.history_inserted = step.inserted;
                report.history_more = step.more;
            }
            Err(error) => {
                if let Some(auth) = self.tokens.failure() {
                    return Err(auth.into());
                }
                log::warn!(
                    "complete history for account {}: {error:#}",
                    self.account_id
                );
            }
        }
        Ok(())
    }

    /// Push every settled triage op for this account. Returns `(pushed, rejected)`. A network
    /// failure leaves the op pending for the next pass; a rejection dead-letters it, and the shell
    /// then rolls the row back with a visible notice (E8.4).
    fn push_triage(&self, store: &Store, created_before: i64, now: i64) -> Result<(usize, usize)> {
        let mut pushed = 0;
        let mut rejected = 0;
        for op in store.settled_ops(self.account_id, created_before, 100)? {
            if op.target_kind != "message" || op.operation == "send" {
                continue;
            }
            let action = op
                .payload_json
                .as_deref()
                .and_then(TriagePayload::from_json)
                .map(|payload| payload.action);
            let gmail_id = match op.target_id {
                Some(id) => store.gmail_id_of(id)?,
                None => None,
            };
            // Local-only rows (a sent stand-in, an import) have nothing to push.
            let gmail_id = gmail_id.filter(|id| !is_local_only(id));
            let mut delta = action.as_ref().and_then(gmail_label_delta);
            if let Some(TriageAction::MoveTo { target, source }) = action {
                let target = store.gmail_folder_target(self.account_id, target)?;
                let old = source
                    .map(|id| store.gmail_folder_target(self.account_id, id))
                    .transpose()?
                    .flatten();
                delta =
                    target.and_then(|(kind, label)| gmail_move_delta(&kind, label.as_deref(), old));
            }
            if let Some(TriageAction::Tag { tag, on }) = action {
                delta = store
                    .gmail_folder_target(self.account_id, tag)?
                    .and_then(|(_, label)| label)
                    .map(|label| {
                        if on {
                            (vec![label], vec![])
                        } else {
                            (vec![], vec![label])
                        }
                    });
            }
            let Some(gmail_id) = gmail_id else {
                store.set_op_state(op.id, "done", None, now)?;
                continue;
            };
            let Some((add, remove)) = delta else {
                store.set_op_state(
                    op.id,
                    "dead",
                    Some("That Gmail label or folder can’t be changed."),
                    now,
                )?;
                rejected += 1;
                continue;
            };
            let outcome = self
                .client
                .apply(&[RemoteOp::Label {
                    id: gmail_id.clone(),
                    add: add.clone(),
                    remove: remove.clone(),
                }])?
                .into_iter()
                .next();
            if let Some(auth) = self.tokens.failure() {
                return Err(auth.into());
            }
            match outcome {
                Some(outcome) if outcome.ok => {
                    // Keep the stored labels in step, so the next history merge starts from truth.
                    if let (Some(message_id), Some((_, mut labels))) = (
                        op.target_id,
                        store.gmail_message_labels(self.account_id, &gmail_id)?,
                    ) {
                        snail_core::providers::gmail::merge_labels(&mut labels, &add, &remove);
                        let kind = snail_core::providers::gmail::mailbox_kind_for_labels(&labels);
                        let mailbox = store.ensure_mailbox(
                            self.account_id,
                            kind.display_name(),
                            kind.as_str(),
                        )?;
                        store.set_gmail_labels(message_id, &labels, mailbox)?;
                    }
                    store.set_op_state(op.id, "done", None, now)?;
                    pushed += 1;
                }
                outcome => {
                    let error = outcome
                        .as_ref()
                        .and_then(|outcome| outcome.error.clone())
                        .unwrap_or_else(|| "no outcome".into());
                    if error.contains("(Auth)") {
                        // The token was accepted for refresh but not for this call.
                        return Err(AuthError::TokenRevoked.into());
                    }
                    let terminal = outcome.as_ref().is_some_and(|outcome| outcome.terminal)
                        || op.attempts + 1 >= MAX_ATTEMPTS
                        || is_rejection(&error);
                    if terminal {
                        store.set_op_state(op.id, "dead", Some(&error), now)?;
                        rejected += 1;
                    } else {
                        store.set_op_state(op.id, "pending", Some(&error), now)?;
                    }
                }
            }
        }
        Ok((pushed, rejected))
    }
}

fn catch_up_key(account_id: i64) -> String {
    format!("gmail-catch-up:{account_id}")
}

/// Whole days since the last sync, and one more for the day it fell on.
fn days_since(last: Option<i64>, now: i64) -> u32 {
    last.map_or(0, |last| (now - last).max(0) / 86_400 + 1) as u32
}

fn selected_mail_query(days: u32, mailboxes: &[(String, String)]) -> String {
    match selected_mail_terms(mailboxes) {
        None => snail_core::providers::gmail::backfill_query(days),
        Some(terms) => format!("newer_than:{days}d {terms}"),
    }
}

/// The complete-history search (E20.4): the same mailbox selection with no date term. With every
/// mailbox enabled it is everything but chat transcripts; Gmail's list leaves out Spam and Trash
/// unless asked, so neither is downloaded.
fn history_mail_query(mailboxes: &[(String, String)]) -> String {
    selected_mail_terms(mailboxes).unwrap_or_else(|| "-in:chats".into())
}

/// The Gmail search terms for the enabled mailboxes, or `None` when all five are enabled.
fn selected_mail_terms(mailboxes: &[(String, String)]) -> Option<String> {
    const ALL: [&str; 6] = ["inbox", "sent", "drafts", "archive", "trash", "junk"];
    if ALL
        .iter()
        .all(|kind| mailboxes.iter().any(|(_, value)| value == kind))
    {
        return Some("in:anywhere".into());
    }
    let mut terms: Vec<String> = Vec::new();
    for kind in ALL {
        if !mailboxes.iter().any(|(_, value)| value == kind) {
            continue;
        }
        terms.push(
            match kind {
                "inbox" => "in:inbox",
                "sent" => "in:sent",
                "drafts" => "in:drafts",
                "trash" => "in:trash",
                "junk" => "in:spam",
                // Gmail has no `in:archive`; Archive means mail outside the four special buckets.
                "archive" => "(-in:inbox -in:sent -in:drafts -in:trash -in:spam)",
                _ => unreachable!(),
            }
            .into(),
        );
    }
    for (name, kind) in mailboxes {
        if kind == "other" || kind == "label" {
            terms.push(format!("label:\"{}\"", name.replace('"', "")));
        }
    }
    Some(format!("{{{}}}", terms.join(" ")))
}

/// A 4xx from Gmail other than throttling: the change itself was refused, so retrying is useless.
fn is_rejection(error: &str) -> bool {
    error.starts_with("Gmail 4") && !error.starts_with("Gmail 429")
}

/// The labels that put a message from another account into the folder it was moved to.
fn gmail_transfer_labels(transfer: &snail_core::store::Transfer) -> Vec<String> {
    let place = match transfer.folder.kind.as_str() {
        "inbox" => Some("INBOX"),
        "sent" => Some("SENT"),
        "trash" => Some("TRASH"),
        "junk" => Some("SPAM"),
        "label" => transfer.label.as_deref(),
        _ => None,
    };
    place
        .into_iter()
        .chain(transfer.unread.then_some("UNREAD"))
        .chain(transfer.starred.then_some("STARRED"))
        .map(str::to_owned)
        .collect()
}

/// Rows the store invented rather than fetched: a sent message's stand-in (E7.11) and imports.
fn is_local_only(gmail_id: &str) -> bool {
    gmail_id.starts_with("sent-") || gmail_id.starts_with("import-")
}

/// A triage action as Gmail label edits (E8.6): archive is removing `INBOX`, trash is adding
/// `TRASH`, read is removing `UNREAD`. `None` for a move Gmail has no label for yet.
pub fn gmail_label_delta(action: &TriageAction) -> Option<(Vec<String>, Vec<String>)> {
    let labels = |names: &[&str]| {
        names
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    };
    Some(match action {
        TriageAction::Archive => (vec![], labels(&["INBOX"])),
        TriageAction::Trash => (labels(&["TRASH"]), labels(&["INBOX"])),
        TriageAction::Junk => (labels(&["SPAM"]), labels(&["INBOX", "TRASH"])),
        TriageAction::NotJunk => (labels(&["INBOX"]), labels(&["SPAM"])),
        TriageAction::MoveTo { .. } | TriageAction::Tag { .. } => return None,
        TriageAction::MarkRead(true) => (vec![], labels(&["UNREAD"])),
        TriageAction::MarkRead(false) => (labels(&["UNREAD"]), vec![]),
        TriageAction::MarkFlagged(true) => (labels(&["STARRED"]), vec![]),
        TriageAction::MarkFlagged(false) => (vec![], labels(&["STARRED"])),
        // Undo of archive/trash arrives as a move back to where the message was (E8.5).
        TriageAction::Move { mailbox } => match mailbox.as_str() {
            "Inbox" => (labels(&["INBOX"]), labels(&["TRASH", "SPAM"])),
            "Archive" => (vec![], labels(&["INBOX", "TRASH", "SPAM"])),
            "Trash" => (labels(&["TRASH"]), labels(&["INBOX", "SPAM"])),
            "Junk" => (labels(&["SPAM"]), labels(&["INBOX", "TRASH"])),
            _ => return None,
        },
    })
}

fn gmail_move_delta(
    kind: &str,
    remote: Option<&str>,
    source: Option<(String, Option<String>)>,
) -> Option<(Vec<String>, Vec<String>)> {
    let (add, mut remove) = match kind {
        "label" => (
            vec![remote?.into()],
            vec!["INBOX".into(), "TRASH".into(), "SPAM".into()],
        ),
        "inbox" => gmail_label_delta(&TriageAction::Move {
            mailbox: "Inbox".into(),
        })?,
        "trash" => gmail_label_delta(&TriageAction::Move {
            mailbox: "Trash".into(),
        })?,
        "junk" => gmail_label_delta(&TriageAction::Junk)?,
        "archive" => gmail_label_delta(&TriageAction::Move {
            mailbox: "Archive".into(),
        })?,
        _ => return None,
    };
    if let Some((_, Some(old))) = source
        && !add.contains(&old)
        && !remove.contains(&old)
    {
        remove.push(old);
    }
    Some((add, remove))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn triage_maps_onto_gmail_labels() {
        assert_eq!(
            gmail_label_delta(&TriageAction::Archive),
            Some((vec![], strings(&["INBOX"])))
        );
        assert_eq!(
            gmail_label_delta(&TriageAction::Trash),
            Some((strings(&["TRASH"]), strings(&["INBOX"])))
        );
        assert_eq!(
            gmail_label_delta(&TriageAction::MarkRead(true)),
            Some((vec![], strings(&["UNREAD"])))
        );
        assert_eq!(
            gmail_label_delta(&TriageAction::MarkFlagged(true)),
            Some((strings(&["STARRED"]), vec![]))
        );
    }

    #[test]
    fn undoing_archive_or_trash_puts_the_message_back_in_the_inbox() {
        // Not "add Inbox, remove INBOX": the inverse of trash must also drop TRASH.
        assert_eq!(
            gmail_label_delta(&TriageAction::Move {
                mailbox: "Inbox".into()
            }),
            Some((strings(&["INBOX"]), strings(&["TRASH", "SPAM"])))
        );
        assert_eq!(
            gmail_label_delta(&TriageAction::Move {
                mailbox: "Receipts".into()
            }),
            None
        );
    }

    #[test]
    fn gmail_junk_and_label_moves_change_the_correct_server_labels() {
        assert_eq!(
            gmail_label_delta(&TriageAction::Junk),
            Some((strings(&["SPAM"]), strings(&["INBOX", "TRASH"])))
        );
        assert_eq!(
            gmail_label_delta(&TriageAction::NotJunk),
            Some((strings(&["INBOX"]), strings(&["SPAM"])))
        );
        assert_eq!(
            gmail_move_delta(
                "label",
                Some("Label_200"),
                Some(("label".into(), Some("Label_100".into())))
            ),
            Some((
                strings(&["Label_200"]),
                strings(&["INBOX", "TRASH", "SPAM", "Label_100"])
            ))
        );
    }

    #[test]
    fn throttling_is_retried_but_a_refusal_is_not() {
        assert!(is_rejection(
            "Gmail 404 (HistoryExpired): Requested entity was not found."
        ));
        assert!(!is_rejection("Gmail 429 (Retryable): slow down"));
        assert!(!is_rejection("Gmail 0 (Other): connection refused"));
    }

    #[test]
    fn stand_ins_are_never_pushed() {
        assert!(is_local_only("sent-3f2a"));
        assert!(is_local_only("import-99"));
        assert!(!is_local_only("18c2f0a1b2"));
    }

    #[test]
    fn a_change_waits_out_the_undo_window_before_it_is_pushed() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        let message = store
            .insert_message(&snail_core::store::NewMessage {
                account_id: account,
                mailbox_id: Some(inbox),
                provider: Some(snail_core::store::ProviderRef::Gmail {
                    id: "m1".into(),
                    thread_id: None,
                    history_id: None,
                }),
                ..Default::default()
            })
            .unwrap();
        store
            .apply_triage(message, &TriageAction::Archive, "k", 100)
            .unwrap();
        assert!(store.settled_ops(account, 99, 10).unwrap().is_empty());
        assert_eq!(store.settled_ops(account, 100, 10).unwrap().len(), 1);
        // Another account's queue is not this one's.
        assert!(store.settled_ops(account + 1, 1000, 10).unwrap().is_empty());
    }

    #[test]
    fn a_report_with_anything_in_it_counts_as_a_change() {
        assert!(!SyncReport::default().changed());
        assert!(
            SyncReport {
                relabelled: 1,
                ..Default::default()
            }
            .changed()
        );
        assert!(
            SyncReport {
                backfilled: true,
                ..Default::default()
            }
            .changed()
        );
    }

    #[test]
    fn first_pull_query_honours_selected_mailboxes() {
        assert_eq!(
            selected_mail_query(
                30,
                &[
                    ("Inbox".into(), "inbox".into()),
                    ("Sent".into(), "sent".into()),
                    ("Receipts/2026".into(), "other".into()),
                ]
            ),
            "newer_than:30d {in:inbox in:sent label:\"Receipts/2026\"}"
        );
        assert_eq!(
            selected_mail_query(7, &[("Archive".into(), "archive".into())]),
            "newer_than:7d {(-in:inbox -in:sent -in:drafts -in:trash -in:spam)}"
        );
        assert_eq!(
            selected_mail_query(
                30,
                &[
                    ("Inbox".into(), "inbox".into()),
                    ("Sent".into(), "sent".into()),
                    ("Drafts".into(), "drafts".into()),
                    ("Archive".into(), "archive".into()),
                    ("Trash".into(), "trash".into()),
                    ("Junk".into(), "junk".into()),
                ],
            ),
            "newer_than:30d in:anywhere"
        );
    }

    #[test]
    fn the_history_query_keeps_the_selection_and_drops_the_date() {
        let all: Vec<(String, String)> = ["inbox", "sent", "drafts", "archive", "trash", "junk"]
            .iter()
            .map(|kind| (kind.to_string(), kind.to_string()))
            .collect();
        assert_eq!(history_mail_query(&all), "in:anywhere");
        assert_eq!(
            history_mail_query(&[
                ("Inbox".into(), "inbox".into()),
                ("Receipts".into(), "other".into())
            ]),
            "{in:inbox label:\"Receipts\"}"
        );
        assert_eq!(
            SyncOptions::for_history(OfflineHistory::All).backfill_days,
            30,
            "All mail starts live sync from the recent window"
        );
        assert_eq!(
            SyncOptions::for_history(OfflineHistory::RecentDays(90)).backfill_days,
            90
        );
    }
}
