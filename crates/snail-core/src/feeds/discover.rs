//! Finding a site's feed from its address (R2.1, R2.2).
//!
//! Three steps, cheapest first: a known site's feed URL worked out from the address alone; the
//! page's own `<link rel="alternate">` tags; then a few common paths.

use url::Url;

/// A feed a page advertises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedLink {
    pub url: String,
    pub title: Option<String>,
}

/// Normalize what the user typed: `example.com` and `feed://example.com/rss` become https URLs.
pub fn normalize_input(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() || input.contains(char::is_whitespace) {
        return None;
    }
    let input = input
        .strip_prefix("feed:https://")
        .map(|rest| format!("https://{rest}"))
        .or_else(|| {
            input
                .strip_prefix("feed:http://")
                .map(|rest| format!("http://{rest}"))
        })
        .or_else(|| {
            input
                .strip_prefix("feeds://")
                .map(|rest| format!("https://{rest}"))
        })
        .or_else(|| {
            input
                .strip_prefix("feed://")
                .map(|rest| format!("https://{rest}"))
        })
        .unwrap_or_else(|| input.to_string());
    let with_scheme = if input.contains("://") {
        input
    } else {
        format!("https://{input}")
    };
    let url = Url::parse(&with_scheme).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|h| h.contains('.')))
        .then(|| url.to_string())
}

/// The address in a `feed:` or `feeds:` link that another app asked Snail to open (R2.6).
pub fn subscribe_link(link: &str) -> Option<String> {
    let (scheme, _) = link.split_once(':')?;
    if !["feed", "feeds"]
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
    {
        return None;
    }
    normalize_input(&format!(
        "{}{}",
        scheme.to_ascii_lowercase(),
        &link[scheme.len()..]
    ))
}

/// The feed URL for well-known sites, from the address alone (R2.2). `None` when the site is
/// not one of them, or when its feed can only be found from the page (a YouTube `@handle`).
pub fn site_feed(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str()?.trim_start_matches("www.").to_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segments| segments.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    match (host.as_str(), segments.as_slice()) {
        ("youtube.com" | "m.youtube.com", ["channel", id, ..]) => Some(format!(
            "https://www.youtube.com/feeds/videos.xml?channel_id={id}"
        )),
        ("youtube.com" | "m.youtube.com", ["playlist"]) => parsed
            .query_pairs()
            .find(|(key, _)| key == "list")
            .map(|(_, id)| format!("https://www.youtube.com/feeds/videos.xml?playlist_id={id}")),
        ("reddit.com" | "old.reddit.com", ["r", name, ..]) => {
            Some(format!("https://www.reddit.com/r/{name}/.rss"))
        }
        ("reddit.com" | "old.reddit.com", ["u" | "user", name, ..]) => {
            Some(format!("https://www.reddit.com/user/{name}/.rss"))
        }
        ("github.com", [owner, repo]) | ("github.com", [owner, repo, "releases"]) => {
            Some(format!("https://github.com/{owner}/{repo}/releases.atom"))
        }
        ("github.com", [owner, repo, "commits", ..]) => {
            Some(format!("https://github.com/{owner}/{repo}/commits.atom"))
        }
        ("bsky.app", ["profile", name, ..]) => Some(format!("https://bsky.app/profile/{name}/rss")),
        // Mastodon (and compatible) profiles: https://host/@name has a feed at /@name.rss.
        (host, [profile])
            if !host.ends_with("youtube.com")
                && profile.starts_with('@')
                && profile.len() > 1
                && !profile.contains('.') =>
        {
            Some(format!("https://{host}/{profile}.rss"))
        }
        _ => None,
    }
}

/// Every feed a page advertises in `<link rel="alternate">`, resolved against `page_url`.
pub fn feed_links(html: &str, page_url: &str) -> Vec<FeedLink> {
    let base = Url::parse(page_url).ok();
    let mut links = Vec::new();
    for tag in link_tags(html) {
        let rel = attr(tag, "rel").unwrap_or_default().to_ascii_lowercase();
        if !rel.split_whitespace().any(|word| word == "alternate") {
            continue;
        }
        let kind = attr(tag, "type").unwrap_or_default().to_ascii_lowercase();
        let is_feed = matches!(
            kind.trim(),
            "application/rss+xml"
                | "application/atom+xml"
                | "application/feed+json"
                | "application/json"
                | "application/rdf+xml"
                | "text/xml"
                | "application/xml"
        );
        if !is_feed {
            continue;
        }
        // Comment feeds are rarely what someone subscribing to a site wants.
        let title = attr(tag, "title").map(|title| super::clean_text(&title));
        let Some(href) = attr(tag, "href") else {
            continue;
        };
        let Some(url) = super::resolve(&super::content::decode_entities(&href), base.as_ref())
        else {
            continue;
        };
        if links.iter().any(|link: &FeedLink| link.url == url) {
            continue;
        }
        links.push(FeedLink { url, title });
    }
    // Put comment feeds last.
    links.sort_by_key(|link| {
        link.title
            .as_deref()
            .is_some_and(|title| title.to_lowercase().contains("comments"))
    });
    links
}

