//! MIME parsing (plan.md E4.22, feeding E6.1). `mail-parser` does the work; this is the shape the
//! store and the renderer consume, plus the body-selection rule E0.3 established.

use std::borrow::Cow;

use anyhow::{Context, Result};
use base64::Engine;
use mail_parser::{Encoding, MessageParser, MessagePart, MimeHeaders, PartType};
use serde::{Deserialize, Serialize};

mod nesting;
pub(crate) use nesting::bounded;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipient {
    pub name: Option<String>,
    pub address: String,
}

/// The display body. Selection follows E0.3: a real `text/html` part wins; otherwise the plain
/// text. `body_html(pos)` alone cannot be trusted because it *converts* plain text to HTML.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Html(String),
    Text(String),
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BodyPreference {
    Plain,
    #[default]
    Html,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FoldedPlain {
    pub visible: String,
    pub quoted: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub content_id: Option<String>,
    pub size: usize,
}

/// Return one decoded attachment body by its stable MIME attachment index. The caller already has
/// the metadata from [`ParsedMessage::attachments`]; bytes stay in the content-addressed raw
/// message until the user opens or saves the attachment (E5.7).
pub fn attachment_bytes(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let raw = &*bounded(raw);
    let message = MessageParser::default().parse(raw)?;
    message
        .attachments()
        .nth(index)
        .map(|part| part.contents().to_vec())
}

#[derive(Clone, Debug, Default)]
pub struct ParsedMessage {
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_addr: Option<String>,
    pub reply_to: Vec<Recipient>,
    pub to: Vec<Recipient>,
    pub cc: Vec<Recipient>,
    pub bcc: Vec<Recipient>,
    pub date: Option<i64>,
    pub preview: Option<String>,
    /// The full plain-text view, for the reading pane until E6 renders HTML.
    pub plain: Option<String>,
    pub body: Body,
    pub attachments: Vec<Attachment>,
}

impl Default for Body {
    fn default() -> Self {
        Body::None
    }
}

pub const PREVIEW_CHARS: usize = 240;

pub fn draft_revision(raw: &[u8]) -> Option<String> {
    let raw = &*bounded(raw);
    let message = MessageParser::default().parse(raw)?;
    let tag = message.header_raw("X-Snail-Draft-Revision")?.trim();
    (tag.len() == 64 && tag.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| tag.to_owned())
}

/// The plain-text body kept for full-text search (E9.1), capped so one pathological message cannot
/// bloat the store. The exact bytes still live content-addressed in the cache (E2.3).
pub const SEARCH_TEXT_CHARS: usize = 200_000;

/// The searchable plain text of a body: the whole plain-text view, clamped to [`SEARCH_TEXT_CHARS`].
pub fn search_text(plain: &str) -> String {
    plain.chars().take(SEARCH_TEXT_CHARS).collect()
}

/// Parse a raw RFC822 message into the fields the store keeps.
pub fn parse_raw(bytes: &[u8]) -> Result<ParsedMessage> {
    parse_raw_with_preference(bytes, BodyPreference::Html)
}

/// Parse a message while honoring the user's plain-vs-HTML reading preference. Only real MIME
/// parts participate: mail-parser's convenience accessors can synthesize HTML from a lone plain
/// part (the E0.3 selector trap).
pub fn parse_raw_with_preference(
    bytes: &[u8],
    preference: BodyPreference,
) -> Result<ParsedMessage> {
    let bytes = &*bounded(bytes);
    let message = MessageParser::default()
        .parse(bytes)
        .context("mail-parser rejected the message")?;
    let mended = mended_headers(&message, bytes);
    let mended = mended
        .as_deref()
        .and_then(|headers| MessageParser::default().parse(headers));
    let headers = mended.as_ref().unwrap_or(&message);

    let (from_name, from_addr) = match headers.from().and_then(|address| address.first()) {
        Some(addr) => (
            addr.name().map(str::to_string),
            addr.address().map(str::to_string),
        ),
        None => (None, None),
    };

    let recipients = |address: Option<&mail_parser::Address<'_>>| -> Vec<Recipient> {
        address
            .map(|address| {
                address
                    .iter()
                    .filter_map(|addr| {
                        addr.address().map(|value| Recipient {
                            name: addr.name().map(str::to_string),
                            address: value.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let reply_to = recipients(headers.reply_to());
    let to = recipients(headers.to());
    let cc = recipients(headers.cc());
    let bcc = recipients(headers.bcc());

    let read_html = |part: &MessagePart<'_>| {
        if !part.is_text_html() {
            return None;
        }
        decode_text_part(part, bytes).or_else(|| match &part.body {
            PartType::Html(html) => Some(html.to_string()),
            _ => None,
        })
    };
    let html = message.html_bodies().find_map(read_html).or_else(|| {
        // `multipart/related` with its pictures before its page: the parser takes only a first
        // part for the body, which left the message blank.
        let no_text = !message
            .text_bodies()
            .any(|part| matches!(part.body, PartType::Text(_)));
        no_text.then(|| related_page(&message).and_then(read_html))?
    });
    let plain = message.text_bodies().find_map(|part| match &part.body {
        PartType::Text(text) => {
            let content_type = part.content_type();
            let flowed = content_type
                .and_then(|content_type| content_type.attribute("format"))
                .is_some_and(|format| format.eq_ignore_ascii_case("flowed"));
            let delsp = content_type
                .and_then(|content_type| content_type.attribute("delsp"))
                .is_some_and(|value| value.eq_ignore_ascii_case("yes"));
            let text = decode_text_part(part, bytes).unwrap_or_else(|| text.to_string());
            Some(if flowed {
                decode_format_flowed(&text, delsp)
            } else {
                text
            })
        }
        _ => None,
    });

    let body = match preference {
        BodyPreference::Html => html
            .clone()
            .map(Body::Html)
            .or_else(|| plain.clone().map(Body::Text))
            .unwrap_or_default(),
        BodyPreference::Plain => plain
            .clone()
            .map(Body::Text)
            .or_else(|| html.clone().map(Body::Html))
            .unwrap_or_default(),
    };

    // The preview is the message as it reads: the HTML's text as the sanitizer sees it (so
    // styles, scripts and Outlook's `<!--[if mso]>` blocks are gone, and a hidden preheader —
    // written to be the preview — comes first). A marketing message's "plain" part is often
    // machine-made junk (its CSS, its JSON-LD, or nothing but whitespace), and mail-parser's own
    // HTML-to-text keeps `<style>` bodies, so neither is trusted when HTML exists.
    let html_text = html
        .as_deref()
        .map(|html| crate::html::sanitize_document(html).plain_text)
        .filter(|text| !text.trim().is_empty());
    let plain = plain.filter(|text| !text.trim().is_empty());
    let preview_source = html_text
        .clone()
        .or_else(|| plain.clone())
        .or_else(|| message.body_text(0).map(|text| text.into_owned()))
        .unwrap_or_default();
    let preview = Some(collapse(&preview_source, PREVIEW_CHARS)).filter(|p| !p.is_empty());
    // The plain body (search, "prefer plain text") is still the sender's plain part when it has
    // any text at all.
    let plain = plain
        .or(html_text)
        .or_else(|| Some(preview_source).filter(|text| !text.trim().is_empty()));

    let attachments = message
        .attachments()
        .map(|part| Attachment {
            filename: part.attachment_name().map(str::to_string),
            content_type: part.content_type().map(|content_type| {
                format!(
                    "{}/{}",
                    content_type.ctype(),
                    content_type.subtype().unwrap_or("")
                )
            }),
            content_id: part.content_id().map(normalize_id),
            size: part.len(),
        })
        .collect();

    Ok(ParsedMessage {
        // Angle brackets are on some headers and not others; normalize so threading (E8.1) matches.
        message_id: message.message_id().map(normalize_id),
        in_reply_to: header_text(message.in_reply_to()).map(|value| normalize_id(&value)),
        references: header_text(message.references()).map(|value| normalize_references(&value)),
        subject: headers.subject().map(str::to_string),
        from_name,
        from_addr,
        reply_to,
        to,
        cc,
        bcc,
        date: message.date().map(|date| date.to_timestamp()),
        preview,
        plain,
        body,
        attachments,
    })
}

/// The first HTML page inside a `multipart/related` that is not a file.
fn related_page<'a, 'x>(message: &'a mail_parser::Message<'x>) -> Option<&'a MessagePart<'x>> {
    message
        .parts
        .iter()
        .filter(|part| {
            part.content_type().is_some_and(|kind| {
                kind.ctype().eq_ignore_ascii_case("multipart")
                    && kind
                        .subtype()
                        .is_some_and(|subtype| subtype.eq_ignore_ascii_case("related"))
            })
        })
        .filter_map(|part| match &part.body {
            PartType::Multipart(children) => Some(children),
            _ => None,
        })
        .flatten()
        .filter_map(|id| message.parts.get(*id as usize))
        .find(|part| {
            part.is_text_html()
                && !part
                    .content_disposition()
                    .is_some_and(|value| value.is_attachment())
        })
}

/// The header block again, when a subject or a name in it came out garbled, with the two usual
/// causes mended: bytes sent raw in Windows-1252, and a character split between two encoded
/// words, which some senders do to every long Japanese or Chinese subject.
fn mended_headers(message: &mail_parser::Message<'_>, raw: &[u8]) -> Option<Vec<u8>> {
    let garbled = |text: Option<&str>| text.is_some_and(|text| text.contains('\u{fffd}'));
    let lists = [
        message.from(),
        message.reply_to(),
        message.to(),
        message.cc(),
        message.bcc(),
    ];
    let any = garbled(message.subject())
        || lists
            .into_iter()
            .flatten()
            .flat_map(|list| list.iter())
            .any(|address| garbled(address.name()));
    if !any {
        return None;
    }
    let block = raw.get(..message.root_part().offset_body as usize)?;
    Some(join_encoded_words(&decode_mislabelled(block)).into_bytes())
}

/// Turn neighbouring encoded words in the same charset into one, so a character split between
/// them is whole again before it is decoded.
fn join_encoded_words(text: &str) -> String {
    let engine = &base64::engine::general_purpose::STANDARD;
    let mut out = String::with_capacity(text.len());
    // The word being built: its charset and its bytes so far.
    let mut word: Option<(&str, Vec<u8>)> = None;
    let finish = |out: &mut String, word: &mut Option<(&str, Vec<u8>)>| {
        if let Some((charset, bytes)) = word.take() {
            out.push_str(&format!("=?{charset}?B?{}?=", engine.encode(bytes)));
        }
    };
    let mut rest = text;
    while let Some(start) = rest.find("=?") {
        let Some((charset, bytes, len)) = encoded_word(&rest[start..]) else {
            finish(&mut out, &mut word);
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            continue;
        };
        match &mut word {
            Some((known, joined))
                if known.eq_ignore_ascii_case(charset) && rest[..start].trim().is_empty() =>
            {
                joined.extend(bytes);
            }
            _ => {
                finish(&mut out, &mut word);
                out.push_str(&rest[..start]);
                word = Some((charset, bytes));
            }
        }
        rest = &rest[start + len..];
    }
    finish(&mut out, &mut word);
    out.push_str(rest);
    out
}

/// The encoded word `text` starts with: its charset, decoded bytes and length.
fn encoded_word(text: &str) -> Option<(&str, Vec<u8>, usize)> {
    let mut parts = text.strip_prefix("=?")?.splitn(3, '?');
    let (charset, encoding, rest) = (parts.next()?, parts.next()?, parts.next()?);
    let value = &rest[..rest.find("?=")?];
    if charset.is_empty() || (charset.len() + value.len()) > 1000 || value.contains(['\r', '\n']) {
        return None;
    }
    let bytes = match encoding {
        "B" | "b" => base64::engine::general_purpose::STANDARD
            .decode(value)
            .ok()?,
        "Q" | "q" => quoted_printable::decode(
            value.replace('_', "=20"),
            quoted_printable::ParseMode::Robust,
        )
        .ok()?,
        _ => return None,
    };
    let len = "=?".len() + charset.len() + 1 + encoding.len() + 1 + value.len() + "?=".len();
    Some((charset, bytes, len))
}

/// Text that is not in the charset it claims, or claims none Snail knows. What is valid UTF-8
/// stays, and each other byte is read as Windows-1252, which is what it nearly always is.
pub fn decode_mislabelled(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.push_str(
            &encoding_rs::WINDOWS_1252
                .decode_without_bom_handling(chunk.invalid())
                .0,
        );
    }
    out
}

fn decode_text_part(part: &MessagePart<'_>, raw_message: &[u8]) -> Option<String> {
    let decoded_by_parser = match &part.body {
        PartType::Text(text) | PartType::Html(text) => text,
        _ => return None,
    };
    if !part.is_encoding_problem && !decoded_by_parser.contains('\u{fffd}') {
        return None;
    }
    let encoding = part
        .content_type()
        .and_then(|content_type| content_type.attribute("charset"))
        .and_then(|charset| encoding_rs::Encoding::for_label(charset.trim().as_bytes()));
    let body = raw_message.get(part.offset_body as usize..part.offset_end as usize)?;
    let decoded_transfer = match part.encoding {
        Encoding::None => Cow::Borrowed(body),
        Encoding::Base64 => {
            let compact: Vec<u8> = body
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            Cow::Owned(
                base64::engine::general_purpose::STANDARD
                    .decode(compact)
                    .ok()?,
            )
        }
        Encoding::QuotedPrintable => {
            Cow::Owned(quoted_printable::decode(body, quoted_printable::ParseMode::Robust).ok()?)
        }
    };
    Some(match encoding {
        Some(encoding) if encoding != encoding_rs::UTF_8 => {
            encoding.decode(&decoded_transfer).0.into_owned()
        }
        _ => decode_mislabelled(&decoded_transfer),
    })
}

/// Decode RFC 3676 `format=flowed` text. Soft line breaks are joined only when quote depth is
/// unchanged; signature separators and fixed lines remain intact.
pub fn decode_format_flowed(input: &str, delsp: bool) -> String {
    fn split_quote(line: &str) -> (usize, &str) {
        let depth = line.bytes().take_while(|byte| *byte == b'>').count();
        let mut content = &line[depth..];
        if let Some(unspaced) = content.strip_prefix(' ') {
            content = unspaced;
        }
        (depth, content)
    }

    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut output = String::new();
    let mut index = 0;
    while index < lines.len() {
        let (depth, mut content) = split_quote(lines[index]);
        if depth > 0 {
            output.push_str(&">".repeat(depth));
            output.push(' ');
        }

        loop {
            let signature = content == "-- ";
            let flowed = !signature && content.ends_with(' ');
            if flowed && delsp {
                content = content.strip_suffix(' ').unwrap_or(content);
            }
            output.push_str(content);
            if !flowed || index + 1 >= lines.len() {
                break;
            }
            let (next_depth, next_content) = split_quote(lines[index + 1]);
            if next_depth != depth {
                break;
            }
            index += 1;
            content = next_content;
        }

        if index + 1 < lines.len() {
            output.push('\n');
        }
        index += 1;
    }
    output
}

/// Split a plain-text reply at its first quoted block so the reading pane can fold it behind a
/// disclosure control (E6.9).
pub fn fold_plain_quotes(input: &str) -> FoldedPlain {
    let lines: Vec<&str> = input.lines().collect();
    let boundary = lines
        .iter()
        .position(|line| line.trim_start().starts_with('>'));
    let Some(boundary) = boundary else {
        return FoldedPlain {
            visible: input.to_string(),
            quoted: None,
        };
    };
    // Include a conventional "On … wrote:" lead-in in the folded section.
    let boundary = boundary
        .checked_sub(1)
        .filter(|previous| lines[*previous].trim_end().ends_with("wrote:"))
        .unwrap_or(boundary);
    FoldedPlain {
        visible: lines[..boundary].join("\n").trim_end().to_string(),
        quoted: Some(lines[boundary..].join("\n")),
    }
}

/// An inline image referenced by `cid:` (E6.8). The bytes come from the cached raw MIME.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineImage {
    pub content_id: String,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

/// Every part with a `Content-ID`, for resolving `cid:` references (E6.8). mail-parser classifies
/// non-text parts as attachments, which is where inline images live.
pub fn inline_images(raw: &[u8]) -> Vec<InlineImage> {
    let raw = &*bounded(raw);
    let Some(message) = MessageParser::default().parse(raw) else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for part in message.attachments() {
        let Some(content_id) = part.content_id() else {
            continue;
        };
        let content_id = content_id
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .trim_start_matches("cid:")
            .to_string();
        if content_id.is_empty() {
            continue;
        }
        let content_type = part
            .content_type()
            .map(|ct| format!("{}/{}", ct.ctype(), ct.subtype().unwrap_or("")));
        images.push(InlineImage {
            content_id,
            content_type,
            bytes: part.contents().to_vec(),
        });
    }
    images
}

/// Extract the first iMIP `text/calendar` VEVENT from a mail message (E13.8). The event is parsed
/// through the same iCalendar boundary as CalDAV, so RSVP UI never trusts ad-hoc header scraping.
pub fn calendar_invite(raw: &[u8]) -> Option<crate::calendar::CalendarEvent> {
    let raw = &*bounded(raw);
    let message = MessageParser::default().parse(raw)?;
    message.parts.iter().find_map(|part| {
        let content_type = part.content_type()?;
        if !content_type.ctype().eq_ignore_ascii_case("text")
            || !content_type
                .subtype()
                .is_some_and(|value| value.eq_ignore_ascii_case("calendar"))
        {
            return None;
        }
        let text = match &part.body {
            PartType::Text(text) | PartType::Html(text) => text.to_string(),
            _ => String::from_utf8(part.contents().to_vec()).ok()?,
        };
        crate::ical::parse_event_resource("imip:invite", None, &text).ok()
    })
}

fn header_text(value: &mail_parser::HeaderValue<'_>) -> Option<String> {
    use mail_parser::HeaderValue;
    let text = match value {
        HeaderValue::Text(text) => text.to_string(),
        HeaderValue::TextList(list) => list.join(" "),
        HeaderValue::Address(address) => address
            .first()
            .and_then(|addr| addr.address())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Collapse whitespace and clamp to `max` characters.
pub fn collapse(input: &str, max: usize) -> String {
    let visible: String = input.chars().filter(|c| !is_invisible_filler(*c)).collect();
    let collapsed = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max).collect()
}

/// Characters that draw nothing. Marketing mail pads its preheader with long runs of them
/// (`&#847;&zwnj;&shy;` …) so the body does not show in the inbox preview; in ours they would
/// only waste it.
fn is_invisible_filler(c: char) -> bool {
    matches!(
        c,
        '\u{034F}' // combining grapheme joiner
            | '\u{00AD}' // soft hyphen
            | '\u{180E}' // Mongolian vowel separator
            | '\u{200B}'..='\u{200F}' // zero-width space, (non-)joiner, direction marks
            | '\u{2060}'..='\u{2064}' // word joiner and invisible operators
            | '\u{FEFF}' // zero-width no-break space
    )
}

/// Strip the angle brackets a Message-ID may or may not carry.
pub fn normalize_id(input: &str) -> String {
    let trimmed = input.trim();
    let trimmed = trimmed.strip_prefix('<').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('>').unwrap_or(trimmed);
    trimmed.to_string()
}

/// Who an SMTP transaction is from and to (E4.17). SMTP does not read the headers: the envelope
/// is the delivery list, so a Bcc recipient is only ever named here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmtpEnvelope {
    pub from: String,
    /// To, Cc and Bcc addresses, deduplicated case-insensitively, in header order.
    pub recipients: Vec<String>,
}

/// The envelope for a raw outgoing message: the `From` address and every To/Cc/Bcc recipient.
pub fn smtp_envelope(raw: &[u8]) -> Result<SmtpEnvelope> {
    if raw.starts_with(b"Resent-Date:") {
        // Snail prepends a block starting with Resent-Date. Ignore every original recipient,
        // including recipients from an older Resent block. Refuse malformed blocks altogether.
        let mut newest = Vec::new();
        for line in raw.split_inclusive(|byte| *byte == b'\n') {
            let lower = line
                .get(..7)
                .map(|prefix| prefix.eq_ignore_ascii_case(b"resent-"))
                .unwrap_or(false);
            let continuation = matches!(line.first(), Some(b' ' | b'\t'));
            if !(lower || continuation) || !newest.is_empty() && line.starts_with(b"Resent-Date:") {
                break;
            }
            if lower {
                newest.extend_from_slice(&line[7..]);
            } else {
                newest.extend_from_slice(line);
            }
        }
        anyhow::ensure!(
            newest.len() <= 64 * 1024,
            "The newest Resent block is too large."
        );
        newest.extend_from_slice(b"\r\n");
        let envelope = standard_smtp_envelope(&newest)?;
        anyhow::ensure!(
            !envelope.recipients.is_empty(),
            "The newest Resent block has no recipients."
        );
        return Ok(envelope);
    }
    standard_smtp_envelope(raw)
}

fn standard_smtp_envelope(raw: &[u8]) -> Result<SmtpEnvelope> {
    let raw = &*bounded(raw);
    let message = MessageParser::default()
        .parse(raw)
        .context("mail-parser rejected the outgoing message")?;
    let from = message
        .from()
        .and_then(|address| address.first())
        .and_then(|address| address.address())
        .map(str::to_string)
        .context("the outgoing message has no From address")?;
    let mut recipients: Vec<String> = Vec::new();
    for list in [message.to(), message.cc(), message.bcc()]
        .into_iter()
        .flatten()
    {
        for address in list.iter().filter_map(|address| address.address()) {
            if !recipients
                .iter()
                .any(|known| known.eq_ignore_ascii_case(address))
            {
                recipients.push(address.to_string());
            }
        }
    }
    Ok(SmtpEnvelope { from, recipients })
}

/// The message as it goes on the wire: identical bytes, minus any `Bcc:` header (and its folded
/// continuation lines). Gmail's REST send strips Bcc itself; over SMTP the client must, or every
/// recipient learns who was blind-copied.
pub fn without_bcc(raw: &[u8]) -> Vec<u8> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 2)
        .or_else(|| {
            raw.windows(2)
                .position(|window| window == b"\n\n")
                .map(|at| at + 1)
        })
        .unwrap_or(raw.len());
    let (head, body) = raw.split_at(header_end);
    let mut out = Vec::with_capacity(raw.len());
    let mut skipping = false;
    for line in head.split_inclusive(|byte| *byte == b'\n') {
        let continuation = matches!(line.first(), Some(b' ' | b'\t'));
        if !continuation {
            skipping = line
                .get(..4)
                .is_some_and(|header| header.eq_ignore_ascii_case(b"bcc:"))
                || line
                    .get(..11)
                    .is_some_and(|header| header.eq_ignore_ascii_case(b"resent-bcc:"));
        }
        if !skipping {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(body);
    out
}

/// Normalize a `References:` header into space-separated bare ids.
pub fn normalize_references(input: &str) -> String {
    input
        .split_whitespace()
        .map(normalize_id)
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &[u8] = b"From: Maya Okonkwo <maya@example.com>\r\n\
To: Me <me@example.com>, Second <two@example.com>\r\n\
Subject: Re: Almanac geometry\r\n\
Message-ID: <m2@example.com>\r\n\
In-Reply-To: <m1@example.com>\r\n\
References: <m0@example.com> <m1@example.com>\r\n\
Date: Mon, 21 Sep 2026 10:00:00 -0500\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
The 6x7 grid maths checks out.\r\n";

    #[test]
    fn parses_threading_headers_and_a_plain_body() {
        let parsed = parse_raw(PLAIN).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("Re: Almanac geometry"));
        assert_eq!(parsed.message_id.as_deref(), Some("m2@example.com"));
        assert_eq!(parsed.in_reply_to.as_deref(), Some("m1@example.com"));
        assert!(
            parsed
                .references
                .as_deref()
                .unwrap()
                .contains("m0@example.com")
        );
        assert_eq!(parsed.from_name.as_deref(), Some("Maya Okonkwo"));
        assert_eq!(parsed.from_addr.as_deref(), Some("maya@example.com"));
        assert_eq!(parsed.to.len(), 2);
        assert_eq!(parsed.to[1].address, "two@example.com");
        assert!(matches!(parsed.body, Body::Text(_)));
        assert!(parsed.preview.unwrap().starts_with("The 6x7 grid"));
        assert!(parsed.date.is_some());
    }

    #[test]
    fn a_real_html_part_wins_over_plain_text() {
        let raw = b"From: a@b.c\r\nSubject: hi\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/alternative; boundary=BB\r\n\r\n\
--BB\r\nContent-Type: text/plain\r\n\r\nplain version\r\n\
--BB\r\nContent-Type: text/html\r\n\r\n<p>html version</p>\r\n--BB--\r\n";
        let parsed = parse_raw(raw).unwrap();
        match parsed.body {
            Body::Html(html) => assert!(html.contains("html version")),
            other => panic!("expected html, got {other:?}"),
        }
    }

    #[test]
    fn a_plain_only_message_stays_plain() {
        let parsed = parse_raw(PLAIN).unwrap();
        assert!(
            matches!(parsed.body, Body::Text(_)),
            "plain must not be converted to html"
        );
    }

    #[test]
    fn inline_images_are_extracted_by_content_id() {
        let raw = b"From: a@b.c\r\nSubject: pic\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/related; boundary=BB\r\n\r\n\
--BB\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo1\">\r\n\
--BB\r\nContent-Type: image/png; name=\"logo.png\"\r\nContent-ID: <logo1>\r\n\
Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n--BB--\r\n";
        let images = inline_images(raw);
        assert_eq!(images.len(), 1, "one cid part");
        assert_eq!(images[0].content_id, "logo1");
        assert_eq!(images[0].content_type.as_deref(), Some("image/png"));
        assert!(!images[0].bytes.is_empty());
    }

    #[test]
    fn honors_plain_body_preference_without_using_synthetic_parts() {
        let raw = b"From: a@b.c\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=X\r\n\r\n--X\r\nContent-Type: text/plain\r\n\r\nplain\r\n--X\r\nContent-Type: text/html\r\n\r\n<b>html</b>\r\n--X--\r\n";
        assert!(matches!(
            parse_raw_with_preference(raw, BodyPreference::Plain)
                .unwrap()
                .body,
            Body::Text(ref text) if text.contains("plain")
        ));
    }

    #[test]
    fn decodes_format_flowed_and_preserves_quote_depth() {
        let input = "A flowed line \r\ncontinues here.\r\n> quoted line \r\n> continues.\r\n-- \r\nsignature";
        assert_eq!(
            decode_format_flowed(input, false),
            "A flowed line continues here.\n> quoted line continues.\n-- \nsignature"
        );
        assert_eq!(decode_format_flowed("joined \r\nword", true), "joinedword");
    }

    #[test]
    fn folds_plain_quoted_replies_at_the_first_boundary() {
        let folded = fold_plain_quotes("New answer\n\nOn Monday, Pat wrote:\n> Old answer\n> More");
        assert_eq!(folded.visible, "New answer");
        assert_eq!(
            folded.quoted.as_deref(),
            Some("On Monday, Pat wrote:\n> Old answer\n> More")
        );
    }

    #[test]
    fn mail_parser_decodes_common_legacy_charsets() {
        let cases: &[(&str, &[u8], &str)] = &[
            ("iso-8859-1", b"caf\xe9", "café"),
            ("shift_jis", b"\x93\xfa\x96\x7b", "日本"),
            ("gb2312", b"\xd6\xd0\xb9\xfa", "中国"),
        ];
        for (charset, bytes, expected) in cases {
            let mut raw = format!(
                "From: a@b.c\r\nContent-Type: text/plain; charset={charset}\r\nContent-Transfer-Encoding: 8bit\r\n\r\n"
            )
            .into_bytes();
            raw.extend_from_slice(bytes);
            let parsed = parse_raw(&raw).unwrap();
            assert!(
                matches!(parsed.body, Body::Text(ref text) if text.contains(expected)),
                "{charset}: {:?}",
                parsed.body
            );
        }
    }

    #[test]
    fn attachments_are_listed() {
        let raw = b"From: a@b.c\r\nSubject: files\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=BB\r\n\r\n\
--BB\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n\
--BB\r\nContent-Type: application/pdf; name=\"report.pdf\"\r\n\
Content-Disposition: attachment; filename=\"report.pdf\"\r\n\r\nPDFBYTES\r\n--BB--\r\n";
        let parsed = parse_raw(raw).unwrap();
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(
            parsed.attachments[0].filename.as_deref(),
            Some("report.pdf")
        );
        assert!(parsed.attachments[0].size > 0);
        assert_eq!(attachment_bytes(raw, 0).as_deref(), Some(&b"PDFBYTES"[..]));
        assert!(attachment_bytes(raw, 1).is_none());
    }

    #[test]
    fn imip_calendar_invite_is_extracted_from_multipart_mail() {
        let raw = b"From: host@example.com\r\nTo: guest@example.com\r\nSubject: Invitation\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=X\r\n\r\n--X\r\nContent-Type: text/plain\r\n\r\nPlease join.\r\n--X\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:invite@example.com\r\nDTSTART:20260921T150000Z\r\nDTEND:20260921T160000Z\r\nSUMMARY:Project review\r\nATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:guest@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n--X--\r\n";
        let event = calendar_invite(raw).unwrap();
        assert_eq!(event.summary.as_deref(), Some("Project review"));
        assert_eq!(event.attendees[0].email, "guest@example.com");
    }

    // Regression (Doctors Without Borders, and 66 others): an HTML-only message's preview began
    // with its stylesheet — "div.preheader { display: none !important; } You can be…".
    #[test]
    fn preheader_padding_does_not_eat_the_preview() {
        let padded = "One for the win column. \u{34f} \u{34f}\u{200c} \u{ad} \u{feff} Shop now";
        assert_eq!(collapse(padded, 200), "One for the win column. Shop now");
    }

    // Regression (Old Navy, Coursera, Paper Source): the "plain" part was the sender's CSS or
    // JSON-LD; the preview must come from the HTML the reader actually sees.
    #[test]
    fn a_junk_plain_part_does_not_become_the_preview() {
        let raw = b"From: a@b.c\r\nSubject: s\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/alternative; boundary=B\r\n\r\n\
            --B\r\nContent-Type: text/plain\r\n\r\n[ { \"@context\": \"http://schema.org/\" } ]\r\n\
            --B\r\nContent-Type: text/html\r\n\r\n<p>$7 tees are going fast</p>\r\n--B--\r\n";
        let parsed = parse_raw(raw).unwrap();
        assert_eq!(parsed.preview.as_deref(), Some("$7 tees are going fast"));
    }

    #[test]
    fn an_html_only_preview_skips_styles_and_outlook_blocks() {
        let raw = b"From: a@b.c\r\nSubject: s\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
            <html><body><style>div.preheader { display: none !important; }</style>\
            <!--[if gte mso 9]><style>.x{color:red}</style><![endif]-->\
            <div class=\"preheader\">You can be the connection</div><p>Give today.</p></body></html>";
        let parsed = parse_raw(raw).unwrap();
        let preview = parsed.preview.unwrap();
        assert!(
            preview.starts_with("You can be the connection"),
            "{preview}"
        );
        assert!(!preview.contains('{'), "{preview}");
    }
    #[test]
    fn the_envelope_names_bcc_but_the_wire_copy_does_not() {
        let raw = concat!(
            "From: Me <me@icloud.com>\r\n",
            "To: A <a@example.com>, b@example.com\r\n",
            "Cc: A <A@example.com>, c@example.com\r\n",
            "Bcc: secret@example.com,\r\n",
            " other-secret@example.com\r\n",
            "Subject: Plans\r\n",
            "\r\n",
            "Bcc: this line is body text and stays.\r\n",
        )
        .as_bytes();
        let envelope = smtp_envelope(raw).unwrap();
        assert_eq!(envelope.from, "me@icloud.com");
        assert_eq!(
            envelope.recipients,
            vec![
                "a@example.com",
                "b@example.com",
                "c@example.com",
                "secret@example.com",
                "other-secret@example.com"
            ]
        );
        let wire = String::from_utf8(without_bcc(raw)).unwrap();
        assert!(!wire.contains("secret@example.com,"));
        assert!(!wire.contains("other-secret"));
        assert!(wire.contains("Subject: Plans\r\n\r\n"));
        assert!(wire.ends_with("Bcc: this line is body text and stays.\r\n"));
    }
}
