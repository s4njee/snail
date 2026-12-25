//! Mending feeds that are slightly wrong before `feed-rs` reads them (R11.1). Each of these comes
//! from feeds people subscribe to, and each cost a whole feed or a wrong episode length.

use std::borrow::Cow;

/// `<itunes:duration>35:12</itunes:duration>` is minutes and seconds, the commonest form there
/// is, and feed-rs reads it as 35 seconds. Write such lengths out in full, as `00:35:12`.
pub(super) fn episode_lengths(bytes: &[u8]) -> Cow<'_, [u8]> {
    const OPEN: &[u8] = b":duration>";
    let mut out: Vec<u8> = Vec::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = find(&bytes[at..], OPEN) {
        let start = at + found + OPEN.len();
        let end = find(&bytes[start..], b"<").map_or(bytes.len(), |len| start + len);
        at = start;
        let Some((minutes, seconds)) = std::str::from_utf8(&bytes[start..end])
            .ok()
            .and_then(|text| text.trim().split_once(':'))
        else {
            continue;
        };
        let number = |text: &str| -> Option<u32> {
            (text.len() <= 5 && text.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| text.parse().ok())
                .flatten()
        };
        let (Some(minutes), Some(seconds)) = (number(minutes), number(seconds)) else {
            continue;
        };
        out.extend_from_slice(&bytes[copied..start]);
        out.extend_from_slice(
            format!(
                "{:02}:{:02}:{:02}",
                minutes / 60,
                minutes % 60,
                seconds.min(59)
            )
            .as_bytes(),
        );
        copied = end;
    }
    if copied == 0 {
        return Cow::Borrowed(bytes);
    }
    out.extend_from_slice(&bytes[copied..]);
    Cow::Owned(out)
}

/// A second try at a document feed-rs refused, or `None` when there is nothing to mend:
/// - bytes that are not the UTF-8 they claim to be are read as Windows-1252, one by one;
/// - an empty `<title>` or `<summary>`, which Blogger sends for every untitled post, is dropped:
///   feed-rs refuses the whole Atom feed for one.
pub(super) fn rejected(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        // Another encoding, declared as itself, was already read as that.
        Err(_) if declares_other_encoding(bytes) => return None,
        Err(_) => Cow::Owned(crate::mime::decode_mislabelled(bytes)),
    };
    let without = drop_empty_text(&text);
    (without.as_bytes() != bytes).then(|| without.into_bytes())
}

fn declares_other_encoding(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        return true;
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).to_ascii_lowercase();
    head.split_once("encoding=")
        .is_some_and(|(_, rest)| !rest.trim_start_matches(['"', '\'']).starts_with("utf-8"))
}

/// The document without its empty text elements.
fn drop_empty_text(text: &str) -> String {
    const NAMES: [&str; 8] = [
        "title",
        "subtitle",
        "summary",
        "rights",
        "itunes:title",
        "itunes:summary",
        "media:title",
        "media:description",
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let name_end = rest[1..]
            .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '>' | '/'))
            .map_or(rest.len(), |len| 1 + len);
        let name = &rest[1..name_end];
        if let Some(len) = NAMES
            .contains(&name)
            .then(|| empty_element(rest, name))
            .flatten()
        {
            rest = &rest[len..];
            continue;
        }
        out.push('<');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

/// How long the element `text` starts with is, if it says nothing.
fn empty_element(text: &str, name: &str) -> Option<usize> {
    let open = text.find('>')? + 1;
    if text[..open].ends_with("/>") {
        return Some(open);
    }
    let inner = text[open..].trim_start();
    let inner = inner
        .strip_prefix("<![CDATA[")
        .and_then(|cdata| cdata.trim_start().strip_prefix("]]>"))
        .unwrap_or(inner)
        .trim_start();
    let close = inner.strip_prefix("</")?.strip_prefix(name)?;
    let end = close.find('>')?;
    close[..end]
        .trim()
        .is_empty()
        .then(|| text.len() - close.len() + end + 1)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
