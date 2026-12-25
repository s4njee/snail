//! Backlog S9.3: the first sync of a large IMAP folder.
//!
//! Fills a fresh user's Inbox on the Dovecot test server, then syncs it the way the app does:
//! pass after pass, each starting as soon as the last says there is more.
//!
//! ```sh
//! scripts/imap-test/run.sh
//! cargo test --release -p snail-services --test s9_first_sync -- --ignored --nocapture
//! scripts/imap-test/run.sh stop
//! ```
//!
//! `SNAIL_S9_MESSAGES` sets the folder's size (default 100,000) and `SNAIL_IMAP_TEST_ADDR` the
//! server. `SNAIL_S9_USER` names the user to create, or to sync again if it already has mail, so
//! another mail app can be timed against the same folder (any user, password `test`).
//!
//! The messages are one every 26 minutes, so 100,000 of them go back five years and the default
//! 30 days hold about 1,660.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use snail_core::paths::Paths;
use snail_core::store::{OfflineHistory, Store};
use snail_services::icloud_mail::ICloudMail;
use snail_services::imap::session::{ImapConfig, Security};
use snail_services::smtp::{SmtpConfig, SmtpSecurity};
use snail_services::sync::SyncOptions;

const SPACING_SECS: i64 = 26 * 60;
/// A screenful of the message list.
const SCREENFUL: i64 = 20;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn server() -> (String, u16) {
    let addr =
        std::env::var("SNAIL_IMAP_TEST_ADDR").unwrap_or_else(|_| "127.0.0.1:14143".to_string());
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    (host.to_string(), port.parse().expect("port"))
}

fn words(seed: u64, count: usize) -> String {
    const VOCABULARY: [&str; 32] = [
        "the", "meeting", "invoice", "attached", "please", "review", "schedule", "project",
        "update", "thanks", "regards", "tomorrow", "budget", "draft", "team", "customer", "order",
        "shipping", "account", "receipt", "travel", "hotel", "agenda", "minutes", "deadline",
        "proposal", "contract", "report", "numbers", "weekend", "photos", "delivery",
    ];
    let mut state = seed | 1;
    let mut out = String::with_capacity(count * 8);
    for index in 0..count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push_str(VOCABULARY[(state % 32) as usize]);
        out.push_str(if index % 12 == 11 { "\r\n" } else { " " });
    }
    out
}

/// Three plain messages of 1 to 4 KB for every HTML newsletter of about 14 KB.
fn message(index: usize, date: i64) -> Vec<u8> {
    let seed = (index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let headers = format!(
        "From: Sender {sender} <sender{sender}@example.com>\r\nTo: me@example.com\r\n\
         Subject: {} {index}\r\nMessage-ID: <{index}@s9.example>\r\nDate: {}\r\n\
         MIME-Version: 1.0\r\n",
        words(seed, 4).trim(),
        chrono::DateTime::from_timestamp(date, 0)
            .unwrap()
            .to_rfc2822(),
        sender = index % 900,
    );
    if index % 4 == 0 {
        let rows: String = (0..24)
            .map(|row| {
                format!(
                    "<tr><td><a href=\"https://news.example.com/{index}/{row}\">{}</a></td></tr>\r\n",
                    words(seed + row, 60).trim()
                )
            })
            .collect();
        format!(
            "{headers}Content-Type: text/html; charset=utf-8\r\n\r\n\
             <html><body><table>\r\n{rows}</table></body></html>\r\n"
        )
    } else {
        format!(
            "{headers}Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            words(seed, 150 + index % 400)
        )
    }
    .into_bytes()
}

/// Just enough IMAP to fill a folder, oldest first. Snail's own session appends one message at a
/// time, which would make this the slowest part of the test.
struct Filler {
    reader: BufReader<TcpStream>,
}

impl Filler {
    fn login(user: &str) -> Self {
        let stream = TcpStream::connect(server())
            .expect("connect to the test server; is scripts/imap-test/run.sh running?");
        let mut filler = Self {
            reader: BufReader::new(stream),
        };
        filler.send(format!("a LOGIN {user} test\r\n").as_bytes());
        filler.wait_for("a");
        filler
    }

    fn send(&mut self, bytes: &[u8]) {
        self.reader.get_mut().write_all(bytes).unwrap();
    }

    /// Read to a tag's answer, returning the untagged lines before it.
    fn wait_for(&mut self, tag: &str) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            assert!(
                self.reader.read_line(&mut line).unwrap() > 0,
                "disconnected"
            );
            if let Some(rest) = line
                .strip_prefix(tag)
                .and_then(|rest| rest.strip_prefix(' '))
            {
                assert!(rest.starts_with("OK"), "{line}");
                return lines;
            }
            lines.push(line);
        }
    }

    fn inbox_size(&mut self) -> usize {
        self.send(b"s STATUS INBOX (MESSAGES)\r\n");
        self.wait_for("s")
            .iter()
            .find_map(|line| {
                line.split_once("MESSAGES ")?
                    .1
                    .trim_end_matches([')', '\r', '\n'])
                    .parse()
                    .ok()
            })
            .expect("STATUS answers with a count")
    }

    fn fill(&mut self, total: usize) {
        let newest = now() - 60;
        for batch in (0..total).collect::<Vec<_>>().chunks(1_000) {
            // One APPEND for the whole batch (MULTIAPPEND): the server rewrites its index of the
            // folder for each command, which alone would take longer than the sync.
            let mut command = b"m APPEND INBOX".to_vec();
            for &index in batch {
                let date = newest - (total - 1 - index) as i64 * SPACING_SECS;
                let raw = message(index, date);
                let received = chrono::DateTime::from_timestamp(date, 0)
                    .unwrap()
                    .format("%d-%b-%Y %H:%M:%S +0000");
                // LITERAL+: the server does not have to invite each message first.
                command.extend_from_slice(
                    format!(" (\\Seen) \"{received}\" {{{}+}}\r\n", raw.len()).as_bytes(),
                );
                command.extend_from_slice(&raw);
            }
            command.extend_from_slice(b"\r\n");
            self.send(&command);
            self.wait_for("m");
        }
    }
}

