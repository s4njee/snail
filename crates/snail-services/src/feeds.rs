//! Fetching feeds (backlog-rss R2.1, R2.3, R2.7, R3).
//!
//! Polite by construction: conditional GET with the stored validators, compressed transfer, a
//! per-host and overall concurrency limit, a 30-second timeout and a 10 MB cap enforced while
//! reading. No cookies are kept and no `Referer` is sent. Redirects are followed by hand, so a
//! permanent move (301/308) can update the stored address while a temporary one (302/307) does
//! not.

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// How far a download has got, shared with whoever shows it; `cancel` stops it.
#[derive(Debug, Default)]
pub struct DownloadProgress {
    pub done: AtomicU64,
    /// From `Content-Length`; 0 when the server did not say.
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

/// The shared HTTP clients for feeds.
#[derive(Clone)]
pub struct Fetcher {
    client: reqwest::blocking::Client,
    /// For article pages (R5.3): the same, but its resolver never answers with a private,
    /// loopback or link-local address.
    public_client: reqwest::blocking::Client,
}

/// Remote resources in email never use cookies, Referer, embedded credentials or the system's
/// HTTP proxy. DNS and each redirect are checked by the same public-address policy as articles.
/// Through a SOCKS proxy the person chose, the proxy looks names up instead, so there only
/// addresses written out in the link are checked.
pub struct MailResourceFetcher(reqwest::blocking::Client);

impl MailResourceFetcher {
    pub fn new() -> Result<Self> {
        Ok(Self(
            with_limits(snail_core::proxy::http_for_mail_content())
                .timeout(Duration::from_secs(15))
                .user_agent("Snail (desktop mail client)")
                .dns_resolver(Arc::new(PublicOnly))
                .build()?,
        ))
    }

    pub fn allows_url(url: &str) -> bool {
        is_public_url(url)
    }

    pub fn fetch(&self, url: &str, language: &str) -> Result<Vec<u8>> {
        let response = Fetcher::get_on(
            &self.0,
            true,
            url,
            None,
            None,
            "image/webp,image/png,image/jpeg,image/gif,image/*;q=0.8,*/*;q=0.5",
            Some(language),
        )?;
        anyhow::ensure!(
            (200..300).contains(&response.status) && !response.body.is_empty(),
            "The remote resource could not be loaded."
        );
        Ok(response.body)
    }
}

/// Refused because the address is on a private network (R5.3).
#[derive(Debug)]
pub struct PrivateAddress;

impl std::fmt::Display for PrivateAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The link points at a private network address")
    }
}

impl std::error::Error for PrivateAddress {}

pub(crate) fn client_builder() -> reqwest::blocking::ClientBuilder {
    with_limits(snail_core::proxy::http())
}

fn with_limits(client: reqwest::blocking::ClientBuilder) -> reqwest::blocking::ClientBuilder {
    client
        .user_agent(user_agent())
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .gzip(true)
        .brotli(true)
        .deflate(true)
}

