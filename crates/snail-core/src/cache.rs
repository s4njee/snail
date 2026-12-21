//! Content-addressed message bodies and attachments (plan.md E2.3). Files live in the **cache**
//! dir, not Application Support, so a multi-gigabyte mail store is never iCloud-backed-up.
//!
//! The store keeps only hashes; a missing file is not an error, it is a signal to re-fetch.
//!
//! **Compression (backlog E20.5).** An object is the SHA-256 of its *original* bytes, so
//! deduplication and every reference in the database are unchanged. On disk it is a small
//! versioned envelope: a 16-byte header (magic, version, codec, level, original length) and
//! then either one zstd frame with a checksum, or the bytes as they are when compressing would not
//! make them smaller (JPEGs, ZIPs). Objects written before the envelope existed are plain bytes
//! and still read; [`CacheStore::migrate_object`] converts them. Every read checks the hash, so a
//! damaged object is reported as corrupt instead of reaching the MIME or PGP parser.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU16, Ordering};

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

use std::time::Instant;

use crate::activity::{EventKind, Job, Outcome, inline_level};
use crate::atomic_file::atomic_write;

/// The envelope's first eight bytes. The high bit and the line endings make it impossible for an
/// RFC 822 message and unlikely for any other format to start this way.
const MAGIC: [u8; 8] = [0x89, b'S', b'N', b'L', b'O', b'B', b'\r', b'\n'];
const VERSION: u8 = 1;
const HEADER_LEN: usize = 16;
/// No stored object may claim to be larger than this; decompression stops there.
pub const MAX_OBJECT_BYTES: u64 = 512 * 1024 * 1024;
/// zstd level for new objects unless Settings says otherwise (backlog E23.1: level 9).
pub const DEFAULT_LEVEL: i32 = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    /// Stored as is: compression would not have saved anything.
    Raw = 0,
    Zstd = 1,
}

/// What an object file holds, from its header alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFormat {
    /// Written before the envelope: plain bytes.
    Legacy,
    Envelope {
        codec: Codec,
        level: i32,
        length: u64,
    },
}

/// A stored object that cannot be trusted: wrong hash, bad frame, impossible length.
#[derive(Debug)]
pub struct CorruptObject {
    pub hash: String,
    pub reason: String,
}

impl std::fmt::Display for CorruptObject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "stored object {} is damaged: {}",
            self.hash, self.reason
        )
    }
}

impl std::error::Error for CorruptObject {}

/// What [`CacheStore::migrate_object`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Migration {
    /// Already an envelope.
    Current,
    /// Rewritten as an envelope; `before` and `after` are its sizes in bytes.
    Rewritten { before: u64, after: u64 },
    /// The file is gone.
    Missing,
    /// Its bytes do not match its name; left alone for the caller to re-fetch.
    Corrupt,
}

#[derive(Clone, Debug)]
pub struct CacheStore {
    root: PathBuf,
    level: Arc<AtomicI32>,
    /// The codec new packs are written with (E23, E24), as its two footer bytes.
    pack_codec: Arc<AtomicU16>,
    /// Packed months (backlog E23), read when no loose object exists.
    archive: Option<Arc<crate::archive::ArchiveReader>>,
}

fn codec_word(codec: crate::archive::pack::PackCodec) -> u16 {
    let (codec, level) = codec.bytes();
    u16::from(codec) << 8 | u16::from(level)
}

