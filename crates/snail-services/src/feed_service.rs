//! Clients for feed services (backlog-rss R10.1, R10.2): the Google Reader API that FreshRSS, The
//! Old Reader, BazQux and others speak, the Miniflux API and the Feedbin API.
//!
//! Each is reduced to the same few calls ([`FeedService`]), so [`crate::feed_sync`] does not know
//! which one it talks to. Redirects are not followed: a password goes only to the address the
//! user gave.

use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::io::Read as _;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use reqwest::Method;
use reqwest::blocking::{Client, RequestBuilder};
use serde_json::{Value, json};

use snail_core::feeds::{self, Enclosure};
use snail_core::store::{NewFeedItem, ServiceFeed, ServiceItem, feed_url_key};

use crate::feeds::{Unreachable, client_builder, is_private_feed};

/// The most bytes read from any one answer: a hundred long articles fit well inside.
const MAX_ANSWER: u64 = 50 * 1024 * 1024;
/// Articles asked for at a time.
const BATCH: usize = 100;
/// Ids sent in one state change.
const STATE_BATCH: usize = 250;
/// Articles fetched in one sync; a large backlog arrives over several.
const MAX_ARTICLES: usize = 5_000;
/// Read articles this old are not fetched on the first sync.
const FIRST_SYNC_DAYS: i64 = 30;
/// Each sync looks back this far past the last, for clocks that disagree.
const OVERLAP: i64 = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceKind {
    FreshRss,
    Miniflux,
    Feedbin,
    OldReader,
    BazQux,
    /// Any other server with the Google Reader API.
    Reader,
}

impl ServiceKind {
    pub const ALL: [Self; 6] = [
        Self::FreshRss,
        Self::Miniflux,
        Self::Feedbin,
        Self::OldReader,
        Self::BazQux,
        Self::Reader,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::FreshRss => "freshrss",
            Self::Miniflux => "miniflux",
            Self::Feedbin => "feedbin",
            Self::OldReader => "theoldreader",
            Self::BazQux => "bazqux",
            Self::Reader => "reader",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FreshRss => "FreshRSS",
            Self::Miniflux => "Miniflux",
            Self::Feedbin => "Feedbin",
            Self::OldReader => "The Old Reader",
            Self::BazQux => "BazQux Reader",
            Self::Reader => "Google Reader API",
        }
    }

    /// Where a hosted service lives. `None`: the user runs it, and gives its address.
    pub fn home(self) -> Option<&'static str> {
        match self {
            Self::Feedbin => Some("https://api.feedbin.com"),
            Self::OldReader => Some("https://theoldreader.com"),
            Self::BazQux => Some("https://bazqux.com"),
            Self::FreshRss | Self::Miniflux | Self::Reader => None,
        }
    }
}

/// How to sign in.
#[derive(Clone)]
pub struct Login {
    pub kind: ServiceKind,
    pub base_url: String,
    /// Empty for a Miniflux API key.
    pub username: String,
    pub secret: String,
}

/// The service answered, but not with what was asked.
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    message: String,
}

impl Refused {
    /// Whether the request itself is at fault, so sending it again will not help.
    pub fn is_final(&self) -> bool {
        matches!(self.status, 400 | 404 | 405 | 409 | 410 | 413 | 415 | 422)
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// The service's word on every article: anything not listed is read, or not starred.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StateLists {
    pub unread: HashSet<String>,
    pub starred: HashSet<String>,
}

/// What a pull ended with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pulled {
    /// `None` when the service sends state with each article instead.
    pub state: Option<StateLists>,
    /// Where the next pull carries on. `None` keeps the last one, when this pull was cut short.
    pub cursor: Option<String>,
    /// More articles wait than one sync fetches.
    pub more: bool,
}

/// Where pulled articles go, a batch at a time.
pub trait Sink {
    /// Which of these are worth fetching, in the same order.
    fn unknown(&mut self, ids: &[String]) -> Result<Vec<String>>;
    fn store(&mut self, items: Vec<ServiceItem>) -> Result<()>;
    /// The service listed these but did not send them.
    fn missing(&mut self, ids: &[String]) -> Result<()>;
}

pub trait FeedService {
    fn feeds(&self) -> Result<Vec<ServiceFeed>>;
    fn pull(&self, cursor: Option<&str>, now: i64, sink: &mut dyn Sink) -> Result<Pulled>;
    fn set_read(&self, ids: &[String], read: bool) -> Result<()>;
    fn set_starred(&self, ids: &[String], starred: bool) -> Result<()>;
    /// Follow a feed and return what the service calls it.
    fn subscribe(&self, url: &str) -> Result<String>;
    fn unsubscribe(&self, feed_id: &str) -> Result<()>;
    fn rename(&self, feed_id: &str, title: &str) -> Result<()>;
    /// Move a feed from one folder to another; `None` is no folder.
    fn refile(&self, feed_id: &str, from: Option<&str>, to: Option<&str>) -> Result<()>;
}

