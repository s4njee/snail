//! The MIME boundary for CMS mail, independent of the certificate store and crypto provider.

use base64::Engine as _;
use mail_parser::{HeaderName, MessageParser, MimeHeaders};

pub enum Envelope {
    Detached,
    Opaque { bytes: Vec<u8>, signed: bool },
}

pub fn is_smime(raw: &[u8]) -> bool {
    let header = &raw[..raw.len().min(128 * 1024)];
    let Some(message) = MessageParser::default().parse_headers(header) else {
        return false;
    };
    let Some(content) = message.parts.first().and_then(MimeHeaders::content_type) else {
        return false;
    };
    let subtype = content.subtype().unwrap_or("").to_ascii_lowercase();
    (content.ctype().eq_ignore_ascii_case("application")
        && matches!(subtype.as_str(), "pkcs7-mime" | "x-pkcs7-mime"))
        || (content.ctype().eq_ignore_ascii_case("multipart")
            && subtype == "signed"
            && content.attribute("protocol").is_some_and(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "application/pkcs7-signature" | "application/x-pkcs7-signature"
                )
            }))
}

pub fn envelope(raw: &[u8]) -> Option<Envelope> {
    let raw = &*crate::mime::bounded(raw);
    let message = MessageParser::default().parse(raw)?;
    let root = message.parts.first()?;
    let content = root.content_type()?;
    let subtype = content.subtype()?.to_ascii_lowercase();
    if content.ctype().eq_ignore_ascii_case("multipart") && subtype == "signed" {
        let protocol = content.attribute("protocol")?.to_ascii_lowercase();
        if matches!(
            protocol.as_str(),
            "application/pkcs7-signature" | "application/x-pkcs7-signature"
        ) {
            return Some(Envelope::Detached);
        }
    }
    if content.ctype().eq_ignore_ascii_case("application")
        && matches!(subtype.as_str(), "pkcs7-mime" | "x-pkcs7-mime")
    {
        let signed = content
            .attribute("smime-type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("signed-data"));
        return Some(Envelope::Opaque {
            bytes: root.contents().to_vec(),
            signed,
        });
    }
    None
}

pub fn sender(raw: &[u8]) -> Option<String> {
    let message = MessageParser::default().parse_headers(raw)?;
    if message
        .headers()
        .iter()
        .filter(|field| field.name == HeaderName::From)
        .count()
        != 1
    {
        return None;
    }
    let mut from = message.from()?.iter();
    let address = from.next()?.address()?.to_owned();
    if from.next().is_some() {
        return None;
    }
    Some(address)
}

/// Opaque signed or enveloped application/pkcs7-mime, with RFC 2045 Base64 line wrapping.
pub fn entity(data: &[u8], signed: bool) -> Vec<u8> {
    let kind = if signed {
        "signed-data"
    } else {
        "enveloped-data"
    };
    let mut out=format!("Content-Type: application/pkcs7-mime; smime-type={kind}; name=\"smime.p7m\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7m\"\r\n\r\n").into_bytes();
    for chunk in data.chunks(57) {
        out.extend_from_slice(
            base64::engine::general_purpose::STANDARD
                .encode(chunk)
                .as_bytes(),
        );
        out.extend_from_slice(b"\r\n");
    }
    out
}
