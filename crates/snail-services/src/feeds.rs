//! Fetching feeds (backlog-rss R2.1, R2.3, R2.7, R3).
//!
//! Polite by construction: conditional GET with the stored validators, compressed transfer, a
//! per-host and overall concurrency limit, a 30-second timeout and a 10 MB cap enforced while
//! reading. No cookies are kept and no `Referer` is sent. Redirects are followed by hand, so a
//! permanent move (301/308) can update the stored address while a temporary one (302/307) does
//! not.

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use sha2::Digest as _;

use snail_core::feeds::schedule::{self, Outcome};
use snail_core::feeds::{self, discover, opml};
use snail_core::store::{DueFeed, FetchRecord, NewFeed, NewFeedItem, Store};

/// The most bytes read from any one response.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Redirect hops followed before giving up.
const MAX_REDIRECTS: usize = 5;
/// Concurrent requests to one host, and overall.
pub const PER_HOST: usize = 2;
pub const OVERALL: usize = 8;
/// The `meta` key set once the default feeds have been offered (R2.7).
const DEFAULTS_APPLIED: &str = "feeds.defaults_applied";

/// An honest User-Agent: what is asking, and that it is a feed reader.
pub fn user_agent() -> String {
    format!("Snail/{} (desktop feed reader)", env!("CARGO_PKG_VERSION"))
}

/// One HTTP exchange, after redirects.
#[derive(Clone, Debug, Default)]
pub struct Response {
    /// The address that answered.
    pub final_url: String,
    /// Set when every hop to `final_url` was permanent: the feed's new address.
    pub moved_to: Option<String>,
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub retry_after: Option<i64>,
}

/// The shared HTTP client for feeds.
#[derive(Clone)]
pub struct Fetcher {
    client: reqwest::blocking::Client,
}

impl Fetcher {
    pub fn new() -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(user_agent())
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .gzip(true)
            .brotli(true)
            .deflate(true)
            .build()?;
        Ok(Self { client })
    }

    /// GET `url`, conditionally when validators are given, following redirects by hand.
    pub fn get(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        accept: &str,
    ) -> Result<Response> {
        let mut current = url.to_string();
        let mut all_permanent = true;
        for _ in 0..=MAX_REDIRECTS {
            let mut request = self
                .client
                .get(&current)
                .header(reqwest::header::ACCEPT, accept);
            if let Some(etag) = etag {
                request = request.header(reqwest::header::IF_NONE_MATCH, etag);
            }
            if let Some(modified) = last_modified {
                request = request.header(reqwest::header::IF_MODIFIED_SINCE, modified);
            }
            let response = request.send().map_err(describe_transport)?;
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| anyhow!("The site redirected without saying where"))?;
                let next = response
                    .url()
                    .join(location)
                    .map_err(|_| anyhow!("The site redirected to an invalid address"))?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(anyhow!("The site redirected to a non-web address"));
                }
                all_permanent &= matches!(status, 301 | 308);
                current = next.to_string();
                continue;
            }
            let header = |name: reqwest::header::HeaderName| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            };
            let etag = header(reqwest::header::ETAG);
            let last_modified = header(reqwest::header::LAST_MODIFIED);
            let content_type = header(reqwest::header::CONTENT_TYPE);
            let retry_after =
                header(reqwest::header::RETRY_AFTER).and_then(|v| parse_retry_after(&v));
            if response
                .content_length()
                .is_some_and(|length| length > MAX_BYTES)
            {
                return Err(anyhow!("The feed is larger than 10 MB"));
            }
            let mut body = Vec::new();
            if (200..300).contains(&status) {
                response
                    .take(MAX_BYTES + 1)
                    .read_to_end(&mut body)
                    .map_err(|error| anyhow!("The download was interrupted: {error}"))?;
                if body.len() as u64 > MAX_BYTES {
                    return Err(anyhow!("The feed is larger than 10 MB"));
                }
            }
            return Ok(Response {
                moved_to: (all_permanent && current != url).then(|| current.clone()),
                final_url: current,
                status,
                body,
                content_type,
                etag,
                last_modified,
                retry_after,
            });
        }
        Err(anyhow!("The site redirected too many times"))
    }
}

