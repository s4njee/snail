//! Complete history at mailbox scale (backlog E20.11).
//!
//! Runs the real historical download state machine (`history_step_with`) against a synthetic
//! Gmail of N messages, storing every one through MIME parsing, the zstd object envelope and
//! SQLite, then measures what E20 promises to keep bounded:
//!
//! ```sh
//! SNAIL_E20_BENCH_MESSAGES=500000 SNAIL_E20_BENCH_DIR=target/e20-bench \
//!     cargo test --release -p snail-core --test e20_bench -- --ignored --nocapture
//! ```
//!
//! Defaults: 500,000 messages in a fresh temp directory (removed afterwards unless
//! `SNAIL_E20_BENCH_DIR` is set). The mix is 70% plain text, 25% HTML newsletters and 5% with an
//! incompressible 200 KB attachment, so the compression ratio is not a best case.
//!
//! Reported: download throughput, peak RSS, SQLite size, object-store original and on-disk size,
//! restart time (reopen and resume), message-open latency (read, verify, decompress and parse
//! a random stored message) while the store is at full size, and the pre-E20 migration rate.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use snail_core::paths::Paths;
use snail_core::providers::gmail::{
    HistorySource, MessageList, MessageMeta, history_step_with, import_message,
};
use snail_core::store::{HistoryStatus, Store};

const PAGE: usize = 500;
const SLICE: usize = 200;

/// A Gmail with `total` messages, ids newest first, bodies made on demand.
struct SyntheticGmail {
    total: usize,
    fetched: AtomicUsize,
}

fn id_of(index: usize) -> String {
    format!("{index:012x}")
}

/// Deterministic words, so text compresses like text rather than like a repeated line.
fn words(seed: u64, count: usize) -> String {
    const VOCABULARY: [&str; 48] = [
        "the",
        "meeting",
        "invoice",
        "attached",
        "please",
        "review",
        "schedule",
        "project",
        "update",
        "thanks",
        "regards",
        "tomorrow",
        "budget",
        "draft",
        "team",
        "customer",
        "order",
        "shipping",
        "account",
        "security",
        "password",
        "receipt",
        "travel",
        "flight",
        "hotel",
        "conference",
        "agenda",
        "minutes",
        "deadline",
        "proposal",
        "contract",
        "signature",
        "quarter",
        "report",
        "numbers",
        "growth",
        "newsletter",
        "unsubscribe",
        "weekend",
        "family",
        "photos",
        "dinner",
        "reservation",
        "confirm",
        "delivery",
        "tracking",
        "support",
        "ticket",
    ];
    let mut state = seed | 1;
    let mut out = String::with_capacity(count * 7);
    for index in 0..count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push_str(VOCABULARY[(state % 48) as usize]);
        out.push(if index % 14 == 13 { '\n' } else { ' ' });
    }
    out
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn message(index: usize) -> Vec<u8> {
    let seed = index as u64 * 0x9E37_79B9_7F4A_7C15 + 1;
    let date = 1_100_000_000 + (index as i64) * 600;
    let headers = format!(
        "From: Sender {} <sender{}@example.com>\r\nTo: me@example.com\r\n\
         Subject: {}\r\nMessage-ID: <{index}@bench.example>\r\n\
         Date: {}\r\nMIME-Version: 1.0\r\n",
        index % 900,
        index % 900,
        words(seed, 6).trim(),
        chrono::DateTime::from_timestamp(date, 0)
            .unwrap()
            .to_rfc2822(),
    );
    match index % 20 {
        // 5%: an attachment that is already compressed.
        0 => {
            use base64::Engine as _;
            let attachment = base64::engine::general_purpose::STANDARD
                .encode(noise(seed, 200 * 1024))
                .as_bytes()
                .chunks(76)
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect::<Vec<_>>()
                .join("\r\n");
            format!(
                "{headers}Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n\
                 Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n--b\r\n\
                 Content-Type: image/jpeg; name=\"photo.jpg\"\r\n\
                 Content-Disposition: attachment; filename=\"photo.jpg\"\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{attachment}\r\n--b--\r\n",
                words(seed, 80)
            )
            .into_bytes()
        }
        // 25%: an HTML newsletter.
        1..=5 => {
            let mut html = String::from(
                "<html><head><style>.x{font-family:Helvetica,Arial;color:#333}</style></head><body>",
            );
            for paragraph in 0..30 {
                html.push_str(&format!(
                    "<table class=\"x\"><tr><td><a href=\"https://news.example.com/{index}/{paragraph}\">{}</a></td></tr></table>",
                    words(seed + paragraph, 40)
                ));
            }
            html.push_str("</body></html>");
            format!(
                "{headers}Content-Type: multipart/alternative; boundary=\"a\"\r\n\r\n--a\r\n\
                 Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n--a\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--a--\r\n",
                words(seed, 400)
            )
            .into_bytes()
        }
        // 70%: a plain-text conversation.
        _ => format!(
            "{headers}Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            words(seed, 150 + index % 400)
        )
        .into_bytes(),
    }
}

