//! Complete Gmail history offline (backlog E20): the per-account policy, the durable state of the
//! long historical download, the stored-object migration, and maintenance that knows which
//! objects are mail and which are regenerable cache.
//!
//! The historical job keeps its own `sync_state` row (`kind = "gmail-history"`), apart from the
//! live Gmail cursor (`kind = "gmail"`), so a download that takes days never holds up new mail.

use std::collections::HashSet;

use anyhow::Result;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::{Store, SyncState};
use crate::cache::{Migration, object_stat};

/// The `sync_state.kind` of the historical download.
pub const HISTORY_STATE_KIND: &str = "gmail-history";

/// The `meta` key of the stored-object migration's cursor (E20.7).
const MIGRATION_KEY: &str = "cache.envelope-migration.v1";

/// How much of a Gmail account is kept offline (E20.1). Absent or unreadable means the last 30
/// days, which is what every account did before this setting existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfflineHistory {
    RecentDays(u32),
    All,
}

impl Default for OfflineHistory {
    fn default() -> Self {
        Self::RecentDays(Self::DEFAULT_DAYS)
    }
}

impl OfflineHistory {
    pub const DEFAULT_DAYS: u32 = 30;

    pub fn is_all(self) -> bool {
        self == Self::All
    }

    /// The live sync's first-sync window. "All mail" still starts with the recent window, so new
    /// mail is tracked within minutes; the rest arrives through the historical job.
    pub fn recent_days(self) -> u32 {
        match self {
            Self::RecentDays(days) => days.clamp(1, 36_500),
            Self::All => Self::DEFAULT_DAYS,
        }
    }

    /// Read a stored value leniently: anything unreadable is the default rather than an error,
    /// so a hand-edited or future settings file never stops sync.
    pub fn from_json(value: &serde_json::Value) -> Self {
        match serde_json::from_value::<Self>(value.clone()) {
            Ok(Self::RecentDays(0)) | Err(_) => Self::default(),
            Ok(policy) => policy,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryStatus {
    #[default]
    Running,
    Paused,
    Complete,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    /// The user pressed Pause.
    User,
    /// The volume fell below the free-space floor (E20.9).
    LowDisk,
}

/// The durable state of one account's historical download (E20.3, E20.4). Saved after every
/// slice, so a quit or crash loses at most the slice in flight.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryBackfill {
    /// The Gmail search this enumeration answers. A different one (another mailbox selection)
    /// starts a fresh enumeration; mail already stored is skipped, not fetched again.
    pub query: String,
    pub status: HistoryStatus,
    pub pause_reason: Option<PauseReason>,
    /// Gmail's history id when the enumeration began. Live sync tracks changes from its own
    /// cursor; this is kept for diagnosis.
    pub head_history_id: Option<u64>,
    /// Whether the first list page has been read (the page token alone cannot say).
    pub listed: bool,
    pub next_page_token: Option<String>,
    /// Ids from the current list page not yet handled, newest first.
    pub pending_ids: Vec<String>,
    /// Gmail's own estimate of how many messages match, from the first page.
    pub estimate: Option<u64>,
    /// Ids listed so far.
    pub discovered: u64,
    /// Ids handled: downloaded, already stored, or gone.
    pub processed: u64,
    pub downloaded: u64,
    /// Already stored locally (recent mail, or a previous enumeration).
    pub skipped: u64,
    /// Deleted from Gmail between listing and fetching.
    pub vanished: u64,
    /// Original and on-disk bytes of the messages this job downloaded.
    pub logical_bytes: u64,
    pub physical_bytes: u64,
    pub started_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub last_error: Option<String>,
}

impl HistoryBackfill {
    pub fn fresh(query: &str, now: i64) -> Self {
        Self {
            query: query.to_string(),
            started_at: Some(now),
            updated_at: Some(now),
            ..Default::default()
        }
    }

    /// Whether the enumeration has nothing left.
    pub fn exhausted(&self) -> bool {
        self.listed && self.pending_ids.is_empty() && self.next_page_token.is_none()
    }

    /// The best known total: what Gmail estimated, or what was listed if that is more.
    pub fn total(&self) -> u64 {
        self.estimate.unwrap_or(0).max(self.discovered)
    }
}

/// What one historical slice did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryStepReport {
    pub inserted: usize,
    /// More remains and the job is running: schedule another slice soon.
    pub more: bool,
    pub status: HistoryStatus,
}

/// Bytes in a set of stored objects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageTotals {
    pub objects: u64,
    /// The original sizes.
    pub logical: u64,
    /// What the files take.
    pub physical: u64,
    /// Objects still in the pre-E20 plain layout.
    pub legacy: u64,
    /// Objects referenced but missing (removed by an older Clear cache, refetched on open).
    pub missing: u64,
    /// Of `objects`, the ones held in monthly packs (E23); the rest are loose files.
    pub packed: u64,
}

