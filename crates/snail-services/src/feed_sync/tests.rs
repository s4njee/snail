//! Whole passes against small in-process servers that keep state, one per API, and (ignored) the
//! same round trip against a real server.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use snail_core::store::{FeedItemQuery, FeedScope, NewFeed, Store};

use super::*;
use crate::secrets::MemoryStore;

const NOW: i64 = 1_764_806_400;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&snail_core::paths::Paths {
        config: dir.path().join("config"),
        cache: dir.path().join("cache"),
        log: dir.path().join("log"),
    })
    .unwrap();
    (dir, store)
}

/// What a service holds. Item 1 is unread, 2 starred and read, 3 read and recent.
#[derive(Default)]
struct Service {
    /// Feed id: address, title, folder.
    feeds: BTreeMap<i64, (String, String, Option<String>)>,
    /// Item id: feed.
    items: BTreeMap<i64, i64>,
    unread: BTreeSet<i64>,
    starred: BTreeSet<i64>,
    log: Vec<String>,
    /// Answer every request with this status.
    broken: Option<u16>,
}

fn service() -> Arc<Mutex<Service>> {
    let mut service = Service::default();
    service.feeds.insert(
        10,
        (
            "https://a.test/feed".into(),
            "A".into(),
            Some("News".into()),
        ),
    );
    service
        .feeds
        .insert(11, ("https://b.test/feed".into(), "B".into(), None));
    service.items.extend([(1, 10), (2, 10), (3, 11)]);
    service.unread.insert(1);
    service.starred.insert(2);
    Arc::new(Mutex::new(service))
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    head: String,
    body: String,
}

impl Request {
    fn all(&self, name: &str) -> Vec<String> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .into_owned()
            .chain(self.query.iter().cloned())
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value)
            .collect()
    }

    fn one(&self, name: &str) -> Option<String> {
        self.all(name).into_iter().next()
    }
}

fn serve(
    state: Arc<Mutex<Service>>,
    answer: fn(&mut Service, &Request) -> (u16, String),
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let mut words = head.split(' ');
            let method = words.next().unwrap_or_default().to_string();
            let target = words.next().unwrap_or_default().to_string();
            let url = url::Url::parse(&format!("http://x{target}")).unwrap();
            let request = Request {
                method,
                path: url.path().to_string(),
                query: url.query_pairs().into_owned().collect(),
                head,
                body: String::from_utf8(body).unwrap(),
            };
            let (status, text) = {
                let mut state = state.lock().unwrap();
                state
                    .log
                    .push(format!("{} {}", request.method, request.path));
                match state.broken {
                    Some(status) => (status, String::new()),
                    None => answer(&mut state, &request),
                }
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                )
                .as_bytes(),
            );
        }
    });
    base
}

fn title(id: i64) -> String {
    format!("Article {id}")
}

// ----- a Google Reader server ----------------------------------------------------------------

