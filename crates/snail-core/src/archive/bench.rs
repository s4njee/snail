//! `snail archive bench` (backlog E25.1): what each codec and layout would cost on this store's
//! own mail.
//!
//! The mail is only read. Compressed copies go into a directory made for the run, one candidate
//! at a time, and each is deleted once it has been measured.
//!
//! A sample is made of consecutive messages from account-months spread evenly over the mailbox,
//! because a pack holds one account's month in date order and its ratio comes from that
//! neighbourhood. Every message
//! is decompressed and checked against its hash, so a candidate that loses a byte fails the run
//! instead of winning it.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::pack::{PackCodec, slice_message};
use crate::activity::thread_cpu_time;
use crate::cache::hash_bytes;
use crate::store::{Store, allocated_bytes};

/// The dictionary size and training sample of the E23 spike.
const DICTIONARY_BYTES: usize = 110 * 1024;
const DICTIONARY_SAMPLES: usize = 2_000;
/// The most of one message the trainer sees: a large attachment teaches it nothing.
const DICTIONARY_SAMPLE_BYTES: usize = 64 * 1024;
/// The window of `zstd --long=27`, as in the E23 spike.
const LONG_WINDOW_LOG: u32 = 27;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Candidate {
    Zstd(i32),
    ZstdDictionary(i32),
    ZstdLong(i32),
    Xz { preset: u32, extreme: bool },
}

impl Candidate {
    /// The candidates E25.1 names.
    pub const ALL: [Self; 7] = [
        Self::Zstd(3),
        Self::Zstd(9),
        Self::Zstd(19),
        Self::ZstdDictionary(9),
        Self::ZstdLong(19),
        Self::Xz {
            preset: 6,
            extreme: false,
        },
        Self::Xz {
            preset: 9,
            extreme: true,
        },
    ];

