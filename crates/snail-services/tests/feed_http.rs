//! How feeds are fetched, against a local server (backlog-rss R11.2, R11.4). The unit tests in
//! `src/feeds.rs` cover the plain cases; these are the ones where the server is slow, compressed,
//! hostile or wrong. Nothing here leaves this machine.

use std::io::{BufRead as _, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::GzEncoder;
use snail_core::paths::Paths;
use snail_core::store::{FeedRow, NewFeed, Store};
use snail_services::feeds::{Fetcher, MAX_BYTES, RefreshReport, refresh_one};

const NOW: i64 = 1_764_806_400;
const RSS: &str = r#"<rss version="2.0"><channel><title>Local</title><link>http://local.test/</link>
<item><guid>a</guid><title>A</title></item><item><guid>b</guid><title>B</title></item></channel></rss>"#;

type Answer = Box<dyn FnOnce(&mut TcpStream) + Send>;

struct Server {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// Each connection gets the next answer.
    fn new(answers: Vec<Answer>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = requests.clone();
        std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut request).unwrap_or(0) == 0 {
                        break;
                    }
                }
                log.lock().unwrap().push(request.to_lowercase());
                answer(&mut stream);
            }
        });
        Self { base, requests }
    }

    fn request(&self, index: usize) -> String {
        self.requests.lock().unwrap()[index].clone()
    }
}

fn status(line: &str, headers: &str) -> Answer {
    full(line, headers, b"")
}

fn ok(headers: &str, body: &[u8]) -> Answer {
    full("200 OK", headers, body)
}

fn full(line: &str, headers: &str, body: &[u8]) -> Answer {
    let mut bytes = format!(
        "HTTP/1.1 {line}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    Box::new(move |stream| {
        let _ = stream.write_all(&bytes);
    })
}

fn gzip(body: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(body).unwrap();
    encoder.finish().unwrap()
}

/// A store with one feed in it.
struct Reader {
    store: Store,
    fetcher: Fetcher,
    feed: i64,
    _folder: tempfile::TempDir,
}

impl Reader {
    fn new(url: String) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&Paths {
            config: folder.path().join("config"),
            cache: folder.path().join("cache"),
            log: folder.path().join("log"),
        })
        .unwrap();
        let (feed, _) = store
            .insert_feed(
                &NewFeed {
                    url,
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        Self {
            store,
            fetcher: Fetcher::new().unwrap(),
            feed,
            _folder: folder,
        }
    }

    fn refresh(&self, now: i64) -> RefreshReport {
        refresh_one(&self.store, &self.fetcher, self.feed, now).unwrap()
    }

    fn row(&self) -> FeedRow {
        self.store.feed(self.feed).unwrap().unwrap()
    }
}

#[test]
fn validators_survive_a_304_and_an_identical_body_is_not_new() {
    let server = Server::new(vec![
        ok("ETag: \"v1\"\r\n", RSS.as_bytes()),
        status("304 Not Modified", ""),
        status("304 Not Modified", ""),
        // A server that ignores validators and sends the same bytes again.
        ok("ETag: \"v2\"\r\n", RSS.as_bytes()),
        status("304 Not Modified", ""),
    ]);
    let reader = Reader::new(format!("{}/feed", server.base));
    assert_eq!(reader.refresh(NOW).new_items, 2);
    for later in 1..5 {
        let report = reader.refresh(NOW + later);
        assert_eq!((report.new_items, report.error), (0, None));
    }
    assert!(!server.request(0).contains("if-none-match"));
    for index in 1..4 {
        assert!(server.request(index).contains("if-none-match: \"v1\""));
    }
    assert!(server.request(4).contains("if-none-match: \"v2\""));
}