fn reader(service: &mut Service, request: &Request) -> (u16, String) {
    // Served below the address the user gives, as FreshRSS does.
    let Some(path) = request.path.strip_prefix("/api/greader.php") else {
        return (404, "not here".into());
    };
    if path == "/accounts/ClientLogin" {
        return if request.one("Email").as_deref() == Some("ana")
            && request.one("Passwd").as_deref() == Some("secret")
        {
            (200, "SID=x\nLSID=null\nAuth=ana/token\n".into())
        } else {
            (401, "Error=BadAuthentication".into())
        };
    }
    if !request.head.contains("GoogleLogin auth=ana/token") {
        return (401, String::new());
    }
    let path = path.strip_prefix("/reader/api/0/").unwrap();
    if request.method == "POST" && request.one("T").as_deref() != Some("edit-token") {
        return (400, "no token".into());
    }
    let number =
        |id: &str| -> i64 { i64::from_str_radix(id.rsplit('/').next().unwrap(), 16).unwrap() };
    let feed_of = |stream: &str| -> i64 { stream.strip_prefix("feed/").unwrap().parse().unwrap() };
    let label = |tag: &str| tag.strip_prefix("user/-/label/").unwrap().to_string();
    let answer = match path {
        "token" => return (200, "edit-token\n".into()),
        "subscription/list" => json!({
            "subscriptions": service.feeds.iter().map(|(id, (url, title, folder))| json!({
                "id": format!("feed/{id}"), "url": url, "title": title,
                "categories": [{
                    "id": format!("user/-/label/{}", folder.as_deref().unwrap_or("Uncategorized")),
                    "label": folder.as_deref().unwrap_or("Uncategorized"),
                }],
            })).collect::<Vec<_>>()
        }),
        "stream/items/ids" => {
            let ids: Vec<i64> = if request.one("s").unwrap().ends_with("starred") {
                service.starred.iter().copied().collect()
            } else if request.one("xt").is_some() {
                service.unread.iter().copied().collect()
            } else {
                service.items.keys().copied().collect()
            };
            // One id a page, to cross pages.
            let from: usize = request.one("c").map_or(0, |c| c.parse().unwrap());
            let mut page = json!({
                "itemRefs": ids.iter().skip(from).take(1)
                    .map(|id| json!({ "id": id.to_string() })).collect::<Vec<_>>()
            });
            if from + 1 < ids.len() {
                page["continuation"] = json!((from + 1).to_string());
            }
            page
        }
        "stream/items/contents" => json!({
            "items": request.all("i").iter().map(|id| number(id))
                .filter_map(|id| Some((id, service.items.get(&id)?)))
                .map(|(id, feed)| json!({
                    "id": format!("tag:google.com,2005:reader/item/{id:016x}"),
                    "title": format!("Article&nbsp;{id}"),
                    "published": NOW - id,
                    "canonical": [{ "href": format!("https://site.test/{id}") }],
                    "summary": { "content": format!("<p>Body {id}</p>") },
                    "origin": { "streamId": format!("feed/{feed}") },
                    "categories": ["user/-/state/com.google/reading-list"],
                    "enclosure": [
                        { "href": "https://site.test/a.mp3", "type": "audio/mpeg", "length": "12" },
                        { "href": "https://site.test/a.jpg", "type": "image/jpeg" },
                    ],
                })).collect::<Vec<_>>()
        }),
        "edit-tag" => {
            for id in request.all("i").iter().map(|id| number(id)) {
                for (tag, add) in [("a", true), ("r", false)] {
                    match request.one(tag).as_deref() {
                        Some("user/-/state/com.google/read") if add => {
                            service.unread.remove(&id);
                        }
                        Some("user/-/state/com.google/read") => {
                            service.unread.insert(id);
                        }
                        Some("user/-/state/com.google/starred") if add => {
                            service.starred.insert(id);
                        }
                        Some("user/-/state/com.google/starred") => {
                            service.starred.remove(&id);
                        }
                        _ => {}
                    }
                }
            }
            return (200, "OK".into());
        }
        "subscription/quickadd" => {
            let id = service.feeds.keys().max().unwrap() + 1;
            let url = request.one("quickadd").unwrap();
            if url.contains("refused") {
                return (400, String::new());
            }
            service.feeds.insert(id, (url, format!("Feed {id}"), None));
            json!({ "numResults": 1, "streamId": format!("feed/{id}") })
        }
        "subscription/edit" => {
            let id = feed_of(&request.one("s").unwrap());
            if request.one("ac").as_deref() == Some("unsubscribe") {
                service.feeds.remove(&id);
            } else {
                let feed = service.feeds.get_mut(&id).unwrap();
                if let Some(title) = request.one("t") {
                    feed.1 = title;
                }
                if request.one("r").map(|tag| label(&tag)) == feed.2 {
                    feed.2 = None;
                }
                if let Some(tag) = request.one("a") {
                    feed.2 = Some(label(&tag));
                }
            }
            return (200, "OK".into());
        }
        other => panic!("unexpected {other}"),
    };
    (200, answer.to_string())
}

// ----- a Feedbin server ----------------------------------------------------------------------