impl Fetcher {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: client_builder().build()?,
            public_client: client_builder()
                .dns_resolver(Arc::new(PublicOnly))
                .build()?,
        })
    }

    /// GET `url`, conditionally when validators are given, following redirects by hand.
    pub fn get(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        accept: &str,
    ) -> Result<Response> {
        Self::get_on(&self.client, false, url, etag, last_modified, accept, None)
    }

    /// GET a web page that must be on the public internet, at every redirect hop (R5.3).
    pub fn get_public(&self, url: &str, accept: &str) -> Result<Response> {
        Self::get_on(&self.public_client, true, url, None, None, accept, None)
    }

    /// RFC 8058 one-click unsubscribe (backlog-rss R9.3, backlog-prod D5.1): a POST of
    /// `List-Unsubscribe=One-Click` to the list's `https:` target, on the public internet only,
    /// with no cookies and no redirects followed.
    pub fn unsubscribe_one_click(&self, url: &str) -> Result<()> {
        if !url.to_ascii_lowercase().starts_with("https://") {
            return Err(anyhow!("One-click unsubscribe needs an https address"));
        }
        if !is_public_url(url) {
            return Err(PrivateAddress.into());
        }
        let response = self
            .public_client
            .post(url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body("List-Unsubscribe=One-Click")
            .send()
            .map_err(|error| {
                if is_private_name_error(&error) {
                    PrivateAddress.into()
                } else {
                    describe_transport(error)
                }
            })?;
        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(anyhow!("The list answered {status}"))
        }
    }

    /// Save an episode (R8.1) to `dest`, streaming, at most `max_bytes`. The file appears only
    /// when the download is complete. Unless `public_only` is off, as for a feed on the user's
    /// own network, the file must be on the public internet at every hop (R5.3).
    pub fn download(
        &self,
        url: &str,
        dest: &std::path::Path,
        max_bytes: u64,
        public_only: bool,
        progress: Option<&DownloadProgress>,
    ) -> Result<u64> {
        let client = if public_only {
            &self.public_client
        } else {
            &self.client
        };
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            if public_only && !is_public_url(&current) {
                return Err(PrivateAddress.into());
            }
            let response = client
                .get(&current)
                // A long episode on a slow line takes a while; the client's 30 s is for feeds.
                .timeout(Duration::from_secs(60 * 60))
                .send()
                .map_err(|error| {
                    if public_only && is_private_name_error(&error) {
                        PrivateAddress.into()
                    } else {
                        describe_transport(error)
                    }
                })?;
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let next = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|location| response.url().join(location).ok())
                    .filter(|next| matches!(next.scheme(), "http" | "https"))
                    .ok_or_else(|| anyhow!("The site redirected to an invalid address"))?;
                current = next.to_string();
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("The site answered {status}"));
            }
            if response
                .content_length()
                .is_some_and(|length| length > max_bytes)
            {
                return Err(anyhow!("The file is larger than {} MB", max_bytes >> 20));
            }
            if let Some(progress) = progress {
                progress
                    .total
                    .store(response.content_length().unwrap_or(0), Ordering::Relaxed);
            }
            let partial = dest.with_extension("part");
            let result = (|| -> Result<u64> {
                use std::io::Write as _;
                let mut file = std::fs::File::create(&partial)?;
                let mut body = response.take(max_bytes + 1);
                let mut buffer = vec![0u8; 64 * 1024];
                let mut written = 0u64;
                loop {
                    if progress.is_some_and(|progress| progress.cancel.load(Ordering::Relaxed)) {
                        return Err(anyhow!("The download was cancelled"));
                    }
                    let read = body
                        .read(&mut buffer)
                        .map_err(|error| anyhow!("The download was interrupted: {error}"))?;
                    if read == 0 {
                        break;
                    }
                    file.write_all(&buffer[..read])?;
                    written += read as u64;
                    if let Some(progress) = progress {
                        progress.done.store(written, Ordering::Relaxed);
                    }
                }
                if written > max_bytes {
                    return Err(anyhow!("The file is larger than {} MB", max_bytes >> 20));
                }
                file.sync_all()?;
                Ok(written)
            })();
            match result {
                Ok(written) => {
                    std::fs::rename(&partial, dest)?;
                    return Ok(written);
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&partial);
                    return Err(error);
                }
            }
        }
        Err(anyhow!("The site redirected too many times"))
    }

    fn get_on(
        client: &reqwest::blocking::Client,
        public_only: bool,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        accept: &str,
        language: Option<&str>,
    ) -> Result<Response> {
        let mut current = url.to_string();
        let mut all_permanent = true;
        for _ in 0..=MAX_REDIRECTS {
            // The resolver keeps names off private addresses; an address written into the URL
            // never reaches a resolver, so it is checked here, at every hop.
            if public_only && !is_public_url(&current) {
                return Err(PrivateAddress.into());
            }
            if language.is_some() && snail_core::privacy::known_open_tracker(&current) {
                return Err(anyhow!("The remote resource redirects to an open tracker."));
            }
            let mut request = client.get(&current).header(reqwest::header::ACCEPT, accept);
            if let Some(language) = language {
                request = request.header(reqwest::header::ACCEPT_LANGUAGE, language);
            }
            if let Some(etag) = etag {
                request = request.header(reqwest::header::IF_NONE_MATCH, etag);
            }
            if let Some(modified) = last_modified {
                request = request.header(reqwest::header::IF_MODIFIED_SINCE, modified);
            }
            let response = request.send().map_err(|error| {
                if public_only && is_private_name_error(&error) {
                    PrivateAddress.into()
                } else {
                    describe_transport(error)
                }
            })?;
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

/// A resolver that answers only with public addresses (R5.3). Using it for the connection, not
/// just a check beforehand, means a name cannot be re-pointed at a private address in between.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let found = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs as _;
                (host.as_str(), 0)
                    .to_socket_addrs()
                    .map(Iterator::collect::<Vec<_>>)
            })
            .await??;
            let public: Vec<std::net::SocketAddr> = found
                .into_iter()
                .filter(|address| is_public_ip(address.ip()))
                .collect();
            if public.is_empty() {
                return Err(Box::new(PrivateAddress) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn is_private_name_error(error: &reqwest::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(current) = source {
        if current.is::<PrivateAddress>() {
            return true;
        }
        source = current.source();
    }
    false
}

/// Whether an address is on the public internet: not loopback, private, link-local, shared
/// (CGNAT), unspecified, multicast or reserved, in IPv4 or IPv6 (including IPv4 inside IPv6).
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Whether a URL may be fetched by the public-only client: a name (the resolver checks it) or a
/// public address written into it.
fn is_public_url(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_public_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_public_ip(ip.into()),
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name != "localhost" && !name.ends_with(".localhost")
        }
        None => false,
    }
}

