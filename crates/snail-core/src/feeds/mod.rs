//! Feeds: RSS, Atom and JSON Feed subscriptions (backlog-rss.md).
//!
//! Everything here is pure: parsing, discovery, OPML, item identity and the fetch schedule take
//! bytes and times and return values, so they are tested without a network. Fetching lives in
//! `snail_services::feeds`, storage in `store::feeds`.
//!
//! The module is `feeds`, never `rss`: `crates/snail/src/rss.rs` is the resident-memory sampler.

pub mod content;
pub mod discover;
pub mod extract;
pub mod opml;
mod repair;
pub mod schedule;

use anyhow::{Result, anyhow};
use url::Url;

pub use schedule::ScheduleHints;

/// One fetched feed, in Snail's own shape (whatever the format was).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedFeed {
    pub title: Option<String>,
    /// The site the feed belongs to (its `alternate` link).
    pub site_url: Option<String>,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    pub hints: ScheduleHints,
    pub items: Vec<ParsedItem>,
}

/// One article, episode or post.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedItem {
    /// Stable identity within its feed (R1.3): the feed's own id, else a hash of link and title.
    pub key: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub link: Option<String>,
    pub published: Option<i64>,
    pub updated: Option<i64>,
    /// The short form, as HTML (RSS `description`, Atom `summary`).
    pub summary_html: Option<String>,
    /// The full form, as HTML (`content:encoded`, Atom `content`), when the feed sends it.
    pub content_html: Option<String>,
    pub thumbnail_url: Option<String>,
    pub enclosures: Vec<Enclosure>,
}

impl ParsedItem {
    /// The body the reader shows: full content when there is any, else the summary.
    pub fn body_html(&self) -> Option<&str> {
        self.content_html
            .as_deref()
            .filter(|html| !html.trim().is_empty())
            .or(self.summary_html.as_deref())
            .filter(|html| !html.trim().is_empty())
    }
}

/// Audio or video attached to an item (podcasts, R8.1).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Enclosure {
    pub url: String,
    pub mime: Option<String>,
    pub length: Option<u64>,
    pub duration_secs: Option<u64>,
}

/// Dates before this are a feed's placeholder ("1970-01-01"), not a real publication date.
const EARLIEST_PLAUSIBLE: i64 = 788_918_400; // 1995-01-01
/// A date this far ahead of the fetch is a time-zone mistake; it is clamped to the fetch time.
const FUTURE_SLACK: i64 = 2 * 86_400;

