//! Feed subscriptions, items and their fetch state (backlog-rss R1.2–R1.4, R3, R4.4, R11.5).

use anyhow::{Result, anyhow};
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Row, params};

use super::{Store, quote_fts};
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedItemQuery {
    pub scope: FeedScope,
    pub unread_only: bool,
    pub oldest_first: bool,
    /// Full-text terms, all of which must match.
    pub terms: Vec<String>,
}

impl FeedItemQuery {
    pub fn new(scope: FeedScope) -> Self {
        Self {
            scope,
            unread_only: false,
            oldest_first: false,
            terms: Vec::new(),
        }
    }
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

/// What storing a fetch's items changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplyResult {
    pub new_items: usize,
    pub updated_items: usize,
}

const FEED_COLUMNS: &str = "f.id, f.url, f.site_url, f.title, f.custom_title, f.icon_url, \
    f.folder_id, (SELECT count(*) FROM feed_item i WHERE i.feed_id = f.id AND i.read = 0), \
    f.refresh_minutes, f.load_images, f.retention_days, f.oldest_first, f.is_default, \
    f.last_fetch_at, f.last_success_at, f.last_new_item_at, f.last_error, f.http_status, \
    f.error_count, f.dead, f.next_fetch_at";

const ITEM_COLUMNS: &str = "i.id, i.feed_id, COALESCE(f.custom_title, f.title, f.url), i.title, \
    i.author, i.link, i.published, i.summary, i.thumbnail_url, i.read, i.starred, \
    i.updated_after_read, i.enclosures_json IS NOT NULL";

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
        self.with_db(|conn| {
            conn.execute(
                "UPDATE feed_folder SET name = ?2 WHERE id = ?1",
                params![id, name],
            )?;
            Ok(())
        })
    }

    /// Delete a folder; its feeds stay, outside any folder.
    pub fn delete_feed_folder(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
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
        self.with_db(|conn| {
            conn.execute(
                "UPDATE feed SET custom_title = ?2, folder_id = ?3, refresh_minutes = ?4,
                     load_images = ?5, retention_days = ?6, oldest_first = ?7
                 WHERE id = ?1",
                params![
                    id,
                    settings
                        .custom_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| !title.is_empty()),
                    settings.folder_id,
                    settings.refresh_minutes.map(|minutes| minutes as i64),
                    settings.load_images as i64,
                    settings.retention_days,
                    settings.oldest_first as i64,
                ],
            )?;
            Ok(())
        })
    }

    /// Move a feed into a folder, or out of every folder.
    pub fn set_feed_folder(&self, id: i64, folder_id: Option<i64>) -> Result<()> {
        self.with_db(|conn| {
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
                "SELECT DISTINCT content_hash FROM feed_item WHERE feed_id = ?1 AND content_hash IS NOT NULL",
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

    /// Feeds due at `now`, soonest first. Dead feeds are never due.
    pub fn due_feeds(&self, now: i64, limit: u32) -> Result<Vec<DueFeed>> {
        self.feeds_for_fetch(
            "dead = 0 AND next_fetch_at <= ?1",
            Value::Integer(now),
            limit,
        )
    }

    /// One feed's fetch details, due or not (refresh now).
    pub fn due_feed(&self, id: i64) -> Result<Option<DueFeed>> {
        Ok(self
            .feeds_for_fetch("id = ?1", Value::Integer(id), 1)?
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
    pub fn next_feed_due(&self) -> Result<Option<i64>> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT min(next_fetch_at) FROM feed WHERE dead = 0",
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
            let (hash, text, summary) = match item.body_html.as_deref() {
                Some(html) if !html.trim().is_empty() => (
                    Some(self.cache().put(html.as_bytes())?),
                    Some(content::plain_text(html)),
                    Some(content::summary_line(html, SUMMARY_CHARS)).filter(|s| !s.is_empty()),
                ),
                _ => (None, None, None),
            };
            prepared.push((item, hash, text, summary));
        }
        self.transaction(|tx| {
            let mut result = ApplyResult::default();
            for (item, hash, text, summary) in prepared {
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
    }

    // ----- reading -------------------------------------------------------------------------

    pub fn feed_items(&self, query: &FeedItemQuery, limit: u32) -> Result<Vec<FeedItemRow>> {
        let mut values = Vec::new();
        let scope = scope_sql(query.scope, &mut values);
        let mut sql = format!(
            "SELECT {ITEM_COLUMNS} FROM feed_item i JOIN feed f ON f.id = i.feed_id WHERE {scope}"
        );
        if query.unread_only {
            sql.push_str(" AND i.read = 0");
        }
        let terms: Vec<String> = query
            .terms
            .iter()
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
                        "SELECT {ITEM_COLUMNS}, i.content_hash, i.enclosures_json, f.site_url, f.load_images
                         FROM feed_item i JOIN feed f ON f.id = i.feed_id WHERE i.id = ?1"
                    ),
                    [id],
                    |row| {
                        Ok((
                            item_row(row)?,
                            row.get::<_, Option<String>>(13)?,
                            row.get::<_, Option<String>>(14)?,
                            row.get::<_, Option<String>>(15)?,
                            row.get::<_, i64>(16)? != 0,
                        ))
                    },
                )
                .optional()?)
        })?;
        let Some((row, hash, enclosures, site_url, load_images)) = found else {
            return Ok(None);
        };
        let body_html = match hash {
            Some(hash) => self
                .cache()
                .get(&hash)?
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            None => None,
        };
        Ok(Some(FeedItemDetail {
            row,
            body_html,
            enclosures: enclosures
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            site_url,
            load_images,
        }))
    }

    pub fn feed_counts(&self, today_since: i64) -> Result<FeedCounts> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT
                    (SELECT count(*) FROM feed_item WHERE published >= ?1 AND read = 0),
                    (SELECT count(*) FROM feed_item WHERE read = 0),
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
            for id in ids {
                statement.execute(params![id, read, now])?;
            }
            Ok(())
        })
    }

    pub fn set_feed_item_starred(&self, id: i64, starred: bool) -> Result<()> {
        self.with_db(|conn| {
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
                "SELECT i.id, i.content_hash FROM feed_item i JOIN feed f ON f.id = i.feed_id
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
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let mut delete = tx.prepare("DELETE FROM feed_item WHERE id = ?1")?;
            for (id, _) in &doomed {
                delete.execute([id])?;
            }
            let hashes: Vec<String> = doomed.iter().filter_map(|(_, hash)| hash.clone()).collect();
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
                        "SELECT 1 FROM feed_item WHERE content_hash = ?1 LIMIT 1",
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
            store.due_feeds(NOW, 10).unwrap().len(),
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
        assert!(store.due_feeds(NOW, 10).unwrap().is_empty());
        let due = store.due_feeds(NOW + 1800, 10).unwrap();
        assert_eq!(due[0].url, "https://new.test/rss");
        assert_eq!(due[0].etag.as_deref(), Some("\"abc\""));
        assert_eq!(due[0].hints.ttl_minutes, Some(60));
        let row = store.feed(id).unwrap().unwrap();
        assert_eq!(row.title, "New Title");
        assert_eq!(row.last_success_at, Some(NOW));
        assert_eq!(store.next_feed_due().unwrap(), Some(NOW + 1800));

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
        let left: Vec<_> = store
            .feed_items(&FeedItemQuery::new(FeedScope::Feed(feed)), 10)
            .unwrap()
            .into_iter()
            .map(|row| row.link.unwrap())
            .collect();
        assert_eq!(left.len(), 3);
        assert!(!left.contains(&"https://news.test/read".to_string()));
    }
}
