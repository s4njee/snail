//! Feeds reads, writes and fetching for the Feeds workspace (backlog-rss R1.5).
//!
//! Like `mail_model` and `calendar_model`, this is the model boundary: `feeds_view` never touches
//! the store (the architecture test in `snail_core::store` enforces it). Every method is
//! synchronous so the view can move it to GPUI's background executor.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};

use snail_core::store::Store;
use snail_services::calendar_sync::system_on_battery;
use snail_services::feed_sync;
use snail_services::feeds::{self as service, Connection, Fetcher};
use snail_services::network::is_online;
use snail_services::secrets::{KeyringStore, SecretStore};

pub use snail_core::feeds::Enclosure;
pub use snail_core::store::{
    Episode, FeedCounts, FeedFolderRow, FeedItemDetail, FeedItemQuery, FeedItemRow, FeedMute,
    FeedRow, FeedScope, FeedSettings, FullArticleState, MailFeedSync, MuteAction, Newsletter,
};
pub use snail_services::feed_service::{Login, ServiceKind};
pub use snail_services::feed_sync::ServiceStatus;
pub use snail_services::feeds::{
    Candidate, Directory, DirectoryFeed, DownloadProgress, ImportReport, RefreshReport,
};

/// The feeds Snail subscribes to when Feeds first opens (R2.7).
const DEFAULTS_OPML: &[u8] = include_bytes!("../assets/feeds/defaults.opml");
/// The curated directory behind "Add feed" (R2.8).
const DIRECTORY_JSON: &str = include_str!("../assets/feeds/directory.json");

static DIRECTORY: LazyLock<Directory> = LazyLock::new(|| {
    service::parse_directory(DIRECTORY_JSON).unwrap_or_else(|error| {
        log::warn!("feeds: the bundled directory does not parse: {error}");
        Directory::default()
    })
});

/// Everything the sources column shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    pub counts: FeedCounts,
    pub folders: Vec<FeedFolderRow>,
    pub feeds: Vec<FeedRow>,
    /// Why the last sync with the feed service failed (R10).
    pub service_error: Option<String>,
}

/// An article ready for the reader: its row, its body (sanitized later, in the view), and how
/// its feed wants it shown.
#[derive(Clone, Debug)]
pub struct Article {
    pub detail: FeedItemDetail,
    /// The site is known to put articles behind a paywall (R5.4).
    pub paywalled: bool,
}

#[derive(Clone)]
pub struct FeedsModel {
    store: Arc<Store>,
    fetcher: Option<Fetcher>,
    /// Where downloaded episodes live (R8.3): beside the cache, not in it, so "Clear cache"
    /// leaves them.
    episodes_dir: PathBuf,
    /// One refresh at a time: the background loop and "refresh now" never fetch a feed twice.
    refresh_lock: Arc<std::sync::Mutex<()>>,
    /// Where the feed service's password is kept (R10).
    secrets: Arc<dyn SecretStore>,
    /// Changes are about to be sent to the feed service.
    sending: Arc<AtomicBool>,
}

/// How long to gather changes before sending them, so reading down a list sends one request.
const SEND_AFTER: Duration = Duration::from_secs(3);

/// Set while the "we added some feeds" banner should show (R2.7).
const DEFAULTS_BANNER: &str = "feeds.defaults_banner";
/// When old articles were last removed, and how often that is done (R11.5).
const PRUNED_AT: &str = "feeds.pruned_at";
const PRUNE_EVERY: i64 = 86_400;
/// Messages classified per newsletter pass, and passes per call (R9.1).
const MAIL_INDEX_BATCH: u32 = 500;
const MAIL_INDEX_PASSES: usize = 20;
/// The largest episode Download saves (R8.1): long video podcasts run to a few GB.
const MAX_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

pub fn now_epoch() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Local midnight today, as the start of the Today view.
pub fn today_since() -> i64 {
    use chrono::{Local, TimeZone};
    let today = Local::now().date_naive();
    Local
        .from_local_datetime(&today.and_hms_opt(0, 0, 0).unwrap_or_default())
        .earliest()
        .map(|at| at.timestamp())
        .unwrap_or_else(|| now_epoch() - 86_400)
}

