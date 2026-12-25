//! Accounts and background sync for the app (plan.md E3, E4, E14.3, E16.9). A **model**, not a
//! view: like `mail_model` it may touch the store, and it is the only place the app talks to the
//! keychain or the network for mail.
//!
//! One loop per app. It wakes every second but only runs a pass when one is due: on a fixed poll,
//! as soon as a queued local change has outlived its undo window, or right after a sign-in. The
//! pass itself (`snail_services::sync`) runs on the background executor; the loop only moves
//! progress and results back to the main thread, where the shell hears about them as
//! [`SyncChanged`].

use crate::crash::{SpawnGuarded as _, guard, is_panic};
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::*;

use snail_core::store::{AccountRow, AccountState, OfflineHistory, Store};
use snail_services::auth::{AccountStore, AuthError, GoogleOAuth};
use snail_services::caldav_account::CALDAV_KIND;
use snail_services::icloud_mail::ICloudMail;
use snail_services::imap::{IdleEvent, IdleWatcher};
use snail_services::scheduler::{FailureClass, ScheduleKey, SyncScheduler};
use snail_services::secrets::KeyringStore;
use snail_services::sync::{
    self as mail_sync, GmailAccount, GoogleTokens, SyncError, SyncOptions, SyncReport,
};

use crate::notify::NotificationBackend as _;

/// How often the running pass's progress is copied to the UI, and so how often mail streaming in
/// during a first sync appears in the list.
/// How often a changed sync interval or a new calendar is looked for.
const SCHEDULE_REFRESH: Duration = Duration::from_secs(10);
/// The longest wait between looks for snoozed mail that is due.
const SNOOZE_CHECK: Duration = Duration::from_secs(5);
const PROGRESS_TICK: Duration = Duration::from_millis(750);

/// What the sidebar footer says about sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    /// Nothing has run yet this session.
    Starting,
    /// A pass is running. `first` is a first sync (or a resync), with `done` of `total` fetched.
    Syncing {
        first: bool,
        done: usize,
        total: usize,
    },
    UpToDate {
        at: Instant,
    },
    /// Could not reach Gmail. Offline is normal; the loop retries on its own.
    Offline(String),
    /// The provider is reachable but asked us to slow down, or returned a transient server error.
    Retrying(String),
    /// A terminal provider policy/error that is not fixed by retrying.
    Attention(String),
    /// Only the user can fix this: sign in again.
    NeedsSignIn {
        address: String,
        message: String,
    },
    /// No OAuth client is configured yet.
    NoClient,
}

/// Emitted whenever the store may have changed or the status did.
pub struct SyncChanged;
pub struct ContactsChanged;

