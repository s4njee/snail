//! An iCloud mail account, synced over IMAP and sent over SMTP (plan.md E4.10–E4.24).
//!
//! The IMAP counterpart of [`crate::sync::GmailAccount`]: one pass pushes settled local triage,
//! drains the outbox, then pulls every enabled folder. It keeps one connection open between
//! passes (reconnecting with backoff when it goes stale), never exceeds the account's connection
//! ceiling, and offers an IDLE watcher on the Inbox for push.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use snail_core::providers::{
    Changes, MailProvider, OpOutcome, RawMessage, RemoteOp, TerminalSendError, UncertainSendError,
};
use snail_core::store::{DamagedMessage, Store, SyncState};

use crate::auth::{AuthError, now_epoch};
use crate::icloud_imap::ICloudEndpoints;
use crate::imap::folder::{self, Folder};
use crate::imap::ops;
use crate::imap::session::{
    Backoff, Connection, ConnectionBudget, ImapConfig, ImapError, ImapErrorKind, quote,
    with_timeout,
};
use crate::imap::{IdleEvent, IdleWatcher};
use crate::outbox;
use crate::smtp::{self, DailyUsage, ICLOUD_LIMITS, Limits, SmtpConfig, SmtpErrorKind};
use crate::sync::{RepairReport, SyncError, SyncOptions, SyncReport, repair_with};

/// How long to wait for iCloud to file a sent message itself before Snail appends the copy.
/// Checked rather than assumed (E4.17): filing it twice gives the user duplicate sent mail, and
/// not filing it loses it from Sent everywhere else.
const SENT_COPY_CHECKS: u32 = 3;
const SENT_COPY_WAIT: Duration = Duration::from_secs(2);

pub struct ICloudMail {
    pub account_id: i64,
    pub address: String,
    store: Arc<Store>,
    imap: ImapConfig,
    smtp: SmtpConfig,
    limits: Limits,
    auth_error: AuthError,
    budget: ConnectionBudget,
    runtime: tokio::runtime::Runtime,
    conn: Mutex<Option<Connection>>,
    backoff: Mutex<Backoff>,
}

impl ICloudMail {
    /// An account against iCloud's discovered endpoints (E3.5).
    pub fn new(
        store: Arc<Store>,
        account_id: i64,
        address: &str,
        endpoints: &ICloudEndpoints,
        username: &str,
        password: &str,
    ) -> Result<Self> {
        Self::with_configs(
            store,
            account_id,
            address,
            ImapConfig::icloud(
                &endpoints.imap.host,
                endpoints.imap.port,
                username,
                password,
            ),
            // iCloud SMTP takes the full address, whichever IMAP username variant worked.
            SmtpConfig::icloud(&endpoints.smtp.host, endpoints.smtp.port, address, password),
        )
    }

