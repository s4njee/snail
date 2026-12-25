//! Feed subscriptions, items and their fetch state (backlog-rss R1.2–R1.4, R3, R4.4, R11.5).

use anyhow::{Result, anyhow};
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Row, params};

use super::feed_sync::{EDIT_FOLDER, EDIT_TITLE, SERVICE_KEY, queue_feed_edit, queue_op};
use super::{Store, like_pattern, quote_fts};
use crate::feeds::schedule::{FetchState, ScheduleHints};
use crate::feeds::{Enclosure, content};

/// Read items are kept this long unless the feed says otherwise (product decision 3).
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
/// No one feed keeps more than this many items (R11.5). Starred items are never pruned.
pub const PER_FEED_CAP: i64 = 5_000;
/// An item the feed stopped listing more than this long ago may be pruned.
const UNLISTED_GRACE: i64 = 86_400;
/// Characters of article text kept for the list's one-line summary.
const SUMMARY_CHARS: usize = 220;

/// A subscription to add.
#[derive(Clone, Debug, Default)]
pub struct NewFeed {
    pub url: String,
    pub title: Option<String>,
    pub site_url: Option<String>,
    pub folder: Option<String>,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedFolderRow {
    pub id: i64,
    pub name: String,
}

/// A subscription as the sources list and the feed settings sheet show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedRow {
    pub id: i64,
    pub url: String,
    pub site_url: Option<String>,
    /// What to call it: the user's name for it, else the feed's, else its host.
    pub title: String,
    pub custom_title: Option<String>,
    pub icon_url: Option<String>,
    pub folder_id: Option<i64>,
    pub unread: i64,
    pub refresh_minutes: Option<u32>,
    pub load_images: bool,
    pub retention_days: Option<i64>,
    pub oldest_first: bool,
    pub is_default: bool,
    pub last_fetch_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub last_new_item_at: Option<i64>,
    pub last_error: Option<String>,
    pub http_status: Option<i64>,
    pub error_count: i64,
    pub dead: bool,
    pub next_fetch_at: i64,
    /// Fetch each new item's full article (R5.2).
    pub full_article: bool,
    /// Notify when new items arrive (R7.1).
    pub notify: bool,
    /// Set for a newsletter read from Mail (R9.2): its list key. Never fetched over HTTP.
    pub mail_list: Option<String>,
    /// Its new issues are archived from the Inbox as they arrive (R9.2).
    pub mail_archive: bool,
    /// Read from the connected feed service rather than its own site (R10).
    pub from_service: bool,
}

/// Per-feed settings the user can change (R2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedSettings {
    pub custom_title: Option<String>,
    pub folder_id: Option<i64>,
    pub refresh_minutes: Option<u32>,
    pub load_images: bool,
    pub retention_days: Option<i64>,
    pub oldest_first: bool,
    pub full_article: bool,
    pub notify: bool,
}

/// A feed that is due, with what the fetcher needs to fetch it politely.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueFeed {
    pub id: i64,
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub body_hash: Option<String>,
    pub state: FetchState,
    pub hints: ScheduleHints,
    pub refresh_minutes: Option<u32>,
}

/// What a fetch learned, written back in one go.
#[derive(Clone, Debug, Default)]
pub struct FetchRecord {
    pub now: i64,
    /// A permanent redirect: the feed's address from now on.
    pub moved_to: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub body_hash: Option<String>,
    pub http_status: Option<i64>,
    /// `None` on success.
    pub error: Option<String>,
    pub state: FetchState,
    pub hints: Option<ScheduleHints>,
    pub title: Option<String>,
    pub site_url: Option<String>,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    /// New items arrived in this fetch.
    pub had_new_items: bool,
}

/// One item from a fetch, ready to store.
#[derive(Clone, Debug, Default)]
pub struct NewFeedItem {
    pub key: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub link: Option<String>,
    pub published: Option<i64>,
    pub updated: Option<i64>,
    pub thumbnail_url: Option<String>,
    /// The body as the feed sent it (not yet sanitized: that happens when it is shown).
    pub body_html: Option<String>,
    pub enclosures: Vec<Enclosure>,
}

/// Which items a list shows (R1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedScope {
    /// Published since this epoch.
    Today {
        since: i64,
    },
    AllUnread,
    Starred,
    Feed(i64),
    Folder(i64),
    /// Every item (search runs here).
    All,
}

/// What a list or a search asks for (R1.4, R6.1). Empty fields mean no constraint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedItemQuery {
    pub scope: FeedScope,
    pub unread_only: bool,
    pub oldest_first: bool,
    /// Full-text terms, all of which must match.
    pub terms: Vec<String>,
    /// Exact phrases, all of which must match.
    pub phrases: Vec<String>,
    /// `from:`: the feed's name or the item's author contains each of these.
    pub from: Vec<String>,
    /// `subject:`: the title contains each of these.
    pub title: Vec<String>,
    /// `in:`: a feed or folder whose name contains this.
    pub source: Option<String>,
    /// `is:unread` / `is:read`.
    pub unread: Option<bool>,
    /// `is:starred` / `is:unstarred`.
    pub starred: Option<bool>,
    /// Published at or after this epoch.
    pub after: Option<i64>,
    /// Published before this epoch.
    pub before: Option<i64>,
}

impl FeedItemQuery {
    pub fn new(scope: FeedScope) -> Self {
        Self {
            scope,
            unread_only: false,
            oldest_first: false,
            terms: Vec::new(),
            phrases: Vec::new(),
            from: Vec::new(),
            title: Vec::new(),
            source: None,
            unread: None,
            starred: None,
            after: None,
            before: None,
        }
    }

    /// Whether this is a search rather than a plain list.
    pub fn is_search(&self) -> bool {
        !self.terms.is_empty()
            || !self.phrases.is_empty()
            || !self.from.is_empty()
            || !self.title.is_empty()
            || self.source.is_some()
            || self.unread.is_some()
            || self.starred.is_some()
            || self.after.is_some()
            || self.before.is_some()
    }
}

/// What a muted phrase does to the items it matches (R6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MuteAction {
    /// Left out of every list and count.
    Hide,
    /// Arrives already read.
    MarkRead,
}

impl MuteAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hide => "hide",
            Self::MarkRead => "read",
        }
    }

    fn parse(value: &str) -> Self {
        if value == "read" {
            Self::MarkRead
        } else {
            Self::Hide
        }
    }
}

/// A muted phrase, for every feed or for one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedMute {
    pub id: i64,
    pub feed_id: Option<i64>,
    pub phrase: String,
    pub action: MuteAction,
}

/// How fetching an item's full article went (R5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullArticleState {
    /// The article was extracted and is stored.
    Ok,
    /// The page held only an excerpt, as behind a paywall (R5.4).
    Teaser,
    /// The page could not be fetched or read.
    Failed,
    /// The link points at a private or loopback address (R5.3).
    Blocked,
}

impl FullArticleState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Teaser => "teaser",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "ok" => Self::Ok,
            "teaser" => Self::Teaser,
            "failed" => Self::Failed,
            "blocked" => Self::Blocked,
            _ => return None,
        })
    }
}

/// An item whose full article is to be fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullArticleJob {
    pub id: i64,
    pub link: String,
    pub feed_url: String,
}

/// An item as the article list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedItemRow {
    pub id: i64,
    pub feed_id: i64,
    pub feed_title: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub link: Option<String>,
    pub published: i64,
    pub summary: Option<String>,
    pub thumbnail_url: Option<String>,
    pub read: bool,
    pub starred: bool,
    pub updated_after_read: bool,
    pub has_enclosures: bool,
}

/// An item opened in the reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedItemDetail {
    pub row: FeedItemRow,
    pub body_html: Option<String>,
    pub enclosures: Vec<Enclosure>,
    pub site_url: Option<String>,
    pub load_images: bool,
    /// The extracted article, when there is one (R5).
    pub full_html: Option<String>,
    pub full_state: Option<FullArticleState>,
    /// The feed's "always load the full article" setting.
    pub feed_full_article: bool,
    pub feed_url: String,
    /// The feed's artwork, for podcast episodes (R8.1).
    pub feed_icon_url: Option<String>,
    /// The message a newsletter issue mirrors (R9.2), to open it in Mail.
    pub mail_message_id: Option<i64>,
}