impl HistorySource for SyntheticGmail {
    fn head(&self) -> Result<Option<u64>> {
        Ok(Some(1))
    }

    fn list(&self, _query: &str, page_token: Option<&str>) -> Result<MessageList> {
        let start: usize = page_token.map_or(0, |token| token.parse().unwrap());
        let end = (start + PAGE).min(self.total);
        Ok(MessageList {
            // Newest first: the highest index is the newest message.
            ids: (start..end)
                .map(|offset| id_of(self.total - 1 - offset))
                .collect(),
            next_page_token: (end < self.total).then(|| end.to_string()),
            estimate: Some(self.total as u64),
        })
    }

    fn import(
        &self,
        store: &Store,
        account_id: i64,
        ids: &[String],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize> {
        let mut inserted = 0;
        for (done, id) in ids.iter().enumerate() {
            let index = usize::from_str_radix(id, 16).unwrap();
            let meta = MessageMeta {
                id: id.clone(),
                thread_id: Some(format!("t{}", index / 3)),
                label_ids: vec![
                    if index % 4 == 0 {
                        "INBOX"
                    } else {
                        "CATEGORY_UPDATES"
                    }
                    .into(),
                ],
            };
            if import_message(store, account_id, None, id, &meta, &message(index))? {
                inserted += 1;
            }
            self.fetched.fetch_add(1, Ordering::Relaxed);
            progress(done + 1, ids.len());
        }
        store.recount_account(account_id)?;
        Ok(inserted)
    }
}

fn peak_rss_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

fn file_size(path: &Path) -> u64 {
    let wal = path.with_extension("sqlite-wal");
    std::fs::metadata(path).map_or(0, |m| m.len()) + std::fs::metadata(wal).map_or(0, |m| m.len())
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index].as_secs_f64() * 1000.0
}