const FEED_ACCEPT: &str = "application/rss+xml, application/atom+xml, application/feed+json, \
    application/xml;q=0.9, text/xml;q=0.9, application/json;q=0.8, */*;q=0.5";
const PAGE_ACCEPT: &str = "text/html, application/xhtml+xml, application/rss+xml, \
    application/atom+xml, */*;q=0.5";

fn describe_transport(error: reqwest::Error) -> anyhow::Error {
    if error.is_timeout() {
        anyhow!("The site took too long to answer")
    } else if error.is_connect() {
        anyhow!("Couldn't reach the site")
    } else {
        anyhow!("Couldn't download the feed: {error}")
    }
}

/// A plain-words reason for an HTTP status (R3.5).
pub fn describe_status(status: u16) -> String {
    match status {
        304 => "Not changed".into(),
        401 | 403 => format!("The site refused to share this feed ({status})"),
        404 => "The site says this feed doesn't exist (404)".into(),
        410 => "The site says this feed is gone".into(),
        429 => "The site asked Snail to slow down (429)".into(),
        500..=599 => format!("The site had a problem ({status})"),
        _ => format!("The site answered {status}"),
    }
}

/// `Retry-After` as seconds from now: either a number of seconds or an HTTP date.
fn parse_retry_after(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<i64>() {
        return Some(seconds.max(0));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value)
        .ok()?
        .timestamp();
    Some((at - chrono::Utc::now().timestamp()).max(0))
}

fn hash(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// How one feed's refresh went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshReport {
    pub feed_id: i64,
    pub new_items: usize,
    pub error: Option<String>,
}

/// Fetch one feed, store what is new and schedule the next fetch.
pub fn refresh_feed(store: &Store, fetcher: &Fetcher, due: &DueFeed, now: i64) -> RefreshReport {
    let response = fetcher.get(
        &due.url,
        due.etag.as_deref(),
        due.last_modified.as_deref(),
        FEED_ACCEPT,
    );
    let mut record = FetchRecord {
        now,
        ..Default::default()
    };
    let mut new_items = 0;
    let outcome = match response {
        Err(error) => {
            record.error = Some(error.to_string());
            Outcome::Failed
        }
        Ok(response) => {
            record.http_status = Some(response.status as i64);
            record.moved_to = response.moved_to.clone();
            match response.status {
                304 => Outcome::NotModified,
                410 => {
                    record.error = Some(describe_status(410));
                    Outcome::Gone
                }
                429 | 503 => {
                    record.error = Some(describe_status(response.status));
                    Outcome::Throttled {
                        retry_after: response.retry_after,
                    }
                }
                200..=299 => {
                    let body_hash = hash(&response.body);
                    if due.body_hash.as_deref() == Some(body_hash.as_str()) {
                        // Some servers ignore validators; an identical body is still "not modified".
                        record.etag = response.etag;
                        record.last_modified = response.last_modified;
                        Outcome::NotModified
                    } else {
                        match feeds::parse(&response.body, &response.final_url, now) {
                            Err(error) => {
                                record.error = Some(format!(
                                    "The address doesn't serve a feed any more ({error})"
                                ));
                                Outcome::Failed
                            }
                            Ok(parsed) => {
                                let items: Vec<NewFeedItem> = parsed
                                    .items
                                    .iter()
                                    .map(|item| to_new_item(item, &response.final_url))
                                    .collect();
                                match store.apply_feed_items(due.id, &items, now) {
                                    Ok(applied) => {
                                        new_items = applied.new_items;
                                        record.etag = response.etag;
                                        record.last_modified = response.last_modified;
                                        record.body_hash = Some(body_hash);
                                        record.hints = Some(parsed.hints.clone());
                                        record.title = parsed.title.clone();
                                        record.site_url = parsed.site_url.clone();
                                        record.description = parsed.description.clone();
                                        record.icon_url = parsed.icon_url.clone();
                                        record.had_new_items = new_items > 0;
                                        Outcome::Fetched { new_items }
                                    }
                                    Err(error) => {
                                        record.error =
                                            Some(format!("Couldn't save the feed: {error}"));
                                        Outcome::Failed
                                    }
                                }
                            }
                        }
                    }
                }
                status => {
                    record.error = Some(describe_status(status));
                    Outcome::Failed
                }
            }
        }
    };
    let hints = record.hints.clone().unwrap_or_else(|| due.hints.clone());
    record.state = schedule::after_fetch(due.state, outcome, &hints, due.refresh_minutes, now);
    if let Err(error) = store.record_feed_fetch(due.id, &record) {
        log::warn!(
            "feeds: could not record the fetch of feed {}: {error}",
            due.id
        );
    }
    RefreshReport {
        feed_id: due.id,
        new_items,
        error: record.error,
    }
}

