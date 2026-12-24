//! Safe, UI-agnostic HTML ingestion for the message renderer (plan.md E6.2/E6.3).
//!
//! This module owns the untrusted-document boundary. It extracts the supported stylesheet before
//! sanitizing, rewrites every remote image URL to an inert local token, and parses the result into
//! a deliberately small DOM that `snail-ui` can style and lay out without depending on html5ever.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use html5ever::tendril::TendrilSink;
use markup5ever_rcdom::{Handle, NodeData, RcDom, SerializableHandle};

pub const REMOTE_TOKEN_PREFIX: &str = "snail-remote:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteResource {
    pub token: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HtmlNode {
    Element(HtmlElement),
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlElement {
    pub tag: String,
    pub attrs: HashMap<String, String>,
    pub children: Vec<HtmlNode>,
}

#[derive(Clone, Debug)]
pub struct SanitizedDocument {
    /// Safe HTML suitable for the browser escape hatch and TextView fallback. Remote image URLs
    /// have already become inert `snail-remote:` tokens.
    pub html: String,
    /// CSS extracted before ammonia removes `<style>` elements, with remote URLs rewritten too.
    pub stylesheet: String,
    pub roots: Vec<HtmlNode>,
    pub remote_resources: Vec<RemoteResource>,
    /// Distinct remote pixels or known open-tracking endpoints that will not be requested.
    pub blocked_trackers: usize,
    pub removed_link_parameters: usize,
    pub node_count: usize,
    pub plain_text: String,
}

/// Sanitize and parse one HTML message. This function never permits a renderer to see a network
/// image URL; callers must explicitly fetch `remote_resources` and associate decoded bytes with
/// the corresponding inert token.
pub fn sanitize_document(source: &str) -> SanitizedDocument {
    let without_head = carry_body_style(&strip_document_head(source));
    let properties = supported_style_properties();

    let mut builder = ammonia::Builder::default();
    builder
        .tags(HashSet::from([
            "a",
            "article",
            "b",
            "big",
            "blockquote",
            "br",
            "caption",
            "center",
            "code",
            "col",
            "colgroup",
            "div",
            "em",
            "font",
            "footer",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "header",
            "hr",
            "i",
            "img",
            "label",
            "li",
            "ol",
            "p",
            "pre",
            "section",
            "small",
            "span",
            "strong",
            "sub",
            "sup",
            "s",
            "strike",
            "del",
            "table",
            "tbody",
            "td",
            "tfoot",
            "th",
            "thead",
            "tr",
            "u",
            "ul",
        ]))
        // Dropped with their content. `title` is here because email templates paste whole
        // documents into the body — `<!doctype html><html><head><title>Untitled Document…` — and
        // a `<title>` there still parses, as text a browser never shows.
        .clean_content_tags(HashSet::from([
            "head", "style", "script", "iframe", "object", "form", "title",
        ]))
        .generic_attributes(HashSet::from([
            "style",
            "class",
            "id",
            "align",
            "valign",
            "bgcolor",
            "background",
            "width",
            "height",
            "colspan",
            "rowspan",
            "border",
            "cellpadding",
            "cellspacing",
            "color",
            "face",
            "size",
            "src",
            "alt",
            "href",
            "title",
        ]))
        .url_schemes(HashSet::from(["http", "https", "mailto", "cid"]))
        .filter_style_properties(properties)
        .attribute_filter(move |_tag, attribute, value| {
            // Event attributes are not on the allowlist, but reject them here as defense in depth.
            if attribute.to_ascii_lowercase().starts_with("on") {
                return None;
            }
            if is_dangerous_url(value) && matches!(attribute, "src" | "href" | "background") {
                return None;
            }
            Some(Cow::Borrowed(value))
        });

    let clean = builder.clean(&without_head).to_string();
    let dom = html5ever::parse_document(RcDom::default(), Default::default()).one(clean);
    let mut privacy = RemotePrivacy::default();
    protect_children(&dom.document, &mut privacy);
    let stylesheet = rewrite_css_remote_urls(&extract_styles(source), &mut privacy);
    let html = serialize_body(&dom.document);
    let mut roots = Vec::new();
    let mut node_count = 0;
    build_children(&dom.document, &mut roots, &mut node_count);
    let plain_text = flatten_text(&roots);
    SanitizedDocument {
        html,
        stylesheet,
        roots,
        remote_resources: privacy.resources,
        blocked_trackers: privacy.trackers.len(),
        removed_link_parameters: privacy.link_parameters,
        node_count,
        plain_text,
    }
}

/// Make only literal web or mail URLs clickable in text/plain. Escaping the whole body first
/// prevents Markdown-like text from hiding the destination of a link in a plain-text message.
pub fn linked_plain_document(text: &str, quoted: Option<&str>) -> Option<SanitizedDocument> {
    let mut html =
        String::from("<div style=\"font-family:Georgia,serif;font-size:15px;line-height:25.5px\">");
    let mut links = 0;
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut write = |input: &str, html: &mut String| {
        for (index, line) in input.split('\n').enumerate() {
            if index != 0 {
                html.push_str("<br>");
            }
            for part in line.split_inclusive(char::is_whitespace) {
                let word = part.trim_end();
                let start = word.trim_start_matches(['(', '<', '[', '"']);
                let value = start.trim_end_matches(['.', ',', ';', '!', '>', ']', '"']);
                let value = if value.ends_with(')')
                    && value.matches(')').count() > value.matches('(').count()
                {
                    value.trim_end_matches(')')
                } else {
                    value
                };
                let (head, tail) = (&word[..word.len() - start.len()], &start[value.len()..]);
                let lower = value.to_ascii_lowercase();
                let target = if lower.starts_with("www.") {
                    format!("https://{value}")
                } else {
                    value.to_owned()
                };
                let url = url::Url::parse(&target)
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https" | "mailto"));
                if url.is_some() {
                    links += 1;
                    html.push_str(&escape(head));
                    html.push_str(&format!(
                        "<a href=\"{}\">{}</a>",
                        escape(&target),
                        escape(value)
                    ));
                    html.push_str(&escape(tail));
                    html.push_str(&escape(&part[word.len()..]));
                } else {
                    html.push_str(&escape(part));
                }
            }
        }
    };
    write(text, &mut html);
    if let Some(history) = quoted {
        html.push_str("<blockquote>");
        write(history, &mut html);
        html.push_str("</blockquote>");
    }
    html.push_str("</div>");
    (links > 0).then(|| sanitize_document(&html))
}

/// The words of some HTML, with its line breaks.
pub fn to_text(html: &str) -> String {
    mail_parser::decoders::html::html_to_text(html)
}

/// A no-link fallback for literal plain text, including characters that look like Markdown.
pub fn literal_plain_html(text: &str) -> String {
    format!(
        "<div>{}</div>",
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\n', "<br>")
    )
}

#[derive(Default)]
struct RemotePrivacy {
    resources: Vec<RemoteResource>,
    trackers: HashSet<String>,
    link_parameters: usize,
}

fn web_resource(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let url = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let parsed = url::Url::parse(&url).ok()?;
    (matches!(parsed.scheme(), "http" | "https")
        && parsed.host().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(url)
}

fn protect_children(handle: &Handle, privacy: &mut RemotePrivacy) {
    handle.children.borrow_mut().retain(|child| {
        if let NodeData::Element { name, attrs, .. } = &child.data {
            let tag = name.local.as_ref();
            let mut attrs = attrs.borrow_mut();
            if tag == "img" {
                let get = |name: &str| {
                    attrs
                        .iter()
                        .find(|attr| attr.name.local.as_ref() == name)
                        .map(|attr| attr.value.as_ref())
                };
                if let Some(url) = get("src").and_then(web_resource)
                    && (crate::privacy::known_open_tracker(&url)
                        || is_tiny_image(get("width"), get("height"), get("style")))
                {
                    privacy.trackers.insert(url);
                    return false;
                }
            }
            attrs.retain_mut(|attr| {
                let key = attr.name.local.as_ref();
                let value = attr.value.as_ref();
                if is_remote_resource_attribute(tag, key) && is_remote_url(value) {
                    let Some(url) = web_resource(value) else {
                        return false;
                    };
                    if crate::privacy::known_open_tracker(&url) {
                        privacy.trackers.insert(url);
                        return false;
                    }
                    attr.value = register_remote(&mut privacy.resources, &url).into();
                } else if key == "style" {
                    attr.value = rewrite_css_remote_urls(value, privacy).into();
                } else if tag == "a" && key == "href" {
                    let (target, removed) = crate::privacy::clean_link(value);
                    privacy.link_parameters += removed;
                    attr.value = target.into();
                }
                true
            });
        }
        protect_children(child, privacy);
        true
    });
}

fn is_tiny_image(width: Option<&str>, height: Option<&str>, style: Option<&str>) -> bool {
    fn tiny(value: &str) -> bool {
        let value = value.split("!important").next().unwrap_or("").trim();
        let value = value.strip_suffix("px").unwrap_or(value).trim();
        value
            .parse::<f32>()
            .is_ok_and(|value| (0.0..=2.0).contains(&value))
    }
    let style = style.unwrap_or("");
    let dimension = |name: &str, fallback: Option<&str>| {
        let declared = style
            .rsplit(';')
            .filter_map(|decl| decl.split_once(':'))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .map(|(_, value)| value);
        declared.or(fallback).is_some_and(tiny)
    };
    dimension("width", width) && dimension("height", height)
}

fn serialize_body(document: &Handle) -> String {
    use html5ever::serialize::{SerializeOpts, serialize};
    let tag = |node: &Handle, tag: &str| matches!(&node.data, NodeData::Element{name,..} if name.local.as_ref()==tag);
    let body = document
        .children
        .borrow()
        .iter()
        .find(|node| tag(node, "html"))
        .and_then(|html| {
            html.children
                .borrow()
                .iter()
                .find(|node| tag(node, "body"))
                .cloned()
        });
    let mut bytes = Vec::new();
    let node = SerializableHandle::from(body.unwrap_or_else(|| document.clone()));
    if serialize(&mut bytes, &node, SerializeOpts::default()).is_err() {
        return String::new();
    }
    String::from_utf8(bytes).unwrap_or_default()
}

fn supported_style_properties() -> HashSet<&'static str> {
    [
        "color",
        "background",
        "background-color",
        "font",
        "font-family",
        "font-size",
        "font-weight",
        "font-style",
        "line-height",
        "text-decoration",
        "text-decoration-line",
        "text-align",
        "vertical-align",
        "list-style",
        "list-style-type",
        "margin",
        "margin-top",
        "margin-right",
        "margin-bottom",
        "margin-left",
        "padding",
        "padding-top",
        "padding-right",
        "padding-bottom",
        "padding-left",
        "border",
        "border-top",
        "border-right",
        "border-bottom",
        "border-left",
        "border-width",
        "border-color",
        "border-style",
        "border-radius",
        "border-top-width",
        "border-right-width",
        "border-bottom-width",
        "border-left-width",
        "border-top-style",
        "border-right-style",
        "border-bottom-style",
        "border-left-style",
        "border-top-color",
        "border-right-color",
        "border-bottom-color",
        "border-left-color",
        "width",
        "height",
        "min-height",
        "max-width",
        "display",
        "visibility",
        "background-image",
    ]
    .into_iter()
    .collect()
}

fn is_remote_resource_attribute(tag: &str, attribute: &str) -> bool {
    (tag == "img" && attribute == "src") || attribute == "background"
}

fn is_remote_url(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("//")
}

fn is_dangerous_url(value: &str) -> bool {
    let compact: String = value
        .chars()
        .filter(|character| !character.is_ascii_whitespace() && !character.is_control())
        .collect();
    let lower = compact.to_ascii_lowercase();
    lower.starts_with("javascript:") || lower.starts_with("data:") || lower.starts_with("vbscript:")
}

fn register_remote(resources: &mut Vec<RemoteResource>, url: &str) -> String {
    if let Some(existing) = resources.iter().find(|entry| entry.url == url) {
        return existing.token.clone();
    }
    let token = format!("{REMOTE_TOKEN_PREFIX}{}", resources.len());
    resources.push(RemoteResource {
        token: token.clone(),
        url: url.to_string(),
    });
    token
}

/// Replace `url(http...)` in supported CSS. The scanner is intentionally narrow: quoted and
/// unquoted url() forms are handled; arbitrary CSS syntax remains outside the supported subset.
fn rewrite_css_remote_urls(input: &str, privacy: &mut RemotePrivacy) -> String {
    let lower = input.to_ascii_lowercase();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find("url(") {
        let start = cursor + relative;
        output.push_str(&input[cursor..start]);
        let value_start = start + 4;
        let Some(close_relative) = lower[value_start..].find(')') else {
            output.push_str(&input[start..]);
            return output;
        };
        let close = value_start + close_relative;
        let raw = input[value_start..close].trim();
        let quote = raw
            .chars()
            .next()
            .filter(|character| matches!(character, '\'' | '"'));
        let value = quote
            .and_then(|quote| raw.strip_prefix(quote)?.strip_suffix(quote))
            .unwrap_or(raw)
            .trim();
        // `@import` is not supported (the renderer drops the rule), so its stylesheet must not
        // become a remote resource: fetching it would only tell the sender the message was
        // opened, and it is not an image, so it counted as one that "couldn't be loaded".
        let imported = lower[..start].trim_end().ends_with("@import");
        if imported {
            output.push_str("url('')");
        } else if is_remote_url(value) {
            match web_resource(value) {
                Some(url) if crate::privacy::known_open_tracker(&url) => {
                    privacy.trackers.insert(url);
                    output.push_str("none");
                }
                Some(url) => {
                    let token = register_remote(&mut privacy.resources, &url);
                    output.push_str("url('");
                    output.push_str(&token);
                    output.push_str("')");
                }
                None => output.push_str("none"),
            }
        } else if is_dangerous_url(value) {
            output.push_str("none");
        } else {
            output.push_str(&input[start..=close]);
        }
        cursor = close + 1;
    }
    output.push_str(&input[cursor..]);
    output
}

/// `<body>` is not an allowed tag, so its attributes would be lost with it — and senders put the
/// message's base font and colour there (`<body style="font-family: SpotifyMixUI, Helvetica">`).
/// Re-home the first body's `style`, and a legacy `bgcolor`, on a `<div>` that wraps the body's
/// content. The div goes through the same style filter as every other element.
fn carry_body_style(html: &str) -> String {
    let lowercase = html.to_ascii_lowercase();
    let mut cursor = 0;
    let (start, end) = loop {
        let Some(relative) = lowercase[cursor..].find("<body") else {
            return html.to_string();
        };
        let candidate = cursor + relative;
        let terminator = lowercase.as_bytes().get(candidate + 5).copied();
        if terminator.is_some_and(|byte| byte == b'>' || byte.is_ascii_whitespace()) {
            let Some(close) = tag_end(html, candidate) else {
                return html.to_string();
            };
            break (candidate, close);
        }
        cursor = candidate + 5;
    };
    let attributes = parse_attributes(&html[start + 5..end]);
    let mut style = String::new();
    if let Some((_, color)) = attributes.iter().find(|(name, _)| name == "bgcolor") {
        style.push_str(&format!("background-color: {color};"));
    }
    if let Some((_, inline)) = attributes.iter().find(|(name, _)| name == "style") {
        style.push_str(inline);
    }
    if style.trim().is_empty() {
        return html.to_string();
    }
    let escaped = style.replace('&', "&amp;").replace('"', "&quot;");
    let mut output = String::with_capacity(html.len() + escaped.len() + 32);
    output.push_str(&html[..=end]);
    output.push_str(&format!("<div style=\"{escaped}\">"));
    output.push_str(&html[end + 1..]);
    output
}

/// The index of the `>` closing the tag that starts at `start`, skipping quoted values.
fn tag_end(html: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    for (offset, byte) in html.as_bytes()[start..].iter().enumerate() {
        match (quote, *byte) {
            (Some(open), byte) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(*byte),
            (None, b'>') => return Some(start + offset),
            _ => {}
        }
    }
    None
}

/// `name="value"`, `name='value'`, `name=value` and bare `name` pairs, names lowercased and
/// values with the common entities decoded.
fn parse_attributes(input: &str) -> Vec<(String, String)> {
    let bytes = input.as_bytes();
    let mut attributes = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'>' | b'/')
        {
            index += 1;
        }
        if index == name_start {
            break;
        }
        let name = input[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if bytes.get(index) == Some(&b'=') {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            let (value_start, value_end) = match bytes.get(index) {
                Some(&quote @ (b'"' | b'\'')) => {
                    let start = index + 1;
                    let end = input[start..]
                        .find(quote as char)
                        .map_or(bytes.len(), |offset| start + offset);
                    index = (end + 1).min(bytes.len());
                    (start, end)
                }
                _ => {
                    let start = index;
                    while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                        index += 1;
                    }
                    (start, index)
                }
            };
            value = input[value_start..value_end]
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .replace("&amp;", "&");
        }
        attributes.push((name, value));
    }
    attributes
}

