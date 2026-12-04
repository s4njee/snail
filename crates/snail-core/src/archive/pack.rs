//! The `.snailpack` file (backlog E23.3): a month of one account's mail, compressed in frames of
//! about 1 MiB so one message opens by decompressing one frame.
//!
//! ```text
//! frame 0 … frame n-1     independent compressed frames, each holding whole messages back to
//!                         back: a zstd frame (checksummed, content size recorded), or with
//!                         codec 2 one raw LZMA2 stream (E24) whose dictionary is the frame's
//!                         original size rounded up to a power of two
//! table                   per frame: offset u64, compressed length u32, original length u32,
//!                                    SHA-256 prefix of the compressed bytes [8]
//!                         per message: SHA-256 [32], frame u32, offset u32, length u32
//! footer (48 bytes)       magic [8] "\x89SNPACK\n", version u8, codec u8 (1 zstd, 2 xz/LZMA2),
//!                         level u8 (zstd 1–19; xz preset 0–9, +0x80 for extreme), reserved u8,
//!                         frames u32, entries u32, table offset u64, table length u64,
//!                         SHA-256 prefix of the table [8], reserved [4]
//! ```
//!
//! All integers are little-endian. The table makes a pack self-describing, so it can be verified,
//! exported or re-indexed without the database. Every read is checked twice: the frame against
//! its recorded checksum, and the message against its SHA-256 identity.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::cache::{CorruptObject, MAX_OBJECT_BYTES, hash_bytes};

pub const PACK_MAGIC: [u8; 8] = [0x89, b'S', b'N', b'P', b'A', b'C', b'K', b'\n'];
pub const PACK_VERSION: u8 = 1;
pub const FOOTER_LEN: usize = 48;
const FRAME_RECORD: usize = 8 + 4 + 4 + 8;
const ENTRY_RECORD: usize = 32 + 4 + 4 + 4;
/// Messages are grouped until a frame holds about this much original mail (E23 decision 4).
pub const FRAME_TARGET: usize = 1024 * 1024;
/// A pack never claims more than this many frames or entries: a bound for hostile files.
const MAX_RECORDS: u32 = 10_000_000;

/// The pack codec byte: zstd frames.
pub const CODEC_ZSTD: u8 = 1;
/// The pack codec byte: raw LZMA2 frames, the compression inside `.xz` files (E24).
pub const CODEC_XZ: u8 = 2;
/// Set in the level byte of an xz pack written with the extreme preset.
const XZ_EXTREME: u8 = 0x80;

/// How a pack's frames are compressed. Recorded per pack, so a store can hold both and
/// Recompress converts either way (E24.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PackCodec {
    Zstd {
        level: i32,
    },
    /// LZMA2 at an xz preset (0–9); extreme searches harder for about 1% more.
    Xz {
        preset: u32,
        extreme: bool,
    },
}

impl Default for PackCodec {
    fn default() -> Self {
        Self::Zstd {
            level: crate::cache::DEFAULT_LEVEL,
        }
    }
}

impl PackCodec {
    /// Into range: zstd 1–19, xz presets 0–9.
    pub fn clamped(self) -> Self {
        match self {
            Self::Zstd { level } => Self::Zstd {
                level: level.clamp(1, 19),
            },
            Self::Xz { preset, extreme } => Self::Xz {
                preset: preset.min(9),
                extreme,
            },
        }
    }

    /// The footer's (and `archive_pack`'s) codec and level bytes.
    pub fn bytes(self) -> (u8, u8) {
        match self.clamped() {
            Self::Zstd { level } => (CODEC_ZSTD, level as u8),
            Self::Xz { preset, extreme } => (
                CODEC_XZ,
                preset as u8 | if extreme { XZ_EXTREME } else { 0 },
            ),
        }
    }

    pub fn from_bytes(codec: u8, level: u8) -> Option<Self> {
        match codec {
            CODEC_ZSTD if (1..=19).contains(&level) => Some(Self::Zstd {
                level: i32::from(level),
            }),
            CODEC_XZ if level & !XZ_EXTREME <= 9 => Some(Self::Xz {
                preset: u32::from(level & !XZ_EXTREME),
                extreme: level & XZ_EXTREME != 0,
            }),
            _ => None,
        }
    }

