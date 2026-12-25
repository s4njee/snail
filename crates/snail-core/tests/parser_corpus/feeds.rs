use super::{check_snapshot, every_truncation, files};
use snail_core::feeds::{self, ParsedFeed, ParsedItem, content, discover, opml};

const NOW: i64 = 1_764_806_400; // 2025-12-04 00:00:00 UTC
const URL: &str = "https://feeds.example/dir/feed.xml";

fn describe(feed: &ParsedFeed) -> String {
    let mut out = String::new();
    let mut line = |indent: &str, name: &str, value: Option<String>| {
        if let Some(value) = value {
            out.push_str(&format!("{indent}{name}: {value}\n"));
        }
    };
    let date = |epoch: i64| {
        chrono::DateTime::from_timestamp(epoch, 0)
            .unwrap()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    };
    let quoted = |text: &Option<String>| text.as_ref().map(|text| format!("{text:?}"));
    line("", "title", quoted(&feed.title));
    line("", "site", feed.site_url.clone());
    line("", "description", quoted(&feed.description));
    line("", "icon", feed.icon_url.clone());
    if feed.hints != Default::default() {
        line("", "hints", Some(format!("{:?}", feed.hints)));
    }
    for item in &feed.items {
        // A made-up key is a hash: that it is one matters, and `made_up_keys_…` checks the rest.
        let key = match item.key.starts_with("snail:") {
            true => "(made up)".to_string(),
            false => format!("{:?}", item.key),
        };
        line("- ", "key", Some(key));
        line("  ", "title", quoted(&item.title));
        line("  ", "author", quoted(&item.author));
        line("  ", "link", item.link.clone());
        line("  ", "published", item.published.map(date));
        line("  ", "updated", item.updated.map(date));
        line("  ", "summary", quoted(&item.summary_html));
        line("  ", "content", quoted(&item.content_html));
        line("  ", "thumbnail", item.thumbnail_url.clone());
        for enclosure in &item.enclosures {
            line("  ", "enclosure", Some(format!("{enclosure:?}")));
        }
    }
    out
}

#[test]
fn every_feed_parses_to_its_snapshot() {
    let files = files("feeds");
    assert!(files.len() >= 50);
    let sections: Vec<(String, String)> = files
        .iter()
        .map(|(name, bytes)| {
            let text = match feeds::parse(bytes, URL, NOW) {
                Ok(feed) => describe(&feed),
                Err(error) => format!("error: {error}\n"),
            };
            (name.clone(), text)
        })
        .collect();
    check_snapshot("feeds.snap", &sections);
}

#[test]
fn what_reaches_the_reader_is_safe_to_show_and_sort() {
    for (name, bytes) in files("feeds") {
        let Ok(feed) = feeds::parse(&bytes, URL, NOW) else {
            continue;
        };
        let web = |url: &Option<String>| url.as_ref().is_none_or(|url| url.starts_with("http"));
        assert!(web(&feed.site_url) && web(&feed.icon_url), "{name}");
        let mut keys = std::collections::HashSet::new();
        for item in &feed.items {
            assert!(keys.insert(&item.key), "{name}: two items share a key");
            assert!(web(&item.link) && web(&item.thumbnail_url), "{name}");
            for enclosure in &item.enclosures {
                assert!(enclosure.url.starts_with("http"), "{name}: {enclosure:?}");
            }
            for date in [item.published, item.updated].into_iter().flatten() {
                assert!((788_918_400..=NOW + 2 * 86_400).contains(&date), "{name}");
            }
        }
    }
}

/// An item with no id must get the same made-up key on every fetch, or it is new every time.
#[test]
fn made_up_keys_are_the_same_on_every_fetch() {
    let keys = |bytes: &[u8]| -> Option<Vec<String>> {
        let feed = feeds::parse(bytes, URL, NOW).ok()?;
        Some(
            feed.items
                .into_iter()
                .map(|item: ParsedItem| item.key)
                .collect(),
        )
    };
    for (name, bytes) in files("feeds") {
        assert_eq!(keys(&bytes), keys(&bytes), "{name}");
    }
}

#[test]
fn a_feed_cut_off_anywhere_is_an_error_or_a_shorter_feed() {
    for (_, bytes) in files("feeds") {
        every_truncation(&bytes, |part| {
            let _ = feeds::parse(part, URL, NOW);
            let _ = opml::parse(part);
            let _ = discover::looks_like_feed(part);
            let text = String::from_utf8_lossy(part);
            let _ = discover::feed_links(&text, URL);
            let _ = content::prepare_article_html(&text, Some(URL));
            let _ = content::first_image(&text, Some(URL));
        });
    }
}

// ----- hostile input (R11.4) ---------------------------------------------------------------

