//! Newsletters in Mail (backlog-rss R9.1): which messages come from a mailing list, what to call
//! the list, and how to leave it. Read from the message's own headers only: `List-Id`,
//! `List-Unsubscribe` (with RFC 8058's `List-Unsubscribe-Post`) and `Precedence: bulk`.

use mail_parser::MessageParser;

/// A message's list, when it has one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListInfo {
    /// What groups its issues: the `List-Id` (`foo.substack.com`), else `from:` and the sender.
    pub key: String,
    /// The list's own name (`List-Id`'s phrase), when it gives one.
    pub name: Option<String>,
    /// `List-Unsubscribe` targets in the sender's order: `https:` and `mailto:` only.
    pub unsubscribe: Vec<String>,
    /// The sender accepts RFC 8058 one-click unsubscribe: a POST to the `https:` target.
    pub one_click: bool,
}

/// Classify a raw message by its headers. `None`: not a newsletter.
pub fn classify(raw: &[u8]) -> Option<ListInfo> {
    let head = &raw[..header_end(raw)];
    let message = MessageParser::default().parse_headers(head)?;
    let header = |name: &str| {
        message
            .header_raw(name)
            .map(|value| value.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|value| !value.is_empty())
    };
    let list_id = header("List-Id");
    let unsubscribe: Vec<String> = header("List-Unsubscribe")
        .map(|value| bracketed(&value))
        .unwrap_or_default()
        .into_iter()
        .filter(|target| {
            let lower = target.to_ascii_lowercase();
            lower.starts_with("https://") || lower.starts_with("mailto:")
        })
        .collect();
    let one_click = header("List-Unsubscribe-Post")
        .is_some_and(|value| value.eq_ignore_ascii_case("list-unsubscribe=one-click"))
        && unsubscribe
            .iter()
            .any(|target| target.to_ascii_lowercase().starts_with("https://"));
    let bulk = header("Precedence")
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "bulk" | "list"));
    let from = message
        .from()
        .and_then(|from| from.first())
        .and_then(|address| address.address())
        .map(|address| address.trim().to_ascii_lowercase())
        .filter(|address| address.contains('@'));

    let id = list_id.as_deref().and_then(|value| {
        bracketed(value)
            .into_iter()
            .next()
            .or_else(|| Some(value.trim().to_string()))
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| !id.is_empty())
    });
    let key = match (id, &from) {
        (Some(id), _) => id,
        (None, Some(from)) if !unsubscribe.is_empty() || bulk => format!("from:{from}"),
        _ => return None,
    };
    let name = list_id.as_deref().and_then(|value| {
        let phrase = value.split('<').next().unwrap_or_default().trim();
        let phrase = phrase.trim_matches('"').trim();
        (!phrase.is_empty()).then(|| phrase.to_string())
    });
    Some(ListInfo {
        key,
        name,
        unsubscribe,
        one_click,
    })
}

/// A `mailto:` unsubscribe target as a draft for the user to send: its address, and the
/// subject and body the list asks for.
pub fn mailto_draft(target: &str) -> Option<crate::compose::Draft> {
    let url = url::Url::parse(target).ok()?;
    if url.scheme() != "mailto" {
        return None;
    }
    let decode = |value: &str| {
        percent_encoding::percent_decode_str(value)
            .decode_utf8_lossy()
            .into_owned()
    };
    let to: Vec<crate::mime::Recipient> = url
        .path()
        .split(',')
        .map(|address| decode(address).trim().to_string())
        .filter(|address| address.contains('@'))
        .map(|address| crate::mime::Recipient {
            name: None,
            address,
        })
        .collect();
    if to.is_empty() {
        return None;
    }
    let mut draft = crate::compose::Draft {
        to,
        subject: "Unsubscribe".into(),
        ..Default::default()
    };
    for (name, value) in url.query_pairs() {
        match name.to_ascii_lowercase().as_str() {
            "subject" if !value.trim().is_empty() => draft.subject = value.into_owned(),
            "body" => draft.body_text = value.into_owned(),
            _ => {}
        }
    }
    Some(draft)
}

/// Web sites a newsletter may publish a feed on (R9.3), most likely first: the host in its
/// `List-Id` (`foo.substack.com`) and the sender's domain without a mail-only prefix.
pub fn site_candidates(key: &str, from_addr: Option<&str>) -> Vec<String> {
    let mut hosts = Vec::new();
    if !key.starts_with("from:") && looks_like_host(key) {
        hosts.push(key.to_string());
    }
    if let Some(domain) = from_addr.and_then(|address| address.rsplit_once('@')) {
        let mut domain = domain.1.trim().to_ascii_lowercase();
        for prefix in [
            "mail.",
            "email.",
            "e.",
            "news.",
            "newsletter.",
            "newsletters.",
            "info.",
        ] {
            if let Some(rest) = domain.strip_prefix(prefix)
                && rest.contains('.')
            {
                domain = rest.to_string();
                break;
            }
        }
        if looks_like_host(&domain) && !hosts.contains(&domain) {
            hosts.push(domain);
        }
    }
    hosts
        .into_iter()
        .filter(|host| !is_mail_platform(host))
        .map(|host| format!("https://{host}/"))
        .collect()
}