    pub fn label(self) -> String {
        match self {
            Self::Zstd(level) => format!("zstd {level}"),
            Self::ZstdDictionary(level) => format!("zstd {level} + dictionary"),
            Self::ZstdLong(level) => format!("zstd {level} --long"),
            Self::Xz { preset, extreme } => PackCodec::Xz { preset, extreme }.label(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// One file per message.
    Loose,
    /// Packs whose frames hold about this many bytes of original mail.
    Pack { frame: usize },
}

impl Layout {
    /// The layouts E25.1 names.
    pub const ALL: [Self; 4] = [
        Self::Loose,
        Self::Pack { frame: 256 * 1024 },
        Self::Pack { frame: 1024 * 1024 },
        Self::Pack {
            frame: 4 * 1024 * 1024,
        },
    ];

    pub fn label(self) -> String {
        match self {
            Self::Loose => "loose".into(),
            Self::Pack { frame } if frame < 1024 * 1024 => format!("pack, {} KiB", frame / 1024),
            Self::Pack { frame } => format!("pack, {} MiB", frame / (1024 * 1024)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// About how much original mail to measure; `None` is all of it.
    pub sample_bytes: Option<u64>,
    /// Messages opened, cold and then warm, for each result.
    pub opens: usize,
    /// Where to make the run's own directory. Its filesystem is the one being measured.
    pub dir: PathBuf,
}

/// Percentiles of one kind of message open, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Latency {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Measurement {
    pub codec: String,
    pub layout: String,
    /// Allocated blocks where the platform reports them, with the dictionary if there is one.
    pub disk_bytes: u64,
    /// Compressed bytes, with the dictionary if there is one.
    pub compressed_bytes: u64,
    pub ratio: f64,
    pub compress_mb_s: f64,
    pub decompress_mb_s: f64,
    pub compress_cpu_s: f64,
    pub decompress_cpu_s: f64,
    /// How far the process's peak memory rose above where the candidate started. Linux only.
    pub peak_memory_bytes: Option<u64>,
    /// Opens after asking the system to drop the file from its cache. Linux only.
    pub open_cold_ms: Option<Latency>,
    pub open_warm_ms: Latency,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub messages: u64,
    pub original_bytes: u64,
    /// Messages and account-months the store holds, and how many months were measured.
    pub store_messages: u64,
    pub store_months: usize,
    pub sampled_months: usize,
    /// Messages with no readable copy on this machine.
    pub skipped: u64,
    pub dictionary_bytes: u64,
    pub results: Vec<Measurement>,
}

impl Report {
    /// The table for `BENCH.md`.
    pub fn markdown(&self) -> String {
        let mut out = format!(
            "{} messages, {} of mail, from {} of {} account-months ({} messages in the store)\n\n\
             | Layout | Codec | On disk | Ratio | Compress | Decompress | CPU, compress / decompress \
             | Peak memory | Open cold p50 / p95 / p99 | Open warm p50 / p95 / p99 |\n\
             |---|---|---|---|---|---|---|---|---|---|\n",
            self.messages,
            megabytes(self.original_bytes),
            self.sampled_months,
            self.store_months,
            self.store_messages,
        );
        for row in &self.results {
            let latency = |value: Latency| {
                format!("{:.2} / {:.2} / {:.2} ms", value.p50, value.p95, value.p99)
            };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {:.2}× | {:.1} MB/s | {:.0} MB/s | {:.1} / {:.1} s | {} | {} | {} |",
                row.layout,
                row.codec,
                megabytes(row.disk_bytes),
                row.ratio,
                row.compress_mb_s,
                row.decompress_mb_s,
                row.compress_cpu_s,
                row.decompress_cpu_s,
                row.peak_memory_bytes.map_or("–".into(), megabytes),
                row.open_cold_ms.map_or("–".into(), latency),
                latency(row.open_warm_ms),
            );
        }
        out
    }
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// Measure every candidate in every layout. `progress` hears the name of each as it starts.
pub fn run(store: &Store, options: &Options, progress: &mut dyn FnMut(&str)) -> Result<Report> {
    run_matrix(store, options, &Candidate::ALL, &Layout::ALL, progress)
}

fn run_matrix(
    store: &Store,
    options: &Options,
    candidates: &[Candidate],
    layouts: &[Layout],
    progress: &mut dyn FnMut(&str),
) -> Result<Report> {
    ensure!(options.opens > 0, "open at least one message");
    let scratch = Scratch::new(&options.dir)?;
    progress("choosing messages");
    let sample = Sample::choose(store, options.sample_bytes)?;
    if sample.messages == 0 {
        bail!("no mail is stored on this computer, so there is nothing to measure");
    }
    let dictionary = if candidates
        .iter()
        .any(|candidate| matches!(candidate, Candidate::ZstdDictionary(_)))
    {
        progress("training a dictionary");
        train(store, &sample)?
    } else {
        Vec::new()
    };
    let mut results = Vec::new();
    for &layout in layouts {
        for &candidate in candidates {
            progress(&format!("{}, {}", layout.label(), candidate.label()));
            let dir = scratch.0.join("candidate");
            std::fs::create_dir(&dir)?;
            let measured = measure(
                store,
                &sample,
                candidate,
                layout,
                &dictionary,
                options.opens,
                &dir,
            );
            std::fs::remove_dir_all(&dir)?;
            results.push(
                measured.with_context(|| {
                    format!("measure {} in {}", candidate.label(), layout.label())
                })?,
            );
        }
    }
    Ok(Report {
        messages: sample.messages,
        original_bytes: sample.bytes,
        store_messages: sample.store_messages,
        store_months: sample.store_months,
        sampled_months: sample.months.len(),
        skipped: sample.skipped,
        dictionary_bytes: dictionary.len() as u64,
        results,
    })
}

/// The run's own directory, deleted when it ends however it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let dir = parent.join(format!(
            "snail-archive-bench-{}-{nonce}",
            std::process::id()
        ));
        // Not `create_dir_all`: a directory that already exists is not ours to delete.
        std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The messages being measured: account-months of hashes, each in the order a pack holds them.
struct Sample {
    months: Vec<Vec<String>>,
    messages: u64,
    bytes: u64,
    skipped: u64,
    store_messages: u64,
    store_months: usize,
}

impl Sample {
    fn choose(store: &Store, limit: Option<u64>) -> Result<Self> {
        let mut all: Vec<((i64, String), Vec<String>)> = Vec::new();
        store.with_db(|conn| {
            // The same mail, in the same order, as `Store::pack_step` packs.
            let mut statement = conn.prepare(
                "SELECT account_id, strftime('%Y-%m', date, 'unixepoch') AS month, raw_hash
                 FROM message
                 WHERE provider IN ('gmail', 'imap') AND raw_hash IS NOT NULL
                   AND date IS NOT NULL
                   AND (gmail_id IS NULL OR gmail_id NOT LIKE 'sent-%')
                 GROUP BY account_id, month, raw_hash
                 ORDER BY account_id, month, min(date), raw_hash",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let key: (i64, String) = (row.get(0)?, row.get(1)?);
                if all.last().is_none_or(|(last, _)| *last != key) {
                    all.push((key, Vec::new()));
                }
                all.last_mut().expect("just pushed").1.push(row.get(2)?);
            }
            Ok(())
        })?;
        let mut sample = Self {
            months: Vec::new(),
            messages: 0,
            bytes: 0,
            skipped: 0,
            store_messages: all.iter().map(|(_, hashes)| hashes.len() as u64).sum(),
            store_months: all.len(),
        };
        // A busy month can hold more than the whole sample, so one month gives an eighth of it at
        // most, or more in a mailbox with fewer months. Its first messages are still neighbours.
        let share = limit.map(|limit| limit / all.len().clamp(1, 8) as u64);
        let mut chosen = Vec::new();
        for index in spread(all.len()) {
            if limit.is_some_and(|limit| sample.bytes >= limit) {
                break;
            }
            let mut month = Vec::new();
            let mut month_bytes = 0;
            for hash in &all[index].1 {
                if share.is_some_and(|share| month_bytes >= share) {
                    break;
                }
                match store.cache().get(hash) {
                    Ok(Some(bytes)) if !bytes.is_empty() => {
                        month_bytes += bytes.len() as u64;
                        month.push(hash.clone());
                    }
                    _ => sample.skipped += 1,
                }
            }
            if !month.is_empty() {
                sample.messages += month.len() as u64;
                sample.bytes += month_bytes;
                chosen.push((index, month));
            }
        }
        chosen.sort_by_key(|(index, _)| *index);
        sample.months = chosen.into_iter().map(|(_, month)| month).collect();
        Ok(sample)
    }

    /// Every `n`th hash, so about `count` in all, across the whole sample.
    fn evenly(&self, count: usize) -> Vec<&String> {
        let step = (self.messages as usize / count.max(1)).max(1);
        self.months.iter().flatten().step_by(step).collect()
    }
}

/// `0..len` reordered so that every prefix is spread over the whole range: the middle, then the
/// quarters, then the eighths.
fn spread(len: usize) -> Vec<usize> {
    let bits = len.next_power_of_two().trailing_zeros();
    if bits == 0 {
        return (0..len).collect();
    }
    (0..1usize << bits)
        .map(|index| (index + 1) % (1 << bits))
        .map(|index| index.reverse_bits() >> (usize::BITS - bits))
        .filter(|index| *index < len)
        .collect()
}

fn read_message(store: &Store, hash: &str) -> Result<Vec<u8>> {
    store
        .cache()
        .get(hash)?
        .with_context(|| format!("message {hash} disappeared during the run"))
}

/// A dictionary from the sample's own mail, as E23.7 would train one per account.
fn train(store: &Store, sample: &Sample) -> Result<Vec<u8>> {
    let mut samples = Vec::new();
    for hash in sample.evenly(DICTIONARY_SAMPLES) {
        let mut bytes = read_message(store, hash)?;
        bytes.truncate(DICTIONARY_SAMPLE_BYTES);
        samples.push(bytes);
    }
    zstd::dict::from_samples(&samples, DICTIONARY_BYTES)
        .context("train a dictionary (a very small mailbox has too little mail for one)")
}

/// One candidate's compressor and decompressor, kept across frames as a packing job would.
struct Coder {
    candidate: Candidate,
    zstd: Option<(
        zstd::bulk::Compressor<'static>,
        zstd::bulk::Decompressor<'static>,
    )>,
}

impl Coder {
    fn new(candidate: Candidate, dictionary: &[u8]) -> Result<Self> {
        use zstd::zstd_safe::CParameter;
        let (level, dictionary) = match candidate {
            Candidate::Xz { .. } => {
                return Ok(Self {
                    candidate,
                    zstd: None,
                });
            }
            Candidate::Zstd(level) | Candidate::ZstdLong(level) => (level, &[][..]),
            Candidate::ZstdDictionary(level) => (level, dictionary),
        };
        let mut compressor = zstd::bulk::Compressor::with_dictionary(level, dictionary)?;
        compressor.set_parameter(CParameter::ChecksumFlag(true))?;
        compressor.set_parameter(CParameter::ContentSizeFlag(true))?;
        if matches!(candidate, Candidate::ZstdLong(_)) {
            compressor.set_parameter(CParameter::EnableLongDistanceMatching(true))?;
            compressor.set_parameter(CParameter::WindowLog(LONG_WINDOW_LOG))?;
        }
        Ok(Self {
            candidate,
            zstd: Some((
                compressor,
                zstd::bulk::Decompressor::with_dictionary(dictionary)?,
            )),
        })
    }

    fn compress(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        match (&mut self.zstd, self.candidate) {
            (Some((compressor, _)), _) => Ok(compressor.compress(bytes)?),
            (None, Candidate::Xz { preset, extreme }) => {
                PackCodec::Xz { preset, extreme }.compress(bytes)
            }
            (None, _) => unreachable!("only xz has no zstd contexts"),
        }
    }

    fn decompress(&mut self, compressed: &[u8], logical: usize) -> Result<Vec<u8>> {
        match (&mut self.zstd, self.candidate) {
            (Some((_, decompressor)), _) => Ok(decompressor.decompress(compressed, logical)?),
            (None, Candidate::Xz { preset, extreme }) => {
                PackCodec::Xz { preset, extreme }.decompress(compressed, logical)
            }
            (None, _) => unreachable!("only xz has no zstd contexts"),
        }
    }
}

/// A compressed run of messages: a whole file for a loose object, one frame of a pack otherwise.
struct Frame {
    file: usize,
    offset: u64,
    compressed: u32,
    logical: u32,
    checksum: [u8; 8],
}

struct Entry {
    hash: String,
    frame: usize,
    offset: u32,
    length: u32,
}

#[derive(Default)]
struct Timer {
    wall: Duration,
    cpu: Duration,
}

impl Timer {
    fn time<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let cpu = thread_cpu_time();
        let started = Instant::now();
        let value = work();
        self.wall += started.elapsed();
        self.cpu += thread_cpu_time().saturating_sub(cpu);
        value
    }

    fn megabytes_per_second(&self, bytes: u64) -> f64 {
        bytes as f64 / 1_000_000.0 / self.wall.as_secs_f64().max(1e-9)
    }
}

/// Writes one candidate's files, compressing a frame at a time.
struct Writer<'a> {
    dir: &'a Path,
    coder: &'a mut Coder,
    timer: Timer,
    files: Vec<PathBuf>,
    open: Option<(File, u64)>,
    pending: Vec<u8>,
    pending_entries: Vec<(String, u32, u32)>,
    frames: Vec<Frame>,
    entries: Vec<Entry>,
}

impl Writer<'_> {
    fn add(&mut self, hash: &str, message: &[u8], frame: usize) -> Result<()> {
        if !self.pending.is_empty() && self.pending.len() + message.len() > frame {
            self.flush()?;
        }
        self.pending_entries.push((
            hash.to_string(),
            self.pending.len() as u32,
            message.len() as u32,
        ));
        self.pending.extend_from_slice(message);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending_entries.is_empty() {
            return Ok(());
        }
        let compressed = self.timer.time(|| self.coder.compress(&self.pending))?;
        if self.open.is_none() {
            // Spread like the object store, so no directory holds the whole mailbox.
            let dir = self.dir.join(format!("{:03}", self.files.len() % 256));
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(self.files.len().to_string());
            self.open = Some((File::create(&path)?, 0));
            self.files.push(path);
        }
        let (file, written) = self.open.as_mut().expect("just opened");
        file.write_all(&compressed)?;
        let number = self.frames.len();
        self.frames.push(Frame {
            file: self.files.len() - 1,
            offset: *written,
            compressed: compressed.len() as u32,
            logical: self.pending.len() as u32,
            checksum: checksum(&compressed),
        });
        *written += compressed.len() as u64;
        self.entries.extend(
            self.pending_entries
                .drain(..)
                .map(|(hash, offset, length)| Entry {
                    hash,
                    frame: number,
                    offset,
                    length,
                }),
        );
        self.pending.clear();
        Ok(())
    }