    /// An account against explicit servers (the integration tests' local Dovecot and SMTP sink).
    pub fn with_configs(
        store: Arc<Store>,
        account_id: i64,
        address: &str,
        imap: ImapConfig,
        smtp: SmtpConfig,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| anyhow!("start the IMAP runtime: {error}"))?;
        Ok(Self {
            account_id,
            address: address.to_string(),
            store,
            imap,
            smtp,
            limits: ICLOUD_LIMITS,
            auth_error: AuthError::AppPasswordRevoked,
            budget: ConnectionBudget::default(),
            runtime,
            conn: Mutex::new(None),
            backoff: Mutex::new(Backoff::default()),
        })
    }

    pub fn for_imap(mut self, auth_error: AuthError) -> Self {
        self.auth_error = auth_error;
        // Generic providers apply their own account- and message-specific limits.
        self.limits = Limits {
            max_message_bytes: usize::MAX,
            max_recipients_per_message: usize::MAX,
            max_messages_per_day: usize::MAX,
            max_recipients_per_day: usize::MAX,
        };
        self
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn budget(&self) -> &ConnectionBudget {
        &self.budget
    }

    /// Watch the Inbox with IDLE; `on_event` runs on the watcher's own thread (E4.15).
    pub fn watch_inbox(&self, on_event: Arc<dyn Fn(IdleEvent) + Send + Sync>) -> IdleWatcher {
        let inbox = self
            .store
            .mailbox_by_kind(self.account_id, "inbox")
            .ok()
            .flatten()
            .map(|(_, name)| name)
            .unwrap_or_else(|| "INBOX".into());
        IdleWatcher::spawn(self.imap.clone(), self.budget.clone(), inbox, on_event)
    }

    /// Read-only search in the matching server folders, without importing rows or bodies.
    pub fn search_remote(
        &self,
        criteria: &snail_core::store::SearchQuery,
    ) -> Result<crate::remote_search::Listing> {
        use crate::remote_search as rs;
        use snail_core::store::SmartMailbox;
        const MAX_FOLDERS: usize = 48;
        let query = rs::imap_query(criteria)?;
        let folders = self
            .store
            .mailboxes()?
            .into_iter()
            .filter(|f| f.account_id == self.account_id)
            .collect::<Vec<_>>();
        let scope = rs::scope_folder(criteria, &folders);
        // Tagged mail is anywhere: search every folder for the keyword.
        let tag = scope.filter(|folder| matches!(folder.kind.as_str(), "tag" | "label"));
        let query = match tag.map(|tag| self.store.tag_keyword(tag.id)).transpose()? {
            Some(Some(key)) => match snail_core::tags::label_name(&key) {
                Some(label) => format!("{query} X-GM-LABELS {}", quote(label)),
                None => format!("{query} KEYWORD {key}"),
            },
            _ => query,
        };
        let requested = if tag.is_some() {
            None
        } else {
            scope
                .map(|folder| folder.name.as_str())
                .or(criteria.mailbox.as_deref())
        };
        if criteria.mailbox_id.is_some() && requested.is_none() && tag.is_none() {
            return Ok(rs::Listing::default());
        }
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            let folders = folder::list_folders(conn).await?;
            let mut folders = folders.into_iter().filter(|(name, kind)| {
                if criteria.smart == Some(SmartMailbox::Inboxes) && kind != "inbox" { return false; }
                if kind == "label" { return false; }
                if let Some(wanted) = requested { return wanted.eq_ignore_ascii_case(name); }
                !matches!(kind.as_str(), "trash" | "junk" | "spam" | "drafts")
            }).collect::<Vec<_>>();
            folders.sort_by_key(|(_, kind)| !matches!(kind.as_str(), "inbox" | "archive" | "sent"));
            let mut listing = rs::Listing { limited:folders.len() > MAX_FOLDERS, ..Default::default() };
            folders.truncate(MAX_FOLDERS);
            let mut completed = 0;
            let mut first_error = None;
            let mut message_ids = std::collections::HashSet::new();
            for (name, kind) in folders {
                let validity = match conn.examine(&name).await {
                    Ok(validity) => validity,
                    Err(error) if error.kind == ImapErrorKind::Rejected => {
                        listing.limited = true;
                        first_error.get_or_insert(error);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let only = crate::imap::gmail::only(conn, &kind);
                let found = conn.uid_search(&format!("{query}{only}")).await?;
                completed += 1;
                let local = self.store.cached_imap_search_uids(self.account_id, &name, validity)?;
                let mut remaining = found.into_iter().filter(|uid| !local.contains(uid)).collect::<Vec<_>>();
                if remaining.is_empty() { continue; }
                remaining.sort_unstable_by(|a,b| b.cmp(a));
                listing.limited |= remaining.len() > rs::PAGE_SIZE * 2;
                remaining.truncate(rs::PAGE_SIZE * 2);
                let items = "(UID INTERNALDATE BODY.PEEK[HEADER.FIELDS (SUBJECT FROM TO CC BCC MESSAGE-ID DATE)]<0.32768>)";
                let fetched = conn.uid_fetch(&crate::imap::session::uid_set(&remaining), items).await?;
                for item in fetched {
                    if remaining.binary_search_by(|uid| item.uid.cmp(uid)).is_err() { continue; }
                    let Some(mut headers) = item.body else { continue };
                    headers.extend_from_slice(b"\r\n");
                    let Ok(parsed) = snail_core::mime::parse_raw(&headers) else { continue };
                    let epoch = item.internal_date.or(parsed.date);
                    if !rs::within_dates(criteria, epoch) { continue; }
                    if !criteria.participants.is_empty() {
                        let addresses = parsed.from_addr.iter().map(String::as_str)
                            .chain(parsed.to.iter().chain(&parsed.cc).chain(&parsed.bcc).map(|who| who.address.as_str()));
                        if !addresses.into_iter().any(|address| criteria.participants.iter().any(|who| who.eq_ignore_ascii_case(address))) { continue; }
                    }
                    if let Some(id) = parsed.message_id.filter(|id| !id.is_empty()) {
                        if !message_ids.insert(id) { continue; }
                    }
                    let from = match (parsed.from_name, parsed.from_addr) {
                        (Some(name),Some(address)) => Some(format!("{name} <{address}>")),
                        (name,address) => name.or(address),
                    };
                    listing.hits.push(rs::Hit {
                        key: rs::Key::ICloud { folder:name.clone(),uidvalidity:validity, uid:item.uid },
                        subject:parsed.subject,from,epoch,folder:Some(name.clone()),
                    });
                }
            }
            if completed == 0 && let Some(error) = first_error {
                return Err(error.into());
            }
            listing.hits.sort_by(|a,b| b.epoch.cmp(&a.epoch));
            listing.limited |= listing.hits.len() > rs::PAGE_SIZE;
            listing.hits.truncate(rs::PAGE_SIZE);
            Ok(listing)
        })
    }

    pub fn open_remote(
        &self,
        folder: &str,
        validity: u32,
        uid: u32,
    ) -> Result<crate::remote_search::Opened> {
        use crate::remote_search as rs;
        anyhow::ensure!(
            uid != 0 && !folder.chars().any(char::is_control) && folder.len() <= 2048,
            "Invalid iCloud result."
        );
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            anyhow::ensure!(
                conn.examine(folder).await? == validity,
                "This mailbox changed. Search iCloud again."
            );
            let bytes = conn
                .uid_fetch(
                    &uid.to_string(),
                    &format!("(UID BODY.PEEK[]<0.{}>)", rs::MAX_OPEN_BYTES + 1),
                )
                .await?
                .into_iter()
                .find(|item| item.uid == uid)
                .and_then(|item| item.body)
                .ok_or_else(|| anyhow!("This message is no longer on iCloud."))?;
            anyhow::ensure!(
                bytes.len() <= rs::MAX_OPEN_BYTES,
                "This iCloud message is larger than 64 MB."
            );
            Ok(rs::Opened {
                bytes,
                provider: rs::Provider::ICloud,
                received_gmail: false,
            })
        })
    }

    pub fn change_mailbox(&self, edit: crate::mailboxes::Edit) -> Result<()> {
        use crate::mailboxes::Edit;
        use futures::TryStreamExt as _;
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            let delimiter = {
                let timeout = conn.config.timeout;
                with_timeout(timeout, async {
                    let mut list = conn.session.list(None, Some(r#""""#)).await?;
                    let some = list.try_next().await?.and_then(|row| row.delimiter().map(str::to_string));
                    while list.try_next().await?.is_some() {}
                    Ok::<_, async_imap::error::Error>(some)
                }, "read mailbox hierarchy").await??
            };
            let timeout = conn.config.timeout;
            match edit {
                Edit::Create { name } => {
                    let wire = crate::mailboxes::imap_wire_name(&name);
                    with_timeout(timeout, conn.session.create(&wire), "create folder").await??;
                    let kind = if conn.caps.gmail { "label" } else { snail_core::labels::map_folder(&name).as_str() };
                    folder::register(&self.store, self.account_id, &[(wire, kind.to_string())])?;
                }
                Edit::Rename { folder, name } => {
                    let wire = crate::mailboxes::imap_wire_name(&name);
                    anyhow::ensure!(!self.store.server_folder_has_pending_mail(self.account_id, &folder, delimiter.as_deref())?,
                        "This folder has pending mail changes. Sync it before renaming or moving it.");
                    let label = folder.kind == "label";
                    let old = if label { crate::mailboxes::imap_wire_name(&folder.name) } else { folder.name.clone() };
                    with_timeout(timeout, conn.session.rename(&old, &wire), "rename folder").await??;
                    if label {
                        self.store.rename_imap_label(self.account_id, (&old, &folder.name), (&wire, &name))?;
                        return Ok(());
                    }
                    self.store.rename_imap_folder(self.account_id, &folder.name, &wire, delimiter.as_deref())?;
                }
                Edit::Delete { folder } => {
                    anyhow::ensure!(!self.store.server_folder_has_pending_mail(self.account_id, &folder, delimiter.as_deref())?,
                        "This folder has pending mail changes. Sync it before deleting it.");
                    let label = folder.kind == "label";
                    let wire = if label { crate::mailboxes::imap_wire_name(&folder.name) } else { folder.name.clone() };
                    folder::ensure_same(conn, &self.store, &folder, &wire).await?;
                    with_timeout(timeout, conn.session.delete(&wire), "delete folder").await??;
                    // Mail keeps its place when a Gmail label goes.
                    self.store.remove_server_folder(self.account_id, &folder, !label)?;
                }
            }
            Ok(())
        })
    }

    /// One full pass: push, send, pull (E4.13, E4.19, E4.17).
    pub fn sync(
        &self,
        options: &SyncOptions,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<SyncReport, SyncError> {
        let result = self.sync_inner(options, progress);
        if let Err(error) = &result {
            // A connection that failed mid-pass is in doubt; the next pass opens a fresh one.
            self.drop_connection();
            if let Some(imap) = error.downcast_ref::<ImapError>()
                && matches!(imap.kind, ImapErrorKind::Network | ImapErrorKind::Refused)
            {
                self.backoff
                    .lock()
                    .unwrap()
                    .failed(imap.kind, Instant::now());
            }
        }
        result.map_err(|error| to_sync_error(error, &self.auth_error))
    }

    fn sync_inner(
        &self,
        options: &SyncOptions,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<SyncReport> {
        let store = self.store.as_ref();
        let now = now_epoch() as i64;
        let mut report = SyncReport::default();

        // 1. Up: settled triage.
        let (pushed, draft_folder) = {
            let mut slot = self.conn.lock().unwrap();
            self.runtime.block_on(async {
                let conn = self.open(&mut slot).await?;
                let drafts = refresh_folders(conn, store, self.account_id).await?;
                let pushed =
                    ops::push_triage(conn, store, self.account_id, now - options.settle_secs, now)
                        .await?;
                Ok::<_, anyhow::Error>((pushed, drafts))
            })?
        };
        report.pushed = pushed.pushed;
        report.rejected = pushed.rejected;

        // Mail moved here from another account.
        report.pushed += crate::transfer::push(store, self.account_id, now, |transfer| {
            let mut slot = self.conn.lock().unwrap();
            self.runtime.block_on(async {
                match append(self.open(&mut slot).await?, transfer).await {
                    Ok(()) => Ok(None),
                    Err(error) if error.kind == ImapErrorKind::Rejected => {
                        Ok(Some(error.to_string()))
                    }
                    Err(error) => Err(error.into()),
                }
            })
        })?;

        // 2. Up: queued sends. The outbox calls back into `send` below.
        let sends = outbox::drain_sends_for(store, self, Some(self.account_id), 20, now)?;
        report.sent = sends.sent;
        report.send_failed = sends.failed + sends.dead;

        // Mail stored before conversations were joined in both directions.
        store.join_older_threads(self.account_id)?;

        // 3. Down: every enabled folder, Inbox first so new mail shows soonest.
        let mut folders: Vec<_> = store
            .enabled_mailboxes()?
            .into_iter()
            .filter(|mailbox| mailbox.account_id == self.account_id)
            .collect();
        let enabled_drafts = folders
            .iter()
            .find(|mailbox| mailbox.kind == "drafts")
            .map(|folder| folder.name.clone());
        folders.retain(|mailbox| !matches!(mailbox.kind.as_str(), "drafts" | "tag" | "label"));
        folders.sort_by_key(|mailbox| match mailbox.kind.as_str() {
            "inbox" => 0,
            "sent" => 1,
            "archive" => 3,
            "trash" => 4,
            _ => 5,
        });
        let since = now - i64::from(options.backfill_days) * 86_400;
        let mut budget = options.backfill_limit.max(1) * 4;
        for mailbox in &folders {
            let folder = Folder {
                id: mailbox.id,
                account_id: self.account_id,
                name: mailbox.name.clone(),
                kind: mailbox.kind.clone(),
            };
            let mut attempt = || {
                let mut slot = self.conn.lock().unwrap();
                self.runtime.block_on(async {
                    let conn = self.open(&mut slot).await?;
                    folder::sync_folder(conn, store, &folder, since, &mut budget, progress).await
                })
            };
            let mut result = attempt();
            // A dropped connection mid-folder (a server restart, another client deleting the
            // folder we had selected) gets one fresh connection before the pass gives up. The
            // folder's cursor was not written, so the retry starts it over cleanly.
            if result.as_ref().is_err_and(|error| {
                error
                    .downcast_ref::<ImapError>()
                    .is_some_and(|error| error.kind == ImapErrorKind::Network)
            }) {
                self.drop_connection();
                result = attempt();
            }
            let folder_report = match result {
                Ok(report) => report,
                // A folder deleted on the server since the last LIST: skip it, not the account.
                Err(error)
                    if error
                        .downcast_ref::<ImapError>()
                        .is_some_and(|error| error.kind == ImapErrorKind::Rejected) =>
                {
                    log::warn!("skipping {}: {error:#}", mailbox.name);
                    continue;
                }
                Err(error) => return Err(error),
            };
            report.inserted += folder_report.inserted;
            report.deleted += folder_report.deleted;
            report.relabelled += folder_report.reflagged;
            report.backfilled |= folder_report.first;
            report.backfill_more |= folder_report.more;
        }

        if let Some(local) = enabled_drafts {
            let attempt = || self.sync_drafts(&local, draft_folder.as_deref(), now);
            let mut result = attempt();
            if result.as_ref().is_err_and(|error| {
                error
                    .downcast_ref::<ImapError>()
                    .is_some_and(|error| error.kind == ImapErrorKind::Network)
            }) {
                self.drop_connection();
                result = attempt();
            }
            match result {
                Ok(changed) => report.relabelled += changed,
                Err(error) => log::warn!("IMAP Drafts sync: {error:#}"),
            }
        }

        // 4. Last and lowest: older mail for All mail (E23.9), with whatever budget is left
        // once every folder's new mail is in.
        if options.history.is_all() {
            for mailbox in &folders {
                let folder = Folder {
                    id: mailbox.id,
                    account_id: self.account_id,
                    name: mailbox.name.clone(),
                    kind: mailbox.kind.clone(),
                };
                let result = {
                    let mut slot = self.conn.lock().unwrap();
                    self.runtime.block_on(async {
                        let conn = self.open(&mut slot).await?;
                        folder::history_slice(conn, store, &folder, &mut budget, progress).await
                    })
                };
                match result {
                    Ok(slice) => {
                        report.history_inserted += slice.history_inserted;
                        report.history_more |= slice.history_more;
                    }
                    // History is never worth failing the pass over; the next pass resumes.
                    Err(error) => {
                        log::warn!("history of {}: {error:#}", mailbox.name);
                        report.history_more = true;
                        break;
                    }
                }
            }
        }
        store.recount_account(self.account_id)?;
        self.backoff.lock().unwrap().succeeded();
        Ok(report)
    }

    fn sync_drafts(
        &self,
        local_folder: &str,
        remote_folder: Option<&str>,
        now: i64,
    ) -> Result<usize> {
        let store = self.store.as_ref();
        store.note_draft_sync_attempt(self.account_id, now)?;
        let mut slot = self.conn.lock().unwrap();
        let conn = self.runtime.block_on(self.open(&mut slot))?;
        let folder = if let Some(name) = remote_folder {
            name
        } else if store
            .draft_replicas(self.account_id)?
            .iter()
            .any(|draft| draft.message.is_some() && !draft.private)
        {
            self.runtime
                .block_on(conn.command_codes(&format!("CREATE {}", quote(local_folder))))?;
            local_folder
        } else {
            return Ok(0);
        };
        let mailbox = store.ensure_mailbox(self.account_id, folder, "drafts")?;
        let mut provider = crate::drafts::ImapDrafts {
            conn,
            runtime: &self.runtime,
            folder,
        };
        crate::drafts::reconcile(store, self.account_id, mailbox, &mut provider, now)
    }

    /// Fetch this account's damaged messages again over IMAP, from every folder that holds a
    /// copy, and rewrite the packs that held them (E23.10). A copy whose UIDVALIDITY has changed
    /// since it was stored is not fetched; such a message is reported as unrepaired.
    pub fn repair_damaged(
        &self,
        damaged: &[DamagedMessage],
        now: i64,
    ) -> Result<RepairReport, SyncError> {
        let store = self.store.as_ref();
        repair_with(store, self.account_id, damaged, now, |message| {
            let ids: Vec<String> = store
                .imap_copies(self.account_id, &message.hash)
                .map_err(SyncError::Other)?
                .into_iter()
                .map(|(folder, uidvalidity, uid)| encode_id(&folder, uidvalidity, uid))
                .collect();
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            match self.fetch_raw(&ids) {
                Ok(fetched) => Ok(fetched.into_iter().map(|raw| raw.bytes).collect()),
                Err(error) => {
                    self.drop_connection();
                    let error = to_sync_error(error, &self.auth_error);
                    if matches!(error, SyncError::Auth(_)) {
                        return Err(error);
                    }
                    log::warn!("repair: {}: {error}", message.hash);
                    Ok(Vec::new())
                }
            }
        })
    }

    fn drop_connection(&self) {
        if let Some(conn) = self.conn.lock().unwrap().take() {
            self.runtime.block_on(conn.close());
        }
    }

    /// The account's connection, opened (or reopened) as needed. Callers hold the slot's lock
    /// and run inside `self.runtime`, whose reactor the connection's socket belongs to.
    async fn open<'a>(&self, slot: &'a mut Option<Connection>) -> Result<&'a mut Connection> {
        if let Some(conn) = slot.as_mut() {
            // A connection idle since the last pass may have been dropped by the server.
            let alive = with_timeout(conn.config.timeout, conn.session.noop(), "NOOP")
                .await
                .is_ok_and(|result| result.is_ok());
            if !alive && let Some(conn) = slot.take() {
                conn.close().await;
            }
        }
        if slot.is_none() {
            self.backoff.lock().unwrap().check(Instant::now())?;
            *slot = Some(Connection::open(&self.imap, &self.budget).await?);
        }
        Ok(slot.as_mut().expect("connection just opened"))
    }

    fn sent_folder(&self) -> Result<String> {
        Ok(self
            .store
            .mailbox_by_kind(self.account_id, "sent")?
            .map(|(_, name)| name)
            .unwrap_or_else(|| "Sent Messages".into()))
    }

    /// Make sure the server's Sent folder has the message we just sent, without filing it twice.
    fn ensure_sent_copy(&self, raw: &[u8]) -> Result<()> {
        let sent = self.sent_folder()?;
        let message_id = snail_core::mime::parse_raw(raw)
            .ok()
            .and_then(|parsed| parsed.message_id);
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            if conn.caps.gmail {
                // Gmail files everything sent through its server by itself.
                return Ok(());
            }
            let timeout = conn.config.timeout;
            if let Some(message_id) = message_id {
                for attempt in 0..SENT_COPY_CHECKS {
                    if attempt > 0 {
                        tokio::time::sleep(SENT_COPY_WAIT).await;
                    }
                    // Re-select each time: the server only shows new arrivals to a fresh
                    // SELECT (or a NOOP), and SEARCH runs against what is selected.
                    conn.select(&sent).await?;
                    if is_filed(conn, &message_id).await? {
                        return Ok(());
                    }
                }
            }
            with_timeout(
                timeout,
                conn.session.append(&sent, Some("(\\Seen)"), None, raw),
                "APPEND",
            )
            .await?
            .map_err(|error| crate::imap::session::classify(error, "APPEND"))?;
            Ok(())
        })
    }

    fn send_inner(&self, raw: &[u8]) -> Result<()> {
        let now = now_epoch() as i64;
        let envelope = snail_core::mime::smtp_envelope(raw)
            .map_err(|error| TerminalSendError(format!("{error:#}")))?;
        let usage = DailyUsage::load(&self.store, self.account_id, now)?;
        smtp::check_limits(raw.len(), envelope.recipients.len(), &usage, &self.limits)?;
        match self.runtime.block_on(smtp::send(&self.smtp, raw)) {
            Ok(_) => {}
            Err(error) => {
                return Err(match error.kind {
                    SmtpErrorKind::Quota => TerminalSendError(format!(
                        "The mail server refused the message as over its sending limit; try again \
                         tomorrow. ({})",
                        error.message
                    ))
                    .into(),
                    SmtpErrorKind::Rejected => TerminalSendError(error.to_string()).into(),
                    SmtpErrorKind::Uncertain => {
                        // It may count towards today's limit too.
                        DailyUsage::record(
                            &self.store,
                            self.account_id,
                            envelope.recipients.len(),
                            now,
                        )?;
                        UncertainSendError(error.to_string()).into()
                    }
                    SmtpErrorKind::Auth => self.auth_error.clone().into(),
                    SmtpErrorKind::Temporary | SmtpErrorKind::Tls => error.into(),
                });
            }
        }
        DailyUsage::record(&self.store, self.account_id, envelope.recipients.len(), now)?;
        if let Err(error) = self.ensure_sent_copy(raw) {
            // Delivered is delivered: a missing server copy must not turn into a resend.
            log::warn!("sent, but could not file the copy in Sent: {error:#}");
        }
        Ok(())
    }
}

