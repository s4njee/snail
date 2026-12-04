//! The bundled default feeds and directory still work (backlog-rss R2.9).
//!
//! Reaches the network, so it is ignored by default; run it before a release:
//!
//! ```sh
//! cargo test -p snail-services --test feed_defaults -- --ignored --nocapture
//! ```
//!
//! It fails when a feed is gone, redirects permanently (update the URL), or stops parsing, so a
//! dead default is caught here rather than by users. The offline tests below check the files'
//! shape on every run.

use snail_core::feeds::opml;
use snail_services::feeds::{Fetcher, parse_directory};

const DEFAULTS: &str = include_str!("../../snail/assets/feeds/defaults.opml");
const DIRECTORY: &str = include_str!("../../snail/assets/feeds/directory.json");

fn every_url() -> Vec<(String, String)> {
    let mut urls: Vec<(String, String)> = opml::parse(DEFAULTS.as_bytes())
        .unwrap()
        .into_iter()
        .map(|feed| (feed.title.unwrap_or_default(), feed.xml_url))
        .collect();
    for topic in parse_directory(DIRECTORY).unwrap().topics {
        for feed in topic.feeds {
            if !urls.iter().any(|(_, url)| *url == feed.url) {
                urls.push((feed.title, feed.url));
            }
        }
    }
    urls
}

#[test]
fn the_defaults_are_bbc_and_nyt_in_a_news_folder() {
    let defaults = opml::parse(DEFAULTS.as_bytes()).unwrap();
    assert!(
        defaults
            .iter()
            .all(|feed| feed.folder.as_deref() == Some("News"))
    );
    assert!(
        defaults
            .iter()
            .any(|feed| feed.xml_url.contains("feeds.bbci.co.uk"))
    );
    assert!(
        defaults
            .iter()
            .any(|feed| feed.xml_url.contains("rss.nytimes.com"))
    );
    assert!(
        defaults
            .iter()
            .all(|feed| feed.xml_url.starts_with("https://"))
    );
}

#[test]
fn the_directory_lists_the_defaults_first_under_world_news() {
    let directory = parse_directory(DIRECTORY).unwrap();
    let world = &directory.topics[0];
    assert_eq!(world.name, "World news");
    let defaults = opml::parse(DEFAULTS.as_bytes()).unwrap();
    for (index, feed) in defaults.iter().enumerate() {
        assert_eq!(
            world.feeds[index].url, feed.xml_url,
            "R2.8: defaults top World news"
        );
    }
    for topic in &directory.topics {
        for feed in &topic.feeds {
            assert!(feed.url.starts_with("https://"), "{}", feed.url);
            assert!(
                matches!(feed.content.as_str(), "full" | "summary"),
                "{}",
                feed.title
            );
            if feed.url.contains("nytimes.com") {
                assert!(feed.paywall, "{} is paywalled", feed.title);
            }
        }
    }
}

#[test]
#[ignore = "reaches the network: run before a release"]
fn every_default_and_directory_feed_is_live() {
    let fetcher = Fetcher::new().unwrap();
    let now = chrono::Utc::now().timestamp();
    let mut failures = Vec::new();
    for (title, url) in every_url() {
        let outcome = fetcher
            .get(
                &url,
                None,
                None,
                "application/rss+xml, application/atom+xml, */*;q=0.5",
            )
            .map_err(|error| error.to_string())
            .and_then(|response| {
                if let Some(moved) = &response.moved_to {
                    return Err(format!("moved permanently to {moved}: update the URL"));
                }
                if !(200..300).contains(&response.status) {
                    return Err(format!("HTTP {}", response.status));
                }
                let feed = snail_core::feeds::parse(&response.body, &response.final_url, now)
                    .map_err(|error| error.to_string())?;
                if feed.items.is_empty() {
                    return Err("no items".into());
                }
                Ok(feed.items.len())
            });
        match outcome {
            Ok(items) => eprintln!("ok    {items:>3} items  {title}  {url}"),
            Err(error) => {
                eprintln!("FAIL  {title}  {url}: {error}");
                failures.push(format!("{title} ({url}): {error}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "dead or moved feeds:\n{}",
        failures.join("\n")
    );
}