/// Whether a feed itself lives on a private network (an intranet, a home server): its articles
/// may then be fetched from one too (R5.3).
pub fn is_private_feed(feed_url: &str) -> bool {
    let Ok(url) = url::Url::parse(feed_url) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Ipv4(ip)) => !is_public_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => !is_public_ip(ip.into()),
        Some(url::Host::Domain(name)) => {
            use std::net::ToSocketAddrs as _;
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost"
                || name.ends_with(".localhost")
                || name.ends_with(".local")
                || (name.as_str(), 0)
                    .to_socket_addrs()
                    .is_ok_and(|mut found| found.any(|address| !is_public_ip(address.ip())))
        }
        None => false,
    }
}

// ----- full articles (R5) ------------------------------------------------------------------

/// Fetch an item's page and keep its article (R5.1-R5.4). Returns how it went; the result is
/// stored with the item either way, so an item is tried once.
pub fn fetch_full_article(
    store: &Store,
    fetcher: &Fetcher,
    job: &snail_core::store::FullArticleJob,
) -> snail_core::store::FullArticleState {
    use snail_core::store::FullArticleState;
    let response = if is_private_feed(&job.feed_url) {
        fetcher.get(&job.link, None, None, PAGE_ACCEPT)
    } else {
        fetcher.get_public(&job.link, PAGE_ACCEPT)
    };
    let (state, html) = match response {
        Err(error) if error.is::<PrivateAddress>() => (FullArticleState::Blocked, None),
        Err(error) => {
            log::info!("feeds: no full article for item {}: {error}", job.id);
            (FullArticleState::Failed, None)
        }
        Ok(response) if !(200..300).contains(&response.status) => {
            // A paywall often answers 401, 402 or 403: the summary stays, as for a teaser.
            match response.status {
                401..=403 => (FullArticleState::Teaser, None),
                _ => (FullArticleState::Failed, None),
            }
        }
        Ok(response) => {
            let page =
                feeds::extract::decode_page(&response.body, response.content_type.as_deref());
            let summary_words = store
                .feed_item(job.id)
                .ok()
                .flatten()
                .and_then(|detail| detail.body_html)
                .map(|html| feeds::content::plain_text(&html).split_whitespace().count())
                .unwrap_or(0);
            match feeds::extract::extract(&page, &response.final_url) {
                Some(found) if !feeds::extract::is_teaser(found.words, summary_words) => {
                    (FullArticleState::Ok, Some(found.html))
                }
                Some(_) => (FullArticleState::Teaser, None),
                None => (FullArticleState::Failed, None),
            }
        }
    };
    if let Err(error) = store.set_feed_item_full(job.id, html.as_deref(), state) {
        log::warn!(
            "feeds: could not keep the full article for {}: {error}",
            job.id
        );
    }
    state
}

