//! Compose, reply and forward (plan.md E7.4/E7.8). Pure: build a draft, derive a reply or a forward
//! from a parsed message, and serialize to RFC822 with `mail-builder`. No UI, no network.

use anyhow::Result;
use mail_builder::MessageBuilder;

use crate::mime::{ParsedMessage, Recipient};

/// A message being written. Plain text by default (E7.8).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Draft {
    pub message_id: Option<String>,
    pub from_name: Option<String>,
    pub from_addr: Option<String>,
    /// Where answers should go, when not to the From address.
    pub reply_to: Option<String>,
    pub to: Vec<Recipient>,
    pub cc: Vec<Recipient>,
    pub bcc: Vec<Recipient>,
    pub subject: String,
    /// Plain text (always present, E7.8).
    pub body_text: String,
    /// Optional rich alternative, sent as `multipart/alternative` (E7.8).
    pub body_html: Option<String>,
    /// Attachments, sent as `multipart/mixed` (E7.7).
    pub attachments: Vec<Attachment>,
    pub inline_images: Vec<InlineImage>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    /// Ask to be told when it is read (S7.8).
    pub request_receipt: bool,
    /// An invitation or an answer to one, beside the text (backlogv2 S8.4).
    pub calendar: Option<CalendarPart>,
}

/// The iMIP part of a message (RFC 6047).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarPart {
    /// `REQUEST`, `REPLY` or `CANCEL`, as in `ics`.
    pub method: &'static str,
    pub ics: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineImage {
    pub id: String,
    pub image: Attachment,
}