#[test]
#[ignore = "a long benchmark: see the module docs"]
fn complete_history_at_mailbox_scale() {
    let total: usize = std::env::var("SNAIL_E20_BENCH_MESSAGES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(500_000);
    let (dir, keep) = match std::env::var("SNAIL_E20_BENCH_DIR") {
        Ok(dir) => (PathBuf::from(dir), true),
        Err(_) => (
            std::env::temp_dir().join(format!("snail-e20-bench-{}", std::process::id())),
            false,
        ),
    };
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths {
        config: dir.join("config"),
        cache: dir.join("cache"),
        log: dir.join("log"),
    };
    let store = Store::open(&paths).unwrap();
    let account = store
        .insert_account("gmail", "bench@example.com", None, 0)
        .unwrap();
    let gmail = SyntheticGmail {
        total,
        fetched: AtomicUsize::new(0),
    };
    eprintln!("E20 bench: {total} messages into {}", dir.display());

    // Download half, "quit", reopen, and finish: the restart is part of the run.
    let started = Instant::now();
    let mut slices = 0;
    let mut slowest_slice = Duration::ZERO;
    let run = |store: &Store, until: usize, slices: &mut usize, slowest: &mut Duration| {
        loop {
            let slice = Instant::now();
            let report = history_step_with(
                &gmail,
                store,
                account,
                "-in:chats",
                SLICE,
                None,
                &mut |_, _| {},
            )
            .unwrap();
            *slowest = (*slowest).max(slice.elapsed());
            *slices += 1;
            if !report.more || gmail.fetched.load(Ordering::Relaxed) >= until {
                return report.status;
            }
        }
    };
    run(&store, total / 2, &mut slices, &mut slowest_slice);
    drop(store);
    let reopen = Instant::now();
    let store = Store::open(&paths).unwrap();
    let state = store.history_backfill(account).unwrap().unwrap();
    let restart = reopen.elapsed();
    let resumed_from = state.processed;
    let status = run(&store, usize::MAX, &mut slices, &mut slowest_slice);
    let elapsed = started.elapsed();
    assert_eq!(status, HistoryStatus::Complete);
    let state = store.history_backfill(account).unwrap().unwrap();
    assert_eq!(state.processed as usize, total);
    assert_eq!(state.downloaded as usize, total);
    assert_eq!(
        gmail.fetched.load(Ordering::Relaxed),
        total,
        "nothing fetched twice across the restart"
    );

    // Message open at full size: read, verify, decompress and parse random messages.
    let mut opens = Vec::new();
    let mut state_rng = 0x1234_5678_u64;
    for _ in 0..2_000 {
        state_rng ^= state_rng << 13;
        state_rng ^= state_rng >> 7;
        state_rng ^= state_rng << 17;
        let id = id_of(state_rng as usize % total);
        let hash = store.gmail_raw_hash(account, &id).unwrap().unwrap();
        let open = Instant::now();
        let raw = store.cache().get(&hash).unwrap().unwrap();
        let parsed = snail_core::mime::parse_raw(&raw).unwrap();
        opens.push(open.elapsed());
        assert!(parsed.subject.is_some());
    }
    opens.sort();

    let storage = store.object_storage().unwrap();
    let sqlite = file_size(&paths.store_db());

    // The pre-E20 migration rate: rewrite a sample of objects back to plain, then convert.
    let sample = 5_000.min(total);
    let mut rewritten = 0;
    for prefix in store.cache().prefixes().unwrap() {
        for hash in store.cache().hashes_in(&prefix).unwrap() {
            if rewritten == sample {
                break;
            }
            let bytes = store.cache().get(&hash).unwrap().unwrap();
            std::fs::write(store.cache().path(&hash), bytes).unwrap();
            rewritten += 1;
        }
    }
    let migrate = Instant::now();
    while !store.migrate_objects_step(256).unwrap().complete {}
    let migration = migrate.elapsed();

    eprintln!("messages                       {total}");
    eprintln!(
        "download                       {:.1} s, {:.0} messages/s, {slices} slices, slowest {:.0} ms",
        elapsed.as_secs_f64(),
        total as f64 / elapsed.as_secs_f64(),
        slowest_slice.as_secs_f64() * 1000.0
    );
    eprintln!(
        "restart                        {:.1} ms to reopen and load the cursor (resumed at {resumed_from})",
        restart.as_secs_f64() * 1000.0
    );
    eprintln!(
        "objects                        {} originals {:.1} MB, on disk {:.1} MB, ratio {:.2}x",
        storage.objects,
        mb(storage.logical),
        mb(storage.physical),
        storage.ratio().unwrap_or(0.0)
    );
    eprintln!("sqlite                         {:.1} MB", mb(sqlite));
    eprintln!(
        "message open                   p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
        percentile(&opens, 0.5),
        percentile(&opens, 0.99),
        percentile(&opens, 1.0)
    );
    eprintln!(
        "migration                      {sample} plain objects in {:.1} s ({:.0}/s)",
        migration.as_secs_f64(),
        sample as f64 / migration.as_secs_f64()
    );
    if let Some(peak) = peak_rss_mb() {
        eprintln!("peak RSS                       {peak:.0} MB");
    }

    // Opening a message stays interactive at full size.
    assert!(percentile(&opens, 0.99) < 100.0);
    drop(store);
    if !keep {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