/// Fetch full articles for new items in feeds set to always load them (R5.2), a few at a time.
/// Paywalled sites are skipped and marked as teasers without a request (R5.4).
pub fn fetch_pending_full_articles(
    store: &Store,
    fetcher: &Fetcher,
    directory: &Directory,
    limit: u32,
) -> usize {
    let jobs = store.pending_full_articles(limit).unwrap_or_default();
    let mut done = 0;
    for job in &jobs {
        if is_paywalled(directory, &job.feed_url) {
            let _ =
                store.set_feed_item_full(job.id, None, snail_core::store::FullArticleState::Teaser);
            continue;
        }
        if fetch_full_article(store, fetcher, job) == snail_core::store::FullArticleState::Ok {
            done += 1;
        }
    }
    done
}

const FEED_ACCEPT: &str = "application/rss+xml, application/atom+xml, application/feed+json, \
    application/xml;q=0.9, text/xml;q=0.9, application/json;q=0.8, */*;q=0.5";
const PAGE_ACCEPT: &str = "text/html, application/xhtml+xml, application/rss+xml, \
    application/atom+xml, */*;q=0.5";

/// No answer came at all. The site may be down, or this computer may be offline.
#[derive(Debug)]
pub(crate) struct Unreachable(pub(crate) &'static str);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Unreachable {}

/// What a pass finds out about the network, asked at most once and only after a feed could not be
/// reached (R3.3). While offline a feed is left as it was: still due, with no error counted.
pub struct Connection<'a> {
    probe: &'a (dyn Fn() -> bool + Sync),
    online: std::sync::OnceLock<bool>,
}

impl<'a> Connection<'a> {
    pub fn new(probe: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            probe,
            online: Default::default(),
        }
    }

    fn known_offline(&self) -> bool {
        self.online.get() == Some(&false)
    }

    /// Whether `error` is only this computer being offline.
    pub(crate) fn explains(&self, error: &anyhow::Error) -> bool {
        error.is::<Unreachable>() && !*self.online.get_or_init(|| (self.probe)())
    }
}