    fn end_file(&mut self) -> Result<()> {
        self.flush()?;
        self.open = None;
        Ok(())
    }
}

fn checksum(bytes: &[u8]) -> [u8; 8] {
    Sha256::digest(bytes)[..8]
        .try_into()
        .expect("a SHA-256 is longer than 8 bytes")
}

fn measure(
    store: &Store,
    sample: &Sample,
    candidate: Candidate,
    layout: Layout,
    dictionary: &[u8],
    opens: usize,
    dir: &Path,
) -> Result<Measurement> {
    let baseline = reset_peak_memory();
    let mut coder = Coder::new(candidate, dictionary)?;
    let mut writer = Writer {
        dir,
        coder: &mut coder,
        timer: Timer::default(),
        files: Vec::new(),
        open: None,
        pending: Vec::new(),
        pending_entries: Vec::new(),
        frames: Vec::new(),
        entries: Vec::new(),
    };
    for month in &sample.months {
        for hash in month {
            let message = read_message(store, hash)?;
            match layout {
                Layout::Loose => {
                    writer.add(hash, &message, usize::MAX)?;
                    writer.end_file()?;
                }
                Layout::Pack { frame } => writer.add(hash, &message, frame)?,
            }
        }
        writer.end_file()?;
    }
    let Writer {
        timer: compress,
        files,
        frames,
        entries,
        ..
    } = writer;
    flush_to_disk();

    let mut decompress = Timer::default();
    let mut entry = entries.iter().peekable();
    for (number, frame) in frames.iter().enumerate() {
        let compressed = read_compressed(&files, frame)?;
        let bytes = decompress.time(|| coder.decompress(&compressed, frame.logical as usize))?;
        while let Some(entry) = entry.next_if(|entry| entry.frame == number) {
            slice_message(&bytes, &entry.hash, entry.offset, entry.length)?;
        }
    }
    let peak_memory_bytes = baseline
        .zip(status_bytes("VmHWM:"))
        .map(|(before, peak)| peak.saturating_sub(before));

    // Evenly spaced, then shuffled, so neighbouring opens do not share a frame.
    let step = (entries.len() / opens).max(1);
    let mut chosen: Vec<&Entry> = entries.iter().step_by(step).take(opens).collect();
    chosen.sort_by_key(|entry| hash_bytes(entry.hash.as_bytes()));
    let mut open_all = |cold: bool| -> Result<Option<Latency>> {
        let mut times = Vec::with_capacity(chosen.len());
        for entry in &chosen {
            let frame = &frames[entry.frame];
            if cold && !drop_from_cache(&files[frame.file])? {
                return Ok(None);
            }
            let started = Instant::now();
            open_message(&mut coder, &files, frame, entry)?;
            times.push(started.elapsed());
        }
        Ok(Some(latency(times)))
    };
    let open_cold_ms = open_all(true)?;
    // The cold pass read every file, except where it could not run.
    if open_cold_ms.is_none() {
        open_all(false)?;
    }
    let open_warm_ms = open_all(false)?.expect("a warm open needs nothing from the system");

    let extra = match candidate {
        Candidate::ZstdDictionary(_) => dictionary.len() as u64,
        _ => 0,
    };
    let compressed_bytes = frames
        .iter()
        .map(|frame| u64::from(frame.compressed))
        .sum::<u64>()
        + extra;
    Ok(Measurement {
        codec: candidate.label(),
        layout: layout.label(),
        disk_bytes: files.iter().map(|path| allocated_bytes(path)).sum::<u64>() + extra,
        compressed_bytes,
        ratio: sample.bytes as f64 / compressed_bytes as f64,
        compress_mb_s: compress.megabytes_per_second(sample.bytes),
        decompress_mb_s: decompress.megabytes_per_second(sample.bytes),
        compress_cpu_s: compress.cpu.as_secs_f64(),
        decompress_cpu_s: decompress.cpu.as_secs_f64(),
        peak_memory_bytes,
        open_cold_ms,
        open_warm_ms,
    })
}