fn strip_document_head(html: &str) -> String {
    let lowercase = html.to_ascii_lowercase();
    let mut cursor = 0;
    let start = loop {
        let Some(relative) = lowercase[cursor..].find("<head") else {
            return html.to_string();
        };
        let candidate = cursor + relative;
        let terminator = lowercase.as_bytes().get(candidate + 5).copied();
        if terminator.is_some_and(|byte| byte == b'>' || byte.is_ascii_whitespace()) {
            break candidate;
        }
        cursor = candidate + 5;
    };
    let Some(relative_end) = lowercase[start..].find("</head>") else {
        return html.to_string();
    };
    let end = start + relative_end + "</head>".len();
    let mut body = String::with_capacity(html.len() - (end - start));
    body.push_str(&html[..start]);
    body.push_str(&html[end..]);
    body
}

fn extract_styles(html: &str) -> String {
    // A `<style>` inside a comment is not a stylesheet. Outlook's `<!--[if mso]><style>…` blocks
    // are exactly that to every other client, and they carry rules like
    // `p { margin: 0 !important }` that would flatten the real layout.
    let html = &strip_comments(html);
    let lower = html.to_ascii_lowercase();
    let mut output = String::new();
    let mut cursor = 0;
    while let Some(open) = lower[cursor..].find("<style") {
        let open = cursor + open;
        let Some(gt) = lower[open..].find('>') else {
            break;
        };
        let start = open + gt + 1;
        let Some(close) = lower[start..].find("</style") else {
            break;
        };
        let end = start + close;
        output.push_str(&html[start..end]);
        output.push('\n');
        cursor = end + 8;
    }
    output
}

