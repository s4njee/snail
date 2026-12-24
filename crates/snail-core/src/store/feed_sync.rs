//! What the store keeps for a feed service (backlog-rss R10): which service, what it calls each
//! feed and article, and the changes made here that it has not heard about yet.
//!
//! A feed the service has is read from the service; any other feed is still fetched from its own
//! site. Reading, starring, renaming, filing and unsubscribing queue a change in the same
//! transaction as the change itself, so nothing done offline is lost.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow, ensure};
use rusqlite::{Connection, OptionalExtension, params};

use super::{NewFeedItem, Store};

/// How the key of an item known only from a service begins.
pub(super) const SERVICE_KEY: &str = "svc:";
/// What an 'edit' sends: the feed's name, its folder, or both.
pub const EDIT_TITLE: i64 = 1;
pub const EDIT_FOLDER: i64 = 2;
/// A change the service refuses this many times is dropped.
const MAX_ATTEMPTS: i64 = 5;
/// How stale `last_seen_at` may get before a sync renews it: well inside the retention grace.
const SEEN_EVERY: i64 = 6 * 3600;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedServiceRow {
    pub kind: String,
    pub base_url: String,
    pub username: String,
    pub cursor: Option<String>,
    pub last_sync_at: Option<i64>,
    pub next_sync_at: i64,
    pub error: Option<String>,
}

/// A subscription as the service lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceFeed {
    pub id: String,
    pub url: String,
    pub title: Option<String>,
    pub site_url: Option<String>,
    /// Snail shows a feed in one folder; a service may give it several.
    pub folders: Vec<String>,
}

/// An article as the service has it.
#[derive(Clone, Debug, Default)]
pub struct ServiceItem {
    pub id: String,
    pub feed_id: String,
    pub item: NewFeedItem,
    pub read: bool,
    pub starred: bool,
}

/// A change to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceOp {
    pub id: i64,
    pub kind: String,
    pub target: String,
    pub value: i64,
}

/// A feed to add to the service, or whose name or folder changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceFeedEdit {
    pub url: String,
    pub remote_id: Option<String>,
    pub title: Option<String>,
    pub custom_title: Option<String>,
    pub folder: Option<String>,
    /// The folder the service has it in.
    pub remote_folder: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServiceFeedChanges {
    pub added: usize,
    pub removed: usize,
}

/// Queue a change, replacing an earlier one to the same thing.
pub(super) fn queue_op(conn: &Connection, kind: &str, target: &str, value: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO feed_service_op (kind, target, value) VALUES (?1, ?2, ?3)",
        params![kind, target, value],
    )?;
    Ok(())
}

/// Queue a name or folder change for the service's feeds that match `condition` on `?1`.
pub(super) fn queue_feed_edit(
    conn: &Connection,
    condition: &str,
    id: i64,
    what: i64,
) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT OR REPLACE INTO feed_service_op (kind, target, value)
             SELECT 'edit', CAST(feed.id AS TEXT), ?2 | COALESCE((
                 SELECT value FROM feed_service_op o
                 WHERE o.kind = 'edit' AND o.target = CAST(feed.id AS TEXT)), 0)
             FROM feed WHERE {condition} AND remote_id IS NOT NULL"
        ),
        params![id, what],
    )?;
    Ok(())
}

/// A feed address without what two services may write differently.
pub fn feed_url_key(url: &str) -> String {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    format!(
        "{}{}",
        host.to_ascii_lowercase(),
        path.trim_end_matches('/')
    )
}

fn folder_id(conn: &Connection, name: &str) -> Result<i64> {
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
}