/// The counts beside Today, All Unread and Starred.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeedCounts {
    /// Unread items published since local midnight.
    pub today: i64,
    pub unread: i64,
    pub starred: i64,
}

/// An item already stored, as `apply_feed_items` compares it: id, content hash, updated, read,
/// title.
type StoredItem = (i64, Option<String>, Option<i64>, i64, Option<String>);

/// `feed_item`'s query row, before its bodies are read from the cache.
struct DetailRow {
    row: FeedItemRow,
    hash: Option<String>,
    enclosures: Option<String>,
    site_url: Option<String>,
    load_images: bool,
    full_hash: Option<String>,
    full_state: Option<String>,
    feed_full_article: bool,
    feed_url: String,
    feed_icon_url: Option<String>,
    mail_message_id: Option<i64>,
}

/// What storing a fetch's items changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplyResult {
    pub new_items: usize,
    pub updated_items: usize,
}

/// The `+` keeps SQLite off the index of every unread item, which it would walk once per feed: with
/// 1,000 feeds and 67,000 unread items that took over a minute.
const FEED_COLUMNS: &str = "f.id, f.url, f.site_url, f.title, f.custom_title, f.icon_url, \
    f.folder_id, \
    (SELECT count(*) FROM feed_item i WHERE i.feed_id = f.id AND +i.read = 0 AND i.muted = 0), \
    f.refresh_minutes, f.load_images, f.retention_days, f.oldest_first, f.is_default, \
    f.last_fetch_at, f.last_success_at, f.last_new_item_at, f.last_error, f.http_status, \
    f.error_count, f.dead, f.next_fetch_at, f.full_article, f.notify, f.mail_list, f.mail_archive, \
    f.remote_id IS NOT NULL";

const ITEM_COLUMNS: &str = "i.id, i.feed_id, COALESCE(f.custom_title, f.title, f.url), i.title, \
    i.author, i.link, i.published, i.summary, i.thumbnail_url, i.read, i.starred, \
    i.updated_after_read, i.enclosures_json IS NOT NULL";

/// When a feed is due, as SQL. On battery that is two of its intervals after the last fetch.
fn due_at(on_battery: bool) -> &'static str {
    if on_battery {
        "(next_fetch_at + max(next_fetch_at - coalesce(last_fetch_at, next_fetch_at), 0))"
    } else {
        "next_fetch_at"
    }
}

fn feed_row(row: &Row) -> rusqlite::Result<FeedRow> {
    let url: String = row.get(1)?;
    let title: Option<String> = row.get(3)?;
    let custom_title: Option<String> = row.get(4)?;
    let display = custom_title
        .clone()
        .or(title)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| host_of(&url));
    Ok(FeedRow {
        id: row.get(0)?,
        url,
        site_url: row.get(2)?,
        title: display,
        custom_title,
        icon_url: row.get(5)?,
        folder_id: row.get(6)?,
        unread: row.get(7)?,
        refresh_minutes: row.get::<_, Option<i64>>(8)?.map(|minutes| minutes as u32),
        load_images: row.get::<_, i64>(9)? != 0,
        retention_days: row.get(10)?,
        oldest_first: row.get::<_, i64>(11)? != 0,
        is_default: row.get::<_, i64>(12)? != 0,
        last_fetch_at: row.get(13)?,
        last_success_at: row.get(14)?,
        last_new_item_at: row.get(15)?,
        last_error: row.get(16)?,
        http_status: row.get(17)?,
        error_count: row.get(18)?,
        dead: row.get::<_, i64>(19)? != 0,
        next_fetch_at: row.get(20)?,
        full_article: row.get::<_, i64>(21)? != 0,
        notify: row.get::<_, i64>(22)? != 0,
        mail_list: row.get(23)?,
        mail_archive: row.get::<_, i64>(24)? != 0,
        from_service: row.get(25)?,
    })
}

fn item_row(row: &Row) -> rusqlite::Result<FeedItemRow> {
    Ok(FeedItemRow {
        id: row.get(0)?,
        feed_id: row.get(1)?,
        feed_title: {
            let title: String = row.get(2)?;
            if title.contains("://") {
                host_of(&title)
            } else {
                title
            }
        },
        title: row.get(3)?,
        author: row.get(4)?,
        link: row.get(5)?,
        published: row.get(6)?,
        summary: row.get(7)?,
        thumbnail_url: row.get(8)?,
        read: row.get::<_, i64>(9)? != 0,
        starred: row.get::<_, i64>(10)? != 0,
        updated_after_read: row.get::<_, i64>(11)? != 0,
        has_enclosures: row.get::<_, i64>(12)? != 0,
    })
}

/// A feed's host, for a feed with no title yet.
pub fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| host.trim_start_matches("www.").to_string())
        })
        .unwrap_or_else(|| url.to_string())
}

/// The SQL condition and parameters for a scope, over `feed_item i JOIN feed f`.
fn scope_sql(scope: FeedScope, params: &mut Vec<Value>) -> &'static str {
    match scope {
        FeedScope::Today { since } => {
            params.push(Value::Integer(since));
            "i.published >= ?"
        }
        FeedScope::AllUnread => "i.read = 0",
        FeedScope::Starred => "i.starred = 1",
        FeedScope::Feed(id) => {
            params.push(Value::Integer(id));
            "i.feed_id = ?"
        }
        FeedScope::Folder(id) => {
            params.push(Value::Integer(id));
            "f.folder_id = ?"
        }
        FeedScope::All => "1 = 1",
    }
}

impl Store {
    // ----- folders -------------------------------------------------------------------------

