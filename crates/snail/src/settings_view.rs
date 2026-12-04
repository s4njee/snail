//! In-window Settings workspace (plan.md E14): a 236px navigation rail and card-and-row panes.

mod storage;

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_ui::commands::{ShortcutPlatform, bindings_label, commands};
use snail_ui::text::{Family, TextRole};

use crate::feeds_model::{FeedMute, FeedsModel, MuteAction};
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
    Signature,
    Pgp,
    Appearance,
    Feeds,
    Keyboard,
    Storage,
    Advanced,
}

impl Pane {
    const ALL: [Self; 9] = [
        Self::Accounts,
        Self::General,
        Self::Signature,
        Self::Pgp,
        Self::Appearance,
        Self::Feeds,
        Self::Keyboard,
        Self::Storage,
        Self::Advanced,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Accounts => "Accounts",
            Self::General => "General",
            Self::Signature => "Signature",
            Self::Pgp => "PGP",
            Self::Appearance => "Appearance",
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
            Self::Signature => "A separate signature for each sending identity.",
            Self::Pgp => "Keys, passphrases and defaults for OpenPGP mail.",
            Self::Appearance => "Choose how Snail follows the desktop appearance.",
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
    pgp: PgpSettings,
    selected_identity: Option<i64>,
    signature: Entity<TextareaState>,
    icloud_address: Entity<InputState>,
    icloud_password: Entity<InputState>,
    icloud_username: Entity<InputState>,
    fallback_passphrase: Entity<InputState>,
    fallback_unlocked: bool,
    feeds_model: FeedsModel,
    /// Muted phrases for every feed (R6.2), with the titles of the feeds that have their own.
    mutes: Vec<FeedMute>,
    feed_titles: Vec<(i64, String)>,
    mute_input: Entity<InputState>,
    /// Downloaded episodes and their bytes (R8.3), for Advanced.
    episode_usage: (usize, u64),
    remove_episodes_confirm: bool,
    add_provider: bool,
    add_icloud: bool,
    remove_confirm: Option<i64>,
    clear_confirm: bool,
    /// Each Gmail account's offline history (backlog E20.2), loaded off the UI thread.
    offline: HashMap<i64, OfflineSnapshot>,
    offline_loading: bool,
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
                .placeholder("Your signature")
                .default_value(
                    first_identity
                        .as_ref()
                        .map(|identity| identity.signature.clone())
                        .unwrap_or_default(),
                )
        });
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("name@icloud.com"));
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("xxxx-xxxx-xxxx-xxxx")
                .masked(true)
        });
        let username = cx
            .new(|cx| InputState::new(window, cx).placeholder("IMAP username (optional override)"));
        let fallback_passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Encrypted-file passphrase")
                .masked(true)
        });
        let fallback_unlocked = model.encrypted_secret_fallback_unlocked();
        let mute_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("A word or phrase")
                .clean_on_escape()
        });
        let subscriptions = vec![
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
                }
            }),
        ];
        let mut workspace = Self {
            storage: model.storage().unwrap_or_default(),
            general: settings::general(cx),
            pgp: settings::pgp(cx),
            model,
            sync,
            pane: Pane::Accounts,
            accounts,
            selected_identity: first_identity.map(|identity| identity.id),
            signature,
            icloud_address: address,
            icloud_password: password,
            icloud_username: username,
            fallback_passphrase,
            fallback_unlocked,
            feeds_model,
            mutes: Vec::new(),
            feed_titles: Vec::new(),
            mute_input,
            episode_usage: (0, 0),
            remove_episodes_confirm: false,
            add_provider: false,
            add_icloud: false,
            remove_confirm: None,
            clear_confirm: false,
            offline: HashMap::new(),
            offline_loading: false,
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
        };
        workspace.refresh_offline(true, cx);
        workspace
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
        let task = cx.background_executor().spawn(async move {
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
            .spawn(async move { model.object_snapshot() });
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
                Some("The older-mail download stopped. Mail already downloaded stays.".into());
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
        self.notice = Some("Downloading all mail in the background.".into());
        self.refresh_offline(false, cx);
        cx.notify();
    }

    /// Pause, or resume (which also retries a failed download and clears a low-disk pause).
    fn pause_history(&mut self, account_id: i64, paused: bool, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn(async move { model.set_history_paused(account_id, paused) });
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
                        this.error = Some(format!("Could not change the download: {error:#}"))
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
            .spawn(async move { model.remove_downloaded_history(account_id) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(removed) => {
                        this.notice = Some(format!(
                            "Removed {} older messages from this computer. Gmail still has them.",
                            count_label(removed.messages)
                        ));
                        this.reload();
                        this.refresh_offline(true, cx);
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not remove downloaded history: {error:#}"))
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
                    format!(
                        "All stored objects: {}, {}",
                        count_label(objects.totals.objects),
                        sizes_text(objects.totals.logical, objects.totals.physical)
                    ),
                    TextRole::ReadingMeta,
                    cx,
                ));
                let migration = &objects.migration;
                let line = if migration.complete && migration.rewritten > 0 {
                    Some(format!(
                        "Older objects compressed: {} rewritten, {} → {}{}",
                        count_label(migration.rewritten),
                        bytes_label(migration.bytes_before),
                        bytes_label(migration.bytes_after),
                        if migration.corrupt > 0 {
                            format!(", {} damaged and left as they were", migration.corrupt)
                        } else {
                            String::new()
                        }
                    ))
                } else if !migration.complete && objects.totals.legacy > 0 {
                    Some(format!(
                        "Compressing older objects in the background: {} done, {} to go",
                        count_label(migration.rewritten),
                        count_label(objects.totals.legacy)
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
                .px_3()
                .h(px(28.0))
                .flex()
                .items_center()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.choose_history(&account, all, cx)))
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
                        .on_click(cx.listener(move |this, _, _, cx| {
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_all_mail(&confirm, cx)
                        })),
                    labelled_button(format!("history-cancel-{account_id}"), "Cancel", palette, cx)
                        .on_click(cx.listener(|this, _, _, cx| {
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
                    format!(
                        "Delete {} messages older than 30 days from this computer? Gmail keeps \
                         them and nothing changes there. {}",
                        count_label(snapshot.older),
                        if policy.is_all() {
                            "This account goes back to keeping the last 30 days."
                        } else {
                            ""
                        }
                    ),
                    labelled_button(
                        format!("history-remove-yes-{account_id}"),
                        "Remove from this computer",
                        palette,
                        cx,
                    )
                    .text_color(style::color(palette.colors.danger))
                    .on_click(cx.listener(move |this, _, _, cx| this.remove_history(&remove, cx))),
                    labelled_button(
                        format!("history-remove-no-{account_id}"),
                        "Cancel",
                        palette,
                        cx,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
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
                        .on_click(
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
            Err(error) => self.error = Some(format!("Could not load accounts: {error:#}")),
        }
        if let Ok(storage) = self.model.storage() {
            self.storage = storage;
        }
    }

    fn save_general(&mut self, cx: &mut Context<Self>) {
        settings::set_general(self.general.clone(), cx);
        for account in self.accounts.iter() {
            let minutes = settings::account_sync_minutes(&account.address, cx);
            self.sync.update(cx, |hub, cx| {
                hub.set_account_cadence(account.id, minutes, cx)
            });
        }
        self.notice = Some("General settings saved".into());
        cx.notify();
    }

    fn save_pgp(&mut self, cx: &mut Context<Self>) {
        settings::set_pgp(self.pgp.clone(), cx);
        self.notice = Some("PGP defaults saved".into());
        cx.notify();
    }

    fn select_identity(
        &mut self,
        identity_id: i64,
        signature: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_identity = Some(identity_id);
        self.signature
            .update(cx, |state, cx| state.set_value(signature, window, cx));
        self.notice = None;
        self.error = None;
        cx.notify();
    }

    fn save_signature(&mut self, cx: &mut Context<Self>) {
        let Some(identity_id) = self.selected_identity else {
            return;
        };
        let signature = self.signature.read(cx).value().to_string();
        let address = self
            .accounts
            .iter()
            .flat_map(|account| account.identities.iter())
            .find(|identity| identity.id == identity_id)
            .map(|identity| identity.address.clone());
        match self.model.set_signature(identity_id, &signature) {
            Ok(()) => {
                if let Some(address) = address {
                    settings::set_signature(&address, signature, cx);
                }
                self.reload();
                self.notice = Some("Signature saved".into());
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not save signature: {error:#}")),
        }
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
            Err(error) => self.error = Some(format!("Could not update collection: {error:#}")),
        }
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
        let task = cx.background_executor().spawn(async move {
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
                            "iCloud connected. Choose mailboxes and calendars, then press Sync now."
                                .into(),
                        );
                    }
                    Err(error) => this.error = Some(format!("Could not connect iCloud: {error:#}")),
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
            .spawn(async move { model.unlock_encrypted_secret_fallback(&passphrase) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        this.fallback_unlocked = true;
                        this.fallback_passphrase
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        this.notice =
                            Some("Encrypted secret storage is unlocked for this session.".into());
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not unlock encrypted storage: {error:#}"))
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
            self.notice = Some(format!(
                "Press Remove again to revoke access and delete {} locally.",
                account.address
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
            .spawn(async move { model.remove_account(&account) });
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
                        this.notice = Some("Account removed and credentials wiped".into());
                    }
                    Err(error) => this.error = Some(format!("Could not remove account: {error:#}")),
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
        let task = cx.background_executor().spawn(async move { job(model) });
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
                        this.notice = Some(label.into());
                    }
                    Err(error) => this.error = Some(format!("{label} failed: {error:#}")),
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
            .border_color(style::color(palette.colors.border_soft))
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
                    .h(px(34.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .when(selected, |this| this.bg(style::color(palette.colors.card)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pane = pane;
                        this.notice = None;
                        this.error = None;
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
                format!("Snail {}", env!("CARGO_PKG_VERSION")),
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
            Pane::General => self.general_pane(cx),
            Pane::Signature => self.signature_pane(cx),
            Pane::Pgp => self.pgp_pane(cx),
            Pane::Appearance => self.appearance_pane(cx),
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
                        "gmail" | "google" => "Google".into(),
                        "icloud" => "iCloud".into(),
                        "caldav" => "Calendar server".into(),
                        _ => "Account".into(),
                    });
            let initial = match account.kind.as_str() {
                "icloud" => "iC",
                "caldav" => "Cal",
                _ => "G",
            };
            let status = self
                .sync
                .read(cx)
                .account_status(account.id)
                .cloned()
                .unwrap_or_else(|| self.sync.read(cx).status().clone());
            let (status_text, status_color) = account_status(&status, account.last_sync);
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
                        .on_click(cx.listener(move |this, _, _, cx| {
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
                                        format!("{} · {}", account.kind, account.address),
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
                            .child(button("Sync now", palette, cx).on_click(move |_, _, cx| {
                                sync.update(cx, |hub, cx| {
                                    hub.sync_account_now(sync_account_id, cx)
                                });
                            })),
                    )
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
                                    0 => "manual".into(),
                                    60 => "1 hour".into(),
                                    value => format!("{value} min"),
                                };
                                div()
                                    .id((
                                        "sync-cadence",
                                        ((account.id as u64) << 32) | minutes as u64,
                                    ))
                                    .px_3()
                                    .h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .cursor_pointer()
                                    .when(selected, |this| {
                                        this.bg(style::color(palette.colors.accent_tint))
                                    })
                                    .on_click(cx.listener(move |_this, _, _, cx| {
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
                                .on_click(cx.listener(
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
                .on_click(cx.listener(|this, _, _, cx| {
                    this.add_provider = !this.add_provider;
                    this.add_icloud = false;
                    cx.notify();
                }))
                .child(style::text(
                    "+  Add Google or iCloud",
                    TextRole::ButtonLabel,
                    cx,
                )),
        );
        if self.add_provider {
            content =
                content.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button("Google", palette, cx).on_click(
                            cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::AddGoogle)),
                        ))
                        .child(button("iCloud", palette, cx).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.add_icloud = true;
                                cx.notify();
                            },
                        )))
                        .child(
                            button("Other calendar server (CalDAV)", palette, cx).on_click(
                                cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::AddCalDav)),
                            ),
                        ),
                );
        }
        if self.add_icloud {
            content = content.child(self.icloud_form(cx));
        }
        content.into_any_element()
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
            .child(Input::new(&self.icloud_address))
            .child(Input::new(&self.icloud_password))
            .child(Input::new(&self.icloud_username))
            .child(style::text(
                "Usually Snail tries the full address, then its name part. Legacy @me.com, @mac.com, and custom-domain accounts can override the IMAP username here.",
                TextRole::SidebarCount,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .child(primary_button(if self.busy { "Connecting…" } else { "Connect iCloud" }, palette, cx).on_click(
                        cx.listener(|this, _, _, cx| this.connect_icloud(cx)),
                    )),
            )
            .into_any_element()
    }

    fn general_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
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
                    cx.listener(|this, _, _, cx| {
                        this.general.group_by_thread = !this.general.group_by_thread;
                        this.save_general(cx);
                    }),
                    palette,
                )
                .into_any_element(),
            ))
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
                        format!("{} seconds", self.general.undo_send_seconds),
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
            .into_any_element()
    }

    fn signature_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut identities = div().flex().flex_wrap().gap_2();
        for identity in self
            .accounts
            .iter()
            .flat_map(|account| account.identities.iter())
            .cloned()
        {
            let selected = self.selected_identity == Some(identity.id);
            let signature = identity.signature.clone();
            identities = identities.child(
                div()
                    .id(("signature-identity", identity.id as usize))
                    .h(px(32.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .cursor_pointer()
                    .when(selected, |this| {
                        this.bg(style::color(palette.colors.accent_tint))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_identity(identity.id, signature.clone(), window, cx)
                    }))
                    .child(style::text(identity.address, TextRole::ButtonLabel, cx)),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(identities)
            .child(
                div()
                    .h(px(180.0))
                    .rounded(px(palette.radii.card))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .child(
                        Textarea::new(&self.signature)
                            .size_full()
                            .font_family(style::family_name(Family::Serif, cx))
                            .text_size(px(15.0))
                            .line_height(px(25.5)),
                    ),
            )
            .child(
                div().flex().justify_end().child(
                    primary_button("Save signature", palette, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.save_signature(cx))),
                ),
            )
            .into_any_element()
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
                                .unwrap_or_else(|| "Unnamed key".into()),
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
                .child(button("Manage keys…", palette, cx).on_click(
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
        div()
            .flex()
            .flex_wrap()
            .gap_3()
            .children(ThemePref::ALL.map(|preference| {
                let label = preference.label();
                let selected = settings::pref(cx) == preference;
                div()
                    .id(("appearance", preference as usize))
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
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        settings::set(preference, cx);
                        cx.notify();
                    }))
                    .child(style::text(label, TextRole::EventTitle, cx))
                    .child(style::text(
                        if selected { "Selected" } else { "Choose" },
                        TextRole::ReadingMeta,
                        cx,
                    ))
            }))
            .into_any_element()
    }

    /// Development (`SNAIL_OPEN_FEEDS=settings`): open on the Feeds pane.
    pub fn dev_show_feeds(&mut self, cx: &mut Context<Self>) {
        self.pane = Pane::Feeds;
        self.load_feed_mutes(cx);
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

    /// Load what the Feeds pane lists: muted phrases and the feeds they belong to.
    fn load_feed_mutes(&mut self, cx: &mut Context<Self>) {
        let model = self.feeds_model.clone();
        let task = cx.background_executor().spawn(async move {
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
            .spawn(async move { model.episode_usage() });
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
        let task = cx.background_executor().spawn(async move {
            // The episode playing may be among them; the player keeps its open file.
            let removed = model.enforce_episode_limit(limit, &[]);
            (removed, model.episode_usage())
        });
        cx.spawn(async move |this, cx| {
            let (removed, usage) = task.await;
            this.update(cx, |this, cx| {
                this.episode_usage = usage;
                if removed > 0 {
                    this.notice = Some(format!(
                        "Removed {removed} episode{} to fit the new limit",
                        if removed == 1 { "" } else { "s" }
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
            self.notice = Some("Press Confirm remove to delete every downloaded episode.".into());
            cx.notify();
            return;
        }
        self.remove_episodes_confirm = false;
        let model = self.feeds_model.clone();
        let task = cx.background_executor().spawn(async move {
            let removed = model.remove_all_episode_downloads();
            (removed, model.episode_usage())
        });
        cx.spawn(async move |this, cx| {
            let (removed, usage) = task.await;
            this.update(cx, |this, cx| {
                this.episode_usage = usage;
                this.notice = Some(format!(
                    "Removed {removed} downloaded episode{}",
                    if removed == 1 { "" } else { "s" }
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
        let task = cx.background_executor().spawn(async move {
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
                                .unwrap_or("one feed");
                            text.push_str(&format!(" · {title}"));
                        }
                        if mute.action == MuteAction::MarkRead {
                            text.push_str(" · mark read");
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
                            .on_click(cx.listener(move |this, _, window, cx| {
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
                    .child(div().flex_1().child(Input::new(&self.mute_input)))
                    .child(button("Hide", palette, cx).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.change_feed_mute(Some(MuteAction::Hide), None, window, cx)
                        },
                    )))
                    .child(button("Mark read", palette, cx).on_click(cx.listener(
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
                .on_click(cx.listener(|this, _, _, cx| {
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
                .on_click(cx.listener(|this, _, _, cx| {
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
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_feeds(|feeds| feeds.load_images = !feeds.load_images, cx)
                })),
            )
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
                    .child(
                        div()
                            .ml_4()
                            .px_2()
                            .py_1()
                            .rounded(px(palette.radii.label))
                            .bg(style::color(palette.colors.sunken))
                            .child(style::text(
                                bindings_label(
                                    command,
                                    if cfg!(target_os = "macos") {
                                        ShortcutPlatform::Mac
                                    } else {
                                        ShortcutPlatform::Other
                                    },
                                ),
                                TextRole::EventTime,
                                cx,
                            )),
                    ),
            );
        }
        table.into_any_element()
    }

    /// Downloaded podcast episodes (R8.3): how much they take, the limit, and clean-up.
    fn episodes_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let feeds = settings::feeds(cx);
        let (count, bytes) = self.episode_usage;
        let summary = match count {
            0 => "No episodes downloaded".to_string(),
            1 => format!("1 episode · {}", bytes_label(bytes)),
            count => format!("{count} episodes · {}", bytes_label(bytes)),
        };
        let limit_chip = |gigabytes: u32, label: &'static str| {
            let selected = feeds.episode_limit_gb == gigabytes;
            div()
                .id(("episode-limit", gigabytes as usize))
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
                .on_click(cx.listener(move |this, _, _, cx| this.set_episode_limit(gigabytes, cx)))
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
                            .on_click(cx.listener(|this, _, _, cx| this.remove_all_episodes(cx))),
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
                    .flex()
                    .items_center()
                    .gap_4()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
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

    fn advanced_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut content = div().flex().flex_col().gap_4().child(
            div()
                .p_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(style::text(
                    format!(
                        "{} database · {} cache · {} messages · {} events · {} tasks",
                        bytes_label(self.storage.database_bytes),
                        self.objects
                            .as_ref()
                            .map_or_else(|| "…".into(), |objects| bytes_label(objects.cache_bytes)),
                        self.storage.messages,
                        self.storage.events,
                        self.storage.tasks,
                    ),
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
                    this.child(Input::new(&self.fallback_passphrase)).child(
                        div().flex().justify_end().child(
                            primary_button(
                                if self.busy { "Unlocking…" } else { "Unlock or create" },
                                palette,
                                cx,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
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
                .child(primary_button("Export…", palette, cx).on_click(
                    cx.listener(|_this, _, _, cx| cx.emit(SettingsEvent::ExportCalendars)),
                )),
        );
        content = content.child(self.episodes_card(cx));
        let mail_by_month = settings::mail_by_month(cx);
        content = content.child(
            div()
                .id("experimental-mail-by-month")
                .p_4()
                .flex()
                .items_center()
                .gap_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .cursor_pointer()
                .on_click(cx.listener(move |_this, _, _, cx| {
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
                        this.notice = Some("Press Confirm clear to remove cached images and extras.".into());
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
                &format!(
                    "Discard cursors and rebuild {} from its providers.",
                    account.address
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
        let palette = style::palette(cx);
        let notice = self.notice.clone();
        let error = self.error.clone();
        div()
            .size_full()
            .flex()
            .bg(style::color(palette.colors.page_ground))
            .child(self.nav(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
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
    id: &'static str,
    on: bool,
    listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    palette: &snail_ui::theme::Theme,
) -> Stateful<Div> {
    toggle(on, palette)
        .id(id)
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, listener)
}

fn cycle_button(
    label: impl Into<SharedString>,
    id: &'static str,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> Stateful<Div> {
    let label = label.into();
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
        .on_click(listener)
        .child(style::text(label, TextRole::ButtonLabel, cx))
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
    helper: &str,
    action: &'static str,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> AnyElement {
    div()
        .min_h(px(62.0))
        .px_4()
        .flex()
        .items_center()
        .rounded(px(palette.radii.card))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .child(
            div()
                .flex()
                .flex_col()
                .child(style::text(title, TextRole::EventTitle, cx))
                .child(style::text(helper.to_string(), TextRole::ReadingMeta, cx)),
        )
        .child(div().flex_1())
        .child(button(action, palette, cx).on_click(listener))
        .into_any_element()
}

fn account_status(status: &SyncStatus, last_sync: Option<i64>) -> (String, Hsla) {
    match status {
        SyncStatus::Syncing { .. } => ("syncing".into(), rgb(0xa16207).into()),
        SyncStatus::Offline(_) => ("offline".into(), rgb(0x8a837b).into()),
        SyncStatus::Retrying(_) => ("retrying".into(), rgb(0xa16207).into()),
        SyncStatus::Attention(_) | SyncStatus::NeedsSignIn { .. } | SyncStatus::NoClient => {
            ("needs attention".into(), rgb(0xc2410c).into())
        }
        _ => {
            let text = last_sync
                .map(|at| format!("synced {}", relative_time(at)))
                .unwrap_or_else(|| "ready".into());
            (text, rgb(0x0f766e).into())
        }
    }
}

fn relative_time(timestamp: i64) -> String {
    let elapsed = chrono::Utc::now().timestamp().saturating_sub(timestamp);
    if elapsed < 60 {
        "just now".into()
    } else if elapsed < 3600 {
        format!("{} min ago", elapsed / 60)
    } else {
        format!("{} hr ago", elapsed / 3600)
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
        0 => "Manual".into(),
        60 => "Every hour".into(),
        value => format!("Every {value} minutes"),
    }
}

pub(crate) fn bytes_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// A button whose element id is its own, for buttons repeated per account.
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
    question: impl Into<SharedString>,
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
        .child(style::text(question.into(), TextRole::ReadingMeta, cx))
        .child(div().flex().gap_2().child(yes).child(no))
        .into_any_element()
}

/// Accounts whose mail can be kept offline in full (E20, E23.9).
fn has_offline_history(kind: &str) -> bool {
    matches!(kind, "gmail" | "icloud")
}

/// An IMAP account's folder walk (E23.9).
fn imap_history_text(policy: OfflineHistory, walked: u64, total: u64) -> String {
    match (policy.is_all(), walked) {
        (false, 0) => {
            "Snail keeps the last 30 days of this account’s mail on this computer.".into()
        }
        (false, _) => {
            "Keeping the last 30 days for new downloads; older mail downloaded earlier stays."
                .into()
        }
        (true, walked) if walked >= total => {
            format!("All mail is on this computer, in all {total} synced folders.")
        }
        (true, walked) => format!(
            "Downloading older mail, folder by folder: {walked} of {total} folders complete."
        ),
    }
}

/// What an account's offline history is doing, in words (E20.2).
fn history_status_text(policy: OfflineHistory, job: Option<&HistoryBackfill>) -> String {
    let progress = |job: &HistoryBackfill| {
        format!(
            "{} of {}",
            count_label(job.processed),
            count_label(job.total())
        )
    };
    let Some(job) = job else {
        return if policy.is_all() {
            "All mail: the download starts after this account’s next sync.".into()
        } else {
            "Snail keeps the last 30 days of this account’s mail on this computer.".into()
        };
    };
    if !policy.is_all() {
        return match job.status {
            HistoryStatus::Complete => {
                "Keeping the last 30 days for new downloads; older mail downloaded earlier stays."
                    .into()
            }
            _ => format!(
                "Older-mail download stopped at {}. Choose All mail to continue.",
                progress(job)
            ),
        };
    }
    let mut text = match job.status {
        HistoryStatus::Running if !job.listed => "Discovering messages…".into(),
        HistoryStatus::Running => format!("Downloading older mail: {}", progress(job)),
        HistoryStatus::Paused if job.pause_reason == Some(PauseReason::LowDisk) => format!(
            "{}. Free some space, then Resume.",
            job.last_error
                .as_deref()
                .unwrap_or("Paused: low disk space")
        ),
        HistoryStatus::Paused => format!("Paused at {}.", progress(job)),
        HistoryStatus::Complete => format!(
            "All mail is on this computer: {} messages checked, {} downloaded.",
            count_label(job.processed),
            count_label(job.downloaded)
        ),
        HistoryStatus::Failed => format!(
            "Stopped: {}. Retry to try again.",
            job.last_error
                .as_deref()
                .unwrap_or("Gmail refused the download")
        ),
    };
    if job.status == HistoryStatus::Running
        && let Some(error) = &job.last_error
    {
        text.push_str(&format!(" Retrying after: {error}"));
    }
    if job.downloaded > 0 && job.status != HistoryStatus::Complete {
        text.push_str(&format!(
            " · {} downloaded: {}",
            count_label(job.downloaded),
            sizes_text(job.logical_bytes, job.physical_bytes)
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
        Some(ratio) => format!(
            "{}, {} on disk ({ratio:.1}×)",
            bytes_label(logical),
            bytes_label(physical)
        ),
        None => bytes_label(logical),
    }
}

fn storage_text(storage: &StorageTotals) -> String {
    let mut text = format!(
        "Stored originals: {} messages, {}",
        count_label(storage.objects),
        sizes_text(storage.logical, storage.physical)
    );
    if storage.legacy > 0 {
        text.push_str(&format!(
            " · {} not compressed yet",
            count_label(storage.legacy)
        ));
    }
    if storage.missing > 0 {
        text.push_str(&format!(
            " · {} fetched again when opened",
            count_label(storage.missing)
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
