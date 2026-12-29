//! A bound on messages attached inside messages (backlogv2 S3.3).
//!
//! `mail-parser` keeps each attached message inside the one that carries it. Freeing such a chain
//! recurses once per message, and copying one out of an encoded attachment also copies the whole
//! attachment once per message. Ten thousand of them fit in a small mail, and a stack overflow
//! cannot be caught: it would end Snail each time the mail was read.
//!
//! The parser takes a part for a message only when its `Content-Type` header holds the word
//! `rfc822` or `global`, or when it sits in a multipart whose header holds `digest`. Those words
//! are counted before parsing. Where there are too many they are overwritten, so the parts become
//! ordinary attachments with the same bytes. Nothing moves, and offsets still fit the original.

use std::borrow::Cow;
use std::ops::Range;

use mail_parser::{Encoding, MessageParser, PartType};

/// Attached messages in one mail. A mailing-list digest can carry dozens, side by side.
const MAX_MESSAGES: usize = 200;
/// The same inside an encoded attachment, where each one costs a copy of the attachment.
const MAX_ENCODED: usize = 20;
/// How many encodings deep `mail-parser` looks.
const MAX_LAYERS: usize = 3;

const WORDS: [&[u8]; 3] = [b"rfc822", b"global", b"digest"];

/// `raw`, changed only if parsing it as it stands could exhaust the stack or memory.
pub(crate) fn bounded(raw: &[u8]) -> Cow<'_, [u8]> {
    let words = message_words(raw);
    if words.is_empty() {
        return Cow::Borrowed(raw);
    }
    let masked = masked(raw, &words);
    if words.len() > MAX_MESSAGES || hides_too_many(&masked, MAX_LAYERS) {
        log::warn!("a mail nests too many messages; they are kept as plain attachments");
        return Cow::Owned(masked);
    }
    Cow::Borrowed(raw)
}

/// Whether an encoded part of `masked`, which holds no message the parser would open, carries more
/// messages than [`MAX_ENCODED`].
fn hides_too_many(masked: &[u8], layers: usize) -> bool {
    let Some(message) = MessageParser::default().parse(masked) else {
        return false;
    };
    message
        .parts
        .iter()
        .filter(|part| part.encoding != Encoding::None)
        .any(|part| {
            // Parts that were masked come out as bytes, whatever they hold.
            let (PartType::Binary(bytes) | PartType::InlineBinary(bytes)) = &part.body else {
                return false;
            };
            let words = message_words(bytes);
            words.len() > MAX_ENCODED
                || (layers > 1
                    && !words.is_empty()
                    && hides_too_many(&self::masked(bytes, &words), layers - 1))
        })
}

fn masked(raw: &[u8], words: &[Range<usize>]) -> Vec<u8> {
    let mut bytes = raw.to_vec();
    for word in words {
        bytes[word.clone()].fill(b'x');
    }
    bytes
}

/// Where the words that make a part a message stand in the `Content-Type` headers of `raw`, and in
/// any text that looks like one.
fn message_words(raw: &[u8]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(dash) = raw[at..].iter().position(|byte| *byte == b'-') {
        let dash = at + dash;
        at = dash + 1;
        let Some(value) = after_name(raw, dash) else {
            continue;
        };
        let end = value_end(raw, value);
        let mut word = value;
        while word < end {
            match WORDS.iter().find(|known| {
                raw.get(word..word + known.len())
                    .is_some_and(|bytes| bytes.eq_ignore_ascii_case(known))
            }) {
                Some(known) => {
                    found.push(word..word + known.len());
                    word += known.len();
                }
                None => word += 1,
            }
        }
        at = end;
    }
    found
}

/// Where the value starts, if the dash at `dash` is the one in `Content-Type`. The parser reads a
/// header name without the white space in it, so `Con tent - Type` is one too.
fn after_name(raw: &[u8], dash: usize) -> Option<usize> {
    let inside = |byte: &u8| *byte == b'\n' || !byte.is_ascii_whitespace();
    let mut before = raw[..dash].iter().rev().filter(|byte| inside(byte));
    if !b"tnetnoc".iter().all(|letter| {
        before
            .next()
            .is_some_and(|byte| byte.eq_ignore_ascii_case(letter))
    }) {
        return None;
    }
    let mut after = raw
        .iter()
        .enumerate()
        .skip(dash + 1)
        .filter(|(_, byte)| inside(byte));
    let mut end = dash;
    for letter in b"type" {
        let (at, _) = after
            .next()
            .filter(|(_, byte)| byte.eq_ignore_ascii_case(letter))?;
        end = at;
    }
    Some(end + 1)
}

/// The end of a header value: the first line break not followed by a space or tab.
fn value_end(raw: &[u8], from: usize) -> usize {
    let mut at = from;
    while let Some(line) = raw[at..].iter().position(|byte| *byte == b'\n') {
        at += line + 1;
        if !matches!(raw.get(at), Some(b' ' | b'\t')) {
            return at;
        }
    }
    raw.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn chain(length: usize) -> String {
        "Content-Type: message/rfc822\r\n\r\n".repeat(length) + "Subject: Last\r\n\r\nHello\r\n"
    }

    fn encoded(inner: &str) -> String {
        format!(
            "Content-Type: message/rfc822; name=a.eml\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            base64::engine::general_purpose::STANDARD.encode(inner)
        )
    }

    #[test]
    fn ordinary_mail_is_left_as_it_is() {
        let digest = "Content-Type: multipart/digest; boundary=b\r\n\r\n".to_string()
            + &"--b\r\n\r\nSubject: One\r\n\r\nText\r\n".repeat(500)
            + "--b--\r\n";
        for mail in [chain(0), chain(8), encoded(&chain(8)), digest] {
            assert!(matches!(bounded(mail.as_bytes()), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn long_chains_are_cut_in_every_layer() {
        let long = chain(30_000);
        for mail in [
            long.clone(),
            encoded(&long),
            encoded(&encoded(&long)),
            encoded(&encoded(&encoded(&long))),
            long.replace("rfc822", "GLOBAL"),
            long.replace("message/rfc822", "message/ (a)\r\n\tRfc822"),
            long.replace("Content-Type:", "CONTENT-TYPE :"),
            long.replace("Content-Type:", ":Con \rtent\t-  Ty pe:"),
        ] {
            let safe = bounded(mail.as_bytes());
            assert!(matches!(safe, Cow::Owned(_)), "{}", &mail[..90]);
            assert_eq!(safe.len(), mail.len());
            let message = MessageParser::default().parse(&safe).unwrap();
            assert!(message.parts.iter().all(|part| part.message().is_none()));
        }
    }

    #[test]
    fn a_cut_message_keeps_its_bytes() {
        let inner = encoded(&chain(40));
        let raw =
            format!("Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n{inner}\r\n--b--\r\n");
        let attachment = crate::mime::attachment_bytes(raw.as_bytes(), 0).unwrap();
        assert_eq!(attachment, chain(40).into_bytes());
    }
}