/// Parse a feed document. `feed_url` resolves relative links (R3.6); `now` replaces dates that are
/// missing or implausible, so nothing ever sorts as 1970.
pub fn parse(bytes: &[u8], feed_url: &str, now: i64) -> Result<ParsedFeed> {
    let base = Url::parse(feed_url).ok();
    let parser = feed_rs::parser::Builder::new()
        .base_uri(Some(feed_url))
        .id_generator(stable_id)
        .sanitize_content(false)
        .build();
    let bytes = &*repair::episode_lengths(bytes);
    let feed = read(&parser, bytes)
        .or_else(|error| match repair::rejected(bytes) {
            Some(repaired) => read(&parser, &repaired).map_err(|_| error),
            None => Err(error),
        })
        .map_err(|error| anyhow!("not a feed: {error}"))?;
    let is_json = feed.feed_type == feed_rs::model::FeedType::JSON;
    let is_atom = feed.feed_type == feed_rs::model::FeedType::Atom;
    let hints = schedule::hints_from_xml(bytes, feed.ttl);

    let site_url = alternate(&feed.links, base.as_ref());
    let icon_url = feed
        .icon
        .as_ref()
        .or(feed.logo.as_ref())
        .map(|image| image.uri.clone())
        .and_then(|uri| resolve(&uri, base.as_ref()));
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::with_capacity(feed.entries.len());
    for mut entry in feed.entries {
        if entry.id.is_empty() {
            entry.id = content_id(&entry);
        }
        // A feed that repeats an item within one document keeps the first copy (R3.6).
        if !seen.insert(entry.id.clone()) {
            continue;
        }
        let entry_base = entry
            .base
            .as_deref()
            .and_then(|value| resolve(value, base.as_ref()))
            .and_then(|value| Url::parse(&value).ok())
            .or_else(|| base.clone());
        // An RSS item may give its address only as a permalink `guid`.
        let link = alternate(&entry.links, entry_base.as_ref()).or_else(|| {
            (!is_json && !is_atom)
                .then(|| resolve(&entry.id, None))
                .flatten()
        });
        let published = entry.published.as_ref().map(epoch).and_then(plausible);
        let updated = entry.updated.as_ref().map(epoch).and_then(plausible);
        let clamp = |value: i64| {
            if value > now + FUTURE_SLACK {
                now
            } else {
                value
            }
        };
        let summary_html = entry.summary.map(|text| text_as_html(&text));
        let content_html = entry.content.and_then(|content| {
            let body = content.body.filter(|body| !body.trim().is_empty())?;
            // JSON Feed's `content_text` is plain text. RSS and Atom bodies marked plain are
            // so often HTML that they are read as it.
            let plain = is_json && content.content_type.essence().to_string() == "text/plain";
            Some(if plain {
                content::escape_html(&body)
            } else {
                body
            })
        });
        let mut thumbnail_url = None;
        let mut enclosures = Vec::new();
        for media in &entry.media {
            if thumbnail_url.is_none() {
                thumbnail_url = media
                    .thumbnails
                    .first()
                    .map(|thumbnail| thumbnail.image.uri.clone());
            }
            for content in &media.content {
                let Some(url) = &content.url else { continue };
                let mime = content.content_type.as_ref().map(|mime| mime.to_string());
                // `medium="image"` is not kept by the parser, so untyped media with a size or an
                // image file name is taken as a picture (The New York Times sends these).
                let is_image = match mime.as_deref() {
                    Some(mime) => mime.starts_with("image/"),
                    None => {
                        ((content.width.is_some() || content.height.is_some())
                            && content.duration.is_none())
                            || has_image_extension(url.path())
                    }
                };
                if is_image {
                    if thumbnail_url.is_none() {
                        thumbnail_url = Some(url.to_string());
                    }
                    continue;
                }
                enclosures.push(Enclosure {
                    url: url.to_string(),
                    mime,
                    length: content.size,
                    duration_secs: content
                        .duration
                        .or(media.duration)
                        .map(|duration| duration.as_secs()),
                });
            }
        }
        for link in entry
            .links
            .iter()
            // JSON Feed attachments arrive as links with a type and no `rel`.
            .filter(|link| {
                link.rel.as_deref() == Some("enclosure")
                    || (is_json && link.rel.is_none() && link.media_type.is_some())
            })
        {
            let mime = link.media_type.clone();
            let is_image = match mime.as_deref() {
                Some(mime) => mime.starts_with("image/"),
                None => has_image_extension(&link.href),
            };
            if is_image {
                if thumbnail_url.is_none() {
                    thumbnail_url = Some(link.href.clone());
                }
                continue;
            }
            if enclosures
                .iter()
                .any(|enclosure| enclosure.url == link.href)
            {
                continue;
            }
            enclosures.push(Enclosure {
                url: link.href.clone(),
                mime,
                length: link.length,
                duration_secs: None,
            });
        }
        // An episode's length sits on another media object than its file (`itunes:duration`
        // beside `<enclosure>`): a lone episode takes it (R8.1). feed-rs drops an iTunes object
        // with no title or summary, and its duration with it.
        if let [only] = enclosures.as_mut_slice()
            && only.duration_secs.is_none()
        {
            only.duration_secs = entry
                .media
                .iter()
                .find_map(|media| {
                    media
                        .duration
                        .or_else(|| media.content.iter().find_map(|content| content.duration))
                })
                .map(|duration| duration.as_secs());
        }
        // A player or a download is only ever given a web address.
        enclosures.retain_mut(|enclosure| {
            resolve(&enclosure.url, entry_base.as_ref())
                .map(|url| enclosure.url = url)
                .is_some()
        });
        items.push(ParsedItem {
            key: entry.id,
            title: entry
                .title
                .map(|text| clean_text(&text.content))
                .filter(|title| !title.is_empty()),
            author: entry
                .authors
                .iter()
                .filter_map(|person| person.name.as_deref())
                .map(str::trim)
                .find(|name| !name.is_empty())
                .map(str::to_string),
            link,
            published: published.or(updated).map(clamp),
            updated: updated.map(clamp),
            summary_html,
            content_html,
            thumbnail_url: thumbnail_url.and_then(|url| resolve(&url, entry_base.as_ref())),
            enclosures,
        });
    }
    Ok(ParsedFeed {
        title: feed
            .title
            .map(|text| clean_text(&text.content))
            .filter(|title| !title.is_empty()),
        site_url,
        description: feed
            .description
            .map(|text| clean_text(&text.content))
            .filter(|text| !text.is_empty()),
        icon_url,
        hints,
        items,
    })
}