fn feedbin(service: &mut Service, request: &Request) -> (u16, String) {
    // ana:secret
    if !request.head.contains("Basic YW5hOnNlY3JldA==") {
        return (401, String::new());
    }
    let body: Value = serde_json::from_str(&request.body).unwrap_or_default();
    let ids = |name: &str| -> Vec<i64> {
        body[name]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_i64().unwrap())
            .collect()
    };
    let subscription = |id: i64, feed: &(String, String, Option<String>)| json!({ "id": id + 500, "feed_id": id, "title": feed.1, "feed_url": feed.0 });
    let last = request
        .path
        .trim_end_matches(".json")
        .split('/')
        .find_map(|part| part.parse::<i64>().ok());
    let answer = match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v2/authentication.json") => return (200, String::new()),
        ("GET", "/v2/subscriptions.json") => service
            .feeds
            .iter()
            .map(|(id, feed)| subscription(*id, feed))
            .collect::<Value>(),
        ("GET", "/v2/taggings.json") => service
            .feeds
            .iter()
            .filter_map(|(id, feed)| {
                Some(json!({ "id": id + 900, "feed_id": id, "name": feed.2.as_ref()? }))
            })
            .collect(),
        ("GET", "/v2/unread_entries.json") => json!(service.unread),
        ("GET", "/v2/starred_entries.json") => json!(service.starred),
        ("GET", "/v2/entries.json") => {
            let wanted: Vec<i64> = match request.one("ids") {
                Some(ids) => ids.split(',').map(|id| id.parse().unwrap()).collect(),
                None => {
                    assert!(request.one("since").unwrap().ends_with(".000000Z"));
                    vec![3]
                }
            };
            wanted
                .iter()
                .filter_map(|id| {
                    Some(json!({
                        "id": id, "feed_id": service.items.get(id)?, "title": title(*id),
                        "url": format!("https://site.test/{id}"),
                        "content": format!("<p>Body {id}</p>"),
                        "published": "2025-12-03T10:00:00.000000Z",
                        "enclosure": {
                            "enclosure_url": "https://site.test/a.mp3",
                            "enclosure_type": "audio/mpeg",
                            "enclosure_length": "12",
                        },
                    }))
                })
                .collect()
        }
        ("POST", "/v2/unread_entries.json") => {
            service.unread.extend(ids("unread_entries"));
            json!([])
        }
        ("POST", "/v2/unread_entries/delete.json") => {
            for id in ids("unread_entries") {
                service.unread.remove(&id);
            }
            json!([])
        }
        ("POST", "/v2/starred_entries.json") => {
            service.starred.extend(ids("starred_entries"));
            json!([])
        }
        ("POST", "/v2/starred_entries/delete.json") => {
            for id in ids("starred_entries") {
                service.starred.remove(&id);
            }
            json!([])
        }
        ("POST", "/v2/subscriptions.json") => {
            let url = body["feed_url"].as_str().unwrap().to_string();
            if url.contains("refused") {
                return (404, String::new());
            }
            let id = service.feeds.keys().max().unwrap() + 1;
            service.feeds.insert(id, (url, format!("Feed {id}"), None));
            return (201, subscription(id, &service.feeds[&id]).to_string());
        }
        ("POST", path) if path.ends_with("/update.json") => {
            service.feeds.get_mut(&(last.unwrap() - 500)).unwrap().1 =
                body["title"].as_str().unwrap().into();
            json!({})
        }
        ("DELETE", path) if path.starts_with("/v2/subscriptions/") => {
            service.feeds.remove(&(last.unwrap() - 500));
            return (204, String::new());
        }
        ("POST", "/v2/taggings.json") => {
            let id = body["feed_id"].as_i64().unwrap();
            // One tag a feed is all this server keeps, so the old one goes here.
            service.feeds.get_mut(&id).unwrap().2 = Some(body["name"].as_str().unwrap().into());
            return (201, json!({ "id": id + 900 }).to_string());
        }
        ("DELETE", path) if path.starts_with("/v2/taggings/") => {
            service.feeds.get_mut(&(last.unwrap() - 900)).unwrap().2 = None;
            return (204, String::new());
        }
        other => panic!("unexpected {other:?}"),
    };
    (200, answer.to_string())
}