impl CacheStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            level: Arc::new(AtomicI32::new(DEFAULT_LEVEL)),
            pack_codec: Arc::new(AtomicU16::new(codec_word(
                crate::archive::pack::PackCodec::default(),
            ))),
            archive: None,
        }
    }

    /// Read packed mail too (E23.4).
    pub fn with_archive(mut self, archive: crate::archive::ArchiveReader) -> Self {
        self.archive = Some(Arc::new(archive));
        self
    }

    pub fn archive(&self) -> Option<&crate::archive::ArchiveReader> {
        self.archive.as_deref()
    }

    /// The zstd level for objects written from now on (1–19). Existing objects keep theirs.
    pub fn set_level(&self, level: i32) {
        self.level.store(level.clamp(1, 19), Ordering::Relaxed);
    }

    pub fn level(&self) -> i32 {
        self.level.load(Ordering::Relaxed)
    }

    /// The codec the archive job writes new and rewritten packs with (E24: xz is packs only).
    pub fn set_pack_codec(&self, codec: crate::archive::pack::PackCodec) {
        self.pack_codec.store(codec_word(codec), Ordering::Relaxed);
    }

    pub fn pack_codec(&self) -> crate::archive::pack::PackCodec {
        let word = self.pack_codec.load(Ordering::Relaxed);
        crate::archive::pack::PackCodec::from_bytes((word >> 8) as u8, word as u8)
            .unwrap_or_default()
    }

    /// Write bytes if absent, returning their content hash. Idempotent, and atomic (temp+rename) so
    /// a crash never leaves a half-written object.
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let hash = hash_bytes(bytes);
        let path = self.path(&hash);
        // Already packed: the pack is the copy (E23).
        if !path.exists()
            && let Some(archive) = &self.archive
            && archive.contains(&hash)?
        {
            return Ok(hash);
        }
        self.write_loose(&hash, bytes)?;
        Ok(hash)
    }

    /// Write a loose copy even when a pack holds one: repair, after the packed copy was found
    /// damaged (E23.10). A loose object is always read before a packed one.
    /// Replaces a damaged loose object too.
    pub fn put_loose(&self, bytes: &[u8]) -> Result<String> {
        let hash = hash_bytes(bytes);
        let path = self.path(&hash);
        let intact = std::fs::read(&path)
            .ok()
            .is_some_and(|stored| decode_verified(&hash, &stored).is_ok());
        if !intact {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_published(&path, &hash, bytes, Job::New, inline_level(self.level()))?;
        }
        Ok(hash)
    }

    fn write_loose(&self, hash: &str, bytes: &[u8]) -> Result<()> {
        let path = self.path(hash);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_published(&path, hash, bytes, Job::New, inline_level(self.level()))?;
        }
        Ok(())
    }

    /// The bytes for a hash, or `None` if the file is gone (the caller re-fetches). An object
    /// whose bytes do not match its hash is an error ([`CorruptObject`]), never returned.
    pub fn get(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        let path = self.path(hash);
        if !path.is_file() {
            return match &self.archive {
                Some(archive) => archive.get(hash),
                None => Ok(None),
            };
        }
        let stored = std::fs::read(path)?;
        match decode_verified(hash, &stored) {
            Ok(bytes) => Ok(Some(bytes)),
            // A damaged loose copy does not hide a good packed one.
            Err(error) => match self.archive.as_ref().map(|archive| archive.get(hash)) {
                Some(Ok(Some(bytes))) => Ok(Some(bytes)),
                _ => Err(error),
            },
        }
    }

    /// Store an object content-addressed and remember an independent lookup key. Remote image URLs
    /// use this so the bytes are deduplicated by content while repeat loads can resolve the URL
    /// without another network request (E6.8).
    pub fn put_alias(&self, key: &str, bytes: &[u8]) -> Result<String> {
        let content_hash = self.put(bytes)?;
        let alias_hash = hash_bytes(key.as_bytes());
        let path = self.alias_path(&alias_hash);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write(&path, content_hash.as_bytes())?;
        Ok(content_hash)
    }

    pub fn get_alias(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let alias_hash = hash_bytes(key.as_bytes());
        let path = self.alias_path(&alias_hash);
        if !path.is_file() {
            return Ok(None);
        }
        let content_hash = std::fs::read_to_string(path)?;
        self.get(content_hash.trim())
    }

    /// Delete one object ("clear cache" for a single message).
    pub fn remove(&self, hash: &str) -> Result<()> {
        let path = self.path(hash);
        if path.is_file() {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    /// Delete the whole cache — a directory delete, which is the point of the split (E2.3).
    /// Stored mail lives here too: Settings uses [`crate::store::Store::clear_transient_cache`],
    /// which keeps every object a message, draft or pending send still points at.
    pub fn clear(&self) -> Result<()> {
        if self.root.is_dir() {
            std::fs::remove_dir_all(&self.root)?;
        }
        Ok(())
    }

    /// Delete every remembered URL → object mapping (remote images); the objects stay until
    /// nothing refers to them.
    pub fn clear_aliases(&self) -> Result<()> {
        let aliases = self.root.join("aliases");
        if aliases.is_dir() {
            std::fs::remove_dir_all(aliases)?;
        }
        Ok(())
    }

    /// `<root>/aa/rest`, so no directory grows without bound.
    pub fn path(&self, hash: &str) -> PathBuf {
        let split = hash.len().min(2);
        let (prefix, rest) = hash.split_at(split);
        self.root.join(prefix).join(rest)
    }

    fn alias_path(&self, hash: &str) -> PathBuf {
        let split = hash.len().min(2);
        let (prefix, rest) = hash.split_at(split);
        self.root.join("aliases").join(prefix).join(rest)
    }

    pub fn cached_logical_size(&self, hash: &str) -> Option<u64> {
        object_stat(&self.path(hash))
            .ok()
            .map(|stat| stat.logical)
            .or_else(|| self.archive.as_ref()?.logical_size(hash).ok().flatten())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The two-character directories objects live in, in order (aliases excluded), for jobs that
    /// walk the store a slice at a time.
    pub fn prefixes(&self) -> Result<Vec<String>> {
        let mut prefixes = Vec::new();
        if !self.root.is_dir() {
            return Ok(prefixes);
        }
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 2 && entry.file_type()?.is_dir() {
                prefixes.push(name);
            }
        }
        prefixes.sort();
        Ok(prefixes)
    }

    /// The hashes of the objects in one prefix directory.
    pub fn hashes_in(&self, prefix: &str) -> Result<Vec<String>> {
        let dir = self.root.join(prefix);
        let mut hashes = Vec::new();
        if !dir.is_dir() {
            return Ok(hashes);
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // Temp files from an interrupted write are not objects.
            if entry.file_type()?.is_file() && !name.contains('.') {
                hashes.push(format!("{prefix}{name}"));
            }
        }
        hashes.sort();
        Ok(hashes)
    }

    /// Temp files left in one prefix directory by a write that was interrupted (a crash between
    /// create and rename). Never objects; safe to delete once old.
    pub fn temp_files_in(&self, prefix: &str) -> Result<Vec<PathBuf>> {
        let dir = self.root.join(prefix);
        let mut temps = Vec::new();
        if !dir.is_dir() {
            return Ok(temps);
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() && entry.file_name().to_string_lossy().contains(".tmp-")
            {
                temps.push(entry.path());
            }
        }
        Ok(temps)
    }

    /// The format of a stored object, from its first bytes.
    pub fn format(&self, hash: &str) -> Result<Option<ObjectFormat>> {
        use std::io::Read as _;
        let path = self.path(hash);
        let Ok(mut file) = std::fs::File::open(path) else {
            return Ok(None);
        };
        let mut header = [0u8; HEADER_LEN];
        let mut read = 0;
        while read < HEADER_LEN {
            match file.read(&mut header[read..])? {
                0 => break,
                n => read += n,
            }
        }
        Ok(Some(
            parse_header(&header[..read]).unwrap_or(ObjectFormat::Legacy),
        ))
    }

    /// Rewrite a pre-envelope object as an envelope at the current level (E20.7). The original
    /// is replaced only after the new one decodes back to the same hash, and atomically, so an
    /// interruption leaves either the old file or the new one.
    pub fn migrate_object(&self, hash: &str) -> Result<Migration> {
        let path = self.path(hash);
        let Ok(stored) = std::fs::read(&path) else {
            return Ok(Migration::Missing);
        };
        if matches!(parse_header(&stored), Some(ObjectFormat::Envelope { .. })) {
            return Ok(Migration::Current);
        }
        if hash_bytes(&stored) != hash {
            crate::activity::publish(
                Job::Migrate,
                EventKind::Object {
                    hash: hash.to_string(),
                    original: stored.len() as u64,
                    stored: stored.len() as u64,
                    codec: String::new(),
                    micros: 0,
                    outcome: Outcome::Damaged,
                },
            );
            return Ok(Migration::Corrupt);
        }
        let started = std::time::Instant::now();
        let encoded = encode(&stored, self.level())?;
        ensure!(
            decode_verified(hash, &encoded)? == stored,
            "round trip changed object {hash}"
        );
        atomic_write(&path, &encoded)?;
        publish_object(Job::Migrate, hash, stored.len(), &encoded, started);
        Ok(Migration::Rewritten {
            before: stored.len() as u64,
            after: encoded.len() as u64,
        })
    }
}

/// Encode, write atomically, and publish a line for the Compression window (E26.1).
fn write_published(path: &Path, hash: &str, bytes: &[u8], job: Job, level: i32) -> Result<()> {
    let started = std::time::Instant::now();
    let encoded = encode(bytes, level)?;
    atomic_write(path, &encoded)?;
    publish_object(job, hash, bytes.len(), &encoded, started);
    Ok(())
}

fn publish_object(job: Job, hash: &str, original: usize, encoded: &[u8], started: Instant) {
    let (outcome, codec) = match parse_header(encoded) {
        Some(ObjectFormat::Envelope {
            codec: Codec::Zstd,
            level,
            ..
        }) => (Outcome::Compressed, format!("zstd {level}")),
        _ => (Outcome::Raw, "stored raw".to_string()),
    };
    crate::activity::publish(
        job,
        EventKind::Object {
            hash: hash.to_string(),
            original: original as u64,
            stored: encoded.len() as u64,
            codec,
            micros: started.elapsed().as_micros() as u64,
            outcome,
        },
    );
}

/// Bytes as an envelope: zstd at `level` with a checksum, or raw if that is not smaller.
pub fn encode(bytes: &[u8], level: i32) -> Result<Vec<u8>> {
    let length = bytes.len() as u64;
    ensure!(
        length <= MAX_OBJECT_BYTES,
        "object of {length} bytes is over the limit"
    );
    let mut compressor = zstd::bulk::Compressor::new(level)?;
    compressor.include_checksum(true)?;
    compressor.include_contentsize(true)?;
    let compressed = compressor.compress(bytes)?;
    let (codec, payload) = if compressed.len() < bytes.len() {
        (Codec::Zstd, compressed.as_slice())
    } else {
        (Codec::Raw, bytes)
    };
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(codec as u8);
    out.push(level.clamp(0, 255) as u8);
    out.push(0);
    out.extend_from_slice(&(length as u32).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn parse_header(stored: &[u8]) -> Option<ObjectFormat> {
    if stored.len() < HEADER_LEN || stored[..8] != MAGIC {
        return None;
    }
    let codec = match stored[9] {
        0 => Codec::Raw,
        1 => Codec::Zstd,
        _ => return None,
    };
    if stored[8] != VERSION {
        return None;
    }
    let length = u32::from_le_bytes(stored[12..16].try_into().ok()?) as u64;
    Some(ObjectFormat::Envelope {
        codec,
        level: stored[10] as i32,
        length,
    })
}

/// The original bytes of a stored object, checked against `hash`.
pub fn decode_verified(hash: &str, stored: &[u8]) -> Result<Vec<u8>> {
    let corrupt = |reason: String| CorruptObject {
        hash: hash.to_string(),
        reason,
    };
    let bytes = match parse_header(stored) {
        None if stored.starts_with(&MAGIC) => {
            // Our magic with a version or codec this build does not know.
            return Err(corrupt("unknown envelope version or codec".into()).into());
        }
        None => stored.to_vec(),
        Some(ObjectFormat::Legacy) => unreachable!(),
        Some(ObjectFormat::Envelope { codec, length, .. }) => {
            if length > MAX_OBJECT_BYTES {
                return Err(corrupt(format!("claims {length} bytes")).into());
            }
            let payload = &stored[HEADER_LEN..];
            let bytes = match codec {
                Codec::Raw => payload.to_vec(),
                Codec::Zstd => zstd::bulk::decompress(payload, length as usize)
                    .map_err(|error| corrupt(format!("zstd: {error}")))?,
            };
            if bytes.len() as u64 != length {
                return Err(corrupt(format!(
                    "{} bytes where the header says {length}",
                    bytes.len()
                ))
                .into());
            }
            bytes
        }
    };
    if hash_bytes(&bytes) != hash {
        // A plain file that happens to start with the magic would land here; it is not ours.
        if hash_bytes(stored) == hash {
            return Ok(stored.to_vec());
        }
        return Err(corrupt("contents do not match the hash".into()).into());
    }
    Ok(bytes)
}

/// One stored object's sizes and whether it predates the envelope, from a single header read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectStat {
    pub logical: u64,
    pub physical: u64,
    pub legacy: bool,
}

pub fn object_stat(path: &Path) -> Result<ObjectStat> {
    use std::io::Read as _;
    let physical = std::fs::metadata(path)?.len();
    let mut header = [0u8; HEADER_LEN];
    let mut file = std::fs::File::open(path)?;
    let mut read = 0;
    while read < HEADER_LEN {
        match file.read(&mut header[read..])? {
            0 => break,
            n => read += n,
        }
    }
    Ok(match parse_header(&header[..read]) {
        Some(ObjectFormat::Envelope { length, .. }) => ObjectStat {
            logical: length,
            physical,
            legacy: false,
        },
        _ => ObjectStat {
            logical: physical,
            physical,
            legacy: true,
        },
    })
}

/// The content hash: SHA-256, lowercase hex.
pub fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "snail-cache-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn put_is_content_addressed_and_idempotent() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let a = cache.put(b"hello").unwrap();
        let b = cache.put(b"hello").unwrap();
        let c = cache.put(b"world").unwrap();
        assert_eq!(a, b, "same bytes, same hash");
        assert_ne!(a, c);
        assert_eq!(cache.get(&a).unwrap().unwrap(), b"hello");
        assert!(cache.path(&a).starts_with(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_object_is_none_not_an_error() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let hash = cache.put(b"x").unwrap();
        cache.remove(&hash).unwrap();
        assert_eq!(cache.get(&hash).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_puts_of_the_same_bytes_do_not_race() {
        // Regression: a fixed `<hash>.tmp` name let two threads rename the same temp file, so one
        // got `NotFound` — which is what macOS CI's parallel tests hit.
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let threads = (0..16)
            .map(|_| {
                let cache = cache.clone();
                std::thread::spawn(move || cache.put(b"same bytes").unwrap())
            })
            .collect::<Vec<_>>();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), hash_bytes(b"same bytes"));
        }
        assert_eq!(
            cache.get(&hash_bytes(b"same bytes")).unwrap().unwrap(),
            b"same bytes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn compressible() -> Vec<u8> {
        let mut message = b"From: a@example.test\r\nSubject: hi\r\n\r\n".to_vec();
        for line in 0..400 {
            message
                .extend_from_slice(format!("Line {line} of a newsletter template.\r\n").as_bytes());
        }
        message
    }

    fn incompressible(len: usize) -> Vec<u8> {
        // A simple PRNG: deterministic, and nothing zstd can squeeze.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[test]
    fn objects_are_compressed_and_read_back_exactly() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let message = compressible();
        let hash = cache.put(&message).unwrap();
        assert_eq!(hash, hash_bytes(&message), "identity is the original bytes");
        let on_disk = std::fs::metadata(cache.path(&hash)).unwrap().len();
        assert!(
            on_disk * 4 < message.len() as u64,
            "{on_disk} bytes on disk"
        );
        assert_eq!(cache.get(&hash).unwrap().unwrap(), message);
        assert_eq!(
            cache.format(&hash).unwrap(),
            Some(ObjectFormat::Envelope {
                codec: Codec::Zstd,
                level: DEFAULT_LEVEL,
                length: message.len() as u64
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incompressible_objects_are_kept_raw_and_tiny_ones_survive() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let noise = incompressible(64 * 1024);
        let hash = cache.put(&noise).unwrap();
        assert!(matches!(
            cache.format(&hash).unwrap(),
            Some(ObjectFormat::Envelope {
                codec: Codec::Raw,
                ..
            })
        ));
        assert_eq!(cache.get(&hash).unwrap().unwrap(), noise);
        for bytes in [b"".as_slice(), b"x", &MAGIC] {
            let hash = cache.put(bytes).unwrap();
            assert_eq!(cache.get(&hash).unwrap().unwrap(), bytes);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plain_objects_still_read_and_migrate() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let message = compressible();
        let hash = hash_bytes(&message);
        let path = cache.path(&hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &message).unwrap();
        assert_eq!(cache.format(&hash).unwrap(), Some(ObjectFormat::Legacy));
        assert_eq!(cache.get(&hash).unwrap().unwrap(), message);

        let outcome = cache.migrate_object(&hash).unwrap();
        assert!(matches!(outcome, Migration::Rewritten { before, after } if after < before));
        assert_eq!(cache.migrate_object(&hash).unwrap(), Migration::Current);
        assert_eq!(cache.get(&hash).unwrap().unwrap(), message);
        assert_eq!(cache.migrate_object("00ff").unwrap(), Migration::Missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_objects_are_errors_not_bytes() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let message = compressible();
        let hash = cache.put(&message).unwrap();
        let path = cache.path(&hash);
        let good = std::fs::read(&path).unwrap();
        let corrupt_with = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let error = cache.get(&hash).unwrap_err();
            assert!(error.downcast_ref::<CorruptObject>().is_some(), "{error:#}");
        };
        // A flipped bit in the frame, a truncated frame, a lying length, an unknown version.
        let mut flipped = good.clone();
        let last = flipped.len() - 5;
        flipped[last] ^= 0x40;
        corrupt_with(&flipped);
        corrupt_with(&good[..good.len() / 2]);
        let mut long = good.clone();
        long[12..16].copy_from_slice(&(u32::MAX).to_le_bytes());
        corrupt_with(&long);
        let mut future = good.clone();
        future[8] = 99;
        corrupt_with(&future);
        // A legacy file whose bytes changed.
        corrupt_with(b"not the original message");
        assert_eq!(cache.migrate_object(&hash).unwrap(), Migration::Corrupt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_level_applies_to_new_objects() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        cache.set_level(3);
        let hash = cache.put(&compressible()).unwrap();
        assert!(matches!(
            cache.format(&hash).unwrap(),
            Some(ObjectFormat::Envelope { level: 3, .. })
        ));
        cache.set_level(99);
        assert_eq!(cache.level(), 19);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_arbitrary_bytes() {
        // A cheap property test: many lengths and contents, compressible and not.
        let mut state = 7_u64;
        for round in 0..200 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (state >> 40) as usize % 20_000;
            let bytes: Vec<u8> = if round % 2 == 0 {
                incompressible(len)
            } else {
                (0..len).map(|i| b"abcab\r\n"[i % 7]).collect()
            };
            let level = 1 + round % 19;
            let encoded = encode(&bytes, level).unwrap();
            assert_eq!(
                decode_verified(&hash_bytes(&bytes), &encoded).unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn clear_removes_the_whole_tree() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        cache.put(b"x").unwrap();
        cache.clear().unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn aliases_resolve_to_content_addressed_objects() {
        let dir = temp_dir();
        let cache = CacheStore::new(dir.clone());
        let hash = cache
            .put_alias("https://example.test/image.png", b"pixels")
            .unwrap();
        assert_eq!(hash, hash_bytes(b"pixels"));
        assert_eq!(
            cache
                .get_alias("https://example.test/image.png")
                .unwrap()
                .as_deref(),
            Some(b"pixels".as_slice())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
