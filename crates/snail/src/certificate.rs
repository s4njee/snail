//! The question about a server certificate that this computer does not trust (backlogv2 S2.5).
//! It shows which certificate was presented; there is no way to accept just any.
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_services::pinned_tls::UntrustedCertificate;
use snail_ui::text::TextRole;

use crate::reach::Press as _;
use crate::style::{self, px};

pub fn question(
    untrusted: &UntrustedCertificate,
    on_trust: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let palette = style::palette(cx);
    let warning = if untrusted.changed {
        "This can be a renewed certificate, or someone between you and the server. Snail did not \
         send your password. Ask whoever runs the server before you trust it."
    } else {
        "Servers at home or at work often use a certificate of their own. Snail did not send your \
         password. Trust it only if this fingerprint matches the one on the server."
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(palette.radii.card))
        .border_1()
        .border_color(style::color(palette.colors.danger))
        .child(style::text(untrusted.to_string(), TextRole::EventTitle, cx))
        .child(style::text(warning, TextRole::ReadingMeta, cx))
        .child(style::text(
            "SHA-256 fingerprint",
            TextRole::SectionLabel,
            cx,
        ))
        .children(
            rows(&untrusted.certificate.fingerprint())
                .into_iter()
                .map(|row| style::text(row, TextRole::ReadingMeta, cx)),
        )
        .child(
            div()
                .id("trust-certificate")
                .self_start()
                .px_3()
                .py_2()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .cursor_pointer()
                .child(style::text(
                    if untrusted.changed {
                        "Trust the new certificate"
                    } else {
                        "Trust this certificate"
                    },
                    TextRole::ButtonLabel,
                    cx,
                ))
                .on_press(on_trust),
        )
        .into_any_element()
}

/// Two rows of sixteen bytes: the fingerprint has no spaces to wrap at.
fn rows(fingerprint: &str) -> Vec<String> {
    let bytes: Vec<_> = fingerprint.split(':').collect();
    bytes.chunks(16).map(|row| row.join(":")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_whole_fingerprint_is_shown() {
        let fingerprint = ["AB"; 32].join(":");
        assert_eq!(super::rows(&fingerprint).join(":"), fingerprint);
        assert_eq!(super::rows(&fingerprint).len(), 2);
    }
}
