//! Feeds reads, writes and fetching for the Feeds workspace (backlog-rss R1.5).
//!
//! Like `mail_model` and `calendar_model`, this is the model boundary: `feeds_view` never touches
//! the store (the architecture test in `snail_core::store` enforces it). Every method is
//! synchronous so the view can move it to GPUI's background executor.

use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};

use snail_core::store::Store;
use snail_services::feeds::{self as service, Fetcher};

pub use snail_core::feeds::Enclosure;
pub use snail_core::store::{
    FeedCounts, FeedFolderRow, FeedItemDetail, FeedItemQuery, FeedItemRow, FeedRow, FeedScope,
    FeedSettings,
};
pub use snail_services::feeds::{Candidate, Directory, DirectoryFeed, ImportReport, RefreshReport};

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
    /// One refresh at a time: the background loop and "refresh now" never fetch a feed twice.
    refresh_lock: Arc<std::sync::Mutex<()>>,
}

/// Set while the "we added some feeds" banner should show (R2.7).
const DEFAULTS_BANNER: &str = "feeds.defaults_banner";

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
    pub fn new(store: Arc<Store>) -> Self {
        let fetcher = Fetcher::new()
            .map_err(|error| log::warn!("feeds: no HTTP client: {error}"))
            .ok();
        Self {
            store,
            fetcher,
            refresh_lock: Arc::default(),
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

    pub fn set_read(&self, ids: &[i64], read: bool) {
        if let Err(error) = self.store.set_feed_items_read(ids, read, now_epoch()) {
            log::warn!("feeds: could not mark {} item(s): {error}", ids.len());
        }
    }

    pub fn set_starred(&self, id: i64, starred: bool) {
        if let Err(error) = self.store.set_feed_item_starred(id, starred) {
            log::warn!("feeds: could not star item {id}: {error}");
        }
    }

    pub fn unread_ids(&self, scope: FeedScope, before: Option<i64>) -> Vec<i64> {
        self.store
            .unread_feed_item_ids(scope, before)
            .unwrap_or_default()
    }

    /// Fetch every feed that is due. Blocks; run on the background executor.
    pub fn refresh_due(&self) -> Vec<RefreshReport> {
        let Ok(fetcher) = self.fetcher() else {
            return Vec::new();
        };
        let _one_at_a_time = self
            .refresh_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        service::refresh_due(&self.store, fetcher, now_epoch())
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
        };
        if let Err(error) = result {
            log::warn!("feeds: could not schedule a refresh: {error}");
        }
        self.refresh_due()
    }

    /// Seconds until the next feed is due, for the refresh loop.
    pub fn seconds_until_due(&self) -> Option<i64> {
        self.store
            .next_feed_due()
            .ok()
            .flatten()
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
        Ok(id)
    }

    pub fn unsubscribe(&self, id: i64) {
        if let Err(error) = self.store.delete_feed(id, now_epoch()) {
            log::warn!("feeds: could not unsubscribe from {id}: {error}");
        }
    }

    pub fn set_settings(&self, id: i64, settings: &FeedSettings) {
        if let Err(error) = self.store.set_feed_settings(id, settings) {
            log::warn!("feeds: could not save settings for {id}: {error}");
        }
    }

    pub fn create_folder(&self, name: &str) -> Result<i64> {
        self.store.ensure_feed_folder(name)
    }

    pub fn rename_folder(&self, id: i64, name: &str) -> Result<()> {
        self.store.rename_feed_folder(id, name)
    }

    pub fn delete_folder(&self, id: i64) {
        if let Err(error) = self.store.delete_feed_folder(id) {
            log::warn!("feeds: could not delete folder {id}: {error}");
        }
    }

    pub fn move_to_folder(&self, feed_id: i64, folder_id: Option<i64>) {
        if let Err(error) = self.store.set_feed_folder(feed_id, folder_id) {
            log::warn!("feeds: could not move feed {feed_id}: {error}");
        }
    }

    pub fn import_opml(&self, path: &std::path::Path) -> Result<ImportReport> {
        let bytes = std::fs::read(path)?;
        service::import_opml(&self.store, &bytes, now_epoch())
    }

    pub fn export_opml(&self, path: &std::path::Path, folder: Option<i64>) -> Result<()> {
        let text = service::export_opml(&self.store, folder)?;
        snail_core::atomic_file::atomic_write(path, text.as_bytes())?;
        Ok(())
    }

    pub fn fetch_image(&self, url: &str) -> Option<Vec<u8>> {
        service::fetch_image(&self.store, self.fetcher().ok()?, url)
    }

    /// Drop old read items (R11.5). Cheap; runs when Feeds opens.
    pub fn prune(&self) {
        match self.store.prune_feed_items(now_epoch()) {
            Ok(0) => {}
            Ok(count) => log::info!("feeds: pruned {count} old item(s)"),
            Err(error) => log::warn!("feeds: could not prune: {error}"),
        }
    }
}