fn to_new_item(item: &feeds::ParsedItem, feed_url: &str) -> NewFeedItem {
    let base = item.link.as_deref().unwrap_or(feed_url);
    let body = item
        .body_html()
        .map(|html| feeds::content::prepare_article_html(html, Some(base)));
    let thumbnail_url = item.thumbnail_url.clone().or_else(|| {
        body.as_deref()
            .and_then(|html| feeds::content::first_image(html, Some(base)))
    });
    NewFeedItem {
        key: item.key.clone(),
        title: item.title.clone(),
        author: item.author.clone(),
        link: item.link.clone(),
        published: item.published,
        updated: item.updated,
        thumbnail_url,
        body_html: body,
        enclosures: item.enclosures.clone(),
    }
}

/// Fetch every due feed: at most [`PER_HOST`] at a time to one host and [`OVERALL`] in all.
/// Blocks until done; run it on a background thread.
pub fn refresh_due(store: &Arc<Store>, fetcher: &Fetcher, now: i64) -> Vec<RefreshReport> {
    let due = match store.due_feeds(now, 5_000) {
        Ok(due) => due,
        Err(error) => {
            log::warn!("feeds: could not list due feeds: {error}");
            return Vec::new();
        }
    };
    refresh_all(store, fetcher, due, now)
}

/// Fetch the given feeds under the same limits as [`refresh_due`].
pub fn refresh_all(
    store: &Arc<Store>,
    fetcher: &Fetcher,
    feeds: Vec<DueFeed>,
    now: i64,
) -> Vec<RefreshReport> {
    if feeds.is_empty() {
        return Vec::new();
    }
    let queue = Arc::new(Mutex::new(VecDeque::from(feeds)));
    let hosts: Arc<(Mutex<HashMap<String, usize>>, Condvar)> = Arc::default();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let workers = OVERALL.min(queue.lock().map(|queue| queue.len()).unwrap_or(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = queue.clone();
            let hosts = hosts.clone();
            let reports = reports.clone();
            scope.spawn(move || {
                loop {
                    // Take the first queued feed whose host has a free slot; wait if none does.
                    let job = {
                        let (lock, ready) = &*hosts;
                        let mut busy = lock.lock().unwrap_or_else(|p| p.into_inner());
                        loop {
                            let mut queue = queue.lock().unwrap_or_else(|p| p.into_inner());
                            if queue.is_empty() {
                                break None;
                            }
                            let position = queue.iter().position(|feed| {
                                busy.get(&host_key(&feed.url)).copied().unwrap_or(0) < PER_HOST
                            });
                            if let Some(position) = position {
                                let feed = queue.remove(position).expect("position is in range");
                                *busy.entry(host_key(&feed.url)).or_default() += 1;
                                break Some(feed);
                            }
                            drop(queue);
                            busy = ready.wait(busy).unwrap_or_else(|p| p.into_inner());
                        }
                    };
                    let Some(feed) = job else { break };
                    let report = refresh_feed(store, fetcher, &feed, now);
                    let (lock, ready) = &*hosts;
                    if let Some(count) = lock
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_mut(&host_key(&feed.url))
                    {
                        *count = count.saturating_sub(1);
                    }
                    ready.notify_all();
                    reports
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(report);
                }
            });
        }
    });
    Arc::try_unwrap(reports)
        .map(|reports| reports.into_inner().unwrap_or_default())
        .unwrap_or_default()
}