    /// "zstd 9", "xz 9", "xz 9e".
    pub fn label(self) -> String {
        match self.clamped() {
            Self::Zstd { level } => format!("zstd {level}"),
            Self::Xz { preset, extreme } => {
                format!("xz {preset}{}", if extreme { "e" } else { "" })
            }
        }
    }

    pub fn is_xz(self) -> bool {
        matches!(self, Self::Xz { .. })
    }

    /// Compress one frame.
    pub fn compress(self, frame: &[u8]) -> Result<Vec<u8>> {
        match self.clamped() {
            Self::Zstd { level } => {
                let mut compressor = zstd::bulk::Compressor::new(level)?;
                compressor.include_checksum(true)?;
                compressor.include_contentsize(true)?;
                Ok(compressor.compress(frame)?)
            }
            Self::Xz { preset, extreme } => {
                let mut options = lzma_rust2::Lzma2Options::with_preset(preset);
                // A frame never refers further back than itself, so a larger dictionary only
                // costs memory, on both sides.
                options.lzma_options.dict_size = options
                    .lzma_options
                    .dict_size
                    .min(lzma_dict_size(frame.len()));
                if extreme {
                    // What xz's --extreme changes for the high presets.
                    options.lzma_options.nice_len = 273;
                    options.lzma_options.depth_limit = 512;
                }
                let mut writer = lzma_rust2::Lzma2Writer::new(Vec::new(), options);
                writer.write_all(frame)?;
                Ok(writer.finish()?)
            }
        }
    }

    /// Decompress one frame of `logical` bytes. Never produces more than `logical` bytes, so a
    /// hostile frame cannot make it allocate without bound.
    pub fn decompress(self, compressed: &[u8], logical: usize) -> Result<Vec<u8>> {
        match self {
            Self::Zstd { .. } => zstd::bulk::decompress(compressed, logical)
                .map_err(|error| corrupt(format!("frame does not decompress: {error}"))),
            Self::Xz { .. } => {
                let reader =
                    lzma_rust2::Lzma2Reader::new(compressed, lzma_dict_size(logical), None);
                let mut out = Vec::with_capacity(logical);
                reader
                    .take(logical as u64 + 1)
                    .read_to_end(&mut out)
                    .map_err(|error| corrupt(format!("frame does not decompress: {error}")))?;
                Ok(out)
            }
        }
    }
}

/// The LZMA2 dictionary for a frame of `len` bytes: the next power of two, at least 4 KiB.
fn lzma_dict_size(len: usize) -> u32 {
    (len.min(1 << 30) as u32).next_power_of_two().max(4096)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub offset: u64,
    pub compressed: u32,
    pub logical: u32,
    pub checksum: [u8; 8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackEntry {
    /// Lowercase hex SHA-256 of the message.
    pub hash: String,
    pub frame: u32,
    pub offset: u32,
    pub length: u32,
}

/// A parsed pack table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackIndex {
    pub codec: PackCodec,
    pub frames: Vec<FrameInfo>,
    pub entries: Vec<PackEntry>,
}

impl PackIndex {
    pub fn logical_bytes(&self) -> u64 {
        self.frames
            .iter()
            .map(|frame| u64::from(frame.logical))
            .sum()
    }
}

fn prefix8(bytes: &[u8]) -> [u8; 8] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

fn hex_to_bytes(hash: &str) -> Result<[u8; 32]> {
    ensure!(hash.len() == 64, "not a SHA-256 hash: {hash}");
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hash[index * 2..index * 2 + 2], 16)
            .with_context(|| format!("not a SHA-256 hash: {hash}"))?;
    }
    Ok(out)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Builds a pack into any writer, a frame at a time: memory stays at one frame plus the codec's