/// The `<link>` tags in a page's head. Pages can be large and only the head matters.
fn link_tags(html: &str) -> Vec<&str> {
    let lower = html.to_ascii_lowercase();
    let mut head_end = lower.find("</head").unwrap_or(lower.len().min(512 * 1024));
    while !lower.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tags = Vec::new();
    let mut from = 0;
    while let Some(found) = lower[from..head_end].find("<link") {
        let start = from + found;
        let Some(end) = lower[start..head_end].find('>') else {
            break;
        };
        from = start + end + 1;
        tags.push(&html[start..from]);
    }
    tags
}

/// The icons a page names, best first for a small square: the smallest that is at least 32
/// pixels, then a touch icon, then the rest. SVG icons are left out, since Snail's picture
/// decoder has none (backlog-rss R4.1).
pub fn icon_links(html: &str, page_url: &str) -> Vec<String> {
    let base = Url::parse(page_url).ok();
    let mut found: Vec<(u32, String)> = Vec::new();
    for tag in link_tags(html) {
        let rel = attr(tag, "rel").unwrap_or_default().to_ascii_lowercase();
        let touch = rel.contains("apple-touch-icon");
        if !touch && !rel.split_whitespace().any(|word| word == "icon") {
            continue;
        }
        let kind = attr(tag, "type").unwrap_or_default().to_ascii_lowercase();
        let Some(url) = attr(tag, "href").and_then(|href| {
            super::resolve(&super::content::decode_entities(&href), base.as_ref())
        }) else {
            continue;
        };
        let path = url.split(['?', '#']).next().unwrap_or_default();
        if kind.contains("svg") || path.to_ascii_lowercase().ends_with(".svg") {
            continue;
        }
        let size = attr(tag, "sizes")
            .unwrap_or_default()
            .split(['x', 'X', ' '])
            .next()
            .and_then(|size| size.parse::<u32>().ok());
        let rank = match size {
            Some(size) if size >= 32 => size,
            _ if touch => 180,
            Some(size) => 2_000 - size,
            None => 1_000,
        };
        if !found.iter().any(|(_, seen)| *seen == url) {
            found.push((rank, url));
        }
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, url)| url).collect()
}

/// Common feed locations to try when a page advertises none.
pub fn candidate_paths(page_url: &str) -> Vec<String> {
    let Ok(base) = Url::parse(page_url) else {
        return Vec::new();
    };
    [
        "/feed",
        "/rss.xml",
        "/atom.xml",
        "/index.xml",
        "/feed.xml",
        "/rss",
        "/feed.json",
    ]
    .iter()
    .filter_map(|path| base.join(path).ok())
    .map(|url| url.to_string())
    .collect()
}