fn host_key(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
        .unwrap_or_default()
}

/// A feed found for what the user typed (R2.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub url: String,
    pub title: Option<String>,
}

/// Find the feeds behind an address: the address itself if it is a feed, a well-known site's
/// feed, the page's advertised feeds, then common paths. Several results mean "let the user pick".
pub fn discover(fetcher: &Fetcher, input: &str, now: i64) -> Result<Vec<Candidate>> {
    let url = discover::normalize_input(input)
        .ok_or_else(|| anyhow!("That doesn't look like a web address"))?;
    if let Some(feed) = discover::site_feed(&url)
        && let Some(candidate) = probe(fetcher, &feed, now)
    {
        return Ok(vec![candidate]);
    }
    let page = fetcher.get(&url, None, None, PAGE_ACCEPT)?;
    if !(200..300).contains(&page.status) {
        return Err(anyhow!(describe_status(page.status)));
    }
    if discover::looks_like_feed(&page.body) {
        let parsed = feeds::parse(&page.body, &page.final_url, now)
            .map_err(|error| anyhow!("That address has a feed Snail can't read ({error})"))?;
        return Ok(vec![Candidate {
            url: page.final_url,
            title: parsed.title,
        }]);
    }
    let html = String::from_utf8_lossy(&page.body);
    let links = discover::feed_links(&html, &page.final_url);
    if !links.is_empty() {
        return Ok(links
            .into_iter()
            .map(|link| Candidate {
                url: link.url,
                title: link.title,
            })
            .collect());
    }
    for path in discover::candidate_paths(&page.final_url) {
        if let Some(candidate) = probe(fetcher, &path, now) {
            return Ok(vec![candidate]);
        }
    }
    Err(anyhow!("Snail couldn't find a feed on that page"))
}

/// The feed at `url`, if there is one.
fn probe(fetcher: &Fetcher, url: &str, now: i64) -> Option<Candidate> {
    let response = fetcher.get(url, None, None, FEED_ACCEPT).ok()?;
    if !(200..300).contains(&response.status) || !discover::looks_like_feed(&response.body) {
        return None;
    }
    let parsed = feeds::parse(&response.body, &response.final_url, now).ok()?;
    Some(Candidate {
        url: response.final_url,
        title: parsed.title,
    })
}

/// Subscribe the first time Feeds opens (R2.7): every feed in the bundled list that the user has
/// not removed, in its folder. Runs once per store; returns how many were added.
pub fn apply_defaults(store: &Store, defaults_opml: &[u8], now: i64) -> Result<usize> {
    if store.meta(DEFAULTS_APPLIED)?.is_some() {
        return Ok(0);
    }
    // Someone who already subscribed (an OPML import before Feeds first opened) keeps their list.
    if !store.feeds()?.is_empty() {
        store.set_meta(DEFAULTS_APPLIED, &now.to_string())?;
        return Ok(0);
    }
    let removed = store.feed_tombstones()?;
    let mut added = 0;
    for feed in opml::parse(defaults_opml)? {
        if removed.contains(&feed.xml_url) {
            continue;
        }
        let (_, created) = store.insert_feed(
            &NewFeed {
                url: feed.xml_url,
                title: feed.title,
                site_url: feed.html_url,
                folder: feed.folder,
                is_default: true,
            },
            now,
        )?;
        added += created as usize;
    }
    store.set_meta(DEFAULTS_APPLIED, &now.to_string())?;
    Ok(added)
}

/// Whether the defaults have been offered yet.
pub fn defaults_applied(store: &Store) -> bool {
    store.meta(DEFAULTS_APPLIED).ok().flatten().is_some()
}

