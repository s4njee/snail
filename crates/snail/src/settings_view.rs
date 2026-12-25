//! In-window Settings workspace (plan.md E14): a 236px navigation rail and card-and-row panes.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::{Language, tr};
use snail_ui::{tr, trn, words};
mod addresses_pane;
mod calendar_pane;
pub mod contacts_pane;
mod feed_service_pane;
mod filters_pane;
mod local_mail_pane;
mod network_pane;
mod reminders_exchange;
mod storage;
mod thunderbird_pane;

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_services::pinned_tls::{TrustedCertificate, UntrustedCertificate};
use snail_ui::commands::{CommandId, ShortcutPlatform, ShortcutPreset, commands, display_binding};
use snail_ui::text::TextRole;
use snail_ui::theme::{self, Tint};

use crate::background::login;
use crate::feeds_model::{FeedMute, FeedsModel, MuteAction};
use crate::mail_model::ContactAccess;
use crate::settings::{self, FeedsSettings, GeneralSettings, PassphrasePolicy, PgpSettings};
use crate::settings_model::{
    CollectionKind, ObjectSnapshot, OfflineSnapshot, SettingsAccount, SettingsCollection,
    SettingsModel, StorageSnapshot,
};
use crate::style::{self, ThemePref};
use crate::sync_model::{SyncHub, SyncStatus};
use snail_core::store::{
    HistoryBackfill, HistoryStatus, OfflineHistory, PauseReason, StorageTotals,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Accounts,
    General,
    Addresses,
    Contacts,
    Filters,
    Pgp,
    Appearance,
    Calendar,
    Feeds,
    Keyboard,
    Storage,
    Advanced,
}

impl Pane {
    const ALL: [Self; 12] = [
        Self::Accounts,
        Self::General,
        Self::Addresses,
        Self::Contacts,
        Self::Filters,
        Self::Pgp,
        Self::Appearance,
        Self::Calendar,
        Self::Feeds,
        Self::Keyboard,
        Self::Storage,
        Self::Advanced,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Accounts => "Accounts",
            Self::General => "General",
            Self::Addresses => "From addresses",
            Self::Contacts => "Contacts",
            Self::Filters => "Filters",
            Self::Pgp => "PGP",
            Self::Appearance => "Appearance",
            Self::Calendar => "Calendar",
            Self::Feeds => "Feeds",
            Self::Keyboard => "Keyboard",
            Self::Storage => "Storage",
            Self::Advanced => "Advanced",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Accounts => "Mail and calendars stay readable offline in the local store.",
            Self::General => "Shared mail and calendar behaviour.",
            Self::Addresses => {
                "The addresses you send from, each with its own name, reply-to and signature."
            }
            Self::Contacts => {
                "Your address book on this computer, and the contacts from your accounts."
            }
            Self::Filters => {
                "File, flag or quieten mail as it arrives. The first filter that matches is the one used."
            }
            Self::Pgp => "Keys, passphrases and defaults for OpenPGP mail.",
            Self::Appearance => "Choose how Snail follows the desktop appearance.",
            Self::Calendar => "Weeks, working hours, new-event defaults and time zones.",
            Self::Feeds => "News, blogs and podcasts, read like mail.",
            Self::Keyboard => "Every binding comes from Snail’s command catalogue.",
            Self::Storage => "Your mail, compressed on this computer, for as long as you keep it.",
            Self::Advanced => "Recovery and diagnostics.",
        }
    }
}

pub enum SettingsEvent {
    AddGoogle,
    /// Connect any CalDAV server for calendars (backlog-calendar C1.6); the form is in Calendar.
    AddCalDav,
    OpenPgpManager,
    /// Settings → Feeds changed: the badge, pictures or muted phrases.
    FeedsChanged,
    /// Export every calendar and reminder to files (backlog-calendar C1.8).
    ExportCalendars,
}