/// The address to use for what the user typed: `https` unless they said otherwise, and plain
/// `http` only on their own network, since the password goes over it.
pub fn normalize_base(input: &str) -> Result<String> {
    let input = input.trim().trim_end_matches('/');
    ensure!(!input.is_empty(), "Enter the server’s address.");
    let text = if input.contains("://") {
        input.to_string()
    } else {
        format!("https://{input}")
    };
    let url =
        url::Url::parse(&text).map_err(|_| anyhow!("That doesn’t look like a web address."))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "That doesn’t look like a web address."
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Leave the username and password out of the address."
    );
    ensure!(
        url.scheme() == "https" || is_private_feed(&text),
        "Use an https:// address. Your password would be readable on the way otherwise."
    );
    Ok(text)
}

/// Sign in, checking the password. Returns the client and the address that answered.
pub fn sign_in(login: &Login) -> Result<(Box<dyn FeedService>, String)> {
    let client = client_builder().timeout(Duration::from_secs(60)).build()?;
    match login.kind {
        ServiceKind::Miniflux => {
            let service = Miniflux {
                http: Http {
                    client,
                    base: login.base_url.trim_end_matches("/v1").to_string(),
                    auth: if login.username.is_empty() {
                        Auth::Header("X-Auth-Token", login.secret.clone())
                    } else {
                        Auth::Basic(login.username.clone(), login.secret.clone())
                    },
                },
            };
            service.http.json(Method::GET, "/v1/me", &[], None)?;
            let base = service.http.base.clone();
            Ok((Box::new(service), base))
        }
        ServiceKind::Feedbin => {
            let service = Feedbin {
                http: Http {
                    client,
                    base: login.base_url.clone(),
                    auth: Auth::Basic(login.username.clone(), login.secret.clone()),
                },
                subscriptions: RefCell::default(),
            };
            service
                .http
                .send(service.http.request(Method::GET, "/v2/authentication.json"))?;
            Ok((Box::new(service), login.base_url.clone()))
        }
        _ => {
            let (service, base) = Reader::sign_in(client, login)?;
            Ok((Box::new(service), base))
        }
    }
}

// ----- HTTP ----------------------------------------------------------------------------------

enum Auth {
    None,
    Basic(String, String),
    Header(&'static str, String),
}

struct Http {
    client: Client,
    base: String,
    auth: Auth,
}

impl Http {
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let request = self.client.request(method, format!("{}{path}", self.base));
        match &self.auth {
            Auth::None => request,
            Auth::Basic(user, password) => request.basic_auth(user, Some(password)),
            Auth::Header(name, value) => request.header(*name, value),
        }
    }

    fn send(&self, request: RequestBuilder) -> Result<Vec<u8>> {
        let response = request.send().map_err(|error| {
            if error.is_timeout() {
                Unreachable("The service took too long to answer.").into()
            } else if error.is_connect() {
                Unreachable("Snail couldn’t reach the service.").into()
            } else {
                anyhow!("The connection to the service broke: {error}")
            }
        })?;
        let status = response.status().as_u16();
        let moved = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|to| to.to_str().ok())
            .map(str::to_string);
        let mut body = Vec::new();
        response
            .take(MAX_ANSWER + 1)
            .read_to_end(&mut body)
            .map_err(|error| anyhow!("The connection to the service broke: {error}"))?;
        if (200..300).contains(&status) {
            ensure!(
                body.len() as u64 <= MAX_ANSWER,
                "The service sent more than Snail can take at once"
            );
            return Ok(body);
        }
        let message = match status {
            300..=399 => match moved {
                Some(to) => format!("The server sent Snail on to {to}. Check the address."),
                None => format!("The server answered {status}. Check the address."),
            },
            401 | 403 => "The service refused the username or password.".into(),
            404 => "The service has nothing at that address.".into(),
            429 => "The service asked Snail to slow down.".into(),
            500.. => format!("The service has a problem of its own ({status})."),
            _ => {
                let said = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|value| value["error_message"].as_str().map(str::to_string));
                match said {
                    Some(said) => format!("The service said no: {said}"),
                    None => format!("The service said no ({status})."),
                }
            }
        };
        Err(Refused { status, message }.into())
    }

    fn json(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut request = self.request(method, path).query(query);
        if let Some(body) = body {
            request = request
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/json; charset=utf-8",
                )
                .body(serde_json::to_vec(body)?);
        }
        let answer = self.send(request)?;
        if answer.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&answer).context("The service’s answer made no sense to Snail")
    }
}

