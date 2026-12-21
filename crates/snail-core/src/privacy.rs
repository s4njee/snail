//! Small, conservative privacy rules for untrusted message content.
use url::Url;

mod sender;
pub use sender::{SenderWarning, gmail_sender_warning};

/// Remove only known attribution parameters, without changing any other bytes of the query or
/// touching the fragment. Preserve signed query strings and do not unwrap redirector links.
pub fn clean_link(input: &str) -> (String, usize) {
    let input = input.trim();
    let normalized = if input.starts_with("//") {
        format!("https:{input}")
    } else {
        input.to_owned()
    };
    let Ok(parsed) = Url::parse(&normalized) else {
        return (normalized, 0);
    };
    if !matches!(parsed.scheme(), "https" | "http") {
        return (normalized, 0);
    }
    let (without_fragment, fragment) = normalized
        .split_once('#')
        .map_or((normalized.as_str(), None), |(rest, tail)| {
            (rest, Some(tail))
        });
    let Some((head, query)) = without_fragment.split_once('?') else {
        return (normalized, 0);
    };
    let lower_key = |pair: &str| {
        let name = pair.split_once('=').map_or(pair, |(name, _)| name);
        url::form_urlencoded::parse(name.as_bytes())
            .next()
            .map(|(key, _)| key.to_ascii_lowercase())
            .unwrap_or_default()
    };
    let signed = |name: &str| {
        matches!(
            name,
            "signature"
                | "sig"
                | "hmac"
                | "x-amz-signature"
                | "x-goog-signature"
                | "x-ms-signature"
                | "x-amz-credential"
                | "x-goog-credential"
                | "policy"
                | "x-oss-signature"
        )
    };
    if query.split('&').any(|part| signed(&lower_key(part))) {
        return (normalized, 0);
    }
    let mut removed = 0;
    let remaining = query
        .split('&')
        .filter(|part| {
            let name = lower_key(part);
            let tracker = matches!(
                name.as_str(),
                "utm_source"
                    | "utm_medium"
                    | "utm_campaign"
                    | "utm_content"
                    | "utm_term"
                    | "utm_id"
                    | "utm_source_platform"
                    | "utm_creative_format"
                    | "utm_marketing_tactic"
                    | "fbclid"
                    | "gclid"
                    | "dclid"
                    | "gbraid"
                    | "wbraid"
                    | "msclkid"
                    | "twclid"
                    | "mc_cid"
                    | "mc_eid"
                    | "_hsenc"
                    | "_hsmi"
                    | "igshid"
            );
            removed += usize::from(tracker);
            !tracker
        })
        .collect::<Vec<_>>();
    if removed == 0 {
        return (normalized, 0);
    }
    let mut result = head.to_owned();
    if remaining.iter().any(|part| !part.is_empty()) {
        result.push('?');
        result.push_str(&remaining.join("&"));
    }
    if let Some(fragment) = fragment {
        result.push('#');
        result.push_str(fragment);
    }
    (result, removed)
}

/// Endpoints dedicated to recording a mail open. Match exact provider suffixes *and* dedicated
/// routes, never a generic filename or an arbitrary host that happens to include the same words.
pub fn known_open_tracker(input: &str) -> bool {
    let input = if input.starts_with("//") {
        format!("https:{input}")
    } else {
        input.to_owned()
    };
    let Ok(url) = Url::parse(&input) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    let on = |owner: &str| {
        host == owner
            || host
                .strip_suffix(owner)
                .is_some_and(|prefix| prefix.ends_with('.'))
    };
    (on("list-manage.com") && url.path() == "/track/open.php")
        || (on("sendgrid.net") && matches!(url.path(), "/wf/open" | "/wf/open/"))
}

/// Match a URL-shaped label with the actual destination. The reader provides the complete label
/// when possible. User information on a web target is itself worth a confirmation.
pub fn link_needs_confirmation(label: &str, target: &str) -> bool {
    let Ok(actual) = Url::parse(target) else {
        return false;
    };
    if !matches!(actual.scheme(), "https" | "http") {
        return false;
    }
    if !actual.username().is_empty() || actual.password().is_some() {
        return true;
    }
    let label = label.trim();
    let lower = label.to_ascii_lowercase();
    let shown = if lower.starts_with("www.") {
        Url::parse(&format!("https://{label}"))
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        Url::parse(label)
    } else {
        return false;
    };
    let normalize = |host: &str| {
        host.trim_end_matches('.')
            .strip_prefix("www.")
            .unwrap_or_else(|| host.trim_end_matches('.'))
            .to_owned()
    };
    shown
        .ok()
        .and_then(|shown| shown.host_str().map(normalize))
        .zip(actual.host_str().map(normalize))
        .is_some_and(|(shown, actual)| shown != actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_cleaning_keeps_bytes_order_fragments_and_signed_urls() {
        assert_eq!(
            clean_link(
                "https://example.test/p?item=2%2F4&%75tm_source=a&item=2+4&FBCLID=x#section"
            ),
            (
                "https://example.test/p?item=2%2F4&item=2+4#section".into(),
                2
            )
        );
        assert_eq!(
            clean_link("//example.test/?utm_medium=email#target"),
            ("https://example.test/#target".into(), 1)
        );
        let signed = "https://example.test/?utm_source=x&X-Amz-Signature=abc";
        assert_eq!(clean_link(signed), (signed.into(), 0));
        let mail = "mailto:hello@example.test?subject=utm_source";
        assert_eq!(clean_link(mail), (mail.into(), 0));
        assert!(known_open_tracker(
            "https://x.list-manage.com/track/open.php?id=1"
        ));
        assert!(!known_open_tracker(
            "https://not-list-manage.com/track/open.php"
        ));
        assert!(!known_open_tracker(
            "https://list-manage.com/image/logo.png"
        ));
    }

    #[test]
    fn lookalike_and_userinfo_targets_still_require_confirmation() {
        assert!(link_needs_confirmation(
            "www.bank.test",
            "https://bank.test@outside.test"
        ));
        assert!(link_needs_confirmation(
            "https://bank.test",
            "https://bank.test.outside.test"
        ));
        assert!(!link_needs_confirmation(
            "www.bank.test",
            "https://bank.test/new-path"
        ));
        assert!(!link_needs_confirmation(
            "Read the article",
            "https://paper.test"
        ));
    }
}