#[test]
fn a_feed_moves_only_when_every_hop_is_permanent() {
    for (hops, moves) in [
        (vec!["301 Moved Permanently"], true),
        (vec!["308 Permanent Redirect"], true),
        (
            vec!["301 Moved Permanently", "308 Permanent Redirect"],
            true,
        ),
        (vec!["302 Found"], false),
        (vec!["303 See Other"], false),
        (vec!["307 Temporary Redirect"], false),
        (vec!["301 Moved Permanently", "302 Found"], false),
        (vec!["302 Found", "301 Moved Permanently"], false),
    ] {
        let mut answers: Vec<Answer> = hops
            .iter()
            .enumerate()
            .map(|(hop, line)| status(line, &format!("Location: /hop{hop}\r\n")))
            .collect();
        answers.push(ok("", RSS.as_bytes()));
        let server = Server::new(answers);
        let old = format!("{}/feed", server.base);
        let reader = Reader::new(old.clone());
        let report = reader.refresh(NOW);
        assert_eq!(report.new_items, 2, "{hops:?}: {:?}", report.error);
        let expected = match moves {
            true => format!("{}/hop{}", server.base, hops.len() - 1),
            false => old,
        };
        assert_eq!(reader.row().url, expected, "{hops:?}");
    }
}

/// A hotel's sign-in page and a site's new home page both answer a permanent redirect with
/// something that is not a feed. Following it for good would lose the subscription.
#[test]
fn a_permanent_redirect_to_no_feed_does_not_move_it() {
    let server = Server::new(vec![
        status("301 Moved Permanently", "Location: /login\r\n"),
        ok(
            "Content-Type: text/html\r\n",
            b"<html><body>Sign in</body></html>",
        ),
        status("301 Moved Permanently", "Location: /gone\r\n"),
        status("404 Not Found", ""),
        ok("", RSS.as_bytes()),
    ]);
    let feed = format!("{}/feed", server.base);
    let reader = Reader::new(feed.clone());
    for later in 0..2 {
        assert!(reader.refresh(NOW + later).error.is_some());
        assert_eq!(reader.row().url, feed);
    }
    assert_eq!(reader.refresh(NOW + 2).new_items, 2);
}

#[test]
fn endless_and_impossible_redirects_are_errors() {
    let circle = (0..10)
        .map(|_| status("302 Found", "Location: /feed\r\n"))
        .collect();
    let server = Server::new(circle);
    let reader = Reader::new(format!("{}/feed", server.base));
    let error = reader.refresh(NOW).error.unwrap();
    assert!(error.contains("too many times"), "{error}");
    assert_eq!(server.requests.lock().unwrap().len(), 6);

    for location in [
        "",
        "Location: file:///etc/passwd\r\n",
        "Location: http://\r\n",
    ] {
        let server = Server::new(vec![status("301 Moved Permanently", location)]);
        let reader = Reader::new(format!("{}/feed", server.base));
        assert!(reader.refresh(NOW).error.is_some(), "{location}");
        assert_eq!(reader.row().url, format!("{}/feed", server.base));
    }
}

#[test]
fn a_feed_that_is_gone_is_never_asked_for_again() {
    let server = Server::new(vec![status("410 Gone", "")]);
    let reader = Reader::new(format!("{}/feed", server.base));
    assert!(reader.refresh(NOW).error.is_some());
    assert!(reader.row().dead);
    let due = reader
        .store
        .due_feeds(NOW + 365 * 86_400, false, 10)
        .unwrap();
    assert!(due.is_empty());
}

#[test]
fn retry_after_is_obeyed_within_reason() {
    let http_date = (chrono::Utc::now() + chrono::Duration::hours(3))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let day = 86_400;
    for (line, value, least, most) in [
        ("429 Too Many Requests", "7200", 7_200, 7_200),
        ("503 Service Unavailable", "7200", 7_200, 7_200),
        (
            "429 Too Many Requests",
            &http_date,
            3 * 3_600 - 60,
            3 * 3_600,
        ),
        // Absurd or unreadable: a day at most, and never at once.
        ("429 Too Many Requests", "99999999999", day, day),
        ("429 Too Many Requests", "-5", 60, day),
        ("429 Too Many Requests", "soon", 60, day),
    ] {
        let server = Server::new(vec![status(line, &format!("Retry-After: {value}\r\n"))]);
        let reader = Reader::new(format!("{}/feed", server.base));
        reader.refresh(NOW);
        let wait = reader.row().next_fetch_at - NOW;
        assert!((least..=most).contains(&wait), "{line} {value}: {wait}");
        assert!(!reader.row().dead);
    }
}