/// Remove `<!-- … -->` comments as an HTML parser would. The "downlevel-revealed" form
/// `<!--[if !mso]><!-->…<!--<![endif]-->` is two short comments around live content, so its
/// content survives, as it does in a browser.
///
/// Inside `<style>` nothing is a comment: `<style><!-- .x { … } --></style>` is the old way of
/// hiding CSS from ancient browsers, and CSS itself ignores those markers, so it is copied as is.
fn strip_comments(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut output = String::with_capacity(html.len());
    let mut at = 0;
    loop {
        let comment = lower[at..].find("<!--").map(|found| at + found);
        let style = lower[at..].find("<style").map(|found| at + found);
        match (comment, style) {
            (Some(comment), style) if style.is_none_or(|style| comment < style) => {
                output.push_str(&html[at..comment]);
                match lower[comment + 4..].find("-->") {
                    Some(end) => at = comment + 4 + end + 3,
                    None => return output,
                }
            }
            (_, Some(style)) => {
                let end = lower[style..]
                    .find("</style")
                    .map(|found| style + found)
                    .unwrap_or(html.len());
                output.push_str(&html[at..end]);
                at = end;
                if at == html.len() {
                    return output;
                }
                // Step past `</style` so the next search starts after it.
                output.push_str(&html[at..at + 7]);
                at += 7;
            }
            _ => {
                output.push_str(&html[at..]);
                return output;
            }
        }
    }
}