// ----- shared pieces -------------------------------------------------------------------------

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// An id the service may write as a number or a string.
fn id_of(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn epoch(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp())
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn web_url(value: &Value) -> Option<String> {
    text(value).filter(|url| url.starts_with("http://") || url.starts_with("https://"))
}

/// An article in Snail's terms, its body prepared as a fetched feed's is.
fn new_item(
    title: Option<String>,
    author: Option<String>,
    link: Option<String>,
    published: Option<i64>,
    html: Option<&str>,
    enclosures: Vec<Enclosure>,
) -> NewFeedItem {
    let body = html
        .filter(|html| !html.trim().is_empty())
        .map(|html| feeds::content::prepare_article_html(html, link.as_deref()));
    let clean = |value: Option<String>| {
        value
            .map(|value| feeds::clean_text(&value))
            .filter(|value| !value.is_empty())
    };
    NewFeedItem {
        title: clean(title),
        author: clean(author),
        published,
        thumbnail_url: body
            .as_deref()
            .and_then(|html| feeds::content::first_image(html, link.as_deref())),
        body_html: body,
        link,
        enclosures,
        ..Default::default()
    }
}

/// Audio and video only: pictures are in the article already.
fn enclosure(url: Option<String>, mime: Option<String>, length: Option<i64>) -> Option<Enclosure> {
    let mime = mime.filter(|mime| mime.starts_with("audio/") || mime.starts_with("video/"))?;
    Some(Enclosure {
        url: url?,
        mime: Some(mime),
        length: length
            .and_then(|length| u64::try_from(length).ok())
            .filter(|n| *n > 0),
        duration_secs: None,
    })
}

/// Fetch the articles Snail lacks, newest lists first, a batch at a time. Returns whether some
/// were left for next time.
fn fetch_unknown(
    ids: &[String],
    sink: &mut dyn Sink,
    fetch: impl Fn(&[String]) -> Result<Vec<ServiceItem>>,
) -> Result<bool> {
    let unknown = sink.unknown(ids)?;
    for batch in unknown.chunks(BATCH).take(MAX_ARTICLES / BATCH) {
        let items = fetch(batch)?;
        let sent: HashSet<&str> = items.iter().map(|item| item.id.as_str()).collect();
        let missing: Vec<String> = batch
            .iter()
            .filter(|id| !sent.contains(id.as_str()))
            .cloned()
            .collect();
        sink.store(items)?;
        sink.missing(&missing)?;
    }
    Ok(unknown.len() > MAX_ARTICLES)
}

fn find_feed(service: &dyn FeedService, url: &str) -> Result<Option<String>> {
    let key = feed_url_key(url);
    Ok(service
        .feeds()?
        .into_iter()
        .find(|feed| feed_url_key(&feed.url) == key)
        .map(|feed| feed.id))
}

// ----- Google Reader API ---------------------------------------------------------------------

const READ: &str = "user/-/state/com.google/read";
const STARRED: &str = "user/-/state/com.google/starred";
const READING_LIST: &str = "user/-/state/com.google/reading-list";
const LONG_ID: &str = "tag:google.com,2005:reader/item/";
const LABEL: &str = "user/-/label/";
/// Ids listed per page.
const ID_PAGE: usize = 10_000;

struct Reader {
    http: Http,
    kind: ServiceKind,
    /// Proves a change comes from the signed-in client. Some servers have none.
    token: OnceCell<String>,
}

/// One spelling for an article's id. Lists give the short form, a signed decimal; articles give
/// the long form, the same number in hexadecimal. The Old Reader's ids are not numbers and are
/// kept as they are.
fn reader_item_id(raw: &str) -> String {
    match raw.strip_prefix(LONG_ID) {
        Some(hex) if hex.len() == 16 => u64::from_str_radix(hex, 16)
            .map(|id| (id as i64).to_string())
            .unwrap_or_else(|_| hex.to_string()),
        Some(other) => other.to_string(),
        None => raw.to_string(),
    }
}

/// The long form, which every server takes.
fn reader_long_id(id: &str) -> String {
    match id.parse::<i64>() {
        Ok(number) => format!("{LONG_ID}{:016x}", number as u64),
        Err(_) => format!("{LONG_ID}{id}"),
    }
}

/// `user/-/state/…` or `user/1234/state/…`.
fn has_state(categories: &[Value], state: &str) -> bool {
    categories
        .iter()
        .filter_map(Value::as_str)
        .any(|category| category.starts_with("user/") && category.ends_with(state))
}

impl Reader {
    fn sign_in(client: Client, login: &Login) -> Result<(Self, String)> {
        // FreshRSS serves the API below its own address; take either from the user.
        let mut bases = vec![login.base_url.clone()];
        if login.kind.home().is_none() && !login.base_url.ends_with(".php") {
            let nested = format!("{}/api/greader.php", login.base_url);
            let at = usize::from(login.kind != ServiceKind::FreshRss);
            bases.insert(at, nested);
        }
        let mut failure = None;
        for base in bases {
            let mut http = Http {
                client: client.clone(),
                base: base.clone(),
                auth: Auth::None,
            };
            let request = http.request(Method::POST, "/accounts/ClientLogin").form(&[
                ("client", "Snail"),
                ("accountType", "HOSTED_OR_GOOGLE"),
                ("service", "reader"),
                ("Email", &login.username),
                ("Passwd", &login.secret),
            ]);
            match http.send(request) {
                Ok(answer) => {
                    let answer = String::from_utf8_lossy(&answer);
                    let auth = answer
                        .lines()
                        .find_map(|line| line.trim().strip_prefix("Auth="));
                    if let Some(auth) = auth {
                        http.auth = Auth::Header(
                            "Authorization",
                            format!("GoogleLogin auth={}", auth.trim()),
                        );
                        return Ok((
                            Self {
                                http,
                                kind: login.kind,
                                token: OnceCell::new(),
                            },
                            base,
                        ));
                    }
                    failure.get_or_insert_with(|| {
                        anyhow!("There is no Google Reader API at that address.")
                    });
                }
                Err(error) => {
                    // A refused password says more than an address without the API.
                    let refused = error
                        .downcast_ref::<Refused>()
                        .is_some_and(|refused| matches!(refused.status, 401 | 403));
                    if refused {
                        return Err(error);
                    }
                    failure.get_or_insert(error);
                }
            }
        }
        Err(failure.unwrap_or_else(|| anyhow!("There is no Google Reader API at that address.")))
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let mut query = query.to_vec();
        query.push(("output", "json".into()));
        self.http
            .json(Method::GET, &format!("/reader/api/0/{path}"), &query, None)
    }

    fn token(&self) -> &str {
        self.token.get_or_init(|| {
            let request = self.http.request(Method::GET, "/reader/api/0/token");
            match self.http.send(request) {
                Ok(token) => String::from_utf8_lossy(&token).trim().to_string(),
                Err(error) => {
                    log::info!("feeds: the service gave no edit token: {error}");
                    String::new()
                }
            }
        })
    }

    fn post(&self, path: &str, form: &[(&str, String)]) -> Result<Vec<u8>> {
        let mut form = form.to_vec();
        if !self.token().is_empty() {
            form.push(("T", self.token().to_string()));
        }
        self.http.send(
            self.http
                .request(Method::POST, &format!("/reader/api/0/{path}"))
                .form(&form),
        )
    }

    /// Every id in a stream, newest first.
    fn ids(&self, stream: &str, filter: &[(&str, String)]) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut query = vec![("s", stream.to_string()), ("n", ID_PAGE.to_string())];
            query.extend_from_slice(filter);
            if let Some(next) = &continuation {
                query.push(("c", next.clone()));
            }
            let page = self.get("stream/items/ids", &query)?;
            // An answer without the list is not an empty list: taking it for one would mark
            // everything read.
            ensure!(
                page["itemRefs"].is_array() || page.is_object() && page["itemRefs"].is_null(),
                "The service’s answer made no sense to Snail"
            );
            let before = ids.len();
            ids.extend(
                list(&page["itemRefs"])
                    .iter()
                    .filter_map(|item| id_of(&item["id"]))
                    .map(|id| reader_item_id(&id)),
            );
            let next = id_of(&page["continuation"]);
            if next.is_none() || next == continuation || ids.len() == before {
                return Ok(ids);
            }
            continuation = next;
        }
    }

    fn item(
        &self,
        value: &Value,
        unread: &HashSet<String>,
        starred: &HashSet<String>,
    ) -> Option<ServiceItem> {
        let id = reader_item_id(value["id"].as_str()?);
        let feed_id = text(&value["origin"]["streamId"])?;
        let link = [&value["canonical"], &value["alternate"]]
            .into_iter()
            .find_map(|links| web_url(&links[0]["href"]));
        let html = value["content"]["content"]
            .as_str()
            .or_else(|| value["summary"]["content"].as_str());
        let enclosures = list(&value["enclosure"])
            .iter()
            .filter_map(|media| {
                enclosure(
                    web_url(&media["href"]),
                    text(&media["type"]),
                    number(&media["length"]),
                )
            })
            .collect();
        let categories = list(&value["categories"]);
        Some(ServiceItem {
            // The lists are complete; the article's own categories cover a change since.
            read: !unread.contains(&id) || has_state(categories, "/state/com.google/read"),
            starred: starred.contains(&id) || has_state(categories, "/state/com.google/starred"),
            item: new_item(
                text(&value["title"]),
                text(&value["author"]),
                link,
                number(&value["published"])
                    .filter(|at| *at > 0)
                    .or_else(|| number(&value["crawlTimeMsec"]).map(|at| at / 1000)),
                html,
                enclosures,
            ),
            id,
            feed_id,
        })
    }

    fn edit_tag(&self, ids: &[String], verb: &'static str, tag: &str) -> Result<()> {
        for batch in ids.chunks(STATE_BATCH) {
            let mut form: Vec<(&str, String)> =
                batch.iter().map(|id| ("i", reader_long_id(id))).collect();
            form.push((verb, tag.to_string()));
            self.post("edit-tag", &form)?;
        }
        Ok(())
    }
}