fn read_compressed(files: &[PathBuf], frame: &Frame) -> Result<Vec<u8>> {
    let mut file = File::open(&files[frame.file])?;
    file.seek(SeekFrom::Start(frame.offset))?;
    let mut compressed = vec![0; frame.compressed as usize];
    file.read_exact(&mut compressed)?;
    Ok(compressed)
}

/// What [`super::ArchiveReader`] does once SQLite has said where the message is: read its frame,
/// check it, decompress it, cut the message out and check that against its hash.
fn open_message(coder: &mut Coder, files: &[PathBuf], frame: &Frame, entry: &Entry) -> Result<()> {
    let compressed = read_compressed(files, frame)?;
    ensure!(
        checksum(&compressed) == frame.checksum,
        "a frame changed on disk during the run"
    );
    let bytes = coder.decompress(&compressed, frame.logical as usize)?;
    slice_message(&bytes, &entry.hash, entry.offset, entry.length)?;
    Ok(())
}

fn latency(mut times: Vec<Duration>) -> Latency {
    times.sort();
    let at = |share: f64| {
        let index = ((times.len() - 1) as f64 * share).round() as usize;
        times[index].as_secs_f64() * 1000.0
    };
    Latency {
        p50: at(0.50),
        p95: at(0.95),
        p99: at(0.99),
    }
}