pub struct SettingsWorkspace {
    model: SettingsModel,
    sync: Entity<SyncHub>,
    pane: Pane,
    accounts: Arc<Vec<SettingsAccount>>,
    storage: StorageSnapshot,
    general: GeneralSettings,
    starts_at_login: bool,
    system_search_folder: Option<std::path::PathBuf>,
    system_search_busy: bool,
    pgp: PgpSettings,
    selected_identity: Option<i64>,
    signature: Entity<TextareaState>,
    identity_name: Entity<InputState>,
    identity_reply_to: Entity<InputState>,
    new_address: Entity<InputState>,
    /// The account whose Gmail addresses are being read.
    reading_addresses: Option<i64>,
    contacts: Entity<contacts_pane::ContactsPane>,
    local_mail: Entity<local_mail_pane::LocalMailPane>,
    network: Entity<network_pane::NetworkPane>,
    thunderbird: Option<(Entity<thunderbird_pane::ThunderbirdPane>, Subscription)>,
    filters: Entity<filters_pane::FiltersPane>,
    icloud_address: Entity<InputState>,
    icloud_password: Entity<InputState>,
    icloud_username: Entity<InputState>,
    fallback_passphrase: Entity<InputState>,
    fallback_unlocked: bool,
    diagnostics_copied: bool,
    wipe: WipeStep,
    feeds_model: FeedsModel,
    feed_service: Entity<feed_service_pane::FeedServicePane>,
    /// Muted phrases for every feed (R6.2), with the titles of the feeds that have their own.
    mutes: Vec<FeedMute>,
    feed_titles: Vec<(i64, String)>,
    mute_input: Entity<InputState>,
    /// Settings → Calendar's time zone fields, made when the pane first opens.
    zone_inputs: Option<calendar_pane::ZoneInputs>,
    reminder_exchange: Option<reminders_exchange::ExchangePane>,
    /// Downloaded episodes and their bytes (R8.3), for Advanced.
    episode_usage: (usize, u64),
    remove_episodes_confirm: bool,
    add_provider: bool,
    add_icloud: bool,
    mail_form: Option<Entity<crate::account_form::AccountForm>>,
    mail_form_sub: Option<Subscription>,
    mail_form_account: Option<i64>,
    reconnect_password: Entity<InputState>,
    password_account: Option<SettingsAccount>,
    /// Presented by that account's server and waiting for the user to look at it.
    untrusted: Option<UntrustedCertificate>,
    reconnect_cancel: Option<Arc<AtomicBool>>,
    contact_job: Option<(i64, Arc<AtomicBool>, bool)>,
    notification_mailboxes: Option<i64>,
    notification_setting_busy: bool,
    remove_confirm: Option<i64>,
    clear_confirm: bool,
    /// Each Gmail account's offline history (backlog E20.2), loaded off the UI thread.
    offline: HashMap<i64, OfflineSnapshot>,
    offline_loading: bool,
    /// Whether stored mail has been measured, which waits until Settings is first shown.
    offline_measured: bool,
    /// The account whose All mail choice is waiting for confirmation.
    history_confirm: Option<i64>,
    /// The account whose Remove downloaded history is waiting for confirmation.
    remove_history_confirm: Option<i64>,
    /// Every stored object, for Settings → Storage (E20.10).
    objects: Option<ObjectSnapshot>,
    /// The mail archive, for Settings → Storage (E23.12).
    archive: Option<crate::settings_model::ArchiveSnapshot>,
    recompress_confirm: bool,
    /// A re-read of Recompress progress is scheduled.
    archive_polling: bool,
    archive_check: storage::ArchiveCheck,
    exporting: bool,
    busy: bool,
    notice: Option<String>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsEvent> for SettingsWorkspace {}

impl SettingsWorkspace {
    pub fn new(
        model: SettingsModel,
        sync: Entity<SyncHub>,
        feeds_model: FeedsModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let accounts = Arc::new(model.accounts().unwrap_or_default());
        let first_identity = accounts
            .iter()
            .flat_map(|account| account.identities.iter())
            .next()
            .cloned();
        let signature = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr("Your signature"))
                .default_value(
                    first_identity
                        .as_ref()
                        .map(|identity| identity.signature.clone())
                        .unwrap_or_default(),
                )
        });
        let identity_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Name people see"))
                .default_value(
                    first_identity
                        .as_ref()
                        .and_then(|identity| identity.display_name.clone())
                        .unwrap_or_default(),
                )
        });
        let identity_reply_to = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Same as the From address"))
                .default_value(
                    first_identity
                        .as_ref()
                        .and_then(|identity| identity.reply_to.clone())
                        .unwrap_or_default(),
                )
        });
        let new_address = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("name@example.com"))
                .clean_on_escape()
        });
        let filters =
            cx.new(|cx| filters_pane::FiltersPane::new(model.clone(), sync.clone(), window, cx));
        let contacts = cx.new(|cx| contacts_pane::ContactsPane::new(model.clone(), window, cx));
        let network = cx.new(|cx| network_pane::NetworkPane::new(window, cx));
        let local_mail = cx.new(|_| local_mail_pane::LocalMailPane::new(model.clone()));
        let address = cx.new(|cx| InputState::new(window, cx).placeholder(tr("name@icloud.com")));
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("xxxx-xxxx-xxxx-xxxx"))
                .masked(true)
        });
        let username = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr("IMAP username (optional override)"))
        });
        let fallback_passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Encrypted-file passphrase"))
                .masked(true)
        });
        let fallback_unlocked = model.encrypted_secret_fallback_unlocked();
        let mute_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("A word or phrase"))
                .clean_on_escape()
        });
        let subscriptions = vec![
            cx.subscribe(&local_mail, |this, _, _: &local_mail_pane::Changed, cx| {
                this.sync.update(cx, |hub, cx| hub.local_mail_changed(cx));
            }),
            cx.subscribe(&signature, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.notice = None;
                    cx.notify();
                }
            }),
            // Download progress moves with sync; re-read it while Accounts is showing.
            cx.subscribe(&sync, |this, _, _: &crate::sync_model::SyncChanged, cx| {
                if this.pane == Pane::Accounts {
                    this.refresh_offline(false, cx);
                    cx.notify();
                } else if this.pane == Pane::Calendar {
                    this.load_reminder_exchange(cx);
                }
            }),
            cx.subscribe(
                &sync,
                |this, _, _: &crate::sync_model::ContactsChanged, cx| {
                    if this.pane == Pane::Accounts {
                        this.refresh_contact_states(cx);
                    }
                },
            ),
        ];
        let mut subscriptions = subscriptions;
        let feed_service =
            cx.new(|cx| feed_service_pane::FeedServicePane::new(feeds_model.clone(), window, cx));
        subscriptions.push(cx.subscribe(
            &feed_service,
            |_, _, _: &feed_service_pane::FeedServiceChanged, cx| {
                cx.emit(SettingsEvent::FeedsChanged);
            },
        ));
        if let Some(updates) = crate::updates::UpdateHub::global(cx) {
            subscriptions.push(cx.observe(&updates, |_, _, cx| cx.notify()));
        }
        Self {
            storage: model.storage().unwrap_or_default(),
            general: settings::general(cx),
            starts_at_login: login::supported() && login::enabled(),
            system_search_folder: model.system_search_folder().ok().flatten(),
            system_search_busy: false,
            pgp: settings::pgp(cx),
            model,
            sync,
            pane: Pane::Accounts,
            accounts,
            selected_identity: first_identity.map(|identity| identity.id),
            signature,
            identity_name,
            identity_reply_to,
            new_address,
            reading_addresses: None,
            contacts,
            local_mail,
            network,
            thunderbird: None,
            filters,
            icloud_address: address,
            icloud_password: password,
            icloud_username: username,
            fallback_passphrase,
            fallback_unlocked,
            diagnostics_copied: false,
            wipe: WipeStep::Closed,
            feeds_model,
            feed_service,
            mutes: Vec::new(),
            feed_titles: Vec::new(),
            mute_input,
            zone_inputs: None,
            reminder_exchange: None,
            episode_usage: (0, 0),
            remove_episodes_confirm: false,
            add_provider: false,
            add_icloud: false,
            mail_form: None,
            mail_form_sub: None,
            mail_form_account: None,
            reconnect_password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr("New password"))
                    .masked(true)
            }),
            password_account: None,
            untrusted: None,
            reconnect_cancel: None,
            contact_job: None,
            notification_mailboxes: None,
            notification_setting_busy: false,
            remove_confirm: None,
            clear_confirm: false,
            offline: HashMap::new(),
            offline_loading: false,
            offline_measured: false,
            history_confirm: None,
            remove_history_confirm: None,
            objects: None,
            archive: None,
            recompress_confirm: false,
            archive_polling: false,
            archive_check: storage::ArchiveCheck::default(),
            exporting: false,
            busy: false,
            notice: None,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    /// Re-read every Gmail account's offline history off the UI thread. `storage` also measures
    /// the stored originals, which reads one header per message.
    fn refresh_offline(&mut self, storage: bool, cx: &mut Context<Self>) {
        if self.offline_loading && !storage {
            return;
        }
        let ids: Vec<(i64, bool)> = self
            .accounts
            .iter()
            .filter(|account| has_offline_history(&account.kind))
            .map(|account| (account.id, account.kind != "gmail"))
            .collect();
        if ids.is_empty() {
            return;
        }
        self.offline_loading = true;
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            ids.into_iter()
                .filter_map(
                    |(id, imap)| match model.offline_snapshot(id, imap, storage) {
                        Ok(snapshot) => Some((id, snapshot)),
                        Err(error) => {
                            log::warn!("offline history for account {id}: {error:#}");
                            None
                        }
                    },
                )
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let snapshots = task.await;
            this.update(cx, |this, cx| {
                this.offline_loading = false;
                for (id, mut snapshot) in snapshots {
                    if snapshot.storage.is_none() {
                        snapshot.storage = this.offline.get(&id).and_then(|old| old.storage);
                    }
                    this.offline.insert(id, snapshot);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_objects(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.object_snapshot() });
        cx.spawn(async move |this, cx| {
            let objects = task.await;
            this.update(cx, |this, cx| {
                match objects {
                    Ok(objects) => this.objects = Some(objects),
                    Err(error) => log::warn!("stored objects: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Last 30 days or All mail (E20.2). All mail waits for the confirmation in the card.
    fn choose_history(&mut self, account: &SettingsAccount, all: bool, cx: &mut Context<Self>) {
        let current = settings::offline_history(&account.address, cx);
        self.remove_history_confirm = None;
        if all {
            if current.is_all() {
                return;
            }
            self.history_confirm = Some(account.id);
        } else {
            self.history_confirm = None;
            if !current.is_all() {
                return;
            }
            settings::set_offline_history(&account.address, OfflineHistory::default(), cx);
            self.notice =
                Some(tr("The older-mail download stopped. Mail already downloaded stays.").into());
        }
        cx.notify();
    }

    fn confirm_all_mail(&mut self, account: &SettingsAccount, cx: &mut Context<Self>) {
        self.history_confirm = None;
        settings::set_offline_history(&account.address, OfflineHistory::All, cx);
        let account_id = account.id;
        self.sync.update(cx, |hub, cx| {
            hub.history_changed(account_id);
            hub.sync_account_now(account_id, cx);
        });
        self.notice = Some(tr("Downloading all mail in the background.").into());
        self.refresh_offline(false, cx);
        cx.notify();
    }

    /// Pause, or resume (which also retries a failed download and clears a low-disk pause).
    fn pause_history(&mut self, account_id: i64, paused: bool, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.set_history_paused(account_id, paused) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if !paused {
                            this.sync
                                .update(cx, |hub, _| hub.history_changed(account_id));
                        }
                        this.refresh_offline(false, cx);
                    }
                    Err(error) => {
                        this.error = Some(tr!(
                            "Could not change the download: {error}",
                            error = words::error_text(&error)
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Remove downloaded history (E20.8), after its own confirmation. Switches the account back
    /// to the last 30 days first, so the download does not bring the mail back.
    fn remove_history(&mut self, account: &SettingsAccount, cx: &mut Context<Self>) {
        if self.remove_history_confirm != Some(account.id) {
            self.remove_history_confirm = Some(account.id);
            self.history_confirm = None;
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        self.remove_history_confirm = None;
        settings::set_offline_history(&account.address, OfflineHistory::default(), cx);
        self.busy = true;
        let model = self.model.clone();
        let account_id = account.id;
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.remove_downloaded_history(account_id) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(removed) => {
                        this.notice = Some(trn!(removed.messages, "Removed {count} older message from this computer. Gmail still has it.", "Removed {count} older messages from this computer. Gmail still has them.", count = count_label(removed.messages)));
                        this.reload();
                        this.refresh_offline(true, cx);
                    }
                    Err(error) => {
                        this.error = Some(tr!("Could not remove downloaded history: {error}", error = words::error_text(&error)))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Storage → loose objects (E20.10): measured totals, and the background conversion of
    /// older objects.
    fn compression_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut card = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Loose objects", TextRole::EventTitle, cx))
            .child(style::text(
                "Recent mail, drafts, attachments and pictures are kept as one compressed file \
                 each until their month is packed.",
                TextRole::ReadingMeta,
                cx,
            ));
        match &self.objects {
            Some(objects) => {
                card = card.child(style::text(
                    tr!(
                        "All stored objects: {count}, {size}",
                        count = count_label(objects.totals.objects),
                        size = sizes_text(objects.totals.logical, objects.totals.physical)
                    ),
                    TextRole::ReadingMeta,
                    cx,
                ));
                let migration = &objects.migration;
                let line = if migration.complete && migration.rewritten > 0 {
                    Some(tr!(
                        "Older objects compressed: {count} rewritten, {before} → {after}{damaged}",
                        count = count_label(migration.rewritten),
                        before = bytes_label(migration.bytes_before),
                        after = bytes_label(migration.bytes_after),
                        damaged = if migration.corrupt > 0 {
                            tr!(
                                ", {corrupt} damaged and left as they were",
                                corrupt = migration.corrupt
                            )
                        } else {
                            String::new()
                        }
                    ))
                } else if !migration.complete && objects.totals.legacy > 0 {
                    Some(tr!(
                        "Compressing older objects in the background: {done} done, {left} to go",
                        done = count_label(migration.rewritten),
                        left = count_label(objects.totals.legacy)
                    ))
                } else {
                    None
                };
                if let Some(line) = line {
                    card = card.child(style::text(line, TextRole::ReadingMeta, cx));
                }
            }
            None => {
                card = card.child(style::text("Measuring…", TextRole::ReadingMeta, cx));
            }
        }
        card.into_any_element()
    }

    /// The Offline history section of a Gmail account's card.
    fn offline_section(&self, account: &SettingsAccount, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let policy = settings::offline_history(&account.address, cx);
        let snapshot = self.offline.get(&account.id).cloned().unwrap_or_default();
        let job = snapshot.job.clone();
        let pill = |label: &'static str, selected: bool, all: bool, cx: &mut Context<Self>| {
            let account = account.clone();
            div()
                .id(SharedString::from(format!(
                    "offline-{}-{label}",
                    account.id
                )))
                .chosen(selected)
                .px_3()
                .h(px(28.0))
                .flex()
                .items_center()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .on_press(cx.listener(move |this, _, _, cx| this.choose_history(&account, all, cx)))
                .child(style::text(label, TextRole::SidebarCount, cx))
        };
        let mut controls = div()
            .flex()
            .items_center()
            .gap_3()
            .child(style::text("Offline history", TextRole::SectionLabel, cx))
            .child(pill("Last 30 days", !policy.is_all(), false, cx))
            .child(pill("All mail", policy.is_all(), true, cx))
            .child(div().flex_1());
        let account_id = account.id;
        if policy.is_all()
            && let Some(job) = &job
        {
            let action = match job.status {
                HistoryStatus::Running => Some(("Pause", true)),
                HistoryStatus::Paused => Some(("Resume", false)),
                HistoryStatus::Failed => Some(("Retry", false)),
                HistoryStatus::Complete => None,
            };
            if let Some((label, pause)) = action {
                controls = controls.child(
                    labelled_button(format!("history-{label}-{account_id}"), label, palette, cx)
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.pause_history(account_id, pause, cx)
                        })),
                );
            }
        }
        let mut section = div()
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_2()
            .border_t_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(controls)
            .child(style::text(
                match snapshot.imap_folders {
                    Some((walked, total)) => imap_history_text(policy, walked, total),
                    None => history_status_text(policy, job.as_ref()),
                },
                TextRole::ReadingMeta,
                cx,
            ));
        if let Some(storage) = snapshot.storage {
            section = section.child(style::text(
                storage_text(&storage),
                TextRole::ReadingMeta,
                cx,
            ));
        }
        if self.history_confirm == Some(account.id) {
            let confirm = account.clone();
            section = section.child(
                confirm_block(
                    if account.kind == "gmail" {
                        "Download all of this account’s mail? The first download can take hours or \
                         days, uses your Gmail quota and network, and can take several gigabytes of \
                         disk even compressed. Snail stays usable while it runs, and you can pause \
                         it. Spam and Trash are not downloaded."
                    } else {
                        "Download all of this account’s mail? Every synced folder is fetched in \
                         full, newest first, after each sync’s new mail. It can take hours and \
                         several gigabytes of disk even compressed. Choose Last 30 days to stop."
                    },
                    labelled_button(format!("history-confirm-{account_id}"), "Download all mail", palette, cx)
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.confirm_all_mail(&confirm, cx)
                        })),
                    labelled_button(format!("history-cancel-{account_id}"), "Cancel", palette, cx)
                        .on_press(cx.listener(|this, _, _, cx| {
                            this.history_confirm = None;
                            cx.notify();
                        })),
                    palette,
                    cx,
                ),
            );
        }
        if snapshot.older > 0 {
            if self.remove_history_confirm == Some(account.id) {
                let remove = account.clone();
                section = section.child(confirm_block(
                    tr!("Delete {count} messages older than 30 days from this computer? Gmail keeps \
                         them and nothing changes there. {what}", count = count_label(snapshot.older), what = if policy.is_all() {
                            "This account goes back to keeping the last 30 days."
                        } else {
                            ""
                        }),
                    labelled_button(
                        format!("history-remove-yes-{account_id}"),
                        "Remove from this computer",
                        palette,
                        cx,
                    )
                    .text_color(style::color(palette.colors.danger))
                    .on_press(cx.listener(move |this, _, _, cx| this.remove_history(&remove, cx))),
                    labelled_button(
                        format!("history-remove-no-{account_id}"),
                        "Cancel",
                        palette,
                        cx,
                    )
                    .on_press(cx.listener(|this, _, _, cx| {
                        this.remove_history_confirm = None;
                        cx.notify();
                    })),
                    palette,
                    cx,
                ));
            } else {
                let remove = account.clone();
                section = section.child(
                    div().flex().child(
                        labelled_button(
                            format!("history-remove-{account_id}"),
                            "Remove downloaded history…",
                            palette,
                            cx,
                        )
                        .on_press(
                            cx.listener(move |this, _, _, cx| this.remove_history(&remove, cx)),
                        ),
                    ),
                );
            }
        }
        section.into_any_element()
    }

    fn reload(&mut self) {
        match self.model.accounts() {
            Ok(accounts) => self.accounts = Arc::new(accounts),
            Err(error) => {
                self.error = Some(tr!(
                    "Could not load accounts: {error}",
                    error = words::error_text(&error)
                ))
            }
        }
        if let Ok(storage) = self.model.storage() {
            self.storage = storage;
        }
    }

    fn save_general(&mut self, cx: &mut Context<Self>) {
        settings::set_general(self.general.clone(), cx);
        crate::background::settings_changed(cx);
        for account in self.accounts.iter() {
            let minutes = settings::account_sync_minutes(&account.address, cx);
            self.sync.update(cx, |hub, cx| {
                hub.set_account_cadence(account.id, minutes, cx)
            });
        }
        self.notice = Some(tr("General settings saved").into());
        cx.notify();
    }

    fn save_pgp(&mut self, cx: &mut Context<Self>) {
        settings::set_pgp(self.pgp.clone(), cx);
        self.notice = Some(tr("PGP defaults saved").into());
        cx.notify();
    }

    fn toggle_collection(&mut self, collection: SettingsCollection, cx: &mut Context<Self>) {
        match self
            .model
            .set_collection_enabled(&collection, !collection.enabled)
        {
            Ok(()) => {
                self.reload();
                self.sync.update(cx, |hub, cx| hub.sync_now(cx));
                self.error = None;
            }
            Err(error) => {
                self.error = Some(tr!(
                    "Could not update collection: {error}",
                    error = words::error_text(&error)
                ))
            }
        }
        cx.notify();
    }

    /// Open on a new filter with these conditions filled in.
    pub fn show_new_filter(
        &mut self,
        filter: snail_core::filters::MailFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pane = Pane::Filters;
        self.notice = None;
        self.error = None;
        self.filters.update(cx, |filters, cx| {
            filters.reload(cx);
            filters.edit(filter, window, cx);
        });
        cx.notify();
    }

    pub fn show_accounts(&mut self, cx: &mut Context<Self>) {
        self.pane = Pane::Accounts;
        self.reload();
        cx.notify();
    }

    fn refresh_account_contacts(
        &mut self,
        id: i64,
        access: Option<ContactAccess>,
        cx: &mut Context<Self>,
    ) {
        if self.contact_job.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.contact_job = Some((id, cancel.clone(), access.is_some()));
        self.error = None;
        self.notice = None;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.refresh_contacts(id, access, &cancel) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.contact_job = None;
                this.reload();
                match result {
                    Ok(()) => this.notice = Some(tr("Contacts synced.").into()),
                    Err(error) => this.error = Some(tr!("Contacts: {error}", error = error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn refresh_contact_states(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.contact_states() });
        cx.spawn(async move |this, cx| {
            if let Ok(states) = task.await {
                this.update(cx, |this, cx| {
                    for account in Arc::make_mut(&mut this.accounts) {
                        if let Some((_, state)) = states.iter().find(|(id, _)| *id == account.id) {
                            account.contacts = state.clone();
                        }
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn change_mail_notifications(
        &mut self,
        account: i64,
        mailbox: Option<i64>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.notification_setting_busy {
            return;
        }
        self.notification_setting_busy = true;
        self.error = None;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.set_mail_notifications(account, mailbox, enabled) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.notification_setting_busy = false;
                match result {
                    Ok(()) => {
                        if let Some(row) = Arc::make_mut(&mut this.accounts)
                            .iter_mut()
                            .find(|row| row.id == account)
                        {
                            match mailbox {
                                Some(id) => {
                                    if let Some(folder) =
                                        row.collections.iter_mut().find(|folder| {
                                            folder.id == id
                                                && folder.kind == CollectionKind::Mailbox
                                        })
                                    {
                                        folder.mail_notifications = Some(enabled);
                                    }
                                }
                                None => row.mail_notifications = Some(enabled),
                            }
                        }
                    }
                    Err(error) => {
                        this.error = Some(tr!(
                            "Couldn’t change mail notifications. {error}",
                            error = error
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn mail_notification_settings(
        &self,
        account: &SettingsAccount,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let id = account.id;
        let expanded = self.notification_mailboxes == Some(id);
        let busy = self.notification_setting_busy;
        let watching = account
            .collections
            .iter()
            .filter(|folder| folder.mail_notifications == Some(true) && folder.enabled)
            .count();
        div()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(style::color(palette.colors.border_soft))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .flex_col()
                            .child(style::text(
                                "New mail notifications",
                                TextRole::ButtonLabel,
                                cx,
                            ))
                            .child(style::text(
                                if !enabled {
                                    tr("Off for this account").into()
                                } else {
                                    trn!(watching, "{count} mailbox selected · quiet hours follow your system", "{count} mailboxes selected · quiet hours follow your system")
                                },
                                TextRole::ReadingMeta,
                                cx,
                            )),
                    )
                    .child(clickable_toggle(
                        ("account-mail-notifications", id as u64),
                        enabled,
                        "Notify about new mail",
                        cx.listener(move |this, _, _, cx| {
                            this.change_mail_notifications(id, None, !enabled, cx)
                        }),
                        palette,
                    )),
            )
            .child(
                button(
                    if expanded {
                        "Hide notification mailboxes"
                    } else {
                        "Choose notification mailboxes"
                    },
                    palette,
                    cx,
                )
                .id(("show-mail-notification-folders", id as u64))
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.notification_mailboxes = if expanded { None } else { Some(id) };
                    cx.notify();
                })),
            )
            .when(expanded, |view| {
                view.child(
                    div()
                        .id(("mail-notification-folders", id as u64))
                        .max_h(px(232.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .pr_2()
                        .children(account.collections.iter().filter_map(|folder| {
                            let notify = folder.mail_notifications?;
                            let mailbox = folder.id;
                            let available = enabled && folder.enabled && !busy;
                            let helper = if !folder.enabled {
                                Some("Sync is off")
                            } else if !enabled {
                                Some("Account notifications are off")
                            } else {
                                None
                            };
                            Some(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .py_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                style::text(
                                                    words::mailbox(&folder.name),
                                                    TextRole::ReadingMeta,
                                                    cx,
                                                )
                                                .truncate(),
                                            )
                                            .when_some(helper, |row, text| {
                                                row.child(style::text(
                                                    text,
                                                    TextRole::SidebarCount,
                                                    cx,
                                                ))
                                            }),
                                    )
                                    .when(available, |row| {
                                        row.child(clickable_toggle(
                                            ("mailbox-notifications", mailbox as u64),
                                            notify,
                                            "Notify about new mail",
                                            cx.listener(move |this, _, _, cx| {
                                                this.change_mail_notifications(
                                                    id,
                                                    Some(mailbox),
                                                    !notify,
                                                    cx,
                                                )
                                            }),
                                            palette,
                                        ))
                                    })
                                    .when(!available, |row| {
                                        row.child(
                                            div().opacity(0.45).child(toggle(notify, palette)),
                                        )
                                    }),
                            )
                        })),
                )
            })
            .into_any_element()
    }

    fn contacts_settings(&self, account: &SettingsAccount, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let id = account.id;
        let state = &account.contacts;
        let google = account.kind == "gmail";
        let selected_job = self.contact_job.as_ref().filter(|job| job.0 == id);
        let status = if let Some((_, _, grants)) = selected_job {
            if *grants {
                tr("Waiting for Google permission…").into()
            } else {
                tr("Syncing contacts…").into()
            }
        } else if google && state.google_access.is_none() {
            tr("Off until you grant Google Contacts access.").into()
        } else if let Some(error) = &state.last_error {
            words::kept_error_text(error)
        } else if let Some(last) = state.last_success {
            tr!("Last synced {when}", when = relative_time(last))
        } else {
            tr("Not synced yet").into()
        };
        div()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(style::color(palette.colors.border_soft))
            .flex()
            .flex_col()
            .gap_2()
            .child(style::text("Contacts", TextRole::ButtonLabel, cx))
            .child(style::text(status, TextRole::ReadingMeta, cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when(
                        self.contact_job.is_none() && google && state.google_access.is_none(),
                        |row| {
                            row.child(button("Enable read-only contacts", palette, cx).on_press(
                                cx.listener(move |this, _, _, cx| {
                                    this.refresh_account_contacts(id, Some(ContactAccess::Read), cx)
                                }),
                            ))
                        },
                    )
                    .when(
                        self.contact_job.is_none()
                            && google
                            && state.google_access != Some(ContactAccess::Create),
                        |row| {
                            row.child(button("Allow adding contacts", palette, cx).on_press(
                                cx.listener(move |this, _, _, cx| {
                                    this.refresh_account_contacts(
                                        id,
                                        Some(ContactAccess::Create),
                                        cx,
                                    )
                                }),
                            ))
                        },
                    )
                    .when_some(
                        state.google_access.filter(|_| {
                            self.contact_job.is_none() && google && state.last_error.is_some()
                        }),
                        |row, access| {
                            row.child(button("Reconnect Contacts", palette, cx).on_press(
                                cx.listener(move |this, _, _, cx| {
                                    this.refresh_account_contacts(id, Some(access), cx)
                                }),
                            ))
                        },
                    )
                    .when(
                        self.contact_job.is_none() && (!google || state.google_access.is_some()),
                        |row| {
                            row.child(button("Sync contacts now", palette, cx).on_press(
                                cx.listener(move |this, _, _, cx| {
                                    this.refresh_account_contacts(id, None, cx)
                                }),
                            ))
                        },
                    )
                    .when_some(selected_job.filter(|job| job.2), |row, (_, cancel, _)| {
                        let cancel = cancel.clone();
                        row.child(
                            button("Cancel sign-in", palette, cx).on_press(move |_, _, _| {
                                cancel.store(true, Ordering::Relaxed);
                            }),
                        )
                    }),
            )
            .into_any_element()
    }

    fn close_mail_form(&mut self) {
        self.mail_form = None;
        self.mail_form_sub = None;
        self.mail_form_account = None;
    }

    fn open_mail_form(
        &mut self,
        account: Option<SettingsAccount>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.notice = None;
        self.add_icloud = false;
        self.password_account = None;
        let hub = self.sync.clone();
        let reconnect = account.map(|account| (account.id, account.address));
        self.mail_form_account = reconnect.as_ref().map(|(id, _)| *id);
        let form =
            cx.new(|cx| crate::account_form::AccountForm::new(hub, false, reconnect, window, cx));
        self.mail_form_sub = Some(cx.subscribe(
            &form,
            |this, _, event: &crate::account_form::MailConnected, cx| {
                this.close_mail_form();
                // The Thunderbird list goes on to the next account and its filters.
                this.add_provider = this.thunderbird.is_some();
                if let Some((pane, _)) = &this.thunderbird {
                    pane.update(cx, |pane, cx| pane.refresh(cx));
                }
                this.reload();
                this.notice = Some(if event.0.existing {
                    tr("Account reconnected. Snail will sync again now.").into()
                } else {
                    tr("Mail connected. Choose mailboxes, then press Sync now.").into()
                });
                cx.notify();
            },
        ));
        self.mail_form = Some(form);
        cx.notify();
    }

    fn show_thunderbird(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_mail_form();
        self.add_icloud = false;
        let model = self.model.clone();
        let pane = cx.new(|cx| thunderbird_pane::ThunderbirdPane::new(model, cx));
        let subscription = cx.subscribe_in(&pane, window, |this, _, event, window, cx| {
            let account = match event {
                thunderbird_pane::Wanted::SetUp(account) => account,
                thunderbird_pane::Wanted::Mail { folder, under } => {
                    this.local_mail.update(cx, |pane, cx| {
                        pane.import_thunderbird(folder.clone(), under.clone(), cx)
                    });
                    return;
                }
            };
            this.open_mail_form(None, window, cx);
            if let Some(form) = &this.mail_form {
                form.update(cx, |form, cx| form.use_thunderbird(account, window, cx));
            }
        });
        self.thunderbird = Some((pane, subscription));
        cx.notify();
    }

    fn reconnect_account(
        &mut self,
        account: SettingsAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.error = None;
        self.notice = None;
        match account.kind.as_str() {
            "imap" | "microsoft" => self.open_mail_form(Some(account), window, cx),
            "icloud" | "caldav" => {
                self.close_mail_form();
                self.add_icloud = false;
                self.password_account = Some(account);
                self.untrusted = None;
                self.reconnect_password
                    .update(cx, |state, cx| state.set_value("", window, cx));
                cx.notify();
            }
            "gmail" | "google" => {
                let cancel = Arc::new(AtomicBool::new(false));
                self.reconnect_cancel = Some(cancel.clone());
                self.busy = true;
                self.notice =
                    Some(tr("Finish signing in to this Gmail account in your browser.").into());
                let task = self.sync.update(cx, |hub, cx| {
                    hub.reconnect_google(account.id, account.address, cancel, cx)
                });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |this, cx| {
                        this.busy = false;
                        this.reconnect_cancel = None;
                        this.notice = None;
                        match result {
                            Ok(()) => {
                                this.reload();
                                this.notice = Some(
                                    tr("Gmail reconnected. Snail will sync again now.").into(),
                                );
                            }
                            Err(error) if error != tr("Sign-in was cancelled.") => {
                                this.error = Some(error)
                            }
                            Err(_) => {}
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
                cx.notify();
            }
            _ => {}
        }
    }

    fn save_reconnect_password(
        &mut self,
        trust: Option<TrustedCertificate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(account) = self.password_account.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        let accounts = self.sync.read(cx).reminder_accounts();
        let password = self.reconnect_password.read(cx).value().to_string();
        self.busy = true;
        self.error = None;
        self.untrusted = None;
        let task = cx.background_executor().spawn_guarded(async move {
            let now = chrono::Utc::now().timestamp();
            if account.kind == "icloud" {
                let username = accounts.icloud_imap_username(&account.address)?;
                let connected = snail_services::icloud_account::connect(
                    &accounts,
                    &account.address,
                    &password,
                    username.as_deref(),
                    now,
                )?;
                anyhow::Ok(connected.account_id)
            } else {
                let (server, username) =
                    snail_services::caldav_account::split_address(&account.address)?;
                let connected = snail_services::caldav_account::connect(
                    &accounts, &server, &username, &password, trust, now,
                )?;
                anyhow::Ok(connected.account_id)
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(id) => {
                        this.password_account = None;
                        this.reconnect_password
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        this.sync
                            .update(cx, |hub, cx| hub.replace_connection(id, cx));
                        this.reload();
                        this.notice =
                            Some(tr("Account reconnected. Snail will sync again now.").into());
                    }
                    Err(error) => match error.downcast_ref::<UntrustedCertificate>() {
                        Some(untrusted) => this.untrusted = Some(untrusted.clone()),
                        None => {
                            this.error = Some(tr!(
                                "Could not reconnect: {error}",
                                error = words::error_text(&error)
                            ))
                        }
                    },
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn connect_icloud(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let address = self.icloud_address.read(cx).value().to_string();
        let password = self.icloud_password.read(cx).value().to_string();
        let username = self.icloud_username.read(cx).value().to_string();
        let model = self.model.clone();
        self.busy = true;
        self.error = None;
        let task = cx.background_executor().spawn_guarded(async move {
            model.connect_icloud(
                &address,
                &password,
                Some(&username),
                chrono::Utc::now().timestamp(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(account_id) => {
                        this.add_icloud = false;
                        this.add_provider = false;
                        this.reload();
                        this.sync
                            .update(cx, |hub, cx| hub.stage_account_setup(account_id, cx));
                        this.notice = Some(
                            tr("iCloud connected. Choose mailboxes and calendars, then press Sync now.").into(),
                        );
                    }
                    Err(error) => this.error = Some(tr!("Could not connect iCloud: {error}", error = words::error_text(&error))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn unlock_secret_fallback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let passphrase = self.fallback_passphrase.read(cx).value().to_string();
        let model = self.model.clone();
        self.busy = true;
        self.error = None;
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.unlock_encrypted_secret_fallback(&passphrase) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        this.fallback_unlocked = true;
                        this.fallback_passphrase
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        this.notice = Some(
                            tr("Encrypted secret storage is unlocked for this session.").into(),
                        );
                    }
                    Err(error) => {
                        this.error = Some(tr!(
                            "Could not unlock encrypted storage: {error}",
                            error = words::error_text(&error)
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn remove_account(&mut self, account: SettingsAccount, cx: &mut Context<Self>) {
        if self.remove_confirm != Some(account.id) {
            self.remove_confirm = Some(account.id);
            self.notice = Some(tr!(
                "Press Remove again to revoke access and delete {address} locally.",
                address = account.address
            ));
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        let model = self.model.clone();
        let account_id = account.id;
        self.busy = true;
        self.error = None;
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.remove_account(&account) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.remove_confirm = None;
                match result {
                    Ok(()) => {
                        this.sync
                            .update(cx, |hub, cx| hub.forget_account(account_id, cx));
                        this.reload();
                        this.notice = Some(tr("Account removed and credentials wiped").into());
                    }
                    Err(error) => {
                        this.error = Some(tr!(
                            "Could not remove account: {error}",
                            error = words::error_text(&error)
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_maintenance(
        &mut self,
        label: &'static str,
        job: impl FnOnce(SettingsModel) -> anyhow::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { job(model) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        this.reload();
                        if this.pane == Pane::Storage {
                            this.load_objects(cx);
                            this.load_archive(cx);
                        }
                        this.notice = Some(tr(label).into());
                    }
                    Err(error) => {
                        this.error = Some(tr!(
                            "{label} failed: {error}",
                            label = label,
                            error = words::error_text(&error)
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .w(px(236.0))
            .flex_none()
            .h_full()
            .px(px(14.0))
            .py_5()
            .flex()
            .flex_col()
            .gap_1()
            .border_r_1()
            .border_color(style::sidebar_edge(palette))
            .bg(style::color(palette.colors.chrome))
            .child(
                div()
                    .px_3()
                    .pb_3()
                    .child(style::text("Settings", TextRole::SectionLabel, cx)),
            )
            .children(Pane::ALL.map(|pane| {
                let selected = pane == self.pane;
                div()
                    .id(("settings-pane", pane as usize))
                    .chosen(selected)
                    .h(px(34.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .when(selected, |this| this.bg(style::color(palette.colors.card)))
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.pane = pane;
                        this.notice = None;
                        this.error = None;
                        if pane == Pane::Contacts {
                            this.contacts.update(cx, |contacts, cx| contacts.reload(cx));
                        }
                        if pane == Pane::Filters {
                            this.filters.update(cx, |filters, cx| filters.reload(cx));
                        }
                        if pane == Pane::Calendar {
                            this.ensure_zone_inputs(window, cx);
                        }
                        if pane == Pane::Feeds {
                            this.load_feed_mutes(cx);
                        }
                        if pane == Pane::Advanced {
                            this.load_episode_usage(cx);
                            this.load_objects(cx);
                        }
                        if pane == Pane::Storage {
                            this.load_objects(cx);
                            this.load_archive(cx);
                        }
                        if pane == Pane::Accounts {
                            this.refresh_offline(true, cx);
                        }
                        cx.notify();
                    }))
                    .child(style::text(
                        pane.label(),
                        if selected {
                            TextRole::SidebarItemSelected
                        } else {
                            TextRole::SidebarItem
                        },
                        cx,
                    ))
            }))
            .child(div().flex_1())
            .child(style::text(
                tr!("Snail {version}", version = env!("CARGO_PKG_VERSION")),
                TextRole::SidebarCount,
                cx,
            ))
            .child(style::text("GPUI · SQLite", TextRole::SidebarCount, cx))
            .into_any_element()
    }

    fn heading(&self, cx: &App) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .px(px(40.0))
            .pt(px(30.0))
            .pb(px(22.0))
            .flex_none()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text(self.pane.label(), TextRole::CalendarTitle, cx))
            .child(div().mt_2().child(style::text(
                self.pane.description(),
                TextRole::ReadingMeta,
                cx,
            )))
            .into_any_element()
    }

    fn pane_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let content = match self.pane {
            Pane::Accounts => self.accounts_pane(cx),
            Pane::General => div()
                .child(self.general_pane(cx))
                .child(self.network.clone())
                .into_any_element(),
            Pane::Addresses => self.addresses_pane(cx),
            Pane::Contacts => self.contacts.clone().into_any_element(),
            Pane::Filters => self.filters.clone().into_any_element(),
            Pane::Pgp => self.pgp_pane(cx),
            Pane::Appearance => self.appearance_pane(cx),
            Pane::Calendar => self.calendar_pane(cx),
            Pane::Feeds => self.feeds_pane(cx),
            Pane::Keyboard => self.keyboard_pane(cx),
            Pane::Storage => self.storage_pane(cx),
            Pane::Advanced => self.advanced_pane(cx),
        };
        div()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .px(px(40.0))
            .py(px(26.0))
            .child(content)
            .into_any_element()
    }

    fn accounts_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut content = div().flex().flex_col().gap_4();
        for account in self.accounts.iter().cloned() {
            let title =
                account
                    .display_name
                    .clone()
                    .unwrap_or_else(|| match account.kind.as_str() {
                        "gmail" | "google" => tr("Google").into(),
                        "icloud" => "iCloud".into(),
                        "caldav" => tr("Calendar server").into(),
                        "imap" | "microsoft" => {
                            self.sync.read(cx).mail_provider_name(account.id).into()
                        }
                        _ => tr("Account").into(),
                    });
            let initial = match account.kind.as_str() {
                "icloud" => "iC",
                "caldav" => "Cal",
                "imap" => "IM",
                "microsoft" => "MS",
                _ => "G",
            };
            let (status, last_sync, last_error) = self
                .sync
                .read(cx)
                .connection_summary(account.id, &account.address);
            let (status_text, status_color) = account_status(&status, last_sync);
            let reconnect_account = account.clone();
            let reconnect_form = (self.mail_form_account == Some(account.id))
                .then(|| self.mail_form.clone())
                .flatten();
            let password_form = self
                .password_account
                .as_ref()
                .filter(|row| row.id == account.id);
            let mut collections = div().px_4().py_3().flex().flex_wrap().gap_2();
            for collection in account.collections.clone() {
                let enabled = collection.enabled;
                let item = collection.clone();
                collections = collections.child(
                    div()
                        .id((
                            "settings-collection",
                            ((collection.kind as u64) << 32) | collection.id as u64,
                        ))
                        .aria_toggled(enabled.into())
                        .h(px(30.0))
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .cursor_pointer()
                        .opacity(if enabled { 1.0 } else { 0.55 })
                        .on_toggle(cx.listener(move |this, _, _, cx| {
                            this.toggle_collection(item.clone(), cx)
                        }))
                        .child(
                            div()
                                .size(px(9.0))
                                .rounded(px(3.0))
                                .bg(collection_color(&collection, palette)),
                        )
                        .child(style::text(collection.name, TextRole::ButtonLabel, cx))
                        .child(toggle(enabled, palette)),
                );
            }
            let sync = self.sync.clone();
            let sync_account_id = account.id;
            let cadence = settings::account_sync_minutes(&account.address, cx);
            let card_account = account.clone();
            content = content.child(
                div()
                    // Each account has the same buttons, so their ids are kept apart by this one.
                    .id(("account-card", account.id as u64))
                    .rounded(px(palette.radii.panel))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .overflow_hidden()
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .bg(style::color(palette.colors.chrome))
                            .child(
                                div()
                                    .size(px(34.0))
                                    .rounded(px(palette.radii.card))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(style::color(palette.colors.accent_tint))
                                    .child(style::text(initial, TextRole::EventTime, cx)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(style::text(title, TextRole::EventTitle, cx))
                                    .child(style::text(
                                        account.address.clone(),
                                        TextRole::SidebarCount,
                                        cx,
                                    )),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().size(px(7.0)).rounded_full().bg(status_color))
                                    .child(style::text(status_text, TextRole::SidebarCount, cx)),
                            )
                            .child(button("Sync now", palette, cx).on_press(move |_, _, cx| {
                                sync.update(cx, |hub, cx| {
                                    hub.sync_account_now(sync_account_id, cx)
                                });
                            })),
                    )
                    .child(
                        div()
                            .px_4()
                            .py_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_3()
                                    .child(style::text(
                                        last_sync
                                            .map(|at| {
                                                tr!("Last sync {when}", when = relative_time(at))
                                            })
                                            .unwrap_or_else(|| tr("Not synced yet").into()),
                                        TextRole::ReadingMeta,
                                        cx,
                                    ))
                                    .when(
                                        reconnect_form.is_none() && password_form.is_none(),
                                        |row| {
                                            row.child(button("Reconnect", palette, cx).on_press(
                                                cx.listener(move |this, _, window, cx| {
                                                    this.reconnect_account(
                                                        reconnect_account.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                            ))
                                        },
                                    ),
                            )
                            .when_some(last_error, |this, error| {
                                this.child(style::text(
                                    words::kept_error_text(&error),
                                    TextRole::ReadingMeta,
                                    cx,
                                ))
                            }),
                    )
                    .when_some(account.mail_notifications, |this, enabled| {
                        this.child(self.mail_notification_settings(&account, enabled, cx))
                    })
                    .when_some(reconnect_form, |this, form| {
                        this.child(self.mail_form_panel(form, cx))
                    })
                    .when(
                        snail_services::contacts::has_contacts(&account.kind),
                        |this| this.child(self.contacts_settings(&account, cx)),
                    )
                    .when_some(password_form, |this, row| {
                        this.child(
                            div()
                                .px_4()
                                .py_3()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(style::text(
                                    if row.kind == "icloud" {
                                        "Generate a new Apple app-specific password."
                                    } else {
                                        "Enter the current password for this calendar server."
                                    },
                                    TextRole::ReadingMeta,
                                    cx,
                                ))
                                .child(reach::field(&self.reconnect_password))
                                .when_some(self.untrusted.as_ref(), |this, untrusted| {
                                    let accepted = untrusted.certificate.clone();
                                    this.child(crate::certificate::question(
                                        untrusted,
                                        cx.listener(move |this, _, window, cx| {
                                            this.save_reconnect_password(
                                                Some(accepted.clone()),
                                                window,
                                                cx,
                                            )
                                        }),
                                        cx,
                                    ))
                                })
                                .child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .child(button("Save and reconnect", palette, cx).on_press(
                                            cx.listener(|this, _, window, cx| {
                                                this.save_reconnect_password(None, window, cx)
                                            }),
                                        ))
                                        .child(button("Cancel", palette, cx).on_press(
                                            cx.listener(|this, _, _, cx| {
                                                if !this.busy {
                                                    this.password_account = None;
                                                    cx.notify();
                                                }
                                            }),
                                        )),
                                ),
                        )
                    })
                    .child(collections)
                    .child(
                        div()
                            .px_4()
                            .pb_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(style::text("Sync every", TextRole::SectionLabel, cx))
                            .children([5u32, 15, 60, 0].map(|minutes| {
                                let address = account.address.clone();
                                let sync = self.sync.clone();
                                let account_id = account.id;
                                let selected = cadence == minutes;
                                let label = match minutes {
                                    0 => tr("manual").into(),
                                    60 => tr("1 hour").into(),
                                    value => tr!("{value} min", value = value),
                                };
                                div()
                                    .id((
                                        "sync-cadence",
                                        ((account.id as u64) << 32) | minutes as u64,
                                    ))
                                    .chosen(selected)
                                    .px_3()
                                    .h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .cursor_pointer()
                                    .when(selected, |this| {
                                        this.bg(style::color(palette.colors.accent_tint))
                                    })
                                    .on_press(cx.listener(move |_this, _, _, cx| {
                                        settings::set_account_sync_minutes(&address, minutes, cx);
                                        sync.update(cx, |hub, cx| {
                                            hub.set_account_cadence(account_id, minutes, cx)
                                        });
                                        cx.notify();
                                    }))
                                    .child(style::text(label, TextRole::SidebarCount, cx))
                            }))
                            .child(div().flex_1())
                            .child(
                                button(
                                    if self.remove_confirm == Some(account.id) {
                                        "Confirm remove"
                                    } else {
                                        "Remove"
                                    },
                                    palette,
                                    cx,
                                )
                                .text_color(style::color(palette.colors.danger))
                                .on_press(cx.listener(
                                    move |this, _, _, cx| {
                                        this.remove_account(card_account.clone(), cx)
                                    },
                                )),
                            ),
                    )
                    .when(has_offline_history(&account.kind), |card| {
                        card.child(self.offline_section(&account, cx))
                    }),
            );
        }
        content = content.child(
            div()
                .id("settings-add-account")
                .h(px(46.0))
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .rounded(px(palette.radii.panel))
                .border_1()
                .border_dashed()
                .border_color(style::color(palette.colors.border_strong))
                .cursor_pointer()
                .on_press(cx.listener(|this, _, _, cx| {
                    this.add_provider = !this.add_provider;
                    this.add_icloud = false;
                    this.close_mail_form();
                    cx.notify();
                }))
                .child(style::text("+  Add account", TextRole::ButtonLabel, cx)),
        );
        if self.add_provider {
            content = content.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        button("Google", palette, cx).on_press(
                            cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::AddGoogle)),
                        ),
                    )
                    .child(
                        button("iCloud", palette, cx).on_press(cx.listener(|this, _, _, cx| {
                            this.close_mail_form();
                            this.add_icloud = true;
                            cx.notify();
                        })),
                    )
                    .child(button("From Thunderbird", palette, cx).on_press(
                        cx.listener(|this, _, window, cx| this.show_thunderbird(window, cx)),
                    ))
                    .child(button("Other mail provider", palette, cx).on_press(
                        cx.listener(|this, _, window, cx| this.open_mail_form(None, window, cx)),
                    ))
                    .child(
                        button("Other calendar server (CalDAV)", palette, cx).on_press(
                            cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::AddCalDav)),
                        ),
                    ),
            );
        }
        if self.add_provider
            && let Some((pane, _)) = &self.thunderbird
        {
            content = content.child(pane.clone());
        }
        if let Some(form) = &self.mail_form
            && self.mail_form_account.is_none()
        {
            content = content.child(self.mail_form_panel(form.clone(), cx));
        }
        if self.reconnect_cancel.is_some() {
            content = content.child(button("Cancel Gmail sign-in", palette, cx).on_press(
                cx.listener(|this, _, _, _| {
                    if let Some(cancel) = &this.reconnect_cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }),
            ));
        }
        if self.add_icloud {
            content = content.child(self.icloud_form(cx));
        }
        content.child(self.local_mail.clone()).into_any_element()
    }

    fn mail_form_panel(
        &self,
        form: Entity<crate::account_form::AccountForm>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(form)
            .child(
                button("Close form", palette, cx).on_press(cx.listener(|this, _, _, cx| {
                    this.close_mail_form();
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    fn icloud_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Connect iCloud", TextRole::EventTitle, cx))
            .child(style::text(
                "At account.apple.com open Sign-In and Security → App-Specific Passwords. Two-factor authentication is required; Apple permits 25 active passwords. Changing your Apple Account password revokes every app password.",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(reach::field(&self.icloud_address).named("iCloud address"))
            .child(reach::field(&self.icloud_password).named("App-specific password"))
            .child(reach::field(&self.icloud_username))
            .child(style::text(
                "Usually Snail tries the full address, then its name part. Legacy @me.com, @mac.com, and custom-domain accounts can override the IMAP username here.",
                TextRole::SidebarCount,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .child(primary_button(if self.busy { "Connecting…" } else { "Connect iCloud" }, palette, cx).on_press(
                        cx.listener(|this, _, _, cx| this.connect_icloud(cx)),
                    )),
            )
            .into_any_element()
    }

    fn general_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let language = settings::language(cx);
        let row = |title: &'static str, helper: Option<&'static str>, control: AnyElement| {
            div()
                .min_h(px(54.0))
                .px_4()
                .py_3()
                .flex()
                .items_center()
                .border_b_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(style::text(title, TextRole::EventTitle, cx))
                        .when_some(helper, |this, helper| {
                            this.child(style::text(helper, TextRole::ReadingMeta, cx))
                        }),
                )
                .child(div().flex_1())
                .child(control)
        };
        div()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .overflow_hidden()
            .child(row(
                "Language",
                Some("Text fields that are already open change when they next open."),
                cycle_button(
                    language.map_or("Same as this computer", Language::name),
                    "general-language",
                    cx.listener(move |_, _, _, cx| {
                        let next = match language {
                            None => Language::ALL.first(),
                            Some(current) => Language::ALL
                                .iter()
                                .skip_while(|language| **language != current)
                                .nth(1),
                        };
                        settings::set_language(next.copied(), cx);
                    }),
                    palette,
                    cx,
                )
                .into_any_element(),
            ))
            .child(row(
                "Check for new mail and events",
                None,
                cycle_button(
                    interval_label(self.general.check_interval_minutes),
                    "general-interval",
                    cx.listener(|this, _, _, cx| {
                        this.general.check_interval_minutes =
                            match this.general.check_interval_minutes {
                                5 => 15,
                                15 => 60,
                                60 => 0,
                                _ => 5,
                            };
                        this.save_general(cx);
                    }),
                    palette,
                    cx,
                )
                .into_any_element(),
            ))
            .child(row(
                "Load remote images",
                Some("Off keeps senders from knowing you opened a message"),
                clickable_toggle(
                    "general-remote-images",
                    self.general.load_remote_images,
"Load remote images",
                    cx.listener(|this, _, _, cx| {
                        this.general.load_remote_images = !this.general.load_remote_images;
                        this.save_general(cx);
                    }),
                    palette,
                )
                .into_any_element(),
            ))
            .child(row(
                "Group messages by thread",
                None,
                clickable_toggle(
                    "general-threading",
                    self.general.group_by_thread,
"Group messages by thread",
                    cx.listener(|this, _, _, cx| {
                        this.general.group_by_thread = !this.general.group_by_thread;
                        this.save_general(cx);
                    }),
                    palette,
                )
                .into_any_element(),
            ))
            .when(!cfg!(target_os = "macos"), |this| {
                this.child(row(
                    "Keep running when the window is closed",
                    Some(
                        "Mail, reminders and Send Later carry on. Open Snail again, or use its tray icon, to bring the window back.",
                    ),
                    clickable_toggle(
                        "general-keep-running",
                        self.general.keep_running,
"Keep running when the window is closed",
                        cx.listener(|this, _, _, cx| {
                            this.general.keep_running = !this.general.keep_running;
                            this.save_general(cx);
                        }),
                        palette,
                    )
                    .into_any_element(),
                ))
            })
            .when(login::supported(), |this| {
                this.child(row(
                    "Start at login",
                    Some(if cfg!(target_os = "macos") || self.general.keep_running {
                        "Starts without opening a window."
                    } else {
                        "Opens the window when you sign in to this computer."
                    }),
                    clickable_toggle(
                        "general-start-at-login",
                        self.starts_at_login,
"Start at login",
                        cx.listener(|this, _, _, cx| {
                            if let Err(error) = login::set(!this.starts_at_login) {
                                this.notice =
                                    Some(tr!("Couldn’t change what starts at login: {error}", error = error));
                            }
                            this.starts_at_login = login::enabled();
                            cx.notify();
                        }),
                        palette,
                    )
                    .into_any_element(),
                ))
            })
            .child(
                div()
                    .min_h(px(54.0))
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .child(style::text("Undo send window", TextRole::EventTitle, cx))
                    .child(div().flex_1())
                    .child(cycle_button(
                        tr!("{count} seconds", count = self.general.undo_send_seconds),
                        "general-undo",
                        cx.listener(|this, _, _, cx| {
                            this.general.undo_send_seconds = match this.general.undo_send_seconds {
                                0 => 5,
                                5 => 10,
                                10 => 30,
                                _ => 0,
                            };
                            this.save_general(cx);
                        }),
                        palette,
                        cx,
                    )),
            )
            .when(snail_services::system_search::supported(), |this| {
                this.child(self.system_search_settings(cx))
            })
            .into_any_element()
    }

    fn system_search_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let platform = if cfg!(target_os = "macos") {
            "Spotlight"
        } else {
            "Windows Search"
        };
        div().px_4().py_3().flex().flex_col().gap_2()
            .border_t_1().border_color(style::color(palette.colors.border_soft))
            .child(style::text(tr!("Search with {platform}", platform = platform), TextRole::EventTitle, cx))
            .child(style::text(
                "Opt in to make subjects and senders searchable in a local folder. Bodies and attachments stay in Snail.",
                TextRole::ReadingMeta,cx,
            ))
            .when_some(self.system_search_folder.as_ref(), |view, folder| {
                view.child(style::text(folder.display().to_string(),TextRole::ReadingMeta,cx).truncate())
            })
            .when(self.system_search_busy, |view| view.child(style::text("Updating search cards…",TextRole::ReadingMeta,cx)))
            .when(!self.system_search_busy, |view| {
                if self.system_search_folder.is_some() {
                    view.child(div().flex().flex_wrap().gap_2()
                        .child(button("Refresh search cards",palette,cx).on_press(cx.listener(|this,_,_,cx| {
                            this.run_system_search(None,false,cx);
                        })))
                        .child(button("Turn off and remove cards",palette,cx).on_press(cx.listener(|this,_,_,cx| {
                            this.run_system_search(None,true,cx);
                        }))))
                } else {
                    view.child(button("Choose local index folder…",palette,cx).on_press(cx.listener(|this,_,_,cx|{
                        if let Some(path)=rfd::FileDialog::new()
                            .set_title(tr("Choose a local, indexed folder for subject and sender cards")).pick_folder() {
                            this.run_system_search(Some(path),false,cx);
                        }
                    })))
                }
            }).into_any_element()
    }

    fn run_system_search(
        &mut self,
        folder: Option<std::path::PathBuf>,
        disable: bool,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        self.system_search_busy = true;
        self.error = None;
        self.notice = None;
        let task = cx.background_executor().spawn_guarded(async move {
            let status = if disable {
                model.disable_system_search()?;
                tr("System search is off. Snail removed its search cards.").to_owned()
            } else if let Some(folder) = folder {
                let (_, count) = model.enable_system_search(&folder)?;
                trn!(
                    count,
                    "{count} search card ready for the system index.",
                    "{count} search cards ready for the system index."
                )
            } else {
                let count = model.refresh_system_search()?.unwrap_or_default();
                trn!(
                    count,
                    "{count} search card ready for the system index.",
                    "{count} search cards ready for the system index."
                )
            };
            anyhow::Ok((model.system_search_folder()?, status))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.system_search_busy = false;
                match result {
                    Ok((folder, status)) => {
                        this.system_search_folder = folder;
                        this.notice = Some(status);
                    }
                    Err(error) => {
                        this.error =
                            Some(tr!("System search couldn’t finish. {error}", error = error))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pgp_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let keys = self.model.pgp_keys();
        let mut content = div().flex().flex_col().gap_4();
        let mut key_card = div()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft));
        if keys.is_empty() {
            key_card = key_card.child(div().p_4().child(style::text(
                "No OpenPGP keys imported",
                TextRole::ReadingMeta,
                cx,
            )));
        } else {
            for key in keys {
                key_card = key_card.child(
                    div()
                        .px_4()
                        .py_3()
                        .border_b_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .child(style::text(
                            key.user_ids
                                .first()
                                .cloned()
                                .unwrap_or_else(|| tr("Unnamed key").into()),
                            TextRole::EventTitle,
                            cx,
                        ))
                        .child(style::text(key.fingerprint, TextRole::SidebarCount, cx)),
                );
            }
        }
        content =
            content
                .child(key_card)
                .child(button("Manage keys…", palette, cx).on_press(
                    cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::OpenPgpManager)),
                ))
                .child(settings_row(
                    "Passphrase policy",
                    cycle_button(
                        match self.pgp.passphrase_policy {
                            PassphrasePolicy::Session => "Session only",
                            PassphrasePolicy::Keychain => "Remember in keychain",
                        },
                        "pgp-passphrase-policy",
                        cx.listener(|this, _, _, cx| {
                            this.pgp.passphrase_policy = match this.pgp.passphrase_policy {
                                PassphrasePolicy::Session => PassphrasePolicy::Keychain,
                                PassphrasePolicy::Keychain => PassphrasePolicy::Session,
                            };
                            this.save_pgp(cx);
                        }),
                        palette,
                        cx,
                    )
                    .into_any_element(),
                    palette,
                    cx,
                ))
                .child(settings_row(
                    "Sign messages by default",
                    clickable_toggle(
                        "pgp-default-sign",
                        self.pgp.sign_by_default,
                        "Sign messages by default",
                        cx.listener(|this, _, _, cx| {
                            this.pgp.sign_by_default = !this.pgp.sign_by_default;
                            this.save_pgp(cx);
                        }),
                        palette,
                    )
                    .into_any_element(),
                    palette,
                    cx,
                ))
                .child(settings_row(
                    "Encrypt when every recipient has a key",
                    clickable_toggle(
                        "pgp-default-encrypt",
                        self.pgp.encrypt_by_default,
                        "Encrypt when every recipient has a key",
                        cx.listener(|this, _, _, cx| {
                            this.pgp.encrypt_by_default = !this.pgp.encrypt_by_default;
                            this.save_pgp(cx);
                        }),
                        palette,
                    )
                    .into_any_element(),
                    palette,
                    cx,
                ))
                .child(settings_row(
                    "Discover keys through WKD",
                    clickable_toggle(
                        "pgp-wkd",
                        self.pgp.wkd_discovery,
                        "Discover keys through WKD",
                        cx.listener(|this, _, _, cx| {
                            this.pgp.wkd_discovery = !this.pgp.wkd_discovery;
                            this.save_pgp(cx);
                        }),
                        palette,
                    )
                    .into_any_element(),
                    palette,
                    cx,
                ));
        content.into_any_element()
    }

    fn appearance_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let themes = div()
            .flex()
            .flex_wrap()
            .gap_3()
            .children(ThemePref::ALL.map(|preference| {
                let label = preference.label();
                let selected = settings::pref(cx) == preference;
                div()
                    .id(("appearance", preference as usize))
                    .chosen(selected)
                    .w(px(150.0))
                    .h(px(92.0))
                    .p_4()
                    .rounded(px(palette.radii.card))
                    .border_1()
                    .border_color(style::color(if selected {
                        palette.colors.accent
                    } else {
                        palette.colors.border_soft
                    }))
                    .cursor_pointer()
                    .on_press(cx.listener(move |_this, _, _, cx| {
                        settings::set(preference, cx);
                        cx.notify();
                    }))
                    .child(style::text(label, TextRole::EventTitle, cx))
                    .child(style::text(
                        if selected { "Selected" } else { "Choose" },
                        TextRole::ReadingMeta,
                        cx,
                    ))
            }));
        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(themes)
            .child(self.text_size_card(cx))
            .when(settings::pref(cx) == ThemePref::Xcalibur, |pane| {
                pane.child(self.xcalibur_accents(cx))
                    .child(self.xcalibur_tints(cx))
            })
            .into_any_element()
    }

    /// Interface and message text size (backlogv2 S4.2).
    fn text_size_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let size = settings::text_size(cx);
        let interface = self.text_size_row(
            "interface-size",
            "Interface size",
            "Everything in the window: lists, buttons, menus and messages.",
            size.interface,
            |size, interface| settings::TextSize { interface, ..size },
            cx,
        );
        let message = self.text_size_row(
            "message-size",
            "Message text size",
            if cfg!(target_os = "macos") {
                "Messages and articles only, on top of the interface size. Also ⌘+, ⌘− and ⌘0."
            } else {
                "Messages and articles only, on top of the interface size. Also Ctrl +, Ctrl − and Ctrl 0."
            },
            size.message,
            |size, message| settings::TextSize { message, ..size },
            cx,
        );
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_4()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(interface)
            .child(message)
            .into_any_element()
    }

    fn text_size_row(
        &self,
        id: &'static str,
        title: &'static str,
        helper: &'static str,
        current: u32,
        with: fn(settings::TextSize, u32) -> settings::TextSize,
        cx: &mut Context<Self>,
    ) -> Div {
        let palette = style::palette(cx);
        let choices = style::TEXT_SIZES.map(|percent| {
            let selected = percent == current;
            div()
                .id((id, percent as usize))
                .chosen(selected)
                .px_3()
                .py(px(6.0))
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(if selected {
                    palette.colors.accent
                } else {
                    palette.colors.border_soft
                }))
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .cursor_pointer()
                .on_press(cx.listener(move |_, _, _, cx| {
                    settings::set_text_size(with(settings::text_size(cx), percent), cx);
                    cx.notify();
                }))
                .child(style::text(
                    format!("{percent}%"),
                    TextRole::ButtonLabel,
                    cx,
                ))
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(style::text(title, TextRole::EventTitle, cx))
            .child(style::text(helper, TextRole::ReadingMeta, cx))
            .child(div().flex().flex_wrap().gap_2().children(choices))
    }

    /// Xcalibur's accent (E27): its own blue, then the suite's swatches, as xxplorer offers them.
    fn xcalibur_accents(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let look = style::xcalibur_look(cx);
        let choices = std::iter::once(("Xcalibur blue", None)).chain(
            theme::ACCENT_PRESETS
                .iter()
                .map(|&(name, colour)| (name, Some(colour))),
        );
        let swatches = choices.enumerate().map(|(index, (name, accent))| {
            let chosen = look.accent == accent;
            let fill = accent
                .map(|[r, g, b]| [r, g, b, 0xff])
                .unwrap_or(theme::XCALIBUR.accent_fill);
            div()
                .id(("xcalibur-accent", index))
                .named(name)
                .debug_selector(move || format!("xcalibur-accent-{index}"))
                .size(px(24.0))
                .flex_none()
                .rounded_full()
                .cursor_pointer()
                .bg(style::color(fill))
                .border_2()
                .border_color(style::color(if chosen {
                    palette.colors.ink
                } else {
                    palette.colors.canvas
                }))
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tr(name)).build(window, cx)
                })
                .on_press(cx.listener(move |_this, _, _, cx| {
                    settings::set_xcalibur_look(style::XcaliburLook { accent, ..look }, cx);
                    cx.notify();
                }))
        });
        let chosen = theme::ACCENT_PRESETS
            .iter()
            .find(|(_, colour)| look.accent == Some(*colour))
            .map_or(tr("Xcalibur blue"), |(name, _)| name);
        appearance_section(
            "Accent",
            "Links, buttons and focus take the suite's accent colours.",
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(swatches)
                .child(
                    div()
                        .ml_2()
                        .child(style::text(chosen, TextRole::ReadingMeta, cx)),
                )
                .into_any_element(),
            cx,
        )
    }

    /// Xcalibur's background tint (E27): the grounds much darker, leaned toward a hue by a hair.
    fn xcalibur_tints(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let look = style::xcalibur_look(cx);
        let chips = Tint::ALL.map(|tint| {
            let chosen = look.tint == tint;
            // The dot names the hue; the grounds themselves differ by a level or two.
            let dot = match tint.hue() {
                Some(hue) => hsla(hue / 360.0, 0.55, 0.55, 1.0),
                None if tint == Tint::Neutral => style::color([0x80, 0x80, 0x80, 0xff]),
                None => style::color(theme::XCALIBUR.canvas),
            };
            div()
                .id(("xcalibur-tint", tint as usize))
                .debug_selector(move || format!("xcalibur-tint-{}", tint.token()))
                .h(px(30.0))
                .px_3()
                .flex()
                .items_center()
                .gap_2()
                .rounded(px(palette.radii.control))
                .border_1()
                .border_color(style::color(if chosen {
                    palette.colors.accent
                } else {
                    palette.colors.border_soft
                }))
                .when(chosen, |chip| {
                    chip.bg(style::color(palette.colors.accent_tint))
                })
                .cursor_pointer()
                .on_press(cx.listener(move |_this, _, _, cx| {
                    settings::set_xcalibur_look(style::XcaliburLook { tint, ..look }, cx);
                    cx.notify();
                }))
                .child(
                    div()
                        .size(px(10.0))
                        .rounded_full()
                        .bg(dot)
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong)),
                )
                .child(style::text(tint.label(), TextRole::ButtonLabel, cx))
        });
        appearance_section(
            "Background",
            "Take the window and panels near-black, with a hint of colour.",
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(chips)
                .into_any_element(),
            cx,
        )
    }

    /// Development (`SNAIL_OPEN_FEEDS=settings`): open on the Feeds pane.
    pub fn dev_show_feeds(&mut self, cx: &mut Context<Self>) {
        self.pane = Pane::Feeds;
        self.load_feed_mutes(cx);
    }

    /// Development (`SNAIL_OPEN_FEEDS=calendar-settings`): open on the Calendar pane.
    pub fn dev_show_calendar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pane = Pane::Calendar;
        self.ensure_zone_inputs(window, cx);
    }

    /// Development (`SNAIL_OPEN_FEEDS=appearance`): open on the Appearance pane.
    pub fn dev_show_appearance(&mut self) {
        self.pane = Pane::Appearance;
    }

    /// Development (`SNAIL_OPEN_FEEDS=storage`): open on the Storage pane.
    pub fn dev_show_storage(&mut self, cx: &mut Context<Self>) {
        self.pane = Pane::Storage;
        self.load_objects(cx);
        self.load_archive(cx);
    }

    /// Development (`SNAIL_OPEN_FEEDS=advanced`): open on the Advanced pane.
    pub fn dev_show_advanced(&mut self, cx: &mut Context<Self>) {
        self.pane = Pane::Advanced;
        self.load_episode_usage(cx);
        self.load_objects(cx);
    }

    /// Load what the Feeds pane lists: the feed service, muted phrases and the feeds they belong to.
    fn load_feed_mutes(&mut self, cx: &mut Context<Self>) {
        self.feed_service.update(cx, |pane, cx| pane.reload(cx));
        let model = self.feeds_model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let titles = model
                .sources()
                .feeds
                .into_iter()
                .map(|feed| (feed.id, feed.title))
                .collect::<Vec<_>>();
            (model.mutes(), titles)
        });
        cx.spawn(async move |this, cx| {
            let (mutes, titles) = task.await;
            this.update(cx, |this, cx| {
                this.mutes = mutes;
                this.feed_titles = titles;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// How many episodes are downloaded and how much they take (R8.3).
    fn load_episode_usage(&mut self, cx: &mut Context<Self>) {
        let model = self.feeds_model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.episode_usage() });
        cx.spawn(async move |this, cx| {
            let usage = task.await;
            this.update(cx, |this, cx| {
                this.episode_usage = usage;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A new episode limit: apply it now, removing the first episodes to go.
    fn set_episode_limit(&mut self, gigabytes: u32, cx: &mut Context<Self>) {
        self.set_feeds(|feeds| feeds.episode_limit_gb = gigabytes, cx);
        let Some(limit) = settings::feeds(cx).episode_limit_bytes() else {
            return;
        };
        let model = self.feeds_model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            // The episode playing may be among them; the player keeps its open file.
            let removed = model.enforce_episode_limit(limit, &[]);
            (removed, model.episode_usage())
        });
        cx.spawn(async move |this, cx| {
            let (removed, usage) = task.await;
            this.update(cx, |this, cx| {
                this.episode_usage = usage;
                if removed > 0 {
                    this.notice = Some(trn!(
                        removed,
                        "Removed {count} episode to fit the new limit",
                        "Removed {count} episodes to fit the new limit"
                    ));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn remove_all_episodes(&mut self, cx: &mut Context<Self>) {
        if !self.remove_episodes_confirm {
            self.remove_episodes_confirm = true;
            self.notice =
                Some(tr("Press Confirm remove to delete every downloaded episode.").into());
            cx.notify();
            return;
        }
        self.remove_episodes_confirm = false;
        let model = self.feeds_model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let removed = model.remove_all_episode_downloads();
            (removed, model.episode_usage())
        });
        cx.spawn(async move |this, cx| {
            let (removed, usage) = task.await;
            this.update(cx, |this, cx| {
                this.episode_usage = usage;
                this.notice = Some(trn!(
                    removed,
                    "Removed {count} downloaded episode",
                    "Removed {count} downloaded episodes"
                ));
                cx.emit(SettingsEvent::FeedsChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_feeds(&mut self, change: impl FnOnce(&mut FeedsSettings), cx: &mut Context<Self>) {
        let mut value = settings::feeds(cx);
        change(&mut value);
        settings::set_feeds(value, cx);
        cx.emit(SettingsEvent::FeedsChanged);
        cx.notify();
    }

    /// Add the phrase box's text as a mute for every feed, or remove one.
    fn change_feed_mute(
        &mut self,
        add: Option<MuteAction>,
        remove: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let phrase = self.mute_input.read(cx).value().trim().to_string();
        if add.is_some() {
            if phrase.is_empty() {
                return;
            }
            self.mute_input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
        let model = self.feeds_model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let mut error = None;
            if let Some(action) = add
                && let Err(failed) = model.add_mute(None, &phrase, action)
            {
                error = Some(failed.to_string());
            }
            if let Some(id) = remove {
                model.remove_mute(id);
            }
            (model.mutes(), error)
        });
        cx.spawn(async move |this, cx| {
            let (mutes, error) = task.await;
            this.update(cx, |this, cx| {
                this.mutes = mutes;
                this.error = error;
                cx.emit(SettingsEvent::FeedsChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn feeds_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let feeds = settings::feeds(cx);
        let row = |id: &'static str, title: &'static str, helper: &'static str, on: bool| {
            div()
                .id(id)
                .aria_toggled(on.into())
                .p_4()
                .flex()
                .items_center()
                .gap_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .cursor_pointer()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text(title, TextRole::EventTitle, cx))
                        .child(style::text(helper, TextRole::ReadingMeta, cx)),
                )
                .child(toggle(on, palette))
        };
        let widths = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Article width", TextRole::EventTitle, cx))
            .child(style::text(
                "Shorter lines are easier to follow in a wide window. The size of the text is under Appearance.",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(div().flex().flex_wrap().gap_2().children(
                settings::ArticleWidth::ALL.map(|(width, label)| {
                    let selected = feeds.article_width == width;
                    div()
                        .id(("article-width", width as usize))
                        .chosen(selected)
                        .px_3()
                        .py(px(6.0))
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(if selected {
                            palette.colors.accent
                        } else {
                            palette.colors.border_soft
                        }))
                        .when(selected, |this| {
                            this.bg(style::color(palette.colors.accent_tint))
                        })
                        .cursor_pointer()
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.set_feeds(|feeds| feeds.article_width = width, cx)
                        }))
                        .child(style::text(label, TextRole::ButtonLabel, cx))
                }),
            ));
        let mutes = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Muted phrases", TextRole::EventTitle, cx))
            .child(style::text(
                "Articles with a muted phrase in their title or text are hidden, or arrive already read. Whole words only, and capitals don’t matter. A feed’s own phrases are in its settings.",
                TextRole::ReadingMeta,
                cx,
            ))
            .when(self.mutes.is_empty(), |this| {
                this.child(style::text("Nothing is muted.", TextRole::ReadingMeta, cx))
            })
            .when(!self.mutes.is_empty(), |this| {
                this.child(div().flex().flex_wrap().gap_2().children(self.mutes.iter().map(
                    |mute| {
                        let id = mute.id;
                        let mut text = mute.phrase.clone();
                        if let Some(feed_id) = mute.feed_id {
                            let title = self
                                .feed_titles
                                .iter()
                                .find(|(id, _)| *id == feed_id)
                                .map(|(_, title)| title.as_str())
                                .unwrap_or(tr("one feed"));
                            text.push_str(&format!(" · {title}"));
                        }
                        if mute.action == MuteAction::MarkRead {
                            text.push_str(tr(" · mark read"));
                        }
                        text.push_str("  ×");
                        div()
                            .id(("feeds-mute", id as u64))
                            .h(px(26.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(px(13.0))
                            .border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .cursor_pointer()
                            .child(style::text(text, TextRole::ReadingMeta, cx))
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.change_feed_mute(None, Some(id), window, cx)
                            }))
                    },
                )))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(reach::field(&self.mute_input)))
                    .child(button("Hide", palette, cx).on_press(cx.listener(
                        |this, _, window, cx| {
                            this.change_feed_mute(Some(MuteAction::Hide), None, window, cx)
                        },
                    )))
                    .child(button("Mark read", palette, cx).on_press(cx.listener(
                        |this, _, window, cx| {
                            this.change_feed_mute(Some(MuteAction::MarkRead), None, window, cx)
                        },
                    ))),
            );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                row(
                    "feeds-show",
                    "Show Feeds",
                    "The Feeds workspace and its titlebar button. Nothing is fetched until you open it.",
                    feeds.show,
                )
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.set_feeds(|feeds| feeds.show = !feeds.show, cx)
                })),
            )
            .child(
                row(
                    "feeds-badge",
                    "Count articles in the app badge",
                    "Unread articles join unread mail in the Dock or taskbar badge.",
                    feeds.in_badge,
                )
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.set_feeds(|feeds| feeds.in_badge = !feeds.in_badge, cx)
                })),
            )
            .child(
                row(
                    "feeds-images",
                    "Load pictures in articles",
                    "Off: articles show text only, and pictures load when you ask. Each feed can also turn its own off.",
                    feeds.load_images,
                )
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.set_feeds(|feeds| feeds.load_images = !feeds.load_images, cx)
                })),
            )
            .child(
                row(
                    "feeds-read-on-scroll",
                    "Mark articles read as they scroll by",
                    "An article counts as read once it has left the top of the list. One you set back to unread stays unread.",
                    feeds.read_on_scroll,
                )
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.set_feeds(|feeds| feeds.read_on_scroll = !feeds.read_on_scroll, cx)
                })),
            )
            .child(widths)
            .child(self.feed_service.clone())
            .child(mutes)
            .into_any_element()
    }

    fn keyboard_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut table = div()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .overflow_hidden();
        let platform = if cfg!(target_os = "macos") {
            ShortcutPlatform::Mac
        } else {
            ShortcutPlatform::Other
        };
        for command in commands() {
            table = table.child(
                div()
                    .h(px(42.0))
                    .px_4()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .child(style::text(command.title, TextRole::EventTitle, cx))
                    .child(div().flex_1())
                    .child(style::text(
                        command.context.label(),
                        TextRole::SidebarCount,
                        cx,
                    ))
                    .when(command.id != CommandId::QuickAddReminder, |this| {
                        this.child(
                            div()
                                .ml_4()
                                .px_2()
                                .py_1()
                                .rounded(px(palette.radii.label))
                                .bg(style::color(palette.colors.sunken))
                                .child(style::text(
                                    crate::commands::binding_label(command, platform, cx),
                                    TextRole::EventTime,
                                    cx,
                                )),
                        )
                    })
                    .when(command.id == CommandId::QuickAddReminder, |this| {
                        let selected = settings::quick_add_shortcut(cx);
                        this.child(div().ml_4().flex().gap_1().children(
                            settings::QuickAddShortcut::ALL.into_iter().enumerate().map(
                                |(index, choice)| {
                                    div()
                                        .id(("quick-add-shortcut", index))
                                        .px_2()
                                        .py_1()
                                        .rounded(px(palette.radii.label))
                                        .cursor_pointer()
                                        .bg(style::color(if selected == choice {
                                            palette.colors.accent_tint
                                        } else {
                                            palette.colors.sunken
                                        }))
                                        .on_press(cx.listener(move |_, _, _, cx| {
                                            settings::set_quick_add_shortcut(choice, cx);
                                            cx.notify();
                                        }))
                                        .child(style::text(
                                            display_binding(choice.binding(), platform),
                                            TextRole::EventTime,
                                            cx,
                                        ))
                                },
                            ),
                        ))
                    }),
            );
        }
        let chosen = settings::shortcut_preset(cx);
        let choice = |label: &'static str, id: &'static str, value: ShortcutPreset| {
            div()
                .id(id)
                .h(px(28.0))
                .px_3()
                .flex()
                .items_center()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .bg(style::color(if chosen == value {
                    palette.colors.accent_tint
                } else {
                    palette.colors.sunken
                }))
                .child(style::text(label, TextRole::ButtonLabel, cx))
                .on_press(cx.listener(move |_, _, _, cx| {
                    settings::set_shortcut_preset(value, cx);
                    cx.notify();
                }))
        };
        let keys = div()
            .p_4()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(style::text("Shortcuts", TextRole::EventTitle, cx))
                    .child(style::text(
                        "Choose Thunderbird to use its keys wherever both programs do the same thing.",
                        TextRole::ReadingMeta,
                        cx,
                    )),
            )
            .child(choice("Snail", "keys-snail", ShortcutPreset::Snail))
            .child(choice(
                "Thunderbird",
                "keys-thunderbird",
                ShortcutPreset::Thunderbird,
            ));
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(keys)
            .child(table)
            .into_any_element()
    }

    /// Downloaded podcast episodes (R8.3): how much they take, the limit, and clean-up.
    fn episodes_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let feeds = settings::feeds(cx);
        let (count, bytes) = self.episode_usage;
        let summary = match count {
            0 => tr("No episodes downloaded").to_string(),
            1 => tr!("1 episode · {size}", size = bytes_label(bytes)),
            count => tr!(
                "{count} episodes · {size}",
                count = count,
                size = bytes_label(bytes)
            ),
        };
        let limit_chip = |gigabytes: u32, label: &'static str| {
            let selected = feeds.episode_limit_gb == gigabytes;
            div()
                .id(("episode-limit", gigabytes as usize))
                .chosen(selected)
                .h(px(28.0))
                .px_3()
                .flex()
                .items_center()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(if selected {
                    palette.colors.accent
                } else {
                    palette.colors.border_soft
                }))
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .cursor_pointer()
                .child(style::text(label, TextRole::ButtonLabel, cx))
                .on_press(cx.listener(move |this, _, _, cx| this.set_episode_limit(gigabytes, cx)))
        };
        let remove_played = feeds.remove_played;
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(style::text("Podcast episodes", TextRole::EventTitle, cx))
                            .child(style::text(summary, TextRole::ReadingMeta, cx)),
                    )
                    .when(count > 0, |this| {
                        this.child(
                            button(
                                if self.remove_episodes_confirm {
                                    "Confirm remove"
                                } else {
                                    "Remove all"
                                },
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| this.remove_all_episodes(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(style::text("Keep at most", TextRole::ReadingMeta, cx)),
                    )
                    .child(limit_chip(1, "1 GB"))
                    .child(limit_chip(5, "5 GB"))
                    .child(limit_chip(20, "20 GB"))
                    .child(limit_chip(0, "No limit")),
            )
            .child(
                div()
                    .id("episodes-remove-played")
.aria_toggled(remove_played.into())
                    .flex()
                    .items_center()
                    .gap_4()
                    .cursor_pointer()
                    .on_toggle(cx.listener(move |this, _, _, cx| {
                        this.set_feeds(|feeds| feeds.remove_played = !remove_played, cx)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(style::text(
                                "Remove episodes after playing",
                                TextRole::ReadingMeta,
                                cx,
                            )),
                    )
                    .child(toggle(remove_played, palette)),
            )
            .child(style::text(
                "Over the limit, finished episodes go first, then the ones played longest ago. They live beside the cache, so Clear cache leaves them.",
                TextRole::ReadingMeta,
                cx,
            ))
            .into_any_element()
    }

    fn update_card(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::updates::{State, UpdateHub};
        let palette = style::palette(cx);
        let Some(updates) = UpdateHub::global(cx) else {
            return div().into_any_element();
        };
        let info = updates.read(cx);
        let message = match &info.state {
            State::Disabled => {
                tr("This build does not have automatic release checks configured.").into()
            }
            State::Checking => tr("Checking the signed release feed…").into(),
            State::Current => tr!(
                "Snail {version} · no newer verified release",
                version = env!("CARGO_PKG_VERSION")
            ),
            State::Available(release) => {
                tr!(
                    "Snail {version} is available",
                    version = release.manifest().version
                )
            }
            State::Downloading => tr("Downloading and verifying the installer…").into(),
            State::Ready(staged) => tr!(
                "Snail {version} is verified and will install when you quit.",
                version = staged.version
            ),
            State::Failed(error) => tr!(
                "Couldn’t check or prepare an update. {error}",
                error = error
            ),
        };
        let mut card = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Updates", TextRole::ListHeaderTitle, cx))
            .child(style::text(message, TextRole::ReadingMeta, cx));
        match &info.state {
            State::Available(release) => {
                let notes = release.manifest().notes.clone();
                let url = release.manifest().release_url.clone();
                let can_install = info.can_install(release);
                let hub = updates.clone();
                card = card
                    .when(!notes.is_empty(), |row| {
                        row.child(
                            div()
                                .id("update-release-notes")
                                .max_h(px(160.))
                                .overflow_y_scroll()
                                .child(style::text(notes, TextRole::ReadingMeta, cx)),
                        )
                    })
                    .when(!can_install, |row| {
                        row.child(style::text(
                            info.manual_update_help(),
                            TextRole::ReadingMeta,
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .when(can_install, |row| {
                                row.child(
                                    primary_button("Install on next quit", palette, cx).on_press(
                                        move |_, _, cx| hub.update(cx, |hub, cx| hub.stage(cx)),
                                    ),
                                )
                            })
                            .child(
                                button("Release page", palette, cx)
                                    .on_press(move |_, _, cx| cx.open_url(&url)),
                            ),
                    );
            }
            State::Ready(_) => {
                card = card.child(
                    div()
                        .flex()
                        .child(button("Cancel scheduled update", palette, cx).on_press(
                            move |_, _, cx| updates.update(cx, |hub, cx| hub.cancel(cx)),
                        )),
                );
            }
            State::Current | State::Failed(_) => {
                card = card.child(
                    div().flex().child(
                        button("Check for updates", palette, cx)
                            .on_press(move |_, _, cx| updates.update(cx, |hub, cx| hub.check(cx))),
                    ),
                );
            }
            _ => {}
        }
        card.into_any_element()
    }

    fn wipe_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut card = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Remove all data", TextRole::EventTitle, cx))
            .child(style::text(
                "Deletes everything Snail keeps on this computer: accounts and saved passwords, stored mail, calendars, reminders, feeds and settings. Mail, calendars and contacts on your servers are not touched.",
                TextRole::ReadingMeta,
                cx,
            ));
        let buttons = div().flex().gap_2();
        card = match &self.wipe {
            WipeStep::Closed => card.child(
                buttons.child(
                    labelled_button("wipe-open".into(), "Remove all data…", palette, cx).on_press(
                        cx.listener(|this, _, _, cx| {
                            this.wipe = WipeStep::Asking {
                                unsent: this.model.unsent(),
                            };
                            cx.notify();
                        }),
                    ),
                ),
            ),
            WipeStep::Asking { unsent } => card
                .child(style::text(
                    "This cannot be undone. Reminders, calendars and feeds that are only in Snail are lost, so export them first if you want them.",
                    TextRole::SettingsRowTitle,
                    cx,
                ))
                .when(*unsent > 0, |this| {
                    this.child(style::text(
                        trn!(*unsent, "{count} change has not reached your server yet and will be lost.", "{count} changes have not reached your server yet and will be lost."),
                        TextRole::SettingsRowTitle,
                        cx,
                    ))
                })
                .child(
                    buttons
                        .child(
                            labelled_button(
                                "wipe-confirm".into(),
                                "Delete everything and quit",
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| this.start_wipe(cx))),
                        )
                        .child(
                            labelled_button("wipe-cancel".into(), "Cancel", palette, cx).on_press(
                                cx.listener(|this, _, _, cx| {
                                    this.wipe = WipeStep::Closed;
                                    cx.notify();
                                }),
                            ),
                        ),
                ),
            WipeStep::Working => card.child(style::text(
                "Deleting saved passwords…",
                TextRole::SettingsRowTitle,
                cx,
            )),
            WipeStep::Left(left) => card
                .children(
                    left.iter()
                        .map(|line| style::text(line.clone(), TextRole::SettingsRowTitle, cx)),
                )
                .child(
                    buttons.child(
                        labelled_button("wipe-finish".into(), "Delete the rest and quit", palette, cx)
                            .on_press(cx.listener(|_, _, _, cx| crate::store_problem::wipe_and_quit(cx))),
                    ),
                ),
        };
        card.into_any_element()
    }

    fn start_wipe(&mut self, cx: &mut Context<Self>) {
        self.wipe = WipeStep::Working;
        cx.notify();
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { Some(model.forget_everything()) });
        cx.spawn(async move |this, cx| {
            let left = task.await.unwrap_or_else(|| {
                vec![
                    tr("Some saved passwords may be left in your keychain, under dev.snail.app.")
                        .into(),
                ]
            });
            this.update(cx, |this, cx| {
                if left.is_empty() {
                    crate::store_problem::wipe_and_quit(cx);
                } else {
                    this.wipe = WipeStep::Left(left);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn advanced_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let update_card = self.update_card(cx);
        let mut content = div().flex().flex_col().gap_4().child(
            div()
                .p_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(style::text(
                    tr!("{size} database · {cache} cache · {messages} messages · {events} events · {reminders} tasks", size = bytes_label(self.storage.database_bytes), cache = self.objects
                            .as_ref()
                            .map_or_else(|| "…".into(), |objects| bytes_label(objects.cache_bytes)), messages = self.storage.messages, events = self.storage.events, reminders = self.storage.tasks),
                    TextRole::EventTitle,
                    cx,
                ))
                .child(style::text(
                    self.storage.database_path.display().to_string(),
                    TextRole::SidebarCount,
                    cx,
                ))
                .child(style::text(
                    self.storage.cache_path.display().to_string(),
                    TextRole::SidebarCount,
                    cx,
                )),
        );
        content = content.child(update_card);
        content = content.child(
            div()
                .p_4()
                .flex()
                .flex_col()
                .gap_2()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(style::text(
                    "Encrypted-file secret fallback",
                    TextRole::EventTitle,
                    cx,
                ))
                .child(style::text(
                    "For Linux systems without Secret Service. This explicitly switches Snail to an Argon2id + XChaCha20-Poly1305 encrypted file; plaintext is never written. The passphrase stays only in memory, must be entered after every launch, and cannot be recovered.",
                    TextRole::ReadingMeta,
                    cx,
                ))
                .when(!self.fallback_unlocked, |this| {
                    this.child(reach::field(&self.fallback_passphrase)).child(
                        div().flex().justify_end().child(
                            primary_button(
                                if self.busy { "Unlocking…" } else { "Unlock or create" },
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, window, cx| {
                                this.unlock_secret_fallback(window, cx)
                            })),
                        ),
                    )
                })
                .when(self.fallback_unlocked, |this| {
                    this.child(style::text(
                        "Unlocked for this session",
                        TextRole::SidebarItemSelected,
                        cx,
                    ))
                }),
        );
        content = content.child(
            div()
                .p_4()
                .flex()
                .items_center()
                .gap_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text("Diagnostics", TextRole::EventTitle, cx))
                        .child(style::wrapping_text(
                            "For a bug report: the version, how many accounts and messages \
                             there are, the last crash if there was one, and the end of the log. \
                             Email addresses and links are taken out, server names are not. Read \
                             it before you paste it. Nothing is uploaded.",
                            TextRole::ReadingMeta,
                            cx,
                        ))
                        .child(style::text(
                            self.storage.log_path.display().to_string(),
                            TextRole::SidebarCount,
                            cx,
                        )),
                )
                .child(
                    primary_button(
                        if self.diagnostics_copied {
                            "Copied"
                        } else {
                            "Copy diagnostics"
                        },
                        palette,
                        cx,
                    )
                    .on_press(cx.listener(|this, _, _, cx| {
                        let text = this.model.diagnostics();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        this.diagnostics_copied = true;
                        cx.notify();
                    })),
                ),
        );
        content = content.child(
            div()
                .p_4()
                .flex()
                .items_center()
                .gap_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text(
                            "Export calendars and reminders",
                            TextRole::EventTitle,
                            cx,
                        ))
                        .child(style::text(
                            "Every calendar as an .ics file any calendar app can import, and \
                             reminders as JSON and CSV, in a new folder you choose.",
                            TextRole::ReadingMeta,
                            cx,
                        )),
                )
                .child(primary_button("Export…", palette, cx).on_press(
                    cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::ExportCalendars)),
                )),
        );
        content = content.child(self.episodes_card(cx));
        let mail_by_month = settings::mail_by_month(cx);
        content = content.child(
            div()
                .id("experimental-mail-by-month")
.aria_toggled(mail_by_month.into())
                .p_4()
                .flex()
                .items_center()
                .gap_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .cursor_pointer()
                .on_toggle(cx.listener(move |_this, _, _, cx| {
                    settings::set_mail_by_month(!mail_by_month, cx);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text(
                            "Browse mail by month (experimental)",
                            TextRole::EventTitle,
                            cx,
                        ))
                        .child(style::text(
                            "Adds a month picker to the mail list, so you can see one month's mail at a time.",
                            TextRole::ReadingMeta,
                            cx,
                        )),
                )
                .child(toggle(mail_by_month, palette)),
        );
        content = content
            .child(advanced_action(
                "Clear cache",
                "Remote images and other downloaded extras are fetched again when needed. Stored mail, drafts and feed articles stay.",
                if self.clear_confirm {
                    "Confirm clear"
                } else {
                    "Clear cache"
                },
                cx.listener(|this, _, _, cx| {
                    if !this.clear_confirm {
                        this.clear_confirm = true;
                        this.notice = Some(tr("Press Confirm clear to remove cached images and extras.").into());
                        cx.notify();
                    } else {
                        this.clear_confirm = false;
                        this.run_maintenance("Cache cleared", |model| model.clear_cache(), cx);
                    }
                }),
                palette,
                cx,
            ))
            .child(advanced_action(
                "Re-index search",
                "Rebuild the full-text index from locally stored message metadata.",
                "Re-index",
                cx.listener(|this, _, _, cx| {
                    this.run_maintenance("Search index rebuilt", |model| model.rebuild_search(), cx)
                }),
                palette,
                cx,
            ));
        for account in self.accounts.iter().cloned() {
            let id = account.id;
            content = content.child(advanced_action(
                "Force full resync",
                tr!(
                    "Discard cursors and rebuild {address} from its providers.",
                    address = account.address
                ),
                "Force resync",
                cx.listener(move |this, _, _, cx| {
                    this.run_maintenance(
                        "Full resync queued",
                        move |model| model.force_full_resync(id, chrono::Utc::now().timestamp()),
                        cx,
                    );
                    this.sync.update(cx, |hub, cx| hub.sync_now(cx));
                }),
                palette,
                cx,
            ));
        }
        content = content.child(self.wipe_card(cx));
        let log = self.storage.log_path.clone();
        content
            .child(advanced_action(
                "Open log",
                "Show Snail’s rotating diagnostic log in the default app.",
                "Open log",
                move |_, _, cx| cx.open_with_system(&log),
                palette,
                cx,
            ))
            .into_any_element()
    }
}

impl Render for SettingsWorkspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Not when the app starts: it reads every message's header, and the first frame would
        // wait for the store meanwhile.
        if !self.offline_measured {
            self.offline_measured = true;
            self.refresh_offline(true, cx);
        }
        let palette = style::palette(cx);
        let notice = self.notice.clone();
        let error = self.error.clone();
        div()
            .size_full()
            .flex()
            .bg(style::ground(palette, palette.colors.page_ground))
            .child(self.nav(cx))
            .child(
                style::content_panel(palette)
                    .relative()
                    .flex()
                    .flex_col()
                    .child(self.heading(cx))
                    .child(self.pane_body(cx))
                    .when_some(notice, |this, notice| {
                        this.child(
                            div()
                                .absolute()
                                .bottom(px(18.0))
                                .right(px(24.0))
                                .px_4()
                                .py_2()
                                .rounded(px(palette.radii.button))
                                .bg(style::color(palette.colors.ink))
                                .text_color(style::color(palette.colors.canvas))
                                .child(notice),
                        )
                    })
                    .when_some(error, |this, error| {
                        this.child(
                            div()
                                .absolute()
                                .bottom(px(18.0))
                                .right(px(24.0))
                                .max_w(px(520.0))
                                .px_4()
                                .py_2()
                                .rounded(px(palette.radii.button))
                                .bg(style::color(palette.colors.danger))
                                .text_color(rgb(0xffffff))
                                .child(error),
                        )
                    }),
            )
    }
}

fn button(label: &'static str, palette: &snail_ui::theme::Theme, cx: &App) -> Stateful<Div> {
    div()
        .id(label)
        .h(px(30.0))
        .px_3()
        .flex()
        .items_center()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .bg(style::color(palette.colors.card))
        .cursor_pointer()
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

fn primary_button(
    label: &'static str,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(label)
        .h(px(34.0))
        .px_4()
        .flex()
        .items_center()
        .rounded(px(palette.radii.button))
        .bg(style::color(palette.colors.accent_fill))
        .cursor_pointer()
        .child(style::text(label, TextRole::ButtonLabelFilled, cx))
}

fn toggle(on: bool, palette: &snail_ui::theme::Theme) -> Div {
    div()
        .w(px(28.0))
        .h(px(17.0))
        .p(px(2.0))
        .flex()
        .when(on, |this| this.justify_end())
        .rounded(px(9.0))
        .bg(style::color(if on {
            palette.colors.accent_fill
        } else {
            palette.colors.border_strong
        }))
        .child(
            div()
                .size(px(13.0))
                .rounded_full()
                .bg(style::color(palette.colors.card)),
        )
}

fn clickable_toggle(
    id: impl Into<ElementId>,
    on: bool,
    name: impl crate::style::Words,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    palette: &snail_ui::theme::Theme,
) -> Stateful<Div> {
    toggle(on, palette)
        .id(id)
        .cursor_pointer()
        .named(name)
        .aria_toggled(on.into())
        .on_press_as(Role::Switch, listener)
}

fn cycle_button(
    label: impl crate::style::Words,
    id: &'static str,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> Stateful<Div> {
    let label = label.words();
    div()
        .id(id)
        .h(px(30.0))
        .px_3()
        .flex()
        .items_center()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .cursor_pointer()
        .on_press(listener)
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

/// A titled group under the theme cards: a label, a line of help, then its controls.
fn appearance_section(
    title: &'static str,
    helper: &'static str,
    controls: AnyElement,
    cx: &App,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(style::text(title, TextRole::EventTitle, cx))
        .child(style::text(helper, TextRole::ReadingMeta, cx))
        .child(div().mt_2().child(controls))
        .into_any_element()
}

fn settings_row(
    title: &'static str,
    control: AnyElement,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> AnyElement {
    div()
        .min_h(px(52.0))
        .px_4()
        .flex()
        .items_center()
        .rounded(px(palette.radii.card))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .child(style::text(title, TextRole::EventTitle, cx))
        .child(div().flex_1())
        .child(control)
        .into_any_element()
}

fn advanced_action(
    title: &'static str,
    helper: impl style::Words,
    action: &'static str,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> AnyElement {
    div()
        .min_h(px(62.0))
        .px_4()
        .py_2()
        .gap_4()
        .flex()
        .items_center()
        .rounded(px(palette.radii.card))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(style::text(title, TextRole::EventTitle, cx))
                .child(style::wrapping_text(helper, TextRole::ReadingMeta, cx)),
        )
        .child(button(action, palette, cx).on_press(listener))
        .into_any_element()
}

fn account_status(status: &SyncStatus, last_sync: Option<i64>) -> (String, Hsla) {
    match status {
        SyncStatus::Syncing { .. } => (tr("syncing").into(), rgb(0xa16207).into()),
        SyncStatus::Offline(_) => (tr("offline").into(), rgb(0x8a837b).into()),
        SyncStatus::Retrying(_) => (tr("retrying").into(), rgb(0xa16207).into()),
        SyncStatus::NeedsSignIn { .. } => (tr("sign-in needed").into(), rgb(0xc2410c).into()),
        SyncStatus::Attention(_) | SyncStatus::NoClient => {
            (tr("needs attention").into(), rgb(0xc2410c).into())
        }
        _ => {
            let text = if last_sync.is_some() {
                tr("connected")
            } else {
                tr("ready")
            }
            .into();
            (text, rgb(0x0f766e).into())
        }
    }
}

fn relative_time(timestamp: i64) -> String {
    let elapsed = chrono::Utc::now().timestamp().saturating_sub(timestamp);
    if elapsed < 60 {
        tr("just now").into()
    } else if elapsed < 3600 {
        tr!("{count} min ago", count = elapsed / 60)
    } else {
        tr!("{count} hr ago", count = elapsed / 3600)
    }
}

fn collection_color(collection: &SettingsCollection, palette: &snail_ui::theme::Theme) -> Hsla {
    if collection.kind == CollectionKind::Mailbox {
        return style::color(palette.colors.muted);
    }
    collection
        .color
        .as_deref()
        .and_then(hex_color)
        .unwrap_or_else(|| style::color(palette.colors.accent))
}

fn hex_color(value: &str) -> Option<Hsla> {
    let value = value.trim().trim_start_matches('#');
    (value.len() >= 6)
        .then(|| u32::from_str_radix(&value[..6], 16).ok())
        .flatten()
        .map(|value| rgb(value).into())
}

fn interval_label(minutes: u32) -> String {
    match minutes {
        0 => tr("Manual").into(),
        60 => tr("Every hour").into(),
        value => tr!("Every {value} minutes", value = value),
    }
}

pub(crate) fn bytes_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        tr!(
            "{number} GB",
            number = words::decimal(bytes as f64 / (1024.0 * 1024.0 * 1024.0), 1)
        )
    } else if bytes >= 1024 * 1024 {
        tr!(
            "{number} MB",
            number = words::decimal(bytes as f64 / (1024.0 * 1024.0), 1)
        )
    } else if bytes >= 1024 {
        tr!(
            "{number} KB",
            number = words::decimal(bytes as f64 / 1024.0, 1)
        )
    } else {
        format!("{bytes} B")
    }
}

/// A button whose element id is its own, for buttons repeated per account.
/// Where *Remove all data* has got to (S3.6).
#[derive(Clone, Debug, PartialEq, Eq)]
enum WipeStep {
    Closed,
    /// Asking, with how much has not reached a server.
    Asking {
        unsent: i64,
    },
    Working,
    /// Secrets are gone but some of it needs the person. The folders go when they agree.
    Left(Vec<String>),
}

fn labelled_button(
    id: String,
    label: &'static str,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .h(px(30.0))
        .px_3()
        .flex()
        .items_center()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .bg(style::color(palette.colors.card))
        .cursor_pointer()
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

/// A question with its two answers, inside a card.
fn confirm_block(
    question: impl crate::style::Words,
    yes: Stateful<Div>,
    no: Stateful<Div>,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> AnyElement {
    div()
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .rounded(px(palette.radii.card))
        .bg(style::color(palette.colors.chrome))
        .child(style::text(question, TextRole::ReadingMeta, cx))
        .child(div().flex().gap_2().child(yes).child(no))
        .into_any_element()
}

/// Accounts whose mail can be kept offline in full (E20, E23.9).
fn has_offline_history(kind: &str) -> bool {
    matches!(kind, "gmail" | "icloud" | "imap" | "microsoft")
}

/// An IMAP account's folder walk (E23.9).
fn imap_history_text(policy: OfflineHistory, walked: u64, total: u64) -> String {
    match (policy.is_all(), walked) {
        (false, 0) => {
            tr("Snail keeps the last 30 days of this account’s mail on this computer.").into()
        }
        (false, _) => {
            tr("Keeping the last 30 days for new downloads; older mail downloaded earlier stays.")
                .into()
        }
        (true, walked) if walked >= total => {
            tr!(
                "All mail is on this computer, in all {total} synced folders.",
                total = total
            )
        }
        (true, walked) => tr!(
            "Downloading older mail, folder by folder: {walked} of {total} folders complete.",
            walked = walked,
            total = total
        ),
    }
}

/// What an account's offline history is doing, in words (E20.2).
fn history_status_text(policy: OfflineHistory, job: Option<&HistoryBackfill>) -> String {
    let progress = |job: &HistoryBackfill| {
        tr!(
            "{done} of {total}",
            done = count_label(job.processed),
            total = count_label(job.total())
        )
    };
    let Some(job) = job else {
        return if policy.is_all() {
            tr("All mail: the download starts after this account’s next sync.").into()
        } else {
            tr("Snail keeps the last 30 days of this account’s mail on this computer.").into()
        };
    };
    if !policy.is_all() {
        return match job.status {
            HistoryStatus::Complete => tr(
                "Keeping the last 30 days for new downloads; older mail downloaded earlier stays.",
            )
            .into(),
            _ => tr!(
                "Older-mail download stopped at {progress}. Choose All mail to continue.",
                progress = progress(job)
            ),
        };
    }
    let mut text = match job.status {
        HistoryStatus::Running if !job.listed => tr("Discovering messages…").into(),
        HistoryStatus::Running => tr!(
            "Downloading older mail: {progress}",
            progress = progress(job)
        ),
        HistoryStatus::Paused if job.pause_reason == Some(PauseReason::LowDisk) => tr!(
            "{reason}. Free some space, then Resume.",
            reason = job
                .last_error
                .as_deref()
                .unwrap_or(tr("Paused: low disk space"))
        ),
        HistoryStatus::Paused => tr!("Paused at {progress}.", progress = progress(job)),
        HistoryStatus::Complete => tr!(
            "All mail is on this computer: {count} messages checked, {downloaded} downloaded.",
            count = count_label(job.processed),
            downloaded = count_label(job.downloaded)
        ),
        HistoryStatus::Failed => tr!(
            "Stopped: {reason}. Retry to try again.",
            reason = job
                .last_error
                .as_deref()
                .unwrap_or(tr("Gmail refused the download"))
        ),
    };
    if job.status == HistoryStatus::Running
        && let Some(error) = &job.last_error
    {
        text.push_str(&tr!(
            " Retrying after: {error}",
            error = words::kept_error_text(error)
        ));
    }
    if job.downloaded > 0 && job.status != HistoryStatus::Complete {
        text.push_str(&tr!(
            " · {count} downloaded: {size}",
            count = count_label(job.downloaded),
            size = sizes_text(job.logical_bytes, job.physical_bytes)
        ));
    }
    text
}

/// "522.6 MB, 120.1 MB on disk (4.4×)": measured, never estimated (E20.10).
fn sizes_text(logical: u64, physical: u64) -> String {
    let ratio = StorageTotals {
        logical,
        physical,
        ..Default::default()
    }
    .ratio();
    match ratio {
        Some(ratio) => tr!(
            "{size}, {disk} on disk ({ratio}×)",
            size = bytes_label(logical),
            disk = bytes_label(physical),
            ratio = words::decimal(ratio, 1)
        ),
        None => bytes_label(logical),
    }
}

fn storage_text(storage: &StorageTotals) -> String {
    let mut text = tr!(
        "Stored originals: {count} messages, {size}",
        count = count_label(storage.objects),
        size = sizes_text(storage.logical, storage.physical)
    );
    if storage.legacy > 0 {
        text.push_str(&tr!(
            " · {count} not compressed yet",
            count = count_label(storage.legacy)
        ));
    }
    if storage.missing > 0 {
        text.push_str(&tr!(
            " · {count} fetched again when opened",
            count = count_label(storage.missing)
        ));
    }
    text
}

/// 312804 → "312,804".
pub(crate) fn count_label(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod offline_tests {
    use super::{
        HistoryBackfill, HistoryStatus, OfflineHistory, PauseReason, count_label,
        history_status_text, sizes_text,
    };

    #[test]
    fn counts_and_sizes_read_naturally() {
        assert_eq!(count_label(0), "0");
        assert_eq!(count_label(999), "999");
        assert_eq!(count_label(312_804), "312,804");
        assert_eq!(count_label(1_000_000), "1,000,000");
        assert_eq!(
            sizes_text(522_600_000, 119_600_000),
            "498.4 MB, 114.1 MB on disk (4.4×)"
        );
    }

    #[test]
    fn history_status_says_what_is_happening() {
        let recent = OfflineHistory::default();
        assert!(history_status_text(recent, None).contains("last 30 days"));
        assert!(history_status_text(OfflineHistory::All, None).contains("starts"));
        let mut job = HistoryBackfill::fresh("q", 0);
        assert_eq!(
            history_status_text(OfflineHistory::All, Some(&job)),
            "Discovering messages…"
        );
        job.listed = true;
        job.estimate = Some(312_804);
        job.processed = 84_210;
        job.downloaded = 80_000;
        job.logical_bytes = 4_000_000_000;
        job.physical_bytes = 1_000_000_000;
        let running = history_status_text(OfflineHistory::All, Some(&job));
        assert!(
            running.starts_with("Downloading older mail: 84,210 of 312,804"),
            "{running}"
        );
        assert!(running.contains("(4.0×)"), "{running}");
        job.status = HistoryStatus::Paused;
        job.pause_reason = Some(PauseReason::LowDisk);
        job.last_error = Some("Paused: only 900 MB free on this disk".into());
        assert!(history_status_text(OfflineHistory::All, Some(&job)).contains("Resume"));
        job.status = HistoryStatus::Failed;
        job.last_error = Some("Gmail 400".into());
        assert!(history_status_text(OfflineHistory::All, Some(&job)).contains("Retry"));
        job.status = HistoryStatus::Running;
        assert!(history_status_text(recent, Some(&job)).contains("stopped at 84,210"));
    }
}