/// A host whose front page is a mailing service's, not the newsletter's own site.
fn is_mail_platform(host: &str) -> bool {
    const PLATFORMS: [&str; 8] = [
        "mcsv.net",
        "mailchimp.com",
        "list-manage.com",
        "sendgrid.net",
        "amazonses.com",
        "mailgun.org",
        "gmail.com",
        "googlemail.com",
    ];
    PLATFORMS
        .iter()
        .any(|platform| host == *platform || host.ends_with(&format!(".{platform}")))
}

fn looks_like_host(value: &str) -> bool {
    value.contains('.')
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-')
        // A List-Id made of numbers (Mailchimp's `123.list-id.mcsv.net`) names no site.
        && !value.split('.').next().is_some_and(|label| label.chars().all(|ch| ch.is_ascii_digit()))
}

/// The values between `<` and `>`, in order.
fn bracketed(value: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        let inner = rest[start + 1..start + end].trim();
        if !inner.is_empty() {
            found.push(inner.to_string());
        }
        rest = &rest[start + end + 1..];
    }
    found
}

/// Where the header block ends: the first empty line, or the whole message.
fn header_end(raw: &[u8]) -> usize {
    let crlf = raw.windows(4).position(|window| window == b"\r\n\r\n");
    let lf = raw.windows(2).position(|window| window == b"\n\n");
    match (crlf, lf) {
        (Some(crlf), Some(lf)) if lf < crlf => lf + 2,
        (Some(crlf), _) => crlf + 4,
        (None, Some(lf)) => lf + 2,
        (None, None) => raw.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_id_names_the_list_and_one_click_needs_https() {
        let raw = b"From: \"Jane at Notes\" <jane@notes.substack.com>\r\n\
List-Id: \"Jane's Notes\" <janesnotes.substack.com>\r\n\
List-Unsubscribe: <mailto:unsub@notes.test?subject=bye>, <https://notes.test/u/1>\r\n\
List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
Subject: Issue 1\r\n\r\n<p>Hello</p>";
        let info = classify(raw).unwrap();
        assert_eq!(info.key, "janesnotes.substack.com");
        assert_eq!(info.name.as_deref(), Some("Jane's Notes"));
        assert_eq!(
            info.unsubscribe,
            [
                "mailto:unsub@notes.test?subject=bye",
                "https://notes.test/u/1"
            ]
        );
        assert!(info.one_click);
        assert_eq!(
            site_candidates(&info.key, Some("jane@notes.substack.com")),
            [
                "https://janesnotes.substack.com/",
                "https://notes.substack.com/"
            ]
        );
    }

    #[test]
    fn a_mailto_target_becomes_a_draft_to_send() {
        let draft =
            mailto_draft("mailto:leave%2Bx@list.test?subject=Remove%20me&body=bye").unwrap();
        assert_eq!(draft.to[0].address, "leave+x@list.test");
        assert_eq!(draft.subject, "Remove me");
        assert_eq!(draft.body_text, "bye");
        assert_eq!(
            mailto_draft("mailto:a@list.test").unwrap().subject,
            "Unsubscribe"
        );
        assert!(mailto_draft("https://list.test/u").is_none());
    }

    #[test]
    fn a_sender_without_a_list_id_is_grouped_by_address() {
        let raw = b"From: News <News@mail.example.com>\nPrecedence: bulk\n\nBody";
        let info = classify(raw).unwrap();
        assert_eq!(info.key, "from:news@mail.example.com");
        assert!(info.unsubscribe.is_empty());
        assert!(!info.one_click);
        assert_eq!(
            site_candidates(&info.key, Some("news@mail.example.com")),
            ["https://example.com/"]
        );
    }

    #[test]
    fn personal_mail_is_not_a_newsletter_and_web_links_are_not_one_click_by_themselves() {
        assert!(classify(b"From: a@b.test\r\nSubject: hi\r\n\r\nList-Id: <x.test>").is_none());
        let raw = b"From: a@shop.test\r\nList-Unsubscribe: <http://shop.test/u>, <https://shop.test/u>\r\n\r\n";
        let info = classify(raw).unwrap();
        // `http:` is never used: the request would carry the address in the clear.
        assert_eq!(info.unsubscribe, ["https://shop.test/u"]);
        assert!(!info.one_click);
        assert!(site_candidates("123456.list-id.mcsv.net", Some("x@gmail.com")).is_empty());
    }
}
