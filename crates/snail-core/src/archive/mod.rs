//! The mail archive (backlog E23): settled months of one account packed into `.snailpack` files,
//! read back transparently through [`crate::cache::CacheStore::get`].
//!
//! Loose objects (E20's per-message envelopes) stay the hot tier: new mail, drafts, the outbox
//! and recent months. Packs are the cold tier under `<cache>/archive/<account>/`. The SQLite
//! tables `archive_pack`, `archive_frame` and `archive_entry` say which pack and frame holds each
//! message; the packing, compaction, verification and export jobs live on
//! [`crate::store::Store`] (`store/archive.rs`).

pub mod bench;
pub mod export;
pub mod mbox;
pub mod pack;

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, params};

use crate::cache::CorruptObject;
use pack::{FrameInfo, PackCodec};

/// Decompressed frames kept for reading through a thread or a month (E23.4).
const FRAME_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Finds and reads packed messages. Owns a read-only connection of its own, so a read never
/// waits on (or deadlocks with) the store's connection, and WAL lets it see committed packs.
#[derive(Debug)]
pub struct ArchiveReader {
    root: PathBuf,
    db: Mutex<Connection>,
    frames: Mutex<FrameCache>,
}

/// A pack id and frame number.
type FrameKey = (i64, u32);

#[derive(Debug, Default)]
struct FrameCache {
    entries: VecDeque<(FrameKey, Arc<Vec<u8>>)>,
    bytes: usize,
}

impl FrameCache {
    fn get(&mut self, key: FrameKey) -> Option<Arc<Vec<u8>>> {
        let index = self.entries.iter().position(|(entry, _)| *entry == key)?;
        let entry = self.entries.remove(index)?;
        let frame = entry.1.clone();
        self.entries.push_back(entry);
        Some(frame)
    }

    fn insert(&mut self, key: FrameKey, frame: Arc<Vec<u8>>) {
        self.bytes += frame.len();
        self.entries.push_back((key, frame));
        while self.bytes > FRAME_CACHE_BYTES && self.entries.len() > 1 {
            if let Some((_, old)) = self.entries.pop_front() {
                self.bytes -= old.len();
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

/// Where one packed copy of a message is.
#[derive(Clone, Debug)]
struct Location {
    pack_id: i64,
    path: String,
    codec: PackCodec,
    frame_number: u32,
    frame: FrameInfo,
    offset: u32,
    length: u32,
}

impl ArchiveReader {
    /// `root` is the archive directory; `db` the store's SQLite file (already migrated).
    pub fn open(root: PathBuf, db: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self {
            root,
            db: Mutex::new(conn),
            frames: Mutex::new(FrameCache::default()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether any pack holds this hash.
    pub fn contains(&self, hash: &str) -> Result<bool> {
        let conn = self.db.lock().expect("archive reader poisoned");
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM archive_entry WHERE raw_hash = ?1",
            [hash],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn locate(&self, hash: &str) -> Result<Vec<Location>> {
        let conn = self.db.lock().expect("archive reader poisoned");
        let mut statement = conn.prepare_cached(
            "SELECT p.id, p.path, e.frame, f.offset, f.compressed, f.logical, f.checksum,
                    e.offset, e.length, p.codec, p.level
             FROM archive_entry e
             JOIN archive_pack p ON p.id = e.pack_id
             JOIN archive_frame f ON f.pack_id = e.pack_id AND f.frame = e.frame
             WHERE e.raw_hash = ?1
             ORDER BY p.id DESC",
        )?;
        let rows = statement.query_map(params![hash], |row| {
            let checksum: Vec<u8> = row.get(6)?;
            let mut sum = [0u8; 8];
            if checksum.len() == 8 {
                sum.copy_from_slice(&checksum);
            }
            let codec = PackCodec::from_bytes(row.get(9)?, row.get(10)?).unwrap_or_default();
            Ok(Location {
                pack_id: row.get(0)?,
                path: row.get(1)?,
                codec,
                frame_number: row.get(2)?,
                frame: FrameInfo {
                    offset: row.get::<_, i64>(3)? as u64,
                    compressed: row.get(4)?,
                    logical: row.get(5)?,
                    checksum: sum,
                },
                offset: row.get(7)?,
                length: row.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// An indexed original size without opening or decompressing its pack.
    pub fn logical_size(&self, hash: &str) -> Result<Option<u64>> {
        Ok(self
            .locate(hash)?
            .first()
            .map(|location| u64::from(location.length)))
    }

    /// The message's bytes from a pack, `None` if no pack holds it. A copy that fails its checks
    /// is skipped for another; if every copy fails, the result is [`CorruptObject`].
    pub fn get(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        let locations = self.locate(hash)?;
        if locations.is_empty() {
            return Ok(None);
        }
        let mut last_error = None;
        for location in locations {
            match self.read(hash, &location) {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(error) => {
                    log::warn!(
                        "packed copy of {hash} in pack {}: {error:#}",
                        location.pack_id
                    );
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            CorruptObject {
                hash: hash.to_string(),
                reason: "no readable packed copy".into(),
            }
            .into()
        }))
    }

    fn read(&self, hash: &str, location: &Location) -> Result<Vec<u8>> {
        self.read_inner(hash, location)
            .map_err(|error| match error.downcast::<CorruptObject>() {
                Ok(mut corrupt) => {
                    corrupt.hash = hash.to_string();
                    corrupt.into()
                }
                Err(error) => error,
            })
    }

    fn read_inner(&self, hash: &str, location: &Location) -> Result<Vec<u8>> {
        let key = (location.pack_id, location.frame_number);
        let cached = self.frames.lock().expect("frame cache poisoned").get(key);
        let frame = match cached {
            Some(frame) => frame,
            None => {
                let mut file = File::open(self.root.join(&location.path))?;
                let frame = Arc::new(pack::read_frame(
                    &mut file,
                    location.codec,
                    &location.frame,
                )?);
                self.frames
                    .lock()
                    .expect("frame cache poisoned")
                    .insert(key, frame.clone());
                frame
            }
        };
        pack::slice_message(&frame, hash, location.offset, location.length)
    }

    /// Forget decompressed frames (a pack was rewritten or removed).
    pub fn forget_frames(&self) {
        self.frames.lock().expect("frame cache poisoned").clear();
    }
}