impl FeedService for Reader {
    fn feeds(&self) -> Result<Vec<ServiceFeed>> {
        let answer = self.get("subscription/list", &[])?;
        let subscriptions = answer["subscriptions"]
            .as_array()
            .context("The service’s answer made no sense to Snail")?;
        Ok(subscriptions
            .iter()
            .filter_map(|feed| {
                let id = text(&feed["id"])?;
                let url = web_url(&feed["url"])
                    .or_else(|| id.strip_prefix("feed/").map(str::to_string))
                    .filter(|url| url.contains("://"))?;
                Some(ServiceFeed {
                    url,
                    title: text(&feed["title"]).map(|title| feeds::clean_text(&title)),
                    site_url: web_url(&feed["htmlUrl"]),
                    folders: list(&feed["categories"])
                        .iter()
                        .filter(|category| {
                            category["id"]
                                .as_str()
                                .is_none_or(|id| id.contains("/label/"))
                        })
                        .filter_map(|category| {
                            text(&category["label"]).or_else(|| {
                                let (_, label) = category["id"].as_str()?.split_once("/label/")?;
                                Some(label.to_string())
                            })
                        })
                        .map(|label| feeds::clean_text(&label))
                        // Where FreshRSS keeps feeds that are in no folder.
                        .filter(|label| {
                            self.kind != ServiceKind::FreshRss || label != "Uncategorized"
                        })
                        .collect(),
                    id,
                })
            })
            .collect())
    }