/// Whether the selected folder has this message.
async fn is_filed(conn: &mut Connection, message_id: &str) -> crate::imap::ImapResult<bool> {
    let found = conn
        .uid_search(&format!("HEADER Message-ID {}", quote(message_id)))
        .await?;
    Ok(!found.is_empty())
}

/// Put a message from another account into a folder.
async fn append(
    conn: &mut Connection,
    transfer: &snail_core::store::Transfer,
) -> crate::imap::ImapResult<()> {
    let label = transfer.folder.kind == "label";
    let folder = if label {
        crate::mailboxes::imap_wire_name(&transfer.folder.name)
    } else {
        transfer.folder.name.clone()
    };
    if let Some(message_id) = crate::transfer::sent_before(transfer) {
        conn.select(&folder).await?;
        let found = conn
            .uid_search(&format!("HEADER Message-ID {}", quote(&message_id)))
            .await?;
        if !found.is_empty() {
            return Ok(());
        }
    }
    let mut flags = Vec::new();
    if !transfer.unread {
        flags.push("\\Seen");
    }
    if transfer.starred {
        flags.push("\\Flagged");
    }
    flags.extend(transfer.tags.iter().map(String::as_str));
    let flags = format!("({})", flags.join(" "));
    let received = transfer
        .received
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
        .map(|at| at.format("\"%d-%b-%Y %H:%M:%S +0000\"").to_string());
    // Longer than a command gets, for a large attachment on a slow line.
    let timeout = conn.config.timeout + Duration::from_secs(transfer.raw.len() as u64 / 20_000);
    with_timeout(
        timeout,
        conn.session
            .append(&folder, Some(&flags), received.as_deref(), &transfer.raw),
        "APPEND",
    )
    .await?
    .map_err(|error| crate::imap::session::classify(error, "APPEND"))
}