// ----- the round trip ------------------------------------------------------------------------

fn rows(store: &Store) -> Vec<(String, bool, bool)> {
    let mut rows: Vec<_> = store
        .feed_items(&FeedItemQuery::new(FeedScope::All), 1_000)
        .unwrap()
        .into_iter()
        .map(|row| (row.title.unwrap(), row.read, row.starred))
        .collect();
    rows.sort();
    rows
}

fn item(store: &Store, title: &str) -> i64 {
    store
        .feed_items(&FeedItemQuery::new(FeedScope::All), 1_000)
        .unwrap()
        .into_iter()
        .find(|row| row.title.as_deref() == Some(title))
        .unwrap()
        .id
}

fn login(kind: ServiceKind, base: &str) -> Login {
    Login {
        kind,
        base_url: base.into(),
        username: "ana".into(),
        secret: "secret".into(),
    }
}

fn round_trip(kind: ServiceKind, answer: fn(&mut Service, &Request) -> (u16, String)) {
    let state = service();
    let base = serve(state.clone(), answer);
    let (_dir, store) = store();
    let secrets = MemoryStore::default();
    let mine = store
        .insert_feed(
            &NewFeed {
                url: "https://mine.test/feed".into(),
                title: Some("Mine".into()),
                folder: Some("Own".into()),
                ..Default::default()
            },
            NOW,
        )
        .unwrap()
        .0;

    let mut wrong = login(kind, &base);
    wrong.secret = "wrong".into();
    let error = connect_at(&store, &secrets, wrong, false, NOW)
        .err()
        .unwrap();
    assert!(error.to_string().contains("refused"), "{error}");
    assert!(store.feed_service().unwrap().is_none());

    let report = connect_at(&store, &secrets, login(kind, &base), true, NOW).unwrap();
    assert_eq!(report.error, None);
    assert_eq!(
        report
            .feeds
            .iter()
            .map(|feed| feed.new_items)
            .sum::<usize>(),
        3
    );
    assert_eq!(
        rows(&store),
        [
            (title(1), false, false),
            (title(2), true, true),
            (title(3), true, false),
        ]
    );
    let detail = store.feed_item(item(&store, &title(1))).unwrap().unwrap();
    assert!(detail.body_html.unwrap().contains("Body 1"));
    assert_eq!(detail.enclosures.len(), 1, "the podcast, not the picture");
    // The feed only Snail had went along, with its name and folder.
    assert_eq!(
        state.lock().unwrap().feeds[&12],
        (
            "https://mine.test/feed".into(),
            "Mine".into(),
            Some("Own".into())
        )
    );
    assert!(store.feed(mine).unwrap().unwrap().from_service);
    let folders: Vec<String> = store
        .feed_folders()
        .unwrap()
        .into_iter()
        .map(|folder| folder.name)
        .collect();
    assert_eq!(folders, ["Own", "News"], "no folder for feeds in none");

    // Read here and starred here, then read there.
    store
        .set_feed_items_read(&[item(&store, &title(1))], true, NOW)
        .unwrap();
    store
        .set_feed_items_read(&[item(&store, &title(3))], false, NOW)
        .unwrap();
    store
        .set_feed_item_starred(item(&store, &title(2)), false)
        .unwrap();
    store
        .set_feed_item_starred(item(&store, &title(1)), true)
        .unwrap();
    push(&store, &secrets);
    {
        let mut state = state.lock().unwrap();
        assert_eq!(state.unread, BTreeSet::from([3]));
        assert_eq!(state.starred, BTreeSet::from([1]));
        state.unread = BTreeSet::from([2, 4]);
        state.items.insert(4, 11);
    }
    assert!(
        sync_due(&store, &secrets, &Connection::new(&|| true), NOW + 60).is_none(),
        "not due yet"
    );
    let later = NOW + SYNC_EVERY;
    let report = sync_due(&store, &secrets, &Connection::new(&|| true), later).unwrap();
    assert_eq!(report.error, None);
    assert_eq!(report.feeds.len(), 1);
    assert_eq!(
        rows(&store),
        [
            (title(1), true, true),
            (title(2), false, false),
            (title(3), true, false),
            (title(4), false, false),
        ]
    );

    // Offline: the change waits, and the trouble shows.
    state.lock().unwrap().broken = Some(503);
    store
        .set_feed_items_read(&[item(&store, &title(4))], true, later)
        .unwrap();
    push(&store, &secrets);
    let report = sync_due(
        &store,
        &secrets,
        &Connection::new(&|| true),
        later + SYNC_EVERY,
    )
    .unwrap();
    assert!(report.error.is_some());
    let shown = status(&store).unwrap().unwrap();
    assert_eq!((shown.waiting, shown.error), (1, report.error));
    assert_eq!(shown.last_sync_at, Some(later));

    // Back: it goes, along with a rename, a move out of a folder and an unsubscribe.
    state.lock().unwrap().broken = None;
    let feeds = store.feeds().unwrap();
    let a = feeds.iter().find(|feed| feed.title == "A").unwrap().id;
    let b = feeds.iter().find(|feed| feed.title == "B").unwrap().id;
    store.set_feed_folder(a, None).unwrap();
    store.delete_feed(b, later).unwrap();
    let own = store
        .feed_folders()
        .unwrap()
        .iter()
        .find(|folder| folder.name == "Own")
        .unwrap()
        .id;
    store.rename_feed_folder(own, "Moved").unwrap();
    store.make_feed_service_due().unwrap();
    let report = sync_due(
        &store,
        &secrets,
        &Connection::new(&|| true),
        later + SYNC_EVERY + 1,
    )
    .unwrap();
    assert_eq!(report.error, None);
    {
        let state = state.lock().unwrap();
        assert_eq!(state.unread, BTreeSet::from([2]));
        assert_eq!(state.feeds[&10].2, None);
        assert!(!state.feeds.contains_key(&11));
        assert_eq!(state.feeds[&12].2.as_deref(), Some("Moved"));
    }
    assert_eq!(status(&store).unwrap().unwrap().waiting, 0);

    // A feed the service cannot read stays here, and is asked about only so often.
    let refused = store
        .insert_feed(
            &NewFeed {
                url: "https://refused.test/feed".into(),
                ..Default::default()
            },
            NOW,
        )
        .unwrap()
        .0;
    store.queue_service_subscriptions(&[refused]).unwrap();
    for _ in 0..5 {
        push(&store, &secrets);
    }
    assert_eq!(status(&store).unwrap().unwrap().waiting, 0);
    assert!(!store.feed(refused).unwrap().unwrap().from_service);

    disconnect(&store, &secrets).unwrap();
    assert_eq!(status(&store).unwrap(), None);
    assert_eq!(secrets.get(SECRET).unwrap(), None);
    assert_eq!(store.feeds().unwrap().len(), 3);
}