/// What an OPML import did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub added: usize,
    pub already_subscribed: usize,
    /// Entries whose address was not a web address.
    pub skipped: Vec<String>,
}

/// Import an OPML file (R2.3). Feeds are fetched by the refresh loop afterwards, like any new
/// subscription, so an import of hundreds returns at once.
pub fn import_opml(store: &Store, bytes: &[u8], now: i64) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    let entries = opml::parse(bytes)?;
    // An import before Feeds is first opened replaces the defaults (R2.7).
    if !defaults_applied(store) {
        store.set_meta(DEFAULTS_APPLIED, &now.to_string())?;
    }
    for entry in entries {
        let Some(url) = discover::normalize_input(&entry.xml_url) else {
            report.skipped.push(entry.title.unwrap_or(entry.xml_url));
            continue;
        };
        let (_, created) = store.insert_feed(
            &NewFeed {
                url,
                title: entry.title,
                site_url: entry.html_url,
                folder: entry.folder,
                is_default: false,
            },
            now,
        )?;
        if created {
            report.added += 1;
        } else {
            report.already_subscribed += 1;
        }
    }
    Ok(report)
}

/// Every subscription as OPML, optionally one folder only (R2.3).
pub fn export_opml(store: &Store, folder_id: Option<i64>) -> Result<String> {
    let folders = store.feed_folders()?;
    let name_of = |id: Option<i64>| {
        id.and_then(|id| folders.iter().find(|folder| folder.id == id))
            .map(|folder| folder.name.clone())
    };
    let entries: Vec<opml::OpmlFeed> = store
        .feeds()?
        .into_iter()
        .filter(|feed| folder_id.is_none() || feed.folder_id == folder_id)
        .map(|feed| opml::OpmlFeed {
            title: Some(feed.title),
            xml_url: feed.url,
            html_url: feed.site_url,
            folder: name_of(feed.folder_id),
        })
        .collect();
    Ok(opml::write("Snail feeds", &entries))
}

/// Fetch an image for an article, from the cache when it has been seen. Feeds load images by
/// default (product decision 2), but still with no cookies and no referrer.
pub fn fetch_image(store: &Store, fetcher: &Fetcher, url: &str) -> Option<Vec<u8>> {
    if let Ok(Some(cached)) = store.cache().get_alias(url) {
        return Some(cached);
    }
    let response = fetcher
        .get(
            url,
            None,
            None,
            "image/webp,image/png,image/jpeg,image/gif,image/*;q=0.8,*/*;q=0.5",
        )
        .ok()?;
    if !(200..300).contains(&response.status) || response.body.is_empty() {
        return None;
    }
    let _ = store.cache().put_alias(url, &response.body);
    Some(response.body)
}

/// A brand-new feed's first fetch, so it shows items straight away.
pub fn refresh_one(
    store: &Store,
    fetcher: &Fetcher,
    feed_id: i64,
    now: i64,
) -> Option<RefreshReport> {
    let due = store.due_feed(feed_id).ok().flatten()?;
    Some(refresh_feed(store, fetcher, &due, now))
}