impl StorageTotals {
    /// Original ÷ on-disk, when there is anything to compare.
    pub fn ratio(&self) -> Option<f64> {
        (self.physical > 0 && self.logical > 0).then(|| self.logical as f64 / self.physical as f64)
    }

    fn add(&mut self, stat: crate::cache::ObjectStat) {
        self.objects += 1;
        self.logical += stat.logical;
        self.physical += stat.physical;
        self.legacy += u64::from(stat.legacy);
    }
}

/// What Clear cache removed (E20.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheSweep {
    pub removed: u64,
    pub removed_bytes: u64,
    pub kept: u64,
}

/// What Remove downloaded history removed (E20.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemovedHistory {
    pub messages: u64,
    pub objects: u64,
}

/// The stored-object migration's progress (E20.7), kept in `meta`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObjectMigration {
    /// The last hash handled; objects sort by hash, so this is the whole cursor.
    pub after: Option<String>,
    pub rewritten: u64,
    pub current: u64,
    pub corrupt: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub complete: bool,
}

/// Objects younger than this are never swept: a message's bytes are written a moment before its
/// row, and a sweep must not fall into that gap.
const SWEEP_GRACE_SECS: u64 = 15 * 60;

impl Store {
    /// The historical download's state, if one was ever started.
    pub fn history_backfill(&self, account_id: i64) -> Result<Option<HistoryBackfill>> {
        Ok(self
            .get_sync_state(account_id, HISTORY_STATE_KIND, "")?
            .and_then(|state| state.cursor_json)
            .and_then(|json| serde_json::from_str(&json).ok()))
    }

    pub fn set_history_backfill(&self, account_id: i64, state: &HistoryBackfill) -> Result<()> {
        self.set_sync_state(&SyncState {
            account_id,
            kind: HISTORY_STATE_KIND.into(),
            collection: String::new(),
            cursor_json: Some(serde_json::to_string(state)?),
            history_id: state.head_history_id.map(|id| id as i64),
            last_sync: state.updated_at,
            ..Default::default()
        })
    }

    /// Pause (`true`) or resume the historical download. Resume also retries a failed one and
    /// clears a low-disk pause; the next slice checks the disk again.
    pub fn set_history_paused(&self, account_id: i64, paused: bool, now: i64) -> Result<()> {
        let Some(mut state) = self.history_backfill(account_id)? else {
            return Ok(());
        };
        if state.status == HistoryStatus::Complete {
            return Ok(());
        }
        if paused {
            state.status = HistoryStatus::Paused;
            state.pause_reason = Some(PauseReason::User);
        } else {
            state.status = HistoryStatus::Running;
            state.pause_reason = None;
            state.last_error = None;
        }
        state.updated_at = Some(now);
        self.set_history_backfill(account_id, &state)
    }