fn status_mb(field: &str) -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(field))?;
    Some(line.split_whitespace().nth(1)?.parse::<f64>().ok()? / 1024.0)
}

struct Outcome {
    screenful: Duration,
    first_pass: Duration,
    recent: Duration,
    complete: Duration,
    stored: i64,
}

fn first_sync(user: &str, history: OfflineHistory) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        Store::open(&Paths {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
            log: dir.path().join("log"),
        })
        .unwrap(),
    );
    let (host, port) = server();
    let account = store.insert_account("imap", user, None, 0).unwrap();
    let mail = ICloudMail::with_configs(
        store.clone(),
        account,
        user,
        ImapConfig {
            host,
            port,
            security: Security::Plain,
            username: user.to_string(),
            password: "test".into(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(60),
            disable_move: false,
        },
        SmtpConfig {
            host: "127.0.0.1".into(),
            port: 1,
            security: SmtpSecurity::Plain,
            username: user.to_string(),
            password: "test".into(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(10),
        },
    )
    .unwrap();
    let stored = || -> i64 {
        store
            .with_db(|conn| {
                Ok(conn.query_row("SELECT count(*) FROM message", [], |row| row.get(0))?)
            })
            .unwrap()
    };

    let options = SyncOptions::for_history(history);
    let started = Instant::now();
    let mut screenful = None;
    let mut first_pass = None;
    let mut recent = None;
    let mut milestone = (Instant::now(), 0);
    loop {
        let report = mail
            .sync(&options, &mut |_, _| {
                if screenful.is_none() && stored() >= SCREENFUL {
                    screenful = Some(started.elapsed());
                }
            })
            .unwrap_or_else(|error| panic!("sync failed: {error}"));
        first_pass.get_or_insert_with(|| started.elapsed());
        if !report.backfill_more {
            recent.get_or_insert_with(|| started.elapsed());
        }
        let count = stored();
        if count - milestone.1 >= 10_000 {
            println!(
                "  {count:>7} stored at {:>6.1} s, {:>5.0} messages/s since the last line",
                started.elapsed().as_secs_f64(),
                (count - milestone.1) as f64 / milestone.0.elapsed().as_secs_f64()
            );
            milestone = (Instant::now(), count);
        }
        if !report.backfill_more && !report.history_more {
            break;
        }
    }
    Outcome {
        screenful: screenful.expect("the inbox has a screenful"),
        first_pass: first_pass.unwrap(),
        recent: recent.unwrap(),
        complete: started.elapsed(),
        stored: stored(),
    }
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn first_sync_of_a_large_folder() {
    let total: usize = std::env::var("SNAIL_S9_MESSAGES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000);
    let user = std::env::var("SNAIL_S9_USER").unwrap_or_else(|_| format!("s9-{}", now()));
    let mut filler = Filler::login(&user);
    if filler.inbox_size() == 0 {
        let started = Instant::now();
        filler.fill(total);
        println!(
            "filled {user} with {total} messages in {:.1} s",
            started.elapsed().as_secs_f64()
        );
    }
    let total = filler.inbox_size() as i64;
    drop(filler);

    for (name, history) in [
        ("the default, 30 days", OfflineHistory::default()),
        ("all mail", OfflineHistory::All),
    ] {
        println!("{name}:");
        let outcome = first_sync(&user, history);
        println!(
            "  {} of {total} messages\n  \
             a screenful of mail  {:>8.2} s\n  \
             first pass           {:>8.2} s\n  \
             last 30 days         {:>8.2} s\n  \
             complete             {:>8.2} s\n  \
             peak memory so far   {:>8.0} MB",
            outcome.stored,
            outcome.screenful.as_secs_f64(),
            outcome.first_pass.as_secs_f64(),
            outcome.recent.as_secs_f64(),
            outcome.complete.as_secs_f64(),
            status_mb("VmHWM:").unwrap_or(f64::NAN)
        );
        if history.is_all() {
            assert_eq!(outcome.stored, total);
        }
    }
}
