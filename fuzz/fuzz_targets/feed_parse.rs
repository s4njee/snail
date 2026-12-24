//! Feeds and the pages around them (backlogv2 S3.3, backlog-rss R11.4): RSS, Atom, RDF and JSON
//! Feed, OPML, feed discovery and article extraction.

#![no_main]

use libfuzzer_sys::fuzz_target;
use snail_core::feeds::{self, content, discover, extract, opml};

const URL: &str = "https://feeds.example/dir/feed.xml";
const NOW: i64 = 1_764_806_400;

/// `feeds::parse` turns this panic in feed-rs's XML reader into an error. Any other stops the run.
const HANDLED: &str = "set_encoding() called after prefix buffer was drained";

fn stop_on_new_panics() {
    let stop = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !info
            .payload_as_str()
            .is_some_and(|text| text.contains(HANDLED))
        {
            stop(info);
        }
    }));
}

fuzz_target!(init: stop_on_new_panics(), |data: &[u8]| {
    if let Ok(feed) = feeds::parse(data, URL, NOW) {
        for item in &feed.items {
            for url in item.link.iter().chain(&item.thumbnail_url) {
                assert!(url.starts_with("http"), "{url}");
            }
            assert!(item.enclosures.iter().all(|one| one.url.starts_with("http")));
            if let Some(html) = item.body_html() {
                let html = content::prepare_article_html(html, item.link.as_deref());
                let _ = content::first_image(&html, Some(URL));
                let _ = content::summary_line(&html, 200);
            }
        }
    }
    if let Ok(list) = opml::parse(data) {
        // What Snail exports, Snail reads back.
        let again = opml::parse(opml::write("Fuzz", &list).as_bytes()).expect("our own OPML");
        assert_eq!(again.len(), list.len());
    }
    let page = extract::decode_page(data, None);
    let _ = discover::looks_like_feed(data);
    let _ = discover::feed_links(&page, URL);
    let _ = discover::normalize_input(&page);
    let _ = content::prepare_article_html(&page, Some(URL));
    let _ = content::plain_text(&page);
    let _ = extract::extract(&page, URL);
});