/// Bring the local mailbox list in line with the server's (new folders appear; E4.18).
async fn refresh_folders(
    conn: &mut Connection,
    store: &Store,
    account_id: i64,
) -> Result<Option<String>> {
    let folders = folder::list_folders(conn).await?;
    folder::register(store, account_id, &folders)?;
    Ok(folders
        .into_iter()
        .rfind(|(_, kind)| kind == "drafts")
        .map(|(name, _)| name))
}

fn to_sync_error(error: anyhow::Error, auth_error: &AuthError) -> SyncError {
    if let Some(auth) = error.downcast_ref::<AuthError>() {
        return SyncError::Auth(auth.clone());
    }
    if error
        .downcast_ref::<ImapError>()
        .is_some_and(|error| error.kind == ImapErrorKind::Auth)
    {
        return SyncError::Auth(auth_error.clone());
    }
    SyncError::Other(error)
}

impl MailProvider for ICloudMail {
    /// IMAP changes are per folder and need the local UID set to see deletions, so the account
    /// syncs through [`ICloudMail::sync`]; this reports a folder's new UIDs since its cursor.
    fn list_changes(&self, cursor: &SyncState) -> Result<Changes> {
        let uidnext = cursor
            .cursor_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|value| value.get("uidnext")?.as_u64())
            .unwrap_or(1);
        let folder = cursor.collection.clone();
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            let selected = conn.select(&folder).await?;
            let uidvalidity = selected.uid_validity.unwrap_or(0);
            let changed = cursor
                .uidvalidity
                .is_some_and(|known| known != i64::from(uidvalidity));
            let uids = conn.uid_search(&format!("UID {uidnext}:*")).await?;
            let mut added: Vec<u32> = uids
                .into_iter()
                .filter(|uid| u64::from(*uid) >= uidnext)
                .collect();
            added.sort_unstable();
            Ok(Changes {
                added: added
                    .into_iter()
                    .map(|uid| encode_id(&folder, uidvalidity, uid))
                    .collect(),
                next_cursor: selected
                    .uid_next
                    .map(|uidnext| format!("{{\"uidnext\":{uidnext}}}")),
                full_resync: changed,
                ..Default::default()
            })
        })
    }

    /// Raw bytes for ids of the form `folder\u{1f}uidvalidity\u{1f}uid`.
    fn fetch_raw(&self, ids: &[String]) -> Result<Vec<RawMessage>> {
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            let mut out = Vec::new();
            for id in ids {
                let Some((folder, uidvalidity, uid)) = decode_id(id) else {
                    continue;
                };
                if conn.select(&folder).await?.uid_validity != Some(uidvalidity) {
                    continue;
                }
                let fetched = conn
                    .uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])")
                    .await?;
                if let Some(bytes) = fetched.into_iter().find_map(|fetch| fetch.body) {
                    out.push(RawMessage {
                        provider_id: id.clone(),
                        bytes,
                    });
                }
            }
            Ok(out)
        })
    }

    /// Triage reaches the server through the queued ops (`ops::push_triage`), which know where
    /// each row lives on both sides; a bare `RemoteOp` does not, so it is reported as not done.
    fn apply(&self, ops: &[RemoteOp]) -> Result<Vec<OpOutcome>> {
        Ok(ops
            .iter()
            .map(|op| OpOutcome {
                id: match op {
                    RemoteOp::Archive { id }
                    | RemoteOp::Trash { id }
                    | RemoteOp::MarkRead { id, .. }
                    | RemoteOp::Label { id, .. }
                    | RemoteOp::Move { id, .. } => id.clone(),
                    RemoteOp::Send { .. } => String::new(),
                },
                ok: false,
                terminal: true,
                error: Some("IMAP triage is pushed from the op queue".into()),
            })
            .collect())
    }

    fn send(&self, raw: &[u8]) -> Result<()> {
        self.send_inner(raw)
    }

    fn find_sent(&self, raw: &[u8]) -> Result<bool> {
        let Some(message_id) = snail_core::mime::parse_raw(raw)?.message_id else {
            return Ok(false);
        };
        let sent = self.sent_folder()?;
        let mut slot = self.conn.lock().unwrap();
        self.runtime.block_on(async {
            let conn = self.open(&mut slot).await?;
            conn.select(&sent).await?;
            Ok(is_filed(conn, &message_id).await?)
        })
    }
}

/// A provider id for an IMAP message. The separator cannot appear in a mailbox name.
pub fn encode_id(folder: &str, uidvalidity: u32, uid: u32) -> String {
    format!("{folder}\u{1f}{uidvalidity}\u{1f}{uid}")
}

pub fn decode_id(id: &str) -> Option<(String, u32, u32)> {
    let mut parts = id.split('\u{1f}');
    let folder = parts.next()?.to_string();
    let uidvalidity = parts.next()?.parse().ok()?;
    let uid = parts.next()?.parse().ok()?;
    Some((folder, uidvalidity, uid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_round_trip_folder_names_with_spaces_and_slashes() {
        let id = encode_id("Archive/2026 Receipts", 1_502_348_654, 42);
        assert_eq!(
            decode_id(&id),
            Some(("Archive/2026 Receipts".into(), 1_502_348_654, 42))
        );
        assert_eq!(decode_id("nonsense"), None);
    }
}
