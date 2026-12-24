//! Backlog R11.3: with 1,000 feeds and 200,000 articles, switching feeds shows the list within
//! 50 ms.
//!
//! ```sh
//! SNAIL_R11_BENCH=target/r11-bench \
//!     cargo test --release -p snail-core --test r11_bench -- --ignored --nocapture
//! ```
//!
//! The store is generated on the first run and reused afterwards; without `SNAIL_R11_BENCH` it is
//! temporary. To scroll the same list in the app, open it with
//! `SNAIL_CONFIG_DIR=…/config SNAIL_CACHE_DIR=…/cache SNAIL_NO_SYNC=1 SNAIL_OVERLAY=1
//! SNAIL_OPEN_FEEDS=1`. The full refresh of 1,000 feeds is in snail-services'
//! `tests/r11_refresh.rs`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use snail_core::paths::Paths;
use snail_core::store::{FeedItemQuery, FeedScope, NewFeed, NewFeedItem, Store};

const FEEDS: usize = 1_000;
const ITEMS_PER_FEED: usize = 200;
const FOLDERS: usize = 20;
/// The rows the Feeds list asks for (`feeds_view.rs`).
const LIST_LIMIT: u32 = 2_000;
const BUDGET: Duration = Duration::from_millis(50);
const NOW: i64 = 1_790_000_000;

fn generate(store: &Store) {
    let started = Instant::now();
    for feed in 0..FEEDS {
        let (id, _) = store
            .insert_feed(
                &NewFeed {
                    url: format!("https://feed{feed}.example.com/rss"),
                    title: Some(format!("Feed {feed}")),
                    folder: Some(format!("Folder {}", feed % FOLDERS)),
                    ..Default::default()
                },
                NOW,
            )
            .unwrap();
        let items: Vec<NewFeedItem> = (0..ITEMS_PER_FEED)
            .map(|item| NewFeedItem {
                key: format!("{feed}-{item}"),
                title: Some(format!("Article {item} of feed {feed}")),
                author: Some(format!("Author {}", item % 7)),
                link: Some(format!("https://feed{feed}.example.com/{item}")),
                // Every feed publishes over the same 200 days.
                published: Some(NOW - item as i64 * 86_400 - feed as i64 * 60),
                body_html: Some(format!(
                    "<p>Story {item} from feed {feed}.</p><p>{}</p>",
                    "The quick brown fox jumps over the lazy dog. ".repeat(12 + item % 20)
                )),
                ..Default::default()
            })
            .collect();
        store.apply_feed_items(id, &items, NOW).unwrap();
        // Two articles in three have been read.
        let read: Vec<i64> = store
            .unread_feed_item_ids(FeedScope::Feed(id), None)
            .unwrap()
            .into_iter()
            .filter(|id| id % 3 != 0)
            .collect();
        store.set_feed_items_read(&read, true, NOW).unwrap();
    }
    eprintln!("generated in {:.1} s", started.elapsed().as_secs_f64());
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn switching_feeds_fits_the_budget_at_scale() {
    let keep = std::env::var_os("SNAIL_R11_BENCH").map(PathBuf::from);
    let dir = keep.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("snail-r11-bench-{}", std::process::id()))
    });
    let store = Store::open(&Paths {
        config: dir.join("config"),
        cache: dir.join("cache"),
        log: dir.join("log"),
    })
    .unwrap();
    if store.feeds().unwrap().is_empty() {
        generate(&store);
    }
    let feeds = store.feeds().unwrap();
    let folders = store.feed_folders().unwrap();
    assert_eq!(feeds.len(), FEEDS);
    assert_eq!(
        store.feed_item_count().unwrap(),
        (FEEDS * ITEMS_PER_FEED) as i64
    );

    let mut over = Vec::new();
    let mut time = |name: &str, budget: Option<Duration>, work: &dyn Fn(usize) -> usize| {
        let mut rows = 0;
        let mut times = Vec::new();
        // Twenty rounds, or fewer of something slow.
        while times.len() < 20 && times.iter().sum::<Duration>() < Duration::from_secs(3) {
            let started = Instant::now();
            rows = work(times.len());
            times.push(started.elapsed());
        }
        times.sort();
        let slowest = times[times.len() - 1];
        println!(
            "{name:<34} {rows:>6} rows  p50 {:>7.1} ms  slowest {:>7.1} ms",
            times[times.len() / 2].as_secs_f64() * 1000.0,
            slowest.as_secs_f64() * 1000.0
        );
        if budget.is_some_and(|budget| times[times.len() / 2] > budget) {
            over.push(name.to_string());
        }
    };
    let list = |scope, unread_only, limit| {
        let query = FeedItemQuery {
            unread_only,
            ..FeedItemQuery::new(scope)
        };
        store.feed_items(&query, limit).unwrap().len()
    };
    // A different feed each time, so no round finds the last one's pages in SQLite's cache.
    let feed = |round: usize| FeedScope::Feed(feeds[round * 47 % FEEDS].id);
    let folder = |round: usize| FeedScope::Folder(folders[round % folders.len()].id);
    let today = FeedScope::Today {
        since: NOW - 86_400,
    };
    time("one feed", Some(BUDGET), &|round| {
        list(feed(round), false, LIST_LIMIT)
    });
    time("one feed, unread only", Some(BUDGET), &|round| {
        list(feed(round), true, LIST_LIMIT)
    });
    time("a folder of 50 feeds", Some(BUDGET), &|round| {
        list(folder(round), false, LIST_LIMIT)
    });
    time("Today", Some(BUDGET), &|_| list(today, false, LIST_LIMIT));
    time("All Unread", Some(BUDGET), &|_| {
        list(FeedScope::AllUnread, true, LIST_LIMIT)
    });
    // Not switching feeds, but the same view waits for them.
    time("sources with unread counts", None, &|_| {
        store.feeds().unwrap().len()
    });
    time("Today, unread and starred counts", None, &|_| {
        store.feed_counts(NOW - 86_400).unwrap();
        1
    });
    time("search, one word", None, &|round| {
        let query = FeedItemQuery {
            terms: vec![format!("{}", round * 47 % FEEDS)],
            ..FeedItemQuery::new(FeedScope::All)
        };
        store.feed_items(&query, LIST_LIMIT).unwrap().len()
    });
    drop(store);
    if keep.is_none() {
        let _ = std::fs::remove_dir_all(dir);
    }
    assert!(over.is_empty(), "over {BUDGET:?}: {}", over.join(", "));
}