/// Whether a response body looks like a feed rather than a page, without parsing it all.
pub fn looks_like_feed(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(2048)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with('{') {
        return text.contains("jsonfeed.org");
    }
    text.contains("<rss") || text.contains("<feed") || text.contains("<rdf:rdf")
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(name) {
        let at = from + found;
        from = at + name.len();
        if !lower[..at].ends_with(|ch: char| ch.is_ascii_whitespace()) {
            continue;
        }
        let rest = lower[at + name.len()..].trim_start();
        if !rest.starts_with('=') {
            continue;
        }
        let value_at = lower.len() - rest.len() + 1;
        let value = tag[value_at..].trim_start();
        return match value.chars().next()? {
            quote @ ('"' | '\'') => value[1..]
                .find(quote)
                .map(|end| value[1..1 + end].to_string()),
            _ => Some(
                value
                    .split(|ch: char| ch.is_ascii_whitespace() || ch == '>' || ch == '/')
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            ),
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_come_best_first_without_svg() {
        let html = r#"<head><link rel="icon" href="/i.svg" type="image/svg+xml">
            <link rel="shortcut icon" href="/favicon.ico">
            <link rel="apple-touch-icon" href="/touch.png">
            <link rel="icon" sizes="16x16" href="16.png">
            <link rel="icon" sizes="192x192" href="/192.png">
            <link rel="icon" sizes="32x32" href="//cdn.test/32.png?a=1&amp;b=2">
            <link rel="mask-icon" href="/mask.png"></head>"#;
        assert_eq!(
            icon_links(html, "https://site.test/blog/"),
            [
                "https://cdn.test/32.png?a=1&b=2",
                "https://site.test/touch.png",
                "https://site.test/192.png",
                "https://site.test/favicon.ico",
                "https://site.test/blog/16.png",
            ]
        );
    }

    #[test]
    fn typed_addresses_are_normalized() {
        assert_eq!(
            normalize_input("bbc.co.uk").as_deref(),
            Some("https://bbc.co.uk/")
        );
        assert_eq!(
            normalize_input("feed://example.com/rss").as_deref(),
            Some("https://example.com/rss")
        );
        assert_eq!(
            normalize_input("feed:https://example.com/a").as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(normalize_input("not a url"), None);
        assert_eq!(normalize_input("localhost"), None);
        assert_eq!(normalize_input("ftp://example.com"), None);
    }

    #[test]
    fn subscribe_links_carry_only_web_addresses() {
        assert_eq!(
            subscribe_link("FEED://example.com/rss").as_deref(),
            Some("https://example.com/rss")
        );
        assert_eq!(
            subscribe_link("feed:https://example.com/rss").as_deref(),
            Some("https://example.com/rss")
        );
        assert_eq!(
            subscribe_link("feeds://example.com/rss").as_deref(),
            Some("https://example.com/rss")
        );
        assert_eq!(subscribe_link("https://example.com/rss"), None);
        assert_eq!(subscribe_link("feed:file:///etc/passwd"), None);
        assert_eq!(subscribe_link("feed://localhost/rss"), None);
    }

    #[test]
    fn well_known_sites_map_to_their_feeds() {
        assert_eq!(
            site_feed("https://www.youtube.com/channel/UC123").as_deref(),
            Some("https://www.youtube.com/feeds/videos.xml?channel_id=UC123")
        );
        assert_eq!(
            site_feed("https://www.youtube.com/playlist?list=PL9").as_deref(),
            Some("https://www.youtube.com/feeds/videos.xml?playlist_id=PL9")
        );
        assert_eq!(
            site_feed("https://www.reddit.com/r/rust/").as_deref(),
            Some("https://www.reddit.com/r/rust/.rss")
        );
        assert_eq!(
            site_feed("https://github.com/rust-lang/rust").as_deref(),
            Some("https://github.com/rust-lang/rust/releases.atom")
        );
        assert_eq!(
            site_feed("https://mastodon.social/@Gargron").as_deref(),
            Some("https://mastodon.social/@Gargron.rss")
        );
        for page in [
            "https://bsky.app/profile/alice.bsky.social",
            "https://bsky.app/profile/alice.bsky.social/post/3k",
            "https://bsky.app/profile/alice.bsky.social/rss",
        ] {
            assert_eq!(
                site_feed(page).as_deref(),
                Some("https://bsky.app/profile/alice.bsky.social/rss")
            );
        }
        // A YouTube handle's channel id is only on its page: discovery reads it from there.
        assert_eq!(site_feed("https://www.youtube.com/@handle"), None);
        assert_eq!(site_feed("https://example.com/blog"), None);
    }

    #[test]
    fn pages_advertise_their_feeds_in_the_head() {
        let html = r#"<html><head><title>x</title>
<link rel="stylesheet" href="/a.css">
<link rel="alternate" type="application/rss+xml" title="Comments" href="/comments/feed">
<link rel="alternate" type="application/rss+xml" title="Posts &amp; news" href="/feed">
<LINK REL=alternate TYPE="application/atom+xml" HREF="https://example.com/atom.xml">
<link rel="alternate" hreflang="fr" href="/fr/">
</head><body><link rel="alternate" type="application/rss+xml" href="/ignored"></body></html>"#;
        let links = feed_links(html, "https://example.com/blog/");
        let urls: Vec<&str> = links.iter().map(|link| link.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://example.com/feed",
                "https://example.com/atom.xml",
                "https://example.com/comments/feed"
            ]
        );
        assert_eq!(links[0].title.as_deref(), Some("Posts & news"));
    }

    #[test]
    fn feeds_are_told_apart_from_pages() {
        assert!(looks_like_feed(
            b"<?xml version=\"1.0\"?><rss version=\"2.0\">"
        ));
        assert!(looks_like_feed(
            b"\xef\xbb\xbf<feed xmlns=\"http://www.w3.org/2005/Atom\">"
        ));
        assert!(looks_like_feed(
            br#"{"version":"https://jsonfeed.org/version/1.1"}"#
        ));
        assert!(!looks_like_feed(b"<!doctype html><html>"));
        assert_eq!(
            candidate_paths("https://example.com/blog/x")[0],
            "https://example.com/feed"
        );
    }
}