/// Run feed-rs, with a panic inside it as an error. Its XML reader panics on a document that
/// changes its declared encoding part-way through, and one such feed would otherwise stop the
/// refresh of all the others.
fn read(parser: &feed_rs::parser::Parser, bytes: &[u8]) -> Result<feed_rs::model::Feed> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parser.parse(bytes)))
        .map_err(|_| anyhow!("the parser failed"))?
        .map_err(Into::into)
}

/// Item identity when the feed gives none (R1.3). feed-rs's own fallback is a random UUID, which
/// would make every fetch look like all-new items; this is a hash of what the item says instead.
fn stable_id(
    links: &[feed_rs::model::Link],
    title: &Option<feed_rs::model::Text>,
    uri: Option<&str>,
) -> String {
    use sha2::Digest as _;
    if links.is_empty() && title.is_none() {
        // Nothing here tells one item from the next: `content_id` names it.
        return String::new();
    }
    let mut hasher = sha2::Sha256::new();
    if let Some(link) = links.first() {
        hasher.update(b"link:");
        hasher.update(link.href.as_bytes());
    } else if let Some(uri) = uri {
        hasher.update(b"feed:");
        hasher.update(uri.as_bytes());
    }
    if let Some(title) = title {
        hasher.update(b"\0title:");
        hasher.update(title.content.as_bytes());
    }
    let digest = hasher.finalize();
    format!("snail:{}", hex(&digest[..16]))
}

/// Identity for an item with no id, link or title, as RSS 0.92 allows: a hash of what it says.
fn content_id(entry: &feed_rs::model::Entry) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    if let Some(summary) = &entry.summary {
        hasher.update(b"summary:");
        hasher.update(summary.content.as_bytes());
    }
    if let Some(body) = entry.content.as_ref().and_then(|c| c.body.as_ref()) {
        hasher.update(b"\0content:");
        hasher.update(body.as_bytes());
    }
    if let Some(date) = &entry.published {
        hasher.update(b"\0date:");
        hasher.update(epoch(date).to_be_bytes());
    }
    for media in &entry.media {
        for url in media
            .content
            .iter()
            .filter_map(|content| content.url.as_ref())
        {
            hasher.update(b"\0media:");
            hasher.update(url.as_str().as_bytes());
        }
    }
    let digest = hasher.finalize();
    format!("snail:{}", hex(&digest[..16]))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn epoch(value: &impl ToEpoch) -> i64 {
    value.to_epoch()
}

/// feed-rs's date type, reduced to the epoch seconds the store keeps.
trait ToEpoch {
    fn to_epoch(&self) -> i64;
}

impl<T: std::fmt::Display> ToEpoch for T {
    fn to_epoch(&self) -> i64 {
        // Displayed as RFC 3339 with an offset (or a zone suffix in brackets).
        let text = self.to_string();
        let text = text.split('[').next().unwrap_or(&text);
        chrono::DateTime::parse_from_rfc3339(text)
            .map(|date| date.timestamp())
            .unwrap_or(0)
    }
}

fn plausible(epoch: i64) -> Option<i64> {
    (epoch >= EARLIEST_PLAUSIBLE).then_some(epoch)
}

/// The page a feed or item links to: its `alternate` link, else its first link without a `rel`.
fn alternate(links: &[feed_rs::model::Link], base: Option<&Url>) -> Option<String> {
    links
        .iter()
        .find(|link| link.rel.as_deref() == Some("alternate"))
        .or_else(|| links.iter().find(|link| link.rel.is_none()))
        .or_else(|| {
            links
                .iter()
                .find(|link| !matches!(link.rel.as_deref(), Some("self" | "enclosure" | "hub")))
        })
        .and_then(|link| resolve(&link.href, base))
}

/// Resolve `value` against `base`; absolute URLs pass through. Only http(s) results are kept.
pub fn resolve(value: &str, base: Option<&Url>) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let url = match Url::parse(value) {
        Ok(url) => url,
        Err(_) => base?.join(value).ok()?,
    };
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