    pub fn feed_folders(&self) -> Result<Vec<FeedFolderRow>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, name FROM feed_folder ORDER BY position, name COLLATE NOCASE",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok(FeedFolderRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The folder with this name, created if needed (names are compared without case).
    pub fn ensure_feed_folder(&self, name: &str) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("a folder needs a name"));
        }
        self.with_db(|conn| {
            if let Some(id) = conn
                .query_row(
                    "SELECT id FROM feed_folder WHERE name = ?1 COLLATE NOCASE",
                    [name],
                    |row| row.get(0),
                )
                .optional()?
            {
                return Ok(id);
            }
            conn.execute(
                "INSERT INTO feed_folder (name, position)
                 VALUES (?1, (SELECT COALESCE(max(position), 0) + 1 FROM feed_folder))",
                [name],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn rename_feed_folder(&self, id: i64, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("a folder needs a name"));
        }
        self.transaction(|conn| {
            queue_feed_edit(conn, "folder_id = ?1", id, EDIT_FOLDER)?;
            conn.execute(
                "UPDATE feed_folder SET name = ?2 WHERE id = ?1",
                params![id, name],
            )?;
            Ok(())
        })
    }

    /// Delete a folder; its feeds stay, outside any folder.
    pub fn delete_feed_folder(&self, id: i64) -> Result<()> {
        self.transaction(|conn| {
            queue_feed_edit(conn, "folder_id = ?1", id, EDIT_FOLDER)?;
            conn.execute(
                "UPDATE feed SET folder_id = NULL WHERE folder_id = ?1",
                [id],
            )?;
            conn.execute("DELETE FROM feed_folder WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    // ----- subscriptions -------------------------------------------------------------------

    /// Subscribe. Returns the feed's id and whether it is new; an existing subscription to the
    /// same URL is returned as it is.
    pub fn insert_feed(&self, feed: &NewFeed, now: i64) -> Result<(i64, bool)> {
        let folder_id = match feed
            .folder
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        {
            Some(name) => Some(self.ensure_feed_folder(name)?),
            None => None,
        };
        self.with_db(|conn| {
            if let Some(id) = conn
                .query_row("SELECT id FROM feed WHERE url = ?1", [&feed.url], |row| row.get(0))
                .optional()?
            {
                return Ok((id, false));
            }
            conn.execute(
                // A name given at subscription (the defaults, an OPML file, the directory) is
                // the user's name for the feed, so fetching never replaces it: it goes in
                // `custom_title`, and `title` follows whatever the feed calls itself.
                "INSERT INTO feed (url, custom_title, site_url, folder_id, is_default, created_at, next_fetch_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                params![
                    feed.url,
                    feed.title,
                    feed.site_url,
                    folder_id,
                    feed.is_default as i64,
                    now
                ],
            )?;
            // Re-subscribing by hand to a default the user once removed is their choice.
            conn.execute("DELETE FROM feed_tombstone WHERE url = ?1", [&feed.url])?;
            Ok((conn.last_insert_rowid(), true))
        })
    }

    pub fn feeds(&self) -> Result<Vec<FeedRow>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {FEED_COLUMNS} FROM feed f
                 ORDER BY COALESCE(f.custom_title, f.title, f.url) COLLATE NOCASE"
            ))?;
            let rows = statement
                .query_map([], feed_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn feed(&self, id: i64) -> Result<Option<FeedRow>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {FEED_COLUMNS} FROM feed f WHERE f.id = ?1"),
                    [id],
                    feed_row,
                )
                .optional()?)
        })
    }

    pub fn set_feed_settings(&self, id: i64, settings: &FeedSettings) -> Result<()> {
        let title = settings
            .custom_title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty());
        self.transaction(|conn| {
            let (old_title, old_folder): (Option<String>, Option<i64>) = conn
                .query_row(
                    "SELECT custom_title, folder_id FROM feed WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .unwrap_or_default();
            if old_title.as_deref() != title {
                queue_feed_edit(conn, "id = ?1", id, EDIT_TITLE)?;
            }
            if old_folder != settings.folder_id {
                queue_feed_edit(conn, "id = ?1", id, EDIT_FOLDER)?;
            }
            conn.execute(
                "UPDATE feed SET custom_title = ?2, folder_id = ?3, refresh_minutes = ?4,
                     load_images = ?5, retention_days = ?6, oldest_first = ?7,
                     full_article = ?8, notify = ?9
                 WHERE id = ?1",
                params![
                    id,
                    title,
                    settings.folder_id,
                    settings.refresh_minutes.map(|minutes| minutes as i64),
                    settings.load_images as i64,
                    settings.retention_days,
                    settings.oldest_first as i64,
                    settings.full_article as i64,
                    settings.notify as i64,
                ],
            )?;
            Ok(())
        })
    }

    /// Point a subscription at another address (R2.5), keeping its articles, name and settings.
    /// What the old address said about caching, errors and its schedule no longer applies.
    /// Returns `false`, changing nothing, when another subscription already has that address.
    pub fn set_feed_url(&self, id: i64, url: &str) -> Result<bool> {
        self.transaction(|tx| {
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT id FROM feed WHERE url = ?1 AND id != ?2",
                    params![url, id],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Ok(false);
            }
            tx.execute(
                "UPDATE feed SET url = ?2, etag = NULL, last_modified = NULL, body_hash = NULL,
                     hints_json = NULL, icon_url = NULL, next_fetch_at = 0, error_count = 0,
                     unchanged_streak = 0, last_error = NULL, http_status = NULL, dead = 0
                 WHERE id = ?1 AND url != ?2 AND mail_list IS NULL",
                params![id, url],
            )?;
            Ok(true)
        })
    }

    /// Move a feed into a folder, or out of every folder.
    pub fn set_feed_folder(&self, id: i64, folder_id: Option<i64>) -> Result<()> {
        self.transaction(|conn| {
            queue_feed_edit(conn, "id = ?1", id, EDIT_FOLDER)?;
            conn.execute(
                "UPDATE feed SET folder_id = ?2 WHERE id = ?1",
                params![id, folder_id],
            )?;
            Ok(())
        })
    }

    /// Unsubscribe, deleting its items (starred ones included: they belong to the feed). A
    /// removed default is remembered so it is never added back (R2.7).
    pub fn delete_feed(&self, id: i64, now: i64) -> Result<()> {
        let hashes = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT content_hash FROM feed_item WHERE feed_id = ?1 AND content_hash IS NOT NULL
                 UNION SELECT full_hash FROM feed_item WHERE feed_id = ?1 AND full_hash IS NOT NULL",
            )?;
            let hashes = statement
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(hashes)
        })?;
        self.transaction(|tx| {
            let default: Option<(String, i64)> = tx
                .query_row(
                    "SELECT url, is_default FROM feed WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((url, 1)) = default {
                tx.execute(
                    "INSERT OR REPLACE INTO feed_tombstone (url, removed_at) VALUES (?1, ?2)",
                    params![url, now],
                )?;
            }
            let remote: Option<String> = tx
                .query_row("SELECT remote_id FROM feed WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .optional()?
                .flatten();
            tx.execute(
                "DELETE FROM feed_service_op WHERE kind IN ('subscribe', 'edit') AND target = ?1",
                [id.to_string()],
            )?;
            if let Some(remote) = remote {
                queue_op(tx, "unsubscribe", &remote, 1)?;
            }
            tx.execute("DELETE FROM feed WHERE id = ?1", [id])?;
            Ok(())
        })?;
        self.forget_unreferenced_bodies(&hashes)
    }

    /// Default-feed URLs the user removed.
    pub fn feed_tombstones(&self) -> Result<Vec<String>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare("SELECT url FROM feed_tombstone")?;
            let rows = statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    // ----- fetching ------------------------------------------------------------------------

    /// Feeds due at `now`, soonest first. Dead feeds are never due. On battery a feed waits
    /// twice as long after its last fetch (R3.3).
    pub fn due_feeds(&self, now: i64, on_battery: bool, limit: u32) -> Result<Vec<DueFeed>> {
        self.feeds_for_fetch(
            &format!(
                "dead = 0 AND mail_list IS NULL AND remote_id IS NULL AND {} <= ?1",
                due_at(on_battery)
            ),
            Value::Integer(now),
            limit,
        )
    }

    /// One feed's fetch details, due or not (refresh now).
    pub fn due_feed(&self, id: i64) -> Result<Option<DueFeed>> {
        Ok(self
            .feeds_for_fetch(
                "id = ?1 AND mail_list IS NULL AND remote_id IS NULL",
                Value::Integer(id),
                1,
            )?
            .into_iter()
            .next())
    }

    fn feeds_for_fetch(&self, condition: &str, value: Value, limit: u32) -> Result<Vec<DueFeed>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT id, url, etag, last_modified, body_hash, next_fetch_at, error_count,
                        unchanged_streak, dead, hints_json, refresh_minutes
                 FROM feed WHERE {condition} ORDER BY next_fetch_at LIMIT ?2"
            ))?;
            let rows = statement
                .query_map(params![value, limit], |row| {
                    let hints: Option<String> = row.get(9)?;
                    Ok(DueFeed {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        etag: row.get(2)?,
                        last_modified: row.get(3)?,
                        body_hash: row.get(4)?,
                        state: FetchState {
                            next_fetch_at: row.get(5)?,
                            error_count: row.get::<_, i64>(6)? as u32,
                            unchanged_streak: row.get::<_, i64>(7)? as u32,
                            dead: row.get::<_, i64>(8)? != 0,
                        },
                        hints: hints
                            .and_then(|json| serde_json::from_str(&json).ok())
                            .unwrap_or_default(),
                        refresh_minutes: row.get::<_, Option<i64>>(10)?.map(|m| m as u32),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The earliest time any live feed is due, for the refresh loop's next wake-up.
    pub fn next_feed_due(&self, on_battery: bool) -> Result<Option<i64>> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                &format!(
                    "SELECT min({}) FROM feed
                     WHERE dead = 0 AND mail_list IS NULL AND remote_id IS NULL",
                    due_at(on_battery)
                ),
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// Make every live feed (or one) due now.
    pub fn make_feeds_due(&self, feed_id: Option<i64>) -> Result<()> {
        self.with_db(|conn| {
            match feed_id {
                Some(id) => conn.execute(
                    "UPDATE feed SET next_fetch_at = 0, dead = 0 WHERE id = ?1",
                    [id],
                )?,
                None => conn.execute("UPDATE feed SET next_fetch_at = 0 WHERE dead = 0", [])?,
            };
            Ok(())
        })
    }

    pub fn record_feed_fetch(&self, id: i64, record: &FetchRecord) -> Result<()> {
        let hints = record
            .hints
            .as_ref()
            .and_then(|hints| serde_json::to_string(hints).ok());
        self.transaction(|tx| {
            if let Some(url) = &record.moved_to {
                // Another subscription may already have that address; keep this one's URL then.
                let taken: Option<i64> = tx
                    .query_row("SELECT id FROM feed WHERE url = ?1 AND id != ?2", params![url, id], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if taken.is_none() {
                    tx.execute("UPDATE feed SET url = ?2 WHERE id = ?1", params![id, url])?;
                }
            }
            tx.execute(
                "UPDATE feed SET
                    last_fetch_at = ?2,
                    http_status = ?3,
                    last_error = ?4,
                    next_fetch_at = ?5,
                    error_count = ?6,
                    unchanged_streak = ?7,
                    dead = ?8,
                    etag = CASE WHEN ?4 IS NULL THEN COALESCE(?9, etag) ELSE etag END,
                    last_modified = CASE WHEN ?4 IS NULL THEN COALESCE(?10, last_modified) ELSE last_modified END,
                    body_hash = COALESCE(?11, body_hash),
                    hints_json = COALESCE(?12, hints_json),
                    title = COALESCE(?13, title),
                    site_url = COALESCE(?14, site_url),
                    description = COALESCE(?15, description),
                    icon_url = COALESCE(?16, icon_url),
                    last_success_at = CASE WHEN ?4 IS NULL THEN ?2 ELSE last_success_at END,
                    last_new_item_at = CASE WHEN ?17 THEN ?2 ELSE last_new_item_at END
                 WHERE id = ?1",
                params![
                    id,
                    record.now,
                    record.http_status,
                    record.error,
                    record.state.next_fetch_at,
                    record.state.error_count as i64,
                    record.state.unchanged_streak as i64,
                    record.state.dead as i64,
                    record.etag,
                    record.last_modified,
                    record.body_hash,
                    hints,
                    record.title,
                    record.site_url,
                    record.description,
                    record.icon_url,
                    record.had_new_items,
                ],
            )?;
            Ok(())
        })
    }

    /// Put an item's body in the cache: its hash, its plain text and its one-line summary.
    pub(super) fn keep_feed_body(
        &self,
        html: Option<&str>,
    ) -> Result<(Option<String>, Option<String>, Option<String>)> {
        Ok(match html {
            Some(html) if !html.trim().is_empty() => (
                Some(self.cache().put(html.as_bytes())?),
                Some(content::plain_text(html)),
                Some(content::summary_line(html, SUMMARY_CHARS)).filter(|s| !s.is_empty()),
            ),
            _ => (None, None, None),
        })
    }

    /// Store a fetch's items (R1.3). New keys are inserted unread; a known key whose content
    /// changed is replaced in place and keeps its read state, marked "Updated" if the feed says it
    /// was edited after the user read it. Every listed key is stamped as seen.
    pub fn apply_feed_items(
        &self,
        feed_id: i64,
        items: &[NewFeedItem],
        now: i64,
    ) -> Result<ApplyResult> {
        // Bodies go to the cache first: it is content-addressed, so a retry writes nothing new.
        let mut prepared = Vec::with_capacity(items.len());
        for item in items {
            let (hash, text, summary) = self.keep_feed_body(item.body_html.as_deref())?;
            prepared.push((item, hash, text, summary));
        }
        self.transaction(|tx| {
            let mut result = ApplyResult::default();
            for (item, hash, text, summary) in prepared {
                // An article that came from a feed service since disconnected: the site's own
                // copy takes its place, read state and all (R10.4).
                tx.execute(
                    "UPDATE OR IGNORE feed_item SET item_key = ?2 WHERE id = (
                         SELECT id FROM feed_item WHERE feed_id = ?1 AND link = ?3
                             AND substr(item_key, 1, 4) = ?4 LIMIT 1)",
                    params![feed_id, item.key, item.link, SERVICE_KEY],
                )?;
                let existing: Option<StoredItem> = tx
                    .query_row(
                        "SELECT id, content_hash, updated, read, title FROM feed_item
                         WHERE feed_id = ?1 AND item_key = ?2",
                        params![feed_id, item.key],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                    )
                    .optional()?;
                let enclosures = (!item.enclosures.is_empty())
                    .then(|| serde_json::to_string(&item.enclosures).ok())
                    .flatten();
                match existing {
                    None => {
                        tx.execute(
                            "INSERT INTO feed_item (feed_id, item_key, title, author, link, published,
                                 updated, summary, thumbnail_url, content_hash, body_text,
                                 enclosures_json, fetched_at, last_seen_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                            params![
                                feed_id,
                                item.key,
                                item.title,
                                item.author,
                                item.link,
                                item.published.unwrap_or(now),
                                item.updated,
                                summary,
                                item.thumbnail_url,
                                hash,
                                text,
                                enclosures,
                                now,
                            ],
                        )?;
                        result.new_items += 1;
                    }
                    Some((id, old_hash, old_updated, read, old_title))
                        if old_hash != hash || old_title != item.title =>
                    {
                        let edited_after_read = read != 0
                            && item.updated.is_some_and(|updated| {
                                old_updated.is_none_or(|old| updated > old)
                            });
                        tx.execute(
                            "UPDATE feed_item SET title = ?2, author = ?3, link = ?4, updated = ?5,
                                 summary = ?6, thumbnail_url = ?7, content_hash = ?8,
                                 body_text = ?9, enclosures_json = ?10, last_seen_at = ?11,
                                 updated_after_read = CASE WHEN ?12 THEN 1 ELSE updated_after_read END
                             WHERE id = ?1",
                            params![
                                id,
                                item.title,
                                item.author,
                                item.link,
                                item.updated,
                                summary,
                                item.thumbnail_url,
                                hash,
                                text,
                                enclosures,
                                now,
                                edited_after_read,
                            ],
                        )?;
                        result.updated_items += 1;
                    }
                    Some((id, ..)) => {
                        tx.execute(
                            "UPDATE feed_item SET last_seen_at = ?2 WHERE id = ?1",
                            params![id, now],
                        )?;
                    }
                }
            }
            Ok(result)
        })
        .and_then(|result| {
            if result.new_items > 0 {
                self.apply_mutes(Some((feed_id, now)), now)?;
            }
            Ok(result)
        })
    }

    // ----- reading -------------------------------------------------------------------------

    pub fn feed_items(&self, query: &FeedItemQuery, limit: u32) -> Result<Vec<FeedItemRow>> {
        let mut values = Vec::new();
        let scope = scope_sql(query.scope, &mut values);
        let mut sql = format!(
            "SELECT {ITEM_COLUMNS} FROM feed_item i JOIN feed f ON f.id = i.feed_id WHERE {scope}"
        );
        if query.unread_only || query.unread == Some(true) {
            // One feed is found by its own index, not by walking everything unread.
            sql.push_str(match query.scope {
                FeedScope::Feed(_) => " AND +i.read = 0",
                _ => " AND i.read = 0",
            });
        } else if query.unread == Some(false) {
            sql.push_str(" AND i.read = 1");
        }
        match query.starred {
            Some(true) => sql.push_str(" AND i.starred = 1"),
            Some(false) => sql.push_str(" AND i.starred = 0"),
            None => {}
        }
        // Muted items stay out of sight, except among the starred: starring one is a choice.
        if query.scope != FeedScope::Starred && query.starred != Some(true) {
            sql.push_str(" AND i.muted = 0");
        }
        for value in &query.from {
            let pattern = like_pattern(value);
            values.push(Value::Text(pattern.clone()));
            values.push(Value::Text(pattern));
            sql.push_str(
                " AND (COALESCE(f.custom_title, f.title, f.url) LIKE ? ESCAPE '\\' \
                 OR i.author LIKE ? ESCAPE '\\')",
            );
        }
        for value in &query.title {
            values.push(Value::Text(like_pattern(value)));
            sql.push_str(" AND i.title LIKE ? ESCAPE '\\'");
        }
        if let Some(source) = &query.source {
            let pattern = like_pattern(source);
            values.push(Value::Text(pattern.clone()));
            values.push(Value::Text(pattern));
            sql.push_str(
                " AND (COALESCE(f.custom_title, f.title, f.url) LIKE ? ESCAPE '\\' \
                 OR f.folder_id IN (SELECT id FROM feed_folder WHERE name LIKE ? ESCAPE '\\'))",
            );
        }
        if let Some(after) = query.after {
            values.push(Value::Integer(after));
            sql.push_str(" AND i.published >= ?");
        }
        if let Some(before) = query.before {
            values.push(Value::Integer(before));
            sql.push_str(" AND i.published < ?");
        }
        let terms: Vec<String> = query
            .terms
            .iter()
            .chain(&query.phrases)
            .filter(|term| term.chars().any(char::is_alphanumeric))
            .map(|term| quote_fts(term))
            .collect();
        if !terms.is_empty() {
            values.push(Value::Text(terms.join(" AND ")));
            sql.push_str(
                " AND i.id IN (SELECT rowid FROM feed_item_fts WHERE feed_item_fts MATCH ?)",
            );
        }
        sql.push_str(if query.oldest_first {
            " ORDER BY i.published ASC, i.id ASC"
        } else {
            " ORDER BY i.published DESC, i.id DESC"
        });
        values.push(Value::Integer(limit as i64));
        sql.push_str(" LIMIT ?");
        self.with_db(|conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(values), item_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn feed_item(&self, id: i64) -> Result<Option<FeedItemDetail>> {
        let found = self.with_db(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {ITEM_COLUMNS}, i.content_hash, i.enclosures_json, f.site_url,
                                f.load_images, i.full_hash, i.full_state, f.full_article, f.url,
                                f.icon_url, i.mail_message_id
                         FROM feed_item i JOIN feed f ON f.id = i.feed_id WHERE i.id = ?1"
                    ),
                    [id],
                    |row| {
                        Ok(DetailRow {
                            row: item_row(row)?,
                            hash: row.get(13)?,
                            enclosures: row.get(14)?,
                            site_url: row.get(15)?,
                            load_images: row.get::<_, i64>(16)? != 0,
                            full_hash: row.get(17)?,
                            full_state: row.get(18)?,
                            feed_full_article: row.get::<_, i64>(19)? != 0,
                            feed_url: row.get(20)?,
                            feed_icon_url: row.get(21)?,
                            mail_message_id: row.get(22)?,
                        })
                    },
                )
                .optional()?)
        })?;
        let Some(found) = found else {
            return Ok(None);
        };
        let read = |hash: Option<String>| -> Result<Option<String>> {
            Ok(match hash {
                Some(hash) => self
                    .cache()
                    .get(&hash)?
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                None => None,
            })
        };
        Ok(Some(FeedItemDetail {
            row: found.row,
            body_html: read(found.hash)?,
            enclosures: found
                .enclosures
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            site_url: found.site_url,
            load_images: found.load_images,
            full_html: read(found.full_hash)?,
            full_state: found
                .full_state
                .as_deref()
                .and_then(FullArticleState::parse),
            feed_full_article: found.feed_full_article,
            feed_url: found.feed_url,
            feed_icon_url: found.feed_icon_url,
            mail_message_id: found.mail_message_id,
        }))
    }

    pub fn feed_counts(&self, today_since: i64) -> Result<FeedCounts> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT
                    (SELECT count(*) FROM feed_item WHERE published >= ?1 AND read = 0 AND muted = 0),
                    (SELECT count(*) FROM feed_item WHERE read = 0 AND muted = 0),
                    (SELECT count(*) FROM feed_item WHERE starred = 1)",
                [today_since],
                |row| {
                    Ok(FeedCounts {
                        today: row.get(0)?,
                        unread: row.get(1)?,
                        starred: row.get(2)?,
                    })
                },
            )?)
        })
    }

    /// Mark items read or unread. Reading clears the "Updated" marker.
    pub fn set_feed_items_read(&self, ids: &[i64], read: bool, now: i64) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.transaction(|tx| {
            let mut statement = tx.prepare(
                "UPDATE feed_item SET read = ?2, read_at = CASE WHEN ?2 THEN ?3 ELSE NULL END,
                     updated_after_read = CASE WHEN ?2 THEN updated_after_read ELSE 0 END
                 WHERE id = ?1",
            )?;
            let mut queue = tx.prepare(
                "INSERT OR REPLACE INTO feed_service_op (kind, target, value)
                 SELECT 'read', remote_id, ?2 FROM feed_item
                 WHERE id = ?1 AND remote_id IS NOT NULL AND read != ?2",
            )?;
            for id in ids {
                queue.execute(params![id, read])?;
                statement.execute(params![id, read, now])?;
            }
            Ok(())
        })
    }

    pub fn set_feed_item_starred(&self, id: i64, starred: bool) -> Result<()> {
        self.transaction(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO feed_service_op (kind, target, value)
                 SELECT 'star', remote_id, ?2 FROM feed_item
                 WHERE id = ?1 AND remote_id IS NOT NULL AND starred != ?2",
                params![id, starred],
            )?;
            conn.execute(
                "UPDATE feed_item SET starred = ?2 WHERE id = ?1",
                params![id, starred],
            )?;
            Ok(())
        })
    }

    /// The unread items in a scope, optionally only those published before `before` (R4.4's
    /// "older than a day / a week"). The caller marks them and keeps the list for undo.
    pub fn unread_feed_item_ids(&self, scope: FeedScope, before: Option<i64>) -> Result<Vec<i64>> {
        let mut values = Vec::new();
        let scope = scope_sql(scope, &mut values);
        let mut sql = format!(
            "SELECT i.id FROM feed_item i JOIN feed f ON f.id = i.feed_id WHERE {scope} AND i.read = 0"
        );
        if let Some(before) = before {
            values.push(Value::Integer(before));
            sql.push_str(" AND i.published < ?");
        }
        self.with_db(|conn| {
            let mut statement = conn.prepare(&sql)?;
            let ids = statement
                .query_map(rusqlite::params_from_iter(values), |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        })
    }

    // ----- retention -----------------------------------------------------------------------

    /// Prune read, unstarred items past their feed's retention, and cap each feed (R11.5). Only
    /// items the feed no longer lists are removed, so nothing comes back as new. Returns how many
    /// items went.
    pub fn prune_feed_items(&self, now: i64) -> Result<usize> {
        let cutoff_seen = now - UNLISTED_GRACE;
        let (removed, hashes) = self.transaction(|tx| {
            let mut statement = tx.prepare(
                "SELECT i.id, i.content_hash, i.full_hash FROM feed_item i JOIN feed f ON f.id = i.feed_id
                 WHERE i.starred = 0 AND i.last_seen_at < ?1 AND (
                     (i.read = 1 AND COALESCE(i.read_at, i.fetched_at)
                         < ?2 - COALESCE(f.retention_days, ?3) * 86400)
                     OR i.id IN (
                         SELECT id FROM feed_item j WHERE j.feed_id = i.feed_id AND j.starred = 0
                         ORDER BY j.published DESC LIMIT -1 OFFSET ?4))",
            )?;
            let doomed = statement
                .query_map(
                    params![cutoff_seen, now, DEFAULT_RETENTION_DAYS, PER_FEED_CAP],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let mut delete = tx.prepare("DELETE FROM feed_item WHERE id = ?1")?;
            for (id, ..) in &doomed {
                delete.execute([id])?;
            }
            let hashes: Vec<String> = doomed
                .iter()
                .flat_map(|(_, body, full)| [body.clone(), full.clone()])
                .flatten()
                .collect();
            Ok((doomed.len(), hashes))
        })?;
        self.forget_unreferenced_bodies(&hashes)?;
        Ok(removed)
    }

    /// Remove cached bodies no item points at any more.
    fn forget_unreferenced_bodies(&self, hashes: &[String]) -> Result<()> {
        for hash in hashes {
            let used: bool = self.with_db(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM feed_item WHERE content_hash = ?1 OR full_hash = ?1 LIMIT 1",
                        [hash],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })?;
            if !used {
                let _ = self.cache().remove(hash);
            }
        }
        Ok(())
    }

    // ----- full articles (R5) --------------------------------------------------------------

    /// Store what extracting an item's article produced. Its text replaces the feed's excerpt in
    /// the search index, so the full article is searchable offline.
    pub fn set_feed_item_full(
        &self,
        id: i64,
        html: Option<&str>,
        state: FullArticleState,
    ) -> Result<()> {
        let (hash, text) = match html.filter(|html| !html.trim().is_empty()) {
            Some(html) => (
                Some(self.cache().put(html.as_bytes())?),
                Some(content::plain_text(html)),
            ),
            None => (None, None),
        };
        let old: Option<String> = self.with_db(|conn| {
            let old = conn
                .query_row(
                    "SELECT full_hash FROM feed_item WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            conn.execute(
                "UPDATE feed_item SET full_hash = ?2, full_state = ?3,
                     body_text = COALESCE(?4, body_text)
                 WHERE id = ?1",
                params![id, hash, state.as_str(), text],
            )?;
            Ok(old)
        })?;
        match old {
            Some(old) if Some(&old) != hash.as_ref() => self.forget_unreferenced_bodies(&[old]),
            _ => Ok(()),
        }
    }

    /// New items in feeds set to always load the full article, not yet tried, newest first.
    pub fn pending_full_articles(&self, limit: u32) -> Result<Vec<FullArticleJob>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT i.id, i.link, f.url FROM feed_item i JOIN feed f ON f.id = i.feed_id
                 WHERE f.full_article = 1 AND i.full_state IS NULL AND i.link IS NOT NULL
                   AND i.muted = 0
                 ORDER BY i.published DESC LIMIT ?1",
            )?;
            let rows = statement
                .query_map([limit], |row| {
                    Ok(FullArticleJob {
                        id: row.get(0)?,
                        link: row.get(1)?,
                        feed_url: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The link and feed address of one item, for extracting it now.
    pub fn full_article_job(&self, id: i64) -> Result<Option<FullArticleJob>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT i.id, i.link, f.url FROM feed_item i JOIN feed f ON f.id = i.feed_id
                     WHERE i.id = ?1 AND i.link IS NOT NULL",
                    [id],
                    |row| {
                        Ok(FullArticleJob {
                            id: row.get(0)?,
                            link: row.get(1)?,
                            feed_url: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    // ----- notifications (R7.1) ------------------------------------------------------------

    /// Unread, unmuted items fetched since `since` in feeds that notify, newest first.
    pub fn feed_items_to_notify(&self, since: i64, limit: u32) -> Result<Vec<FeedItemRow>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {ITEM_COLUMNS} FROM feed_item i JOIN feed f ON f.id = i.feed_id
                 WHERE f.notify = 1 AND i.fetched_at >= ?1 AND i.read = 0 AND i.muted = 0
                 ORDER BY i.published DESC LIMIT ?2"
            ))?;
            let rows = statement
                .query_map(params![since, limit], item_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    // ----- muted phrases (R6.2) ------------------------------------------------------------

    pub fn feed_mutes(&self) -> Result<Vec<FeedMute>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, feed_id, phrase, action FROM feed_mute
                 ORDER BY feed_id IS NOT NULL, phrase COLLATE NOCASE",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok(FeedMute {
                        id: row.get(0)?,
                        feed_id: row.get(1)?,
                        phrase: row.get(2)?,
                        action: MuteAction::parse(&row.get::<_, String>(3)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Mute a phrase, for every feed (`None`) or one, and apply it to the items already here:
    /// hidden ones disappear, and unread ones are marked read. A phrase already muted in the
    /// same place has its action changed instead.
    pub fn add_feed_mute(
        &self,
        feed_id: Option<i64>,
        phrase: &str,
        action: MuteAction,
        now: i64,
    ) -> Result<i64> {
        let phrase = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
        if !phrase.chars().any(char::is_alphanumeric) {
            return Err(anyhow!("a muted phrase needs a word in it"));
        }
        let id = self.with_db(|conn| {
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT id FROM feed_mute WHERE feed_id IS ?1 AND phrase = ?2 COLLATE NOCASE",
                    params![feed_id, phrase],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(match existing {
                Some(id) => {
                    conn.execute(
                        "UPDATE feed_mute SET action = ?2 WHERE id = ?1",
                        params![id, action.as_str()],
                    )?;
                    id
                }
                None => {
                    conn.execute(
                        "INSERT INTO feed_mute (feed_id, phrase, action, created_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![feed_id, phrase, action.as_str(), now],
                    )?;
                    conn.last_insert_rowid()
                }
            })
        })?;
        self.recompute_mutes(now)?;
        Ok(id)
    }

    /// Unmute. Items it hid come back; items it marked read stay read.
    pub fn remove_feed_mute(&self, id: i64, now: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM feed_mute WHERE id = ?1", [id])?;
            Ok(())
        })?;
        self.recompute_mutes(now)
    }

    fn recompute_mutes(&self, now: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("UPDATE feed_item SET muted = 0 WHERE muted = 1", [])?;
            Ok(())
        })?;
        self.apply_mutes(None, now)
    }

    /// Apply every muted phrase, to the items one fetch just added (`(feed, fetched_at)`) or to
    /// every item. Matching goes through the search index, so it is by whole words: muting "AI"
    /// does not hide "said". Starred items are never marked read by a mute.
    pub(super) fn apply_mutes(&self, fresh: Option<(i64, i64)>, now: i64) -> Result<()> {
        let mutes = self.feed_mutes()?;
        if mutes.is_empty() {
            return Ok(());
        }
        self.transaction(|tx| {
            for mute in &mutes {
                let mut values = vec![Value::Text(format!(
                    "{{title body_text}} : {}",
                    quote_fts(&mute.phrase)
                ))];
                let change = match mute.action {
                    MuteAction::Hide => "UPDATE feed_item SET muted = 1",
                    MuteAction::MarkRead => {
                        values.push(Value::Integer(now));
                        "UPDATE feed_item SET read = 1, read_at = ?2"
                    }
                };
                let mut sql = String::from(
                    " WHERE id IN (SELECT rowid FROM feed_item_fts WHERE feed_item_fts MATCH ?1)",
                );
                if mute.action == MuteAction::MarkRead {
                    sql.push_str(" AND read = 0 AND starred = 0");
                }
                if let Some(feed_id) = mute.feed_id {
                    values.push(Value::Integer(feed_id));
                    sql.push_str(&format!(" AND feed_id = ?{}", values.len()));
                }
                if let Some((feed_id, fetched_at)) = fresh {
                    values.push(Value::Integer(feed_id));
                    sql.push_str(&format!(" AND feed_id = ?{}", values.len()));
                    values.push(Value::Integer(fetched_at));
                    sql.push_str(&format!(" AND fetched_at = ?{}", values.len()));
                }
                if mute.action == MuteAction::MarkRead {
                    // A feed service hears about it too, or its next sync would undo it.
                    tx.execute(
                        &format!(
                            "INSERT OR REPLACE INTO feed_service_op (kind, target, value)
                             SELECT 'read', remote_id, 1 FROM feed_item {sql}
                                 AND remote_id IS NOT NULL AND ?2 IS NOT NULL"
                        ),
                        rusqlite::params_from_iter(values.clone()),
                    )?;
                }
                tx.execute(
                    &format!("{change}{sql}"),
                    rusqlite::params_from_iter(values),
                )?;
            }
            Ok(())
        })
    }

    /// Rows and bytes Feeds holds, for Settings → Advanced.
    pub fn feed_item_count(&self) -> Result<i64> {
        self.with_db(|conn| {
            Ok(conn.query_row("SELECT count(*) FROM feed_item", [], |row| row.get(0))?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_806_400;

    fn store() -> Store {
        let dir = std::env::temp_dir().join(format!(
            "snail-feeds-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = crate::paths::Paths {
            config: dir.join("config"),
            cache: dir.join("cache"),
            log: dir.join("log"),
        };
        Store::open(&paths).unwrap()
    }

    fn item(key: &str, title: &str, published: i64, body: &str) -> NewFeedItem {
        NewFeedItem {
            key: key.into(),
            title: Some(title.into()),
            published: Some(published),
            body_html: Some(body.into()),
            link: Some(format!("https://news.test/{key}")),
            ..Default::default()
        }
    }

    fn subscribe(store: &Store, url: &str, folder: Option<&str>) -> i64 {
        store
            .insert_feed(
                &NewFeed {
                    url: url.into(),
                    folder: folder.map(str::to_string),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap()
            .0
    }

    #[test]
    fn subscribing_twice_returns_the_same_feed() {
        let store = store();
        let (id, created) = store
            .insert_feed(
                &NewFeed {
                    url: "https://a.test/rss".into(),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        assert!(created);
        let (again, created) = store
            .insert_feed(
                &NewFeed {
                    url: "https://a.test/rss".into(),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        assert_eq!((again, created), (id, false));
        let feeds = store.feeds().unwrap();
        assert_eq!(feeds.len(), 1);
        assert_eq!(feeds[0].title, "a.test", "untitled feeds show their host");
    }

    #[test]
    fn items_are_new_once_and_updates_keep_read_state() {
        let store = store();
        let feed = subscribe(&store, "https://news.test/rss", None);
        let first = store
            .apply_feed_items(
                feed,
                &[
                    item("1", "One", NOW - 60, "<p>one</p>"),
                    item("2", "Two", NOW, "<p>two</p>"),
                ],
                NOW,
            )
            .unwrap();
        assert_eq!(first.new_items, 2);
        let again = store
            .apply_feed_items(feed, &[item("1", "One", NOW - 60, "<p>one</p>")], NOW + 1)
            .unwrap();
        assert_eq!(again, ApplyResult::default(), "nothing changed");

        let rows = store
            .feed_items(&FeedItemQuery::new(FeedScope::Feed(feed)), 10)
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r.title.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["Two", "One"]
        );
        let one = rows[1].id;
        store.set_feed_items_read(&[one], true, NOW + 2).unwrap();

        let mut edited = item("1", "One (corrected)", NOW - 60, "<p>one, fixed</p>");
        edited.updated = Some(NOW + 3);
        let changed = store.apply_feed_items(feed, &[edited], NOW + 4).unwrap();
        assert_eq!(changed.updated_items, 1);
        let detail = store.feed_item(one).unwrap().unwrap();
        assert!(detail.row.read, "an edit does not make it unread");
        assert!(detail.row.updated_after_read);
        assert_eq!(detail.body_html.as_deref(), Some("<p>one, fixed</p>"));
        assert_eq!(detail.row.summary.as_deref(), Some("one, fixed"));
    }

    #[test]
    fn scopes_counts_and_search() {
        let store = store();
        let tech = subscribe(&store, "https://tech.test/rss", Some("Tech"));
        let news = subscribe(&store, "https://news.test/rss", None);
        store
            .apply_feed_items(
                tech,
                &[item(
                    "t1",
                    "Rust 2.0 released",
                    NOW - 3600,
                    "<p>compilers</p>",
                )],
                NOW,
            )
            .unwrap();
        store
            .apply_feed_items(
                news,
                &[item(
                    "n1",
                    "Election night",
                    NOW - 3 * 86_400,
                    "<p>votes</p>",
                )],
                NOW,
            )
            .unwrap();
        let counts = store.feed_counts(NOW - 86_400).unwrap();
        assert_eq!(
            counts,
            FeedCounts {
                today: 1,
                unread: 2,
                starred: 0
            }
        );

        let folder = store.feed_folders().unwrap()[0].id;
        let in_folder = store
            .feed_items(&FeedItemQuery::new(FeedScope::Folder(folder)), 10)
            .unwrap();
        assert_eq!(in_folder.len(), 1);
        assert_eq!(in_folder[0].feed_title, "tech.test");

        let mut search = FeedItemQuery::new(FeedScope::All);
        search.terms = vec!["compilers".into()];
        let hits = store.feed_items(&search, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title.as_deref(), Some("Rust 2.0 released"));

        store.set_feed_item_starred(hits[0].id, true).unwrap();
        let ids = store
            .unread_feed_item_ids(FeedScope::AllUnread, None)
            .unwrap();
        assert_eq!(ids.len(), 2);
        let old = store
            .unread_feed_item_ids(FeedScope::AllUnread, Some(NOW - 86_400))
            .unwrap();
        assert_eq!(old.len(), 1, "only the item older than a day");
        store.set_feed_items_read(&ids, true, NOW).unwrap();
        assert_eq!(
            store.feed_counts(NOW - 86_400).unwrap(),
            FeedCounts {
                today: 0,
                unread: 0,
                starred: 1
            }
        );
        assert_eq!(
            store.feeds().unwrap().iter().map(|f| f.unread).sum::<i64>(),
            0
        );
    }

    #[test]
    fn removed_defaults_are_remembered_and_bodies_cleaned_up() {
        let store = store();
        let (id, _) = store
            .insert_feed(
                &NewFeed {
                    url: "https://bbc.test/rss".into(),
                    is_default: true,
                    folder: Some("News".into()),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        store
            .apply_feed_items(
                id,
                &[item("1", "Unique body", NOW, "<p>only here 81723</p>")],
                NOW,
            )
            .unwrap();
        let hash = crate::cache::hash_bytes(b"<p>only here 81723</p>");
        assert!(store.cache().get(&hash).unwrap().is_some());
        store.delete_feed(id, NOW).unwrap();
        assert_eq!(store.feed_tombstones().unwrap(), ["https://bbc.test/rss"]);
        assert!(store.cache().get(&hash).unwrap().is_none());
        assert!(
            store
                .feed_items(&FeedItemQuery::new(FeedScope::All), 10)
                .unwrap()
                .is_empty()
        );
        // Subscribing by hand lifts it.
        subscribe(&store, "https://bbc.test/rss", None);
        assert!(store.feed_tombstones().unwrap().is_empty());
    }

    #[test]
    fn fetch_records_move_feeds_and_due_lists_follow_the_schedule() {
        let store = store();
        let id = subscribe(&store, "http://old.test/rss", None);
        assert_eq!(
            store.due_feeds(NOW, false, 10).unwrap().len(),
            1,
            "a new feed is due at once"
        );
        store
            .record_feed_fetch(
                id,
                &FetchRecord {
                    now: NOW,
                    moved_to: Some("https://new.test/rss".into()),
                    etag: Some("\"abc\"".into()),
                    title: Some("New Title".into()),
                    state: FetchState {
                        next_fetch_at: NOW + 1800,
                        ..Default::default()
                    },
                    hints: Some(ScheduleHints {
                        ttl_minutes: Some(60),
                        ..Default::default()
                    }),
                    had_new_items: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.due_feeds(NOW, false, 10).unwrap().is_empty());
        let due = store.due_feeds(NOW + 1800, false, 10).unwrap();
        assert_eq!(due[0].url, "https://new.test/rss");
        assert_eq!(due[0].etag.as_deref(), Some("\"abc\""));
        assert_eq!(due[0].hints.ttl_minutes, Some(60));
        let row = store.feed(id).unwrap().unwrap();
        assert_eq!(row.title, "New Title");
        assert_eq!(row.last_success_at, Some(NOW));
        assert_eq!(store.next_feed_due(false).unwrap(), Some(NOW + 1800));

        // On battery the half hour becomes an hour, but asking for a refresh still works.
        assert!(store.due_feeds(NOW + 3599, true, 10).unwrap().is_empty());
        assert_eq!(store.due_feeds(NOW + 3600, true, 10).unwrap().len(), 1);
        assert_eq!(store.next_feed_due(true).unwrap(), Some(NOW + 3600));

        // A failure keeps the validators and records the error.
        store
            .record_feed_fetch(
                id,
                &FetchRecord {
                    now: NOW + 2000,
                    error: Some("timed out".into()),
                    etag: Some("ignored".into()),
                    state: FetchState {
                        next_fetch_at: NOW + 2300,
                        error_count: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
        let row = store.feed(id).unwrap().unwrap();
        assert_eq!(row.last_error.as_deref(), Some("timed out"));
        assert_eq!(row.last_success_at, Some(NOW));
        assert_eq!(
            store.due_feed(id).unwrap().unwrap().etag.as_deref(),
            Some("\"abc\"")
        );
    }

    #[test]
    fn pruning_keeps_starred_unread_and_still_listed_items() {
        let store = store();
        let feed = subscribe(&store, "https://news.test/rss", None);
        let old = NOW - 90 * 86_400;
        store
            .apply_feed_items(
                feed,
                &[
                    item("read", "a", old, "<p>a</p>"),
                    item("starred", "b", old, "<p>b</p>"),
                    item("unread", "c", old, "<p>c</p>"),
                    item("listed", "d", old, "<p>d</p>"),
                ],
                old,
            )
            .unwrap();
        let rows = store
            .feed_items(&FeedItemQuery::new(FeedScope::Feed(feed)), 10)
            .unwrap();
        let id = |key: &str| {
            rows.iter()
                .find(|r| r.link.as_deref() == Some(&format!("https://news.test/{key}")))
                .unwrap()
                .id
        };
        store
            .set_feed_items_read(&[id("read"), id("starred"), id("listed")], true, old)
            .unwrap();
        store.set_feed_item_starred(id("starred"), true).unwrap();
        // "listed" is still in the feed today.
        store
            .apply_feed_items(feed, &[item("listed", "d", old, "<p>d</p>")], NOW)
            .unwrap();

        assert_eq!(store.prune_feed_items(NOW).unwrap(), 1);
        let (articles, text) = store.feed_storage().unwrap();
        assert_eq!((articles, text.objects, text.missing), (3, 3, 0));
        let left: Vec<_> = store
            .feed_items(&FeedItemQuery::new(FeedScope::Feed(feed)), 10)
            .unwrap()
            .into_iter()
            .map(|row| row.link.unwrap())
            .collect();
        assert_eq!(left.len(), 3);
        assert!(!left.contains(&"https://news.test/read".to_string()));
    }

    #[test]
    fn search_filters_narrow_by_feed_author_title_state_and_date() {
        let store = store();
        let tech = subscribe(&store, "https://tech.test/rss", Some("Tech"));
        let news = subscribe(&store, "https://news.test/rss", None);
        let mut by_ada = item("t1", "Rust 2.0 released", NOW - 3600, "<p>compilers</p>");
        by_ada.author = Some("Ada".into());
        store
            .apply_feed_items(
                tech,
                &[by_ada, item("t2", "Go news", NOW - 7200, "<p>gophers</p>")],
                NOW,
            )
            .unwrap();
        store
            .apply_feed_items(
                news,
                &[item(
                    "n1",
                    "Election night",
                    NOW - 3 * 86_400,
                    "<p>votes</p>",
                )],
                NOW,
            )
            .unwrap();
        let ids = |query: &FeedItemQuery| -> Vec<String> {
            store
                .feed_items(query, 10)
                .unwrap()
                .into_iter()
                .filter_map(|row| row.title)
                .collect()
        };

        let mut query = FeedItemQuery::new(FeedScope::All);
        query.from = vec!["ada".into()];
        assert_eq!(
            ids(&query),
            ["Rust 2.0 released"],
            "from: matches the author"
        );
        query.from = vec!["news.test".into()];
        assert_eq!(ids(&query), ["Election night"], "from: matches the feed");

        let mut query = FeedItemQuery::new(FeedScope::All);
        query.source = Some("tech".into());
        assert_eq!(ids(&query).len(), 2, "in: matches the folder");

        let mut query = FeedItemQuery::new(FeedScope::All);
        query.title = vec!["night".into()];
        assert_eq!(ids(&query), ["Election night"]);

        let mut query = FeedItemQuery::new(FeedScope::All);
        query.after = Some(NOW - 86_400);
        assert_eq!(ids(&query).len(), 2);
        query.after = None;
        query.before = Some(NOW - 86_400);
        assert_eq!(ids(&query), ["Election night"]);

        let first = store
            .feed_items(&FeedItemQuery::new(FeedScope::All), 10)
            .unwrap()[0]
            .id;
        store.set_feed_item_starred(first, true).unwrap();
        let mut query = FeedItemQuery::new(FeedScope::All);
        query.starred = Some(true);
        assert_eq!(store.feed_items(&query, 10).unwrap().len(), 1);
        query.starred = None;
        query.phrases = vec!["Rust 2.0".into()];
        assert_eq!(ids(&query), ["Rust 2.0 released"]);
    }

    #[test]
    fn muted_phrases_hide_or_mark_read_by_whole_words() {
        let store = store();
        let feed = subscribe(&store, "https://news.test/rss", None);
        store
            .apply_feed_items(
                feed,
                &[
                    item(
                        "a",
                        "Football: late winner",
                        NOW - 60,
                        "<p>match report</p>",
                    ),
                    item("b", "What she said", NOW - 120, "<p>an interview</p>"),
                    item("c", "AI chips", NOW - 180, "<p>silicon</p>"),
                ],
                NOW,
            )
            .unwrap();
        let visible = |store: &Store| -> Vec<String> {
            store
                .feed_items(&FeedItemQuery::new(FeedScope::All), 10)
                .unwrap()
                .into_iter()
                .filter_map(|row| row.title)
                .collect()
        };
        let hide = store
            .add_feed_mute(None, "football", MuteAction::Hide, NOW)
            .unwrap();
        assert_eq!(visible(&store), ["What she said", "AI chips"]);
        assert_eq!(
            store.feed_counts(0).unwrap().unread,
            2,
            "hidden items are not counted"
        );

        store
            .add_feed_mute(Some(feed), "AI", MuteAction::MarkRead, NOW)
            .unwrap();
        let rows = store
            .feed_items(&FeedItemQuery::new(FeedScope::All), 10)
            .unwrap();
        assert!(!rows[0].read, "\"said\" is not the word \"AI\"");
        assert!(rows[1].read);

        // A later fetch is muted as it arrives.
        store
            .apply_feed_items(
                feed,
                &[item("d", "More football", NOW, "<p>goals</p>")],
                NOW + 60,
            )
            .unwrap();
        assert_eq!(visible(&store).len(), 2);

        store.remove_feed_mute(hide, NOW).unwrap();
        assert_eq!(
            visible(&store).len(),
            4,
            "unmuting brings hidden items back"
        );
        assert_eq!(store.feed_mutes().unwrap().len(), 1);
    }

    #[test]
    fn a_full_article_replaces_the_excerpt_in_search_and_is_kept_with_the_item() {
        let store = store();
        let feed = subscribe(&store, "https://news.test/rss", None);
        store
            .apply_feed_items(feed, &[item("a", "Short", NOW, "<p>teaser only</p>")], NOW)
            .unwrap();
        let id = store
            .feed_items(&FeedItemQuery::new(FeedScope::All), 1)
            .unwrap()[0]
            .id;
        let mut settings = FeedSettings {
            custom_title: None,
            folder_id: None,
            refresh_minutes: None,
            load_images: true,
            retention_days: None,
            oldest_first: false,
            full_article: true,
            notify: true,
        };
        store.set_feed_settings(feed, &settings).unwrap();
        assert_eq!(store.pending_full_articles(10).unwrap().len(), 1);

        store
            .set_feed_item_full(
                id,
                Some("<p>The whole story about volcanoes.</p>"),
                FullArticleState::Ok,
            )
            .unwrap();
        assert!(store.pending_full_articles(10).unwrap().is_empty());
        let detail = store.feed_item(id).unwrap().unwrap();
        assert_eq!(detail.full_state, Some(FullArticleState::Ok));
        assert!(detail.full_html.unwrap().contains("volcanoes"));
        let mut search = FeedItemQuery::new(FeedScope::All);
        search.terms = vec!["volcanoes".into()];
        assert_eq!(store.feed_items(&search, 10).unwrap().len(), 1);

        assert_eq!(store.feed_items_to_notify(NOW, 10).unwrap().len(), 1);
        settings.notify = false;
        store.set_feed_settings(feed, &settings).unwrap();
        assert!(store.feed_items_to_notify(NOW, 10).unwrap().is_empty());
    }

    #[test]
    fn changing_the_address_keeps_articles_and_starts_fetching_afresh() {
        let store = store();
        let add = |url: &str| {
            let feed = NewFeed {
                url: url.into(),
                ..Default::default()
            };
            store.insert_feed(&feed, NOW).unwrap().0
        };
        let id = add("https://old.example/rss");
        add("https://taken.example/rss");
        let article = NewFeedItem {
            key: "1".into(),
            title: Some("Kept".into()),
            ..Default::default()
        };
        store.apply_feed_items(id, &[article], NOW).unwrap();
        let fetched = FetchRecord {
            now: NOW,
            etag: Some("abc".into()),
            state: FetchState {
                next_fetch_at: NOW + 9000,
                dead: true,
                ..Default::default()
            },
            ..Default::default()
        };
        store.record_feed_fetch(id, &fetched).unwrap();

        assert!(!store.set_feed_url(id, "https://taken.example/rss").unwrap());
        assert_eq!(
            store.feed(id).unwrap().unwrap().url,
            "https://old.example/rss"
        );
        assert!(store.set_feed_url(id, "https://new.example/rss").unwrap());
        let due = store.due_feed(id).unwrap().unwrap();
        assert_eq!(due.url, "https://new.example/rss");
        assert_eq!(due.etag, None);
        assert!(!due.state.dead);
        assert_eq!(due.state.next_fetch_at, 0);
        let query = FeedItemQuery::new(FeedScope::Feed(id));
        assert_eq!(store.feed_items(&query, 10).unwrap().len(), 1);
    }
}