#[derive(Clone, Debug)]
pub struct AccountSyncSummary {
    pub id: i64,
    pub address: String,
    pub status: SyncStatus,
    pub last_sync: Option<i64>,
    pub pending: i64,
    pub dead: i64,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SyncOverview {
    pub accounts: usize,
    pub last_sync: Option<i64>,
    pub pending: i64,
    pub dead: i64,
}

pub struct SyncHub {
    store: Arc<Store>,
    accounts: Arc<AccountStore>,
    enabled: bool,
    status: SyncStatus,
    account_status: HashMap<i64, SyncStatus>,
    /// The user asked to sign in again (or add the account) from inside the app.
    reconnecting: bool,
    /// Accounts with warm access tokens, reused across passes.
    live: HashMap<i64, Arc<GmailAccount>>,
    /// iCloud accounts with their IMAP connection kept open between passes (E4.16).
    imap_live: HashMap<i64, Arc<ICloudMail>>,
    /// One IDLE watcher per iCloud account, on its Inbox (E4.15).
    idle: HashMap<i64, IdleWatcher>,
    /// Accounts whose server has no IDLE: they rely on the ordinary poll and are not re-watched.
    /// Shared with the watchers, which find out on their own threads.
    idle_unsupported: Arc<Mutex<HashSet<i64>>>,
    /// Accounts an IDLE watcher has flagged since the last tick, set from the watchers' threads.
    idle_signals: Arc<Mutex<HashSet<i64>>>,
    /// A freshly authenticated account remains here until the user confirms collection choices.
    pending_setup: Option<i64>,
    running: bool,
    contacts_running: HashSet<i64>,
    replaced_connections: HashSet<i64>,
    scheduler: SyncScheduler,
    forced_accounts: HashSet<i64>,
    auth_prompted: HashSet<i64>,
    probing_network: bool,
    network_probe_due: Instant,
    refreshing_tokens: bool,
    token_refresh_due: Instant,
    power_probe_due: Instant,
    schedule_due: Instant,
    scheduled_accounts: Vec<i64>,
    /// Per-account receive watermarks. A first sync or an unrelated account failure cannot
    /// swallow fresh mail from another account in the same pass.
    notification_start: i64,
    notified_through: HashMap<i64, i64>,
    /// Gmail accounts whose complete-history download has another slice ready (E20.3).
    history_due: HashSet<i64>,
    /// Each account as last read: what drawing uses while the store is busy.
    account_states: RefCell<Vec<AccountState>>,
    /// Whether there is mail on this computer, as last read, for the same reason.
    local_mail: Cell<bool>,
    _loop: Task<()>,
}

/// A notification was clicked: show this message.
pub struct NotificationTriage {
    pub message: i64,
    pub operation: i64,
    pub action: snail_core::store::AlertAction,
}
impl EventEmitter<NotificationTriage> for SyncHub {}

pub struct OpenMessage(pub i64);
pub struct OpenCalendarAt {
    pub event_id: i64,
    pub occurrence_start: i64,
}

pub struct ReminderNotice {
    pub id: i64,
    pub open: bool,
    pub undo: Option<snail_core::store::ReminderSnapshot>,
}

impl EventEmitter<ReminderNotice> for SyncHub {}

pub struct OpenDayPlan(pub chrono::NaiveDate);
impl EventEmitter<OpenDayPlan> for SyncHub {}

/// A file or link from outside Snail that one of the workspaces handles.
pub enum OpenExternal {
    /// An `.ics` file.
    Calendar(PathBuf),
    /// A `webcal:` link.
    CalendarLink(String),
    /// A `feed:` link, as a web address.
    Feed(String),
    /// An OPML file.
    FeedList(PathBuf),
}
impl EventEmitter<OpenExternal> for SyncHub {}

pub struct OpenTimelineDay(pub chrono::NaiveDate);
impl EventEmitter<OpenTimelineDay> for SyncHub {}

impl EventEmitter<OpenMessage> for SyncHub {}
impl EventEmitter<FeedItemNotification> for SyncHub {}

/// A feed article's notification was answered (backlog-rss R7.1): open it, or only mark it read.
pub struct FeedItemNotification {
    /// `None` for the "N new articles" summary: just show Feeds.
    pub id: Option<i64>,
    pub mark_read: bool,
}
impl EventEmitter<OpenCalendarAt> for SyncHub {}

impl EventEmitter<SyncChanged> for SyncHub {}
impl EventEmitter<ContactsChanged> for SyncHub {}

struct Global(Entity<SyncHub>);
impl gpui_kit::Global for Global {}

enum RemoteSource {
    Gmail(Arc<GmailAccount>, Arc<Store>),
    ICloud(Arc<ICloudMail>),
}

/// A pass's inputs, gathered on the main thread and moved to the background.
struct Job {
    store: Arc<Store>,
    accounts: Arc<AccountStore>,
    rows: Vec<AccountRow>,
    imap_rows: Vec<AccountRow>,
    /// Calendar-only CalDAV servers (backlog-calendar C1.6).
    caldav_rows: Vec<AccountRow>,
    live: HashMap<i64, Arc<GmailAccount>>,
    imap_live: HashMap<i64, Arc<ICloudMail>>,
    /// Each Gmail account's offline history policy (backlog E20.1), read from Settings.
    history: HashMap<i64, OfflineHistory>,
    /// Only the complete-history slice for `rows`, nothing live (E20.3): the lowest-priority
    /// work, run when no live sync is due.
    history_only: bool,
}

#[derive(Default)]
struct Progress {
    first: bool,
    done: usize,
    total: usize,
    /// Bumped whenever a batch lands, so the UI knows to re-read the list.
    batches: usize,
}

struct PassResult {
    live: HashMap<i64, Arc<GmailAccount>>,
    imap_live: HashMap<i64, Arc<ICloudMail>>,
    no_client: bool,
    /// Advance these account watermarks after the pass. `false` is history, not a notification.
    notification_accounts: Vec<(i64, bool)>,
    attempted: Vec<AccountRow>,
    outcomes: Vec<(AccountRow, Result<SyncReport, SyncError>)>,
    history_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupCollectionKind {
    Mailbox,
    Calendar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCollection {
    pub id: i64,
    pub kind: SetupCollectionKind,
    pub name: String,
    pub color: Option<String>,
    pub enabled: bool,
}

impl SyncHub {
    /// Create the hub and make it reachable from any window via [`SyncHub::global`].
    /// The store this hub syncs into (the Compression window reads labels from it).
    pub fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    pub fn install(store: Arc<Store>, enabled: bool, cx: &mut App) -> Entity<SyncHub> {
        let hub = cx.new(|cx| SyncHub::new(store, enabled, cx));
        cx.set_global(Global(hub.clone()));
        hub
    }

    pub fn global(cx: &App) -> Option<Entity<SyncHub>> {
        cx.try_global::<Global>().map(|global| global.0.clone())
    }

    fn new(store: Arc<Store>, enabled: bool, cx: &mut Context<Self>) -> Self {
        let accounts = Arc::new(AccountStore::new(
            store.clone(),
            Arc::new(KeyringStore::new()),
        ));
        // Snoozes are local and must turn over even on an offline or slow network pass.
        let snoozes = store.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let store = snoozes.clone();
                let result = cx
                    .background_executor()
                    .spawn_guarded(async move {
                        let now = current_epoch();
                        let next = store.next_mail_snooze()?;
                        let woken = if next.is_some_and(|due| due <= now) {
                            store.wake_mail_snoozes(now)?
                        } else {
                            0
                        };
                        let wait = next.map_or(SNOOZE_CHECK, |due| {
                            Duration::from_secs(due.saturating_sub(now).max(1) as u64)
                                .min(SNOOZE_CHECK)
                        });
                        anyhow::Ok((woken, wait))
                    })
                    .await;
                let wait = result.as_ref().map_or(SNOOZE_CHECK, |(_, wait)| *wait);
                let alive = this.update(cx, |hub, cx| match result {
                    Ok((count, _)) if count > 0 => hub.local_mail_changed(cx),
                    Err(error) => log::warn!("could not bring snoozed mail back: {error:#}"),
                    _ => {}
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(wait).await;
            }
        })
        .detach();
        if enabled {
            // Contacts share calendar's pull cadence, but their discovery/photos must not hold
            // up mail, calendar, or scheduled sends.
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    if this.update(cx, |hub, cx| hub.poll_contacts(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        let run = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let Ok(job) = this.update(cx, |hub, cx| hub.take_job(cx)) else {
                    break;
                };
                let Some(job) = job else {
                    continue;
                };
                let progress = Arc::new(Mutex::new(Progress::default()));
                let finished = Arc::new(Mutex::new(None));
                {
                    let progress = progress.clone();
                    let finished = finished.clone();
                    cx.background_executor()
                        .spawn_guarded(async move {
                            // Without a result the loop would wait for this pass forever.
                            let attempted = job.attempted();
                            let history_only = job.history_only;
                            let result = guard(|| Some(run_pass(job, &progress)))
                                .unwrap_or_else(|| PassResult::panicked(attempted, history_only));
                            *finished.lock().unwrap() = Some(result);
                        })
                        .detach();
                }
                let mut seen_batches = 0;
                loop {
                    cx.background_executor().timer(PROGRESS_TICK).await;
                    if let Some(result) = finished.lock().unwrap().take() {
                        this.update(cx, |hub, cx| hub.finish(result, cx)).ok();
                        break;
                    }
                    let (first, done, total, batches) = {
                        let progress = progress.lock().unwrap();
                        (
                            progress.first,
                            progress.done,
                            progress.total,
                            progress.batches,
                        )
                    };
                    let landed = batches != seen_batches;
                    seen_batches = batches;
                    let alive = this.update(cx, |hub, cx| {
                        let status = SyncStatus::Syncing { first, done, total };
                        if hub.status != status || landed {
                            hub.status = status;
                            cx.emit(SyncChanged);
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }
        });
        // The object migration (E20.7) and the mail archive (E23) run on one background-priority
        // thread under the Compression window's controls (E26).
        crate::compression_worker::start(store.clone());
        let notification_start = store.notification_watermark().unwrap_or(0);
        let remote_accounts = store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .filter(|account| account.kind != "local")
            .collect::<Vec<_>>();
        let local_mail = Cell::new(store.has_local_mail().unwrap_or(false));
        let account_states = RefCell::new(
            remote_accounts
                .iter()
                .map(|account| AccountState {
                    kind: account.kind.clone(),
                    last_sync: None,
                    ops: Default::default(),
                })
                .collect(),
        );
        let account_status = remote_accounts
            .into_iter()
            .map(|account| (account.id, SyncStatus::Starting))
            .collect();
        Self {
            store,
            accounts,
            enabled,
            status: SyncStatus::Starting,
            account_status,
            reconnecting: false,
            live: HashMap::new(),
            imap_live: HashMap::new(),
            idle: HashMap::new(),
            idle_unsupported: Arc::new(Mutex::new(HashSet::new())),
            idle_signals: Arc::new(Mutex::new(HashSet::new())),
            pending_setup: None,
            running: false,
            contacts_running: HashSet::new(),
            replaced_connections: HashSet::new(),
            scheduler: SyncScheduler::default(),
            forced_accounts: HashSet::new(),
            auth_prompted: HashSet::new(),
            probing_network: false,
            network_probe_due: Instant::now(),
            refreshing_tokens: false,
            token_refresh_due: Instant::now() + Duration::from_secs(5 * 60),
            power_probe_due: Instant::now(),
            schedule_due: Instant::now(),
            scheduled_accounts: Vec::new(),
            notification_start,
            notified_through: HashMap::new(),
            history_due: HashSet::new(),
            account_states,
            local_mail,
            _loop: run,
        }
    }

    pub fn search_targets(&self) -> Vec<snail_services::remote_search::Target> {
        use snail_services::remote_search::{Provider, Target};
        self.remote_accounts()
            .into_iter()
            .filter_map(|row| {
                Some(Target {
                    account: row.id,
                    address: row.address,
                    provider: Provider::for_kind(&row.kind)?,
                })
            })
            .collect()
    }

    pub fn search_remote(
        &self,
        target: snail_services::remote_search::Target,
        criteria: snail_core::store::SearchQuery,
        next: Option<String>,
        cx: &App,
    ) -> Task<anyhow::Result<snail_services::remote_search::Listing>> {
        let client = self.search_source(&target, cx);
        cx.background_executor().spawn_guarded(async move {
            match client.await? {
                RemoteSource::Gmail(account, store) => {
                    account.search_remote(&store, &criteria, next.as_deref())
                }
                RemoteSource::ICloud(account) => account.search_remote(&criteria),
            }
        })
    }

    pub fn open_remote(
        &self,
        target: snail_services::remote_search::Target,
        key: snail_services::remote_search::Key,
        cx: &App,
    ) -> Task<anyhow::Result<snail_services::remote_search::Opened>> {
        use snail_services::remote_search::Key;
        let client = self.search_source(&target, cx);
        cx.background_executor().spawn_guarded(async move {
            match (client.await?, key) {
                (RemoteSource::Gmail(account, _), Key::Gmail(id)) => account.open_remote(&id),
                (
                    RemoteSource::ICloud(account),
                    Key::ICloud {
                        folder,
                        uidvalidity,
                        uid,
                    },
                ) => account.open_remote(&folder, uidvalidity, uid),
                _ => anyhow::bail!("That result belongs to a different mail server."),
            }
        })
    }

    fn search_source(
        &self,
        target: &snail_services::remote_search::Target,
        cx: &App,
    ) -> Task<anyhow::Result<RemoteSource>> {
        use snail_services::remote_search::Provider;
        let enabled = self.enabled;
        let target = target.clone();
        let provider = target.provider;
        let gmail = self.live.get(&target.account).cloned();
        let icloud = self.imap_live.get(&target.account).cloned();
        let store = self.store.clone();
        let accounts = self.accounts.clone();
        cx.background_executor().spawn_guarded(async move {
            use anyhow::Context as _;
            anyhow::ensure!(enabled, "Server connections are disabled.");
            let row = store
                .accounts()?
                .into_iter()
                .find(|row| {
                    row.id == target.account
                        && row.address == target.address
                        && Provider::for_kind(&row.kind) == Some(provider)
                })
                .context("That mail account is no longer connected.")?;
            match provider {
                Provider::Gmail => {
                    let account = if let Some(gmail) = gmail {
                        gmail
                    } else {
                        let oauth = accounts
                            .google_client()?
                            .context("No Google client is configured.")?;
                        Arc::new(GmailAccount::new(
                            &row,
                            GoogleTokens::new(oauth, accounts.clone(), &row.address),
                        )?)
                    };
                    Ok(RemoteSource::Gmail(account, store))
                }
                Provider::ICloud => {
                    let account = if let Some(icloud) = icloud {
                        icloud
                    } else {
                        let password = accounts
                            .icloud_app_password(&row.address)?
                            .context("Reconnect iCloud in Settings → Accounts.")?;
                        Arc::new(connect_icloud_mail(&store, &accounts, &row, &password)?)
                    };
                    Ok(RemoteSource::ICloud(account))
                }
            }
        })
    }

    pub fn status(&self) -> &SyncStatus {
        &self.status
    }

    pub fn mail_provider_name(&self, id: i64) -> &'static str {
        snail_services::imap_account::Settings::load(&self.store, id)
            .map(|settings| settings.preset.name())
            .unwrap_or("IMAP")
    }

    pub fn connection_summary(
        &self,
        account_id: i64,
        address: &str,
    ) -> (SyncStatus, Option<i64>, Option<String>) {
        let health = self
            .store
            .account_connection(account_id)
            .unwrap_or_default();
        let status = show_connection_status(self.account_status.get(&account_id), &health, address);
        let last_success = health
            .last_success
            .or_else(|| self.store.account_last_sync(account_id).ok().flatten());
        let last_error = match &status {
            SyncStatus::NoClient => {
                Some(tr("No Google app client is configured. Reconnect to configure it.").into())
            }
            SyncStatus::NeedsSignIn { message, .. }
            | SyncStatus::Offline(message)
            | SyncStatus::Retrying(message)
            | SyncStatus::Attention(message) => Some(message.clone()),
            _ => health.last_error,
        };
        (status, last_success, last_error)
    }

    pub fn account_summaries(&self) -> Vec<AccountSyncSummary> {
        self.remote_accounts()
            .into_iter()
            .map(|account| {
                let counts = self
                    .store
                    .op_counts_for_account(account.id)
                    .unwrap_or_default();
                let (status, last_sync, last_error) =
                    self.connection_summary(account.id, &account.address);
                AccountSyncSummary {
                    id: account.id,
                    address: account.address,
                    status,
                    last_sync,
                    pending: counts.outstanding(),
                    dead: counts.dead,
                    last_error: last_error
                        .or_else(|| self.store.latest_dead_op_error(account.id).unwrap_or(None)),
                }
            })
            .collect()
    }

    /// The accounts for drawing. Every frame asks, so this never waits for the store: on a large
    /// mailbox another read can hold it for seconds.
    fn account_states(&self) -> std::cell::Ref<'_, Vec<AccountState>> {
        if let Some(Ok(mut states)) = self.store.account_states_if_free() {
            states.retain(|account| account.kind != "local");
            self.account_states.replace(states);
        }
        self.account_states.borrow()
    }

    /// Whether there is mail on this computer, for drawing. Never waits for the store either.
    fn has_local_mail(&self) -> bool {
        if let Some(Ok(local_mail)) = self.store.has_local_mail_if_free() {
            self.local_mail.set(local_mail);
        }
        self.local_mail.get()
    }

    pub fn overview(&self) -> SyncOverview {
        let accounts = self.account_states();
        SyncOverview {
            accounts: accounts.len(),
            last_sync: accounts
                .iter()
                .filter_map(|account| account.last_sync)
                .max(),
            pending: accounts
                .iter()
                .map(|account| account.ops.outstanding())
                .sum(),
            dead: accounts.iter().map(|account| account.ops.dead).sum(),
        }
    }

    /// Accounts that sync with a provider (the `local` one holds `.eml` imports).
    fn remote_accounts(&self) -> Vec<AccountRow> {
        self.store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .filter(|account| account.kind != "local")
            .collect()
    }

    /// Show onboarding instead of the mailbox: there is no account yet, or the user asked to
    /// (re)connect one.
    pub fn needs_onboarding(&self) -> bool {
        self.reconnecting
            || self
                .account_states()
                .iter()
                .all(|account| account.kind == CALDAV_KIND)
                && !self.has_local_mail()
    }

    pub fn has_accounts(&self) -> bool {
        !self.remote_accounts().is_empty()
    }

    /// A first sync is running, so an empty mailbox means "not here yet", not "empty".
    pub fn is_first_sync(&self) -> bool {
        matches!(self.status, SyncStatus::Syncing { first: true, .. })
            || (self.status == SyncStatus::Starting && self.enabled)
    }

    /// Open onboarding over the mailbox, to reconnect an account or fix the OAuth client.
    pub fn begin_reconnect(&mut self, cx: &mut Context<Self>) {
        self.reconnecting = true;
        cx.emit(SyncChanged);
        cx.notify();
    }

    /// Leave a reconnect the user started without finishing it.
    pub fn cancel_reconnect(&mut self, cx: &mut Context<Self>) {
        self.reconnecting = false;
        cx.emit(SyncChanged);
        cx.notify();
    }

    /// Run a pass now rather than at the next poll.
    pub fn sync_now(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        for account in self.remote_accounts() {
            self.scheduler.force_account(account.id, now);
            self.forced_accounts.insert(account.id);
        }
        cx.notify();
    }

    pub fn local_mail_changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(SyncChanged);
        cx.notify();
    }

    pub(crate) fn reminders_changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(SyncChanged);
        cx.notify();
    }

    pub(crate) fn reminder_accounts(&self) -> Arc<AccountStore> {
        self.accounts.clone()
    }

    pub fn sync_account_now(&mut self, account_id: i64, cx: &mut Context<Self>) {
        if self.pending_setup == Some(account_id) {
            self.pending_setup = None;
            self.reconnecting = false;
        }
        self.auth_prompted.remove(&account_id);
        self.scheduler.force_account(account_id, Instant::now());
        self.forced_accounts.insert(account_id);
        self.account_status
            .entry(account_id)
            .or_insert(SyncStatus::Starting);
        cx.notify();
    }

    pub fn stage_account_setup(&mut self, account_id: i64, cx: &mut Context<Self>) {
        self.pending_setup = Some(account_id);
        self.reconnecting = false;
        self.scheduler.suspend_account(account_id);
        self.forced_accounts.remove(&account_id);
        self.account_status.insert(account_id, SyncStatus::Starting);
        cx.notify();
    }

    pub fn replace_connection(&mut self, account_id: i64, cx: &mut Context<Self>) {
        self.live.remove(&account_id);
        self.imap_live.remove(&account_id);
        self.idle.remove(&account_id);
        self.idle_unsupported.lock().unwrap().remove(&account_id);
        if self.running {
            self.replaced_connections.insert(account_id);
        }
        let _ = self
            .store
            .record_account_connection(account_id, None, None, false);
        self.account_status.insert(account_id, SyncStatus::Starting);
        self.sync_account_now(account_id, cx);
        cx.emit(SyncChanged);
    }

    pub fn forget_account(&mut self, account_id: i64, cx: &mut Context<Self>) {
        self.live.remove(&account_id);
        self.imap_live.remove(&account_id);
        self.idle.remove(&account_id);
        if self.running {
            self.replaced_connections.insert(account_id);
        }
        self.scheduler.remove_account(account_id);
        self.forced_accounts.remove(&account_id);
        self.auth_prompted.remove(&account_id);
        self.account_status.remove(&account_id);
        if self.pending_setup == Some(account_id) {
            self.pending_setup = None;
        }
        cx.emit(SyncChanged);
        cx.notify();
    }

    pub fn set_account_cadence(&mut self, account_id: i64, minutes: u32, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.scheduler.register(
            ScheduleKey::new(account_id, "mail"),
            Duration::from_secs(u64::from(minutes) * 60),
            now,
        );
        self.scheduler.mark_success(account_id, now);
        cx.notify();
    }

    /// Window activation is a one-shot nudge, not a tighter permanent timer (E16.1).
    pub fn set_foreground(&mut self, foreground: bool, cx: &mut Context<Self>) {
        self.scheduler.set_foreground(foreground, Instant::now());
        if foreground {
            cx.notify();
        }
    }

    pub fn setup_collections(&self) -> Vec<SetupCollection> {
        let Some(account_id) = self.pending_setup else {
            return Vec::new();
        };
        let mut result = Vec::new();
        let account_kind = self
            .store
            .accounts()
            .ok()
            .and_then(|rows| rows.into_iter().find(|row| row.id == account_id))
            .map(|row| row.kind)
            .unwrap_or_default();
        if let Ok(mailboxes) = self.store.mailboxes() {
            for mailbox in mailboxes
                .into_iter()
                .filter(|mailbox| mailbox.account_id == account_id)
                .filter(|mailbox| snail_services::mailboxes::synced(&account_kind, &mailbox.kind))
            {
                result.push(SetupCollection {
                    id: mailbox.id,
                    kind: SetupCollectionKind::Mailbox,
                    name: mailbox.name,
                    color: None,
                    enabled: self.store.mailbox_sync_enabled(mailbox.id).unwrap_or(true),
                });
            }
        }
        if let Ok(calendars) = self.store.calendars_for_account(account_id) {
            for calendar in calendars {
                result.push(SetupCollection {
                    id: calendar.id,
                    kind: SetupCollectionKind::Calendar,
                    name: calendar.info.name.unwrap_or_else(|| tr("Calendar").into()),
                    color: calendar.info.color,
                    enabled: calendar.visible,
                });
            }
        }
        result
    }

    pub fn set_setup_collection(
        &mut self,
        collection: &SetupCollection,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let result = match collection.kind {
            SetupCollectionKind::Mailbox => {
                self.store.set_mailbox_sync_enabled(collection.id, enabled)
            }
            SetupCollectionKind::Calendar => {
                self.store.set_calendar_visible(collection.id, enabled)
            }
        };
        if let Err(error) = result {
            log::warn!("could not update setup collection: {error:#}");
        }
        cx.notify();
    }

    /// Confirm discovery choices and permit the first full pull.
    pub fn finish_setup(&mut self, cx: &mut Context<Self>) {
        if let Some(account_id) = self.pending_setup.take() {
            self.scheduler.force_account(account_id, Instant::now());
            self.forced_accounts.insert(account_id);
        }
        self.reconnecting = false;
        cx.emit(SyncChanged);
        cx.notify();
    }

    /// The saved OAuth client, read off the main thread: the keychain can block on a prompt.
    pub fn load_client(&self, cx: &mut Context<Self>) -> Task<Option<GoogleOAuth>> {
        let accounts = self.accounts.clone();
        cx.background_executor().spawn_guarded(async move {
            accounts.google_client().unwrap_or_else(|error| {
                log::warn!("could not read the Google OAuth client: {error:#}");
                None
            })
        })
    }

    /// Save the OAuth client to the keychain.
    pub fn save_client(
        &self,
        client: GoogleOAuth,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let accounts = self.accounts.clone();
        cx.background_executor().spawn_guarded(async move {
            accounts.set_google_client(&client).map_err(|error| {
                tr!(
                    "Could not save to the keychain: {error}",
                    error = words::error_text(&error)
                )
            })
        })
    }

    /// Sign in with Google in the system browser, store the refresh token, and start the first
    /// sync. Resolves to the connected address, or a message to show.
    pub fn connect(
        &mut self,
        oauth: GoogleOAuth,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let accounts = self.accounts.clone();
        let store = self.store.clone();
        let signing_in = cx.background_executor().spawn_guarded({
            let oauth = oauth.clone();
            async move {
                let connected = mail_sync::connect_google(&accounts, &oauth, &cancel)?;
                let row = store
                    .account_by_address("gmail", &connected.address)?
                    .ok_or_else(|| anyhow::anyhow!("the account was not saved"))?;
                let tokens = GoogleTokens::new(oauth, accounts, &connected.address)
                    .with_tokens(connected.tokens);
                let account = Arc::new(GmailAccount::new(&row, tokens)?);
                account.discover_collections(&store, current_epoch())?;
                anyhow::Ok((row.clone(), account))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = signing_in.await;
            this.update(cx, |hub, cx| match result {
                Ok((row, account)) => {
                    hub.live.insert(row.id, account);
                    hub.pending_setup = Some(row.id);
                    hub.reconnecting = true;
                    hub.status = SyncStatus::Starting;
                    hub.account_status.insert(row.id, SyncStatus::Starting);
                    cx.emit(SyncChanged);
                    cx.notify();
                    Ok(row.address)
                }
                Err(error) => Err(match error.downcast_ref::<AuthError>() {
                    Some(auth) => auth.message(),
                    None => format!("{error:#}"),
                }),
            })
            .unwrap_or_else(|_| Err(tr("Snail is shutting down").into()))
        })
    }

    /// Read the addresses Gmail lets this account send from (backlogv2 S7.2). Resolves to the
    /// addresses added, and those in Snail that Gmail does not have.
    pub fn read_send_as(
        &self,
        account_id: i64,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Vec<String>, Vec<String>), String>> {
        let accounts = self.accounts.clone();
        let store = self.store.clone();
        let live = self.live.get(&account_id).cloned();
        cx.background_executor().spawn_guarded(async move {
            let read = || {
                let account = match live {
                    Some(account) => account,
                    None => {
                        let row = store
                            .accounts()?
                            .into_iter()
                            .find(|row| row.id == account_id)
                            .ok_or_else(|| anyhow::anyhow!("That account was removed."))?;
                        let oauth = accounts
                            .google_client()?
                            .ok_or_else(|| anyhow::anyhow!("Connect this Gmail account first."))?;
                        let tokens = GoogleTokens::new(oauth, accounts.clone(), &row.address);
                        Arc::new(GmailAccount::new(&row, tokens)?)
                    }
                };
                account.read_send_as(&store)
            };
            read().map_err(|error| match error.downcast_ref::<AuthError>() {
                Some(auth) => auth.message(),
                None => format!("{error:#}"),
            })
        })
    }

    /// Connect a CalDAV server for calendars only (backlog-calendar C1.6), then sync it now.
    /// Resolves to how many calendars it has.
    pub fn connect_caldav(
        &mut self,
        server: String,
        username: String,
        password: String,
        trust: Option<snail_services::pinned_tls::TrustedCertificate>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<usize>> {
        let accounts = self.accounts.clone();
        let connect = cx.background_executor().spawn_guarded(async move {
            snail_services::caldav_account::connect(
                &accounts,
                &server,
                &username,
                &password,
                trust,
                current_epoch(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = connect.await;
            this.update(cx, |hub, cx| match result {
                Ok(connected) => {
                    hub.forced_accounts.insert(connected.account_id);
                    hub.account_status
                        .insert(connected.account_id, SyncStatus::Starting);
                    cx.emit(SyncChanged);
                    cx.notify();
                    Ok(connected.calendars)
                }
                Err(error) => Err(error),
            })
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Snail is shutting down")))
        })
    }

    pub fn connect_icloud(
        &mut self,
        address: String,
        password: String,
        username: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let accounts = self.accounts.clone();
        let connect = cx.background_executor().spawn_guarded(async move {
            snail_services::icloud_account::connect(
                &accounts,
                &address,
                &password,
                Some(&username),
                current_epoch(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = connect.await;
            this.update(cx, |hub, cx| match result {
                Ok(connected) => {
                    hub.pending_setup = Some(connected.account_id);
                    hub.reconnecting = true;
                    hub.status = SyncStatus::Starting;
                    hub.account_status
                        .insert(connected.account_id, SyncStatus::Starting);
                    cx.emit(SyncChanged);
                    cx.notify();
                    Ok(connected.address)
                }
                Err(error) => Err(match error.downcast_ref::<AuthError>() {
                    Some(auth) => auth.message(),
                    None => format!("{error:#}"),
                }),
            })
            .unwrap_or_else(|_| Err(tr("Snail is shutting down").into()))
        })
    }

    pub fn connect_imap(
        &mut self,
        address: String,
        settings: snail_services::imap_account::Settings,
        password: String,
        reconnect: Option<i64>,
        onboarding: bool,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<snail_services::imap_account::Connected>> {
        let accounts = self.accounts.clone();
        let connect = cx.background_executor().spawn_guarded(async move {
            snail_services::imap_account::connect(
                &accounts,
                &address,
                settings,
                &password,
                reconnect,
                &cancel,
                current_epoch(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = connect.await;
            this.update(cx, |hub, cx| {
                let connected = result?;
                if connected.existing {
                    hub.replace_connection(connected.id, cx);
                } else {
                    hub.stage_account_setup(connected.id, cx);
                    hub.reconnecting = onboarding;
                    cx.emit(SyncChanged);
                }
                Ok(connected)
            })
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Snail is shutting down")))
        })
    }

    pub fn reconnect_google(
        &mut self,
        account_id: i64,
        address: String,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let accounts = self.accounts.clone();
        let task =
            cx.background_executor().spawn_guarded(async move {
                let client = accounts.google_client()?.ok_or_else(|| anyhow::anyhow!(
                "No Google app client is configured. Add Google from Accounts to configure it."
            ))?;
                mail_sync::connect_google_account(&accounts, &client, &cancel, Some(&address))?;
                anyhow::Ok(())
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |hub, cx| {
                result.map_err(|error| format!("{error:#}"))?;
                hub.replace_connection(account_id, cx);
                Ok(())
            })
            .unwrap_or_else(|_| Err(tr("Snail is shutting down").into()))
        })
    }

    /// The next pass's inputs, when one is due and none is running.
    fn poll_contacts(&mut self, cx: &mut Context<Self>) {
        if !self.enabled || !self.scheduler.is_online() {
            return;
        }
        for row in self.remote_accounts() {
            if !snail_services::contacts::has_contacts(&row.kind)
                || self.pending_setup == Some(row.id)
                || !self.contacts_running.insert(row.id)
            {
                continue;
            }
            let id = row.id;
            let accounts = self.accounts.clone();
            let task = cx.background_executor().spawn_guarded(async move {
                snail_services::contacts::sync_account(&accounts, &row, current_epoch(), false)
            });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |hub, cx| {
                    hub.contacts_running.remove(&id);
                    if !matches!(result, Ok(false)) {
                        cx.emit(ContactsChanged);
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    fn take_job(&mut self, cx: &mut Context<Self>) -> Option<Job> {
        self.refresh_schedule(cx);
        self.maybe_probe_network(cx);
        self.maybe_refresh_tokens(cx);
        if !self.enabled || self.running {
            return None;
        }
        let now = Instant::now();
        // New mail pushed over IDLE: sync that account now rather than at its next poll.
        let pushed: Vec<i64> = self.idle_signals.lock().unwrap().drain().collect();
        self.forced_accounts.extend(pushed);
        let op_due = self
            .store
            .oldest_outstanding_op_at()
            .ok()
            .flatten()
            .is_some_and(|created| created <= current_epoch() - SyncOptions::default().settle_secs);
        let pending_setup = self.pending_setup;
        let due_sends = self
            .store
            .due_scheduled_send_accounts(current_epoch())
            .unwrap_or_default();
        let due_drafts = self
            .store
            .due_draft_accounts(current_epoch())
            .unwrap_or_default();
        let scheduled = self.scheduler.due_accounts(now);
        let due = |hub: &Self, account: &AccountRow| {
            if pending_setup == Some(account.id) {
                return false;
            }
            if hub.forced_accounts.contains(&account.id) {
                return true;
            }
            if matches!(
                hub.account_status.get(&account.id),
                Some(
                    SyncStatus::NeedsSignIn { .. }
                        | SyncStatus::Attention(_)
                        | SyncStatus::NoClient
                )
            ) {
                return false;
            }
            ((op_due || due_sends.contains(&account.id) || due_drafts.contains(&account.id))
                && hub.scheduler.is_online())
                || scheduled.contains(&account.id)
        };
        let accounts: Vec<AccountRow> = self
            .remote_accounts()
            .into_iter()
            .filter(|account| due(self, account))
            .collect();
        let rows: Vec<AccountRow> = accounts
            .iter()
            .filter(|account| account.kind == "gmail")
            .cloned()
            .collect();
        let imap_rows: Vec<AccountRow> = accounts
            .iter()
            .filter(|account| imap_kind(&account.kind))
            .cloned()
            .collect();
        let caldav_rows: Vec<AccountRow> = accounts
            .into_iter()
            .filter(|account| account.kind == CALDAV_KIND)
            .collect();
        if rows.is_empty() && imap_rows.is_empty() && caldav_rows.is_empty() {
            return self.take_history_job(cx);
        }
        self.running = true;
        for account in rows
            .iter()
            .chain(imap_rows.iter())
            .chain(caldav_rows.iter())
        {
            self.account_status.insert(
                account.id,
                SyncStatus::Syncing {
                    first: false,
                    done: 0,
                    total: 0,
                },
            );
        }
        if !matches!(self.status, SyncStatus::Syncing { .. }) {
            self.status = SyncStatus::Syncing {
                first: false,
                done: 0,
                total: 0,
            };
            cx.notify();
        }
        let history = rows
            .iter()
            .chain(imap_rows.iter())
            .map(|row| (row.id, crate::settings::offline_history(&row.address, cx)))
            .collect();
        Some(Job {
            store: self.store.clone(),
            accounts: self.accounts.clone(),
            rows,
            imap_rows,
            caldav_rows,
            live: std::mem::take(&mut self.live),
            imap_live: std::mem::take(&mut self.imap_live),
            history,
            history_only: false,
        })
    }

    /// One complete-history slice for each Gmail account that has one ready (E20.3), when no
    /// live sync is due. Quiet: the sync status stays as it is, since this can run for days.
    fn take_history_job(&mut self, cx: &mut Context<Self>) -> Option<Job> {
        if self.history_due.is_empty() || !self.scheduler.is_online() {
            return None;
        }
        let rows: Vec<AccountRow> = self
            .remote_accounts()
            .into_iter()
            .filter(|account| account.kind == "gmail" && self.history_due.contains(&account.id))
            .filter(|account| crate::settings::offline_history(&account.address, cx).is_all())
            .collect();
        self.history_due
            .retain(|id| rows.iter().any(|row| row.id == *id));
        if rows.is_empty() {
            return None;
        }
        self.running = true;
        let history = rows
            .iter()
            .map(|row| (row.id, OfflineHistory::All))
            .collect();
        Some(Job {
            store: self.store.clone(),
            accounts: self.accounts.clone(),
            rows,
            imap_rows: Vec::new(),
            caldav_rows: Vec::new(),
            live: std::mem::take(&mut self.live),
            imap_live: std::mem::take(&mut self.imap_live),
            history,
            history_only: true,
        })
    }

    /// The user changed an account's offline history, or paused or resumed its download: look
    /// again soon rather than at the next poll.
    pub fn history_changed(&mut self, account_id: i64) {
        self.history_due.insert(account_id);
    }

    fn refresh_schedule(&mut self, cx: &App) {
        let now = Instant::now();
        let accounts = self.remote_accounts();
        // This runs every second, so the settings files and calendar lists are read again only
        // now and then, or when an account came or went (backlogv2 S9.4).
        let ids: Vec<i64> = accounts.iter().map(|account| account.id).collect();
        if self.scheduled_accounts == ids && now < self.schedule_due {
            return;
        }
        self.scheduled_accounts = ids;
        self.schedule_due = now + SCHEDULE_REFRESH;
        let mut keys = HashSet::new();
        for account in &accounts {
            let minutes = crate::settings::account_sync_minutes(&account.address, cx);
            let cadence = Duration::from_secs(u64::from(minutes) * 60);
            let mail = ScheduleKey::new(account.id, "mail");
            keys.insert(mail.clone());
            self.scheduler.register(mail, cadence, now);
            if let Ok(calendars) = self.store.calendars_for_account(account.id) {
                for calendar in calendars.into_iter().filter(|calendar| calendar.visible) {
                    let key = ScheduleKey::new(account.id, format!("calendar:{}", calendar.id));
                    keys.insert(key.clone());
                    self.scheduler.register(key, cadence, now);
                }
            }
        }
        self.scheduler.retain(&keys);
        if self.power_probe_due <= now {
            self.scheduler
                .set_on_battery(snail_services::calendar_sync::system_on_battery());
            self.power_probe_due = now + Duration::from_secs(60);
        }
    }

    fn maybe_probe_network(&mut self, cx: &mut Context<Self>) {
        if self.scheduler.is_online()
            || self.probing_network
            || self.network_probe_due > Instant::now()
        {
            return;
        }
        self.probing_network = true;
        self.network_probe_due = Instant::now() + Duration::from_secs(5);
        let probe = cx
            .background_executor()
            .spawn_guarded(async { snail_services::network::is_online() });
        cx.spawn(async move |this, cx| {
            let online = probe.await;
            this.update(cx, |hub, cx| {
                hub.probing_network = false;
                if online {
                    hub.scheduler.set_online(true, Instant::now());
                    if matches!(hub.status, SyncStatus::Offline(_)) {
                        hub.status = SyncStatus::Starting;
                    }
                    cx.emit(SyncChanged);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn maybe_refresh_tokens(&mut self, cx: &mut Context<Self>) {
        if self.refreshing_tokens || self.token_refresh_due > Instant::now() || self.live.is_empty()
        {
            return;
        }
        self.refreshing_tokens = true;
        self.token_refresh_due = Instant::now() + Duration::from_secs(5 * 60);
        let accounts = self
            .live
            .iter()
            .map(|(id, account)| (*id, account.address.clone(), account.clone()))
            .collect::<Vec<_>>();
        let refresh = cx.background_executor().spawn_guarded(async move {
            accounts
                .into_iter()
                .map(|(id, address, account)| (id, address, account.refresh_tokens()))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let results = refresh.await;
            this.update(cx, |hub, cx| {
                hub.refreshing_tokens = false;
                for (id, address, result) in results {
                    if let Err(SyncError::Auth(error)) = result {
                        hub.scheduler
                            .mark_failure(id, FailureClass::Terminal, Instant::now());
                        hub.live.remove(&id);
                        let _ = hub.store.record_account_connection(
                            id,
                            None,
                            Some(&error.message()),
                            true,
                        );
                        let status = SyncStatus::NeedsSignIn {
                            address,
                            message: error.message(),
                        };
                        hub.account_status.insert(id, status.clone());
                        if hub.auth_prompted.insert(id) {
                            hub.status = status;
                            cx.emit(SyncChanged);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn finish(&mut self, mut result: PassResult, cx: &mut Context<Self>) {
        for id in self.replaced_connections.drain() {
            result.live.remove(&id);
            result.imap_live.remove(&id);
            result.attempted.retain(|row| row.id != id);
            result.outcomes.retain(|(row, _)| row.id != id);
        }
        if result.history_only {
            self.finish_history(result, cx);
            return;
        }
        self.running = false;
        self.live = result.live;
        self.imap_live = result.imap_live;
        let now = Instant::now();
        self.status = SyncStatus::UpToDate { at: now };
        for account in &result.attempted {
            self.forced_accounts.remove(&account.id);
        }
        if result.no_client {
            self.status = SyncStatus::NoClient;
            for account in &result.attempted {
                if account.kind == "gmail" {
                    self.account_status.insert(account.id, SyncStatus::NoClient);
                }
            }
        }
        for (account, outcome) in result.outcomes {
            let saved = match &outcome {
                Ok(_) => self.store.record_account_connection(
                    account.id,
                    Some(current_epoch()),
                    None,
                    false,
                ),
                Err(SyncError::Auth(error)) => self.store.record_account_connection(
                    account.id,
                    None,
                    Some(&error.message()),
                    true,
                ),
                Err(SyncError::Other(error)) => self.store.record_account_connection(
                    account.id,
                    None,
                    Some(&friendly_connection_error(error)),
                    false,
                ),
            };
            if let Err(error) = saved {
                log::warn!("could not save connection health: {error:#}");
            }
            match outcome {
                Ok(report) => {
                    self.scheduler.mark_success(account.id, now);
                    // An iCloud history walk continues as a further pass; Gmail's has its own
                    // quieter job.
                    if report.backfill_more || (imap_kind(&account.kind) && report.history_more) {
                        self.scheduler.force_account(account.id, now);
                        self.forced_accounts.insert(account.id);
                    }
                    if report.history_more {
                        self.history_due.insert(account.id);
                    } else {
                        self.history_due.remove(&account.id);
                    }
                    self.auth_prompted.remove(&account.id);
                    self.account_status
                        .insert(account.id, SyncStatus::UpToDate { at: now });
                    if report.changed() {
                        log::info!("sync {}: {report:?}", account.address);
                    }
                }
                Err(SyncError::Auth(error)) => {
                    log::warn!("sync {}: needs sign-in: {error}", account.address);
                    // A new client or token will be built on the next pass.
                    self.live.remove(&account.id);
                    self.imap_live.remove(&account.id);
                    self.idle.remove(&account.id);
                    self.scheduler
                        .mark_failure(account.id, FailureClass::Terminal, now);
                    let status = SyncStatus::NeedsSignIn {
                        address: account.address,
                        message: error.message(),
                    };
                    self.account_status.insert(account.id, status.clone());
                    if self.auth_prompted.insert(account.id) {
                        self.status = status;
                    }
                }
                Err(SyncError::Other(error)) => {
                    log::warn!("sync {}: {error:#}", account.address);
                    let message = friendly_connection_error(&error);
                    let class = classify_failure(&error);
                    self.scheduler.mark_failure(account.id, class, now);
                    let status = match class {
                        FailureClass::Offline => SyncStatus::Offline(message),
                        FailureClass::Terminal => SyncStatus::Attention(message),
                        FailureClass::Retryable | FailureClass::ConcurrencyLimited => {
                            SyncStatus::Retrying(message)
                        }
                    };
                    self.account_status.insert(account.id, status.clone());
                    if !matches!(self.status, SyncStatus::NeedsSignIn { .. }) {
                        self.status = status;
                    }
                    if class == FailureClass::Offline {
                        self.network_probe_due = Instant::now();
                    }
                }
            }
        }
        self.refresh_idle_watchers();
        self.notify_new_mail(&result.notification_accounts, cx);
        cx.emit(SyncChanged);
        cx.notify();
    }

    /// A complete-history slice finished (E20.3). Live sync's status and schedule are left
    /// alone; a failure waits for the next live pass, which runs a slice of its own.
    fn finish_history(&mut self, result: PassResult, cx: &mut Context<Self>) {
        self.running = false;
        self.live = result.live;
        self.imap_live = result.imap_live;
        // Whether anything Settings or the mail list shows changed.
        let mut stored = false;
        for (account, outcome) in result.outcomes {
            match outcome {
                Ok(report) => {
                    stored |= report.history_inserted > 0;
                    if !report.history_more {
                        // Finished, paused or stopped: Settings shows the new state.
                        stored = true;
                        self.history_due.remove(&account.id);
                    }
                }
                Err(SyncError::Auth(error)) => {
                    log::warn!("history {}: needs sign-in: {error}", account.address);
                    self.history_due.remove(&account.id);
                    self.live.remove(&account.id);
                    self.scheduler.force_account(account.id, Instant::now());
                    self.forced_accounts.insert(account.id);
                }
                Err(SyncError::Other(error)) => {
                    log::warn!("history {}: {error:#}", account.address);
                    self.history_due.remove(&account.id);
                }
            }
        }
        if stored {
            cx.emit(SyncChanged);
            cx.notify();
        }
    }

    /// Keep exactly one IDLE watcher per connected iCloud account (E4.15). Watchers start once
    /// the account has synced (so its Inbox is known) and stop when it is removed or needs the
    /// user. A watcher only signals; the next tick turns the signal into a sync.
    fn refresh_idle_watchers(&mut self) {
        let unsupported = self.idle_unsupported.lock().unwrap().clone();
        // A watcher that stopped (no IDLE, refused password) or whose account went away is
        // dropped; one that stopped for want of IDLE is not started again.
        self.idle
            .retain(|id, watcher| watcher.is_running() && self.imap_live.contains_key(id));
        for (id, account) in &self.imap_live {
            if self.idle.contains_key(id) || unsupported.contains(id) {
                continue;
            }
            let signals = self.idle_signals.clone();
            let no_idle = self.idle_unsupported.clone();
            let account_id = *id;
            let watcher = account.watch_inbox(Arc::new(move |event| match event {
                IdleEvent::Changed => {
                    signals.lock().unwrap().insert(account_id);
                }
                IdleEvent::Unsupported => {
                    no_idle.lock().unwrap().insert(account_id);
                    log::info!("account {account_id}: no IMAP IDLE; polling only");
                }
                // The sync pass surfaces the credential problem to the user.
                IdleEvent::AuthFailed => {}
            }));
            self.idle.insert(*id, watcher);
        }
    }

    /// Post after filtering successfully synced accounts and their enabled mailboxes.
    fn notify_new_mail(&mut self, accounts: &[(i64, bool)], cx: &mut Context<Self>) {
        use snail_core::store::NotificationRange;
        if accounts.is_empty() {
            return;
        }
        let Ok(through) = self.store.notification_watermark() else {
            return;
        };
        let mut ranges = Vec::new();
        for &(account, live) in accounts {
            let after = self
                .notified_through
                .get(&account)
                .copied()
                .unwrap_or(self.notification_start);
            if !live {
                self.notified_through.insert(account, through); // first sync and resync are quiet
            } else if after < through {
                ranges.push(NotificationRange {
                    account,
                    after,
                    through,
                });
            }
        }
        match self.store.collect_mail_alerts(
            &ranges,
            current_epoch(),
            NOTIFY_MAX_AGE_SECS,
            50,
            crate::notify::MAX_INDIVIDUAL,
        ) {
            Ok(fresh) => {
                for range in ranges {
                    self.notified_through.insert(range.account, range.through);
                }
                for notification in crate::notify::new_mail(&fresh) {
                    cx.post_notification(notification);
                }
            }
            Err(error) => log::warn!("Could not prepare new-mail notifications: {error}"),
        }
    }

    pub fn finish_mail_notification(
        &mut self,
        message: i64,
        operation: i64,
        action: snail_core::store::AlertAction,
        cx: &mut Context<Self>,
    ) {
        cx.emit(NotificationTriage {
            message,
            operation,
            action,
        });
        self.local_mail_changed(cx);
        // The normal sync loop drains the operation after the same undo interval as in-app triage.
    }

    /// Ask the shell to open a message (a notification was clicked).
    pub fn open_message(&mut self, id: i64, cx: &mut Context<Self>) {
        cx.emit(OpenMessage(id));
    }

    /// Pass a feed article's notification response to the shell.
    pub fn answer_feed_notification(
        &mut self,
        id: Option<i64>,
        mark_read: bool,
        cx: &mut Context<Self>,
    ) {
        cx.emit(FeedItemNotification { id, mark_read });
    }

    pub fn notify_reminder(&mut self, notice: ReminderNotice, cx: &mut Context<Self>) {
        cx.emit(notice);
    }

    pub fn open_external(&mut self, target: OpenExternal, cx: &mut Context<Self>) {
        cx.emit(target);
    }

    pub fn open_timeline_day(&mut self, day: chrono::NaiveDate, cx: &mut Context<Self>) {
        cx.emit(OpenTimelineDay(day));
    }

    pub fn open_day_plan(&mut self, day: chrono::NaiveDate, cx: &mut Context<Self>) {
        cx.emit(OpenDayPlan(day));
    }

    pub fn open_calendar_event(
        &mut self,
        event_id: i64,
        occurrence_start: i64,
        cx: &mut Context<Self>,
    ) {
        cx.emit(OpenCalendarAt {
            event_id,
            occurrence_start,
        });
    }
}

/// Mail older than this when it arrives is not announced.
const NOTIFY_MAX_AGE_SECS: i64 = 2 * 86_400;

/// One pass over every Gmail account. Runs on the background executor.
impl Job {
    fn attempted(&self) -> Vec<AccountRow> {
        self.rows
            .iter()
            .chain(&self.imap_rows)
            .chain(&self.caldav_rows)
            .cloned()
            .collect()
    }
}

impl PassResult {
    /// Every account failed, and every connection is made again: one of them may be in a state
    /// its code never meant to leave it in.
    fn panicked(attempted: Vec<AccountRow>, history_only: bool) -> Self {
        Self {
            live: HashMap::new(),
            imap_live: HashMap::new(),
            no_client: false,
            notification_accounts: Vec::new(),
            outcomes: attempted
                .iter()
                .map(|row| (row.clone(), crate::crash::FromPanic::from_panic()))
                .collect(),
            attempted,
            history_only,
        }
    }
}

fn run_pass(job: Job, progress: &Mutex<Progress>) -> PassResult {
    let attempted = job.attempted();
    let Job {
        store,
        accounts,
        rows,
        imap_rows,
        caldav_rows,
        mut live,
        mut imap_live,
        history,
        history_only,
    } = job;
    let mut outcomes = Vec::new();
    let mut notification_accounts = Vec::new();

    // iCloud: mail over IMAP, then calendar over CalDAV, with the one app-specific password from
    // the keychain. A refused password is a sign-in problem, never a retry.
    for row in imap_rows {
        // All mail walks every folder's older messages after the new ones (E23.9).
        let options = SyncOptions {
            history: history.get(&row.id).copied().unwrap_or_default(),
            ..SyncOptions::default()
        };
        let password = if row.kind == "icloud" {
            match accounts.icloud_app_password(&row.address) {
                Ok(Some(password)) => Some(password),
                Ok(None) => {
                    outcomes.push((row, Err(SyncError::Auth(AuthError::AppPasswordRevoked))));
                    continue;
                }
                Err(error) => {
                    outcomes.push((
                        row,
                        Err(SyncError::Auth(AuthError::KeychainUnavailable(format!(
                            "{error:#}"
                        )))),
                    ));
                    continue;
                }
            }
        } else {
            None
        };
        let mail = match imap_live.get(&row.id) {
            Some(mail) => mail.clone(),
            None => match password.as_deref().map_or_else(
                || snail_services::imap_account::open(store.clone(), accounts.clone(), &row),
                |password| connect_icloud_mail(&store, &accounts, &row, password),
            ) {
                Ok(mail) => {
                    let mail = Arc::new(mail);
                    imap_live.insert(row.id, mail.clone());
                    mail
                }
                Err(error) => {
                    let error = match error.downcast_ref::<AuthError>() {
                        Some(auth) => SyncError::Auth(auth.clone()),
                        None => SyncError::Other(error),
                    };
                    outcomes.push((row, Err(error)));
                    continue;
                }
            },
        };
        let first = store
            .mailbox_by_kind(row.id, "inbox")
            .ok()
            .flatten()
            .and_then(|(_, inbox)| {
                store
                    .get_sync_state(row.id, snail_services::imap::folder::STATE_KIND, &inbox)
                    .ok()
                    .flatten()
            })
            .is_none_or(|state| state.full_resync_needed);
        progress.lock().unwrap().first = first;
        // One account's bad message must not stop the others (S3.2).
        let mail_outcome = guard(|| {
            mail.sync(&options, &mut |done, total| {
                let mut progress = progress.lock().unwrap();
                progress.done = done;
                progress.total = total;
                progress.batches += 1;
            })
        });
        filter_new_mail(&store, row.id);
        if first || mail_outcome.is_ok() {
            notification_accounts.push((row.id, !first));
        }
        if mail_outcome
            .as_ref()
            .is_err_and(|error| matches!(error, SyncError::Auth(_)) || is_panic(error))
        {
            imap_live.remove(&row.id);
        }
        // A mail failure does not hold the calendar hostage, or the other way round; the pass
        // reports the first failure.
        let Some(password) = password else {
            outcomes.push((row, mail_outcome));
            continue;
        };
        let calendar_outcome = guard(|| sync_icloud_calendar(&store, &row, &password));
        let outcome = match (mail_outcome, calendar_outcome) {
            (Ok(mail), Ok(calendar)) => Ok(SyncReport {
                calendar_upserted: calendar.calendar_upserted,
                calendar_deleted: calendar.calendar_deleted,
                calendar_conflicts: calendar.calendar_conflicts,
                calendar_full_resyncs: calendar.calendar_full_resyncs,
                ..mail
            }),
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        };
        outcomes.push((row, outcome));
    }

    // Other CalDAV servers: calendars only, with the password from the keychain.
    for row in caldav_rows {
        guard(|| snail_services::task_sync::sync_account(&accounts, &row));
        let outcome = guard(|| sync_caldav_calendar(&store, &accounts, &row));
        outcomes.push((row, outcome));
    }

    let oauth = match accounts.google_client() {
        Ok(Some(oauth)) => oauth,
        Ok(None) if rows.is_empty() => {
            return PassResult {
                live,
                imap_live,
                no_client: false,
                notification_accounts,
                attempted,
                outcomes,
                history_only,
            };
        }
        Ok(None) => {
            return PassResult {
                live,
                imap_live,
                no_client: true,
                notification_accounts,
                attempted,
                outcomes,
                history_only,
            };
        }
        Err(error) => {
            let error = AuthError::KeychainUnavailable(format!("{error:#}"));
            outcomes.extend(
                rows.into_iter()
                    .map(|row| (row, Err(SyncError::Auth(error.clone())))),
            );
            return PassResult {
                live,
                imap_live,
                no_client: false,
                notification_accounts,
                attempted,
                outcomes,
                history_only,
            };
        }
    };
    for row in rows {
        if !history_only {
            guard(|| snail_services::task_sync::sync_account(&accounts, &row));
        }
        let account = match live.get(&row.id) {
            Some(account) => account.clone(),
            None => match GmailAccount::new(
                &row,
                GoogleTokens::new(oauth.clone(), accounts.clone(), &row.address),
            ) {
                Ok(account) => {
                    let account = Arc::new(account);
                    live.insert(row.id, account.clone());
                    account
                }
                Err(error) => {
                    outcomes.push((row, Err(SyncError::Other(error))));
                    continue;
                }
            },
        };
        let options = SyncOptions::for_history(history.get(&row.id).copied().unwrap_or_default());
        if history_only {
            let outcome = guard(|| account.sync_history(&store, &options));
            outcomes.push((row, outcome));
            continue;
        }
        let first = store
            .get_sync_state(row.id, "gmail", "")
            .ok()
            .flatten()
            .is_none_or(|state| state.history_id.is_none() || state.full_resync_needed);
        progress.lock().unwrap().first = first;
        let outcome = guard(|| {
            account.sync(&store, &options, &mut |done, total| {
                let mut progress = progress.lock().unwrap();
                progress.done = done;
                progress.total = total;
                progress.batches += 1;
            })
        });
        if outcome.as_ref().is_err_and(is_panic) {
            live.remove(&row.id);
        }
        filter_new_mail(&store, row.id);
        if first || outcome.is_ok() {
            notification_accounts.push((row.id, !first));
        }
        outcomes.push((row, outcome));
    }
    PassResult {
        live,
        imap_live,
        no_client: false,
        notification_accounts,
        attempted,
        outcomes,
        history_only,
    }
}

/// Run the account's filters before its new mail is announced (backlogv2 S7.1). Mail stored by a
/// pass that then failed is filtered too; the server hears about it on the next pass.
fn filter_new_mail(store: &Store, account: i64) {
    match store.filter_new_mail(account, current_epoch()) {
        Ok(0) => {}
        Ok(count) => log::info!("filters handled {count} new messages for account {account}"),
        Err(error) => log::warn!("could not run filters for account {account}: {error:#}"),
    }
}

/// Build the IMAP/SMTP side of an iCloud account: endpoints by SRV discovery (E3.5) and the
/// username variant that worked at setup (E3.4b).
pub(crate) fn connect_icloud_mail(
    store: &Arc<Store>,
    accounts: &AccountStore,
    row: &AccountRow,
    password: &str,
) -> anyhow::Result<ICloudMail> {
    let endpoints = snail_services::icloud_imap::discover_endpoints(&row.address)?;
    let username = accounts
        .icloud_imap_username(&row.address)?
        .unwrap_or_else(|| row.address.clone());
    ICloudMail::new(
        store.clone(),
        row.id,
        &row.address,
        &endpoints,
        &username,
        password,
    )
}

/// A calendar-only CalDAV account (backlog-calendar C1.6). A 401 means the saved password no
/// longer works: a sign-in problem, not something to retry.
fn sync_caldav_calendar(
    store: &Store,
    accounts: &AccountStore,
    row: &AccountRow,
) -> Result<SyncReport, SyncError> {
    use snail_core::providers::caldav::{CalDavError, CalDavErrorKind};
    if snail_services::caldav_account::contacts_only(accounts, &row.address)
        .map_err(SyncError::Other)?
    {
        return Ok(SyncReport::default());
    }
    let client =
        snail_services::caldav_account::client(accounts, &row.address).map_err(SyncError::Other)?;
    snail_services::calendar_sync::sync_account(store, row.id, "caldav", &client, current_epoch())
        .map(|calendar| SyncReport {
            calendar_upserted: calendar.upserted,
            calendar_deleted: calendar.deleted,
            calendar_conflicts: calendar.conflicts,
            calendar_full_resyncs: calendar.full_resyncs,
            ..Default::default()
        })
        .map_err(|error| {
            if error
                .downcast_ref::<CalDavError>()
                .is_some_and(|error| error.kind == CalDavErrorKind::CredentialRevoked)
            {
                SyncError::Auth(AuthError::ServerPasswordRefused)
            } else {
                SyncError::Other(error)
            }
        })
}

/// iCloud Calendar over CalDAV (E11). A 401 is the app password being revoked.
fn sync_icloud_calendar(
    store: &Store,
    row: &AccountRow,
    password: &str,
) -> Result<SyncReport, SyncError> {
    use snail_core::providers::caldav::{CalDavClient, CalDavError, CalDavErrorKind};
    let client = CalDavClient::new(&row.address, password).map_err(SyncError::Other)?;
    snail_services::calendar_sync::sync_account(store, row.id, "caldav", &client, current_epoch())
        .map(|calendar| SyncReport {
            calendar_upserted: calendar.upserted,
            calendar_deleted: calendar.deleted,
            calendar_conflicts: calendar.conflicts,
            calendar_full_resyncs: calendar.full_resyncs,
            ..Default::default()
        })
        .map_err(|error| {
            if error
                .downcast_ref::<CalDavError>()
                .is_some_and(|error| error.kind == CalDavErrorKind::CredentialRevoked)
            {
                SyncError::Auth(AuthError::AppPasswordRevoked)
            } else {
                SyncError::Other(error)
            }
        })
}

fn current_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn show_connection_status(
    live: Option<&SyncStatus>,
    saved: &snail_core::store::AccountConnection,
    address: &str,
) -> SyncStatus {
    if matches!(
        live,
        None | Some(SyncStatus::Starting | SyncStatus::UpToDate { .. })
    ) {
        // A cached timestamp is not proof that the account remains authenticated.
        if saved.needs_sign_in {
            return SyncStatus::NeedsSignIn {
                address: address.into(),
                message: saved
                    .last_error
                    .clone()
                    .unwrap_or_else(|| tr("Reconnect this account.").into()),
            };
        }
        if let Some(message) = &saved.last_error {
            return SyncStatus::Attention(message.clone());
        }
    }
    live.cloned().unwrap_or(SyncStatus::Starting)
}

#[cfg(test)]
mod connection_tests {
    use super::{SyncStatus, show_connection_status};

    #[test]
    fn prior_auth_failure_survives_startup_and_a_cached_sync_time() {
        let saved = snail_core::store::AccountConnection {
            last_success: Some(123),
            last_error: Some("The mail server refused the password.".into()),
            needs_sign_in: true,
        };
        assert!(matches!(
            show_connection_status(Some(&SyncStatus::Starting), &saved, "me@example.test"),
            SyncStatus::NeedsSignIn { .. }
        ));
        let active = SyncStatus::Syncing {
            first: false,
            done: 0,
            total: 0,
        };
        assert_eq!(
            show_connection_status(Some(&active), &saved, "me@example.test"),
            active
        );
    }
}

fn imap_kind(kind: &str) -> bool {
    matches!(kind, "icloud" | "imap" | "microsoft")
}

fn friendly_connection_error(error: &anyhow::Error) -> String {
    if let Some(imap) = error.downcast_ref::<snail_services::imap::ImapError>() {
        use snail_services::imap::ImapErrorKind::{
            Backoff, Busy, Network, Refused, Tls, TokenUnavailable,
        };
        return match imap.kind {
            Tls => imap.message.clone(),
            TokenUnavailable => "Microsoft sign-in is temporarily unavailable. Snail will retry.".into(),
            Network => "Could not reach the receiving mail server. Check your internet connection or server settings.".into(),
            Refused | Busy | Backoff => "The receiving mail server isn’t accepting connections right now. Snail will retry.".into(),
            _ => imap.message.clone(),
        };
    }
    format!("{error:#}")
}

fn classify_failure(error: &anyhow::Error) -> FailureClass {
    use snail_core::providers::gmail::{ApiError, GmailError};

    if let Some(gmail) = error.downcast_ref::<GmailError>() {
        return match gmail.kind {
            ApiError::Network => FailureClass::Offline,
            ApiError::Retryable if gmail.status == 429 => FailureClass::ConcurrencyLimited,
            ApiError::Retryable | ApiError::HistoryExpired => FailureClass::Retryable,
            ApiError::Auth | ApiError::WorkspaceBlocked => FailureClass::Terminal,
            ApiError::Other => FailureClass::Retryable,
        };
    }
    if let Some(imap) = error.downcast_ref::<snail_services::imap::ImapError>() {
        use snail_services::imap::ImapErrorKind;
        return match imap.kind {
            ImapErrorKind::Network => FailureClass::Offline,
            // Too many connections or throttled: slow down rather than hammer (E4.21).
            ImapErrorKind::Refused | ImapErrorKind::Busy => FailureClass::ConcurrencyLimited,
            ImapErrorKind::Backoff | ImapErrorKind::Rejected | ImapErrorKind::TokenUnavailable => {
                FailureClass::Retryable
            }
            ImapErrorKind::Tls => FailureClass::Terminal,
            ImapErrorKind::Auth => FailureClass::Terminal,
        };
    }
    if let Some(smtp) = error.downcast_ref::<snail_services::smtp::SmtpError>() {
        use snail_services::smtp::SmtpErrorKind;
        return match smtp.kind {
            SmtpErrorKind::Temporary | SmtpErrorKind::Tls => FailureClass::Retryable,
            SmtpErrorKind::Auth => FailureClass::Terminal,
            SmtpErrorKind::Quota | SmtpErrorKind::Rejected | SmtpErrorKind::Uncertain => {
                FailureClass::Retryable
            }
        };
    }
    if let Some(caldav) = error.downcast_ref::<snail_core::providers::caldav::CalDavError>() {
        use snail_core::providers::caldav::CalDavErrorKind;
        return match caldav.kind {
            CalDavErrorKind::CredentialRevoked => FailureClass::Terminal,
            CalDavErrorKind::Transient => {
                if caldav.status == 429 {
                    FailureClass::ConcurrencyLimited
                } else {
                    FailureClass::Retryable
                }
            }
            CalDavErrorKind::Rediscover | CalDavErrorKind::Other => FailureClass::Retryable,
        };
    }
    if let Some(calendar) =
        error.downcast_ref::<snail_core::providers::google_calendar::GoogleCalendarError>()
    {
        if calendar.auth || calendar.reason == "domainPolicy" {
            return FailureClass::Terminal;
        }
        return if calendar.status == 429 {
            FailureClass::ConcurrencyLimited
        } else {
            FailureClass::Retryable
        };
    }
    if error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(|error| error.is_connect() || error.is_timeout())
    {
        return FailureClass::Offline;
    }
    if error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::NetworkDown
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::TimedOut
            )
        })
    {
        return FailureClass::Offline;
    }
    FailureClass::Retryable
}
