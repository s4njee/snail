//! Article HTML before it reaches the mail sanitizer (R4.2, R4.6).
//!
//! Feeds differ from mail in two ways the shared sanitizer does not know about: their links and
//! images are often relative to the article's page, and they embed video players in iframes,
//! which the sanitizer (rightly) drops with their content. This pass fixes both, then hands the
//! result to `html::sanitize_document` like any message.

use url::Url;

/// Resolve relative URLs against `base` and turn YouTube and Vimeo players into a thumbnail that
/// links to the video. Everything else is left for the sanitizer.
pub fn prepare_article_html(html: &str, base: Option<&str>) -> String {
    let base = base.and_then(|base| Url::parse(base).ok());
    let mut out = String::with_capacity(html.len() + 64);
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag_text = &rest[start..];
        let Some(end) = tag_end(tag_text) else {
            out.push_str(tag_text);
            rest = "";
            break;
        };
        let tag = &tag_text[..=end];
        rest = &tag_text[end + 1..];
        let name = tag_name(tag);
        if name == "iframe" {
            let src = attribute(tag, "src").map(|src| decode_entities(&src));
            if let Some(replacement) = src
                .as_deref()
                .and_then(|src| video_link(src, base.as_ref()))
            {
                out.push_str(&replacement);
            }
            // Skip to the closing tag; the sanitizer would drop the iframe anyway.
            if let Some(close) = find_ignore_case(rest, "</iframe") {
                let after = &rest[close..];
                rest = after.find('>').map(|at| &after[at + 1..]).unwrap_or("");
            }
            continue;
        }
        if base.is_some() && matches!(name.as_str(), "a" | "img" | "source" | "video" | "audio") {
            out.push_str(&rewrite_urls(tag, base.as_ref()));
        } else {
            out.push_str(tag);
        }
    }
    out.push_str(rest);
    out
}

/// The list row's one line: the article's text, tags dropped and whitespace collapsed, cut at a
/// word boundary near `max` characters.
pub fn summary_line(html: &str, max: usize) -> String {
    let text = super::clean_text(&strip_blocks(html));
    if text.chars().count() <= max {
        return text;
    }
    let cut: String = text.chars().take(max).collect();
    let trimmed = cut
        .rfind(' ')
        .filter(|at| *at > max / 2)
        .map(|at| &cut[..at])
        .unwrap_or(&cut);
    format!("{}…", trimmed.trim_end_matches([',', '.', ';', ':']))
}

/// The article's text for search: everything readable, no markup.
pub fn plain_text(html: &str) -> String {
    super::clean_text(&strip_blocks(html))
}

/// The first `<img src>` in an article, resolved: the list's thumbnail when the feed names none.
pub fn first_image(html: &str, base: Option<&str>) -> Option<String> {
    let base = base.and_then(|base| Url::parse(base).ok());
    let mut rest = html;
    while let Some(start) = find_ignore_case(rest, "<img") {
        let tag_text = &rest[start..];
        let end = tag_end(tag_text)?;
        let tag = &tag_text[..=end];
        rest = &tag_text[end + 1..];
        let Some(src) = attribute(tag, "src") else {
            continue;
        };
        // Skip tracking pixels and spacers: anything declared 1–2 pixels wide.
        let tiny = attribute(tag, "width")
            .and_then(|width| width.trim_end_matches("px").parse::<u32>().ok())
            .is_some_and(|width| width <= 2);
        if tiny {
            continue;
        }
        if let Some(url) = super::resolve(&decode_entities(&src), base.as_ref()) {
            return Some(url);
        }
    }
    None
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br>"),
            _ => out.push(ch),
        }
    }
    out
}

