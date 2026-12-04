//! Backlog E26.6: does each CPU use level hold its target? Runs the object migration over a
//! fixed corpus at Low, Balanced, Fast and Maximum, the way the background worker does (workers
//! per level, background priority, Low's duty cycle), while the main thread opens stored
//! messages. Records the process's CPU share, throughput and open latency.
//!
//! ```text
//! cargo test --release -p snail-core --test e26_cpu -- --ignored --nocapture
//! ```
//! `SNAIL_E26_OBJECTS` sets the corpus size (default 4,000 messages of about 40 KB).

#![cfg(unix)]

use std::time::{Duration, Instant};

use snail_core::activity::{self, CpuUse};
use snail_core::paths::Paths;
use snail_core::store::Store;

/// The process's user + system CPU time.
fn process_cpu() -> Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a valid, writable rusage.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let time =
        |value: libc::timeval| Duration::new(value.tv_sec as u64, value.tv_usec as u32 * 1_000);
    time(usage.ru_utime) + time(usage.ru_stime)
}

/// Mail-like text: words, headers and quoted lines, so zstd has real work to do.
fn message(index: usize, len: usize) -> Vec<u8> {
    const WORDS: [&str; 16] = [
        "the",
        "statement",
        "account",
        "march",
        "please",
        "find",
        "attached",
        "invoice",
        "regards",
        "meeting",
        "tomorrow",
        "project",
        "update",
        "thanks",
        "order",
        "delivery",
    ];
    let mut state = 0x9E37_79B9_7F4A_7C15_u64 ^ index as u64;
    let mut out = format!(
        "From: sender{index}@example.com\r\nTo: me@example.com\r\nSubject: Message {index}\r\n\r\n"
    )
    .into_bytes();
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(WORDS[(state % 16) as usize].as_bytes());
        out.push(if state.is_multiple_of(11) { b'\n' } else { b' ' });
    }
    out
}

struct Run {
    level: CpuUse,
    wall: Duration,
    cpu: Duration,
    megabytes: f64,
    opens: Vec<Duration>,
}

fn run(level: CpuUse, objects: usize) -> Run {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("snail-e26-{}-{nonce}", std::process::id()));
    let paths = Paths {
        config: root.join("config"),
        cache: root.join("cache"),
        log: root.join("log"),
    };
    let store = Store::open(&paths).unwrap();
    // Pre-E20 objects: plain bytes at their hash, as the old cache wrote them.
    let mut hashes = Vec::with_capacity(objects);
    let mut bytes = 0u64;
    for index in 0..objects {
        let raw = message(index, 40 * 1024);
        bytes += raw.len() as u64;
        let hash = snail_core::cache::hash_bytes(&raw);
        let path = store.cache().path(&hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &raw).unwrap();
        hashes.push(hash);
    }

    let cpu_before = process_cpu();
    let started = Instant::now();
    let mut opens = Vec::new();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            activity::lower_thread_priority();
            let workers = level.workers();
            loop {
                let cpu = activity::thread_cpu_time();
                let progress = store
                    .migrate_objects_step_with(64 * workers, workers, &|| false)
                    .unwrap();
                if progress.complete {
                    break;
                }
                if let Some(share) = level.share() {
                    std::thread::sleep(activity::duty_cycle_rest(
                        activity::thread_cpu_time().saturating_sub(cpu),
                        share,
                    ));
                }
            }
        });
        // Meanwhile, open a message every 50 ms, as reading mail would.
        let mut index = 0;
        while !worker.is_finished() {
            let hash = &hashes[(index * 7919) % hashes.len()];
            let opened = Instant::now();
            assert!(store.cache().get(hash).unwrap().is_some());
            opens.push(opened.elapsed());
            index += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let run = Run {
        level,
        wall: started.elapsed(),
        cpu: process_cpu().saturating_sub(cpu_before),
        megabytes: bytes as f64 / 1_000_000.0,
        opens,
    };
    drop(store);
    let _ = std::fs::remove_dir_all(root);
    run
}

fn percentile(values: &mut [Duration], at: f64) -> Duration {
    if values.is_empty() {
        return Duration::ZERO;
    }
    values.sort();
    values[((values.len() - 1) as f64 * at) as usize]
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn cpu_use_levels_hold_their_targets() {
    let objects = std::env::var("SNAIL_E26_OBJECTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4_000);
    println!(
        "E26.6: {objects} messages of ~40 KB, {} cores",
        std::thread::available_parallelism().map_or(1, usize::from)
    );
    println!("level     workers  wall      CPU share  MB/s    open p50   open p95");
    let mut low_share = None;
    for level in CpuUse::ALL {
        let mut run = run(level, objects);
        let share = run.cpu.as_secs_f64() / run.wall.as_secs_f64();
        let p50 = percentile(&mut run.opens, 0.5);
        let p95 = percentile(&mut run.opens, 0.95);
        println!(
            "{:<9} {:<8} {:>6.1} s  {:>6.0}%    {:>6.1}  {:>6.2} ms  {:>6.2} ms",
            run.level.label(),
            level.workers(),
            run.wall.as_secs_f64(),
            share * 100.0,
            run.megabytes / run.wall.as_secs_f64(),
            p50.as_secs_f64() * 1000.0,
            p95.as_secs_f64() * 1000.0,
        );
        if level == CpuUse::Low {
            low_share = Some(share);
        }
    }
    // Low holds about a quarter of one core (the opener and file I/O add a little).
    let low = low_share.unwrap();
    assert!(low < 0.40, "Low used {:.0}% of a core", low * 100.0);
}