impl InlineImage {
    pub fn marker(&self) -> String {
        format!("[image:{}]", self.id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl Attachment {
    /// The provider size limit is 20 MB for iCloud (E4.20); warn above ~18 MB to leave header room.
    pub const WARN_BYTES: usize = 18 * 1024 * 1024;
}

impl Default for Attachment {
    fn default() -> Self {
        Self {
            filename: String::new(),
            content_type: "application/octet-stream".into(),
            bytes: Vec::new(),
        }
    }
}

/// Serialize a draft to RFC822 bytes. Angular brackets are added around the threading ids.
pub fn build_raw(draft: &Draft) -> Result<Vec<u8>> {
    build(draft, false)
}

pub fn build_draft_raw(draft: &Draft) -> Result<Vec<u8>> {
    build(draft, true)
}

fn build(draft: &Draft, editable: bool) -> Result<Vec<u8>> {
    let addresses = |list: &[Recipient]| -> Vec<(String, String)> {
        list.iter()
            .map(|recipient| {
                (
                    recipient.name.clone().unwrap_or_default(),
                    recipient.address.clone(),
                )
            })
            .collect()
    };

    let mut builder = MessageBuilder::new()
        .from((
            draft.from_name.clone().unwrap_or_default(),
            draft.from_addr.clone().unwrap_or_default(),
        ))
        .to(addresses(&draft.to))
        .subject(draft.subject.clone());
    if let Some(reply_to) = draft.reply_to.as_deref().filter(|to| !to.is_empty()) {
        builder = builder.reply_to(reply_to.to_owned());
    }
    if let Some(from) = draft
        .from_addr
        .as_deref()
        .filter(|from| draft.request_receipt && mailbox_address(from))
    {
        builder = builder.header(
            crate::receipt::REQUEST_HEADER,
            mail_builder::headers::raw::Raw::new(format!("<{from}>")),
        );
    }
    if let Some(id) = draft.message_id.as_deref() {
        builder = builder.message_id(id.to_owned());
    }
    if !draft.cc.is_empty() {
        builder = builder.cc(addresses(&draft.cc));
    }
    if !draft.bcc.is_empty() {
        builder = builder.bcc(addresses(&draft.bcc));
    }
    use mail_builder::mime::MimePart;
    let mut plain = draft.body_text.clone();
    let mut html = draft
        .body_html
        .clone()
        .filter(|html| !html.trim().is_empty());
    let mut images = Vec::new();
    let has_markers = draft
        .inline_images
        .iter()
        .any(|image| plain.contains(&image.marker()));
    if has_markers && html.is_none() {
        html = Some(format!(
            "<div data-snail-compose=\"plain\" dir=\"auto\" style=\"white-space: pre-wrap\">{}</div>",
            escape_html(&plain)
        ));
    }
    for item in &draft.inline_images {
        let marker = item.marker();
        let cid = format!("cid:{}", item.id);
        let Some(html) = html
            .as_mut()
            .filter(|html| html.contains(&marker) || html.contains(&cid))
        else {
            continue;
        };
        // Keep the marker in the plain alternative for editing a saved draft.
        if has_markers {
            *html = html.replace(
                &marker,
                &format!(
                    "<img src=\"{}\" alt=\"{}\">",
                    escape_html(&cid),
                    escape_html(&item.image.filename)
                ),
            );
            if !editable {
                plain = plain.replace(&marker, &format!("[Inline image: {}]", item.image.filename));
            }
        }
        images.push(
            MimePart::new(item.image.content_type.clone(), item.image.bytes.clone())
                .header(
                    "Content-Disposition",
                    mail_builder::headers::content_type::ContentType::new("inline")
                        .attribute("filename", item.image.filename.clone()),
                )
                .cid(item.id.clone()),
        );
    }
    let plain = MimePart::new("text/plain", plain);
    let first = if let Some(html) = html {
        let rich = MimePart::new("text/html", html);
        let rich = if images.is_empty() {
            rich
        } else {
            images.insert(0, rich);
            MimePart::new("multipart/related", images)
        };
        MimePart::new("multipart/alternative", vec![plain, rich])
    } else {
        plain
    };
    let first = match &draft.calendar {
        Some(calendar) => {
            let kind = mail_builder::headers::content_type::ContentType::new("text/calendar")
                .attribute("charset", "utf-8")
                .attribute("method", calendar.method);
            MimePart::new(
                "multipart/alternative",
                vec![first, MimePart::new(kind, calendar.ics.clone())],
            )
        }
        None => first,
    };
    if !draft.attachments.is_empty() {
        let mut parts = vec![first];
        for attachment in &draft.attachments {
            let part = MimePart::new(attachment.content_type.clone(), attachment.bytes.clone())
                .attachment(attachment.filename.clone());
            // RFC 2046 prohibits Base64 or quoted-printable on message/rfc822 itself.
            parts.push(
                if attachment
                    .content_type
                    .eq_ignore_ascii_case("message/rfc822")
                {
                    part.transfer_encoding("8bit")
                } else {
                    part
                },
            );
        }
        builder = builder.body(MimePart::new("multipart/mixed", parts));
    } else {
        builder = builder.body(first);
    }
    if let Some(in_reply_to) = draft.in_reply_to.as_deref().filter(|id| !id.is_empty()) {
        builder = builder.in_reply_to(format!("<{in_reply_to}>"));
    }
    if let Some(references) = draft.references.as_deref().filter(|ids| !ids.is_empty()) {
        builder = builder.references(format!("<{}>", references.replace(' ', "> <")));
    }

    let mut out = Vec::new();
    builder.write_to(&mut out)?;
    Ok(out)
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Look only at the text the sender wrote, not quoted history or signatures.
pub fn mentions_attachment(body: &str) -> bool {
    for line in body.lines() {
        let line = line.trim();
        if line == "--"
            || line.starts_with("---------- Forwarded message")
            || (line.starts_with("On ") && line.ends_with(" wrote:"))
        {
            break;
        }
        if line.starts_with('>') {
            continue;
        }
        let words: Vec<_> = line
            .split(|c: char| !c.is_alphabetic())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect();
        if words.iter().any(|word| {
            matches!(
                word.as_str(),
                "attached" | "attachment" | "attachments" | "attaching"
            )
        }) {
            return true;
        }
    }
    false
}

/// A genuine RFC 5322 redirect. SMTP reads the newest Resent block as its envelope, while
/// recipients see the original headers and body. Never add these headers to a Gmail REST send.
pub fn redirect(original: &[u8], sender: &str, recipients: &[String]) -> Result<Vec<u8>> {
    use anyhow::ensure;
    ensure!(
        !recipients.is_empty() && recipients.len() <= 100,
        "Enter one or more redirect recipients."
    );
    ensure!(
        mailbox_address(sender) && recipients.iter().all(|addr| mailbox_address(addr)),
        "Enter complete email addresses without display names."
    );
    ensure!(
        crate::mime::parse_raw(original).is_ok(),
        "Couldn’t read the original message."
    );
    let (_, domain) = sender.rsplit_once('@').unwrap();
    let date = chrono::Utc::now().to_rfc2822();
    let resent_id = format!("{:032x}@{domain}", rand::random::<u128>());
    let mut out = format!("Resent-Date: {date}\r\nResent-From: <{sender}>\r\nResent-To: {}\r\nResent-Message-ID: <{resent_id}>\r\n",
        recipients.iter().map(|addr| format!("<{addr}>")).collect::<Vec<_>>().join(",\r\n ")).into_bytes();
    out.extend_from_slice(&crate::mime::without_bcc(original));
    Ok(out)
}

pub(crate) fn mailbox_address(address: &str) -> bool {
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    address.len() <= 254
        && !local.is_empty()
        && !domain.is_empty()
        && local
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~.".contains(&c))
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

pub fn forward_attached(original: &ParsedMessage, raw: Vec<u8>, name: String) -> Draft {
    Draft {
        subject: with_prefix(original.subject.as_deref().unwrap_or_default(), "Fwd:"),
        attachments: vec![Attachment {
            filename: name,
            content_type: "message/rfc822".into(),
            bytes: crate::mime::without_bcc(&raw),
        }],
        ..Default::default()
    }
}

pub fn edit_as_new(original: &ParsedMessage, raw: &[u8]) -> Draft {
    let body_text = original
        .plain
        .clone()
        .unwrap_or_else(|| match &original.body {
            crate::mime::Body::Text(text) => text.clone(),
            crate::mime::Body::Html(html) => crate::html::sanitize_document(html).plain_text,
            _ => String::new(),
        });
    Draft {
        to: original.to.clone(),
        cc: original.cc.clone(),
        subject: original.subject.clone().unwrap_or_default(),
        body_text,
        attachments: draft_attachments(original, raw, &[]),
        ..Default::default()
    }
}

fn draft_attachments(
    original: &ParsedMessage,
    raw: &[u8],
    inline: &[InlineImage],
) -> Vec<Attachment> {
    original
        .attachments
        .iter()
        .enumerate()
        .filter(|(_, part)| {
            !inline
                .iter()
                .any(|image| part.content_id.as_deref() == Some(image.id.as_str()))
        })
        .filter_map(|(index, part)| {
            Some(Attachment {
                filename: part
                    .filename
                    .clone()
                    .unwrap_or_else(|| format!("Attachment {}", index + 1)),
                content_type: part
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".into()),
                bytes: crate::mime::attachment_bytes(raw, index)?,
            })
        })
        .collect()
}

pub fn resume(original: &ParsedMessage, raw: &[u8]) -> Draft {
    let mut draft = edit_as_new(original, raw);
    draft.message_id = original.message_id.clone();
    draft.from_addr = original.from_addr.clone();
    draft.from_name = original.from_name.clone();
    draft.reply_to = original.reply_to.first().map(|to| to.address.clone());
    draft.bcc = original.bcc.clone();
    draft.in_reply_to = original.in_reply_to.clone();
    draft.references = original.references.clone();
    draft.request_receipt = crate::receipt::requested_by(raw).is_some();
    if let crate::mime::Body::Html(html) = &original.body {
        for part in crate::mime::inline_images(raw) {
            if !html.contains(&format!("cid:{}", part.content_id)) {
                continue;
            }
            let Some(content_type) = part.content_type.filter(|ty| ty.starts_with("image/")) else {
                continue;
            };
            let filename = original
                .attachments
                .iter()
                .find(|attachment| {
                    attachment.content_id.as_deref() == Some(part.content_id.as_str())
                })
                .and_then(|attachment| attachment.filename.clone())
                .unwrap_or_else(|| "Inline image".into());
            let item = InlineImage {
                id: part.content_id,
                image: Attachment {
                    filename,
                    content_type,
                    bytes: part.bytes,
                },
            };
            draft.inline_images.push(item);
        }
        // Snail's generated HTML mirrors the plain editor. Real rich drafts keep their source.
        draft.body_html = (!html.contains("data-snail-compose=\"plain\"")).then(|| html.clone());
        draft.attachments = draft_attachments(original, raw, &draft.inline_images);
    }
    draft
}

/// The user's address this message was sent to, or was sent from, in the order the user keeps
/// them; what a reply should come from.
pub fn addressed_to<'a>(original: &ParsedMessage, own: &'a [String]) -> Option<&'a str> {
    own.iter()
        .find(|own| {
            original
                .to
                .iter()
                .chain(&original.cc)
                .chain(&original.bcc)
                .map(|recipient| recipient.address.as_str())
                .chain(original.from_addr.as_deref())
                .any(|address| address.eq_ignore_ascii_case(own))
        })
        .map(String::as_str)
}

/// Derive a reply. `self_addr` excludes the user's own address from a reply-all.
pub fn reply(original: &ParsedMessage, self_addr: Option<&str>, all: bool) -> Draft {
    let own: Vec<String> = self_addr.into_iter().map(str::to_owned).collect();
    reply_selected(original, &own, all, None)
}

pub fn reply_selected(
    original: &ParsedMessage,
    own: &[String],
    all: bool,
    selection: Option<&str>,
) -> Draft {
    let mut draft = Draft {
        subject: with_prefix(&original.subject.clone().unwrap_or_default(), "Re:"),
        in_reply_to: original.message_id.clone(),
        references: chain_references(original),
        ..Default::default()
    };

    let is_own = |address: &str| own.iter().any(|own| own.eq_ignore_ascii_case(address));
    // The sender's Reply-To says where answers belong.
    draft.to = original.reply_to.clone();
    if draft.to.is_empty()
        && let Some(address) = &original.from_addr
    {
        draft.to.push(Recipient {
            name: original.from_name.clone(),
            address: address.clone(),
        });
    }

    if all {
        for recipient in original.to.iter().chain(&original.cc) {
            let known = draft
                .to
                .iter()
                .chain(&draft.cc)
                .any(|known| known.address.eq_ignore_ascii_case(&recipient.address));
            if !known && !is_own(&recipient.address) {
                draft.cc.push(recipient.clone());
            }
        }
    }

    draft.body_text = quote_text(original, selection);
    draft
}

/// Derive a forward: the original's headers and body, quoted, with no threading headers.
pub fn forward(original: &ParsedMessage) -> Draft {
    let mut body = String::from("\n\n---------- Forwarded message ----------\n");
    if let Some(from) = &original.from_addr {
        body.push_str(&format!(
            "From: {}{}\n",
            original.from_name.clone().unwrap_or_default(),
            if original.from_name.is_some() {
                format!(" <{from}>")
            } else {
                from.clone()
            }
        ));
    }
    body.push_str(&format!(
        "Subject: {}\n",
        original.subject.clone().unwrap_or_default()
    ));
    body.push_str(&format!(
        "Message-ID: {}\n\n",
        original.message_id.clone().unwrap_or_default()
    ));
    body.push_str(original.plain.as_deref().unwrap_or(""));
    Draft {
        subject: with_prefix(&original.subject.clone().unwrap_or_default(), "Fwd:"),
        body_text: body,
        ..Default::default()
    }
}

/// `On <date>, <from> wrote:` followed by the original, `> `-quoted.
pub fn quote(original: &ParsedMessage) -> String {
    quote_text(original, None)
}

fn quote_text(original: &ParsedMessage, selection: Option<&str>) -> String {
    let from = original
        .from_name
        .clone()
        .or_else(|| original.from_addr.clone())
        .unwrap_or_else(|| "someone".into());
    let when = original
        .date
        .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0))
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format("%a, %b %-d, %Y at %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "an earlier date".into());
    let mut out = format!("\n\nOn {when}, {from} wrote:\n");
    for line in selection
        .filter(|text| !text.trim().is_empty())
        .or(original.plain.as_deref())
        .unwrap_or("")
        .lines()
    {
        if line.is_empty() {
            out.push_str(">\n");
        } else {
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Insert a signature above the quoted text (E7.9), with the standard `-- ` separator.
pub fn with_signature(body: &str, signature: &str) -> String {
    let signature = signature.trim_end();
    if signature.is_empty() {
        return body.to_string();
    }
    match body.find("\n\nOn ") {
        Some(index) => format!(
            "{}\n\n-- \n{signature}\n{}",
            body[..index].trim_end(),
            &body[index..]
        ),
        None => format!("{}\n\n-- \n{signature}\n", body.trim_end()),
    }
}

/// What a draft holds that is worth keeping as a template: no signature and no quoted message,
/// both of which the next message brings itself.
pub fn template_body(body: &str, signature: Option<&str>) -> String {
    let body = swap_signature(body, signature, None);
    let mut kept = Vec::new();
    for line in body.lines() {
        if line.starts_with("---------- Forwarded message")
            || (line.starts_with("On ") && line.ends_with(" wrote:"))
        {
            break;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_owned()
}

/// A template's words in the form the message being written uses.
pub fn template_text(body: &str, template_rich: bool, message_rich: bool) -> String {
    match (template_rich, message_rich) {
        (true, false) => crate::html::sanitize_document(body).plain_text,
        (false, true) => escape_html(body).replace('\n', "<br>\n"),
        _ => body.to_owned(),
    }
}

/// Exchange the signature in a draft when its From address changes. The user's own edits to it
/// are kept: only an untouched `old` is taken out.
pub fn swap_signature(body: &str, old: Option<&str>, new: Option<&str>) -> String {
    let marker = |signature: &str| format!("\n\n-- \n{}\n", signature.trim_end());
    let old = old.filter(|text| !text.trim().is_empty());
    let new = new.filter(|text| !text.trim().is_empty());
    if let Some(at) = old.and_then(|old| body.find(&marker(old)).map(|at| (at, marker(old).len())))
    {
        let (start, len) = at;
        return format!(
            "{}{}{}",
            &body[..start],
            new.map(marker).unwrap_or_default(),
            &body[start + len..]
        );
    }
    match (old, new) {
        // It was edited or removed, so leave the text alone.
        (Some(_), _) | (None, None) => body.to_owned(),
        (None, Some(new)) => with_signature(body, new),
    }
}

/// Ensure a subject carries `Re:`/`Fwd:` exactly once (case-insensitive).
pub fn with_prefix(subject: &str, prefix: &str) -> String {
    let trimmed = subject.trim();
    let lower = trimmed.to_ascii_lowercase();
    let needle = prefix.to_ascii_lowercase();
    if lower.starts_with(&needle) {
        trimmed.to_string()
    } else {
        format!("{prefix} {trimmed}")
    }
}

/// `References` for a reply: the original chain plus the original's own id, deduplicated.
pub fn chain_references(original: &ParsedMessage) -> Option<String> {
    let mut ids: Vec<String> = original
        .references
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    if let Some(id) = &original.message_id {
        if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
            ids.push(id.clone());
        }
    }
    if ids.is_empty() {
        None
    } else {
        Some(ids.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::{Body, Recipient};

    fn original() -> ParsedMessage {
        ParsedMessage {
            cc: Vec::new(),
            bcc: Vec::new(),
            message_id: Some("m2@example.com".into()),
            in_reply_to: Some("m1@example.com".into()),
            references: Some("m0@example.com m1@example.com".into()),
            subject: Some("Almanac geometry".into()),
            from_name: Some("Maya".into()),
            from_addr: Some("maya@example.com".into()),
            reply_to: Vec::new(),
            to: vec![
                Recipient {
                    name: Some("Me".into()),
                    address: "me@example.com".into(),
                },
                Recipient {
                    name: None,
                    address: "other@example.com".into(),
                },
            ],
            date: Some(1_700_000_000),
            preview: Some("The grid checks out".into()),
            plain: Some("The grid checks out.\nSecond line.".into()),
            body: Body::Text("The grid checks out.\nSecond line.".into()),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn a_template_leaves_the_signature_and_quote_behind() {
        let body = with_signature(
            "Dear all,\n\nThe usual.\n\nOn Mon, Ada wrote:\n> Hi\n",
            "Me",
        );
        assert_eq!(template_body(&body, Some("Me")), "Dear all,\n\nThe usual.");
        assert_eq!(template_text("a < b\nc", false, true), "a &lt; b<br>\nc");
        assert_eq!(template_text("a\nb", false, false), "a\nb");
        assert_eq!(template_text("<b>bold</b>", true, false).trim(), "bold");
    }

    #[test]
    fn a_receipt_request_survives_a_saved_draft() {
        let mut draft = Draft {
            from_addr: Some("me@example.org".into()),
            ..Default::default()
        };
        let resumed = |draft: &Draft| {
            let raw = build_draft_raw(draft).unwrap();
            resume(&crate::mime::parse_raw(&raw).unwrap(), &raw).request_receipt
        };
        assert!(!resumed(&draft));
        draft.request_receipt = true;
        assert!(resumed(&draft));
    }

    #[test]
    fn redirect_keeps_body_and_routes_to_only_the_newest_recipients() {
        let original = b"Resent-Date: Tue, 1 Dec 2026 13:00:00 +0000\r\nResent-From: older@example.test\r\nResent-To: prior@example.test\r\nResent-Bcc: blind-prior@example.test\r\nFrom: writer@example.test\r\nTo: old@example.test\r\nBcc: blind@example.test\r\nSubject: Original\r\n\r\nBody remains intact\r\n";
        let recipients = [
            "new@example.test".to_string(),
            "another@example.test".to_string(),
        ];
        let raw = redirect(original, "sender@example.test", &recipients).unwrap();
        let envelope = crate::mime::smtp_envelope(&raw).unwrap();
        assert_eq!(envelope.from, "sender@example.test");
        assert_eq!(envelope.recipients, recipients);
        let text = std::str::from_utf8(&raw).unwrap();
        assert!(text.contains("From: writer@example.test"));
        assert!(text.contains("To: old@example.test"));
        assert!(text.ends_with("Body remains intact\r\n"));
        assert!(!text.contains("blind"));
        assert!(
            redirect(
                original,
                "sender@example.test",
                &["new@example.test\nBcc: stealth@example.test".into()]
            )
            .is_err()
        );
    }

    #[test]
    fn forward_attachment_is_message_rfc822_and_edit_drops_thread_headers() {
        let raw = b"From: writer@example.test\r\nTo: old@example.test\r\nCc: other@example.test\r\nSubject: Original\r\nMessage-ID: <id@example.test>\r\n\r\nBody\r\n";
        let parsed = crate::mime::parse_raw(raw).unwrap();
        let forwarded = forward_attached(&parsed, raw.to_vec(), "Original.eml".into());
        assert!(forwarded.to.is_empty());
        assert_eq!(forwarded.attachments[0].content_type, "message/rfc822");
        let mut sent = forwarded.clone();
        sent.from_addr = Some("me@example.test".into());
        sent.to = vec![Recipient {
            name: None,
            address: "to@example.test".into(),
        }];
        let encoded = build_raw(&sent).unwrap();
        assert_eq!(crate::mime::attachment_bytes(&encoded, 0).unwrap(), raw);
        let edit = edit_as_new(&parsed, raw);
        assert!(edit.in_reply_to.is_none());
        assert!(edit.references.is_none());
        assert_eq!(edit.cc[0].address, "other@example.test");
        assert!(edit.body_text.contains("Body"));
    }

    #[test]
    fn reply_sets_threading_headers_and_quotes() {
        let draft = reply(&original(), Some("me@example.com"), false);
        assert_eq!(draft.subject, "Re: Almanac geometry");
        assert_eq!(draft.in_reply_to.as_deref(), Some("m2@example.com"));
        assert_eq!(
            draft.references.as_deref(),
            Some("m0@example.com m1@example.com m2@example.com")
        );
        assert_eq!(draft.to[0].address, "maya@example.com");
        assert!(draft.cc.is_empty(), "plain reply does not cc");
        assert!(draft.body_text.contains("> The grid checks out."));
        assert!(draft.body_text.contains("wrote:"));
    }

    #[test]
    fn reply_all_excludes_the_user_and_the_original_sender() {
        let draft = reply(&original(), Some("me@example.com"), true);
        let addresses: Vec<&str> = draft.cc.iter().map(|r| r.address.as_str()).collect();
        assert!(!addresses.contains(&"me@example.com"), "not to self");
        assert!(
            !addresses.contains(&"maya@example.com"),
            "not to the sender again"
        );
        assert!(addresses.contains(&"other@example.com"));
    }

    #[test]
    fn replies_follow_reply_to_keep_cc_and_leave_out_every_own_address() {
        let message = crate::mime::parse_raw(
            b"From: Maya <maya@example.com>\r\nReply-To: desk@example.com\r\n\
              To: ME+shop@example.com, other@example.com\r\n\
              Cc: me@example.com, desk@example.com, third@example.com\r\n\
              Date: Tue, 1 Dec 2026 13:00:00 +0000\r\nSubject: Hi\r\n\r\nHello\r\n",
        )
        .unwrap();
        let own = ["me@example.com".to_string(), "me+shop@example.com".into()];
        let draft = reply_selected(&message, &own, true, None);
        assert_eq!(draft.to[0].address, "desk@example.com");
        let cc: Vec<&str> = draft.cc.iter().map(|r| r.address.as_str()).collect();
        assert_eq!(cc, ["other@example.com", "third@example.com"]);
        assert!(draft.body_text.contains("2026 at "), "a date people read");
        assert_eq!(addressed_to(&message, &own[1..]), Some(own[1].as_str()));
        assert_eq!(addressed_to(&message, &["x@example.com".into()]), None);
    }

    #[test]
    fn reply_to_is_written_and_kept_in_a_draft() {
        let draft = Draft {
            from_addr: Some("shop@example.com".into()),
            reply_to: Some("help@example.com".into()),
            ..Default::default()
        };
        let raw = build_raw(&draft).unwrap();
        let resumed = resume(&crate::mime::parse_raw(&raw).unwrap(), &raw);
        assert_eq!(resumed.reply_to.as_deref(), Some("help@example.com"));
    }

    #[test]
    fn changing_the_from_address_exchanges_only_an_untouched_signature() {
        let body = with_signature("Hello\n\nOn Monday, Maya wrote:\n> Hi", "Me");
        let swapped = swap_signature(&body, Some("Me"), Some("The shop"));
        assert_eq!(
            swapped,
            with_signature("Hello\n\nOn Monday, Maya wrote:\n> Hi", "The shop")
        );
        assert_eq!(
            swap_signature(&swapped, Some("The shop"), None),
            "Hello\n\nOn Monday, Maya wrote:\n> Hi"
        );
        assert_eq!(swap_signature("Edited", Some("Me"), Some("Shop")), "Edited");
        assert!(swap_signature("Hello", None, Some("Shop")).contains("-- \nShop"));
    }

    #[test]
    fn attachments_and_html_round_trip() {
        let mut draft = Draft {
            to: vec![Recipient {
                name: None,
                address: "a@b.c".into(),
            }],
            from_addr: Some("me@example.com".into()),
            subject: "files".into(),
            body_text: "see attached".into(),
            body_html: Some("<p>see attached</p>".into()),
            attachments: vec![Attachment {
                filename: "report.pdf".into(),
                content_type: "application/pdf".into(),
                bytes: b"PDFBYTES".to_vec(),
            }],
            ..Default::default()
        };
        draft.from_name = Some("Me".into());
        let raw = build_raw(&draft).unwrap();
        let parsed = crate::mime::parse_raw(&raw).unwrap();
        assert!(
            matches!(parsed.body, Body::Html(_)),
            "html alternative wins for display"
        );
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(
            parsed.attachments[0].filename.as_deref(),
            Some("report.pdf")
        );
    }

    #[test]
    fn signature_is_inserted_above_the_quote() {
        let body = "thanks\n\nOn 1700000000, Maya wrote:\n> hi";
        let signed = with_signature(body, "— Sanjee");
        assert!(signed.contains("-- \n— Sanjee"));
        assert!(
            signed.find("— Sanjee").unwrap() < signed.find("> hi").unwrap(),
            "signature must precede the quote"
        );
        // An empty signature is a no-op.
        assert_eq!(with_signature(body, "  "), body);
    }

    #[test]
    fn subject_prefix_is_not_doubled() {
        assert_eq!(with_prefix("Almanac", "Re:"), "Re: Almanac");
        assert_eq!(with_prefix("Re: Almanac", "Re:"), "Re: Almanac");
        assert_eq!(with_prefix("RE: Almanac", "Re:"), "RE: Almanac");
    }

    #[test]
    fn forward_has_no_threading_headers() {
        let draft = forward(&original());
        assert_eq!(draft.subject, "Fwd: Almanac geometry");
        assert!(draft.in_reply_to.is_none());
        assert!(draft.references.is_none());
        assert!(draft.body_text.contains("Forwarded message"));
    }

    #[test]
    fn build_raw_round_trips_through_the_parser() {
        let mut draft = reply(&original(), Some("me@example.com"), false);
        draft.from_name = Some("Me".into());
        draft.from_addr = Some("me@example.com".into());
        let raw = build_raw(&draft).unwrap();
        let parsed = crate::mime::parse_raw(&raw).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("Re: Almanac geometry"));
        assert_eq!(parsed.in_reply_to.as_deref(), Some("m2@example.com"));
        assert!(
            parsed
                .references
                .as_deref()
                .unwrap()
                .contains("m2@example.com")
        );
        assert_eq!(parsed.to[0].address, "maya@example.com");
        assert!(matches!(parsed.body, Body::Text(_)));
    }

    #[test]
    fn an_invitation_travels_beside_the_text() {
        let raw = build_raw(&Draft {
            from_addr: Some("me@example.com".into()),
            subject: "Invitation: Lunch".into(),
            body_text: "Lunch".into(),
            calendar: Some(CalendarPart {
                method: "REQUEST",
                ics: "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n".into(),
            }),
            ..Default::default()
        })
        .unwrap();
        let text = String::from_utf8(raw).unwrap();
        // Outlook looks for the method here, not in the calendar.
        assert!(text.contains("multipart/alternative"), "{text}");
        assert!(text.contains("text/calendar"));
        assert!(text.contains("method=\"REQUEST\"") || text.contains("method=REQUEST"));
        assert!(!text.contains("multipart/mixed") && !text.contains("Content-Disposition"));
    }

    #[test]
    fn reply_quotes_the_selected_text_and_only_it() {
        let message = original();
        let selected = reply_selected(&message, &[], true, Some("grid checks\nSecond"));
        assert!(selected.body_text.ends_with("> grid checks\n> Second\n"));
        assert!(!selected.body_text.contains("Second line."));
        assert_eq!(selected.in_reply_to, message.message_id);
        assert_eq!(
            reply_selected(&message, &[], false, Some(" \n")),
            reply(&message, None, false)
        );
    }

    #[test]
    fn attachment_reminder_ignores_quoted_mail_and_signatures() {
        assert!(mentions_attachment("Hi, the report is ATTACHED!\n"));
        assert!(mentions_attachment("I'm attaching the report."));
        assert!(!mentions_attachment(
            "Thanks!\n> Please see attached.\n\n-- \nAttachment info"
        ));
        assert!(!mentions_attachment(
            "See below\n---------- Forwarded message ----------\nThe file is attached."
        ));
        assert!(!mentions_attachment("The parts became detached."));
    }

    #[test]
    fn inline_image_round_trips_without_becoming_a_regular_attachment() {
        let image = InlineImage {
            id: "test-inline@snail".into(),
            image: Attachment {
                filename: "picture.png".into(),
                content_type: "image/png".into(),
                bytes: vec![0x89, 0x50, 0xff],
            },
        };
        let draft = Draft {
            message_id: Some("draft@example.org".into()),
            from_addr: Some("sender@example.org".into()),
            bcc: vec![Recipient {
                name: None,
                address: "hidden@example.org".into(),
            }],
            body_text: format!("Before <tag>\n{}\nAfter", image.marker()),
            inline_images: vec![image.clone()],
            attachments: vec![Attachment {
                filename: "notes.txt".into(),
                content_type: "text/plain".into(),
                bytes: b"notes".to_vec(),
            }],
            ..Default::default()
        };
        let raw = build_draft_raw(&draft).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("multipart/related"));
        let parsed = crate::mime::parse_raw(&raw).unwrap();
        let Body::Html(html) = &parsed.body else {
            panic!("Inline CID should have an HTML alternative")
        };
        assert!(html.contains("cid:test-inline@snail") && html.contains("Before &lt;tag&gt;"));
        let restored = resume(&parsed, &raw);
        assert_eq!(restored.inline_images, vec![image]);
        assert_eq!(restored.attachments, draft.attachments);
        assert!(restored.body_html.is_none());
        assert!(restored.body_text.contains("[image:test-inline@snail]"));
        assert_eq!(restored.message_id, draft.message_id);
        assert_eq!(restored.bcc, draft.bcc);
        let sent = crate::mime::parse_raw(&build_raw(&restored).unwrap()).unwrap();
        assert!(sent.plain.unwrap().contains("[Inline image: picture.png]"));
        let mut cleared = restored;
        cleared.body_text = "Deleted the image".into();
        assert!(crate::mime::inline_images(&build_raw(&cleared).unwrap()).is_empty());
    }
}
