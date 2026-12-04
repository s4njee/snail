//! The only place colours and text styles are turned into GPUI values (plan.md E1.3/E1.4/E1.7).
//!
//! Views call `style::text(..)` and read `palette(..)`; they never write a raw hex or a raw size.

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_ui::text::{self, Family, TextColor, TextRole};
use snail_ui::theme::{self, Color, Mode, ThemeId};

/// The user's theme choice (plan.md E1.12). `System` follows the OS; Blackbird (E22) is a dark
/// theme of its own, so it does not follow the OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    System,
    Light,
    Dark,
    Blackbird,
    #[serde(rename = "blackbird-light")]
    BlackbirdLight,
}

impl ThemePref {
    /// The order Settings lists them in and Cycle appearance steps through them.
    pub const ALL: [ThemePref; 5] = [
        ThemePref::System,
        ThemePref::Light,
        ThemePref::Dark,
        ThemePref::Blackbird,
        ThemePref::BlackbirdLight,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemePref::System => "System",
            ThemePref::Light => "Light",
            ThemePref::Dark => "Dark",
            ThemePref::Blackbird => "Blackbird",
            ThemePref::BlackbirdLight => "Blackbird Light",
        }
    }

    pub fn next(self) -> ThemePref {
        let index = Self::ALL.iter().position(|pref| *pref == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}

impl Default for ThemePref {
    fn default() -> Self {
        Self::System
    }
}

/// Apply a preference live: re-map the palette and gpui-kit `Theme`, pin the native chrome, and
/// refresh every window. No relaunch (E1.12).
pub fn apply(pref: ThemePref, cx: &mut App) {
    let id = match pref {
        ThemePref::Light => ThemeId::Light,
        ThemePref::Dark => ThemeId::Dark,
        ThemePref::Blackbird => ThemeId::Blackbird,
        ThemePref::BlackbirdLight => ThemeId::BlackbirdLight,
        ThemePref::System => {
            // Clear any override first so the OS answer is actually the OS answer.
            cx.set_window_appearance(None);
            match cx.window_appearance() {
                WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeId::Dark,
                _ => ThemeId::Light,
            }
        }
    };
    install(id, cx);
    cx.set_window_appearance(match pref {
        ThemePref::System => None,
        // The Blackbird themes pick their own side: the native chrome follows them, not the OS.
        ThemePref::Light | ThemePref::BlackbirdLight => Some(WindowAppearance::Light),
        ThemePref::Dark | ThemePref::Blackbird => Some(WindowAppearance::Dark),
    });
    cx.refresh_windows();
}

/// The active Snail palette, as a GPUI global, so `text` and `palette` need no plumbing.
struct ActivePalette(&'static theme::Theme);

impl Global for ActivePalette {}

/// Install both the Snail palette and the mapped gpui-kit `Theme`, before the window opens.
pub fn install(id: ThemeId, cx: &mut App) {
    cx.set_global(ActivePalette(theme::Theme::by_id(id)));
    map_component_theme(theme::Theme::by_id(id), cx);
}

pub fn palette(cx: &App) -> &'static theme::Theme {
    cx.global::<ActivePalette>().0
}

pub fn color(token: Color) -> Hsla {
    rgba(color_u32(token)).into()
}

fn color_for(palette: &theme::Colors, role: TextColor) -> Color {
    match role {
        TextColor::Ink => palette.ink,
        TextColor::BodyInk => palette.body_ink,
        TextColor::Secondary => palette.secondary,
        TextColor::Muted => palette.muted,
        TextColor::Soft => palette.soft,
        TextColor::Faint => palette.faint,
        TextColor::Accent => palette.accent,
        TextColor::AccentText => palette.accent_text,
        TextColor::OnAccent => palette.on_accent,
    }
}

pub fn color_u32(color: Color) -> u32 {
    (color[0] as u32) << 24 | (color[1] as u32) << 16 | (color[2] as u32) << 8 | color[3] as u32
}

/// The only way a view produces text (plan.md E1.4). Roles with letter-spacing render through the
/// tracked element (E1.5); everything else is one text run.
pub fn text(content: impl Into<SharedString>, role: TextRole, cx: &App) -> Div {
    let palette = palette(cx);
    let spec = text::spec(role);
    let raw: SharedString = content.into();
    let content = if spec.uppercase {
        raw.to_uppercase().into()
    } else {
        raw
    };
    let style = div()
        .font_family(family_name(spec.family, cx))
        .text_size(px(spec.size))
        .font_weight(weight(spec.weight))
        .line_height(px(spec.size * spec.line_height))
        .text_color(color(color_for(&palette.colors, spec.color)));
    if spec.tracking_em != 0.0 {
        style.child(crate::tracked::tracked(
            content,
            font(&spec, cx),
            px(spec.size),
            px(spec.size * spec.line_height),
            px(spec.size * spec.tracking_em),
        ))
    } else {
        style.child(content)
    }
}

/// `text` for a heading that may run to several lines, such as an article title: the role's face,
/// size and colour, without its tracking, which is single-line by construction (`tracked`).
pub fn wrapping_text(content: impl Into<SharedString>, role: TextRole, cx: &App) -> Div {
    let palette = palette(cx);
    let spec = text::spec(role);
    div()
        .min_w_0()
        .font_family(family_name(spec.family, cx))
        .text_size(px(spec.size))
        .font_weight(weight(spec.weight))
        .line_height(px(spec.size * spec.line_height))
        .text_color(color(color_for(&palette.colors, spec.color)))
        .child(content.into())
}

fn font(spec: &text::TextSpec, cx: &App) -> Font {
    Font {
        family: family_name(spec.family, cx),
        weight: weight(spec.weight),
        ..Default::default()
    }
}

/// The active theme's face for a family (E22.4). Views that set a family directly use this too.
pub fn family_name(family: Family, cx: &App) -> SharedString {
    let fonts = palette(cx).fonts;
    match family {
        Family::Ui => fonts.ui,
        Family::Serif => fonts.serif,
        Family::Mono => fonts.mono,
    }
    .into()
}

fn weight(weight: u16) -> FontWeight {
    match weight {
        700 => FontWeight::BOLD,
        600 => FontWeight::SEMIBOLD,
        500 => FontWeight::MEDIUM,
        _ => FontWeight::NORMAL,
    }
}

/// Map Snail's palette onto gpui-kit's `Theme` so its components land on our colours, type scale
/// and radii (plan.md E1.7). Every value set here has a Snail token behind it.
fn map_component_theme(palette: &'static theme::Theme, cx: &mut App) {
    Theme::change(
        match palette.mode {
            Mode::Light => ThemeMode::Light,
            Mode::Dark => ThemeMode::Dark,
        },
        None,
        cx,
    );
    let theme = Theme::global_mut(cx);
    let c = &palette.colors;

    theme.font_family = palette.fonts.ui.into();
    theme.mono_font_family = palette.fonts.mono.into();
    theme.font_size = px(13.0);
    theme.mono_font_size = px(12.0);
    theme.radius = px(palette.radii.button);
    theme.radius_lg = px(palette.radii.window);

    let colors = &mut theme.colors;
    colors.background = color(c.canvas);
    colors.foreground = color(c.ink);
    colors.muted = color(c.sunken);
    colors.muted_foreground = color(c.muted);
    colors.border = color(c.border_soft);
    colors.accent = color(c.accent);
    colors.accent_foreground = color(c.on_accent);
    colors.link = color(c.accent);
    colors.link_hover = color(c.accent_hover);
    colors.selection = color(c.accent_tint);
    colors.caret = color(c.caret);
    colors.ring = color(c.accent);

    colors.list = color(c.canvas);
    colors.list_hover = color([0x00, 0x00, 0x00, 0x08]);
    colors.list_active = color(c.accent_tint);
    colors.list_active_border = color(c.accent);
    colors.list_even = color(c.canvas);
    colors.list_head = color(c.sunken);

    colors.popover = color(c.card);
    colors.popover_foreground = color(c.ink);
    colors.input = color(c.card);
    colors.table = color(c.sunken);
    colors.table_even = color(c.card);
    colors.table_head = color(c.sunken);
    colors.table_head_foreground = color(c.secondary);
    colors.table_hover = color(c.accent_tint);

    colors.title_bar = color(c.chrome);
    colors.title_bar_border = color(c.border_hairline);
    colors.sidebar = color(c.chrome);
    colors.sidebar_foreground = color(c.secondary);
    colors.sidebar_border = color(c.border_soft);

    colors.button = color(c.card);
    colors.button_foreground = color(c.ink);
    colors.button_hover = color(c.accent_tint);
    colors.button_primary = color(c.accent_fill);
    colors.button_primary_hover = color(c.accent_fill_hover);
    colors.button_primary_active = color(c.accent_fill_hover);
    colors.button_primary_foreground = color(c.on_accent);
    colors.switch = color(c.toggle_off);
    colors.scrollbar_thumb = color(c.border);
}

#[cfg(test)]
mod tests {
    use super::ThemePref;

    #[test]
    fn cycle_appearance_visits_every_theme_and_wraps() {
        let mut pref = ThemePref::System;
        let mut seen = Vec::new();
        for _ in 0..ThemePref::ALL.len() {
            seen.push(pref);
            pref = pref.next();
        }
        assert_eq!(seen, ThemePref::ALL);
        assert_eq!(pref, ThemePref::System);
        assert_eq!(ThemePref::Blackbird.label(), "Blackbird");
    }

    #[test]
    fn settings_files_round_trip_every_choice() {
        assert_eq!(
            serde_json::to_string(&ThemePref::Blackbird).unwrap(),
            "\"blackbird\""
        );
        assert_eq!(
            serde_json::to_string(&ThemePref::BlackbirdLight).unwrap(),
            "\"blackbird-light\""
        );
        for pref in ThemePref::ALL {
            let json = serde_json::to_string(&pref).unwrap();
            assert_eq!(serde_json::from_str::<ThemePref>(&json).unwrap(), pref);
        }
        // Files written before E22 still load.
        assert_eq!(
            serde_json::from_str::<ThemePref>("\"dark\"").unwrap(),
            ThemePref::Dark
        );
    }
}
