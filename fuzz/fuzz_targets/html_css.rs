//! HTML mail and its CSS (backlogv2 S3.3): the sanitizer, web-font rules, style resolution and
//! layout. The invariants are the promises the sanitizer makes: nothing that runs, and no
//! address that would be fetched without the reader asking.

#![no_main]

use libfuzzer_sys::fuzz_target;
use snail_core::html::{HtmlNode, REMOTE_TOKEN_PREFIX, sanitize_document};
use snail_core::webfont;
use snail_ui::html::{Style, apply_inline_style, resolve_style};

fn check(nodes: &[HtmlNode], parent: &Style) {
    for node in nodes {
        let HtmlNode::Element(element) = node else {
            continue;
        };
        assert!(
            !matches!(
                element.tag.as_str(),
                "script"
                    | "style"
                    | "iframe"
                    | "object"
                    | "embed"
                    | "form"
                    | "link"
                    | "meta"
                    | "base"
            ),
            "<{}> survived",
            element.tag
        );
        for (name, value) in &element.attrs {
            assert!(!name.starts_with("on"), "{name} survived");
            if name == "src" || name == "background" {
                // As a browser reads an address.
                let value: String = value.chars().filter(|c| !c.is_control()).collect();
                let value = value.trim().to_ascii_lowercase();
                assert!(
                    value.starts_with(REMOTE_TOKEN_PREFIX)
                        || !(value.starts_with("http:")
                            || value.starts_with("https:")
                            || value.starts_with("//")),
                    "{name}={value} would be fetched"
                );
            }
        }
        let style = resolve_style(&element.tag, &element.attrs, parent);
        check(&element.children, &style);
    }
}

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let document = sanitize_document(&text);
    check(&document.roots, &Style::default());
    for resource in &document.remote_resources {
        assert!(resource.url.to_ascii_lowercase().starts_with("http"));
    }
    let _ = webfont::font_requests(&document);

    // The same bytes as a stylesheet, a `style` attribute, and a font.
    let _ = webfont::parse_font_faces(&text);
    apply_inline_style(&mut Style::default(), &text);
    let _ = webfont::prepare(data, "SnailWeb fuzz");
});