/// The bundled directory of well-known feeds, by topic (R2.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct Directory {
    pub topics: Vec<DirectoryTopic>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct DirectoryTopic {
    pub name: String,
    pub feeds: Vec<DirectoryFeed>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct DirectoryFeed {
    pub title: String,
    pub url: String,
    pub site: String,
    pub description: String,
    /// `full` articles or a `summary` only.
    pub content: String,
    /// Articles are behind a paywall (R5.4): Snail never tries to get around it.
    pub paywall: bool,
}

pub fn parse_directory(json: &str) -> Result<Directory> {
    Ok(serde_json::from_str(json)?)
}

/// Whether a feed's site is a known paywalled one in the directory (R5.4).
pub fn is_paywalled(directory: &Directory, feed_url: &str) -> bool {
    let host = host_key(feed_url);
    directory
        .topics
        .iter()
        .flat_map(|topic| &topic.feeds)
        .any(|feed| feed.paywall && host_key(&feed.url) == host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    /// A tiny HTTP server: each request gets the next scripted response. Returns its base URL
    /// and the requests it saw.
    fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    request.push_str(&line);
                }
                log.lock().unwrap().push(request);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (base, seen)
    }

    fn ok(body: &str, extra: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn status(code: u16, extra: &str) -> String {
        format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\n{extra}Connection: close\r\n\r\n")
    }

    const RSS: &str = r#"<rss version="2.0"><channel><title>Local</title><link>http://local.test/</link>
<item><guid>a</guid><title>A</title><description>first</description></item>
<item><guid>b</guid><title>B</title><description>second</description></item></channel></rss>"#;

    fn store() -> Arc<Store> {
        let dir = std::env::temp_dir().join(format!(
            "snail-services-feeds-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(
            Store::open(&snail_core::paths::Paths {
                config: dir.join("config"),
                cache: dir.join("cache"),
                log: dir.join("log"),
            })
            .unwrap(),
        )
    }

    const NOW: i64 = 1_764_806_400;

    #[test]
    fn conditional_get_sends_validators_and_304_is_not_new() {
        let (base, seen) = serve(vec![
            ok(
                RSS,
                "ETag: \"v1\"\r\nLast-Modified: Tue, 02 Dec 2025 10:00:00 GMT\r\n",
            ),
            status(304, ""),
        ]);
        let store = store();
        let fetcher = Fetcher::new().unwrap();
        let (id, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("{base}/rss"),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        let first = refresh_one(&store, &fetcher, id, NOW).unwrap();
        assert_eq!(first.new_items, 2);
        assert_eq!(first.error, None);
        let second = refresh_one(&store, &fetcher, id, NOW + 10).unwrap();
        assert_eq!(second.new_items, 0);
        let requests = seen.lock().unwrap();
        let conditional = requests[1].to_lowercase();
        assert!(
            conditional.contains("if-none-match: \"v1\""),
            "{conditional}"
        );
        assert!(conditional.contains("if-modified-since: tue, 02 dec 2025"));
        assert!(conditional.contains("user-agent: snail/"));
        assert!(!conditional.contains("cookie"));
        assert!(!conditional.contains("referer"));
        let feed = store.feed(id).unwrap().unwrap();
        assert_eq!(feed.title, "Local");
        assert_eq!(feed.http_status, Some(304));
        assert!(feed.next_fetch_at > NOW + 10);
    }

    #[test]
    fn permanent_redirects_move_the_feed_and_temporary_ones_do_not() {
        let (base, _) = serve(vec![
            status(301, "Location: /new\r\n"),
            ok(RSS, ""),
            status(302, "Location: /elsewhere\r\n"),
            ok(RSS, ""),
        ]);
        let store = store();
        let fetcher = Fetcher::new().unwrap();
        let (id, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("{base}/old"),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        refresh_one(&store, &fetcher, id, NOW).unwrap();
        assert_eq!(store.feed(id).unwrap().unwrap().url, format!("{base}/new"));
        store.make_feeds_due(Some(id)).unwrap();
        refresh_one(&store, &fetcher, id, NOW + 1).unwrap();
        assert_eq!(store.feed(id).unwrap().unwrap().url, format!("{base}/new"));
    }

    #[test]
    fn gone_stops_fetching_and_throttling_honours_retry_after() {
        let (base, _) = serve(vec![status(410, ""), status(429, "Retry-After: 7200\r\n")]);
        let store = store();
        let fetcher = Fetcher::new().unwrap();
        let (gone, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("{base}/gone"),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        let report = refresh_one(&store, &fetcher, gone, NOW).unwrap();
        assert_eq!(
            report.error.as_deref(),
            Some("The site says this feed is gone")
        );
        assert!(store.feed(gone).unwrap().unwrap().dead);
        assert!(
            store
                .due_feeds(i64::MAX - 1, 10)
                .unwrap()
                .iter()
                .all(|feed| feed.id != gone)
        );

        let (slow, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("{base}/slow"),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        refresh_one(&store, &fetcher, slow, NOW).unwrap();
        assert_eq!(store.feed(slow).unwrap().unwrap().next_fetch_at, NOW + 7200);
    }

    #[test]
    fn oversized_feeds_are_refused() {
        let huge = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_BYTES + 1
        );
        let (base, _) = serve(vec![huge]);
        let fetcher = Fetcher::new().unwrap();
        let error = fetcher
            .get(&format!("{base}/big"), None, None, "*/*")
            .unwrap_err();
        assert!(error.to_string().contains("10 MB"));
    }

    #[test]
    fn a_page_is_discovered_through_its_link_tag() {
        let page = r#"<html><head><link rel="alternate" type="application/rss+xml" title="Posts" href="/rss"></head></html>"#;
        let (base, _) = serve(vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        )]);
        let fetcher = Fetcher::new().unwrap();
        // normalize_input wants a dotted host, so discover the page directly.
        let response = fetcher
            .get(&format!("{base}/"), None, None, PAGE_ACCEPT)
            .unwrap();
        let links = discover::feed_links(
            &String::from_utf8_lossy(&response.body),
            &response.final_url,
        );
        assert_eq!(links[0].url, format!("{base}/rss"));
        assert_eq!(links[0].title.as_deref(), Some("Posts"));
    }

    #[test]
    fn defaults_apply_once_and_never_bring_back_a_removed_feed() {
        let defaults = br#"<opml version="2.0"><body><outline text="News">
<outline text="BBC" xmlUrl="https://feeds.bbci.co.uk/news/rss.xml"/>
<outline text="NYT" xmlUrl="https://rss.nytimes.com/services/xml/rss/nyt/HomePage.xml"/>
</outline></body></opml>"#;
        let store = store();
        assert_eq!(apply_defaults(&store, defaults, NOW).unwrap(), 2);
        assert_eq!(
            apply_defaults(&store, defaults, NOW).unwrap(),
            0,
            "only once"
        );
        let feeds = store.feeds().unwrap();
        assert!(feeds.iter().all(|feed| feed.is_default));
        assert_eq!(store.feed_folders().unwrap()[0].name, "News");
        let bbc = feeds.iter().find(|feed| feed.url.contains("bbci")).unwrap();
        store.delete_feed(bbc.id, NOW).unwrap();

        // Even if the once-flag were lost (a newer list shipped), a removed default stays removed.
        store
            .with_db(
                |conn| Ok(conn.execute("DELETE FROM meta WHERE key = ?1", [DEFAULTS_APPLIED])?),
            )
            .unwrap();
        for feed in store.feeds().unwrap() {
            store.delete_feed(feed.id, NOW).unwrap();
        }
        assert_eq!(apply_defaults(&store, defaults, NOW).unwrap(), 0);
    }

    #[test]
    fn an_import_before_first_open_replaces_the_defaults() {
        let store = store();
        let mine =
            br#"<opml version="1.0"><body><outline text="Mine" xmlUrl="https://mine.test/rss"/>
<outline text="Bad" xmlUrl="javascript:alert(1)"/></body></opml>"#;
        let report = import_opml(&store, mine, NOW).unwrap();
        assert_eq!(report.added, 1);
        assert_eq!(report.skipped, ["Bad"]);
        let defaults = br#"<opml><body><outline xmlUrl="https://feeds.bbci.co.uk/news/rss.xml"/></body></opml>"#;
        assert_eq!(apply_defaults(&store, defaults, NOW).unwrap(), 0);
        let exported = export_opml(&store, None).unwrap();
        assert!(exported.contains("https://mine.test/rss"));
    }

    #[test]
    fn retry_after_reads_seconds_and_dates() {
        assert_eq!(parse_retry_after("120"), Some(120));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), Some(0));
        assert_eq!(parse_retry_after("soon"), None);
    }
}