fn pending(conn: &Connection, kind: &str) -> Result<HashSet<String>> {
    let mut statement = conn.prepare("SELECT target FROM feed_service_op WHERE kind = ?1")?;
    let targets = statement
        .query_map([kind], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(targets)
}

struct LocalFeed {
    id: i64,
    url: String,
    remote_id: Option<String>,
    remote_title: Option<String>,
    remote_folder: Option<String>,
    folder: Option<i64>,
}

impl Store {
    pub fn feed_service(&self) -> Result<Option<FeedServiceRow>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT kind, base_url, username, cursor, last_sync_at, next_sync_at, error
                     FROM feed_service",
                    [],
                    |row| {
                        Ok(FeedServiceRow {
                            kind: row.get(0)?,
                            base_url: row.get(1)?,
                            username: row.get(2)?,
                            cursor: row.get(3)?,
                            last_sync_at: row.get(4)?,
                            next_sync_at: row.get(5)?,
                            error: row.get(6)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn connect_feed_service(
        &self,
        kind: &str,
        base_url: &str,
        username: &str,
        now: i64,
    ) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "INSERT INTO feed_service (id, kind, base_url, username, connected_at)
                 VALUES (1, ?1, ?2, ?3, ?4)",
                params![kind, base_url, username, now],
            )?;
            Ok(())
        })
    }

    /// Leave the service (R10.4): its feeds stay, with their articles, and are fetched from their
    /// own sites from now on. Changes it has not heard about are dropped.
    pub fn disconnect_feed_service(&self) -> Result<()> {
        self.transaction(|tx| {
            tx.execute_batch(
                "UPDATE feed SET next_fetch_at = 0, dead = 0, error_count = 0 WHERE remote_id IS NOT NULL;
                 UPDATE feed SET remote_id = NULL, remote_title = NULL, remote_folder = NULL;
                 UPDATE feed_item SET remote_id = NULL WHERE remote_id IS NOT NULL;
                 DELETE FROM feed_service_op;
                 DELETE FROM feed_service_skip;
                 DELETE FROM feed_service;",
            )?;
            Ok(())
        })
    }

    /// Note how a sync went. A new `cursor` replaces the old; without one it stays.
    pub fn record_feed_service_sync(
        &self,
        now: i64,
        next: i64,
        cursor: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE feed_service SET next_sync_at = ?2, cursor = COALESCE(?3, cursor), error = ?4,
                     last_sync_at = CASE WHEN ?4 IS NULL THEN ?1 ELSE last_sync_at END",
                params![now, next, cursor, error],
            )?;
            Ok(())
        })
    }

    /// Make the next pass sync, due or not.
    pub fn make_feed_service_due(&self) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("UPDATE feed_service SET next_sync_at = 0", [])?;
            Ok(())
        })
    }

    /// Bring the subscriptions in line with the service's list: link feeds already here by
    /// address, add new ones, and drop those unsubscribed elsewhere.
    pub fn apply_service_feeds(
        &self,
        remote: &[ServiceFeed],
        now: i64,
    ) -> Result<ServiceFeedChanges> {
        let mut changes = ServiceFeedChanges::default();
        let gone = self.transaction(|tx| {
            let mut statement = tx.prepare(
                "SELECT id, url, remote_id, remote_title, remote_folder, folder_id FROM feed
                 WHERE mail_list IS NULL",
            )?;
            let local = statement
                .query_map([], |row| {
                    Ok(LocalFeed {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        remote_id: row.get(2)?,
                        remote_title: row.get(3)?,
                        remote_folder: row.get(4)?,
                        folder: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let linked = local.iter().filter(|feed| feed.remote_id.is_some()).count();
            ensure!(
                !remote.is_empty() || linked < 2,
                "The service listed no feeds at all. Snail kept yours as they were."
            );
            let by_remote: HashMap<&str, &LocalFeed> = local
                .iter()
                .filter_map(|feed| Some((feed.remote_id.as_deref()?, feed)))
                .collect();
            let by_url: HashMap<String, &LocalFeed> = local
                .iter()
                .filter(|feed| feed.remote_id.is_none())
                .map(|feed| (feed_url_key(&feed.url), feed))
                .collect();
            let leaving = pending(tx, "unsubscribe")?;
            let editing = pending(tx, "edit")?;
            let mut taken = HashSet::new();
            let mut left_folders = HashSet::new();
            for feed in remote.iter().filter(|feed| !leaving.contains(&feed.id)) {
                let found = by_remote
                    .get(feed.id.as_str())
                    .or_else(|| by_url.get(&feed_url_key(&feed.url)))
                    .copied()
                    .filter(|local| taken.insert(local.id));
                let id = match found {
                    Some(local) => local.id,
                    None => {
                        let added = tx.execute(
                            "INSERT OR IGNORE INTO feed (url, site_url, created_at) VALUES (?1, ?2, ?3)",
                            params![feed.url, feed.site_url, now],
                        )?;
                        if added == 0 {
                            log::info!("feeds: the service lists one address twice");
                            continue;
                        }
                        changes.added += 1;
                        tx.last_insert_rowid()
                    }
                };
                if found.is_none_or(|local| local.remote_id.is_none()) {
                    tx.execute(
                        "UPDATE feed SET remote_id = ?2, dead = 0, error_count = 0,
                             last_error = NULL, http_status = NULL
                         WHERE id = ?1",
                        params![id, feed.id],
                    )?;
                }
                tx.execute(
                    "UPDATE OR IGNORE feed SET url = ?2, site_url = COALESCE(?3, site_url),
                         last_fetch_at = ?4, last_success_at = ?4
                     WHERE id = ?1",
                    params![id, feed.url, feed.site_url, now],
                )?;
                // A name or folder changed here and not sent yet wins over the service's.
                if editing.contains(&id.to_string()) {
                    continue;
                }
                let seen_title = found.and_then(|local| local.remote_title.as_deref());
                if feed.title.is_some() && feed.title.as_deref() != seen_title {
                    // The first time, a name given here stays; later, one given there wins.
                    tx.execute(
                        "UPDATE feed SET title = ?2, remote_title = ?2,
                             custom_title = CASE WHEN ?3 THEN NULL ELSE custom_title END
                         WHERE id = ?1",
                        params![id, feed.title, seen_title.is_some()],
                    )?;
                }
                let seen_folder = found.and_then(|local| local.remote_folder.as_deref());
                let folder = seen_folder
                    .and_then(|seen| {
                        feed.folders
                            .iter()
                            .find(|name| name.eq_ignore_ascii_case(seen))
                    })
                    .or(feed.folders.first())
                    .map_or("", |name| name.trim());
                if Some(folder) != seen_folder {
                    if !folder.is_empty() || seen_folder.is_some() {
                        let to = match folder {
                            "" => None,
                            name => Some(folder_id(tx, name)?),
                        };
                        let from = found.and_then(|local| local.folder);
                        if from != to {
                            left_folders.extend(from);
                        }
                        tx.execute(
                            "UPDATE feed SET folder_id = ?2 WHERE id = ?1",
                            params![id, to],
                        )?;
                    }
                    tx.execute(
                        "UPDATE feed SET remote_folder = ?2 WHERE id = ?1",
                        params![id, folder],
                    )?;
                }
            }
            if changes.added > 0 {
                // Articles passed over for want of their feed may have a place now.
                tx.execute("DELETE FROM feed_service_skip", [])?;
            }
            let listed: HashSet<&str> = remote.iter().map(|feed| feed.id.as_str()).collect();
            let mut gone = Vec::new();
            for local in &local {
                if let Some(remote) = &local.remote_id
                    && !listed.contains(remote.as_str())
                {
                    // Unlinked first, so removing it is not sent back as an unsubscribe.
                    tx.execute("UPDATE feed SET remote_id = NULL WHERE id = ?1", [local.id])?;
                    left_folders.extend(local.folder);
                    gone.push(local.id);
                }
            }
            Ok((gone, left_folders))
        })?;
        let (gone, left_folders) = gone;
        for id in gone {
            self.delete_feed(id, now)?;
            changes.removed += 1;
        }
        self.with_db(|conn| {
            for id in left_folders {
                conn.execute(
                    "DELETE FROM feed_folder WHERE id = ?1
                         AND NOT EXISTS (SELECT 1 FROM feed WHERE folder_id = ?1)",
                    [id],
                )?;
            }
            Ok(())
        })?;
        Ok(changes)
    }

    /// Which of these articles Snail does not have and has not given up on, in the same order.
    pub fn unknown_service_items(&self, ids: &[String]) -> Result<Vec<String>> {
        self.with_db(|conn| {
            let mut known = conn.prepare(
                "SELECT EXISTS (SELECT 1 FROM feed_item WHERE remote_id = ?1)
                     OR EXISTS (SELECT 1 FROM feed_service_skip WHERE remote_id = ?1)",
            )?;
            let mut asked = HashSet::new();
            let mut unknown = Vec::new();
            for id in ids {
                if asked.insert(id) && !known.query_row([id], |row| row.get::<_, bool>(0))? {
                    unknown.push(id.clone());
                }
            }
            Ok(unknown)
        })
    }

    /// Never ask for these articles again: the service has no content for them.
    pub fn skip_service_items(&self, ids: &[String]) -> Result<()> {
        self.transaction(|tx| {
            for id in ids {
                tx.execute(
                    "INSERT OR IGNORE INTO feed_service_skip (remote_id) VALUES (?1)",
                    [id],
                )?;
            }
            Ok(())
        })
    }

    /// Store articles from the service with their read and starred state. One that Snail already
    /// fetched from the site is recognised by its link: read or starred on either side, it is so
    /// on both. Returns the new articles per feed.
    pub fn apply_service_items(
        &self,
        items: &[ServiceItem],
        now: i64,
    ) -> Result<HashMap<i64, usize>> {
        let mut prepared = Vec::with_capacity(items.len());
        for item in items {
            prepared.push((item, self.keep_feed_body(item.item.body_html.as_deref())?));
        }
        let fresh = self.transaction(|tx| {
            let reading = pending(tx, "read")?;
            let starring = pending(tx, "star")?;
            let mut fresh: HashMap<i64, usize> = HashMap::new();
            for (remote, (hash, text, summary)) in prepared {
                let item = &remote.item;
                let feed: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM feed WHERE remote_id = ?1",
                        [&remote.feed_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(feed) = feed else {
                    tx.execute(
                        "INSERT OR IGNORE INTO feed_service_skip (remote_id) VALUES (?1)",
                        [&remote.id],
                    )?;
                    continue;
                };
                let known: Option<(i64, bool, bool, bool)> = tx
                    .query_row(
                        "SELECT id, read, starred, remote_id IS NULL FROM feed_item
                         WHERE feed_id = ?1 AND (remote_id = ?2 OR (remote_id IS NULL
                             AND ((link = ?3) OR (link IS NULL AND ?3 IS NULL AND title = ?4))))
                         ORDER BY remote_id IS NULL, id LIMIT 1",
                        params![feed, remote.id, item.link, item.title],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((id, read, starred, linking)) = known else {
                    tx.execute(
                        "INSERT INTO feed_item (feed_id, item_key, title, author, link, published,
                             updated, summary, thumbnail_url, content_hash, body_text,
                             enclosures_json, fetched_at, last_seen_at, remote_id, read, read_at,
                             starred)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14,
                             ?15, CASE WHEN ?15 THEN ?13 END, ?16)",
                        params![
                            feed,
                            format!("{SERVICE_KEY}{}", remote.id),
                            item.title,
                            item.author,
                            item.link,
                            item.published.unwrap_or(now),
                            item.updated,
                            summary,
                            item.thumbnail_url,
                            hash,
                            text,
                            (!item.enclosures.is_empty())
                                .then(|| serde_json::to_string(&item.enclosures))
                                .transpose()?,
                            now,
                            remote.id,
                            remote.read,
                            remote.starred,
                        ],
                    )?;
                    *fresh.entry(feed).or_default() += 1;
                    continue;
                };
                let (read, starred) = if linking {
                    tx.execute(
                        "UPDATE feed_item SET remote_id = ?2 WHERE id = ?1",
                        params![id, remote.id],
                    )?;
                    if read && !remote.read {
                        queue_op(tx, "read", &remote.id, 1)?;
                    }
                    if starred && !remote.starred {
                        queue_op(tx, "star", &remote.id, 1)?;
                    }
                    (read || remote.read, starred || remote.starred)
                } else {
                    (
                        if reading.contains(&remote.id) { read } else { remote.read },
                        if starring.contains(&remote.id) { starred } else { remote.starred },
                    )
                };
                // The site's own copy may hold more than the service's; keep a body that is there.
                tx.execute(
                    "UPDATE feed_item SET
                         read = ?2, read_at = CASE WHEN NOT ?2 THEN NULL ELSE COALESCE(read_at, ?4) END,
                         starred = ?3, last_seen_at = ?4,
                         title = COALESCE(?5, title), link = COALESCE(?6, link),
                         content_hash = CASE WHEN ?10 THEN content_hash ELSE ?7 END,
                         body_text = CASE WHEN ?10 THEN body_text ELSE ?8 END,
                         summary = CASE WHEN ?10 THEN summary ELSE ?9 END
                     WHERE id = ?1",
                    params![
                        id,
                        read,
                        starred,
                        now,
                        item.title,
                        item.link,
                        hash,
                        text,
                        summary,
                        linking || hash.is_none(),
                    ],
                )?;
            }
            for feed in fresh.keys() {
                tx.execute(
                    "UPDATE feed SET last_new_item_at = ?2 WHERE id = ?1",
                    params![feed, now],
                )?;
            }
            Ok(fresh)
        })?;
        for feed in fresh.keys() {
            self.apply_mutes(Some((*feed, now)), now)?;
        }
        Ok(fresh)
    }

    /// Set every linked article's read and starred state from the service's complete lists.
    /// Changes still to be sent keep their local state. Returns how many articles changed.
    pub fn apply_service_state(
        &self,
        unread: &HashSet<String>,
        starred: &HashSet<String>,
        now: i64,
    ) -> Result<usize> {
        self.transaction(|tx| {
            let reading = pending(tx, "read")?;
            let starring = pending(tx, "star")?;
            let mut statement = tx.prepare(
                "SELECT id, remote_id, read, starred, last_seen_at FROM feed_item
                 WHERE remote_id IS NOT NULL",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut changed = 0;
            for (id, remote, was_read, was_starred, seen) in rows {
                let read = if reading.contains(&remote) {
                    was_read
                } else {
                    !unread.contains(&remote)
                };
                let star = if starring.contains(&remote) {
                    was_starred
                } else {
                    starred.contains(&remote)
                };
                if read != was_read || star != was_starred {
                    changed += 1;
                    tx.execute(
                        "UPDATE feed_item SET read = ?2, starred = ?3,
                             read_at = CASE WHEN NOT ?2 THEN NULL ELSE COALESCE(read_at, ?4) END
                         WHERE id = ?1",
                        params![id, read, star, now],
                    )?;
                }
                // Still listed, so retention leaves it alone.
                if (!read || star) && seen.is_none_or(|seen| seen < now - SEEN_EVERY) {
                    tx.execute(
                        "UPDATE feed_item SET last_seen_at = ?2 WHERE id = ?1",
                        params![id, now],
                    )?;
                }
            }
            Ok(changed)
        })
    }

    // ----- changes to send -----------------------------------------------------------------

    /// Changes the service has not heard about, oldest first.
    pub fn feed_service_ops(&self) -> Result<Vec<ServiceOp>> {
        self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT id, kind, target, value FROM feed_service_op ORDER BY id")?;
            let ops = statement
                .query_map([], |row| {
                    Ok(ServiceOp {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        target: row.get(2)?,
                        value: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(ops)
        })
    }

    /// The service took these changes.
    pub fn finish_feed_service_ops(&self, ids: &[i64]) -> Result<()> {
        self.transaction(|tx| {
            for id in ids {
                tx.execute("DELETE FROM feed_service_op WHERE id = ?1", [id])?;
            }
            Ok(())
        })
    }

    /// The service refused these changes. Returns how many were given up on.
    pub fn refuse_feed_service_ops(&self, ids: &[i64]) -> Result<usize> {
        self.transaction(|tx| {
            for id in ids {
                tx.execute(
                    "UPDATE feed_service_op SET attempts = attempts + 1 WHERE id = ?1",
                    [id],
                )?;
            }
            Ok(tx.execute(
                "DELETE FROM feed_service_op WHERE attempts >= ?1",
                [MAX_ATTEMPTS],
            )?)
        })
    }

    /// Ask for these feeds to be added to the service, if there is one. Feeds it has, and
    /// newsletters read from Mail, are left out. Returns how many were queued.
    pub fn queue_service_subscriptions(&self, feeds: &[i64]) -> Result<usize> {
        self.transaction(|tx| {
            let mut queued = 0;
            for id in feeds {
                queued += tx.execute(
                    "INSERT OR REPLACE INTO feed_service_op (kind, target, value)
                     SELECT 'subscribe', CAST(id AS TEXT), ?2 FROM feed
                     WHERE id = ?1 AND remote_id IS NULL AND mail_list IS NULL
                         AND EXISTS (SELECT 1 FROM feed_service)",
                    params![id, EDIT_TITLE | EDIT_FOLDER],
                )?;
            }
            Ok(queued)
        })
    }

    /// What to tell the service about a feed. `None` when it is gone.
    pub fn service_feed_edit(&self, id: i64) -> Result<Option<ServiceFeedEdit>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT f.url, f.remote_id, COALESCE(f.custom_title, f.title), f.custom_title,
                            d.name, NULLIF(f.remote_folder, '')
                     FROM feed f LEFT JOIN feed_folder d ON d.id = f.folder_id WHERE f.id = ?1",
                    [id],
                    |row| {
                        Ok(ServiceFeedEdit {
                            url: row.get(0)?,
                            remote_id: row.get(1)?,
                            title: row.get(2)?,
                            custom_title: row.get(3)?,
                            folder: row.get(4)?,
                            remote_folder: row.get(5)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// The service now has this feed under `remote_id`.
    pub fn link_service_feed(&self, id: i64, remote_id: &str) -> Result<()> {
        self.with_db(|conn| {
            let taken: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM feed WHERE remote_id = ?1 AND id != ?2)",
                params![remote_id, id],
                |row| row.get(0),
            )?;
            if taken {
                return Err(anyhow!(
                    "The service already has that feed under another name"
                ));
            }
            conn.execute(
                "UPDATE feed SET remote_id = ?2, dead = 0, error_count = 0, last_error = NULL
                 WHERE id = ?1",
                params![id, remote_id],
            )?;
            conn.execute("DELETE FROM feed_service_skip", [])?;
            Ok(())
        })
    }

    /// The service took a feed's new name or folder.
    pub fn record_service_feed_edit(
        &self,
        id: i64,
        title: Option<&str>,
        folder: Option<&str>,
    ) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE feed SET remote_title = COALESCE(?2, remote_title),
                     remote_folder = COALESCE(?3, remote_folder)
                 WHERE id = ?1",
                params![id, title, folder],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FeedItemQuery, FeedScope, FeedSettings, MuteAction, NewFeed};
    use super::*;

    const NOW: i64 = 1_764_806_400;

    fn connected() -> Store {
        let dir = std::env::temp_dir().join(format!(
            "snail-feed-sync-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&crate::paths::Paths {
            config: dir.join("config"),
            cache: dir.join("cache"),
            log: dir.join("log"),
        })
        .unwrap();
        store
            .connect_feed_service("miniflux", "https://rss.test", "", NOW)
            .unwrap();
        store
    }

    fn feed(id: &str, title: &str, folder: Option<&str>) -> ServiceFeed {
        ServiceFeed {
            id: id.into(),
            url: format!("https://{id}.test/feed"),
            title: Some(title.into()),
            site_url: None,
            folders: folder.map(str::to_string).into_iter().collect(),
        }
    }

    fn article(id: &str, feed: &str, read: bool, starred: bool) -> ServiceItem {
        ServiceItem {
            id: id.into(),
            feed_id: feed.into(),
            item: NewFeedItem {
                title: Some(format!("Article {id}")),
                link: Some(format!("https://{feed}.test/{id}")),
                published: Some(NOW),
                body_html: Some(format!("<p>Body {id}</p>")),
                ..Default::default()
            },
            read,
            starred,
        }
    }

    fn states(store: &Store) -> Vec<(String, bool, bool)> {
        let mut rows: Vec<_> = store
            .feed_items(&FeedItemQuery::new(FeedScope::All), 100)
            .unwrap()
            .into_iter()
            .map(|row| (row.title.unwrap(), row.read, row.starred))
            .collect();
        rows.sort();
        rows
    }

    fn ops(store: &Store) -> Vec<(String, String, i64)> {
        store
            .feed_service_ops()
            .unwrap()
            .into_iter()
            .map(|op| (op.kind, op.target, op.value))
            .collect()
    }

    fn local(store: &Store, url: &str) -> i64 {
        store
            .insert_feed(
                &NewFeed {
                    url: url.into(),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap()
            .0
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn feeds_follow_the_service_and_others_stay_local() {
        let store = connected();
        let mine = local(&store, "https://mine.test/rss");
        // The same feed, written a little differently.
        let shared = local(&store, "http://A.test/feed/");
        let changes = store
            .apply_service_feeds(
                &[feed("a", "A", Some("News")), feed("b", "B", Some("Blogs"))],
                NOW,
            )
            .unwrap();
        assert_eq!((changes.added, changes.removed), (1, 0));
        let feeds = store.feeds().unwrap();
        assert_eq!(feeds.len(), 3);
        let of = |id: i64| feeds.iter().find(|feed| feed.id == id).unwrap();
        assert!(of(shared).from_service && !of(mine).from_service);
        // Only the local feed is fetched from its site.
        let due = store.due_feeds(NOW, false, 10).unwrap();
        assert_eq!(due.iter().map(|feed| feed.id).collect::<Vec<_>>(), [mine]);

        // Unsubscribed and refiled elsewhere: the emptied folder goes, the local feed stays.
        store
            .apply_service_feeds(&[feed("a", "A2", Some("Daily"))], NOW)
            .unwrap();
        let folders = store.feed_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Daily");
        assert_eq!(store.feed(shared).unwrap().unwrap().title, "A2");
        assert_eq!(store.feeds().unwrap().len(), 2);
        assert!(ops(&store).is_empty(), "nothing here is the user's doing");
    }

    #[test]
    fn an_empty_list_never_removes_everything() {
        let store = connected();
        store
            .apply_service_feeds(&[feed("a", "A", None), feed("b", "B", None)], NOW)
            .unwrap();
        assert!(store.apply_service_feeds(&[], NOW).is_err());
        assert_eq!(store.feeds().unwrap().len(), 2);
    }

    #[test]
    fn state_comes_from_the_service_except_what_is_still_to_be_sent() {
        let store = connected();
        store
            .apply_service_feeds(&[feed("a", "A", None)], NOW)
            .unwrap();
        let fresh = store
            .apply_service_items(
                &[
                    article("1", "a", false, false),
                    article("2", "a", false, true),
                    article("3", "a", true, false),
                    article("4", "elsewhere", false, true),
                ],
                NOW,
            )
            .unwrap();
        assert_eq!(fresh.values().sum::<usize>(), 3);
        assert_eq!(
            store
                .unknown_service_items(&["1".into(), "4".into(), "5".into()])
                .unwrap(),
            ["5"],
            "an article of a feed not subscribed to is not asked for again"
        );
        let first = store
            .feed_items(&FeedItemQuery::new(FeedScope::All), 10)
            .unwrap()
            .into_iter()
            .find(|row| row.title.as_deref() == Some("Article 1"))
            .unwrap()
            .id;
        store.set_feed_items_read(&[first], true, NOW).unwrap();
        store.set_feed_items_read(&[first], true, NOW).unwrap();
        assert_eq!(ops(&store), [("read".into(), "1".into(), 1)]);
        // The service has not heard about 1; 2 was read and 3 unread on the phone.
        let changed = store
            .apply_service_state(&set(&["1", "3"]), &set(&["3"]), NOW)
            .unwrap();
        assert_eq!(changed, 2);
        assert_eq!(
            states(&store),
            [
                ("Article 1".into(), true, false),
                ("Article 2".into(), true, false),
                ("Article 3".into(), false, true),
            ]
        );
        // A change of mind replaces the change, under a new id, so an answer to the first one
        // cannot remove it.
        let sent = store.feed_service_ops().unwrap()[0].id;
        store.set_feed_items_read(&[first], false, NOW).unwrap();
        store.finish_feed_service_ops(&[sent]).unwrap();
        assert_eq!(ops(&store), [("read".into(), "1".into(), 0)]);
    }

    #[test]
    fn articles_already_here_are_linked_and_read_on_either_side_is_read() {
        let store = connected();
        let id = local(&store, "https://a.test/feed");
        let own = |key: &str| NewFeedItem {
            key: format!("guid-{key}"),
            ..article(key, "a", false, false).item
        };
        store
            .apply_feed_items(id, &[own("1"), own("2")], NOW)
            .unwrap();
        let first = store
            .feed_items(&FeedItemQuery::new(FeedScope::All), 10)
            .unwrap()
            .into_iter()
            .find(|row| row.title.as_deref() == Some("Article 1"))
            .unwrap()
            .id;
        store.set_feed_items_read(&[first], true, NOW).unwrap();
        assert!(ops(&store).is_empty());
        store
            .apply_service_feeds(&[feed("a", "A", None)], NOW)
            .unwrap();
        let fresh = store
            .apply_service_items(
                &[
                    article("1", "a", false, false),
                    article("2", "a", true, false),
                    article("3", "a", false, true),
                ],
                NOW,
            )
            .unwrap();
        assert_eq!(fresh.get(&id), Some(&1));
        assert_eq!(
            states(&store),
            [
                ("Article 1".into(), true, false),
                ("Article 2".into(), true, false),
                ("Article 3".into(), false, true),
            ]
        );
        assert_eq!(ops(&store), [("read".into(), "1".into(), 1)]);

        // Leaving: the feed is fetched from its site again, and nothing comes back as new.
        store.disconnect_feed_service().unwrap();
        assert!(ops(&store).is_empty() && store.feed_service().unwrap().is_none());
        assert_eq!(store.due_feeds(NOW, false, 10).unwrap().len(), 1);
        let again = store
            .apply_feed_items(id, &[own("1"), own("2"), own("3")], NOW + 60)
            .unwrap();
        assert_eq!(again.new_items, 0);
        assert_eq!(states(&store)[2], ("Article 3".into(), false, true));
    }

    #[test]
    fn names_folders_and_unsubscribing_are_queued() {
        let store = connected();
        store
            .apply_service_feeds(&[feed("a", "A", Some("News")), feed("b", "B", None)], NOW)
            .unwrap();
        let feeds = store.feeds().unwrap();
        let (a, b) = (feeds[0].clone(), feeds[1].clone());
        let news = a.folder_id.unwrap();
        store.rename_feed_folder(news, "World").unwrap();
        store
            .set_feed_settings(
                a.id,
                &FeedSettings {
                    custom_title: Some("My A".into()),
                    folder_id: a.folder_id,
                    refresh_minutes: None,
                    load_images: true,
                    retention_days: None,
                    oldest_first: false,
                    full_article: false,
                    notify: false,
                },
            )
            .unwrap();
        assert_eq!(
            ops(&store),
            [("edit".into(), a.id.to_string(), EDIT_TITLE | EDIT_FOLDER)]
        );
        let edit = store.service_feed_edit(a.id).unwrap().unwrap();
        assert_eq!(edit.title.as_deref(), Some("My A"));
        assert_eq!(edit.folder.as_deref(), Some("World"));
        assert_eq!(edit.remote_folder.as_deref(), Some("News"));
        // Not sent yet, so the service's old name and folder do not come back.
        store
            .apply_service_feeds(&[feed("a", "A", Some("News")), feed("b", "B", None)], NOW)
            .unwrap();
        assert_eq!(store.feed(a.id).unwrap().unwrap().title, "My A");

        store.delete_feed(a.id, NOW).unwrap();
        assert_eq!(ops(&store), [("unsubscribe".into(), "a".into(), 1)]);
        let changes = store
            .apply_service_feeds(&[feed("a", "A", None), feed("b", "B", None)], NOW)
            .unwrap();
        assert_eq!(changes, ServiceFeedChanges::default(), "not added back");
        assert_eq!(store.queue_service_subscriptions(&[b.id]).unwrap(), 0);
        let op = store.feed_service_ops().unwrap()[0].id;
        for _ in 0..4 {
            assert_eq!(store.refuse_feed_service_ops(&[op]).unwrap(), 0);
        }
        assert_eq!(store.refuse_feed_service_ops(&[op]).unwrap(), 1);
    }

    #[test]
    fn a_phrase_that_marks_read_tells_the_service() {
        let store = connected();
        store
            .apply_service_feeds(&[feed("a", "A", None)], NOW)
            .unwrap();
        store
            .add_feed_mute(None, "Body 1", MuteAction::MarkRead, NOW)
            .unwrap();
        store
            .apply_service_items(
                &[
                    article("1", "a", false, false),
                    article("2", "a", false, false),
                ],
                NOW,
            )
            .unwrap();
        assert_eq!(ops(&store), [("read".into(), "1".into(), 1)]);
    }
}