/// Ten levels of ten: ten billion "lol"s to a parser that expands them.
#[test]
fn billion_laughs_is_not_expanded() {
    let mut entities = String::from("<!ENTITY lol0 \"lol\">");
    for level in 1..=10 {
        let inner = format!("&lol{};", level - 1).repeat(10);
        entities.push_str(&format!("<!ENTITY lol{level} \"{inner}\">"));
    }
    for body in [
        "<rss version=\"2.0\"><channel><title>&lol10;</title><item><guid>1</guid><title>&lol10;</title><description>&lol10;</description></item></channel></rss>",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>&lol10;</title><id>x</id><entry><id>1</id><title>&lol10;</title><content type=\"html\">&lol10;</content></entry></feed>",
        "<opml><body><outline text=\"&lol10;\" xmlUrl=\"https://x.example/&lol10;\"/></body></opml>",
    ] {
        let xml = format!("<?xml version=\"1.0\"?><!DOCTYPE lolz [{entities}]>{body}");
        if let Ok(feed) = feeds::parse(xml.as_bytes(), URL, NOW) {
            let shown = describe(&feed);
            assert!(!shown.contains("lollol"), "{shown}");
            assert!(shown.len() < 1000, "{} bytes", shown.len());
        }
        for feed in opml::parse(xml.as_bytes()).unwrap_or_default() {
            assert!(!feed.xml_url.contains("lollol"), "{feed:?}");
        }
    }
}

#[test]
fn external_entities_are_not_read() {
    let secret = std::env::temp_dir().join(format!("snail-xxe-{}", std::process::id()));
    std::fs::write(&secret, "TOP-SECRET").unwrap();
    let url = url::Url::from_file_path(&secret).unwrap();
    for body in [
        "<rss version=\"2.0\"><channel><title>&xxe;</title><item><guid>1</guid><title>&xxe;</title><description>&xxe; %param;</description></item></channel></rss>",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>&xxe;</title><id>x</id><entry><id>1</id><title>&xxe;</title><summary>&xxe;</summary></entry></feed>",
        "<opml><body><outline text=\"&xxe;\" xmlUrl=\"https://x.example/&xxe;\"/></body></opml>",
    ] {
        let xml = format!(
            "<?xml version=\"1.0\"?><!DOCTYPE r [<!ENTITY xxe SYSTEM \"{url}\"><!ENTITY % param SYSTEM \"{url}\"> %param;]>{body}"
        );
        if let Ok(feed) = feeds::parse(xml.as_bytes(), URL, NOW) {
            assert!(!describe(&feed).contains("TOP-SECRET"));
        }
        for feed in opml::parse(xml.as_bytes()).unwrap_or_default() {
            assert!(!format!("{feed:?}").contains("TOP-SECRET"));
        }
    }
    std::fs::remove_file(secret).unwrap();
}

/// Nesting that a parser calling itself for each level could run out of stack on, which stops
/// the whole app. The small stack stands in for a worker thread's.
#[test]
fn deep_nesting_does_not_exhaust_the_stack() {
    let deep = |open: &str, close: &str| format!("{}{}", open.repeat(50_000), close.repeat(50_000));
    let documents = [
        format!(
            "<rss version=\"2.0\"><channel><title>x</title><item><guid>1</guid><description>{}</description></item></channel></rss>",
            deep("<b>", "</b>")
        ),
        format!(
            "<rss version=\"2.0\"><channel><title>x</title>{}</channel></rss>",
            deep("<x>", "</x>")
        ),
        format!(
            "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>x</title><id>x</id><entry><id>1</id><title>x</title><content type=\"xhtml\"><div xmlns=\"http://www.w3.org/1999/xhtml\">{}</div></content></entry></feed>",
            deep("<b>", "</b>")
        ),
        format!(
            "<rss version=\"2.0\" xmlns:media=\"http://search.yahoo.com/mrss/\"><channel><title>x</title><item><guid>1</guid>{}</item></channel></rss>",
            deep("<media:group>", "</media:group>")
        ),
        format!(
            "<opml><body>{}</body></opml>",
            deep("<outline text=\"x\">", "</outline>")
        ),
        format!(
            "{{\"version\":\"https://jsonfeed.org/version/1\",\"title\":\"x\",\"items\":[],\"x\":{}}}",
            deep("[", "]")
        ),
    ];
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(move || {
            for document in documents {
                let _ = feeds::parse(document.as_bytes(), URL, NOW);
                let _ = opml::parse(document.as_bytes());
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// A second XML declaration, far enough in, makes feed-rs's reader panic.
#[test]
fn a_change_of_encoding_part_way_is_an_error() {
    let xml = format!(
        "<rss version=\"2.0\"><channel><title>x</title>{}<?xml version=\"1.0\" encoding=\"iso-8859-1\"?></channel></rss>",
        "<!-- padding -->".repeat(2_000)
    );
    assert!(feeds::parse(xml.as_bytes(), URL, NOW).is_err());
}

/// The encoding is looked for in bytes that may not be text at all.
#[test]
fn a_mangled_encoding_declaration_is_an_error() {
    let xml = b"<?xml version=\"1.0\"]encoding=\xb5\xb5\"UTF-8\"?><feed><title>x</title></feed>";
    assert!(feeds::parse(xml, URL, NOW).is_err());
}

/// Only the first half megabyte of a page with no `</head>` is searched. The cut must not fall
/// inside a character.
#[test]
fn a_long_page_without_a_head_is_searched_for_feeds() {
    for padding in 0..3 {
        let page = format!(
            "{}<link rel=\"alternate\" type=\"application/rss+xml\" href=\"/rss\">{}",
            " ".repeat(padding),
            "€".repeat(200 * 1024)
        );
        assert_eq!(discover::feed_links(&page, URL).len(), 1);
    }
}