#[test]
fn compressed_feeds_are_asked_for_and_read() {
    let server = Server::new(vec![ok(
        "Content-Encoding: gzip\r\n",
        &gzip(RSS.as_bytes()),
    )]);
    let reader = Reader::new(format!("{}/feed", server.base));
    assert_eq!(reader.refresh(NOW).new_items, 2);
    let request = server.request(0);
    let accepts = request
        .lines()
        .find(|line| line.starts_with("accept-encoding:"))
        .unwrap();
    assert!(accepts.contains("gzip"), "{accepts}");
}

#[test]
fn damaged_downloads_are_errors_and_change_nothing() {
    let zipped = gzip(RSS.as_bytes());
    let half = zipped[..zipped.len() / 2].to_vec();
    let server = Server::new(vec![
        ok("Content-Encoding: gzip\r\n", &half),
        ok("Content-Encoding: gzip\r\n", b"not gzip at all"),
        // The connection drops part-way through.
        Box::new(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9999\r\n\r\n<rss>");
        }),
        ok("ETag: \"ok\"\r\n", RSS.as_bytes()),
    ]);
    let reader = Reader::new(format!("{}/feed", server.base));
    for later in 0..3 {
        let report = reader.refresh(NOW + later);
        assert!(report.error.is_some(), "attempt {later}");
        assert_eq!(report.new_items, 0);
    }
    assert_eq!(reader.refresh(NOW + 3).new_items, 2);
    assert!(!server.request(3).contains("if-none-match"));
}

/// The cap must stop the download, not judge it afterwards: this server sends for as long as
/// anyone listens, and says how much was taken.
#[test]
fn the_size_cap_stops_an_endless_download() {
    let taken = Arc::new(AtomicU64::new(0));
    let count = taken.clone();
    let server = Server::new(vec![Box::new(move |stream| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        let chunk = [b' '; 64 * 1024];
        while count.load(Ordering::SeqCst) < 40 * MAX_BYTES {
            let sent = stream
                .write_all(b"10000\r\n")
                .and_then(|()| stream.write_all(&chunk))
                .and_then(|()| stream.write_all(b"\r\n"));
            if sent.is_err() {
                return;
            }
            count.fetch_add(chunk.len() as u64, Ordering::SeqCst);
        }
    })]);
    let reader = Reader::new(format!("{}/feed", server.base));
    let error = reader.refresh(NOW).error.unwrap();
    assert!(error.contains("larger than 10 MB"), "{error}");
    // What was sent beyond the cap was in socket buffers when Snail hung up.
    let taken = taken.load(Ordering::SeqCst);
    assert!(taken < 3 * MAX_BYTES, "{taken} bytes were sent");
}

/// 100 KB that unpacks to 100 MB: the cap counts what comes out.
#[test]
fn the_size_cap_holds_for_a_decompression_bomb() {
    let bomb = gzip(&vec![b' '; 100 * 1024 * 1024]);
    assert!((bomb.len() as u64) < MAX_BYTES / 50);
    let server = Server::new(vec![ok("Content-Encoding: gzip\r\n", &bomb)]);
    let reader = Reader::new(format!("{}/feed", server.base));
    let error = reader.refresh(NOW).error.unwrap();
    assert!(error.contains("larger than 10 MB"), "{error}");
}

#[test]
fn a_feed_exactly_at_the_cap_is_read() {
    let mut feed = RSS.as_bytes().to_vec();
    feed.resize(MAX_BYTES as usize, b'\n');
    let server = Server::new(vec![ok("", &feed)]);
    let reader = Reader::new(format!("{}/feed", server.base));
    assert_eq!(reader.refresh(NOW).new_items, 2);
}
