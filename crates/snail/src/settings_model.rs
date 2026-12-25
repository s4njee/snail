//! Background-capable model for Settings. Views never reach SQLite, the keychain, or disk paths
//! directly; every destructive or potentially blocking operation comes through this boundary.

use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};

use snail_core::archive::pack::PackCodec;
use snail_core::contacts::Contact;
use snail_core::filters::MailFilter;
use snail_core::paths::Paths;
use snail_core::store::{
    ArchiveStatus, DamagedMessage, ExportFilter, ExportReport, HistoryBackfill, ObjectMigration,
    OfflineHistory, RemovedHistory, StorageTotals, Store, VerifyReport, YearStorage,
};
use snail_services::auth::AccountStore;
pub use snail_services::managesieve::{Sent as FiltersSent, State as ServerFilters};
use snail_services::secrets::KeyringStore;
use snail_services::sync::RepairReport;
use snail_services::thunderbird::{self, Profile};

use crate::mail_model::{BookContact, ContactAccess, ContactImport, ContactSyncState, MailModel};

/// What importing Thunderbird's filters did.
#[derive(Debug, Default)]
pub struct ThunderbirdFilters {
    pub added: usize,
    pub known: usize,
    /// A filter's name and why it could not come along.
    pub skipped: Vec<(String, String)>,
}

