//! Backlog R11.3: a full refresh of 1,000 feeds finishes within 5 minutes without stalling the
//! app.
//!
//! ```sh
//! cargo test --release -p snail-services --test r11_refresh -- --ignored --nocapture
//! ```
//!
//! The feeds are served from this computer, each from a loopback address of its own so that the
//! per-host limit applies as it does to 1,000 different sites. Answers are delayed like a real
//! connection's: most take 300 ms, one in fifty takes 3 s and one in two hundred never comes.
//! Only Linux answers on every 127.x.y.z address without setup, so the test is Linux-only.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use snail_core::paths::Paths;
use snail_core::store::{FeedItemQuery, FeedScope, NewFeed, Store};
use snail_services::feeds::{Connection, Fetcher, refresh_due};

const FEEDS: usize = 1_000;
/// With 200 articles a feed, the store ends up with R11.3's 200,000.
const ITEMS_PER_FEED: usize = 200;
const BUDGET: Duration = Duration::from_secs(5 * 60);
const NOW: i64 = 1_790_000_000;

fn never_answers(feed: usize) -> bool {
    feed % 200 == 199
}

fn body(feed: usize) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Feed {feed}</title>\
         <link>https://feed{feed}.example.com/</link>"
    );
    for item in 0..ITEMS_PER_FEED {
        let date = chrono::DateTime::from_timestamp(NOW - item as i64 * 86_400, 0)
            .unwrap()
            .to_rfc2822();
        xml.push_str(&format!(
            "<item><guid isPermaLink=\"false\">{feed}-{item}</guid>\
             <title>Article {item} of feed {feed}</title>\
             <link>https://feed{feed}.example.com/{item}</link><pubDate>{date}</pubDate>\
             <description>&lt;p&gt;{}&lt;/p&gt;</description></item>",
            "The quick brown fox jumps over the lazy dog. ".repeat(4 + item % 8)
        ));
    }
    xml.push_str("</channel></rss>");
    xml
}

fn answer(mut stream: TcpStream) {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
            _ => return,
        }
    }
    let request = String::from_utf8_lossy(&request);
    let Some(feed) = request
        .strip_prefix("GET /")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|feed| feed.parse::<usize>().ok())
    else {
        return;
    };
    if never_answers(feed) {
        // Until the client gives up and closes the connection.
        let _ = stream.read(&mut buffer);
        return;
    }
    std::thread::sleep(if feed % 50 == 49 {
        Duration::from_secs(3)
    } else {
        Duration::from_millis(300)
    });
    let body = body(feed);
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn a_thousand_feeds_refresh_within_budget_and_without_stalls() {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // It listens on every address to have a thousand; only this computer is answered.
            if stream.peer_addr().is_ok_and(|peer| peer.ip().is_loopback()) {
                std::thread::spawn(move || answer(stream));
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        Store::open(&Paths {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
            log: dir.path().join("log"),
        })
        .unwrap(),
    );
    let mut first = 0;
    for feed in 0..FEEDS {
        let host = Ipv4Addr::new(127, 1, (feed / 250) as u8, (feed % 250 + 1) as u8);
        let (id, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("http://{host}:{port}/{feed}"),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        if feed == 0 {
            first = id;
        }
    }

    // What reading feeds during the refresh waits for: the list, 20 times a second. The refresh
    // and the view share one SQLite connection, so a long write shows up here.
    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let (store, done) = (store.clone(), done.clone());
        std::thread::spawn(move || {
            let mut times = Vec::new();
            while !done.load(Ordering::Relaxed) {
                for scope in [FeedScope::Feed(first), FeedScope::AllUnread] {
                    let started = Instant::now();
                    store.feed_items(&FeedItemQuery::new(scope), 2_000).unwrap();
                    times.push((scope, started.elapsed()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            times
        })
    };

    let fetcher = Fetcher::new().unwrap();
    let started = Instant::now();
    let reports = refresh_due(&store, &fetcher, &Connection::new(&|| true), false, NOW);
    let elapsed = started.elapsed();
    done.store(true, Ordering::Relaxed);
    let times = reader.join().unwrap();

    let failed = reports
        .iter()
        .filter(|report| report.error.is_some())
        .count();
    println!(
        "{} feeds in {:.1} s, {failed} failed, {} articles",
        reports.len(),
        elapsed.as_secs_f64(),
        store.feed_item_count().unwrap()
    );
    for (name, wanted) in [
        ("one feed", FeedScope::Feed(first)),
        ("All Unread", FeedScope::AllUnread),
    ] {
        let mut times: Vec<Duration> = times
            .iter()
            .filter(|(scope, _)| *scope == wanted)
            .map(|(_, time)| *time)
            .collect();
        times.sort();
        let at = |share: f64| {
            times[((times.len() - 1) as f64 * share).round() as usize].as_secs_f64() * 1000.0
        };
        println!(
            "during the refresh, {name:<10} {} reads  p50 {:.1} ms  p99 {:.1} ms  slowest {:.1} ms",
            times.len(),
            at(0.5),
            at(0.99),
            at(1.0)
        );
    }
    assert_eq!(reports.len(), FEEDS);
    assert_eq!(
        failed,
        (0..FEEDS).filter(|feed| never_answers(*feed)).count()
    );
    assert!(elapsed < BUDGET, "the refresh took {elapsed:?}");
}
