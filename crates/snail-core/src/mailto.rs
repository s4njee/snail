//! RFC 6068 external compose requests. Only fields the compose UI exposes are accepted.

use anyhow::{Context, Result, bail, ensure};

use crate::compose::Draft;
use crate::mime::Recipient;

const MAX_MAILTO_BYTES: usize = 64 * 1024;
const MAX_RECIPIENTS: usize = 200;

pub fn parse(uri: &str) -> Result<Draft> {
    let (scheme, value) = uri.split_once(':').context("Not a mailto link")?;
    ensure!(scheme.eq_ignore_ascii_case("mailto"), "Not a mailto link");
    ensure!(
        uri.len() <= MAX_MAILTO_BYTES,
        "This mailto link is too long."
    );
    ensure!(
        !value.contains('#'),
        "A mailto link cannot contain a fragment."
    );
    let (path, query) = value.split_once('?').unwrap_or((value, ""));
    let mut draft = Draft::default();
    addresses(path, &mut draft.to)?;
    let (mut subject, mut body) = (false, false);
    for field in query.split('&').filter(|field| !field.is_empty()) {
        let (raw_name, raw_value) = field.split_once('=').context("Malformed mailto field")?;
        match decode(raw_name)?.to_ascii_lowercase().as_str() {
            "to" => addresses(raw_value, &mut draft.to)?,
            "cc" => addresses(raw_value, &mut draft.cc)?,
            "subject" if !subject => {
                draft.subject = decode(raw_value)?;
                ensure!(
                    !draft.subject.chars().any(char::is_control),
                    "Invalid mail subject"
                );
                subject = true;
            }
            "body" if !body => {
                let decoded = decode(raw_value)?;
                ensure!(
                    !decoded
                        .chars()
                        .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t')),
                    "Invalid mail body"
                );
                draft.body_text = decoded.replace("\r\n", "\n").replace('\r', "\n");
                body = true;
            }
            "subject" | "body" => bail!("A mailto link sets a field more than once"),
            // Ignore From, Bcc, attachments and arbitrary headers. The link never sends mail.
            _ => {}
        }
        ensure!(
            draft.to.len() + draft.cc.len() <= MAX_RECIPIENTS,
            "Too many mailto recipients"
        );
    }
    Ok(draft)
}

fn addresses(value: &str, into: &mut Vec<Recipient>) -> Result<()> {
    // Delimiters are unescaped commas. Accept commonly emitted encoded list separators too,
    // but never split a comma inside a quoted local part.
    let value = decode(value)?;
    ensure!(
        !value.chars().any(char::is_control),
        "Invalid mail recipient"
    );
    let mut start = 0;
    let (mut quoted, mut escaped) = (false, false);
    for (index, ch) in value
        .char_indices()
        .chain(std::iter::once((value.len(), ',')))
    {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                let address = value[start..index].trim();
                if !address.is_empty() {
                    // RFC 6068 names an addr-spec, not a display-name header or a group.
                    let (local, domain) =
                        address.rsplit_once('@').context("Invalid mail recipient")?;
                    ensure!(
                        !local.is_empty()
                            && !domain.is_empty()
                            && !domain
                                .chars()
                                .any(|ch| ch.is_whitespace() || "<>,;:@\"".contains(ch))
                            && ((local.starts_with('"') && local.ends_with('"'))
                                || (!local
                                    .chars()
                                    .any(|ch| ch.is_whitespace() || "<>,;:@\"".contains(ch)))),
                        "Invalid mail recipient"
                    );
                    ensure!(into.len() < MAX_RECIPIENTS, "Too many mailto recipients");
                    into.push(Recipient {
                        name: None,
                        address: address.into(),
                    });
                }
                start = index.saturating_add(1);
            }
            _ => {}
        }
    }
    ensure!(
        !quoted && !escaped && start == value.len() + 1,
        "Unterminated mail recipient"
    );
    Ok(())
}

fn decode(text: &str) -> Result<String> {
    let mut bytes = text.bytes();
    let mut result = Vec::with_capacity(text.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut digit = || bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let high = digit().context("Invalid mailto percent encoding")?;
            let low = digit().context("Invalid mailto percent encoding")?;
            result.push((high * 16 + low) as u8);
        } else {
            // This is a URI, not a submitted HTML form. A plus is a literal plus.
            result.push(byte);
        }
    }
    String::from_utf8(result).context("mailto field is not UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_utf8_placeholder_keys_and_a_literal_plus() {
        let draft=parse("MAILTO:a+b@example.test,to2@example.test?CC=copy%40example.test&Subject=Caf%C3%A9%20%26%20tea&body=A%0D%0AB+%20%25&bcc=hidden@example.test&From=spoof@example.test").unwrap();
        assert_eq!(draft.to[0].address, "a+b@example.test");
        assert_eq!(draft.to[1].address, "to2@example.test");
        assert_eq!(draft.cc[0].address, "copy@example.test");
        assert_eq!(draft.subject, "Café & tea");
        assert_eq!(draft.body_text, "A\nB+ %");
        assert!(draft.bcc.is_empty() && draft.from_addr.is_none());
        assert_eq!(
            parse("mailto:%22a%2Cb%22@example.test").unwrap().to[0].address,
            "\"a,b\"@example.test"
        );
    }

    #[test]
    fn rejects_control_injection_bad_encoding_and_non_mailto_links() {
        for uri in [
            "mailto:a@example.test?subject=Hello%0d%0aBcc:fake@example.test",
            "mailto:a@example.test%0a?body=hello",
            "mailto:?subject=%2",
            "mailto:?body=%FF",
            "mailto:a@example.test#fragment",
            "https://example.test/",
        ] {
            assert!(parse(uri).is_err(), "{uri}");
        }
        assert!(parse("mailto:?subject=Feedback").is_ok());
    }
}