/// A title or name as plain text: tags dropped, entities decoded, whitespace collapsed. Feeds put
/// HTML in titles more often than they should.
pub fn clean_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_tag = false;
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            // "3 < 5" is not a tag: one starts with a name, `/`, `!` or `?`.
            '<' if chars.peek().is_some_and(|next| {
                next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?')
            }) =>
            {
                in_tag = true
            }
            '>' if in_tag => in_tag = false,
            _ if in_tag => {}
            _ => out.push(ch),
        }
    }
    let mut decoded = content::decode_entities(&out);
    decoded.retain(|ch| ch.is_whitespace() || !ch.is_control());
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A feed-rs text value as HTML: plain text is escaped, HTML passes through.
fn text_as_html(text: &feed_rs::model::Text) -> String {
    if text.content_type.essence().to_string() == "text/plain" {
        content::escape_html(&text.content)
    } else {
        text.content.clone()
    }
}

/// Whether a URL or path names a picture by its file extension.
fn has_image_extension(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".gif", ".webp", ".avif"]
        .iter()
        .any(|extension| path.ends_with(extension))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_800_000; // 2025-12-03

    #[test]
    fn an_episode_takes_its_itunes_duration() {
        let xml = br#"<?xml version="1.0"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"><channel>
  <title>Pod</title><link>https://pod.example/</link>
  <item><title>Ep 1</title><guid>ep-1</guid>
    <enclosure url="https://cdn.example.com/ep1.mp3" type="audio/mpeg" length="1234"/>
    <itunes:title>Ep 1</itunes:title>
    <itunes:duration>1:02:03</itunes:duration>
    <itunes:image href="https://pod.example/ep1.jpg"/>
  </item>
</channel></rss>"#;
        let feed = parse(xml, "https://pod.example/feed.xml", NOW).unwrap();
        let item = &feed.items[0];
        assert_eq!(item.enclosures.len(), 1);
        assert_eq!(item.enclosures[0].duration_secs, Some(3723));
        // The episode's artwork is its thumbnail.
        assert_eq!(
            item.thumbnail_url.as_deref(),
            Some("https://pod.example/ep1.jpg")
        );
    }

    #[test]
    fn rss2_items_keep_guid_and_resolve_relative_links() {
        let xml = br#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel>
  <title>Example &amp; Co</title><link>https://example.com/</link><ttl>60</ttl>
  <item><title>First <b>post</b></title><link>/posts/1</link><guid>post-1</guid>
    <pubDate>Tue, 02 Dec 2025 10:00:00 GMT</pubDate>
    <description>Short &lt;b&gt;summary&lt;/b&gt;</description>
    <content:encoded><![CDATA[<p>Full <a href="/more">text</a></p>]]></content:encoded>
    <enclosure url="https://cdn.example.com/ep1.mp3" type="audio/mpeg" length="1234"/>
  </item>
  <item><title>Undated</title><link>https://example.com/posts/2</link></item>
</channel></rss>"#;
        let feed = parse(xml, "https://example.com/feed.xml", NOW).unwrap();
        assert_eq!(feed.title.as_deref(), Some("Example & Co"));
        assert_eq!(feed.site_url.as_deref(), Some("https://example.com/"));
        assert_eq!(feed.hints.ttl_minutes, Some(60));
        assert_eq!(feed.items.len(), 2);
        let first = &feed.items[0];
        assert_eq!(first.key, "post-1");
        assert_eq!(first.title.as_deref(), Some("First post"));
        assert_eq!(first.link.as_deref(), Some("https://example.com/posts/1"));
        assert_eq!(first.published, Some(1_764_669_600));
        assert!(first.body_html().unwrap().contains("Full"));
        assert_eq!(first.enclosures.len(), 1);
        assert_eq!(first.enclosures[0].length, Some(1234));
        // No date at all: left empty for the store to stamp with first-seen time.
        assert_eq!(feed.items[1].published, None);
        // No guid: a stable key, the same on every parse.
        let again = parse(xml, "https://example.com/feed.xml", NOW).unwrap();
        assert_eq!(feed.items[1].key, again.items[1].key);
        assert!(feed.items[1].key.starts_with("snail:"));
    }

    #[test]
    fn atom_and_json_feed_parse_into_the_same_shape() {
        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom" xml:base="https://blog.test/">
  <title type="html">A &lt;i&gt;blog&lt;/i&gt;</title>
  <link rel="alternate" href="https://blog.test/"/><link rel="self" href="https://blog.test/atom.xml"/>
  <id>urn:blog</id><updated>2025-12-01T00:00:00Z</updated>
  <entry><id>urn:1</id><title>Hello</title><link href="entries/1"/>
    <updated>2025-12-01T08:00:00Z</updated><author><name>Ada</name></author>
    <summary>Hi</summary></entry>
</feed>"#;
        let feed = parse(atom, "https://blog.test/atom.xml", NOW).unwrap();
        assert_eq!(feed.title.as_deref(), Some("A blog"));
        assert_eq!(feed.site_url.as_deref(), Some("https://blog.test/"));
        let entry = &feed.items[0];
        assert_eq!(entry.key, "urn:1");
        assert_eq!(entry.author.as_deref(), Some("Ada"));
        assert_eq!(entry.link.as_deref(), Some("https://blog.test/entries/1"));
        assert_eq!(entry.published, Some(1_764_576_000));

        let json = br#"{"version":"https://jsonfeed.org/version/1.1","title":"JSON",
            "home_page_url":"https://json.test/","items":[{"id":"a","url":"https://json.test/a",
            "title":"A","content_html":"<p>body</p>","date_published":"2025-12-02T00:00:00Z"}]}"#;
        let feed = parse(json, "https://json.test/feed.json", NOW).unwrap();
        assert_eq!(feed.title.as_deref(), Some("JSON"));
        assert_eq!(feed.items[0].key, "a");
        assert_eq!(feed.items[0].body_html(), Some("<p>body</p>"));
    }

    #[test]
    fn placeholder_and_future_dates_are_not_trusted() {
        let xml = br#"<rss version="2.0"><channel><title>t</title>
  <item><guid>old</guid><title>a</title><pubDate>Thu, 01 Jan 1970 00:00:00 GMT</pubDate></item>
  <item><guid>future</guid><title>b</title><pubDate>Fri, 01 Jan 2100 00:00:00 GMT</pubDate></item>
  <item><guid>dup</guid><title>c</title></item><item><guid>dup</guid><title>c again</title></item>
</channel></rss>"#;
        let feed = parse(xml, "https://t.test/rss", NOW).unwrap();
        assert_eq!(feed.items[0].published, None, "1970 is a placeholder");
        assert_eq!(
            feed.items[1].published,
            Some(NOW),
            "the future is clamped to now"
        );
        assert_eq!(
            feed.items.len(),
            3,
            "a duplicate guid within one fetch is dropped"
        );
    }

    #[test]
    fn entities_beyond_the_predefined_five_are_not_expanded() {
        // "Billion laughs": a DTD that would expand to gigabytes if entities were honoured.
        let xml = br#"<?xml version="1.0"?>
<!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">]>
<rss version="2.0"><channel><title>&lol2;</title><item><guid>1</guid><title>x</title></item></channel></rss>"#;
        // Either an error or a feed whose title does not contain the expansion; never a blow-up.
        if let Ok(feed) = parse(xml, "https://t.test/rss", NOW) {
            assert!(!feed.title.unwrap_or_default().contains("lollol"));
        }
    }

    #[test]
    fn untyped_media_with_a_size_is_a_thumbnail_not_an_attachment() {
        let xml = br#"<?xml version="1.0"?>
<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/"><channel><title>T</title>
  <item><title>A</title><link>https://example.com/a</link><guid>a</guid>
    <media:content height="1800" medium="image" url="https://img.example.com/a.jpg" width="1800"/>
  </item>
</channel></rss>"#;
        let feed = parse(xml, "https://example.com/feed.xml", NOW).unwrap();
        let item = &feed.items[0];
        assert_eq!(
            item.thumbnail_url.as_deref(),
            Some("https://img.example.com/a.jpg")
        );
        assert!(item.enclosures.is_empty());
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        assert!(
            parse(
                b"<html><body>not a feed</body></html>",
                "https://t.test/",
                NOW
            )
            .is_err()
        );
        assert!(parse(b"", "https://t.test/", NOW).is_err());
        assert!(parse(&[0xff, 0xfe, 0x00], "https://t.test/", NOW).is_err());
    }
}