#[derive(Clone)]
pub struct SettingsModel {
    store: Arc<Store>,
    accounts: Arc<AccountStore>,
    paths: Paths,
    mail: MailModel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsCollection {
    pub id: i64,
    pub kind: CollectionKind,
    pub name: String,
    pub color: Option<String>,
    pub enabled: bool,
    pub mail_notifications: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionKind {
    Mailbox,
    Calendar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsIdentity {
    pub id: i64,
    pub address: String,
    pub display_name: Option<String>,
    pub signature: String,
    pub reply_to: Option<String>,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsAccount {
    pub id: i64,
    pub kind: String,
    pub address: String,
    pub display_name: Option<String>,
    pub last_sync: Option<i64>,
    pub collections: Vec<SettingsCollection>,
    pub identities: Vec<SettingsIdentity>,
    pub contacts: ContactSyncState,
    pub mail_notifications: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageSnapshot {
    pub database_bytes: u64,
    pub messages: i64,
    pub events: i64,
    pub tasks: i64,
    pub database_path: PathBuf,
    pub cache_path: PathBuf,
    pub log_path: PathBuf,
}

/// One Gmail account's offline history, for its Settings card (backlog E20.2, E20.10).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OfflineSnapshot {
    /// The historical download, if one was ever started.
    pub job: Option<HistoryBackfill>,
    /// This account's stored originals, measured; `None` until measured.
    pub storage: Option<StorageTotals>,
    /// Local messages older than the recent window: what Remove downloaded history would delete.
    pub older: u64,
    /// IMAP accounts: enabled folders whose complete history is stored, and all enabled folders
    /// (E23.9).
    pub imap_folders: Option<(u64, u64)>,
}

/// Every stored object, and the compression of pre-E20 objects (Settings → Advanced).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ObjectSnapshot {
    pub totals: StorageTotals,
    pub migration: ObjectMigration,
    /// Everything under the cache directory except downloaded episodes, which have their own
    /// line (R8.3). Walked off the UI thread: with complete history it is hundreds of thousands
    /// of files.
    pub cache_bytes: u64,
}

/// Settings → Storage (backlog E23.8, E23.12): the archive, measured off the UI thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ArchiveSnapshot {
    pub status: ArchiveStatus,
    /// Each mail account's stored mail by year, newest first.
    pub accounts: Vec<(String, Vec<YearStorage>)>,
    /// Packs written at a level other than the current setting, and their original bytes: what
    /// Recompress would rewrite.
    pub other_level: (u64, u64),
    /// The SQLite file, and inside it the messages table and the search index, when SQLite can
    /// say (`dbstat`).
    pub database_bytes: u64,
    pub database_parts: Option<(u64, u64)>,
    /// Feed articles kept, and the original and on-disk bytes of their text (R11.5).
    pub feeds: (u64, u64, u64),
}

impl SettingsModel {
    pub fn new(store: Arc<Store>, paths: Paths, mail: MailModel) -> Self {
        Self {
            accounts: Arc::new(AccountStore::new(
                store.clone(),
                Arc::new(KeyringStore::new()),
            )),
            store,
            paths,
            mail,
        }
    }

    pub fn system_search_folder(&self) -> Result<Option<PathBuf>> {
        snail_services::system_search::folder(&self.store)
    }

    pub fn enable_system_search(&self, directory: &Path) -> Result<(Option<PathBuf>, usize)> {
        let count = snail_services::system_search::enable(&self.store, directory)?;
        Ok((self.system_search_folder()?, count))
    }

    pub fn disable_system_search(&self) -> Result<()> {
        snail_services::system_search::disable(&self.store)
    }

    pub fn refresh_system_search(&self) -> Result<Option<usize>> {
        snail_services::system_search::refresh(&self.store)
    }

    pub fn accounts(&self) -> Result<Vec<SettingsAccount>> {
        let mailboxes = self.store.mailboxes()?;
        self.store
            .accounts()?
            .into_iter()
            .filter(|account| account.kind != "local")
            .map(|account| {
                let mut collections = Vec::new();
                let mail_notifications =
                    snail_core::store::notification_account_kind(&account.kind)
                        .then(|| self.store.account_notifications(account.id))
                        .transpose()?;
                for mailbox in mailboxes
                    .iter()
                    .filter(|mailbox| mailbox.account_id == account.id)
                    .filter(|mailbox| {
                        snail_services::mailboxes::synced(&account.kind, &mailbox.kind)
                    })
                {
                    collections.push(SettingsCollection {
                        id: mailbox.id,
                        kind: CollectionKind::Mailbox,
                        name: words::mailbox(&mailbox.name),
                        color: None,
                        enabled: self.store.mailbox_sync_enabled(mailbox.id)?,
                        mail_notifications: (mail_notifications.is_some()
                            && snail_core::store::notification_mailbox_kind(&mailbox.kind))
                        .then(|| self.store.mailbox_notifications(mailbox.id))
                        .transpose()?,
                    });
                }
                for calendar in self.store.calendars_for_account(account.id)? {
                    collections.push(SettingsCollection {
                        id: calendar.id,
                        kind: CollectionKind::Calendar,
                        name: calendar
                            .info
                            .name
                            .clone()
                            .unwrap_or_else(|| tr("Calendar").into()),
                        color: calendar.info.color.clone(),
                        enabled: calendar.visible,
                        mail_notifications: None,
                    });
                }
                let mut identity_rows = self.store.identities(account.id)?;
                if identity_rows.is_empty() {
                    self.store
                        .insert_identity(&snail_core::store::NewIdentity {
                            account_id: account.id,
                            address: account.address.clone(),
                            display_name: account.display_name.clone(),
                            signature: None,
                            is_default: true,
                            reply_to: None,
                        })?;
                    identity_rows = self.store.identities(account.id)?;
                }
                let identities = identity_rows
                    .into_iter()
                    .map(|identity| SettingsIdentity {
                        id: identity.id,
                        address: identity.address,
                        display_name: identity.display_name,
                        signature: identity.signature.unwrap_or_default(),
                        reply_to: identity.reply_to,
                        is_default: identity.is_default,
                    })
                    .collect();
                let last_sync = self.store.with_db(|conn| {
                    Ok(conn.query_row(
                        "SELECT max(last_sync) FROM sync_state WHERE account_id = ?1",
                        [account.id],
                        |row| row.get::<_, Option<i64>>(0),
                    )?)
                })?;
                Ok(SettingsAccount {
                    id: account.id,
                    kind: account.kind,
                    address: account.address,
                    display_name: account.display_name,
                    last_sync,
                    collections,
                    identities,
                    contacts: self.store.contact_sync_state(account.id)?,
                    mail_notifications,
                })
            })
            .collect()
    }

    pub fn refresh_contacts(
        &self,
        id: i64,
        access: Option<ContactAccess>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        let row = self
            .store
            .accounts()?
            .into_iter()
            .find(|row| row.id == id)
            .context("That mail account is no longer connected.")?;
        if let Some(access) = access {
            snail_services::contacts::grant_google_contacts(&self.accounts, &row, access, cancel)?;
        }
        snail_services::contacts::sync_account(
            &self.accounts,
            &row,
            chrono::Utc::now().timestamp(),
            true,
        )
        .map(|_| ())
    }

    pub fn address_book(&self, query: &str, limit: u32) -> Result<(Vec<BookContact>, usize)> {
        self.store.address_book(query, limit)
    }

    pub fn save_contact(&self, contact: Contact) -> Result<()> {
        self.store
            .save_local_contact(contact, chrono::Utc::now().timestamp())
            .map(|_| ())
    }

    pub fn delete_contact(&self, id: &str) -> Result<()> {
        self.store.delete_local_contact(id)
    }

    /// Import exported address books. Every file is read before anything is kept.
    pub fn import_contacts(&self, paths: &[std::path::PathBuf]) -> Result<ContactImport> {
        let mut people = Vec::new();
        for path in paths {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let read = || {
                snail_core::contacts::parse_address_book(&snail_core::contacts::read_file(path)?)
            };
            people.extend(read().with_context(|| tr!("Could not import {name}", name = name))?);
        }
        self.store
            .import_local_contacts(people, chrono::Utc::now().timestamp())
    }

    /// The Thunderbird profile in `folder`, or the one Thunderbird itself opens.
    pub fn thunderbird_profile(&self, folder: Option<PathBuf>) -> Result<Option<Profile>> {
        folder
            .or_else(thunderbird::default_profile)
            .map(|folder| thunderbird::read(&folder))
            .transpose()
    }

    /// The mail account with this address.
    pub fn account_with_address(&self, address: &str) -> Option<i64> {
        self.mail_accounts()
            .into_iter()
            .find(|account| account.address.eq_ignore_ascii_case(address))
            .map(|account| account.id)
    }

    pub fn import_identities(&self, account: i64, from: &[thunderbird::Identity]) -> Result<usize> {
        thunderbird::import_identities(&self.store, account, from)
    }

    pub fn import_mail(
        &self,
        sources: &[snail_services::mail_import::Source],
        cancel: &std::sync::atomic::AtomicBool,
        progress: &mut dyn FnMut(&str, usize),
    ) -> Result<snail_services::mail_import::Report> {
        let now = chrono::Utc::now().timestamp();
        snail_services::mail_import::import(&self.store, sources, now, cancel, progress)
    }

    pub fn local_trash_count(&self) -> usize {
        self.store.local_trash_count().unwrap_or(0)
    }

    pub fn empty_local_trash(&self) -> Result<usize> {
        self.store.empty_local_trash()
    }

    pub fn import_thunderbird_contacts(&self, profile: &Path) -> Result<ContactImport> {
        self.store.import_local_contacts(
            thunderbird::contacts(profile)?,
            chrono::Utc::now().timestamp(),
        )
    }

    /// Add an account's Thunderbird filters after the ones here, leaving out any already here.
    pub fn import_filters(
        &self,
        account: i64,
        from: &thunderbird::Account,
    ) -> Result<ThunderbirdFilters> {
        let folders: Vec<_> = self
            .folders()?
            .into_iter()
            .filter(|folder| folder.account_id == account)
            .collect();
        let rules = thunderbird::filters(from, account, &folders, &mut |keyword| {
            self.store.ensure_tag(account, keyword)
        })?;
        let same = |filter: &MailFilter| MailFilter {
            id: 0,
            enabled: true,
            gmail_filter: None,
            ..filter.clone()
        };
        let mut known: Vec<MailFilter> = self.filters()?.iter().map(same).collect();
        let mut done = ThunderbirdFilters::default();
        for rule in rules {
            let filters = match rule.result {
                Ok(filters) => filters,
                Err(why) => {
                    done.skipped.push((rule.name, why));
                    continue;
                }
            };
            for filter in filters {
                if known.contains(&same(&filter)) {
                    done.known += 1;
                    continue;
                }
                self.save_filter(&filter)?;
                known.push(same(&filter));
                done.added += 1;
            }
        }
        Ok(done)
    }

    pub fn contact_states(&self) -> Result<Vec<(i64, ContactSyncState)>> {
        self.store
            .accounts()?
            .into_iter()
            .filter(|row| snail_services::contacts::has_contacts(&row.kind))
            .map(|row| {
                self.store
                    .contact_sync_state(row.id)
                    .map(|state| (row.id, state))
            })
            .collect()
    }

    pub fn set_mail_notifications(
        &self,
        account: i64,
        mailbox: Option<i64>,
        enabled: bool,
    ) -> Result<()> {
        match mailbox {
            Some(mailbox) => self
                .store
                .set_mailbox_notifications(account, mailbox, enabled),
            None => self.store.set_account_notifications(account, enabled),
        }
    }

    pub fn set_collection_enabled(
        &self,
        collection: &SettingsCollection,
        enabled: bool,
    ) -> Result<()> {
        match collection.kind {
            CollectionKind::Mailbox => self.store.set_mailbox_sync_enabled(collection.id, enabled),
            CollectionKind::Calendar => self.store.set_calendar_visible(collection.id, enabled),
        }
    }

    pub fn set_signature(&self, identity_id: i64, signature: &str) -> Result<()> {
        self.store.set_identity_signature(identity_id, signature)
    }

    pub fn add_identity(&self, account: i64, address: &str) -> Result<i64> {
        let (id, new) = self.store.add_identity(account, address, None, None)?;
        anyhow::ensure!(new, "That address is already here.");
        Ok(id)
    }

    pub fn update_identity(&self, id: i64, name: &str, reply_to: &str) -> Result<()> {
        self.store.update_identity(id, Some(name), Some(reply_to))
    }

    pub fn set_default_identity(&self, id: i64) -> Result<()> {
        self.store.set_default_identity(id)
    }

    pub fn delete_identity(&self, id: i64) -> Result<()> {
        self.store.delete_identity(id)
    }

    /// The accounts that can have mail filters.
    pub fn mail_accounts(&self) -> Vec<crate::mail_model::AccountRow> {
        self.mail.senders()
    }

    /// The tags a filter can put on mail in this account.
    pub fn tags(&self, account: i64) -> Vec<snail_core::store::Tag> {
        self.store.tags(account).unwrap_or_default()
    }

    /// A tag's id, made now if no message had the tag yet.
    pub fn tag_id(&self, tag: &snail_core::store::Tag) -> Result<i64> {
        if tag.id != 0 {
            return Ok(tag.id);
        }
        self.store.ensure_tag(tag.account_id, &tag.key)
    }

    pub fn folders(&self) -> Result<Vec<crate::mail_model::MailboxRow>> {
        self.store.mailboxes()
    }

    pub fn filters(&self) -> Result<Vec<MailFilter>> {
        self.store.mail_filters()
    }

    pub fn save_filter(&self, filter: &MailFilter) -> Result<i64> {
        self.store
            .save_mail_filter(filter, chrono::Utc::now().timestamp())
    }

    pub fn set_filter_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.store.set_mail_filter_enabled(id, enabled)
    }

    pub fn delete_filter(&self, id: i64) -> Result<()> {
        self.store.delete_mail_filter(id)
    }

    pub fn raise_filter(&self, id: i64) -> Result<()> {
        self.store.raise_mail_filter(id)
    }

    /// Run an account's filters over one of its folders. Can take a while on a large one.
    pub fn filter_folder(&self, mailbox: i64) -> Result<(usize, Vec<i64>)> {
        self.store
            .filter_folder(mailbox, chrono::Utc::now().timestamp())
    }

    pub fn undo_filters(&self, operations: &[i64]) -> Result<()> {
        self.mail.undo_ops(operations)
    }

    /// Whether an account's filters are on its mail server too (S7.10).
    pub fn server_filters(&self, account: i64) -> ServerFilters {
        snail_services::managesieve::state(&self.store, account)
    }

    pub fn send_filters(&self, account: i64, replace: bool) -> Result<FiltersSent> {
        snail_services::managesieve::send(&self.store, &self.accounts, account, replace)
    }

    pub fn take_filters_off_server(&self, account: i64) -> Result<()> {
        snail_services::managesieve::remove(&self.store, &self.accounts, account)
    }

    pub fn edit_gmail_rule(
        &self,
        filter: i64,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        snail_services::hygiene::edit_gmail_rule(&self.store, &self.accounts, filter, cancel)
    }

    pub fn pgp_keys(&self) -> Vec<snail_core::pgp::KeySummary> {
        self.mail.pgp_keys()
    }

    pub fn storage(&self) -> Result<StorageSnapshot> {
        let stats = self.store.stats()?;
        Ok(StorageSnapshot {
            database_bytes: std::fs::metadata(self.paths.store_db())
                .map(|metadata| metadata.len())
                .unwrap_or(0),
            messages: stats.messages,
            events: stats.events,
            tasks: stats.tasks,
            database_path: self.paths.store_db(),
            cache_path: self.paths.cache.clone(),
            log_path: self.paths.log_file(),
        })
    }

    /// The text of *Copy diagnostics* (S3.2): counts and sizes, never names, then the latest
    /// crash report and the end of the log, with addresses and links taken out.
    pub fn diagnostics(&self) -> String {
        let mut facts = vec![tr!(
            "Database schema {what} of {latest_version}",
            what = self
                .store
                .schema_version()
                .map_or_else(|_| "unreadable".into(), |version| version.to_string()),
            latest_version = snail_core::store::schema::latest_version()
        )];
        match self.store.accounts() {
            Ok(accounts) => {
                let mut kinds = std::collections::BTreeMap::<String, usize>::new();
                for account in accounts {
                    *kinds.entry(account.kind).or_default() += 1;
                }
                let kinds: Vec<_> = kinds
                    .iter()
                    .map(|(kind, count)| format!("{count} {kind}"))
                    .collect();
                facts.push(tr!(
                    "Accounts: {what}",
                    what = if kinds.is_empty() {
                        "none".into()
                    } else {
                        kinds.join(", ")
                    }
                ));
            }
            Err(error) => facts.push(tr!(
                "Accounts could not be read: {error}",
                error = words::error_text(&error)
            )),
        }
        match self.storage() {
            Ok(storage) => facts.push(tr!(
                "{messages} messages, {events} events, {tasks} tasks, database {database_bytes} MB",
                messages = storage.messages,
                events = storage.events,
                tasks = storage.tasks,
                database_bytes = storage.database_bytes / (1024 * 1024)
            )),
            Err(error) => facts.push(tr!(
                "Storage could not be read: {error}",
                error = words::error_text(&error)
            )),
        }
        snail_core::diagnostics::report(&self.paths, env!("CARGO_PKG_VERSION"), &facts)
    }

    /// Mail and changes that only exist here because they have not reached a server yet.
    pub fn unsent(&self) -> i64 {
        self.store
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM pending_op WHERE state IN ('pending', 'failed')",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap_or(0)
    }

    /// The part of *Remove all data* that needs the running app: saved passwords and the files
    /// written for the system's own search. The folders go after Snail quits (S3.6).
    pub fn forget_everything(&self) -> Vec<String> {
        let keys: Vec<String> = self
            .pgp_keys()
            .into_iter()
            .map(|key| key.fingerprint)
            .collect();
        let mut left = self.accounts.forget_everything(&keys);
        if let Err(error) = self.disable_system_search() {
            left.push(tr!(
                "The system search files could not be deleted: {error}",
                error = words::error_text(&error)
            ));
        }
        left
    }

    /// Clear cache (E20.8): remote images and other objects nothing refers to. Stored mail,
    /// drafts, queued sends and feed articles stay.
    pub fn clear_cache(&self) -> Result<()> {
        let sweep = self.store.clear_cache()?;
        log::info!(
            "cache cleared: {} objects ({} bytes) removed, {} kept",
            sweep.removed,
            sweep.removed_bytes,
            sweep.kept
        );
        Ok(())
    }

    /// An account's offline history (Gmail's download, or an IMAP account's folder walk).
    /// `storage` measures every stored original's header, so it is asked for only when the card
    /// is first shown and after big changes.
    pub fn offline_snapshot(
        &self,
        account_id: i64,
        imap: bool,
        storage: bool,
    ) -> Result<OfflineSnapshot> {
        Ok(OfflineSnapshot {
            job: self.store.history_backfill(account_id)?,
            storage: if storage {
                Some(self.store.account_storage(account_id)?)
            } else {
                None
            },
            older: self
                .store
                .history_before_count(account_id, recent_cutoff(chrono::Utc::now().timestamp()))?,
            imap_folders: if imap {
                Some(self.store.imap_history_progress(account_id)?)
            } else {
                None
            },
        })
    }

    pub fn object_snapshot(&self) -> Result<ObjectSnapshot> {
        Ok(ObjectSnapshot {
            totals: self.store.object_storage()?,
            migration: self.store.object_migration()?,
            cache_bytes: directory_size(&self.paths.cache)
                .unwrap_or(0)
                .saturating_sub(directory_size(&self.paths.cache.join("episodes")).unwrap_or(0)),
        })
    }

    pub fn archive_snapshot(&self, codec: PackCodec) -> Result<ArchiveSnapshot> {
        let now = chrono::Utc::now().timestamp();
        let mut accounts = Vec::new();
        for account in self.store.accounts()? {
            if matches!(
                account.kind.as_str(),
                "gmail" | "icloud" | "imap" | "microsoft"
            ) {
                accounts.push((
                    account.address.clone(),
                    self.store.storage_by_year(account.id)?,
                ));
            }
        }
        let database_bytes = ["", "-wal"]
            .iter()
            .map(|suffix| {
                let mut path = self.paths.store_db().into_os_string();
                path.push(suffix);
                std::fs::metadata(path).map_or(0, |metadata| metadata.len())
            })
            .sum();
        let (articles, text) = self.store.feed_storage()?;
        Ok(ArchiveSnapshot {
            feeds: (articles, text.logical, text.physical),
            status: self.store.archive_status(now)?,
            accounts,
            other_level: self.store.packs_not_at(codec)?,
            database_bytes,
            database_parts: self.store.database_breakdown()?,
        })
    }

    /// Recompress (E23.8): rewrite every pack at `level`, one month at a time, in the background
    /// archive job.
    pub fn start_recompress(&self, codec: PackCodec) -> Result<()> {
        self.store.start_recompress(codec)
    }

    pub fn set_recompress_paused(&self, paused: bool) -> Result<()> {
        self.store.set_recompress_paused(paused)
    }

    /// Verify archive (E23.10): every pack and loose object, decompressed and hashed.
    pub fn verify_archive(&self) -> Result<VerifyReport> {
        self.store
            .verify_archive(chrono::Utc::now().timestamp(), &mut |_, _| {})
    }

    /// Fetch damaged messages again from their provider and rewrite their packs (E23.10).
    pub fn repair_archive(&self, damaged: &[DamagedMessage]) -> Result<RepairReport> {
        crate::archive_cli::repair_damaged(&self.store, &self.accounts, damaged)
    }

    /// Export mail as one mbox file (E23.11).
    pub fn export_mbox(&self, account_id: Option<i64>, path: &Path) -> Result<ExportReport> {
        self.store.export_mbox(
            &ExportFilter {
                account_id,
                ..Default::default()
            },
            path,
        )
    }

    /// How new stored mail is compressed (E20.5, E23.1, E24.3): the zstd level of loose objects
    /// and the codec of new packs. Existing objects and packs keep theirs until Recompress.
    pub fn set_storage_codec(&self, codec: crate::settings::StorageCodec) {
        self.store.cache().set_level(codec.loose_level());
        self.store.cache().set_pack_codec(codec.pack_codec());
    }

    pub fn set_history_paused(&self, account_id: i64, paused: bool) -> Result<()> {
        self.store
            .set_history_paused(account_id, paused, chrono::Utc::now().timestamp())
    }

    /// Remove downloaded history (E20.8): local messages older than the recent window and the
    /// objects only they used. Gmail is not touched. The caller switches the account back to
    /// the recent window first, or the download would bring them back.
    pub fn remove_downloaded_history(&self, account_id: i64) -> Result<RemovedHistory> {
        let removed = self
            .store
            .remove_history_before(account_id, recent_cutoff(chrono::Utc::now().timestamp()))?;
        self.store.clear_history_backfill(account_id)?;
        Ok(removed)
    }

    pub fn unlock_encrypted_secret_fallback(&self, passphrase: &str) -> Result<()> {
        snail_services::secrets::KeyringStore::unlock_encrypted_fallback(
            self.paths.config.join("secrets.enc"),
            passphrase,
        )
    }

    pub fn encrypted_secret_fallback_unlocked(&self) -> bool {
        snail_services::secrets::KeyringStore::encrypted_fallback_unlocked()
    }

    pub fn rebuild_search(&self) -> Result<()> {
        self.store.rebuild_search_index()
    }

    pub fn force_full_resync(&self, account_id: i64, now: i64) -> Result<()> {
        self.store.force_full_resync(account_id, now)
    }

    pub fn remove_account(&self, account: &SettingsAccount) -> Result<()> {
        self.accounts
            .remove_account(&account.kind, &account.address, account.id)
    }

    pub fn connect_icloud(
        &self,
        address: &str,
        password: &str,
        username: Option<&str>,
        now: i64,
    ) -> Result<i64> {
        Ok(snail_services::icloud_account::connect(
            &self.accounts,
            address,
            password,
            username,
            now,
        )?
        .account_id)
    }
}

/// The start of the recent window an account keeps by default.
fn recent_cutoff(now: i64) -> i64 {
    now - i64::from(OfflineHistory::DEFAULT_DAYS) * 86_400
}

fn directory_size(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    if path.is_file() {
        return Ok(path.metadata()?.len());
    }
    let mut size = 0u64;
    for entry in
        std::fs::read_dir(path).with_context(|| tr!("read {path}", path = path.display()))?
    {
        size = size.saturating_add(directory_size(&entry?.path())?);
    }
    Ok(size)
}