fn build_children(handle: &Handle, output: &mut Vec<HtmlNode>, count: &mut usize) {
    for child in handle.children.borrow().iter() {
        match &child.data {
            NodeData::Text { contents } => {
                let text = contents.borrow().to_string();
                if !text.is_empty() {
                    output.push(HtmlNode::Text(text));
                    *count += 1;
                }
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.to_string();
                if matches!(
                    tag.as_str(),
                    "script" | "style" | "head" | "meta" | "title" | "link"
                ) {
                    continue;
                }
                let attrs = attrs
                    .borrow()
                    .iter()
                    .map(|attribute| {
                        (
                            attribute.name.local.to_string(),
                            attribute.value.to_string(),
                        )
                    })
                    .collect();
                let mut children = Vec::new();
                build_children(child, &mut children, count);
                output.push(HtmlNode::Element(HtmlElement {
                    tag,
                    attrs,
                    children,
                }));
                *count += 1;
            }
            _ => build_children(child, output, count),
        }
    }
}

fn flatten_text(nodes: &[HtmlNode]) -> String {
    fn visit(nodes: &[HtmlNode], output: &mut String) {
        for node in nodes {
            match node {
                HtmlNode::Text(text) => {
                    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !text.is_empty() {
                        if !output.is_empty() && !output.ends_with([' ', '\n']) {
                            output.push(' ');
                        }
                        output.push_str(&text);
                    }
                }
                HtmlNode::Element(element) => {
                    let block = matches!(
                        element.tag.as_str(),
                        "p" | "div"
                            | "table"
                            | "tr"
                            | "li"
                            | "blockquote"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "br"
                    );
                    if block && !output.is_empty() && !output.ends_with('\n') {
                        output.push('\n');
                    }
                    visit(&element.children, output);
                    if block && !output.ends_with('\n') {
                        output.push('\n');
                    }
                }
            }
        }
    }
    let mut output = String::new();
    visit(nodes, &mut output);
    output.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_active_content_and_dangerous_urls() {
        let document = sanitize_document(
            r#"<head><title>Secret</title><style>.x{color:red}</style></head>
            <body onload="steal()"><script>bad()</script><iframe>bad</iframe>
            <a href="javascript:bad()">bad link</a><img src="data:image/png;base64,xx">
            <p class="x">Safe</p></body>"#,
        );
        assert!(!document.html.contains("Secret"));
        assert!(!document.html.contains("script"));
        assert!(!document.html.contains("iframe"));
        assert!(!document.html.contains("onload"));
        assert!(!document.html.contains("javascript:"));
        assert!(!document.html.contains("data:image"));
        assert!(document.stylesheet.contains(".x{color:red}"));
        assert!(document.plain_text.contains("Safe"));
    }

    #[test]
    fn remote_resources_are_inert_and_deduplicated() {
        let document = sanitize_document(
            r#"<img src="https://tracker.test/pixel.png"><div style="background-image:url('https://tracker.test/pixel.png')"></div>"#,
        );
        assert_eq!(document.remote_resources.len(), 1);
        assert_eq!(
            document.remote_resources[0].url,
            "https://tracker.test/pixel.png"
        );
        assert!(!document.html.contains("https://tracker.test"));
        assert!(document.html.matches(REMOTE_TOKEN_PREFIX).count() >= 2);
    }

    #[test]
    fn tracking_pixels_never_enter_the_remote_fetch_list() {
        let html = r#"
            <img width="1" height="1" src="https://mail.test/t?id=a">
            <img style="height:0; width: 2px" src="https://mail.test/t?id=b">
            <img width="1" height="1" src="https://mail.test/t?id=a">
            <img src="https://sender.list-manage.com/track/open.php?i=c">
            <img width="240" height="100" src="https://mail.test/picture.jpg">
            <div style="background:url('https://sender.list-manage.com/track/open.php?i=c')"></div>
            <a href="https://example.test/page?utm_source=list&amp;item=3&amp;fbclid=click">Read</a>
        "#;
        let doc = sanitize_document(html);
        assert_eq!(doc.blocked_trackers, 3);
        assert_eq!(
            doc.remote_resources
                .iter()
                .map(|item| item.url.as_str())
                .collect::<Vec<_>>(),
            ["https://mail.test/picture.jpg"]
        );
        assert!(!doc.html.contains("track/open.php"));
        assert_eq!(doc.removed_link_parameters, 2);
        assert!(
            doc.html
                .contains(r#"href="https://example.test/page?item=3""#)
        );
    }

    #[test]
    fn literal_plain_links_are_clickable_without_treating_plain_mail_as_markdown() {
        assert!(linked_plain_document("[bank](https://other.test)", None).is_none());
        assert!(!literal_plain_html("<a href='https://other.test'>bank</a>").contains("<a href"));
        let doc = linked_plain_document(
            "Read https://example.test/?utm_campaign=mail#p.",
            Some("> Visit www.example.test"),
        )
        .unwrap();
        assert!(doc.html.contains("href=\"https://example.test/#p\""));
        assert!(doc.html.contains("href=\"https://www.example.test\""));
        assert!(doc.html.contains("blockquote"));
    }

    // Regression (Klaviyo): `@import url(…custom_fonts.css)` was queued as a remote image and
    // reported as one that couldn't be loaded.
    #[test]
    fn imported_stylesheets_are_not_remote_resources() {
        let document = sanitize_document(
            "<html><head><style>@import url(https://fonts.test/custom.css);\n\
             .hero { background-image: url('https://img.test/hero.png') }</style></head>\
             <body><div class=\"hero\">x</div><img src=\"https://img.test/a.png\"></body></html>",
        );
        let mut urls: Vec<&str> = document
            .remote_resources
            .iter()
            .map(|resource| resource.url.as_str())
            .collect();
        urls.sort_unstable();
        assert_eq!(
            urls,
            ["https://img.test/a.png", "https://img.test/hero.png"]
        );
        assert!(!document.stylesheet.contains("fonts.test"));
    }

    #[test]
    fn body_style_is_carried_onto_a_wrapper() {
        let document = sanitize_document(
            "<html><body topmargin=\"0\" bgcolor=\"#fafafa\" \
             style=\"margin:0;font-family:SpotifyMixUI,&quot;Helvetica&quot;, sans-serif;\
             behavior:url(x.htc)\" onload=\"x()\"><p>Hi</p></body></html>",
        );
        fn first_div(nodes: &[HtmlNode]) -> Option<&HtmlElement> {
            nodes.iter().find_map(|node| match node {
                HtmlNode::Element(element) if element.tag == "div" => Some(element),
                HtmlNode::Element(element) => first_div(&element.children),
                HtmlNode::Text(_) => None,
            })
        }
        let wrapper = first_div(&document.roots).expect("the body wrapper");
        let style = wrapper.attrs.get("style").expect("style kept");
        assert!(style.contains("font-family:SpotifyMixUI"), "{style}");
        assert!(style.contains("background-color:#fafafa"), "{style}");
        assert!(!style.contains("behavior"), "{style}");
        assert!(!document.html.contains("onload"));
    }

    // Regression (Samsung): a template pasted a whole second document into the body, and its
    // `<title>Untitled Document</title>` rendered as a line of text between two banners.
    #[test]
    fn a_title_inside_the_body_is_not_text() {
        let document = sanitize_document(
            "<body><p>Before</p><!doctype html><html><head><meta charset=\"utf-8\">\
             <title>Untitled Document</title></head><body></body></html><p>After</p></body>",
        );
        assert!(!document.html.contains("Untitled"), "{}", document.html);
        assert!(!document.plain_text.contains("Untitled"));
        assert!(document.plain_text.contains("Before") && document.plain_text.contains("After"));
    }

    // Regression (Slickdeals): an Outlook-only `<!--[if mso]><style>` block zeroed every
    // paragraph margin once `!important` rules were honoured.
    #[test]
    fn styles_inside_comments_are_not_stylesheets() {
        let document = sanitize_document(
            "<head><!--[if mso]><style>p { margin: 0 !important }</style><![endif]-->\
             <!--[if !mso]><!--><style>.shown { color: red }</style><!--<![endif]-->\
             <style>.real { color: blue }</style></head><body><p>x</p></body>",
        );
        assert!(
            !document.stylesheet.contains("margin: 0"),
            "{}",
            document.stylesheet
        );
        assert!(document.stylesheet.contains(".shown"));
        assert!(document.stylesheet.contains(".real"));
        // The old CSS-hiding convention keeps its rules.
        let hidden = sanitize_document("<style><!--\n.kept { color: red }\n--></style><p>x</p>");
        assert!(hidden.stylesheet.contains(".kept"), "{}", hidden.stylesheet);
    }

    #[test]
    fn header_elements_are_not_mistaken_for_the_document_head() {
        let document = sanitize_document("<header>Brand</header><main>Body</main>");
        assert!(document.plain_text.contains("Brand"));
        assert!(document.plain_text.contains("Body"));
    }
}