impl FeedsModel {
    pub fn new(store: Arc<Store>, episodes_dir: PathBuf) -> Self {
        let fetcher = Fetcher::new()
            .map_err(|error| log::warn!("feeds: no HTTP client: {error}"))
            .ok();
        Self {
            store,
            fetcher,
            episodes_dir,
            refresh_lock: Arc::default(),
            secrets: Arc::new(KeyringStore::new()),
            sending: Arc::default(),
        }
    }

    fn fetcher(&self) -> Result<&Fetcher> {
        self.fetcher
            .as_ref()
            .ok_or_else(|| anyhow!("Snail couldn't start its web client"))
    }

    pub fn directory() -> &'static Directory {
        &DIRECTORY
    }

    /// Subscribe to the default feeds, once (R2.7). Returns how many were added.
    pub fn apply_defaults(&self) -> usize {
        let added = service::apply_defaults(&self.store, DEFAULTS_OPML, now_epoch())
            .unwrap_or_else(|error| {
                log::warn!("feeds: could not apply the default feeds: {error}");
                0
            });
        if added > 0 {
            let _ = self.store.set_meta(DEFAULTS_BANNER, "1");
        }
        added
    }

    /// Whether the one-time "Snail added a few news feeds" banner is still to be answered.
    pub fn defaults_banner_pending(&self) -> bool {
        self.store.meta(DEFAULTS_BANNER).ok().flatten().as_deref() == Some("1")
    }

    pub fn dismiss_defaults_banner(&self) {
        let _ = self.store.set_meta(DEFAULTS_BANNER, "0");
    }

    /// "Remove all" on the banner: unsubscribe from every default feed (each is remembered, so
    /// none comes back) and drop the folder they came in if nothing else is in it.
    pub fn remove_defaults(&self) -> usize {
        let feeds = self.store.feeds().unwrap_or_default();
        let mut removed = 0;
        let mut folders = std::collections::HashSet::new();
        for feed in feeds.iter().filter(|feed| feed.is_default) {
            if let Some(folder) = feed.folder_id {
                folders.insert(folder);
            }
            if self.store.delete_feed(feed.id, now_epoch()).is_ok() {
                removed += 1;
            }
        }
        self.send_soon();
        let left = self.store.feeds().unwrap_or_default();
        for folder in folders {
            if !left.iter().any(|feed| feed.folder_id == Some(folder)) {
                let _ = self.store.delete_feed_folder(folder);
            }
        }
        removed
    }

    pub fn sources(&self) -> Sources {
        Sources {
            counts: self.store.feed_counts(today_since()).unwrap_or_default(),
            folders: self.store.feed_folders().unwrap_or_default(),
            feeds: self.store.feeds().unwrap_or_default(),
            service_error: self
                .store
                .feed_service()
                .ok()
                .flatten()
                .and_then(|service| service.error),
        }
    }

    pub fn items(&self, query: &FeedItemQuery, limit: u32) -> Vec<FeedItemRow> {
        self.store.feed_items(query, limit).unwrap_or_else(|error| {
            log::warn!("feeds: could not list items: {error}");
            Vec::new()
        })
    }

    pub fn article(&self, id: i64) -> Option<Article> {
        let detail = self.store.feed_item(id).ok().flatten()?;
        let url = self
            .store
            .feed(detail.row.feed_id)
            .ok()
            .flatten()
            .map(|feed| feed.url)
            .unwrap_or_default();
        Some(Article {
            paywalled: service::is_paywalled(&DIRECTORY, &url),
            detail,
        })
    }

    pub fn unread(&self) -> i64 {
        self.store
            .feed_counts(today_since())
            .unwrap_or_default()
            .unread
    }

    pub fn set_read(&self, ids: &[i64], read: bool) {
        if let Err(error) = self.store.set_feed_items_read(ids, read, now_epoch()) {
            log::warn!("feeds: could not mark {} item(s): {error}", ids.len());
        }
        self.send_soon();
    }

    pub fn set_starred(&self, id: i64, starred: bool) {
        if let Err(error) = self.store.set_feed_item_starred(id, starred) {
            log::warn!("feeds: could not star item {id}: {error}");
        }
        self.send_soon();
    }

    pub fn unread_ids(&self, scope: FeedScope, before: Option<i64>) -> Vec<i64> {
        self.store
            .unread_feed_item_ids(scope, before)
            .unwrap_or_default()
    }

    /// Fetch every feed that is due, from the feed service (R10) and from the other feeds' own
    /// sites. Blocks; run on the background executor.
    pub fn refresh_due(&self) -> Vec<RefreshReport> {
        let Ok(fetcher) = self.fetcher() else {
            return Vec::new();
        };
        let _one_at_a_time = self
            .refresh_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.prune_daily();
        let connection = Connection::new(&is_online);
        let mut reports =
            feed_sync::sync_due(&self.store, &*self.secrets, &connection, now_epoch())
                .map(|sync| {
                    // Read and starred state may have changed without a new article: the service is
                    // reported whatever happened, so the view shows it.
                    let mut reports = sync.feeds;
                    reports.push(RefreshReport {
                        feed_id: 0,
                        new_items: 0,
                        error: sync.error,
                        offline: sync.offline,
                    });
                    reports
                })
                .unwrap_or_default();
        reports.extend(service::refresh_due(
            &self.store,
            fetcher,
            &connection,
            system_on_battery(),
            now_epoch(),
        ));
        reports
    }

    // ----- feed service (R10) --------------------------------------------------------------

    pub fn service(&self) -> Result<Option<ServiceStatus>> {
        feed_sync::status(&self.store)
    }

    /// Feeds that connecting could add to the service: everything but newsletters from Mail.
    pub fn own_feed_count(&self) -> usize {
        let feeds = self.store.feeds().unwrap_or_default();
        feeds.iter().filter(|feed| feed.mail_list.is_none()).count()
    }

    /// Sign in and make the first sync. Returns what went wrong after signing in, if anything.
    /// Blocks.
    pub fn connect_service(&self, login: Login, add_feeds: bool) -> Result<Option<String>> {
        let _one_at_a_time = self
            .refresh_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        feed_sync::connect(&self.store, &*self.secrets, login, add_feeds, now_epoch())
            .map(|report| report.error)
    }

    pub fn disconnect_service(&self) -> Result<()> {
        let _one_at_a_time = self
            .refresh_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        feed_sync::disconnect(&self.store, &*self.secrets)
    }

    /// Sync now, due or not. Blocks.
    pub fn sync_service(&self) {
        let _one_at_a_time = self
            .refresh_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = self.store.make_feed_service_due() {
            log::warn!("feeds: could not schedule a sync: {error}");
        }
        feed_sync::sync_due(
            &self.store,
            &*self.secrets,
            &Connection::new(&is_online),
            now_epoch(),
        );
    }

    /// Tell the feed service about a change in a few seconds, with any others made by then.
    /// Anything not sent, offline or on quitting, goes with the next sync.
    fn send_soon(&self) {
        if !matches!(self.store.feed_service(), Ok(Some(_)))
            || self.sending.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let model = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SEND_AFTER);
            model.sending.store(false, Ordering::Release);
            let _one_at_a_time = model
                .refresh_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            feed_sync::push(&model.store, &*model.secrets);
        });
    }

    /// Fetch the full articles of new items in feeds set to always load them (R5.2). Blocks.
    pub fn fetch_pending_full_articles(&self) -> usize {
        let Ok(fetcher) = self.fetcher() else {
            return 0;
        };
        service::fetch_pending_full_articles(&self.store, fetcher, &DIRECTORY, 20)
    }

    /// Fetch one item's full article now (R5.2's button). Paywalled sites are never asked
    /// (R5.4). Blocks.
    pub fn load_full_article(&self, id: i64) -> FullArticleState {
        let Some(job) = self.store.full_article_job(id).ok().flatten() else {
            return FullArticleState::Failed;
        };
        if service::is_paywalled(&DIRECTORY, &job.feed_url) {
            return FullArticleState::Teaser;
        }
        match self.fetcher() {
            Ok(fetcher) => service::fetch_full_article(&self.store, fetcher, &job),
            Err(_) => FullArticleState::Failed,
        }
    }

    /// Refresh now (R3.4): one feed, a folder, or everything, whether due or not.
    pub fn refresh_now(&self, scope: Option<FeedScope>) -> Vec<RefreshReport> {
        let result = match scope {
            Some(FeedScope::Feed(id)) => self.store.make_feeds_due(Some(id)),
            Some(FeedScope::Folder(folder)) => {
                let ids: Vec<i64> = self
                    .store
                    .feeds()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|feed| feed.folder_id == Some(folder))
                    .map(|feed| feed.id)
                    .collect();
                ids.iter()
                    .try_for_each(|id| self.store.make_feeds_due(Some(*id)))
            }
            _ => self.store.make_feeds_due(None),
        }
        .and_then(|()| self.store.make_feed_service_due());
        if let Err(error) = result {
            log::warn!("feeds: could not schedule a refresh: {error}");
        }
        self.refresh_due()
    }

    /// Seconds until the next feed is due, for the refresh loop.
    pub fn seconds_until_due(&self) -> Option<i64> {
        let service = self.store.feed_service().ok().flatten();
        [
            self.store.next_feed_due(system_on_battery()).ok().flatten(),
            service.map(|service| service.next_sync_at),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| (at - now_epoch()).max(0))
    }

    /// The feeds behind what the user typed (R2.1, R2.2).
    pub fn discover(&self, input: &str) -> Result<Vec<Candidate>> {
        service::discover(self.fetcher()?, input, now_epoch())
    }

    /// Subscribe and fetch it at once, so it shows articles straight away.
    pub fn subscribe(
        &self,
        url: &str,
        title: Option<String>,
        folder: Option<String>,
    ) -> Result<i64> {
        let (id, created) = self.store.insert_feed(
            &snail_core::store::NewFeed {
                url: url.to_string(),
                title,
                folder,
                ..Default::default()
            },
            now_epoch(),
        )?;
        if created && let Ok(fetcher) = self.fetcher() {
            service::refresh_one(&self.store, fetcher, id, now_epoch());
        }
        if created {
            self.store.queue_service_subscriptions(&[id])?;
            self.send_soon();
        }
        Ok(id)
    }

    pub fn unsubscribe(&self, id: i64) {
        // A newsletter's source puts back the mail it archived (R9.2).
        if let Err(error) = self.store.restore_mail_archives(id, now_epoch()) {
            log::warn!("feeds: could not put back archived mail for {id}: {error}");
        }
        if let Err(error) = self.store.delete_feed(id, now_epoch()) {
            log::warn!("feeds: could not unsubscribe from {id}: {error}");
        }
        self.send_soon();
    }

    pub fn set_settings(&self, id: i64, settings: &FeedSettings) {
        if let Err(error) = self.store.set_feed_settings(id, settings) {
            log::warn!("feeds: could not save settings for {id}: {error}");
        }
        self.send_soon();
    }

    /// Move a subscription to the feed at the address the user typed (R2.5), after checking there
    /// is one, and fetch it.
    pub fn change_address(&self, id: i64, input: &str) -> Result<()> {
        ensure!(
            !self.store.feed(id)?.is_some_and(|feed| feed.from_service),
            "Your feed service has this feed's address. Add the new address as a feed instead."
        );
        let mut found = self.discover(input)?;
        ensure!(
            found.len() == 1,
            "That page has several feeds. Paste the address of the one you want."
        );
        let url = found.remove(0).url;
        ensure!(
            self.store.set_feed_url(id, &url)?,
            "You already follow the feed at that address."
        );
        service::refresh_one(&self.store, self.fetcher()?, id, now_epoch());
        Ok(())
    }

    /// Whether a feed's site is known to keep its articles behind a paywall (R5.4).
    pub fn is_paywalled(&self, feed_url: &str) -> bool {
        service::is_paywalled(&DIRECTORY, feed_url)
    }

    // ----- muted phrases (R6.2) ------------------------------------------------------------

    pub fn mutes(&self) -> Vec<FeedMute> {
        self.store.feed_mutes().unwrap_or_default()
    }

    /// Mute a phrase for every feed (`None`) or one; it applies to articles already here too.
    pub fn add_mute(&self, feed_id: Option<i64>, phrase: &str, action: MuteAction) -> Result<()> {
        self.store
            .add_feed_mute(feed_id, phrase, action, now_epoch())
            .map(|_| ())
    }

    pub fn remove_mute(&self, id: i64) {
        if let Err(error) = self.store.remove_feed_mute(id, now_epoch()) {
            log::warn!("feeds: could not unmute {id}: {error}");
        }
    }

    // ----- notifications and badge (R7) ----------------------------------------------------

    /// Unread articles fetched since `since` in feeds that notify, newest first.
    pub fn items_to_notify(&self, since: i64) -> Vec<FeedItemRow> {
        self.store
            .feed_items_to_notify(since, 50)
            .unwrap_or_default()
    }

    pub fn create_folder(&self, name: &str) -> Result<i64> {
        self.store.ensure_feed_folder(name)
    }

    pub fn rename_folder(&self, id: i64, name: &str) -> Result<()> {
        self.store.rename_feed_folder(id, name)?;
        self.send_soon();
        Ok(())
    }

    pub fn delete_folder(&self, id: i64) {
        if let Err(error) = self.store.delete_feed_folder(id) {
            log::warn!("feeds: could not delete folder {id}: {error}");
        }
        self.send_soon();
    }

    pub fn move_to_folder(&self, feed_id: i64, folder_id: Option<i64>) {
        if let Err(error) = self.store.set_feed_folder(feed_id, folder_id) {
            log::warn!("feeds: could not move feed {feed_id}: {error}");
        }
        self.send_soon();
    }

    pub fn import_opml(&self, path: &std::path::Path) -> Result<ImportReport> {
        let bytes = std::fs::read(path)?;
        let had: std::collections::HashSet<i64> =
            self.store.feeds()?.iter().map(|feed| feed.id).collect();
        let report = service::import_opml(&self.store, &bytes, now_epoch())?;
        let new: Vec<i64> = self
            .store
            .feeds()?
            .iter()
            .map(|feed| feed.id)
            .filter(|id| !had.contains(id))
            .collect();
        self.store.queue_service_subscriptions(&new)?;
        self.send_soon();
        Ok(report)
    }

    pub fn export_opml(&self, path: &std::path::Path, folder: Option<i64>) -> Result<()> {
        let text = service::export_opml(&self.store, folder)?;
        snail_core::atomic_file::atomic_write(path, text.as_bytes())?;
        Ok(())
    }

    /// Save a copy of an episode to `dest` (R8.1's Download, now "Save a copy"): from the
    /// managed download when there is one, else from the web. Blocks.
    pub fn save_enclosure_copy(&self, feed_url: &str, url: &str, dest: &Path) -> Result<u64> {
        if let Some(path) = self.episode_file(url) {
            return Ok(std::fs::copy(path, dest)?);
        }
        // Only a feed on the user's own network may point downloads at it (R5.3).
        let public_only = !service::is_private_feed(feed_url);
        self.fetcher()?
            .download(url, dest, MAX_DOWNLOAD_BYTES, public_only, None)
    }

    // ----- episodes (R8.2, R8.3) ------------------------------------------------------------

    /// What Snail knows about an episode: where playback stopped, and its download, if the file
    /// is still there.
    pub fn episode(&self, url: &str) -> Option<Episode> {
        let mut episode = self.store.episode(url).ok().flatten()?;
        if episode.file_name.is_some() && self.episode_file(url).is_none() {
            episode.file_name = None;
            episode.bytes = 0;
        }
        Some(episode)
    }

    /// The downloaded file, when it exists. A file that went missing is forgotten.
    pub fn episode_file(&self, url: &str) -> Option<PathBuf> {
        let name = self.store.episode(url).ok().flatten()?.file_name?;
        let path = self.episodes_dir.join(name);
        if path.is_file() {
            Some(path)
        } else {
            let _ = self.store.forget_episode_download(url);
            None
        }
    }

    /// Download an episode into Snail's episode folder, then keep the folder within `limit`
    /// bytes by removing other episodes, finished ones first, never the one `playing` (R8.3).
    /// Blocks; `progress` reports and cancels.
    pub fn download_episode(
        &self,
        item_id: Option<i64>,
        feed_url: &str,
        url: &str,
        limit: Option<u64>,
        playing: Option<&str>,
        progress: &DownloadProgress,
    ) -> Result<PathBuf> {
        if let Some(path) = self.episode_file(url) {
            return Ok(path);
        }
        std::fs::create_dir_all(&self.episodes_dir)?;
        let name = episode_file_name(url);
        let dest = self.episodes_dir.join(&name);
        let public_only = !service::is_private_feed(feed_url);
        let bytes = self.fetcher()?.download(
            url,
            &dest,
            MAX_DOWNLOAD_BYTES,
            public_only,
            Some(progress),
        )?;
        self.store
            .record_episode_download(url, item_id, &name, bytes, now_epoch())?;
        if let Some(limit) = limit {
            let keep: Vec<&str> = [Some(url), playing].into_iter().flatten().collect();
            self.enforce_episode_limit(limit, &keep);
        }
        Ok(dest)
    }

    /// Remove downloads, first to go first, until they fit in `limit`. `keep` are never removed
    /// (the episode playing, or just downloaded). Returns how many went.
    pub fn enforce_episode_limit(&self, limit: u64, keep: &[&str]) -> usize {
        let Ok(episodes) = self.store.downloaded_episodes() else {
            return 0;
        };
        let mut total: u64 = episodes.iter().map(|episode| episode.bytes).sum();
        let mut removed = 0;
        for episode in &episodes {
            if total <= limit {
                break;
            }
            if keep.contains(&episode.url.as_str()) {
                continue;
            }
            self.remove_episode_download(&episode.url);
            total = total.saturating_sub(episode.bytes);
            removed += 1;
        }
        removed
    }

    /// Delete an episode's download. Where playback stopped is kept.
    pub fn remove_episode_download(&self, url: &str) {
        match self.store.forget_episode_download(url) {
            Ok(Some(name)) => {
                if let Err(error) = std::fs::remove_file(self.episodes_dir.join(name))
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    log::warn!("feeds: could not delete an episode: {error}");
                }
            }
            Ok(None) => {}
            Err(error) => log::warn!("feeds: could not forget an episode: {error}"),
        }
    }

    /// Delete every download. Returns how many went.
    pub fn remove_all_episode_downloads(&self) -> usize {
        let episodes = self.store.downloaded_episodes().unwrap_or_default();
        for episode in &episodes {
            self.remove_episode_download(&episode.url);
        }
        // Anything left behind by an interrupted download.
        if let Ok(entries) = std::fs::read_dir(&self.episodes_dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        episodes.len()
    }

    /// Downloaded episodes and the bytes they take, for Settings (R8.3).
    pub fn episode_usage(&self) -> (usize, u64) {
        let episodes = self.store.downloaded_episodes().unwrap_or_default();
        (
            episodes.len(),
            episodes.iter().map(|episode| episode.bytes).sum(),
        )
    }

    /// Where playback stands (R8.2). A finished episode loses its download when the user asked
    /// for that (`remove_played`).
    pub fn save_episode_position(
        &self,
        url: &str,
        item_id: Option<i64>,
        position_secs: f64,
        duration_secs: Option<f64>,
        finished: bool,
        remove_played: bool,
    ) {
        if let Err(error) = self.store.save_episode_position(
            url,
            item_id,
            position_secs,
            duration_secs,
            finished,
            now_epoch(),
        ) {
            log::warn!("feeds: could not save where an episode stopped: {error}");
        }
        if finished && remove_played {
            self.remove_episode_download(url);
        }
    }

    // ----- newsletters from Mail (R9) -------------------------------------------------------

    /// Classify mail not yet looked at, then mirror new issues into newsletter sources. Bounded
    /// per call so a large mailbox is indexed over several passes. Blocks.
    pub fn sync_mail(&self) -> MailFeedSync {
        for _ in 0..MAIL_INDEX_PASSES {
            match self.store.index_mail_lists(MAIL_INDEX_BATCH) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    log::warn!("feeds: could not index newsletters: {error:#}");
                    break;
                }
            }
        }
        self.store
            .sync_mail_feeds(now_epoch())
            .unwrap_or_else(|error| {
                log::warn!("feeds: could not mirror newsletters: {error:#}");
                MailFeedSync::default()
            })
    }

    /// The newsletter a message is from, if it is one (R9.1).
    pub fn newsletter_for_message(&self, message_id: i64) -> Option<Newsletter> {
        self.store
            .newsletter_for_message(message_id)
            .unwrap_or_else(|error| {
                log::warn!("feeds: could not classify message {message_id}: {error:#}");
                None
            })
    }

    /// Read a newsletter in Feeds (R9.2): a source of its own, outside any folder, filled now.
    pub fn read_in_feeds(&self, newsletter: &Newsletter) -> Result<i64> {
        let id =
            self.store
                .create_mail_feed(&newsletter.key, &newsletter.name, None, now_epoch())?;
        self.store.sync_mail_feeds(now_epoch())?;
        Ok(id)
    }

    /// Archive a newsletter's issues from the Inbox, or put back what was archived (R9.2).
    pub fn set_mail_archive(&self, feed_id: i64, on: bool) -> Result<usize> {
        self.store.set_mail_feed_archive(feed_id, on, now_epoch())
    }

    /// The feed the newsletter's own site publishes, if one is found (R9.3). Blocks on the
    /// network.
    pub fn newsletter_site_feed(&self, newsletter: &Newsletter) -> Option<Candidate> {
        let sites = snail_core::newsletter::site_candidates(
            &newsletter.key,
            newsletter.from_addr.as_deref(),
        );
        service::newsletter_feed(self.fetcher().ok()?, &sites, now_epoch())
    }

    /// RFC 8058 one-click unsubscribe (R9.3). Blocks on the network.
    pub fn unsubscribe_one_click(&self, url: &str) -> Result<()> {
        self.fetcher()?.unsubscribe_one_click(url)
    }

    /// The icon of a feed's site (R4.1), kept or fetched. Blocks.
    pub fn site_icon(&self, feed: &FeedRow) -> Option<Vec<u8>> {
        service::site_icon(&self.store, self.fetcher().ok()?, feed, now_epoch())
    }

    pub fn fetch_image(&self, url: &str) -> Option<Vec<u8>> {
        service::fetch_image(&self.store, self.fetcher().ok()?, url)
    }

    /// Drop old read items (R11.5), once a day whether or not the workspace is open.
    fn prune_daily(&self) {
        let now = now_epoch();
        let last = self.store.meta(PRUNED_AT).ok().flatten();
        let last = last.and_then(|at| at.parse::<i64>().ok()).unwrap_or(0);
        if (last..last + PRUNE_EVERY).contains(&now) {
            return;
        }
        if let Err(error) = self.store.set_meta(PRUNED_AT, &now.to_string()) {
            log::warn!("feeds: could not note the clean-up: {error}");
        }
        match self.store.prune_feed_items(now) {
            Ok(0) => {}
            Ok(count) => log::info!("feeds: pruned {count} old item(s)"),
            Err(error) => log::warn!("feeds: could not prune: {error}"),
        }
    }
}

/// A downloaded episode's file name: unique per URL, with the URL's extension when it has a
/// sensible one.
fn episode_file_name(url: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|segment| segment.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .filter(|extension| {
            (1..=5).contains(&extension.len())
                && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
        })
        .unwrap_or_else(|| "audio".into());
    format!("{:016x}.{extension}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::episode_file_name;

    #[test]
    fn episode_files_are_named_by_url_and_keep_their_extension() {
        let a = episode_file_name("https://cdn.test/show/ep1.MP3?token=1");
        assert!(a.ends_with(".mp3"), "{a}");
        assert_ne!(a, episode_file_name("https://cdn.test/show/ep2.mp3"));
        assert!(episode_file_name("https://cdn.test/play?id=7").ends_with(".audio"));
    }
}
