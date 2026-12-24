//! The mail archive's jobs (backlog E23): packing settled months, compaction and recompression,
//! crash recovery, verification, export, and storage numbers. The file format is in
//! [`crate::archive::pack`]; reads go through [`crate::cache::CacheStore::get`].
//!
//! Packing is ordered so a crash at any point loses nothing: write and fsync a temporary pack,
//! read it back, rename it into place, record it in one transaction, and only then delete the
//! loose objects it replaced. [`Store::recover_archive`] finishes or undoes whatever a crash
//! interrupted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension as _, params};

use super::Store;
use super::offline_history::{HistoryStatus, hex_hashes_in};
use crate::archive::pack::{self, PackCodec, PackIndex};
use crate::cache::decode_verified;

/// A month is packed this long after it ends, so mail still being triaged stays loose (E23
/// decision 3).
pub const PACK_AFTER_DAYS: i64 = 60;
/// A pack is rewritten once this share of its bytes belongs to deleted messages.
pub const DEAD_FRACTION: f64 = 0.25;
/// `meta` key: the codec Recompress is rewriting packs to (E23.8, E24.4), as "codec:level"
/// bytes, e.g. "1:19" for zstd 19 or "2:137" for xz 9 extreme.
const RECOMPRESS_KEY: &str = "archive.recompress-level";
/// `meta` key: set while the user has paused Recompress.
const RECOMPRESS_PAUSED_KEY: &str = "archive.recompress-paused";

/// What one step of the archive job did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveWork {
    Packed {
        account_id: i64,
        month: String,
        messages: u64,
        logical: u64,
        physical: u64,
    },
    Compacted {
        account_id: i64,
        month: String,
        packs: usize,
        kept: u64,
        dropped: u64,
        /// The rewritten pack's messages and file size; 0 when nothing was kept.
        logical: u64,
        physical: u64,
    },
    Idle,
}

/// Packing at a glance, for Settings → Storage (E23.12).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveStatus {
    pub packs: u64,
    pub packed_messages: u64,
    pub packed_logical: u64,
    pub packed_physical: u64,
    /// Account-months old enough to pack and not packed yet.
    pub months_waiting: u64,
    pub deleted_in_packs: u64,
    pub recompress_to: Option<PackCodec>,
    pub recompress_paused: bool,
    pub packs_to_recompress: u64,
}

/// One year of one account (E23.12). Disk sizes are allocated blocks, so filesystem
/// compression shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct YearStorage {
    pub year: i32,
    pub messages: u64,
    pub logical: u64,
    pub loose_messages: u64,
    pub loose_disk: u64,
    pub packed_messages: u64,
    pub packed_disk: u64,
}

/// A message whose stored bytes failed verification (E23.10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DamagedMessage {
    pub hash: String,
    /// The pack's path, or `None` for a loose object.
    pub pack: Option<String>,
    pub account_id: Option<i64>,
    pub gmail_id: Option<String>,
    pub subject: Option<String>,
    pub date: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub packs: u64,
    pub packed_messages: u64,
    pub loose_objects: u64,
    pub damaged: Vec<DamagedMessage>,
}

/// Which mail to export (E23.11). Empty fields mean everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportFilter {
    pub account_id: Option<i64>,
    pub mailbox_id: Option<i64>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportReport {
    pub messages: u64,
    /// Messages whose bytes are not stored (never downloaded, or damaged).
    pub missing: u64,
    pub bytes: u64,
}

/// One message as export sees it.
#[derive(Clone, Debug)]
pub struct ExportedMessage {
    pub id: i64,
    pub date: Option<i64>,
    pub from_addr: Option<String>,
}

/// Account, Gmail id, subject and date of the message a damaged hash belongs to.
type MessageDetails = (i64, Option<String>, Option<String>, Option<i64>);

fn month_of(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0)
        .map(|time| time.format("%Y-%m").to_string())
        .unwrap_or_default()
}

/// Bytes a file takes on disk: allocated blocks where the platform says, else its length.
pub fn allocated_bytes(path: &Path) -> u64 {
    let Ok(metadata) = std::fs::metadata(path) else {
        return 0;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        metadata.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        metadata.len()
    }
}

impl Store {
    fn archive_root(&self) -> Option<PathBuf> {
        self.cache()
            .archive()
            .map(|archive| archive.root().to_path_buf())
    }