    fn pull(&self, cursor: Option<&str>, now: i64, sink: &mut dyn Sink) -> Result<Pulled> {
        let since = cursor
            .and_then(|cursor| cursor.parse::<i64>().ok())
            .unwrap_or(now - FIRST_SYNC_DAYS * 86_400);
        let unread = self.ids(READING_LIST, &[("xt", READ.to_string())])?;
        let starred = self.ids(STARRED, &[])?;
        let recent = self.ids(READING_LIST, &[("ot", since.to_string())])?;
        let state = StateLists {
            unread: unread.iter().cloned().collect(),
            starred: starred.iter().cloned().collect(),
        };
        let wanted: Vec<String> = unread.into_iter().chain(starred).chain(recent).collect();
        let more = fetch_unknown(&wanted, sink, |ids| {
            let mut form: Vec<(&str, String)> =
                ids.iter().map(|id| ("i", reader_long_id(id))).collect();
            form.push(("output", "json".into()));
            let answer: Value = serde_json::from_slice(&self.post("stream/items/contents", &form)?)
                .context("The service’s answer made no sense to Snail")?;
            let items = answer["items"]
                .as_array()
                .context("The service’s answer made no sense to Snail")?;
            Ok(items
                .iter()
                .filter_map(|item| self.item(item, &state.unread, &state.starred))
                .collect())
        })?;
        Ok(Pulled {
            state: Some(state),
            cursor: (!more).then(|| (now - OVERLAP).to_string()),
            more,
        })
    }

    fn set_read(&self, ids: &[String], read: bool) -> Result<()> {
        self.edit_tag(ids, if read { "a" } else { "r" }, READ)
    }

    fn set_starred(&self, ids: &[String], starred: bool) -> Result<()> {
        self.edit_tag(ids, if starred { "a" } else { "r" }, STARRED)
    }

    fn subscribe(&self, url: &str) -> Result<String> {
        let answer = self.post("subscription/quickadd", &[("quickadd", url.to_string())]);
        if let Ok(answer) = &answer
            && let Ok(answer) = serde_json::from_slice::<Value>(answer)
            && let Some(id) = text(&answer["streamId"])
        {
            return Ok(id);
        }
        // Already there, or a server that does not say what it made.
        if let Some(id) = find_feed(self, url)? {
            return Ok(id);
        }
        answer?;
        Err(Refused {
            status: 422,
            message: "The service couldn’t read that feed.".into(),
        }
        .into())
    }

    fn unsubscribe(&self, feed_id: &str) -> Result<()> {
        self.post(
            "subscription/edit",
            &[("ac", "unsubscribe".into()), ("s", feed_id.into())],
        )?;
        Ok(())
    }

    fn rename(&self, feed_id: &str, title: &str) -> Result<()> {
        self.post(
            "subscription/edit",
            &[
                ("ac", "edit".into()),
                ("s", feed_id.into()),
                ("t", title.into()),
            ],
        )?;
        Ok(())
    }

    fn refile(&self, feed_id: &str, from: Option<&str>, to: Option<&str>) -> Result<()> {
        let mut form = vec![("ac", "edit".to_string()), ("s", feed_id.to_string())];
        if let Some(to) = to {
            form.push(("a", format!("{LABEL}{to}")));
        }
        if let Some(from) = from {
            form.push(("r", format!("{LABEL}{from}")));
        }
        self.post("subscription/edit", &form)?;
        Ok(())
    }
}

// ----- Miniflux ------------------------------------------------------------------------------

/// The category Miniflux makes for each user. Every feed has a category there, so this one stands
/// for no folder.
const MINIFLUX_DEFAULT: &str = "All";

struct Miniflux {
    http: Http,
}

impl Miniflux {
    /// Every entry that matches `filter`, by id, noting the latest `changed_at` seen.
    fn entries(
        &self,
        filter: &[(&str, String)],
        latest: &mut i64,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        let mut after = 0;
        loop {
            let mut query = filter.to_vec();
            query.extend([
                ("order", "id".to_string()),
                ("direction", "asc".to_string()),
                ("limit", BATCH.to_string()),
                ("after_entry_id", after.to_string()),
            ]);
            let answer = self.http.json(Method::GET, "/v1/entries", &query, None)?;
            let entries = answer["entries"]
                .as_array()
                .or_else(|| answer["entries"].is_null().then_some(const { &Vec::new() }))
                .context("The service’s answer made no sense to Snail")?;
            let mut items = Vec::with_capacity(entries.len());
            for entry in entries {
                after = after.max(entry["id"].as_i64().unwrap_or_default());
                *latest = (*latest).max(epoch(&entry["changed_at"]).unwrap_or_default());
                items.extend(Self::item(entry));
            }
            let count = entries.len();
            sink.store(items)?;
            if count < BATCH {
                return Ok(());
            }
        }
    }

    fn item(entry: &Value) -> Option<ServiceItem> {
        let status = entry["status"].as_str()?;
        if status == "removed" {
            return None;
        }
        Some(ServiceItem {
            id: id_of(&entry["id"])?,
            feed_id: id_of(&entry["feed_id"])?,
            read: status == "read",
            starred: entry["starred"].as_bool().unwrap_or_default(),
            item: new_item(
                text(&entry["title"]),
                text(&entry["author"]),
                web_url(&entry["url"]),
                epoch(&entry["published_at"]),
                entry["content"].as_str(),
                list(&entry["enclosures"])
                    .iter()
                    .filter_map(|media| {
                        enclosure(
                            web_url(&media["url"]),
                            text(&media["mime_type"]),
                            number(&media["size"]),
                        )
                    })
                    .collect(),
            ),
        })
    }