/// Decode HTML entities: every name HTML defines, and numeric references. Unknown names are left
/// as written, and `&nbsp;` becomes an ordinary space.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let candidate = &rest[at..];
        // Entity names are short and ASCII; look for the `;` within the first dozen bytes, never
        // slicing through a multi-byte character.
        let Some(semi) = candidate
            .char_indices()
            .take_while(|(at, _)| *at < 12)
            .find(|(_, ch)| *ch == ';')
            .map(|(at, _)| at)
        else {
            out.push('&');
            rest = &candidate[1..];
            continue;
        };
        let name = &candidate[1..semi];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ if !name.starts_with('#') => named_entity(name),
            _ => name.strip_prefix('#').and_then(|number| {
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => number.parse().ok(),
                };
                code.and_then(char::from_u32)
            }),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &candidate[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &candidate[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A name from HTML's own table. The few that stand for two characters are left as written.
fn named_entity(name: &str) -> Option<char> {
    match html5ever::data::NAMED_ENTITIES.get(format!("{name};").as_str())? {
        // The table also lists the prefixes of every name, as zeros.
        (0, _) => None,
        (code, 0) => char::from_u32(*code),
        _ => None,
    }
}

/// Text with `<script>`/`<style>` bodies removed and block ends turned into spaces, so words from
/// neighbouring paragraphs do not run together once tags are dropped.
fn strip_blocks(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag_text = &rest[start..];
        let Some(end) = tag_end(tag_text) else {
            rest = "";
            break;
        };
        let tag = &tag_text[..=end];
        rest = &tag_text[end + 1..];
        let name = tag_name(tag);
        if matches!(name.as_str(), "script" | "style") && !tag.starts_with("</") {
            let close = format!("</{name}");
            rest = match find_ignore_case(rest, &close) {
                Some(at) => {
                    let after = &rest[at..];
                    after.find('>').map(|gt| &after[gt + 1..]).unwrap_or("")
                }
                None => "",
            };
            continue;
        }
        out.push(' ');
    }
    out.push_str(rest);
    out
}

fn video_link(src: &str, base: Option<&Url>) -> Option<String> {
    let url = super::resolve(
        if src.starts_with("//") {
            &src[0..]
        } else {
            src
        },
        base,
    )
    .or_else(|| super::resolve(&format!("https:{src}"), None))?;
    let parsed = Url::parse(&url).ok()?;
    let host = parsed.host_str()?.trim_start_matches("www.");
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    match host {
        "youtube.com" | "youtube-nocookie.com" if segments.first() == Some(&"embed") => {
            let id = segments.get(1)?;
            if !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            {
                return None;
            }
            Some(format!(
                "<p><a href=\"https://www.youtube.com/watch?v={id}\"><img src=\"https://i.ytimg.com/vi/{id}/hqdefault.jpg\" alt=\"Watch on YouTube\" width=\"480\" height=\"360\"></a><br><a href=\"https://www.youtube.com/watch?v={id}\">Watch on YouTube</a></p>"
            ))
        }
        "player.vimeo.com" if segments.first() == Some(&"video") => {
            let id = segments.get(1)?;
            if !id.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            Some(format!(
                "<p><a href=\"https://vimeo.com/{id}\">Watch on Vimeo</a></p>"
            ))
        }
        _ => None,
    }
}

/// Rewrite `href`, `src` and `poster` in one tag to absolute URLs.
fn rewrite_urls(tag: &str, base: Option<&Url>) -> String {
    let mut out = tag.to_string();
    for name in ["href", "src", "poster"] {
        let Some((value_start, value_end)) = attribute_span(&out, name) else {
            continue;
        };
        let value = decode_entities(&out[value_start..value_end]);
        let trimmed = value.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.contains("://")
            || trimmed.starts_with("mailto:")
            || trimmed.starts_with("data:")
            || trimmed.starts_with("cid:")
        {
            continue;
        }
        if let Some(resolved) = base.and_then(|base| base.join(trimmed).ok()) {
            out.replace_range(
                value_start..value_end,
                &resolved.to_string().replace('"', "%22"),
            );
        }
    }
    out
}

/// The index of the `>` that ends the tag starting at `text[0] == '<'`, skipping quoted values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, ch) in text.char_indices().skip(1) {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '>') => return Some(index),
            _ => {}
        }
    }
    None
}