    /// Hashes queued operations still need (an outbox send): never packed or dropped.
    fn operation_hashes(&self) -> Result<HashSet<String>> {
        self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT payload_json FROM pending_op WHERE payload_json IS NOT NULL")?;
            let mut hashes = HashSet::new();
            for payload in statement.query_map([], |row| row.get::<_, String>(0))? {
                hashes.extend(hex_hashes_in(&payload?));
            }
            Ok(hashes)
        })
    }

    /// Account-months ready to pack, oldest first: provider mail (not drafts, not sent
    /// stand-ins) dated before the packing cutoff and not packed yet.
    fn months_to_pack(&self, now: i64) -> Result<Vec<(i64, String)>> {
        let cutoff = month_of(now - PACK_AFTER_DAYS * 86_400);
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT m.account_id, strftime('%Y-%m', m.date, 'unixepoch') AS month
                 FROM message m
                 WHERE m.provider IN ('gmail', 'imap') AND m.raw_hash IS NOT NULL
                   AND m.date IS NOT NULL
                   AND (m.gmail_id IS NULL OR m.gmail_id NOT LIKE 'sent-%')
                   AND strftime('%Y-%m', m.date, 'unixepoch') < ?1
                   AND NOT EXISTS (SELECT 1 FROM archive_entry e WHERE e.raw_hash = m.raw_hash)
                 GROUP BY 1, 2
                 ORDER BY 2, 1",
            )?;
            Ok(statement
                .query_map([&cutoff], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The month an account's complete-history download may still be filling: the oldest one
    /// it has, while the download runs newest-first (E20). Packing waits for it.
    fn month_being_filled(&self, account_id: i64) -> Result<Option<String>> {
        let running = self
            .history_backfill(account_id)?
            .is_some_and(|job| job.status == HistoryStatus::Running);
        if !running {
            return Ok(None);
        }
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT strftime('%Y-%m', min(date), 'unixepoch') FROM message
                     WHERE account_id = ?1 AND date IS NOT NULL",
                    [account_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    fn next_pack_path(&self, root: &Path, account_id: i64, month: &str) -> String {
        let mut number = 1;
        loop {
            let relative = format!("{account_id}/{month}-{number}.snailpack");
            if !root.join(&relative).exists() {
                return relative;
            }
            number += 1;
        }
    }

    /// Record a written pack: one transaction for the pack, its frames and its entries.
    fn record_pack(
        &self,
        account_id: i64,
        month: &str,
        relative: &str,
        index: &PackIndex,
        physical: u64,
        now: i64,
    ) -> Result<i64> {
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO archive_pack (account_id, month, path, codec, level, frames, entries,
                    bytes_logical, bytes_physical, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    account_id,
                    month,
                    relative,
                    index.codec.bytes().0,
                    index.codec.bytes().1,
                    index.frames.len() as i64,
                    index.entries.len() as i64,
                    index.logical_bytes() as i64,
                    physical as i64,
                    now
                ],
            )?;
            let pack_id = tx.last_insert_rowid();
            {
                let mut frames = tx.prepare(
                    "INSERT INTO archive_frame (pack_id, frame, offset, compressed, logical, checksum)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                for (number, frame) in index.frames.iter().enumerate() {
                    frames.execute(params![
                        pack_id,
                        number as i64,
                        frame.offset as i64,
                        frame.compressed,
                        frame.logical,
                        frame.checksum.to_vec()
                    ])?;
                }
                let mut entries = tx.prepare(
                    "INSERT OR IGNORE INTO archive_entry (raw_hash, pack_id, frame, offset, length)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for entry in &index.entries {
                    entries.execute(params![
                        entry.hash,
                        pack_id,
                        entry.frame,
                        entry.offset,
                        entry.length
                    ])?;
                }
            }
            tx.commit()?;
            Ok(pack_id)
        })
    }

    /// Delete the loose objects a recorded pack replaced, then note that it is done.
    fn clear_loose_for(&self, pack_id: i64) -> Result<()> {
        let operations = self.operation_hashes()?;
        let hashes = self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT raw_hash FROM archive_entry WHERE pack_id = ?1")?;
            Ok(statement
                .query_map([pack_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for hash in hashes {
            if !operations.contains(&hash) {
                self.cache().remove(&hash)?;
            }
        }
        self.with_db(|conn| {
            conn.execute(
                "UPDATE archive_pack SET loose_cleared = 1 WHERE id = ?1",
                [pack_id],
            )?;
            Ok(())
        })
    }

    /// Pack one settled account-month (E23.5). Returns [`ArchiveWork::Idle`] when nothing is
    /// ready, or when the store has no archive directory (an in-memory store).
    pub fn pack_step(&self, codec: PackCodec, now: i64) -> Result<ArchiveWork> {
        let Some(root) = self.archive_root() else {
            return Ok(ArchiveWork::Idle);
        };
        let operations = self.operation_hashes()?;
        let mut filling: HashMap<i64, Option<String>> = HashMap::new();
        for (account_id, month) in self.months_to_pack(now)? {
            let skip = match filling.get(&account_id) {
                Some(month_filling) => month_filling.clone(),
                None => {
                    let month_filling = self.month_being_filled(account_id)?;
                    filling.insert(account_id, month_filling.clone());
                    month_filling
                }
            };
            if skip.as_deref() == Some(month.as_str()) {
                continue;
            }
            // The month's distinct originals, in date order: related mail compresses together.
            let hashes: Vec<String> = self.with_db(|conn| {
                let mut statement = conn.prepare(
                    "SELECT m.raw_hash, min(m.date) AS first
                     FROM message m
                     WHERE m.account_id = ?1 AND m.provider IN ('gmail', 'imap')
                       AND m.raw_hash IS NOT NULL AND m.date IS NOT NULL
                       AND (m.gmail_id IS NULL OR m.gmail_id NOT LIKE 'sent-%')
                       AND strftime('%Y-%m', m.date, 'unixepoch') = ?2
                       AND NOT EXISTS (SELECT 1 FROM archive_entry e WHERE e.raw_hash = m.raw_hash)
                     GROUP BY m.raw_hash
                     ORDER BY first, m.raw_hash",
                )?;
                Ok(statement
                    .query_map(params![account_id, month], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })?;
            let hashes: Vec<String> = hashes
                .into_iter()
                .filter(|hash| !operations.contains(hash) && self.cache().path(hash).is_file())
                .collect();
            if hashes.is_empty() {
                continue;
            }
            let relative = self.next_pack_path(&root, account_id, &month);
            let path = root.join(&relative);
            let cache = self.cache();
            // Streamed: one message read at a time; a damaged loose object stays loose.
            let messages = hashes.iter().filter_map(|hash| {
                let stored = std::fs::read(cache.path(hash)).ok()?;
                match decode_verified(hash, &stored) {
                    Ok(bytes) => Some(bytes),
                    Err(error) => {
                        log::warn!("not packing {hash}: {error:#}");
                        None
                    }
                }
            });
            let index = pack::write_pack(&path, codec, messages)?;
            if index.entries.is_empty() {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let physical = std::fs::metadata(&path)?.len();
            let pack_id = self.record_pack(account_id, &month, &relative, &index, physical, now)?;
            self.clear_loose_for(pack_id)?;
            return Ok(ArchiveWork::Packed {
                account_id,
                month,
                messages: index.entries.len() as u64,
                logical: index.logical_bytes(),
                physical,
            });
        }
        Ok(ArchiveWork::Idle)
    }

    /// Record which packed messages no longer belong to any message (E23.6). A hash that comes
    /// back (the same message imported again) loses its tombstone.
    fn refresh_tombstones(&self, now: i64) -> Result<()> {
        let operations = self.operation_hashes()?;
        self.with_db(|conn| {
            conn.execute(
                "DELETE FROM archive_tombstone
                 WHERE EXISTS (SELECT 1 FROM message m WHERE m.raw_hash = archive_tombstone.raw_hash)",
                [],
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO archive_tombstone (pack_id, raw_hash, deleted_at)
                 SELECT e.pack_id, e.raw_hash, ?1 FROM archive_entry e
                 WHERE NOT EXISTS (SELECT 1 FROM message m WHERE m.raw_hash = e.raw_hash)",
                [now],
            )?;
            let mut statement = conn.prepare("DELETE FROM archive_tombstone WHERE raw_hash = ?1")?;
            for hash in &operations {
                statement.execute([hash])?;
            }
            Ok(())
        })
    }

    /// What Recompress is rewriting packs to, while it runs.
    pub fn recompress_to(&self) -> Result<Option<PackCodec>> {
        Ok(self.meta(RECOMPRESS_KEY)?.and_then(|value| {
            let (codec, level) = value.split_once(':')?;
            PackCodec::from_bytes(codec.parse().ok()?, level.parse().ok()?)
        }))
    }

    /// Start Recompress (E23.8, E24.4): packs at any other codec or level are rewritten at
    /// `codec`, one month at a time, zstd to xz or back.
    pub fn start_recompress(&self, codec: PackCodec) -> Result<()> {
        self.set_recompress_paused(false)?;
        let (codec, level) = codec.bytes();
        self.set_meta(RECOMPRESS_KEY, &format!("{codec}:{level}"))
    }

    pub fn recompress_paused(&self) -> Result<bool> {
        Ok(self.meta(RECOMPRESS_PAUSED_KEY)?.is_some())
    }

    /// Pause or resume Recompress. Packing new months and compaction carry on: they do not
    /// rewrite settled packs for a level change.
    pub fn set_recompress_paused(&self, paused: bool) -> Result<()> {
        if paused {
            self.set_meta(RECOMPRESS_PAUSED_KEY, "1")
        } else {
            self.with_db(|conn| {
                conn.execute("DELETE FROM meta WHERE key = ?1", [RECOMPRESS_PAUSED_KEY])?;
                Ok(())
            })
        }
    }

    /// The account-month the compactor should rewrite next, and the codec to write it with.
    fn month_to_compact(&self, codec: PackCodec) -> Result<Option<(i64, String, PackCodec)>> {
        let recompress = self.recompress_to()?;
        let paused = self.recompress_paused()?;
        self.with_db(|conn| {
            // Several packs for one month (older mail arrived after it was packed).
            let merge: Option<(i64, String)> = conn
                .query_row(
                    "SELECT account_id, month FROM archive_pack
                     GROUP BY account_id, month HAVING count(*) > 1
                     ORDER BY month LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((account, month)) = merge {
                return Ok(Some((account, month, recompress.unwrap_or(codec))));
            }
            // A quarter of a pack belongs to deleted mail.
            let dead: Option<(i64, String)> = conn
                .query_row(
                    "SELECT p.account_id, p.month FROM archive_pack p
                     JOIN archive_tombstone t ON t.pack_id = p.id
                     JOIN archive_entry e ON e.pack_id = t.pack_id AND e.raw_hash = t.raw_hash
                     GROUP BY p.id
                     HAVING sum(e.length) > ?1 * p.bytes_logical
                     ORDER BY p.month LIMIT 1",
                    [DEAD_FRACTION],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((account, month)) = dead {
                return Ok(Some((account, month, recompress.unwrap_or(codec))));
            }
            if let Some(target) = recompress.filter(|_| !paused) {
                let other: Option<(i64, String)> = conn
                    .query_row(
                        "SELECT account_id, month FROM archive_pack
                         WHERE codec != ?1 OR level != ?2
                         ORDER BY month LIMIT 1",
                        params![target.bytes().0, target.bytes().1],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((account, month)) = other {
                    return Ok(Some((account, month, target)));
                }
            }
            Ok(None)
        })
    }

    /// Rewrite one account-month's packs (E23.6, E23.8): merge them, drop deleted mail, and write
    /// at the given level. Nothing is dropped that cannot be read back: if a live message's
    /// packed copy is damaged and no loose copy exists, the month is left for Verify to repair.
    pub fn compact_step(&self, codec: PackCodec, now: i64) -> Result<ArchiveWork> {
        let Some(root) = self.archive_root() else {
            return Ok(ArchiveWork::Idle);
        };
        self.refresh_tombstones(now)?;
        let Some((account_id, month, codec)) = self.month_to_compact(codec)? else {
            if self.recompress_to()?.is_some() && !self.recompress_paused()? {
                self.with_db(|conn| {
                    conn.execute("DELETE FROM meta WHERE key = ?1", [RECOMPRESS_KEY])?;
                    Ok(())
                })?;
            }
            return Ok(ArchiveWork::Idle);
        };
        self.compact_month(&root, account_id, &month, codec, now)
    }

    /// Rewrite the month a damaged pack belongs to, after Repair put good copies of its damaged
    /// messages back as loose objects (E23.10): they go into the new pack and the loose copies
    /// are removed. Returns [`ArchiveWork::Idle`] if a damaged message still has no good copy.
    pub fn repack(&self, pack: &str, now: i64) -> Result<ArchiveWork> {
        let Some(root) = self.archive_root() else {
            return Ok(ArchiveWork::Idle);
        };
        let target: Option<(i64, String, u8, u8)> = self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT account_id, month, codec, level FROM archive_pack WHERE path = ?1",
                    [pack],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?)
        })?;
        let Some((account_id, month, codec, level)) = target else {
            return Ok(ArchiveWork::Idle);
        };
        // Repacked as it was, unless Recompress is moving everything elsewhere.
        let codec = match self.recompress_to()? {
            Some(target) => target,
            None => PackCodec::from_bytes(codec, level).unwrap_or_default(),
        };
        self.refresh_tombstones(now)?;
        self.compact_month(&root, account_id, &month, codec, now)
    }

    fn compact_month(
        &self,
        root: &Path,
        account_id: i64,
        month: &str,
        codec: PackCodec,
        now: i64,
    ) -> Result<ArchiveWork> {
        let month = month.to_string();
        let (packs, dead): (Vec<(i64, String)>, HashSet<String>) = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, path FROM archive_pack WHERE account_id = ?1 AND month = ?2 ORDER BY id",
            )?;
            let packs = statement
                .query_map(params![account_id, month], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut statement = conn.prepare(
                "SELECT t.raw_hash FROM archive_tombstone t JOIN archive_pack p ON p.id = t.pack_id
                 WHERE p.account_id = ?1 AND p.month = ?2",
            )?;
            let dead = statement
                .query_map(params![account_id, month], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?;
            Ok((packs, dead))
        })?;

        // Live messages, decompressed a pack at a time. A month is at most a few thousand
        // messages, so its live bytes are held while the new pack is written.
        let mut seen = HashSet::new();
        let mut live: Vec<Vec<u8>> = Vec::new();
        let mut dropped = 0u64;
        // Damaged packed messages taken from a good loose copy; the copies go once the new pack
        // is recorded.
        let mut restored = Vec::new();
        for (pack_id, relative) in &packs {
            let damaged = match pack::read_all(&root.join(relative), |entry, bytes| {
                if dead.contains(&entry.hash) {
                    dropped += 1;
                } else if seen.insert(entry.hash.clone()) {
                    live.push(bytes);
                }
                Ok(())
            }) {
                Ok(damaged) => damaged,
                // A pack whose table cannot be read: every message it was recorded with.
                Err(error) => {
                    log::warn!("pack {relative} cannot be read: {error:#}");
                    self.with_db(|conn| {
                        let mut statement =
                            conn.prepare("SELECT raw_hash FROM archive_entry WHERE pack_id = ?1")?;
                        Ok(statement
                            .query_map([pack_id], |row| row.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?)
                    })?
                }
            };
            for hash in damaged {
                if dead.contains(&hash) || seen.contains(&hash) {
                    continue;
                }
                let loose = std::fs::read(self.cache().path(&hash))
                    .ok()
                    .and_then(|stored| decode_verified(&hash, &stored).ok());
                let Some(bytes) = loose else {
                    log::warn!(
                        "pack {relative}: {hash} is damaged and has no other copy; leaving the \
                         month as it is until it is repaired"
                    );
                    return Ok(ArchiveWork::Idle);
                };
                seen.insert(hash.clone());
                live.push(bytes);
                restored.push(hash);
            }
        }
        let kept = live.len() as u64;
        let new_pack = if live.is_empty() {
            None
        } else {
            let relative = self.next_pack_path(root, account_id, &month);
            let path = root.join(&relative);
            let index = pack::write_pack(&path, codec, live)?;
            let physical = std::fs::metadata(&path)?.len();
            Some((relative, index, physical))
        };
        // One transaction: the new pack in, the old ones out. A crash before it leaves an orphan
        // file for recovery to delete; after it, old files that recovery deletes.
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            for (id, _) in &packs {
                tx.execute("DELETE FROM archive_pack WHERE id = ?1", [id])?;
            }
            tx.commit()?;
            Ok(())
        })?;
        if let Some((relative, index, physical)) = &new_pack {
            let pack_id = self.record_pack(account_id, &month, relative, index, *physical, now)?;
            self.with_db(|conn| {
                conn.execute(
                    "UPDATE archive_pack SET loose_cleared = 1 WHERE id = ?1",
                    [pack_id],
                )?;
                Ok(())
            })?;
        }
        if let Some(archive) = self.cache().archive() {
            archive.forget_frames();
        }
        for (_, relative) in &packs {
            let _ = std::fs::remove_file(root.join(relative));
        }
        if new_pack.is_some() {
            let operations = self.operation_hashes()?;
            for hash in restored.iter().filter(|hash| !operations.contains(*hash)) {
                self.cache().remove(hash)?;
            }
        }
        let (logical, physical) = new_pack.as_ref().map_or((0, 0), |(_, index, physical)| {
            (index.logical_bytes(), *physical)
        });
        Ok(ArchiveWork::Compacted {
            account_id,
            month,
            packs: packs.len(),
            kept,
            dropped,
            logical,
            physical,
        })
    }

    /// Finish or undo what a crash interrupted (E23.5): delete temp files and packs nothing
    /// records, forget packs whose file is gone, and delete loose objects a recorded pack
    /// already holds. Run once at launch, before the archive job starts.
    pub fn recover_archive(&self) -> Result<()> {
        let Some(root) = self.archive_root() else {
            return Ok(());
        };
        let recorded: HashSet<String> = self.with_db(|conn| {
            let mut statement = conn.prepare("SELECT path FROM archive_pack")?;
            Ok(statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?)
        })?;
        if root.is_dir() {
            for account in std::fs::read_dir(&root)? {
                let account = account?;
                if !account.file_type()?.is_dir() {
                    continue;
                }
                for file in std::fs::read_dir(account.path())? {
                    let file = file?;
                    let name = file.file_name().to_string_lossy().into_owned();
                    let relative = format!("{}/{name}", account.file_name().to_string_lossy());
                    if name.contains(".tmp-")
                        || (name.ends_with(".snailpack") && !recorded.contains(&relative))
                    {
                        log::info!("archive recovery: removing {relative}");
                        let _ = std::fs::remove_file(file.path());
                    }
                }
            }
        }
        for relative in &recorded {
            if !root.join(relative).is_file() {
                log::warn!(
                    "archive recovery: pack {relative} is missing; its mail is fetched again when opened"
                );
                self.with_db(|conn| {
                    conn.execute("DELETE FROM archive_pack WHERE path = ?1", [relative])?;
                    Ok(())
                })?;
            }
        }
        let uncleared: Vec<i64> = self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT id FROM archive_pack WHERE loose_cleared = 0")?;
            Ok(statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for pack_id in uncleared {
            self.clear_loose_for(pack_id)?;
        }
        Ok(())
    }

    /// Before an account is removed: copy out every packed message another account still uses,
    /// then delete the account's packs (E23.6).
    pub(super) fn remove_account_packs(&self, account_id: i64) -> Result<()> {
        let Some(root) = self.archive_root() else {
            return Ok(());
        };
        let packs: Vec<(i64, String)> = self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT id, path FROM archive_pack WHERE account_id = ?1")?;
            Ok(statement
                .query_map([account_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        if packs.is_empty() {
            return Ok(());
        }
        let operations = self.operation_hashes()?;
        for (pack_id, relative) in &packs {
            let shared: HashSet<String> = self.with_db(|conn| {
                let mut statement = conn.prepare(
                    "SELECT DISTINCT e.raw_hash FROM archive_entry e
                     JOIN message m ON m.raw_hash = e.raw_hash
                     WHERE e.pack_id = ?1 AND m.account_id != ?2",
                )?;
                Ok(statement
                    .query_map(params![pack_id, account_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?)
            })?;
            let path = root.join(relative);
            if (!shared.is_empty() || !operations.is_empty()) && path.is_file() {
                pack::read_all(&path, |entry, bytes| {
                    if shared.contains(&entry.hash) || operations.contains(&entry.hash) {
                        self.cache().put_loose(&bytes)?;
                    }
                    Ok(())
                })?;
            }
            self.with_db(|conn| {
                conn.execute("DELETE FROM archive_pack WHERE id = ?1", [pack_id])?;
                Ok(())
            })?;
            let _ = std::fs::remove_file(path);
        }
        if let Some(archive) = self.cache().archive() {
            archive.forget_frames();
        }
        Ok(())
    }

    pub fn archive_status(&self, now: i64) -> Result<ArchiveStatus> {
        let waiting = self.months_to_pack(now)?.len() as u64;
        let recompress = self.recompress_to()?;
        let recompress_paused = self.recompress_paused()?;
        self.with_db(|conn| {
            let (packs, messages, logical, physical): (i64, i64, i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(entries), 0), coalesce(sum(bytes_logical), 0),
                        coalesce(sum(bytes_physical), 0)
                 FROM archive_pack",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            let deleted: i64 =
                conn.query_row("SELECT count(*) FROM archive_tombstone", [], |row| {
                    row.get(0)
                })?;
            let to_recompress: i64 = match recompress {
                Some(target) => conn.query_row(
                    "SELECT count(*) FROM archive_pack WHERE codec != ?1 OR level != ?2",
                    params![target.bytes().0, target.bytes().1],
                    |row| row.get(0),
                )?,
                None => 0,
            };
            Ok(ArchiveStatus {
                packs: packs as u64,
                packed_messages: messages as u64,
                packed_logical: logical as u64,
                packed_physical: physical as u64,
                months_waiting: waiting,
                deleted_in_packs: deleted as u64,
                recompress_to: recompress,
                recompress_paused,
                packs_to_recompress: to_recompress as u64,
            })
        })
    }

    /// Packs written with another codec or level than `codec`: what Recompress would rewrite,
    /// and their original bytes.
    pub fn packs_not_at(&self, codec: PackCodec) -> Result<(u64, u64)> {
        self.with_db(|conn| {
            let (count, bytes): (i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(bytes_logical), 0) FROM archive_pack
                 WHERE codec != ?1 OR level != ?2",
                params![codec.bytes().0, codec.bytes().1],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((count as u64, bytes as u64))
        })
    }

    /// One account's mail by year: loose and packed, original and on-disk sizes (E23.12).
    pub fn storage_by_year(&self, account_id: i64) -> Result<Vec<YearStorage>> {
        let root = self.archive_root();
        let mut years: BTreeMap<i32, YearStorage> = BTreeMap::new();
        // Packed: each message's share of its pack's allocated blocks.
        let packed: Vec<(i32, i64, i64, i64, String, i64)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT CAST(m.y AS INTEGER), count(*), sum(e.length), p.id, p.path, p.bytes_logical
                 FROM (SELECT DISTINCT strftime('%Y', date, 'unixepoch') AS y, raw_hash FROM message
                       WHERE account_id = ?1 AND raw_hash IS NOT NULL AND date IS NOT NULL) m
                 JOIN archive_entry e ON e.raw_hash = m.raw_hash
                 JOIN archive_pack p ON p.id = e.pack_id
                 GROUP BY m.y, p.id",
            )?;
            Ok(statement
                .query_map([account_id], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut pack_disk: HashMap<i64, u64> = HashMap::new();
        for (year, count, length, pack_id, relative, logical) in packed {
            let disk = *pack_disk.entry(pack_id).or_insert_with(|| {
                root.as_ref()
                    .map_or(0, |root| allocated_bytes(&root.join(&relative)))
            });
            let entry = years.entry(year).or_insert_with(|| YearStorage {
                year,
                ..Default::default()
            });
            entry.packed_messages += count as u64;
            entry.messages += count as u64;
            entry.logical += length as u64;
            if logical > 0 {
                entry.packed_disk += (disk as f64 * length as f64 / logical as f64) as u64;
            }
        }
        // Loose: each object's own blocks.
        let loose: Vec<(i32, String)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT DISTINCT CAST(strftime('%Y', date, 'unixepoch') AS INTEGER), raw_hash
                 FROM message m
                 WHERE account_id = ?1 AND raw_hash IS NOT NULL AND date IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM archive_entry e WHERE e.raw_hash = m.raw_hash)",
            )?;
            Ok(statement
                .query_map([account_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for (year, hash) in loose {
            let path = self.cache().path(&hash);
            let Ok(stat) = crate::cache::object_stat(&path) else {
                continue;
            };
            let entry = years.entry(year).or_insert_with(|| YearStorage {
                year,
                ..Default::default()
            });
            entry.messages += 1;
            entry.loose_messages += 1;
            entry.logical += stat.logical;
            entry.loose_disk += allocated_bytes(&path);
        }
        Ok(years.into_values().rev().collect())
    }

    /// Sizes inside the SQLite file, when the build can say (`dbstat`): messages with their
    /// stored text, and the search index (E23.12).
    pub fn database_breakdown(&self) -> Result<Option<(u64, u64)>> {
        self.with_db(|conn| {
            let sizes = conn.query_row(
                "SELECT coalesce(sum(CASE WHEN name = 'message' THEN pgsize END), 0),
                        coalesce(sum(CASE WHEN name LIKE 'message_fts%' THEN pgsize END), 0)
                 FROM dbstat",
                [],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
            );
            Ok(sizes.ok())
        })
    }

    /// Verify everything stored (E23.10): every pack frame and message, and every loose object.
    /// `progress` gets (done, total) in packs plus loose prefix directories.
    pub fn verify_archive(
        &self,
        now: i64,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<VerifyReport> {
        let mut report = VerifyReport::default();
        let mut damaged: Vec<(String, Option<String>)> = Vec::new();
        let packs: Vec<(i64, String)> = self.with_db(|conn| {
            let mut statement = conn.prepare("SELECT id, path FROM archive_pack ORDER BY id")?;
            Ok(statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let prefixes = self.cache().prefixes()?;
        let total = (packs.len() + prefixes.len()) as u64;
        let mut done = 0;
        if let Some(root) = self.archive_root() {
            for (pack_id, relative) in &packs {
                report.packs += 1;
                match pack::verify(&root.join(relative)) {
                    Ok((index, bad)) => {
                        report.packed_messages += index.entries.len() as u64;
                        damaged.extend(bad.into_iter().map(|hash| (hash, Some(relative.clone()))));
                        self.with_db(|conn| {
                            conn.execute(
                                "UPDATE archive_pack SET verified_at = ?2 WHERE id = ?1",
                                params![pack_id, now],
                            )?;
                            Ok(())
                        })?;
                    }
                    Err(error) => {
                        log::warn!("pack {relative} cannot be read: {error:#}");
                        let hashes: Vec<String> = self.with_db(|conn| {
                            let mut statement = conn
                                .prepare("SELECT raw_hash FROM archive_entry WHERE pack_id = ?1")?;
                            Ok(statement
                                .query_map([pack_id], |row| row.get::<_, String>(0))?
                                .collect::<rusqlite::Result<Vec<_>>>()?)
                        })?;
                        report.packed_messages += hashes.len() as u64;
                        damaged.extend(
                            hashes
                                .into_iter()
                                .map(|hash| (hash, Some(relative.clone()))),
                        );
                    }
                }
                done += 1;
                progress(done, total);
            }
        }
        for prefix in prefixes {
            for hash in self.cache().hashes_in(&prefix)? {
                report.loose_objects += 1;
                let ok = std::fs::read(self.cache().path(&hash))
                    .ok()
                    .is_some_and(|stored| decode_verified(&hash, &stored).is_ok());
                if !ok {
                    damaged.push((hash, None));
                }
            }
            done += 1;
            progress(done, total);
        }
        // A damaged packed copy that a good loose copy shadows is not damage anyone sees.
        damaged.retain(|(hash, pack)| {
            pack.is_none()
                || !std::fs::read(self.cache().path(hash))
                    .ok()
                    .is_some_and(|stored| decode_verified(hash, &stored).is_ok())
        });
        for (hash, pack) in damaged {
            let details: Option<MessageDetails> = self.with_db(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT account_id, gmail_id, subject, date FROM message
                             WHERE raw_hash = ?1 OR body_hash = ?1 ORDER BY id LIMIT 1",
                        [&hash],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?)
            })?;
            let (account_id, gmail_id, subject, date) = match details {
                Some((account, gmail, subject, date)) => (Some(account), gmail, subject, date),
                None => (None, None, None, None),
            };
            report.damaged.push(DamagedMessage {
                hash,
                pack,
                account_id,
                gmail_id,
                subject,
                date,
            });
        }
        Ok(report)
    }

    /// The ids of the stored messages matching `filter`, oldest first. Read each with
    /// [`Store::raw_bytes`].
    pub fn stored_message_ids(&self, filter: &ExportFilter) -> Result<Vec<i64>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id FROM message
                 WHERE raw_hash IS NOT NULL
                   AND (?1 IS NULL OR account_id = ?1) AND (?2 IS NULL OR mailbox_id = ?2)
                   AND (?3 IS NULL OR date >= ?3) AND (?4 IS NULL OR date < ?4)
                 ORDER BY date, id",
            )?;
            Ok(statement
                .query_map(
                    params![
                        filter.account_id,
                        filter.mailbox_id,
                        filter.since,
                        filter.until
                    ],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Every stored message matching `filter`, oldest first, with its original bytes (E23.11).
    pub fn export_messages(
        &self,
        filter: &ExportFilter,
        mut each: impl FnMut(&ExportedMessage, &[u8]) -> Result<()>,
    ) -> Result<ExportReport> {
        let rows: Vec<(ExportedMessage, Option<String>)> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, date, from_addr, raw_hash FROM message
                 WHERE (?1 IS NULL OR account_id = ?1) AND (?2 IS NULL OR mailbox_id = ?2)
                   AND (?3 IS NULL OR date >= ?3) AND (?4 IS NULL OR date < ?4)
                   AND (gmail_id IS NULL OR gmail_id NOT LIKE 'sent-%')
                 ORDER BY date, id",
            )?;
            Ok(statement
                .query_map(
                    params![
                        filter.account_id,
                        filter.mailbox_id,
                        filter.since,
                        filter.until
                    ],
                    |row| {
                        Ok((
                            ExportedMessage {
                                id: row.get(0)?,
                                date: row.get(1)?,
                                from_addr: row.get(2)?,
                            },
                            row.get(3)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut report = ExportReport::default();
        for (message, hash) in rows {
            let bytes = match hash.as_deref().map(|hash| self.cache().get(hash)) {
                Some(Ok(Some(bytes))) => bytes,
                _ => {
                    report.missing += 1;
                    continue;
                }
            };
            each(&message, &bytes)?;
            report.messages += 1;
            report.bytes += bytes.len() as u64;
        }
        Ok(report)
    }

    /// Export as one mbox file (mboxrd quoting, LF line ends), which Thunderbird and Apple Mail
    /// import (E23.11).
    pub fn export_mbox(&self, filter: &ExportFilter, path: &Path) -> Result<ExportReport> {
        let temp = path.with_extension("mbox.partial");
        let file =
            std::fs::File::create(&temp).with_context(|| format!("create {}", temp.display()))?;
        let mut out = std::io::BufWriter::new(file);
        let report = self.export_messages(filter, |message, bytes| {
            crate::archive::export::write_mbox_message(
                &mut out,
                message.from_addr.as_deref(),
                message.date,
                bytes,
            )
        })?;
        out.flush()?;
        out.into_inner()
            .map_err(|error| error.into_error())?
            .sync_all()?;
        std::fs::rename(&temp, path)?;
        Ok(report)
    }

    /// Export as one `.eml` file per message, exactly the stored bytes (E23.11).
    pub fn export_eml(&self, filter: &ExportFilter, dir: &Path) -> Result<ExportReport> {
        std::fs::create_dir_all(dir)?;
        self.export_messages(filter, |message, bytes| {
            let name = crate::archive::export::eml_name(message.id, message.date);
            crate::atomic_file::atomic_write(&dir.join(name), bytes)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewMessage, ProviderRef};

    const DAY: i64 = 86_400;
    const ZSTD9: PackCodec = PackCodec::Zstd { level: 9 };
    /// 2026-12-01.
    const NOW: i64 = 1_796_083_200;

    fn temp_store(name: &str) -> (Store, PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "snail-archive-{name}-{}-{nonce}",
            std::process::id()
        ));
        let paths = crate::paths::Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        };
        (Store::open(&paths).unwrap(), root)
    }

    fn raw(index: usize) -> Vec<u8> {
        format!(
            "From: shop@example.com\r\nSubject: Order {index}\r\nMessage-ID: <{index}@x>\r\n\r\n{}",
            "Your order has shipped and will arrive soon.\r\n".repeat(40 + index % 30)
        )
        .into_bytes()
    }

    fn add(store: &Store, account: i64, id: &str, date: i64, bytes: &[u8]) -> String {
        let hash = store.cache().put(bytes).unwrap();
        store
            .insert_message(&NewMessage {
                account_id: account,
                provider: Some(ProviderRef::Gmail {
                    id: id.into(),
                    thread_id: None,
                    history_id: None,
                }),
                date: Some(date),
                subject: Some(format!("subject {id}")),
                from_addr: Some("shop@example.com".into()),
                raw_hash: Some(hash.clone()),
                ..Default::default()
            })
            .unwrap();
        hash
    }

    /// Three settled months and one recent one.
    fn seeded(name: &str) -> (Store, PathBuf, i64, Vec<(String, Vec<u8>)>) {
        let (store, root) = temp_store(name);
        let account = store
            .insert_account("gmail", "a@example.com", None, 0)
            .unwrap();
        let mut stored = Vec::new();
        for index in 0..60 {
            // 2026-05 … 2026-07 (settled) and 2026-11 (recent).
            let date = match index % 4 {
                0 => 1_778_000_000,
                1 => 1_781_000_000,
                2 => 1_783_000_000,
                _ => NOW - 5 * DAY,
            } + index as i64;
            let bytes = raw(index);
            let hash = add(&store, account, &format!("m{index}"), date, &bytes);
            stored.push((hash, bytes));
        }
        (store, root, account, stored)
    }

    fn pack_everything(store: &Store) -> Vec<ArchiveWork> {
        let mut work = Vec::new();
        loop {
            match store.pack_step(ZSTD9, NOW).unwrap() {
                ArchiveWork::Idle => return work,
                done => work.push(done),
            }
        }
    }

    #[test]
    fn settled_months_are_packed_and_read_back_transparently() {
        let (store, root, account, stored) = seeded("pack");
        let work = pack_everything(&store);
        assert_eq!(work.len(), 3, "{work:?}");
        let status = store.archive_status(NOW).unwrap();
        assert_eq!(
            (status.packs, status.packed_messages, status.months_waiting),
            (3, 45, 0)
        );
        for (hash, bytes) in &stored {
            assert_eq!(store.cache().get(hash).unwrap().as_ref(), Some(bytes));
        }
        // Packed ones have no loose copy any more; recent ones still do.
        let loose = stored
            .iter()
            .filter(|(hash, _)| store.cache().path(hash).is_file())
            .count();
        assert_eq!(loose, 15);
        // Putting a packed message again does not make a loose copy.
        store.cache().put(&stored[0].1).unwrap();
        assert!(!store.cache().path(&stored[0].0).is_file());

        let years = store.storage_by_year(account).unwrap();
        assert_eq!(years.len(), 1);
        assert_eq!(
            (years[0].packed_messages, years[0].loose_messages),
            (45, 15)
        );
        let totals = store.account_storage(account).unwrap();
        assert_eq!((totals.objects, totals.packed, totals.missing), (60, 45, 0));
        assert!(totals.ratio().unwrap() > 2.0, "{totals:?}");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_crash_at_any_point_of_packing_loses_nothing() {
        let (store, root, _, stored) = seeded("crash");
        let archive = root.join("cache/archive");
        // A temp file and an orphan pack, as a crash before the rename or the commit leaves.
        std::fs::create_dir_all(archive.join("1")).unwrap();
        std::fs::write(archive.join("1/2026-05-1.snailpack.tmp-9"), b"half").unwrap();
        pack::write_pack(
            &archive.join("1/2026-04-1.snailpack"),
            ZSTD9,
            [b"orphan".as_slice()],
        )
        .unwrap();
        // A pack recorded but whose loose objects were not yet deleted.
        assert!(matches!(
            store.pack_step(ZSTD9, NOW).unwrap(),
            ArchiveWork::Packed { .. }
        ));
        store
            .with_db(|conn| {
                conn.execute("UPDATE archive_pack SET loose_cleared = 0", [])?;
                Ok(())
            })
            .unwrap();
        let first = &stored[0];
        store.cache().put_loose(&first.1).unwrap();

        store.recover_archive().unwrap();
        assert!(!archive.join("1/2026-05-1.snailpack.tmp-9").exists());
        assert!(!archive.join("1/2026-04-1.snailpack").exists());
        assert!(
            !store.cache().path(&first.0).is_file(),
            "the pack's loose copy goes"
        );
        for (hash, bytes) in &stored {
            assert_eq!(store.cache().get(hash).unwrap().as_ref(), Some(bytes));
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn deleted_mail_is_compacted_away_and_late_mail_merges() {
        let (store, root, account, stored) = seeded("compact");
        pack_everything(&store);
        // Delete most of May; then older mail for June arrives after June was packed.
        let may: Vec<&(String, Vec<u8>)> = stored.iter().step_by(4).collect();
        for (index, _) in may.iter().enumerate().take(10) {
            store
                .delete_gmail_message(account, &format!("m{}", index * 4))
                .unwrap();
        }
        let late = raw(999);
        let late_hash = add(&store, account, "late", 1_781_000_500, &late);
        assert!(matches!(
            store.pack_step(ZSTD9, NOW).unwrap(),
            ArchiveWork::Packed { .. }
        ));

        let mut compacted = Vec::new();
        loop {
            match store.compact_step(ZSTD9, NOW).unwrap() {
                ArchiveWork::Idle => break,
                done => compacted.push(done),
            }
        }
        assert_eq!(compacted.len(), 2, "{compacted:?}");
        let status = store.archive_status(NOW).unwrap();
        assert_eq!(status.packs, 3);
        assert_eq!(status.packed_messages, 45 - 10 + 1);
        assert_eq!(status.deleted_in_packs, 0);
        assert_eq!(store.cache().get(&late_hash).unwrap(), Some(late));
        for (hash, bytes) in stored
            .iter()
            .skip(1)
            .filter(|(hash, _)| !may.iter().take(10).any(|(gone, _)| gone == hash))
        {
            assert_eq!(store.cache().get(hash).unwrap().as_ref(), Some(bytes));
        }
        // Recompress rewrites every pack at the new level, then stops.
        let zstd3 = PackCodec::Zstd { level: 3 };
        store.start_recompress(zstd3).unwrap();
        store.set_recompress_paused(true).unwrap();
        assert_eq!(store.compact_step(ZSTD9, NOW).unwrap(), ArchiveWork::Idle);
        assert_eq!(store.archive_status(NOW).unwrap().packs_to_recompress, 3);
        store.set_recompress_paused(false).unwrap();
        while store.compact_step(ZSTD9, NOW).unwrap() != ArchiveWork::Idle {}
        assert_eq!(store.packs_not_at(zstd3).unwrap().0, 0);
        assert_eq!(store.recompress_to().unwrap(), None);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn verify_finds_damage_and_a_loose_copy_repairs_it() {
        let (store, root, _, stored) = seeded("verify");
        pack_everything(&store);
        let clean = store.verify_archive(NOW, &mut |_, _| {}).unwrap();
        assert_eq!(
            (clean.packs, clean.packed_messages, clean.damaged.len()),
            (3, 45, 0)
        );

        // Bend a byte inside the first frame of one pack.
        let relative: String = store
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT path FROM archive_pack ORDER BY id LIMIT 1",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        let path = root.join("cache/archive").join(&relative);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[30] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();
        store.cache().archive().unwrap().forget_frames();
        let report = store.verify_archive(NOW, &mut |_, _| {}).unwrap();
        assert!(!report.damaged.is_empty());
        let victim = &report.damaged[0];
        assert!(victim.gmail_id.is_some() && victim.subject.is_some());
        let error = store.cache().get(&victim.hash).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::cache::CorruptObject>()
                .is_some()
        );

        // Repair: the provider's bytes as a loose copy, which reads first.
        let original = &stored
            .iter()
            .find(|(hash, _)| *hash == victim.hash)
            .unwrap()
            .1;
        store.cache().put_loose(original).unwrap();
        assert_eq!(
            store.cache().get(&victim.hash).unwrap().as_ref(),
            Some(original)
        );
        let after = store.verify_archive(NOW, &mut |_, _| {}).unwrap();
        assert_eq!(after.damaged.len(), report.damaged.len() - 1);

        // Repair the rest, then repack: the month reads cleanly from a new pack, no loose copies.
        for damaged in &after.damaged {
            let original = &stored
                .iter()
                .find(|(hash, _)| *hash == damaged.hash)
                .unwrap()
                .1;
            store.cache().put_loose(original).unwrap();
        }
        assert!(matches!(
            store.repack(victim.pack.as_deref().unwrap(), NOW).unwrap(),
            ArchiveWork::Compacted { kept: 15, .. }
        ));
        assert!(!store.cache().path(&victim.hash).is_file());
        let clean = store.verify_archive(NOW, &mut |_, _| {}).unwrap();
        assert_eq!((clean.packed_messages, clean.damaged.len()), (45, 0));
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn exports_are_standard_mbox_and_eml() {
        let (store, root, account, stored) = seeded("export");
        pack_everything(&store);
        let mbox = root.join("out.mbox");
        let report = store
            .export_mbox(
                &ExportFilter {
                    account_id: Some(account),
                    ..Default::default()
                },
                &mbox,
            )
            .unwrap();
        assert_eq!((report.messages, report.missing), (60, 0));
        let text = std::fs::read_to_string(&mbox).unwrap();
        assert_eq!(text.matches("\nFrom shop@example.com ").count() + 1, 60);
        assert!(text.starts_with("From shop@example.com "));
        assert!(!text.contains('\r'));

        let dir = root.join("eml");
        let since = 1_781_000_000;
        let report = store
            .export_eml(
                &ExportFilter {
                    since: Some(since),
                    until: Some(since + 1_000),
                    ..Default::default()
                },
                &dir,
            )
            .unwrap();
        assert_eq!(report.messages, 15);
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        let first = std::fs::read(&files[0]).unwrap();
        assert!(
            stored.iter().any(|(_, bytes)| *bytes == first),
            "exact bytes"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn removing_an_account_keeps_mail_another_account_shares() {
        let (store, root, first, stored) = seeded("shared");
        let second = store
            .insert_account("gmail", "b@example.com", None, 0)
            .unwrap();
        let (shared_hash, shared_bytes) = stored[0].clone();
        add(&store, second, "copy", 1_778_000_000, &shared_bytes);
        pack_everything(&store);
        store.delete_account(first).unwrap();
        assert_eq!(store.archive_status(NOW).unwrap().packs, 0);
        assert_eq!(store.cache().get(&shared_hash).unwrap(), Some(shared_bytes));
        assert_eq!(store.cache().get(&stored[1].0).unwrap(), None);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_store_holds_zstd_and_xz_packs_and_recompresses_either_way() {
        let (store, root, account, stored) = seeded("mixed");
        let xz = PackCodec::Xz {
            preset: 9,
            extreme: false,
        };
        // One month as xz, the rest as zstd: a mixed store.
        assert!(matches!(
            store.pack_step(xz, NOW).unwrap(),
            ArchiveWork::Packed { .. }
        ));
        pack_everything(&store);
        assert_eq!(store.packs_not_at(xz).unwrap().0, 2);
        let before = root.join("before.mbox");
        store
            .export_mbox(&ExportFilter::default(), &before)
            .unwrap();
        for (hash, bytes) in &stored {
            assert_eq!(store.cache().get(hash).unwrap().as_ref(), Some(bytes));
        }

        // Everything to xz, then everything back to zstd.
        for target in [xz, ZSTD9] {
            store.start_recompress(target).unwrap();
            while store.compact_step(ZSTD9, NOW).unwrap() != ArchiveWork::Idle {}
            assert_eq!(store.packs_not_at(target).unwrap().0, 0, "{target:?}");
            store.cache().archive().unwrap().forget_frames();
            let report = store.verify_archive(NOW, &mut |_, _| {}).unwrap();
            assert_eq!((report.packed_messages, report.damaged.len()), (45, 0));
            let after = root.join("after.mbox");
            store.export_mbox(&ExportFilter::default(), &after).unwrap();
            assert_eq!(
                std::fs::read(&before).unwrap(),
                std::fs::read(&after).unwrap()
            );
        }
        let years = store.storage_by_year(account).unwrap();
        assert_eq!(years[0].packed_messages, 45);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }
}