    fn category(&self, folder: Option<&str>) -> Result<i64> {
        let name = folder.unwrap_or(MINIFLUX_DEFAULT);
        let categories = self.http.json(Method::GET, "/v1/categories", &[], None)?;
        let found = list(&categories)
            .iter()
            .find(|category| {
                category["title"]
                    .as_str()
                    .is_some_and(|title| title.eq_ignore_ascii_case(name))
            })
            .and_then(|category| category["id"].as_i64());
        if let Some(id) = found {
            return Ok(id);
        }
        let made = self.http.json(
            Method::POST,
            "/v1/categories",
            &[],
            Some(&json!({ "title": name })),
        )?;
        made["id"]
            .as_i64()
            .context("The service’s answer made no sense to Snail")
    }
}

impl FeedService for Miniflux {
    fn feeds(&self) -> Result<Vec<ServiceFeed>> {
        let answer = self.http.json(Method::GET, "/v1/feeds", &[], None)?;
        // A user with no feeds gets `null` from some versions.
        ensure!(
            answer.is_array() || answer.is_null(),
            "The service’s answer made no sense to Snail"
        );
        Ok(list(&answer)
            .iter()
            .filter_map(|feed| {
                Some(ServiceFeed {
                    id: id_of(&feed["id"])?,
                    url: web_url(&feed["feed_url"])?,
                    title: text(&feed["title"]),
                    site_url: web_url(&feed["site_url"]),
                    folders: text(&feed["category"]["title"])
                        .filter(|title| title != MINIFLUX_DEFAULT)
                        .into_iter()
                        .collect(),
                })
            })
            .collect())
    }

    fn pull(&self, cursor: Option<&str>, now: i64, sink: &mut dyn Sink) -> Result<Pulled> {
        // The server's own clock, read off its entries, so the two clocks need not agree.
        let since = cursor.and_then(|cursor| cursor.parse::<i64>().ok());
        let mut latest = since.unwrap_or_default();
        let filters: Vec<Vec<(&str, String)>> = match since {
            Some(since) => vec![vec![("changed_after", (since - 1).to_string())]],
            None => vec![
                vec![("status", "unread".into())],
                vec![("starred", "true".into())],
                vec![(
                    "published_after",
                    (now - FIRST_SYNC_DAYS * 86_400).to_string(),
                )],
            ],
        };
        for filter in filters {
            self.entries(&filter, &mut latest, sink)?;
        }
        Ok(Pulled {
            state: None,
            cursor: Some(if latest == 0 { now - 86_400 } else { latest }.to_string()),
            more: false,
        })
    }

    fn set_read(&self, ids: &[String], read: bool) -> Result<()> {
        let ids: Vec<i64> = ids.iter().filter_map(|id| id.parse().ok()).collect();
        for batch in ids.chunks(STATE_BATCH) {
            self.http.json(
                Method::PUT,
                "/v1/entries",
                &[],
                Some(&json!({
                    "entry_ids": batch,
                    "status": if read { "read" } else { "unread" },
                })),
            )?;
        }
        Ok(())
    }

    /// Versions before 2.3 can only flip a star, so look first.
    fn set_starred(&self, ids: &[String], starred: bool) -> Result<()> {
        for id in ids {
            let path = format!("/v1/entries/{id}");
            let entry = match self.http.json(Method::GET, &path, &[], None) {
                Ok(entry) => entry,
                // Gone from the service: nothing to star.
                Err(error)
                    if error
                        .downcast_ref::<Refused>()
                        .is_some_and(|refused| refused.status == 404) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if entry["starred"].as_bool() != Some(starred) {
                self.http
                    .json(Method::PUT, &format!("{path}/bookmark"), &[], None)?;
            }
        }
        Ok(())
    }

    fn subscribe(&self, url: &str) -> Result<String> {
        if let Some(id) = find_feed(self, url)? {
            return Ok(id);
        }
        let made = self.http.json(
            Method::POST,
            "/v1/feeds",
            &[],
            Some(&json!({ "feed_url": url, "category_id": self.category(None)? })),
        )?;
        id_of(&made["feed_id"]).context("The service’s answer made no sense to Snail")
    }

    fn unsubscribe(&self, feed_id: &str) -> Result<()> {
        self.http
            .json(Method::DELETE, &format!("/v1/feeds/{feed_id}"), &[], None)?;
        Ok(())
    }

    fn rename(&self, feed_id: &str, title: &str) -> Result<()> {
        self.http.json(
            Method::PUT,
            &format!("/v1/feeds/{feed_id}"),
            &[],
            Some(&json!({ "title": title })),
        )?;
        Ok(())
    }

    fn refile(&self, feed_id: &str, _from: Option<&str>, to: Option<&str>) -> Result<()> {
        self.http.json(
            Method::PUT,
            &format!("/v1/feeds/{feed_id}"),
            &[],
            Some(&json!({ "category_id": self.category(to)? })),
        )?;
        Ok(())
    }
}

// ----- Feedbin -------------------------------------------------------------------------------

struct Feedbin {
    http: Http,
    /// Feedbin names a feed by one id in articles and by another for renaming and unsubscribing:
    /// (feed, subscription), read once per sync.
    subscriptions: RefCell<Vec<(String, String)>>,
}

impl Feedbin {
    fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.http.json(Method::GET, path, query, None)
    }

