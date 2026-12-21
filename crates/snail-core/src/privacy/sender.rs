//! Interpret a receiving provider's report, not the sender's claims. No local authentication
//! result or positive “verified” state is inferred from message headers.
use mail_parser::{HeaderName, Host, MessageParser};

const GMAIL_AUTH_SERVER: &str = "mx.google.com";
const MAX_HEADER_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SenderWarning {
    pub domain: String,
    pub spf: Option<&'static str>,
    pub dkim: Vec<&'static str>,
}

/// Only use for actually received mail from the Gmail API. For an imported EML, a generic IMAP
/// account, or a forward's nested headers, the caller cannot assert this trust boundary.
pub fn gmail_sender_warning(raw: &[u8]) -> Option<SenderWarning> {
    let header_bytes = &raw[..raw.len().min(MAX_HEADER_BYTES)];
    let header_len = header_bytes
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .map(|at| at + 4)
        .or_else(|| {
            header_bytes
                .windows(2)
                .position(|bytes| bytes == b"\n\n")
                .map(|at| at + 2)
        })?;
    let message = MessageParser::default().parse_headers(&raw[..header_len])?;
    let headers = message.headers();
    if headers
        .iter()
        .filter(|header| header.name == HeaderName::From)
        .count()
        != 1
    {
        return None;
    }
    let mut from = message.from()?.iter();
    let claimed = from.next()?.address()?.rsplit_once('@')?.1;
    if from.next().is_some() {
        return None;
    }
    let domain = domain_only(claimed)?;
    if !protected_domain(&domain) {
        return None;
    }

    // Gmail's ingress trace, never an older result inside a forwarded message. The first
    // relevant Received by the exact ingress host must be in the initial trace section. Gmail's
    // results can follow Received-SPF. Do not skip another Received or arbitrary message header
    // to find an authserv-id that happens to match.
    let mut report = None;
    for (index, header) in headers.iter().take(64).enumerate() {
        if header.name == HeaderName::From || header.name == HeaderName::Subject {
            break;
        }
        if header.name != HeaderName::Received {
            continue;
        }
        let Some(received) = header.value.as_received() else {
            continue;
        };
        if !matches!(received.by(),Some(Host::Name(host)) if host.trim_end_matches('.').eq_ignore_ascii_case(GMAIL_AUTH_SERVER))
        {
            continue;
        }
        let prior = index.checked_sub(1).and_then(|at| headers.get(at));
        let after = headers[index + 1..]
            .iter()
            .take(4)
            .find(|item| !item.name.as_str().eq_ignore_ascii_case("Received-SPF"));
        let adjacent = [prior, after]
            .into_iter()
            .flatten()
            .filter(|item| {
                item.name
                    .as_str()
                    .eq_ignore_ascii_case("Authentication-Results")
            })
            .collect::<Vec<_>>();
        if adjacent.len() != 1 {
            return None;
        }
        let chosen = adjacent[0];
        report =
            std::str::from_utf8(raw.get(chosen.offset_start as usize..chosen.offset_end as usize)?)
                .ok();
        break;
    }
    let cleaned = without_comments(report?)?;
    let mut clauses = cleaned.split(';');
    let mut service = clauses.next()?.split_ascii_whitespace();
    if !service
        .next()?
        .trim_matches('"')
        .eq_ignore_ascii_case(GMAIL_AUTH_SERVER)
        || service.next().is_some_and(|version| version != "1")
        || service.next().is_some()
    {
        return None;
    }
    let mut spf = None;
    let mut dkim = Vec::new();
    let mut dmarc_failed = false;
    let mut dmarc_seen = false;
    for clause in clauses {
        let clause = clause.trim();
        let Some((method, after_equal)) = clause.split_once('=') else {
            continue;
        };
        let mut rest = after_equal.split_ascii_whitespace();
        let Some(result) = rest.next().and_then(known_result) else {
            continue;
        };
        match method.trim().to_ascii_lowercase().as_str() {
            "spf" => {
                if spf.is_none() {
                    spf = Some(result);
                }
            }
            "dkim" => {
                if !dkim.contains(&result) {
                    dkim.push(result);
                }
            }
            "dmarc" => {
                if dmarc_seen {
                    return None;
                }
                dmarc_seen = true;
                let property = rest.find_map(|token| {
                    token
                        .split_once('=')
                        .filter(|(key, _)| key.eq_ignore_ascii_case("header.from"))
                });
                dmarc_failed = result == "fail"
                    && property
                        .and_then(|(_, value)| domain_only(value.trim_matches('"')))
                        .as_deref()
                        == Some(domain.as_str());
            }
            _ => {}
        }
    }
    dmarc_failed.then_some(SenderWarning { domain, spf, dkim })
}