/// window.
pub struct PackWriter<W: Write> {
    out: W,
    codec: PackCodec,
    written: u64,
    pending: Vec<u8>,
    pending_entries: Vec<(String, u32, u32)>,
    frames: Vec<FrameInfo>,
    entries: Vec<PackEntry>,
}

impl<W: Write> PackWriter<W> {
    pub fn new(out: W, codec: PackCodec) -> Self {
        Self {
            out,
            codec: codec.clamped(),
            written: 0,
            pending: Vec::new(),
            pending_entries: Vec::new(),
            frames: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Add one message. Its hash is computed here, so the table cannot disagree with the bytes.
    pub fn add(&mut self, message: &[u8]) -> Result<String> {
        ensure!(
            (message.len() as u64) < u64::from(u32::MAX)
                && (message.len() as u64) < MAX_OBJECT_BYTES,
            "message too large to pack ({} bytes)",
            message.len()
        );
        if !self.pending.is_empty() && self.pending.len() + message.len() > FRAME_TARGET {
            self.flush_frame()?;
        }
        let hash = hash_bytes(message);
        self.pending_entries.push((
            hash.clone(),
            self.pending.len() as u32,
            message.len() as u32,
        ));
        self.pending.extend_from_slice(message);
        Ok(hash)
    }

    fn flush_frame(&mut self) -> Result<()> {
        if self.pending_entries.is_empty() {
            return Ok(());
        }
        let compressed = self.codec.compress(&self.pending)?;
        let frame = self.frames.len() as u32;
        self.out.write_all(&compressed)?;
        self.frames.push(FrameInfo {
            offset: self.written,
            compressed: compressed.len() as u32,
            logical: self.pending.len() as u32,
            checksum: prefix8(&compressed),
        });
        self.written += compressed.len() as u64;
        for (hash, offset, length) in self.pending_entries.drain(..) {
            self.entries.push(PackEntry {
                hash,
                frame,
                offset,
                length,
            });
        }
        self.pending.clear();
        Ok(())
    }

    /// Append an already-compressed frame as it is, with its messages' hashes and places in it.
    /// Only for fuzzing the reader (`fuzz/fuzz_targets/pack_read.rs`): it lets arbitrary frame
    /// bytes reach the decoders behind valid checksums.
    #[doc(hidden)]
    pub fn add_compressed_frame(
        &mut self,
        compressed: &[u8],
        logical: u32,
        messages: &[(String, u32, u32)],
    ) -> Result<()> {
        self.flush_frame()?;
        let frame = self.frames.len() as u32;
        self.out.write_all(compressed)?;
        self.frames.push(FrameInfo {
            offset: self.written,
            compressed: compressed.len() as u32,
            logical,
            checksum: prefix8(compressed),
        });
        self.written += compressed.len() as u64;
        for (hash, offset, length) in messages {
            self.entries.push(PackEntry {
                hash: hash.clone(),
                frame,
                offset: *offset,
                length: *length,
            });
        }
        Ok(())
    }

    /// Write the last frame, the table and the footer. Returns the writer and the index.
    pub fn finish(mut self) -> Result<(W, PackIndex)> {
        self.flush_frame()?;
        let mut table = Vec::with_capacity(
            self.frames.len() * FRAME_RECORD + self.entries.len() * ENTRY_RECORD,
        );
        for frame in &self.frames {
            table.extend_from_slice(&frame.offset.to_le_bytes());
            table.extend_from_slice(&frame.compressed.to_le_bytes());
            table.extend_from_slice(&frame.logical.to_le_bytes());
            table.extend_from_slice(&frame.checksum);
        }
        for entry in &self.entries {
            table.extend_from_slice(&hex_to_bytes(&entry.hash)?);
            table.extend_from_slice(&entry.frame.to_le_bytes());
            table.extend_from_slice(&entry.offset.to_le_bytes());
            table.extend_from_slice(&entry.length.to_le_bytes());
        }
        let table_offset = self.written;
        self.out.write_all(&table)?;
        let mut footer = Vec::with_capacity(FOOTER_LEN);
        footer.extend_from_slice(&PACK_MAGIC);
        let (codec, level) = self.codec.bytes();
        footer.extend_from_slice(&[PACK_VERSION, codec, level, 0]);
        footer.extend_from_slice(&(self.frames.len() as u32).to_le_bytes());
        footer.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        footer.extend_from_slice(&table_offset.to_le_bytes());
        footer.extend_from_slice(&(table.len() as u64).to_le_bytes());
        footer.extend_from_slice(&prefix8(&table));
        footer.extend_from_slice(&[0u8; 4]);
        debug_assert_eq!(footer.len(), FOOTER_LEN);
        self.out.write_all(&footer)?;
        self.out.flush()?;
        Ok((
            self.out,
            PackIndex {
                codec: self.codec,
                frames: self.frames,
                entries: self.entries,
            },
        ))
    }
}

fn corrupt(what: impl Into<String>) -> anyhow::Error {
    CorruptObject {
        hash: String::new(),
        reason: what.into(),
    }
    .into()
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// Read and check a pack's footer and table.
pub fn read_index(path: &Path) -> Result<PackIndex> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let length = file.metadata()?.len();
    if length < FOOTER_LEN as u64 {
        return Err(corrupt("pack shorter than its footer"));
    }
    let mut footer = [0u8; FOOTER_LEN];
    file.seek(SeekFrom::Start(length - FOOTER_LEN as u64))?;
    file.read_exact(&mut footer)?;
    if footer[..8] != PACK_MAGIC {
        return Err(corrupt("not a Snail pack"));
    }
    if footer[8] != PACK_VERSION {
        return Err(corrupt(format!("unknown pack version {}", footer[8])));
    }
    let Some(codec) = PackCodec::from_bytes(footer[9], footer[10]) else {
        return Err(corrupt(format!(
            "unknown pack codec {} level {}",
            footer[9], footer[10]
        )));
    };
    let frames = u32_at(&footer, 12);
    let entries = u32_at(&footer, 16);
    let table_offset = u64_at(&footer, 20);
    let table_len = u64_at(&footer, 28);
    if frames > MAX_RECORDS || entries > MAX_RECORDS {
        return Err(corrupt("implausible pack table"));
    }
    let expected =
        u64::from(frames) * FRAME_RECORD as u64 + u64::from(entries) * ENTRY_RECORD as u64;
    if table_len != expected
        || table_offset.checked_add(table_len) != Some(length - FOOTER_LEN as u64)
    {
        return Err(corrupt("pack table does not fit the file"));
    }
    let mut table = vec![0u8; table_len as usize];
    file.seek(SeekFrom::Start(table_offset))?;
    file.read_exact(&mut table)?;
    if prefix8(&table) != footer[36..44] {
        return Err(corrupt("pack table checksum mismatch"));
    }
    let mut parsed_frames = Vec::with_capacity(frames as usize);
    let mut at = 0;
    for _ in 0..frames {
        let frame = FrameInfo {
            offset: u64_at(&table, at),
            compressed: u32_at(&table, at + 8),
            logical: u32_at(&table, at + 12),
            checksum: table[at + 16..at + 24].try_into().unwrap(),
        };
        if frame
            .offset
            .checked_add(u64::from(frame.compressed))
            .is_none_or(|end| end > table_offset)
        {
            return Err(corrupt("frame outside the pack"));
        }
        parsed_frames.push(frame);
        at += FRAME_RECORD;
    }
    let mut parsed_entries = Vec::with_capacity(entries as usize);
    for _ in 0..entries {
        let entry = PackEntry {
            hash: bytes_to_hex(&table[at..at + 32]),
            frame: u32_at(&table, at + 32),
            offset: u32_at(&table, at + 36),
            length: u32_at(&table, at + 40),
        };
        let Some(frame) = parsed_frames.get(entry.frame as usize) else {
            return Err(corrupt("entry names a missing frame"));
        };
        if u64::from(entry.offset) + u64::from(entry.length) > u64::from(frame.logical) {
            return Err(corrupt("entry outside its frame"));
        }
        parsed_entries.push(entry);
        at += ENTRY_RECORD;
    }
    Ok(PackIndex {
        codec,
        frames: parsed_frames,
        entries: parsed_entries,
    })
}

/// Read and decompress one frame, checking its recorded checksum and size.
pub fn read_frame(file: &mut File, codec: PackCodec, frame: &FrameInfo) -> Result<Vec<u8>> {
    if u64::from(frame.logical) > MAX_OBJECT_BYTES.max(64 * FRAME_TARGET as u64) {
        return Err(corrupt("frame too large"));
    }
    let mut compressed = vec![0u8; frame.compressed as usize];
    file.seek(SeekFrom::Start(frame.offset))?;
    file.read_exact(&mut compressed)
        .map_err(|_| corrupt("pack truncated inside a frame"))?;
    if prefix8(&compressed) != frame.checksum {
        return Err(corrupt("frame checksum mismatch"));
    }
    let bytes = codec.decompress(&compressed, frame.logical as usize)?;
    if bytes.len() != frame.logical as usize {
        return Err(corrupt("frame has the wrong length"));
    }
    Ok(bytes)
}

/// One message out of a decompressed frame, checked against its identity.
pub fn slice_message(frame: &[u8], hash: &str, offset: u32, length: u32) -> Result<Vec<u8>> {
    let start = offset as usize;
    let end = start + length as usize;
    if end > frame.len() {
        return Err(corrupt("message outside its frame"));
    }
    let bytes = &frame[start..end];
    if hash_bytes(bytes) != hash {
        return Err(CorruptObject {
            hash: hash.to_string(),
            reason: "packed message does not match its hash".into(),
        }
        .into());
    }
    Ok(bytes.to_vec())
}

/// Decompress every frame and check every message: what Verify does with a pack (E23.10).
/// Returns the hashes that failed, or an error when the pack itself cannot be read.
pub fn verify(path: &Path) -> Result<(PackIndex, Vec<String>)> {
    let index = read_index(path)?;
    let mut file = File::open(path)?;
    // One decompressed frame at a time, whatever order the table lists entries in.
    let mut by_frame: Vec<Vec<&PackEntry>> = vec![Vec::new(); index.frames.len()];
    for entry in &index.entries {
        by_frame[entry.frame as usize].push(entry);
    }
    let mut damaged = Vec::new();
    for (frame, entries) in index.frames.iter().zip(&by_frame) {
        let bytes = read_frame(&mut file, index.codec, frame).ok();
        for entry in entries {
            let ok = bytes.as_deref().is_some_and(|frame| {
                slice_message(frame, &entry.hash, entry.offset, entry.length).is_ok()
            });
            if !ok {
                damaged.push(entry.hash.clone());
            }
        }
    }
    Ok((index, damaged))
}

/// Every message in a pack, in order, for export and compaction. Damaged ones are skipped and
/// named in the second list.
pub fn read_all(
    path: &Path,
    mut each: impl FnMut(&PackEntry, Vec<u8>) -> Result<()>,
) -> Result<Vec<String>> {
    let index = read_index(path)?;
    let mut file = File::open(path)?;
    let mut damaged = Vec::new();
    let mut current: Option<(u32, Option<Vec<u8>>)> = None;
    for entry in &index.entries {
        if current
            .as_ref()
            .is_none_or(|(frame, _)| *frame != entry.frame)
        {
            let frame = &index.frames[entry.frame as usize];
            current = Some((entry.frame, read_frame(&mut file, index.codec, frame).ok()));
        }
        let bytes = current
            .as_ref()
            .and_then(|(_, frame)| frame.as_deref())
            .and_then(|frame| slice_message(frame, &entry.hash, entry.offset, entry.length).ok());
        match bytes {
            Some(bytes) => each(entry, bytes)?,
            None => damaged.push(entry.hash.clone()),
        }
    }
    Ok(damaged)
}

/// Write a whole pack to `path` atomically from messages, verifying it back before the rename.
pub fn write_pack<B: AsRef<[u8]>>(
    path: &Path,
    codec: PackCodec,
    messages: impl IntoIterator<Item = B>,
) -> Result<PackIndex> {
    let parent = path.parent().context("pack path has no directory")?;
    std::fs::create_dir_all(parent)?;
    let temp = path.with_extension(format!("snailpack.tmp-{}", std::process::id()));
    let result = (|| {
        let file = File::create(&temp)?;
        let mut writer = PackWriter::new(std::io::BufWriter::new(file), codec);
        for message in messages {
            writer.add(message.as_ref())?;
        }
        let (out, index) = writer.finish()?;
        let file = out.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        drop(file);
        let (_, damaged) = verify(&temp)?;
        if !damaged.is_empty() {
            bail!(
                "a new pack failed its own check ({} messages)",
                damaged.len()
            );
        }
        crate::atomic_file::replace_file(&temp, path)?;
        Ok(index)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("snail-pack-{name}-{}-{nonce}", std::process::id()))
    }

    fn messages() -> Vec<Vec<u8>> {
        (0..300)
            .map(|index| {
                format!(
                    "From: a{index}@example.com\r\nSubject: Receipt {index}\r\n\r\n{}",
                    "Thank you for your order. Your receipt follows.\r\n".repeat(50 + index % 90)
                )
                .into_bytes()
            })
            .collect()
    }

    const ZSTD: PackCodec = PackCodec::Zstd { level: 9 };
    const XZ: PackCodec = PackCodec::Xz {
        preset: 6,
        extreme: false,
    };

    #[test]
    fn a_pack_round_trips_and_is_smaller_than_its_messages() {
        for codec in [
            ZSTD,
            XZ,
            PackCodec::Xz {
                preset: 9,
                extreme: true,
            },
        ] {
            round_trip(codec);
        }
    }

    fn round_trip(codec: PackCodec) {
        let dir = temp_dir("round");
        let path = dir.join("2020-01.snailpack");
        let mail = messages();
        let index = write_pack(&path, codec, mail.iter().map(Vec::as_slice)).unwrap();
        assert_eq!(index.codec, codec);
        assert!(index.frames.len() > 1, "about 1 MiB a frame");
        assert_eq!(index.entries.len(), mail.len());
        let reread = read_index(&path).unwrap();
        assert_eq!(reread, index);
        let total: usize = mail.iter().map(Vec::len).sum();
        let on_disk = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(on_disk * 10 < total, "{on_disk} of {total}");

        let mut file = File::open(&path).unwrap();
        for (entry, original) in index.entries.iter().zip(&mail) {
            let frame = read_frame(&mut file, codec, &index.frames[entry.frame as usize]).unwrap();
            assert_eq!(
                &slice_message(&frame, &entry.hash, entry.offset, entry.length).unwrap(),
                original
            );
        }
        let mut seen = 0;
        let damaged = read_all(&path, |_, _| {
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((seen, damaged.len()), (mail.len(), 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_packs_are_corrupt_not_mail() {
        damage(PackCodec::Zstd { level: 3 });
        damage(XZ);
    }

    fn damage(codec: PackCodec) {
        let dir = temp_dir("damage");
        let path = dir.join("p.snailpack");
        let mail = messages();
        let index = write_pack(&path, codec, mail.iter().map(Vec::as_slice)).unwrap();
        let good = std::fs::read(&path).unwrap();
        let is_corrupt = |result: Result<PackIndex>| {
            let error = result.unwrap_err();
            assert!(error.downcast_ref::<CorruptObject>().is_some(), "{error:#}");
        };

        // Truncated, a future version, a foreign file, a bent table.
        std::fs::write(&path, &good[..good.len() - 10]).unwrap();
        is_corrupt(read_index(&path));
        let mut future = good.clone();
        let at = good.len() - FOOTER_LEN + 8;
        future[at] = 9;
        std::fs::write(&path, &future).unwrap();
        is_corrupt(read_index(&path));
        std::fs::write(&path, b"hello").unwrap();
        is_corrupt(read_index(&path));
        let mut bent = good.clone();
        let table = index.frames.last().unwrap().offset as usize
            + index.frames.last().unwrap().compressed as usize;
        bent[table + 3] ^= 1;
        std::fs::write(&path, &bent).unwrap();
        is_corrupt(read_index(&path));

        // A flipped byte inside the second frame: that frame's messages are damaged, the rest
        // still read.
        let mut flipped = good.clone();
        let second = &index.frames[1];
        flipped[second.offset as usize + 20] ^= 0x10;
        std::fs::write(&path, &flipped).unwrap();
        let (_, damaged) = verify(&path).unwrap();
        let in_second = index
            .entries
            .iter()
            .filter(|entry| entry.frame == 1)
            .count();
        assert_eq!(damaged.len(), in_second);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn large_messages_get_frames_of_their_own() {
        let dir = temp_dir("large");
        let path = dir.join("p.snailpack");
        let big = vec![b'x'; 3 * FRAME_TARGET];
        let small = b"From: a\r\n\r\nsmall".to_vec();
        let index = write_pack(&path, XZ, [small.as_slice(), &big, &small]).unwrap();
        assert_eq!(index.frames.len(), 3);
        let mut file = File::open(&path).unwrap();
        let entry = &index.entries[1];
        let frame = read_frame(&mut file, XZ, &index.frames[entry.frame as usize]).unwrap();
        assert_eq!(
            slice_message(&frame, &entry.hash, entry.offset, entry.length).unwrap(),
            big
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codecs_are_recorded_in_two_bytes() {
        for codec in [
            PackCodec::Zstd { level: 1 },
            PackCodec::Zstd { level: 19 },
            PackCodec::Xz {
                preset: 0,
                extreme: false,
            },
            PackCodec::Xz {
                preset: 9,
                extreme: true,
            },
        ] {
            let (codec_byte, level) = codec.bytes();
            assert_eq!(PackCodec::from_bytes(codec_byte, level), Some(codec));
        }
        assert_eq!(PackCodec::from_bytes(CODEC_ZSTD, 0), None);
        assert_eq!(PackCodec::from_bytes(CODEC_XZ, 10), None);
        assert_eq!(PackCodec::from_bytes(3, 1), None);
        assert_eq!(
            PackCodec::Xz {
                preset: 9,
                extreme: true
            }
            .label(),
            "xz 9e"
        );
    }

    #[test]
    fn xz_frames_are_smaller_and_bounded_on_decode() {
        // Prose-like text: words drawn from a vocabulary, as mail bodies are. (The receipts in
        // `messages()` repeat so exactly that zstd wins on them.)
        let words = [
            "the",
            "order",
            "meeting",
            "tomorrow",
            "invoice",
            "please",
            "attached",
            "regards",
            "schedule",
            "project",
            "update",
            "thanks",
            "review",
            "draft",
            "report",
            "weekly",
            "account",
            "payment",
            "shipping",
            "delivered",
            "question",
            "answer",
            "notes",
            "plan",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut frame = Vec::with_capacity(FRAME_TARGET);
        while frame.len() < FRAME_TARGET {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            frame.extend_from_slice(words[(state % words.len() as u64) as usize].as_bytes());
            frame.push(if state.is_multiple_of(13) { b'\n' } else { b' ' });
        }
        let zstd = ZSTD.compress(&frame).unwrap();
        let xz = XZ.compress(&frame).unwrap();
        assert!(xz.len() < zstd.len(), "xz {} zstd {}", xz.len(), zstd.len());
        assert_eq!(XZ.decompress(&xz, frame.len()).unwrap(), frame);
        // Told the frame is shorter than it is: never more than one byte past the claim, which
        // read_frame then rejects as the wrong length.
        let short = XZ.decompress(&xz, 1000).unwrap_or_default();
        assert!(short.len() <= 1001);
        // Noise is corrupt, not a panic.
        let noise: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let _ = XZ.decompress(&noise, FRAME_TARGET);
    }
}