fn tag_name(tag: &str) -> String {
    tag.trim_start_matches('<')
        .trim_start_matches('/')
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    attribute_span(tag, name).map(|(start, end)| tag[start..end].to_string())
}

/// The byte range of an attribute's value within a tag (without its quotes).
fn attribute_span(tag: &str, name: &str) -> Option<(usize, usize)> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(name) {
        let at = from + found;
        from = at + name.len();
        let before = lower[..at].chars().last();
        if !before.is_some_and(|ch| ch.is_ascii_whitespace()) {
            continue;
        }
        let after = lower[at + name.len()..].trim_start();
        if !after.starts_with('=') {
            continue;
        }
        let eq = lower.len() - after.len();
        let value = &tag[eq + 1..];
        let leading = value.len() - value.trim_start().len();
        let value_start = eq + 1 + leading;
        let rest = &tag[value_start..];
        return match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let inner = value_start + 1;
                let close = tag[inner..].find(quote)?;
                Some((inner, inner + close))
            }
            Some(_) => {
                let len = rest
                    .find(|ch: char| ch.is_ascii_whitespace() || ch == '>')
                    .unwrap_or(rest.len());
                Some((value_start, value_start + len))
            }
            None => None,
        };
    }
    None
}

fn find_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_links_and_images_become_absolute() {
        let html = r##"<p><a href="/about">About</a> <img src='img/a.png' alt="x"> <a href="#top">top</a> <a href="https://other.test/">o</a></p>"##;
        let out = prepare_article_html(html, Some("https://site.test/posts/1"));
        assert!(out.contains(r#"href="https://site.test/about""#), "{out}");
        assert!(
            out.contains("src='https://site.test/posts/img/a.png'"),
            "{out}"
        );
        assert!(out.contains(r##"href="#top""##));
        assert!(out.contains(r#"href="https://other.test/""#));
    }

    #[test]
    fn video_players_become_links_and_other_iframes_vanish() {
        let html = r#"<p>a</p><iframe width="560" src="https://www.youtube.com/embed/dQw4w9WgXcQ?si=x"></iframe><iframe src="https://ads.test/x">fallback</iframe><p>b</p>"#;
        let out = prepare_article_html(html, None);
        assert!(
            out.contains("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            "{out}"
        );
        assert!(out.contains("i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"));
        assert!(!out.contains("iframe"));
        assert!(!out.contains("ads.test"));
        assert!(!out.contains("fallback"));
        assert!(out.ends_with("<p>b</p>"));
    }

    #[test]
    fn summary_lines_are_plain_and_cut_at_a_word() {
        let html = "<p>The <b>quick</b> brown fox</p><p>jumps over&nbsp;the lazy dog.</p><script>alert(1)</script>";
        assert_eq!(
            summary_line(html, 200),
            "The quick brown fox jumps over the lazy dog."
        );
        assert_eq!(summary_line(html, 24), "The quick brown fox…");
        assert_eq!(plain_text("a<br>b"), "a b");
    }

    #[test]
    fn the_first_real_image_is_the_thumbnail() {
        let html = r#"<img src="/pixel.gif" width="1"><img src="/hero.jpg">"#;
        assert_eq!(
            first_image(html, Some("https://site.test/a")).as_deref(),
            Some("https://site.test/hero.jpg")
        );
    }

    #[test]
    fn entities_decode() {
        assert_eq!(
            decode_entities("a &amp; b &#8217; &#x2014; &bogus; &"),
            "a & b ’ — &bogus; &"
        );
        // A bare `&` followed by multi-byte text (found live in NASA's feed).
        assert_eq!(decode_entities("Q&A – “Artemis” ;"), "Q&A – “Artemis” ;");
    }
}
