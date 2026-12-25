//! Read receipts (RFC 8098, backlogv2 S7.8). Asking is one header. Answering is a message of its
//! own, built only when the person presses the button: nothing here runs when mail is opened.

use anyhow::{Result, ensure};
use mail_builder::MessageBuilder;
use mail_builder::headers::content_type::ContentType;
use mail_builder::headers::raw::Raw;
use mail_builder::mime::MimePart;
use mail_parser::MessageParser;

use crate::mime::ParsedMessage;

pub const REQUEST_HEADER: &str = "Disposition-Notification-To";

/// Who asked to be told that this message was read. A request that names several people, or
/// something that is not an address, is ignored, and so is one on an automatic message, because
/// answering those is how receipts turn into loops and address harvesting.
pub fn requested_by(raw: &[u8]) -> Option<String> {
    let message = MessageParser::default().parse_headers(raw)?;
    let automatic = message
        .header_raw("Auto-Submitted")
        .is_some_and(|value| !value.trim().eq_ignore_ascii_case("no"));
    if automatic {
        return None;
    }
    let mut parts = message
        .header_values(REQUEST_HEADER)
        .filter_map(|value| value.as_text().map(str::to_owned))
        .collect::<Vec<_>>();
    if parts.is_empty() {
        parts.extend(message.header_raw(REQUEST_HEADER).map(str::to_owned));
    }
    let [value] = parts.as_slice() else {
        return None;
    };
    let value = value.trim();
    let address = match value.rsplit_once('<') {
        Some((name, rest)) => {
            let name = name.trim();
            let quoted = name.len() > 1
                && name.starts_with('"')
                && name.ends_with('"')
                && name.matches('"').count() == 2;
            if !quoted && name.contains([',', ';', '<', '@']) {
                return None;
            }
            rest.strip_suffix('>')?
        }
        None => value,
    }
    .trim();
    crate::compose::mailbox_address(address).then(|| address.to_owned())
}

/// The answer: a short sentence for people and the fields other mail programs read. It says the
/// message was shown, that a person chose to say so, and nothing about the device or the app.
pub fn answer(
    original: &ParsedMessage,
    from_name: Option<&str>,
    from: &str,
    to: &str,
    now: i64,
) -> Result<Vec<u8>> {
    ensure!(
        crate::compose::mailbox_address(from) && crate::compose::mailbox_address(to),
        "The receipt has no usable address."
    );
    let subject = original.subject.as_deref().unwrap_or("(no subject)");
    let when = chrono::DateTime::from_timestamp(now, 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%-d %B %Y, %H:%M");
    let text = format!(
        "Your message “{subject}” was displayed on {when}.\r\n\r\nThis does not mean it was read in full or agreed to.\r\n"
    );
    let mut fields = format!("Final-Recipient: rfc822; {from}\r\n");
    if let Some(id) = original
        .message_id
        .as_deref()
        .filter(|id| !id.contains(['\r', '\n']))
    {
        fields.push_str(&format!("Original-Message-ID: <{id}>\r\n"));
    }
    fields.push_str("Disposition: manual-action/MDN-sent-manually; displayed\r\n");
    let report = MimePart::new(
        ContentType::new("multipart/report").attribute("report-type", "disposition-notification"),
        vec![
            MimePart::new("text/plain", text),
            MimePart::new("message/disposition-notification", fields.into_bytes())
                .transfer_encoding("7bit"),
        ],
    );
    let domain = from
        .rsplit_once('@')
        .map_or("localhost", |(_, domain)| domain);
    let mut builder = MessageBuilder::new()
        .from((from_name.unwrap_or_default().to_owned(), from.to_owned()))
        .to(to.to_owned())
        .subject(format!("Displayed: {subject}"))
        .message_id(format!("{:032x}@{domain}", rand::random::<u128>()))
        .header("Auto-Submitted", Raw::new("auto-replied"));
    if let Some(id) = original.message_id.as_deref() {
        builder = builder.in_reply_to(format!("<{id}>"));
    }
    let mut out = Vec::new();
    builder.body(report).write_to(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(line: &str) -> Vec<u8> {
        format!("From: Ada <ada@example.com>\r\nTo: me@example.org\r\nMessage-ID: <one@example.com>\r\nSubject: Caf\u{e9}\r\n{line}\r\nHello\r\n").into_bytes()
    }

    #[test]
    fn only_one_plain_address_can_ask() {
        let ask = |line: &str| requested_by(&asked(line));
        assert_eq!(
            ask("Disposition-Notification-To: Ada <ada@example.com>\r\n").as_deref(),
            Some("ada@example.com")
        );
        assert_eq!(
            ask("disposition-notification-to: ada@example.com\r\n").as_deref(),
            Some("ada@example.com")
        );
        for refused in [
            "",
            "Disposition-Notification-To: \r\n",
            "Disposition-Notification-To: a@example.com, b@example.com\r\n",
            "Disposition-Notification-To: Ada <a@example.com>, Bob <b@example.com>\r\n",
            "Disposition-Notification-To: a@example.com\r\nDisposition-Notification-To: b@example.com\r\n",
            "Disposition-Notification-To: nobody\r\n",
            "Disposition-Notification-To: ada@example.com\r\nAuto-Submitted: auto-generated\r\n",
        ] {
            assert_eq!(ask(refused), None, "{refused}");
        }
    }

    #[test]
    fn the_answer_is_a_disposition_report() {
        let original = crate::mime::parse_raw(&asked("")).unwrap();
        let raw = answer(
            &original,
            Some("Me"),
            "me@example.org",
            "ada@example.com",
            0,
        )
        .unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.contains("multipart/report"));
        assert!(text.contains("report-type=\"disposition-notification\""));
        assert!(text.contains(
            "Content-Type: message/disposition-notification\r\nContent-Transfer-Encoding: 7bit\r\n\r\nFinal-Recipient: rfc822; me@example.org\r\nOriginal-Message-ID: <one@example.com>\r\nDisposition: manual-action/MDN-sent-manually; displayed\r\n"
        ), "{text}");
        assert!(text.contains("Auto-Submitted: auto-replied"));
        let parsed = crate::mime::parse_raw(&raw).unwrap();
        assert_eq!(parsed.to[0].address, "ada@example.com");
        assert_eq!(parsed.in_reply_to.as_deref(), Some("one@example.com"));
        // It never asks for a receipt of its own.
        assert_eq!(requested_by(&raw), None);
        assert!(answer(&original, None, "me@example.org", "a@b, c@d", 0).is_err());
    }
}