    fn ids(&self, path: &str) -> Result<Vec<String>> {
        let answer = self.get(path, &[])?;
        let ids = answer
            .as_array()
            .context("The service’s answer made no sense to Snail")?;
        // Ids grow with time, so the newest come first.
        let mut ids: Vec<i64> = ids.iter().filter_map(Value::as_i64).collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        Ok(ids.into_iter().map(|id| id.to_string()).collect())
    }

    fn item(entry: &Value, state: &StateLists) -> Option<ServiceItem> {
        let id = id_of(&entry["id"])?;
        let media = &entry["enclosure"];
        Some(ServiceItem {
            feed_id: id_of(&entry["feed_id"])?,
            read: !state.unread.contains(&id),
            starred: state.starred.contains(&id),
            item: new_item(
                text(&entry["title"]),
                text(&entry["author"]),
                web_url(&entry["url"]),
                epoch(&entry["published"]).or_else(|| epoch(&entry["created_at"])),
                entry["content"]
                    .as_str()
                    .or_else(|| entry["summary"].as_str()),
                enclosure(
                    web_url(&media["enclosure_url"]),
                    text(&media["enclosure_type"]),
                    number(&media["enclosure_length"]),
                )
                .into_iter()
                .collect(),
            ),
            id,
        })
    }

    fn change(&self, path: &str, name: &str, ids: &[String]) -> Result<()> {
        let ids: Vec<i64> = ids.iter().filter_map(|id| id.parse().ok()).collect();
        for batch in ids.chunks(STATE_BATCH) {
            self.http
                .json(Method::POST, path, &[], Some(&json!({ name: batch })))?;
        }
        Ok(())
    }

    fn subscription(&self, feed_id: &str) -> Result<String> {
        if self.subscriptions.borrow().is_empty() {
            self.feeds()?;
        }
        self.subscriptions
            .borrow()
            .iter()
            .find(|(feed, _)| feed == feed_id)
            .map(|(_, subscription)| subscription.clone())
            .ok_or_else(|| {
                Refused {
                    status: 404,
                    message: "The service no longer has that feed.".into(),
                }
                .into()
            })
    }
}

impl FeedService for Feedbin {
    fn feeds(&self) -> Result<Vec<ServiceFeed>> {
        let answer = self.get("/v2/subscriptions.json", &[])?;
        let subscriptions = answer
            .as_array()
            .context("The service’s answer made no sense to Snail")?;
        let taggings = self.get("/v2/taggings.json", &[])?;
        *self.subscriptions.borrow_mut() = subscriptions
            .iter()
            .filter_map(|feed| Some((id_of(&feed["feed_id"])?, id_of(&feed["id"])?)))
            .collect();
        Ok(subscriptions
            .iter()
            .filter_map(|feed| {
                let id = id_of(&feed["feed_id"])?;
                Some(ServiceFeed {
                    url: web_url(&feed["feed_url"])?,
                    title: text(&feed["title"]),
                    site_url: web_url(&feed["site_url"]),
                    folders: list(&taggings)
                        .iter()
                        .filter(|tagging| id_of(&tagging["feed_id"]).as_ref() == Some(&id))
                        .filter_map(|tagging| text(&tagging["name"]))
                        .collect(),
                    id,
                })
            })
            .collect())
    }

    fn pull(&self, cursor: Option<&str>, now: i64, sink: &mut dyn Sink) -> Result<Pulled> {
        let since = cursor
            .and_then(|cursor| cursor.parse::<i64>().ok())
            .unwrap_or(now - FIRST_SYNC_DAYS * 86_400);
        let state = StateLists {
            unread: self.ids("/v2/unread_entries.json")?.into_iter().collect(),
            starred: self.ids("/v2/starred_entries.json")?.into_iter().collect(),
        };
        let since = chrono::DateTime::from_timestamp(since, 0)
            .unwrap_or_default()
            .format("%Y-%m-%dT%H:%M:%S.000000Z")
            .to_string();
        // Recent articles, read ones too. Whatever is unread or starred beyond this many pages is
        // asked for by id below.
        for page in 1..=MAX_ARTICLES / BATCH {
            let answer = self.get(
                "/v2/entries.json",
                &[
                    ("since", since.clone()),
                    ("page", page.to_string()),
                    ("per_page", BATCH.to_string()),
                    ("include_enclosure", "true".into()),
                ],
            );
            // Past the last page there is nothing, not an empty page.
            let answer = match answer {
                Err(error)
                    if page > 1
                        && error
                            .downcast_ref::<Refused>()
                            .is_some_and(|refused| refused.status == 404) =>
                {
                    break;
                }
                answer => answer?,
            };
            let entries = answer
                .as_array()
                .context("The service’s answer made no sense to Snail")?;
            let items = entries.iter().filter_map(|entry| Self::item(entry, &state));
            sink.store(items.collect())?;
            if entries.len() < BATCH {
                break;
            }
        }
        let mut wanted: Vec<&String> = state.unread.iter().chain(&state.starred).collect();
        wanted.sort_unstable_by_key(|id| std::cmp::Reverse(id.parse::<i64>().unwrap_or_default()));
        let wanted: Vec<String> = wanted.into_iter().cloned().collect();
        let more = fetch_unknown(&wanted, sink, |ids| {
            let answer = self.get(
                "/v2/entries.json",
                &[("ids", ids.join(",")), ("include_enclosure", "true".into())],
            )?;
            let entries = answer
                .as_array()
                .context("The service’s answer made no sense to Snail")?;
            Ok(entries
                .iter()
                .filter_map(|entry| Self::item(entry, &state))
                .collect())
        })?;
        Ok(Pulled {
            state: Some(state),
            cursor: (!more).then(|| (now - OVERLAP).to_string()),
            more,
        })
    }

