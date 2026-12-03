//! The Blackbird theme stays in step with Blackbird's design tokens (backlog E22.6).
//!
//! `fixtures/blackbird-tokens.json` is a copy of `design/tokens.json` from the Blackbird repository
//! (taken at its commit cea81d3, 2026-12-03). When Blackbird's tokens change, copy the file again:
//!
//! ```sh
//! cp ~/Projects/blackbird/design/tokens.json crates/snail-ui/tests/fixtures/blackbird-tokens.json
//! cargo test -p snail-ui --test blackbird_tokens
//! ```
//!
//! and update `snail_ui::theme::BLACKBIRD` until this passes.

use serde_json::Value;
use snail_ui::theme::{BLACKBIRD, BLACKBIRD_RADII, Color, composite};

fn tokens() -> Value {
    serde_json::from_str(include_str!("fixtures/blackbird-tokens.json")).expect("tokens.json")
}

/// A colour token as RGB, following `@alias` references. Only plain hex values are resolved;
/// the mapping below only names those.
fn token(tokens: &Value, name: &str) -> [u8; 3] {
    let value = tokens["colors"][name]
        .as_str()
        .unwrap_or_else(|| panic!("no colour token {name}"));
    if let Some(alias) = value.strip_prefix('@') {
        return token(tokens, alias);
    }
    let hex = value
        .strip_prefix('#')
        .unwrap_or_else(|| panic!("{name} is not a hex colour: {value}"));
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
    [channel(0), channel(2), channel(4)]
}

fn rgb(color: Color) -> [u8; 3] {
    [color[0], color[1], color[2]]
}

fn px(tokens: &Value, name: &str) -> f32 {
    tokens["values"][name]
        .as_str()
        .and_then(|value| value.strip_suffix("px"))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no px value {name}"))
}

#[test]
fn opaque_colours_match_their_tokens() {
    let tokens = tokens();
    let c = BLACKBIRD;
    let pairs: [(&str, Color, &str); 26] = [
        ("desk", c.desk, "bg/canvas"),
        ("chrome", c.chrome, "bg/desktop-toolbar"),
        ("sunken", c.sunken, "bg/desktop-sidebar"),
        ("canvas", c.canvas, "bg/app"),
        ("card", c.card, "bg/elevated"),
        ("ink", c.ink, "text/primary"),
        ("body_ink", c.body_ink, "text/body"),
        ("secondary", c.secondary, "text/secondary"),
        ("muted", c.muted, "text/muted"),
        ("soft", c.soft, "text/dim"),
        ("faint", c.faint, "text/faint"),
        ("accent", c.accent, "accent/text-indigo"),
        ("accent_text", c.accent_text, "accent/text-indigo"),
        ("accent_fill", c.accent_fill, "accent/alternate-indigo"),
        ("on_accent", c.on_accent, "text/on-accent-light"),
        ("toggle_off", c.toggle_off, "border/checkbox"),
        ("caret", c.caret, "text/faint"),
        ("classes", c.classes, "status/error"),
        ("personal", c.personal, "accent/alternate-blue"),
        ("work", c.work, "progress/complete"),
        ("birthdays", c.birthdays, "label/apps"),
        ("home", c.home, "status/warn"),
        ("offline", c.offline, "status/stopped"),
        ("danger", c.danger, "status/error"),
        ("ok", c.ok, "progress/complete"),
        ("syncing", c.syncing, "status/warn"),
    ];
    for (field, ours, name) in pairs {
        assert_eq!(rgb(ours), token(&tokens, name), "{field} should be {name}");
    }
}

#[test]
fn mixed_colours_match_blackbirds_own_mix() {
    // `indigo/selection` and `indigo/sidebar-active` are `mix(indigo, ground, t)` in tokens.json;
    // Blackbird's generator rounds the same way.
    let tokens = tokens();
    let mix = |fg: &str, bg: &str, t: f32| -> [u8; 3] {
        let (fg, bg) = (token(&tokens, fg), token(&tokens, bg));
        [0, 1, 2].map(|i| (fg[i] as f32 * t + bg[i] as f32 * (1.0 - t)).round() as u8)
    };
    assert_eq!(
        tokens["colors"]["indigo/selection"],
        "mix(accent/alternate-indigo, bg/app, 0.22)"
    );
    assert_eq!(
        rgb(BLACKBIRD.accent_tint),
        mix("accent/alternate-indigo", "bg/app", 0.22)
    );
    assert_eq!(
        tokens["colors"]["indigo/sidebar-active"],
        "mix(accent/alternate-indigo, bg/panel, 0.3)"
    );
    assert_eq!(
        rgb(BLACKBIRD.accent_tint_deep),
        mix("accent/alternate-indigo", "bg/panel", 0.3)
    );
}

#[test]
fn translucent_borders_land_on_their_tokens_over_the_ground() {
    // Snail keeps borders translucent; over `canvas` they must come out within one step of
    // Blackbird's opaque greys.
    let tokens = tokens();
    let c = BLACKBIRD;
    for (field, ours, name) in [
        ("border_hairline", c.border_hairline, "border/row"),
        ("border_soft", c.border_soft, "border/subtle"),
        ("border", c.border, "border/default"),
        ("border_strong", c.border_strong, "border/strong"),
        ("search_fill", c.search_fill, "bg/control"),
    ] {
        let landed = rgb(composite(ours, c.canvas));
        let expected = token(&tokens, name);
        for channel in 0..3 {
            let delta = (landed[channel] as i16 - expected[channel] as i16).abs();
            assert!(
                delta <= 1,
                "{field} lands on {landed:?}, {name} is {expected:?}"
            );
        }
    }
}

#[test]
fn radii_match_their_tokens() {
    let tokens = tokens();
    let r = BLACKBIRD_RADII;
    assert_eq!(r.micro, px(&tokens, "radius/chip"));
    assert_eq!(r.label, px(&tokens, "radius/desktop-label"));
    assert_eq!(r.chip, px(&tokens, "radius/desktop-label"));
    assert_eq!(r.control, px(&tokens, "radius/card"));
    assert_eq!(r.card, px(&tokens, "radius/card"));
    assert_eq!(r.button, px(&tokens, "radius/desktop-toolbar-control"));
    assert_eq!(r.window, px(&tokens, "radius/desktop-window"));
    assert_eq!(r.panel, px(&tokens, "radius/card"));
    assert_eq!(r.modal, px(&tokens, "radius/window"));
}