    /// Forget the historical download (after Remove downloaded history).
    pub fn clear_history_backfill(&self, account_id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "DELETE FROM sync_state WHERE account_id = ?1 AND kind = ?2",
                params![account_id, HISTORY_STATE_KIND],
            )?;
            Ok(())
        })
    }

    /// The raw object a stored Gmail message points at.
    pub fn gmail_raw_hash(&self, account_id: i64, gmail_id: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension as _;
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT raw_hash FROM message
                     WHERE account_id = ?1 AND provider = 'gmail' AND gmail_id = ?2",
                    params![account_id, gmail_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    /// Every object something durable points at: messages (raw and body), feed items, and
    /// queued sends, whose bytes exist nowhere else (E20.8).
    pub fn referenced_hashes(&self) -> Result<HashSet<String>> {
        self.with_db(|conn| {
            let mut hashes = HashSet::new();
            for sql in [
                "SELECT raw_hash FROM message WHERE raw_hash IS NOT NULL",
                "SELECT body_hash FROM message WHERE body_hash IS NOT NULL",
                "SELECT content_hash FROM feed_item WHERE content_hash IS NOT NULL",
                "SELECT full_hash FROM feed_item WHERE full_hash IS NOT NULL",
                "SELECT body_hash FROM feed WHERE body_hash IS NOT NULL",
            ] {
                let mut statement = conn.prepare(sql)?;
                for hash in statement.query_map([], |row| row.get::<_, String>(0))? {
                    hashes.insert(hash?);
                }
            }
            let mut statement =
                conn.prepare("SELECT payload_json FROM pending_op WHERE payload_json IS NOT NULL")?;
            for payload in statement.query_map([], |row| row.get::<_, String>(0))? {
                hashes.extend(hex_hashes_in(&payload?));
            }
            Ok(hashes)
        })
    }

    /// Delete the objects in `hashes` that nothing refers to any more.
    pub fn remove_unreferenced(&self, hashes: impl IntoIterator<Item = String>) -> Result<u64> {
        let referenced = self.referenced_hashes()?;
        let mut removed = 0;
        for hash in hashes {
            if !referenced.contains(&hash) && self.cache().path(&hash).is_file() {
                self.cache().remove(&hash)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Settings → Clear cache (E20.8): forget remembered remote images and delete objects nothing
    /// refers to. Stored mail, drafts, queued sends and feed articles stay readable.
    pub fn clear_transient_cache(&self) -> Result<CacheSweep> {
        self.cache().clear_aliases()?;
        let referenced = self.referenced_hashes()?;
        let now = std::time::SystemTime::now();
        let mut sweep = CacheSweep::default();
        let old = |metadata: &std::fs::Metadata| {
            metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age.as_secs() >= SWEEP_GRACE_SECS)
        };
        for prefix in self.cache().prefixes()? {
            // Leftovers of writes a crash interrupted.
            for temp in self.cache().temp_files_in(&prefix)? {
                if let Ok(metadata) = std::fs::metadata(&temp)
                    && old(&metadata)
                    && std::fs::remove_file(&temp).is_ok()
                {
                    sweep.removed_bytes += metadata.len();
                }
            }
            for hash in self.cache().hashes_in(&prefix)? {
                if referenced.contains(&hash) {
                    sweep.kept += 1;
                    continue;
                }
                let path = self.cache().path(&hash);
                let Ok(metadata) = std::fs::metadata(&path) else {
                    continue;
                };
                if !old(&metadata) {
                    sweep.kept += 1;
                    continue;
                }
                self.cache().remove(&hash)?;
                sweep.removed += 1;
                sweep.removed_bytes += metadata.len();
            }
        }
        Ok(sweep)
    }

    /// Where an IMAP account's server holds a message with these stored bytes: (folder,
    /// UIDVALIDITY, UID) for every local row that uses the hash. Repair (E23.10) fetches from
    /// these.
    pub fn imap_copies(&self, account_id: i64, raw_hash: &str) -> Result<Vec<(String, u32, u32)>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT coalesce(m.imap_mailbox, b.name), m.imap_uidvalidity, m.imap_uid
                 FROM message m LEFT JOIN mailbox b ON b.id = m.mailbox_id
                 WHERE m.account_id = ?1 AND m.raw_hash = ?2 AND m.provider = 'imap'
                   AND m.imap_uid IS NOT NULL AND m.imap_uidvalidity IS NOT NULL
                   AND coalesce(m.imap_mailbox, b.name) IS NOT NULL",
            )?;
            Ok(statement
                .query_map(params![account_id, raw_hash], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// An IMAP account's complete-history walk (E23.9): enabled folders whose older mail is all
    /// stored, of all enabled mail folders. Drafts have a separate complete snapshot, not a
    /// historical walk. `imap-history` is the walk's `sync_state` kind.
    pub fn imap_history_progress(&self, account_id: i64) -> Result<(u64, u64)> {
        self.with_db(|conn| {
            let (walked, total): (i64, i64) = conn.query_row(
                "SELECT count(s.collection), count(*) FROM mailbox m
                 LEFT JOIN sync_state s ON s.account_id = m.account_id AND s.kind = 'imap-history'
                      AND s.collection = m.name AND s.full_resync_needed = 0
                 WHERE m.account_id = ?1 AND m.sync_enabled = 1 AND m.kind NOT IN ('drafts','tag')",
                [account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((walked as u64, total as u64))
        })
    }

    /// How many local Gmail messages are dated before `cutoff`: the count Remove downloaded
    /// history asks the user to confirm.
    pub fn history_before_count(&self, account_id: i64, cutoff: i64) -> Result<u64> {
        self.with_db(|conn| {
            let count: i64 = conn.query_row(
                &format!("SELECT count(*) FROM message WHERE {REMOVABLE_HISTORY}"),
                params![account_id, cutoff],
                |row| row.get(0),
            )?;
            Ok(count as u64)
        })
    }

    /// Remove downloaded history (E20.8): delete this account's local Gmail messages dated
    /// before `cutoff`, then the objects only they used. Local only: nothing is queued for Gmail.
    /// Messages with a change still waiting to be pushed, and sent stand-ins, are kept.
    pub fn remove_history_before(&self, account_id: i64, cutoff: i64) -> Result<RemovedHistory> {
        let (hashes, messages) = self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let hashes = {
                let mut statement = tx.prepare(&format!(
                    "SELECT raw_hash FROM message WHERE {REMOVABLE_HISTORY} AND raw_hash IS NOT NULL
                     UNION SELECT body_hash FROM message
                           WHERE {REMOVABLE_HISTORY} AND body_hash IS NOT NULL"
                ))?;
                statement
                    .query_map(params![account_id, cutoff], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let messages = tx.execute(
                &format!("DELETE FROM message WHERE {REMOVABLE_HISTORY}"),
                params![account_id, cutoff],
            )?;
            tx.commit()?;
            Ok((hashes, messages as u64))
        })?;
        self.recount_account(account_id)?;
        let objects = self.remove_unreferenced(hashes)?;
        Ok(RemovedHistory { messages, objects })
    }

    /// Original and on-disk bytes of one account's stored raw messages (E20.10). Reads only each
    /// object's header, so it is cheap enough for a settings pane, but runs off the UI thread.
    pub fn account_storage(&self, account_id: i64) -> Result<StorageTotals> {
        // Both reads go a page at a time, so that nothing else waits long for the store.
        const PAGE: i64 = 5_000;
        let mut hashes = std::collections::HashSet::new();
        let mut after = 0;
        loop {
            let page = self.with_db(|conn| {
                let mut statement = conn.prepare_cached(
                    "SELECT id, account_id, raw_hash FROM message WHERE id > ?1 ORDER BY id LIMIT ?2",
                )?;
                Ok(statement
                    .query_map([after, PAGE], |row| {
                        let owner: i64 = row.get(1)?;
                        let hash = if owner == account_id { row.get(2)? } else { None };
                        Ok((row.get::<_, i64>(0)?, hash))
                    })?
                    .collect::<rusqlite::Result<Vec<(i64, Option<String>)>>>()?)
            })?;
            let Some((last, _)) = page.last() else {
                break;
            };
            after = *last;
            hashes.extend(page.into_iter().filter_map(|(_, hash)| hash));
        }
        // Packed copies (E23): each message's length, and its share of its pack's file.
        let mut packed = std::collections::HashMap::new();
        let mut after = (String::new(), 0);
        loop {
            let page = self.with_db(|conn| {
                let mut statement = conn.prepare_cached(
                    "SELECT e.raw_hash, e.pack_id, e.length,
                            CAST(e.length * p.bytes_physical / max(p.bytes_logical, 1) AS INTEGER)
                     FROM archive_entry e JOIN archive_pack p ON p.id = e.pack_id
                     WHERE (e.raw_hash, e.pack_id) > (?1, ?2)
                     ORDER BY e.raw_hash, e.pack_id LIMIT ?3",
                )?;
                Ok(statement
                    .query_map(params![after.0, after.1, PAGE], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            (row.get::<_, i64>(2)? as u64, row.get::<_, i64>(3)? as u64),
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })?;
            let Some((hash, pack, _)) = page.last() else {
                break;
            };
            after = (hash.clone(), *pack);
            packed.extend(
                page.into_iter()
                    .filter(|(hash, ..)| hashes.contains(hash))
                    .map(|(hash, _, sizes)| (hash, sizes)),
            );
        }
        let mut totals = StorageTotals::default();
        for hash in hashes {
            match object_stat(&self.cache().path(&hash)) {
                Ok(stat) => totals.add(stat),
                Err(_) => match packed.get(&hash) {
                    Some((logical, physical)) => {
                        totals.objects += 1;
                        totals.packed += 1;
                        totals.logical += logical;
                        totals.physical += physical;
                    }
                    None => totals.missing += 1,
                },
            }
        }
        Ok(totals)
    }

    /// How many feed articles are kept, and what their text takes (backlog-rss R11.5). Pictures
    /// are shared with mail in the cache and are not counted.
    pub fn feed_storage(&self) -> Result<(u64, StorageTotals)> {
        let (articles, hashes) = self.with_db(|conn| {
            let articles: i64 =
                conn.query_row("SELECT count(*) FROM feed_item", [], |row| row.get(0))?;
            let mut statement = conn.prepare(
                "SELECT content_hash FROM feed_item WHERE content_hash IS NOT NULL
                 UNION SELECT full_hash FROM feed_item WHERE full_hash IS NOT NULL",
            )?;
            let hashes = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((articles as u64, hashes))
        })?;
        let mut totals = StorageTotals::default();
        for hash in hashes {
            match object_stat(&self.cache().path(&hash)) {
                Ok(stat) => totals.add(stat),
                Err(_) => totals.missing += 1,
            }
        }
        Ok((articles, totals))
    }

    /// Every stored object, mail or not (Settings → Advanced, and the benchmark).
    pub fn object_storage(&self) -> Result<StorageTotals> {
        let mut totals = StorageTotals::default();
        for prefix in self.cache().prefixes()? {
            for hash in self.cache().hashes_in(&prefix)? {
                if let Ok(stat) = object_stat(&self.cache().path(&hash)) {
                    totals.add(stat);
                }
            }
        }
        Ok(totals)
    }

    /// Which message each object is, for the Compression window's log (E26.3): the account,
    /// date and subject of a message whose original has this hash. Read when a line is shown and
    /// kept only in memory; objects that are not message originals are left out.
    pub fn object_labels(
        &self,
        hashes: &[String],
    ) -> Result<std::collections::HashMap<String, ObjectLabel>> {
        use rusqlite::OptionalExtension as _;
        self.with_db(|conn| {
            let mut statement = conn.prepare_cached(
                "SELECT a.address, m.date, m.subject FROM message m
                 JOIN account a ON a.id = m.account_id
                 WHERE m.raw_hash = ?1 LIMIT 1",
            )?;
            let mut labels = std::collections::HashMap::new();
            for hash in hashes {
                let label = statement
                    .query_row([hash], |row| {
                        Ok(ObjectLabel {
                            address: row.get(0)?,
                            date: row.get(1)?,
                            subject: row.get(2)?,
                        })
                    })
                    .optional()?;
                if let Some(label) = label {
                    labels.insert(hash.clone(), label);
                }
            }
            Ok(labels)
        })
    }

    pub fn object_migration(&self) -> Result<ObjectMigration> {
        Ok(self
            .meta(MIGRATION_KEY)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default())
    }

    /// Rewrite up to `batch` pre-envelope objects into the compressed envelope (E20.7), resuming
    /// after the last hash handled. Safe to interrupt anywhere: each object is replaced
    /// atomically after a verified round trip, and the cursor is saved after the batch, so a
    /// crash repeats at most one batch of already-current objects.
    pub fn migrate_objects_step(&self, batch: usize) -> Result<ObjectMigration> {
        self.migrate_objects_step_with(batch, 1, &|| false)
    }

    /// [`Self::migrate_objects_step`] on `workers` threads at background priority (E26.5),
    /// checking `stop` between rounds of a few objects per worker: Pause takes effect after the
    /// objects in hand. The cursor only moves past objects that were handled.
    pub fn migrate_objects_step_with(
        &self,
        batch: usize,
        workers: usize,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<ObjectMigration> {
        const PER_WORKER: usize = 4;
        let mut progress = self.object_migration()?;
        if progress.complete {
            return Ok(progress);
        }
        let mut hashes = Vec::with_capacity(batch);
        let start_prefix = progress
            .after
            .as_deref()
            .map(|hash| hash[..hash.len().min(2)].to_string());
        'walk: for prefix in self.cache().prefixes()? {
            if start_prefix
                .as_deref()
                .is_some_and(|start| prefix.as_str() < start)
            {
                continue;
            }
            for hash in self.cache().hashes_in(&prefix)? {
                if progress
                    .after
                    .as_deref()
                    .is_some_and(|after| hash.as_str() <= after)
                {
                    continue;
                }
                if hashes.len() == batch {
                    break 'walk;
                }
                hashes.push(hash);
            }
        }
        let exhausted = hashes.len() < batch;
        let workers = workers.max(1);
        let cache = self.cache();
        let mut handled = 0;
        for round in hashes.chunks(workers * PER_WORKER) {
            if stop() {
                break;
            }
            let results: Vec<Result<Migration>> = if workers == 1 {
                round
                    .iter()
                    .map(|hash| cache.migrate_object(hash))
                    .collect()
            } else {
                std::thread::scope(|scope| {
                    let threads: Vec<_> = round
                        .chunks(PER_WORKER)
                        .map(|share| {
                            scope.spawn(move || {
                                crate::activity::lower_thread_priority();
                                share
                                    .iter()
                                    .map(|hash| cache.migrate_object(hash))
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    threads
                        .into_iter()
                        .flat_map(|thread| {
                            thread.join().unwrap_or_else(|_| {
                                vec![Err(anyhow::anyhow!("a compression worker panicked"))]
                            })
                        })
                        .collect()
                })
            };
            for (hash, result) in round.iter().zip(results) {
                match result? {
                    Migration::Rewritten { before, after } => {
                        progress.rewritten += 1;
                        progress.bytes_before += before;
                        progress.bytes_after += after;
                    }
                    Migration::Current => progress.current += 1,
                    Migration::Corrupt => {
                        log::warn!("stored object {hash} does not match its hash; left as is");
                        progress.corrupt += 1;
                    }
                    Migration::Missing => {}
                }
                progress.after = Some(hash.clone());
                handled += 1;
            }
        }
        if exhausted && handled == hashes.len() {
            progress.complete = true;
        }
        self.set_meta(MIGRATION_KEY, &serde_json::to_string(&progress)?)?;
        Ok(progress)
    }
}

/// What a stored object is, for one log line (E26.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectLabel {
    pub address: String,
    pub date: Option<i64>,
    pub subject: Option<String>,
}

/// The messages Remove downloaded history may delete; `?1` is the account, `?2` the cutoff.
const REMOVABLE_HISTORY: &str = "account_id = ?1 AND provider = 'gmail' AND date IS NOT NULL
    AND date < ?2 AND gmail_id NOT LIKE 'sent-%'
    AND id NOT IN (SELECT target_id FROM pending_op
                   WHERE target_kind = 'message' AND target_id IS NOT NULL
                     AND state NOT IN ('done', 'dead'))";

/// Every 64-character lowercase hex run in a JSON payload: the hashes a queued operation needs.
pub(super) fn hex_hashes_in(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_ascii_hexdigit())
        .filter(|run| run.len() == 64 && run.bytes().all(|b| !b.is_ascii_uppercase()))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewMessage, NewOp, ProviderRef};

    fn temp_store(name: &str) -> (Store, std::path::PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "snail-offline-{name}-{}-{nonce}",
            std::process::id()
        ));
        let paths = crate::paths::Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        };
        (Store::open(&paths).unwrap(), root)
    }

    fn age(store: &Store, hash: &str) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(store.cache().path(hash))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    fn gmail(account_id: i64, id: &str, date: i64, raw: &str, store: &Store) -> String {
        let hash = store.cache().put(raw.as_bytes()).unwrap();
        store
            .insert_message(&NewMessage {
                account_id,
                provider: Some(ProviderRef::Gmail {
                    id: id.into(),
                    thread_id: None,
                    history_id: None,
                }),
                date: Some(date),
                raw_hash: Some(hash.clone()),
                ..Default::default()
            })
            .unwrap();
        hash
    }

    #[test]
    fn the_policy_defaults_to_thirty_days_and_reads_leniently() {
        use serde_json::json;
        assert_eq!(OfflineHistory::default(), OfflineHistory::RecentDays(30));
        assert_eq!(
            OfflineHistory::from_json(&json!("all")),
            OfflineHistory::All
        );
        assert_eq!(
            OfflineHistory::from_json(&json!({"recent_days": 90})),
            OfflineHistory::RecentDays(90)
        );
        for bad in [
            json!(null),
            json!("forever"),
            json!(7),
            json!({"recent_days": 0}),
        ] {
            assert_eq!(OfflineHistory::from_json(&bad), OfflineHistory::default());
        }
        assert_eq!(
            serde_json::to_value(OfflineHistory::All).unwrap(),
            json!("all")
        );
        assert_eq!(OfflineHistory::All.recent_days(), 30);
    }

    #[test]
    fn history_state_round_trips_and_pauses() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "a@example.com", None, 0)
            .unwrap();
        assert_eq!(store.history_backfill(account).unwrap(), None);
        let mut state = HistoryBackfill::fresh("-in:spam", 10);
        state.listed = true;
        state.pending_ids = vec!["b".into(), "a".into()];
        state.next_page_token = Some("page2".into());
        store.set_history_backfill(account, &state).unwrap();
        assert_eq!(
            store.history_backfill(account).unwrap(),
            Some(state.clone())
        );
        // The live cursor is a different row.
        assert_eq!(store.get_sync_state(account, "gmail", "").unwrap(), None);

        store.set_history_paused(account, true, 20).unwrap();
        let paused = store.history_backfill(account).unwrap().unwrap();
        assert_eq!(paused.status, HistoryStatus::Paused);
        assert_eq!(paused.pause_reason, Some(PauseReason::User));
        assert_eq!(
            paused.pending_ids, state.pending_ids,
            "pausing keeps the cursor"
        );
        store.set_history_paused(account, false, 30).unwrap();
        assert_eq!(
            store.history_backfill(account).unwrap().unwrap().status,
            HistoryStatus::Running
        );
        store.clear_history_backfill(account).unwrap();
        assert_eq!(store.history_backfill(account).unwrap(), None);
    }

    #[test]
    fn clear_cache_keeps_mail_drafts_sends_and_feeds() {
        let (store, root) = temp_store("sweep");
        let account = store
            .insert_account("gmail", "a@example.com", None, 0)
            .unwrap();
        let mail = gmail(account, "m1", 100, "From: a\r\n\r\nkept", &store);
        let send = store.cache().put(b"queued send").unwrap();
        store
            .enqueue_op(&NewOp {
                account_id: account,
                target_kind: "message".into(),
                target_id: None,
                operation: "send".into(),
                payload_json: Some(format!("{{\"raw_hash\":\"{send}\"}}")),
                idempotency_key: format!("send:{send}"),
                now: 0,
            })
            .unwrap();
        let image = store
            .cache()
            .put_alias("https://img.test/a.png", b"png")
            .unwrap();
        let orphan = store.cache().put(b"nothing points here").unwrap();
        let fresh = store.cache().put(b"written a moment ago").unwrap();
        for hash in [&mail, &send, &image, &orphan] {
            age(&store, hash);
        }
        // A crash between create and rename leaves a temp file beside the object.
        let temp = store.cache().path(&format!("{}.tmp-1-0", mail));
        std::fs::write(&temp, b"half").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&temp)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();

        let sweep = store.clear_transient_cache().unwrap();
        assert_eq!(sweep.removed, 2, "{sweep:?}");
        assert!(store.cache().get(&mail).unwrap().is_some());
        assert!(store.cache().get(&send).unwrap().is_some());
        assert!(
            store.cache().get(&fresh).unwrap().is_some(),
            "young objects wait"
        );
        assert_eq!(store.cache().get(&orphan).unwrap(), None);
        assert_eq!(store.cache().get(&image).unwrap(), None);
        assert_eq!(
            store.cache().get_alias("https://img.test/a.png").unwrap(),
            None
        );
        assert!(!temp.exists(), "stale temp files go");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remove_history_deletes_only_old_local_mail_and_unshared_objects() {
        let (store, root) = temp_store("remove");
        let first = store
            .insert_account("gmail", "a@example.com", None, 0)
            .unwrap();
        let second = store
            .insert_account("gmail", "b@example.com", None, 0)
            .unwrap();
        let old = gmail(first, "old", 1_000, "From: a\r\n\r\nold", &store);
        let shared = gmail(first, "shared", 1_000, "From: a\r\n\r\nshared", &store);
        gmail(second, "shared", 1_000, "From: a\r\n\r\nshared", &store);
        let recent = gmail(first, "recent", 5_000, "From: a\r\n\r\nrecent", &store);
        let busy = gmail(first, "busy", 1_000, "From: a\r\n\r\nbusy", &store);
        let busy_id: i64 = store
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT id FROM message WHERE gmail_id = 'busy'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        store
            .enqueue_op(&NewOp {
                account_id: first,
                target_kind: "message".into(),
                target_id: Some(busy_id),
                operation: "archive".into(),
                payload_json: None,
                idempotency_key: "archive:busy".into(),
                now: 0,
            })
            .unwrap();

        assert_eq!(store.history_before_count(first, 2_000).unwrap(), 2);
        let removed = store.remove_history_before(first, 2_000).unwrap();
        assert_eq!(
            removed,
            RemovedHistory {
                messages: 2,
                objects: 1
            }
        );
        assert_eq!(store.cache().get(&old).unwrap(), None);
        assert!(
            store.cache().get(&shared).unwrap().is_some(),
            "the other account uses it"
        );
        assert!(store.cache().get(&recent).unwrap().is_some());
        assert!(
            store.cache().get(&busy).unwrap().is_some(),
            "a pending change keeps it"
        );
        assert!(!store.gmail_message_exists(first, "old").unwrap());
        assert!(store.gmail_message_exists(first, "recent").unwrap());
        assert!(store.gmail_message_exists(second, "shared").unwrap());
        assert_eq!(
            store
                .with_db(|conn| Ok(conn.query_row(
                    "SELECT count(*) FROM pending_op WHERE operation != 'archive'",
                    [],
                    |row| row.get::<_, i64>(0)
                )?))
                .unwrap(),
            0,
            "nothing is queued for Gmail"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_object_migration_runs_on_several_workers_and_stops_when_asked() {
        let (store, root) = temp_store("migrate-workers");
        let mut hashes = Vec::new();
        for index in 0..40 {
            let raw = format!("Subject: {index}\r\n\r\n{}", "line\r\n".repeat(300));
            let hash = crate::cache::hash_bytes(raw.as_bytes());
            let path = store.cache().path(&hash);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, raw.as_bytes()).unwrap();
            hashes.push((hash, raw));
        }
        // Asked to stop before starting: nothing moves, nothing is marked complete.
        let stopped = store.migrate_objects_step_with(64, 4, &|| true).unwrap();
        assert_eq!((stopped.rewritten, stopped.complete), (0, false));
        let rounds = std::sync::atomic::AtomicUsize::new(0);
        // Stop after the first round of 4 workers × 4 objects.
        let partial = store
            .migrate_objects_step_with(64, 4, &|| {
                rounds.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 1
            })
            .unwrap();
        assert_eq!((partial.rewritten, partial.complete), (16, false));
        let rest = store.migrate_objects_step_with(64, 4, &|| false).unwrap();
        assert_eq!((rest.rewritten, rest.current, rest.complete), (40, 0, true));
        // Every rewrite published a line with its true sizes.
        let lines = crate::activity::events_after(0);
        for (hash, raw) in &hashes {
            assert_eq!(store.cache().get(hash).unwrap().unwrap(), raw.as_bytes());
            assert!(lines.iter().any(|line| line.job == crate::activity::Job::Migrate
                && matches!(&line.kind, crate::activity::EventKind::Object { hash: h, original, stored, .. }
                    if h == hash && *original == raw.len() as u64 && stored < original)));
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_object_migration_resumes_and_finishes() {
        let (store, root) = temp_store("migrate");
        let account = store
            .insert_account("gmail", "a@example.com", None, 0)
            .unwrap();
        // Ten plain pre-E20 objects, written the way the old cache did.
        let mut hashes = Vec::new();
        for index in 0..10 {
            let raw = format!(
                "From: a\r\nSubject: {index}\r\n\r\n{}",
                "body line\r\n".repeat(200)
            );
            let hash = crate::cache::hash_bytes(raw.as_bytes());
            let path = store.cache().path(&hash);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, raw.as_bytes()).unwrap();
            store
                .insert_message(&NewMessage {
                    account_id: account,
                    raw_hash: Some(hash.clone()),
                    ..Default::default()
                })
                .unwrap();
            hashes.push((hash, raw));
        }
        let before = store.account_storage(account).unwrap();
        assert_eq!((before.objects, before.legacy), (10, 10));

        let first = store.migrate_objects_step(4).unwrap();
        assert_eq!((first.rewritten, first.complete), (4, false));
        // A restart: the cursor comes back from the store.
        let second = store.migrate_objects_step(4).unwrap();
        assert_eq!(second.rewritten, 8);
        let last = store.migrate_objects_step(4).unwrap();
        assert_eq!((last.rewritten, last.complete), (10, true));
        assert!(last.bytes_after < last.bytes_before);
        assert_eq!(
            (last.current, last.corrupt),
            (0, 0),
            "each object visited once: {last:?}"
        );
        assert_eq!(
            store.migrate_objects_step(4).unwrap(),
            last,
            "done stays done"
        );

        let after = store.account_storage(account).unwrap();
        assert_eq!((after.objects, after.legacy), (10, 0));
        assert_eq!(after.logical, before.logical);
        assert!(after.ratio().unwrap() > 2.0, "{after:?}");
        for (hash, raw) in hashes {
            assert_eq!(store.cache().get(&hash).unwrap().unwrap(), raw.as_bytes());
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hashes_are_found_in_operation_payloads() {
        let hash = "ab".repeat(32);
        let payload = format!("{{\"raw_hash\":\"{hash}\",\"n\":12}}");
        assert_eq!(hex_hashes_in(&payload).collect::<Vec<_>>(), vec![hash]);
    }
}