fn describe_transport(error: reqwest::Error) -> anyhow::Error {
    if error.is_timeout() {
        Unreachable("The site took too long to answer").into()
    } else if error.is_connect() {
        Unreachable("Couldn't reach the site").into()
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshReport {
    pub feed_id: i64,
    pub new_items: usize,
    pub error: Option<String>,
    /// Nothing was fetched or recorded because this computer is offline.
    pub offline: bool,
}

/// Fetch one feed, store what is new and schedule the next fetch.
pub fn refresh_feed(
    store: &Store,
    fetcher: &Fetcher,
    due: &DueFeed,
    connection: &Connection,
    now: i64,
) -> RefreshReport {
    let offline = RefreshReport {
        feed_id: due.id,
        offline: true,
        ..Default::default()
    };
    // A feed on the user's own network may answer all the same.
    if connection.known_offline() && !is_private_feed(&due.url) {
        return offline;
    }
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
        Err(error) if connection.explains(&error) => return offline,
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
    // A move counts only once a feed answers there. A hotel's sign-in page redirects every
    // address "permanently", and following it for good would lose the subscription.
    if record.error.is_some() {
        record.moved_to = None;
    }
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
        offline: false,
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
/// On battery, feeds wait twice as long between fetches. Blocks until done; run it on a
/// background thread.
pub fn refresh_due(
    store: &Arc<Store>,
    fetcher: &Fetcher,
    connection: &Connection,
    on_battery: bool,
    now: i64,
) -> Vec<RefreshReport> {
    let due = match store.due_feeds(now, on_battery, 5_000) {
        Ok(due) => due,
        Err(error) => {
            log::warn!("feeds: could not list due feeds: {error}");
            return Vec::new();
        }
    };
    refresh_all(store, fetcher, due, connection, now)
}

/// Fetch the given feeds under the same limits as [`refresh_due`].
pub fn refresh_all(
    store: &Arc<Store>,
    fetcher: &Fetcher,
    feeds: Vec<DueFeed>,
    connection: &Connection,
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
                    let report = refresh_feed(store, fetcher, &feed, connection, now);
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
        // A newsletter read from Mail has no feed address another reader could use.
        .filter(|feed| feed.mail_list.is_none())
        .map(|feed| opml::OpmlFeed {
            title: Some(feed.title),
            xml_url: feed.url,
            html_url: feed.site_url,
            folder: name_of(feed.folder_id),
        })
        .collect();
    Ok(opml::write("Snail feeds", &entries))
}

/// The feed a newsletter's own site publishes (R9.3), trying each likely site in turn. Only
/// public addresses are asked: the sites come from the message's headers.
pub fn newsletter_feed(fetcher: &Fetcher, sites: &[String], now: i64) -> Option<Candidate> {
    sites
        .iter()
        .filter(|site| is_public_url(site))
        .find_map(|site| discover(fetcher, site, now).ok()?.into_iter().next())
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

/// How long to wait before looking for an icon again where none was found.
const ICON_RETRY: i64 = 14 * 86_400;
const NO_ICON: &str = "none:";
const ICON_ACCEPT: &str = "image/png,image/x-icon,image/*;q=0.8";

/// A site's icon for its feed (R4.1): one the site's page names, then `/favicon.ico`, then the
/// picture in the feed itself, which is often a wide logo. Kept in the cache by site, as is not
/// finding one. The same rules hold as for a full article: no cookies, no referrer, and a public
/// feed never sends Snail to a private address.
pub fn site_icon(
    store: &Store,
    fetcher: &Fetcher,
    feed: &snail_core::store::FeedRow,
    now: i64,
) -> Option<Vec<u8>> {
    // Asking a newsletter's site would tell its sender someone is reading.
    if feed.mail_list.is_some() {
        return None;
    }
    let page = match &feed.site_url {
        Some(site) => url::Url::parse(site).ok()?,
        None => url::Url::parse(&feed.url).ok()?.join("/").ok()?,
    };
    let site = page.origin().ascii_serialization();
    let key = format!("feed-icon:{site}");
    if let Ok(Some(kept)) = store.cache().get_alias(&key) {
        let missing = std::str::from_utf8(&kept)
            .ok()
            .and_then(|text| text.strip_prefix(NO_ICON))
            .and_then(|at| at.parse::<i64>().ok());
        match missing {
            None => return Some(kept),
            Some(at) if now < at + ICON_RETRY => return None,
            Some(_) => {}
        }
    }
    let private = is_private_feed(&feed.url);
    let get = |url: &str, accept: &str| {
        if private {
            fetcher.get(url, None, None, accept)
        } else {
            fetcher.get_public(url, accept)
        }
    };
    let mut candidates = match get(page.as_str(), PAGE_ACCEPT) {
        // The network or the site is down: look again next time.
        Err(error) if error.is::<Unreachable>() => return None,
        Ok(response) if (200..300).contains(&response.status) => {
            let html =
                feeds::extract::decode_page(&response.body, response.content_type.as_deref());
            discover::icon_links(&html, &response.final_url)
        }
        _ => Vec::new(),
    };
    candidates.truncate(3);
    candidates.push(format!("{site}/favicon.ico"));
    candidates.extend(feed.icon_url.clone());
    let icon = candidates.iter().find_map(|url| {
        let response = get(url, ICON_ACCEPT).ok()?;
        ((200..300).contains(&response.status) && is_picture(&response.body))
            .then_some(response.body)
    });
    let kept = icon
        .clone()
        .unwrap_or_else(|| format!("{NO_ICON}{now}").into_bytes());
    if let Err(error) = store.cache().put_alias(&key, &kept) {
        log::warn!("feeds: could not keep the icon of {site}: {error}");
    }
    icon
}

/// Whether the bytes start like a picture Snail can decode; many sites answer a missing icon
/// with a web page.
fn is_picture(bytes: &[u8]) -> bool {
    let starts = |magic: &[u8]| bytes.starts_with(magic);
    starts(b"\x89PNG")
        || starts(b"\xff\xd8\xff")
        || starts(b"GIF8")
        || starts(&[0, 0, 1, 0])
        || starts(b"BM")
        || (starts(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

/// A brand-new feed's first fetch, so it shows items straight away.
pub fn refresh_one(
    store: &Store,
    fetcher: &Fetcher,
    feed_id: i64,
    now: i64,
) -> Option<RefreshReport> {
    let due = store.due_feed(feed_id).ok().flatten()?;
    let connection = Connection::new(&crate::network::is_online);
    Some(refresh_feed(store, fetcher, &due, &connection, now))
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

    #[test]
    fn mail_fetch_sends_no_cookies_or_referer_after_a_redirect() {
        let (base, seen) = serve(vec![
            status(
                302,
                "Location: /picture\r\nSet-Cookie: session=private; Path=/\r\n",
            ),
            ok("fixture", ""),
        ]);
        let fetcher = MailResourceFetcher::new().unwrap();
        assert!(
            fetcher
                .fetch(&format!("{base}/identity-token"), "en")
                .is_err(),
            "message resources can't reach loopback"
        );
        assert!(!MailResourceFetcher::allows_url(
            "https://user:password@example.com/image"
        ));
        // Only this offline fixture bypasses the public-IP check. It uses the real mail client
        // and redirect code so the second request proves what would be sent on the wire.
        let reply = Fetcher::get_on(
            &fetcher.0,
            false,
            &format!("{base}/identity-token"),
            None,
            None,
            "image/*",
            Some("en"),
        )
        .unwrap();
        assert_eq!(reply.body, b"fixture");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].starts_with("GET /picture "));
        for request in &*seen {
            let wire = request.to_ascii_lowercase();
            assert!(!wire.contains("\ncookie:") && !wire.contains("\nreferer:"));
        }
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
    fn a_feed_out_of_reach_waits_when_offline_and_counts_an_error_when_online() {
        // Nothing listens on a port that was just given up.
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let store = store();
        let fetcher = Fetcher::new().unwrap();
        for path in ["a", "b", "c"] {
            store
                .insert_feed(
                    &NewFeed {
                        url: format!("http://127.0.0.1:{port}/{path}"),
                        ..Default::default()
                    },
                    NOW,
                )
                .unwrap();
        }
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        };
        let reports = refresh_due(&store, &fetcher, &Connection::new(&probe), false, NOW);
        assert_eq!(reports.len(), 3);
        assert!(reports.iter().all(|report| report.offline));
        assert_eq!(asked.into_inner(), 1, "one probe for the whole pass");
        for feed in store.feeds().unwrap() {
            assert_eq!((feed.error_count, feed.last_error), (0, None));
        }
        assert_eq!(store.due_feeds(NOW, false, 10).unwrap().len(), 3);

        // The network is there, so it is the site that is down.
        let reports = refresh_due(&store, &fetcher, &Connection::new(&|| true), false, NOW);
        assert!(reports.iter().all(|report| report.error.is_some()));
        for feed in store.feeds().unwrap() {
            assert_eq!(feed.error_count, 1);
        }
        assert!(store.due_feeds(NOW, false, 10).unwrap().is_empty());
    }

    #[test]
    fn a_feed_gets_the_icon_its_site_names_and_a_site_without_one_is_left_alone() {
        let page = "<html><head><link rel=\"icon\" href=\"/missing.png\" sizes=\"32x32\">\
                    <link rel=\"shortcut icon\" href=\"/small.gif\"></head></html>";
        let (base, seen) = serve(vec![
            ok(page, ""),
            ok("<html>Not here</html>", ""),
            ok("GIF89a", ""),
            // The second site has neither a page nor an icon.
        ]);
        let store = store();
        let fetcher = Fetcher::new().unwrap();
        let add = |url: String| {
            let (id, _) = store
                .insert_feed(
                    &NewFeed {
                        url,
                        ..Default::default()
                    },
                    NOW,
                )
                .unwrap();
            store.feed(id).unwrap().unwrap()
        };
        let feed = add(format!("{base}/rss"));
        for _ in 0..2 {
            assert_eq!(
                site_icon(&store, &fetcher, &feed, NOW).as_deref(),
                Some(&b"GIF89a"[..])
            );
        }
        assert_eq!(seen.lock().unwrap().len(), 3, "the second time is kept");

        let (base, seen) = serve(vec![status(404, ""), status(404, "")]);
        let feed = add(format!("{base}/rss"));
        assert_eq!(site_icon(&store, &fetcher, &feed, NOW), None);
        assert_eq!(site_icon(&store, &fetcher, &feed, NOW + 60), None);
        assert_eq!(seen.lock().unwrap().len(), 2, "not asked again so soon");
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
                .due_feeds(i64::MAX / 4, false, 10)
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

    #[test]
    fn only_public_addresses_count_as_public() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public_ip(private.parse().unwrap()), "{private}");
        }
        for public in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
        assert!(!is_public_url("http://localhost:8080/x"));
        assert!(!is_public_url("http://[::1]/x"));
        assert!(is_public_url("https://www.bbc.co.uk/news"));
    }

    fn article_page() -> String {
        let body: String = (0..15)
            .map(|n| format!("<p>Paragraph {n} tells the story in full, with every detail the summary left out of it.</p>"))
            .collect();
        format!(
            "<html><head><title>Story</title></head><body><nav>Menu</nav><article><h1>Story</h1>{body}</article></body></html>"
        )
    }

    fn html(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn one_click_unsubscribe_is_https_and_public_only() {
        let fetcher = Fetcher::new().unwrap();
        assert!(fetcher.unsubscribe_one_click("http://list.test/u").is_err());
        let refused = fetcher
            .unsubscribe_one_click("https://127.0.0.1:9/u")
            .unwrap_err();
        assert!(refused.downcast_ref::<PrivateAddress>().is_some());
        assert!(newsletter_feed(&fetcher, &["http://10.0.0.1/".into()], NOW).is_none());
    }

    #[test]
    fn an_episode_downloads_to_its_file_after_a_redirect_and_respects_the_cap() {
        let dir = std::env::temp_dir().join(format!("snail-download-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("ep1.mp3");
        let body = "ID3 not really audio";
        let (base, _) = serve(vec![
            status(302, "Location: /files/ep1.mp3\r\n"),
            ok(body, ""),
            ok(body, ""),
        ]);
        let fetcher = Fetcher::new().unwrap();
        let url = format!("{base}/ep1");
        // From a public feed, a file on this machine is refused before any request.
        let refused = fetcher.download(&url, &dest, 1024, true, None).unwrap_err();
        assert!(refused.downcast_ref::<PrivateAddress>().is_some());
        // From a feed on the same network, it downloads, following the redirect, and says how
        // far it has got.
        let progress = DownloadProgress::default();
        assert_eq!(
            fetcher
                .download(&url, &dest, 1024, false, Some(&progress))
                .unwrap(),
            body.len() as u64
        );
        assert_eq!(progress.done.load(Ordering::Relaxed), body.len() as u64);
        assert_eq!(progress.total.load(Ordering::Relaxed), body.len() as u64);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), body);
        // Over the cap: an error, and no file left behind, not even a partial one.
        let small = dir.join("small.mp3");
        assert!(
            fetcher
                .download(&format!("{base}/x"), &small, 4, false, None)
                .is_err()
        );
        assert!(!small.exists() && !small.with_extension("part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_public_feed_never_fetches_an_article_from_a_private_address() {
        let store = store();
        let (base, seen) = serve(vec![html(&article_page())]);
        let (feed, _) = store
            .insert_feed(
                &NewFeed {
                    url: "https://public.example/feed".into(),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        store
            .apply_feed_items(
                feed,
                &[NewFeedItem {
                    key: "a".into(),
                    link: Some(format!("{base}/story")),
                    ..Default::default()
                }],
                1,
            )
            .unwrap();
        let id = store
            .feed_items(
                &snail_core::store::FeedItemQuery::new(snail_core::store::FeedScope::All),
                1,
            )
            .unwrap()[0]
            .id;
        let job = store.full_article_job(id).unwrap().unwrap();
        let state = fetch_full_article(&store, &Fetcher::new().unwrap(), &job);
        assert_eq!(state, snail_core::store::FullArticleState::Blocked);
        assert!(seen.lock().unwrap().is_empty(), "no request was made");
    }

    #[test]
    fn a_feed_on_a_private_network_may_load_its_own_articles() {
        let store = store();
        let (base, _) = serve(vec![html(&article_page())]);
        let (feed, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("{base}/feed"),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        store
            .apply_feed_items(
                feed,
                &[NewFeedItem {
                    key: "a".into(),
                    link: Some(format!("{base}/story")),
                    body_html: Some("<p>Just the summary.</p>".into()),
                    ..Default::default()
                }],
                1,
            )
            .unwrap();
        let id = store
            .feed_items(
                &snail_core::store::FeedItemQuery::new(snail_core::store::FeedScope::All),
                1,
            )
            .unwrap()[0]
            .id;
        let job = store.full_article_job(id).unwrap().unwrap();
        let state = fetch_full_article(&store, &Fetcher::new().unwrap(), &job);
        assert_eq!(state, snail_core::store::FullArticleState::Ok);
        let detail = store.feed_item(id).unwrap().unwrap();
        assert!(detail.full_html.unwrap().contains("Paragraph 14"));
    }

    #[test]
    fn a_sign_in_wall_is_kept_as_a_teaser() {
        let store = store();
        let (base, _) = serve(vec![html(
            "<html><body><p>Please log in to continue reading.</p></body></html>",
        )]);
        let (feed, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("{base}/feed"),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        store
            .apply_feed_items(
                feed,
                &[NewFeedItem {
                    key: "a".into(),
                    link: Some(format!("{base}/story")),
                    ..Default::default()
                }],
                1,
            )
            .unwrap();
        let id = store
            .feed_items(
                &snail_core::store::FeedItemQuery::new(snail_core::store::FeedScope::All),
                1,
            )
            .unwrap()[0]
            .id;
        let job = store.full_article_job(id).unwrap().unwrap();
        assert_eq!(
            fetch_full_article(&store, &Fetcher::new().unwrap(), &job),
            snail_core::store::FullArticleState::Teaser
        );
        assert!(store.feed_item(id).unwrap().unwrap().full_html.is_none());
    }
}