    fn set_read(&self, ids: &[String], read: bool) -> Result<()> {
        let path = if read {
            "/v2/unread_entries/delete.json"
        } else {
            "/v2/unread_entries.json"
        };
        self.change(path, "unread_entries", ids)
    }

    fn set_starred(&self, ids: &[String], starred: bool) -> Result<()> {
        let path = if starred {
            "/v2/starred_entries.json"
        } else {
            "/v2/starred_entries/delete.json"
        };
        self.change(path, "starred_entries", ids)
    }

    fn subscribe(&self, url: &str) -> Result<String> {
        let made = self.http.json(
            Method::POST,
            "/v2/subscriptions.json",
            &[],
            Some(&json!({ "feed_url": url })),
        );
        self.subscriptions.borrow_mut().clear();
        if let Ok(made) = &made
            && let Some(id) = id_of(&made["feed_id"])
        {
            return Ok(id);
        }
        // 302: already subscribed.
        if let Some(id) = find_feed(self, url)? {
            return Ok(id);
        }
        match made {
            // 300: the address offers several feeds, so it is not a feed itself.
            Err(error)
                if error
                    .downcast_ref::<Refused>()
                    .is_none_or(|refused| !(300..400).contains(&refused.status)) =>
            {
                Err(error)
            }
            _ => Err(Refused {
                status: 422,
                message: "The service couldn’t read that feed.".into(),
            }
            .into()),
        }
    }

    fn unsubscribe(&self, feed_id: &str) -> Result<()> {
        let id = self.subscription(feed_id)?;
        self.http.json(
            Method::DELETE,
            &format!("/v2/subscriptions/{id}.json"),
            &[],
            None,
        )?;
        Ok(())
    }

    fn rename(&self, feed_id: &str, title: &str) -> Result<()> {
        let id = self.subscription(feed_id)?;
        self.http.json(
            Method::POST,
            &format!("/v2/subscriptions/{id}/update.json"),
            &[],
            Some(&json!({ "title": title })),
        )?;
        Ok(())
    }

    fn refile(&self, feed_id: &str, from: Option<&str>, to: Option<&str>) -> Result<()> {
        let feed: i64 = match feed_id.parse() {
            Ok(feed) => feed,
            Err(_) => bail!("{feed_id} is not a Feedbin feed"),
        };
        if let Some(to) = to {
            self.http.json(
                Method::POST,
                "/v2/taggings.json",
                &[],
                Some(&json!({ "feed_id": feed, "name": to })),
            )?;
        }
        if let Some(from) = from.filter(|from| Some(*from) != to) {
            let taggings = self.get("/v2/taggings.json", &[])?;
            for tagging in list(&taggings) {
                if tagging["feed_id"].as_i64() == Some(feed)
                    && tagging["name"].as_str() == Some(from)
                    && let Some(id) = id_of(&tagging["id"])
                {
                    self.http.json(
                        Method::DELETE,
                        &format!("/v2/taggings/{id}.json"),
                        &[],
                        None,
                    )?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_ids_have_one_spelling() {
        let long = "tag:google.com,2005:reader/item/00000000148b9369";
        assert_eq!(reader_item_id(long), "344691561");
        assert_eq!(reader_long_id("344691561"), long);
        // Negative numbers fill the top half of the range.
        let high = "tag:google.com,2005:reader/item/fffffffffffffffe";
        assert_eq!(reader_item_id(high), "-2");
        assert_eq!(reader_long_id("-2"), high);
        // The Old Reader's are not numbers.
        let old = "tag:google.com,2005:reader/item/5157d9a1e4b0f5a2c3d4e5f6";
        assert_eq!(reader_item_id(old), "5157d9a1e4b0f5a2c3d4e5f6");
        assert_eq!(reader_long_id("5157d9a1e4b0f5a2c3d4e5f6"), old);
    }

    #[test]
    fn addresses_are_https_unless_on_the_users_own_network() {
        assert_eq!(normalize_base(" rss.test/ ").unwrap(), "https://rss.test");
        assert_eq!(
            normalize_base("http://192.168.1.4:8080").unwrap(),
            "http://192.168.1.4:8080"
        );
        assert!(normalize_base("http://1.1.1.1").is_err());
        assert!(normalize_base("https://me:secret@rss.test").is_err());
        assert!(normalize_base("").is_err());
        assert!(normalize_base("ftp://rss.test").is_err());
    }
}