/// Written pages must reach the disk before their blocks are counted or their cache is dropped.
fn flush_to_disk() {
    #[cfg(unix)]
    // SAFETY: `sync` takes no arguments and cannot fail.
    unsafe {
        libc::sync()
    };
}

/// Ask the system to forget a file's cached pages. False where there is no such request.
fn drop_from_cache(path: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        let file = File::open(path)?;
        // SAFETY: the descriptor is open for the whole call.
        let result =
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        ensure!(
            result == 0,
            "drop a file from the page cache: error {result}"
        );
        Ok(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Start the process's peak-memory mark again from its current size, which is returned.
fn reset_peak_memory() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    // Memory the last candidate freed but the allocator kept would hide what this one needs.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: only returns unused heap pages to the system.
    unsafe {
        libc::malloc_trim(0)
    };
    std::fs::write("/proc/self/clear_refs", "5").ok()?;
    status_bytes("VmRSS:")
}

fn status_bytes(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(field))?;
    line.split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()
        .map(|kib| kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use crate::store::{NewMessage, ProviderRef};

    fn store_with_mail(name: &str) -> (Store, PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "snail-archive-bench-test-{name}-{}-{nonce}",
            std::process::id()
        ));
        let store = Store::open(&Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        })
        .unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        for index in 0..240i64 {
            let raw = format!(
                "From: a{index}@example.com\r\nSubject: Receipt {index}\r\n\r\n{}",
                format!("Order {index}: thank you, your receipt follows.\r\n")
                    .repeat(20 + index as usize % 30)
            );
            let hash = store.cache().put(raw.as_bytes()).unwrap();
            store
                .insert_message_if_new(&NewMessage {
                    account_id: account,
                    provider: Some(ProviderRef::Gmail {
                        id: format!("g{index}"),
                        thread_id: None,
                        history_id: None,
                    }),
                    // Twelve months of twenty messages.
                    date: Some(1_577_880_000 + (index / 20) * 31 * 86_400 + index),
                    raw_hash: Some(hash),
                    ..Default::default()
                })
                .unwrap();
        }
        (store, root)
    }

    /// Every file under `dir` with its contents.
    fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(contents(&path));
            } else {
                found.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn every_candidate_reads_back_and_the_stored_mail_is_untouched() {
        let (store, root) = store_with_mail("all");
        let scratch = root.join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let before = contents(&root.join("cache"));
        let options = Options {
            sample_bytes: None,
            opens: 20,
            dir: scratch.clone(),
        };
        let report = run(&store, &options, &mut |_| {}).unwrap();
        assert_eq!(report.results.len(), 28);
        assert_eq!((report.messages, report.skipped), (240, 0));
        assert_eq!((report.sampled_months, report.store_months), (12, 12));
        assert!(report.dictionary_bytes > 0);
        for row in &report.results {
            assert!(row.ratio > 1.0, "{row:?}");
            assert!(row.open_warm_ms.p50 <= row.open_warm_ms.p99, "{row:?}");
        }
        let ratio = |layout: &str| {
            report
                .results
                .iter()
                .find(|row| row.layout == layout && row.codec == "zstd 9")
                .unwrap()
                .ratio
        };
        assert!(ratio("pack, 256 KiB") > ratio("loose"));
        assert_eq!(report.markdown().lines().count(), 4 + 28);
        assert_eq!(contents(&root.join("cache")), before);
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_sample_is_neighbours_from_across_the_mailbox() {
        let (store, root) = store_with_mail("sample");
        let all = Sample::choose(&store, None).unwrap();
        let some = Sample::choose(&store, Some(all.bytes / 4)).unwrap();
        assert!(some.bytes >= all.bytes / 4 && some.bytes < all.bytes / 2);
        assert!(some.months.len() >= 6, "{} months", some.months.len());
        for month in &some.months {
            assert!(all.months.iter().any(|whole| whole.starts_with(month)));
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn spread_visits_every_index_once_starting_apart() {
        for len in [0, 1, 2, 3, 12, 100] {
            let mut order = spread(len);
            order.sort_unstable();
            assert_eq!(order, (0..len).collect::<Vec<_>>());
        }
        assert_eq!(spread(8)[..3], [4, 2, 6]);
    }
}