#[test]
fn a_google_reader_server_and_snail_stay_in_step() {
    round_trip(ServiceKind::FreshRss, reader);
}

#[test]
fn feedbin_and_snail_stay_in_step() {
    round_trip(ServiceKind::Feedbin, feedbin);
}

#[test]
fn a_wrong_answer_never_marks_everything_read() {
    fn nonsense(service: &mut Service, request: &Request) -> (u16, String) {
        if request.path.ends_with("stream/items/ids") && service.broken.is_none() {
            return (200, "[]".into());
        }
        reader(service, request)
    }
    let state = service();
    let (_dir, store) = store();
    let secrets = MemoryStore::default();
    let base = serve(state.clone(), nonsense);
    let report = connect_at(
        &store,
        &secrets,
        login(ServiceKind::FreshRss, &base),
        false,
        NOW,
    )
    .unwrap();
    assert!(report.error.is_some());
    assert!(rows(&store).is_empty());
}

/// Against a real server, given as `kind|address|username|password`: connects, changes the state
/// of one article and back, and compares. Uses the account's own articles; point it at a test one.
#[test]
#[ignore = "needs SNAIL_TEST_FEED_SERVICE"]
fn a_real_service_round_trip() {
    let given = std::env::var("SNAIL_TEST_FEED_SERVICE").unwrap();
    let parts: Vec<&str> = given.split('|').collect();
    let login = Login {
        kind: ServiceKind::parse(parts[0]).unwrap(),
        base_url: parts[1].into(),
        username: parts[2].into(),
        secret: parts[3].into(),
    };
    let now = chrono::Utc::now().timestamp();
    let (_one, here) = store();
    let (_two, phone) = store();
    let (keys, phone_keys) = (MemoryStore::default(), MemoryStore::default());
    let sync = |store: &Store, keys: &MemoryStore| {
        store.make_feed_service_due().unwrap();
        let report = sync_due(
            store,
            keys,
            &Connection::new(&|| true),
            chrono::Utc::now().timestamp(),
        )
        .unwrap();
        assert_eq!(report.error, None);
        report
    };
    for (store, keys) in [(&here, &keys), (&phone, &phone_keys)] {
        let report = connect(store, keys, login.clone(), false, now).unwrap();
        assert_eq!(report.error, None);
    }
    let before = rows(&here);
    println!("{} article(s): {before:?}", before.len());
    assert!(!before.is_empty());
    assert_eq!(before, rows(&phone));

    // Changed here, seen on the phone; then changed back there, seen here.
    let (name, read, starred) = before[0].clone();
    let id = item(&here, &name);
    here.set_feed_items_read(&[id], !read, now).unwrap();
    here.set_feed_item_starred(id, !starred).unwrap();
    push(&here, &keys);
    assert!(here.feed_service_ops().unwrap().is_empty());
    sync(&phone, &phone_keys);
    assert_eq!(rows(&phone)[0], (name.clone(), !read, !starred));
    let id = item(&phone, &name);
    phone.set_feed_items_read(&[id], read, now).unwrap();
    phone.set_feed_item_starred(id, starred).unwrap();
    // Renaming and filing.
    let feed = phone.feeds().unwrap()[0].clone();
    let folder = phone.ensure_feed_folder("Snail test").unwrap();
    phone.set_feed_folder(feed.id, Some(folder)).unwrap();
    push(&phone, &phone_keys);
    assert!(phone.feed_service_ops().unwrap().is_empty());
    sync(&here, &keys);
    assert_eq!(rows(&here), before);
    // Some servers give every feed a folder, so look at this feed's own.
    let folder_of = |store: &Store| {
        let row = store.feeds().unwrap();
        let row = row.iter().find(|row| row.url == feed.url).unwrap();
        store
            .feed_folders()
            .unwrap()
            .into_iter()
            .find(|folder| Some(folder.id) == row.folder_id)
            .map(|folder| folder.name)
    };
    assert_eq!(folder_of(&here).as_deref(), Some("Snail test"));
    phone.set_feed_folder(feed.id, feed.folder_id).unwrap();
    push(&phone, &phone_keys);
    sync(&here, &keys);
    assert_ne!(folder_of(&here).as_deref(), Some("Snail test"));

    // Unsubscribe and subscribe again, when the server can reach the feed.
    here.delete_feed(here.feeds().unwrap()[0].id, now).unwrap();
    push(&here, &keys);
    sync(&phone, &phone_keys);
    assert_eq!(phone.feeds().unwrap().len(), here.feeds().unwrap().len());
    let (added, _) = here
        .insert_feed(
            &NewFeed {
                url: feed.url.clone(),
                ..Default::default()
            },
            now,
        )
        .unwrap();
    here.queue_service_subscriptions(&[added]).unwrap();
    push(&here, &keys);
    assert!(here.feed(added).unwrap().unwrap().from_service);
    sync(&phone, &phone_keys);
    assert!(phone.feeds().unwrap().iter().any(|row| row.url == feed.url));
}