fn known_result(value: &str) -> Option<&'static str> {
    [
        "pass",
        "fail",
        "softfail",
        "neutral",
        "none",
        "temperror",
        "permerror",
        "policy",
    ]
    .into_iter()
    .find(|name| name.eq_ignore_ascii_case(value))
}

fn domain_only(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.');
    (!host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }))
    .then(|| host.to_ascii_lowercase())
}

fn protected_domain(domain: &str) -> bool {
    // A small, explicitly maintained list, not DNS lookups or guessing from a sender name.
    [
        "gmail.com",
        "googlemail.com",
        "google.com",
        "microsoft.com",
        "outlook.com",
        "hotmail.com",
        "live.com",
        "apple.com",
        "icloud.com",
        "me.com",
        "mac.com",
        "amazon.com",
        "paypal.com",
        "facebook.com",
        "instagram.com",
        "netflix.com",
        "linkedin.com",
        "github.com",
        "chase.com",
        "wellsfargo.com",
    ]
    .into_iter()
    .any(|base| {
        domain == base
            || domain
                .strip_suffix(base)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn without_comments(value: &str) -> Option<String> {
    let mut output = String::with_capacity(value.len());
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escape = false;
    for ch in value.chars() {
        if escape {
            if depth == 0 {
                output.push(ch);
            }
            escape = false;
        } else if ch == '\\' && (depth > 0 || quoted) {
            if depth == 0 {
                output.push(ch);
            }
            escape = true;
        } else if ch == '(' && !quoted {
            if depth == 0 {
                output.push(' ');
            }
            depth = depth.checked_add(1)?;
        } else if ch == ')' && !quoted {
            depth = depth.checked_sub(1)?;
        } else if depth == 0 {
            if ch == '"' {
                quoted = !quoted;
            }
            // Semicolons inside a quoted value aren't method separators.
            output.push(if quoted && ch == ';' { '_' } else { ch });
        }
    }
    (depth == 0 && !quoted && !escape).then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "Received: from inbound.example.net (inbound.example.net [192.0.2.1]) by mx.google.com with ESMTPS; Tue, 01 Dec 2026 12:00:00 +0000";

    fn raw(trace: &str, report: &str, sender: &str) -> Vec<u8> {
        format!("Delivered-To: reader@gmail.com\r\n{trace}\r\n{report}\r\nFrom: Sender <someone@{sender}>\r\nSubject: example\r\n\r\nHeader-looking content is not a report.").into_bytes()
    }

    #[test]
    fn a_receiving_trace_and_matching_dmarc_failure_are_required() {
        let report = "Received-SPF: fail\r\nAuthentication-Results: mx.google.com;\r\n spf=fail (email policy); dkim=none; dmarc=fail header.from=paypal.com";
        let warning = gmail_sender_warning(&raw(TRACE, report, "paypal.com")).unwrap();
        assert_eq!(warning.domain, "paypal.com");
        assert_eq!(warning.spf, Some("fail"));
        assert_eq!(warning.dkim, ["none"]);
        assert!(gmail_sender_warning(&raw(TRACE, report, "notpaypal.com")).is_none());
        assert!(
            gmail_sender_warning(&raw(
                TRACE,
                &report.replace("dmarc=fail", "dmarc=pass"),
                "paypal.com"
            ))
            .is_none()
        );
        assert!(
            gmail_sender_warning(&raw(
                TRACE,
                &report.replace("header.from=paypal.com", "header.from=other.net"),
                "paypal.com"
            ))
            .is_none()
        );
        assert!(
            gmail_sender_warning(&raw(
                TRACE,
                &report.replace("mx.google.com;", "other.net;"),
                "paypal.com"
            ))
            .is_none()
        );
    }

    #[test]
    fn arbitrary_or_older_headers_do_not_change_the_report() {
        let forged = "Authentication-Results: mx.google.com; dmarc=fail header.from=paypal.com";
        assert!(
            gmail_sender_warning(&raw("Received: by other.example.net", forged, "paypal.com"))
                .is_none()
        );
        assert!(
            gmail_sender_warning(&raw(
                TRACE,
                &format!("Received: by hostile.example\r\n{forged}"),
                "paypal.com"
            ))
            .is_none()
        );
        let comment = "Authentication-Results: mx.google.com (pretended; dmarc=fail header.from=paypal.com); spf=fail";
        assert!(gmail_sender_warning(&raw(TRACE, comment, "paypal.com")).is_none());
        let conflicting = format!("{forged}; dmarc=pass header.from=paypal.com");
        assert!(gmail_sender_warning(&raw(TRACE, &conflicting, "paypal.com")).is_none());
    }
}
