//! The token table from plan.md §1.3 (mail ground) and §1.3b (dark), as two palettes behind one set
//! of names. Views never write a raw hex or a raw text size; they read from here.
//!
//! Both palettes are the same *rank* — `desk < chrome < sunken < canvas < card` by elevation — so a
//! view never branches on the theme. The `#[test]`s below are the guard: a dark value can never be
//! silently missing (the struct makes that a compile error) and a text/surface pair cannot drift
//! below its contrast floor (E1.3b).

/// RGBA, 0..=255. Alpha is meaningful for borders, tints and the search fill.
pub type Color = [u8; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Light,
    Dark,
}

/// Every colour the app uses, in both themes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colors {
    // Surfaces, ranked by elevation.
    pub desk: Color,
    pub chrome: Color,
    pub sunken: Color,
    pub canvas: Color,
    pub card: Color,
    /// The mail list's ground. `canvas` everywhere but Blackbird Light, which greys it.
    pub list_ground: Color,
    /// The Settings page's ground. `card` everywhere but Blackbird Light, which greys it.
    pub page_ground: Color,

    // Text.
    pub ink: Color,
    pub body_ink: Color,
    pub secondary: Color,
    pub muted: Color,
    pub soft: Color,
    pub faint: Color,

    // Accent.
    pub accent: Color,
    pub accent_hover: Color,
    pub accent_tint: Color,
    pub accent_tint_deep: Color,
    pub accent_text: Color,
    /// Filled controls (primary buttons, today, checked toggles). Equal to `accent` where the
    /// accent is strong enough to be both; Blackbird's indigo is not (E22.1).
    pub accent_fill: Color,
    pub accent_fill_hover: Color,
    /// Text and marks drawn on `accent_fill`.
    pub on_accent: Color,

    // Borders (alpha ladder) and fills.
    pub border_hairline: Color,
    pub border_soft: Color,
    pub border: Color,
    pub border_strong: Color,
    pub search_fill: Color,

    // Controls and odds and ends.
    pub toggle_off: Color,
    pub caret: Color,
    pub account_dot_secondary: Color,

    // Calendar identity colours (unchanged in spirit; lifted for dark).
    pub classes: Color,
    pub personal: Color,
    pub work: Color,
    pub birthdays: Color,
    pub home: Color,
    pub offline: Color,
    pub classes_tint: Color,
    pub personal_tint: Color,
    pub work_tint: Color,
    pub birthdays_tint: Color,
    pub home_tint: Color,

    // Status (aliases of the calendar colours, per §1.3).
    pub danger: Color,
    pub ok: Color,
    pub syncing: Color,
}

pub const LIGHT: Colors = Colors {
    // Owner, 2026-09-21: neutral greys, not the handoff's warm stone. Each grey keeps the
    // luminance of the tone it replaced, so contrast and hierarchy are unchanged.
    desk: [0xe4, 0xe4, 0xe4, 0xff],
    chrome: [0xef, 0xef, 0xef, 0xff],
    sunken: [0xf3, 0xf3, 0xf3, 0xff],
    canvas: [0xf8, 0xf8, 0xf8, 0xff],
    card: [0xff, 0xff, 0xff, 0xff],
    list_ground: [0xf8, 0xf8, 0xf8, 0xff],
    page_ground: [0xff, 0xff, 0xff, 0xff],

    ink: [0x19, 0x19, 0x19, 0xff],
    body_ink: [0x20, 0x20, 0x20, 0xff],
    secondary: [0x3b, 0x3b, 0x3b, 0xff],
    muted: [0x6a, 0x6a, 0x6a, 0xff],
    soft: [0x84, 0x84, 0x84, 0xff],
    faint: [0x99, 0x99, 0x99, 0xff],

    accent: [0x2c, 0x5f, 0xb8, 0xff],
    accent_hover: [0x23, 0x4e, 0x99, 0xff],
    accent_tint: [0xe2, 0xea, 0xf7, 0xff],
    accent_tint_deep: [0xd7, 0xe2, 0xf4, 0xff],
    accent_text: [0x1d, 0x44, 0x89, 0xff],
    accent_fill: [0x2c, 0x5f, 0xb8, 0xff],
    accent_fill_hover: [0x23, 0x4e, 0x99, 0xff],
    on_accent: [0xff, 0xff, 0xff, 0xff],

    border_hairline: [0x00, 0x00, 0x00, 14],
    border_soft: [0x00, 0x00, 0x00, 18],
    border: [0x00, 0x00, 0x00, 23],
    border_strong: [0x00, 0x00, 0x00, 31],
    search_fill: [0x00, 0x00, 0x00, 11],

    toggle_off: [0xd9, 0xd9, 0xd9, 0xff],
    caret: [0xc3, 0xc3, 0xc3, 0xff],
    account_dot_secondary: [0x7a, 0x8f, 0x6d, 0xff],

    classes: [0xc2, 0x41, 0x0c, 0xff],
    personal: [0x1f, 0x6f, 0xeb, 0xff],
    work: [0x0f, 0x76, 0x6e, 0xff],
    birthdays: [0x7c, 0x5c, 0xbf, 0xff],
    home: [0xa1, 0x62, 0x07, 0xff],
    offline: [0x88, 0x88, 0x88, 0xff],
    classes_tint: [0xc2, 0x41, 0x0c, 26],
    personal_tint: [0x1f, 0x6f, 0xeb, 26],
    work_tint: [0x0f, 0x76, 0x6e, 26],
    birthdays_tint: [0x7c, 0x5c, 0xbf, 26],
    home_tint: [0xa1, 0x62, 0x07, 26],

    danger: [0xc2, 0x41, 0x0c, 0xff],
    ok: [0x0f, 0x76, 0x6e, 0xff],
    syncing: [0xa1, 0x62, 0x07, 0xff],
};

pub const DARK: Colors = Colors {
    // Owner, 2026-09-21: a neutral dark-grey ground, not the warm brown §1.3b originally proposed.
    desk: [0x0a, 0x0a, 0x0a, 0xff],
    chrome: [0x1a, 0x1a, 0x1a, 0xff],
    sunken: [0x1e, 0x1e, 0x1e, 0xff],
    canvas: [0x12, 0x12, 0x12, 0xff],
    card: [0x26, 0x26, 0x26, 0xff],
    list_ground: [0x12, 0x12, 0x12, 0xff],
    page_ground: [0x26, 0x26, 0x26, 0xff],

    ink: [0xf2, 0xf2, 0xf2, 0xff],
    body_ink: [0xe6, 0xe6, 0xe6, 0xff],
    secondary: [0xc8, 0xc8, 0xc8, 0xff],
    muted: [0xa3, 0xa3, 0xa3, 0xff],
    soft: [0x8a, 0x8a, 0x8a, 0xff],
    faint: [0x6e, 0x6e, 0x6e, 0xff],

    accent: [0x5b, 0x8e, 0xe0, 0xff],
    accent_hover: [0x7a, 0xa5, 0xe8, 0xff],
    accent_tint: [0x1e, 0x2c, 0x42, 0xff],
    accent_tint_deep: [0x25, 0x34, 0x4d, 0xff],
    accent_text: [0x9c, 0xc0, 0xf2, 0xff],
    accent_fill: [0x5b, 0x8e, 0xe0, 0xff],
    accent_fill_hover: [0x7a, 0xa5, 0xe8, 0xff],
    on_accent: [0xff, 0xff, 0xff, 0xff],

    border_hairline: [0xff, 0xff, 0xff, 14],
    border_soft: [0xff, 0xff, 0xff, 18],
    border: [0xff, 0xff, 0xff, 23],
    border_strong: [0xff, 0xff, 0xff, 36],
    search_fill: [0xff, 0xff, 0xff, 13],

    toggle_off: [0x2e, 0x2e, 0x2e, 0xff],
    caret: [0x4d, 0x4d, 0x4d, 0xff],
    account_dot_secondary: [0x93, 0xa8, 0x84, 0xff],

    classes: [0xe2, 0x72, 0x3f, 0xff],
    personal: [0x5b, 0x93, 0xf0, 0xff],
    work: [0x2f, 0xa8, 0x9d, 0xff],
    birthdays: [0xa4, 0x8a, 0xd8, 0xff],
    home: [0xd0, 0x9a, 0x35, 0xff],
    offline: [0x83, 0x83, 0x83, 0xff],
    classes_tint: [0xe2, 0x72, 0x3f, 51],
    personal_tint: [0x5b, 0x93, 0xf0, 51],
    work_tint: [0x2f, 0xa8, 0x9d, 51],
    birthdays_tint: [0xa4, 0x8a, 0xd8, 51],
    home_tint: [0xd0, 0x9a, 0x35, 51],

    danger: [0xe2, 0x72, 0x3f, 0xff],
    ok: [0x2f, 0xa8, 0x9d, 0xff],
    syncing: [0xd0, 0x9a, 0x35, 0xff],
};

/// Blackbird (E22): the palette of the Blackbird torrent client, from its
/// `design/tokens.json`. Each value names the token it comes from; `blackbird_tokens` in the tests
/// pins them, so a change on either side is noticed. Blackbird's borders are opaque, slightly blue
/// greys; here they are a translucent blue-grey (`#787c8c`) whose alpha lands on the same grey over
/// `canvas`, so they stay right on every surface like the other themes' borders.
pub const BLACKBIRD: Colors = Colors {
    desk: [0x0b, 0x0c, 0x0d, 0xff],        // bg/canvas
    chrome: [0x13, 0x16, 0x19, 0xff],      // bg/desktop-toolbar
    sunken: [0x16, 0x19, 0x1c, 0xff],      // bg/desktop-sidebar
    canvas: [0x10, 0x12, 0x14, 0xff],      // bg/app
    card: [0x1a, 0x1e, 0x22, 0xff],        // bg/elevated
    list_ground: [0x10, 0x12, 0x14, 0xff], // bg/app
    page_ground: [0x1a, 0x1e, 0x22, 0xff], // bg/elevated

    ink: [0xe8, 0xea, 0xed, 0xff],       // text/primary
    body_ink: [0xd6, 0xd9, 0xdd, 0xff],  // text/body
    secondary: [0xb6, 0xbb, 0xc1, 0xff], // text/secondary
    muted: [0x9a, 0xa0, 0xa7, 0xff],     // text/muted
    soft: [0x8b, 0x91, 0x99, 0xff],      // text/dim
    faint: [0x7c, 0x82, 0x8a, 0xff],     // text/faint (raised to AA by Blackbird)

    accent: [0x90, 0x97, 0xc1, 0xff],           // accent/text-indigo
    accent_hover: [0xaa, 0xb0, 0xce, 0xff],     // accent/text-indigo, 30% towards text/primary
    accent_tint: [0x18, 0x1c, 0x2f, 0xff],      // indigo/selection
    accent_tint_deep: [0x1a, 0x1f, 0x38, 0xff], // indigo/sidebar-active
    accent_text: [0x90, 0x97, 0xc1, 0xff],      // accent/text-indigo
    accent_fill: [0x35, 0x41, 0x8f, 0xff],      // accent/alternate-indigo
    accent_fill_hover: [0x47, 0x52, 0x9a, 0xff], // accent/alternate-indigo, 10% towards text/primary
    on_accent: [0xf4, 0xf2, 0xff, 0xff],         // text/on-accent-light

    border_hairline: [0x78, 0x7c, 0x8c, 23], // border/row
    border_soft: [0x78, 0x7c, 0x8c, 29],     // border/subtle
    border: [0x78, 0x7c, 0x8c, 55],          // border/default
    border_strong: [0x78, 0x7c, 0x8c, 88],   // border/strong
    search_fill: [0x78, 0x7c, 0x8c, 29],     // bg/control

    toggle_off: [0x3a, 0x3f, 0x45, 0xff], // border/checkbox
    caret: [0x7c, 0x82, 0x8a, 0xff],      // text/faint
    account_dot_secondary: [0x22, 0xd3, 0xee, 0xff], // rate/up

    classes: [0xe0, 0x70, 0x5a, 0xff],   // status/error
    personal: [0x2f, 0x9d, 0xff, 0xff],  // accent/alternate-blue
    work: [0x3f, 0xb9, 0x50, 0xff],      // progress/complete
    birthdays: [0xa7, 0x8b, 0xfa, 0xff], // label/apps
    home: [0xc9, 0xa8, 0x6a, 0xff],      // status/warn
    offline: [0x5d, 0x63, 0x69, 0xff],   // status/stopped
    // Blackbird's label tints are 12% of the label colour.
    classes_tint: [0xe0, 0x70, 0x5a, 31],
    personal_tint: [0x2f, 0x9d, 0xff, 31],
    work_tint: [0x3f, 0xb9, 0x50, 31],
    birthdays_tint: [0xa7, 0x8b, 0xfa, 31],
    home_tint: [0xc9, 0xa8, 0x6a, 31],

    danger: [0xe0, 0x70, 0x5a, 0xff],  // status/error
    ok: [0x3f, 0xb9, 0x50, 0xff],      // progress/complete
    syncing: [0xc9, 0xa8, 0x6a, 0xff], // status/warn
};

/// Blackbird Light: Blackbird has no light palette, so this one is derived from its dark tokens.
/// The grounds and text ladder keep Blackbird's cool blue-grey hue, the indigo accent is
/// unchanged (`accent/alternate-indigo`, `text/on-accent-light`), and the status hues are
/// Blackbird's darkened until they read on white. Like Blackbird, `faint` is raised to AA.
pub const BLACKBIRD_LIGHT: Colors = Colors {
    desk: [0xdd, 0xe1, 0xe6, 0xff],
    chrome: [0xea, 0xed, 0xf1, 0xff],
    sunken: [0xef, 0xf1, 0xf4, 0xff],
    canvas: [0xf6, 0xf7, 0xf9, 0xff],
    card: [0xff, 0xff, 0xff, 0xff],
    list_ground: [0xee, 0xf0, 0xf3, 0xff], // a light grey under the list (owner, 2026-12-03)
    page_ground: [0xf1, 0xf3, 0xf6, 0xff], // a step lighter than the Settings nav

    ink: [0x15, 0x18, 0x1c, 0xff],
    body_ink: [0x1f, 0x23, 0x28, 0xff],
    secondary: [0x36, 0x3b, 0x42, 0xff],
    muted: [0x55, 0x5b, 0x63, 0xff],
    soft: [0x61, 0x67, 0x6f, 0xff],
    faint: [0x6b, 0x71, 0x79, 0xff],

    accent: [0x35, 0x41, 0x8f, 0xff], // accent/alternate-indigo
    accent_hover: [0x2b, 0x35, 0x75, 0xff], // indigo, 18% darker
    accent_tint: [0xe3, 0xe5, 0xee, 0xff], // indigo at 10% over canvas
    accent_tint_deep: [0xd7, 0xda, 0xe8, 0xff], // indigo at 16% over canvas
    accent_text: [0x2b, 0x35, 0x76, 0xff],
    accent_fill: [0x35, 0x41, 0x8f, 0xff], // accent/alternate-indigo
    accent_fill_hover: [0x2b, 0x35, 0x75, 0xff],
    on_accent: [0xf4, 0xf2, 0xff, 0xff], // text/on-accent-light

    // A dark blue-grey, translucent, mirroring the dark theme's blue-grey borders.
    border_hairline: [0x1c, 0x23, 0x30, 14],
    border_soft: [0x1c, 0x23, 0x30, 18],
    border: [0x1c, 0x23, 0x30, 24],
    border_strong: [0x1c, 0x23, 0x30, 34],
    search_fill: [0x1c, 0x23, 0x30, 11],

    toggle_off: [0xc9, 0xcd, 0xd3, 0xff],
    caret: [0x9a, 0xa0, 0xa7, 0xff],                 // text/muted
    account_dot_secondary: [0x0b, 0x7d, 0x91, 0xff], // rate/up, darkened

    classes: [0xb8, 0x43, 0x2c, 0xff],   // status/error, darkened
    personal: [0x17, 0x65, 0xc2, 0xff],  // accent/alternate-blue, darkened
    work: [0x1e, 0x7b, 0x34, 0xff],      // progress/complete, darkened
    birthdays: [0x6a, 0x4c, 0xc4, 0xff], // label/apps, darkened
    home: [0x7f, 0x61, 0x1c, 0xff],      // status/warn, darkened
    offline: [0x6b, 0x71, 0x79, 0xff],
    classes_tint: [0xb8, 0x43, 0x2c, 26],
    personal_tint: [0x17, 0x65, 0xc2, 26],
    work_tint: [0x1e, 0x7b, 0x34, 26],
    birthdays_tint: [0x6a, 0x4c, 0xc4, 26],
    home_tint: [0x7f, 0x61, 0x1c, 26],

    danger: [0xb8, 0x43, 0x2c, 0xff],
    ok: [0x1e, 0x7b, 0x34, 0xff],
    syncing: [0x7f, 0x61, 0x1c, 0xff],
};

/// Corner radii, mail's scale plus the calendar's surviving micro-radii.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Radii {
    pub micro: f32,
    pub label: f32,
    pub control: f32,
    pub button: f32,
    pub chip: f32,
    pub card: f32,
    pub toggle: f32,
    pub window: f32,
    pub token: f32,
    /// Bordered groups inside a page (Settings' account cards).
    pub panel: f32,
    /// Floating sheets: the command palette and the event editor.
    pub modal: f32,
}

pub const RADII: Radii = Radii {
    micro: 2.0,
    label: 5.0,
    control: 6.0,
    button: 7.0,
    chip: 8.0,
    card: 9.0,
    toggle: 11.0,
    window: 12.0,
    token: 20.0,
    panel: 11.0,
    modal: 13.0,
};

/// Blackbird's corners (E22.3): the desktop app's window, toolbar-control and label radii, and the
/// console's tight 4 px for controls, cards and menus.
pub const BLACKBIRD_RADII: Radii = Radii {
    micro: 2.0,   // radius/chip
    label: 8.0,   // radius/desktop-label
    control: 4.0, // radius/card
    button: 7.0,  // radius/desktop-toolbar-control
    chip: 8.0,    // radius/desktop-label
    card: 4.0,    // radius/card
    toggle: 11.0, // pill toggles stay round
    window: 11.0, // radius/desktop-window
    token: 20.0,  // pill tokens stay round
    panel: 4.0,   // radius/card
    modal: 6.0,   // radius/window (the console's dialogs)
};

/// Window and pane geometry (calendar geometry survives per §1.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub window_w: f32,
    pub window_h: f32,
    pub window_min_w: f32,
    pub window_min_h: f32,
    pub titlebar_h: f32,
    pub sidebar_w: f32,
    pub list_w: f32,
    pub rail_w: f32,
    pub settings_nav_w: f32,
}

pub const METRICS: Metrics = Metrics {
    window_w: 1240.0,
    window_h: 820.0,
    window_min_w: 900.0,
    window_min_h: 600.0,
    titlebar_h: 52.0,
    sidebar_w: 232.0,
    list_w: 336.0,
    rail_w: 300.0,
    settings_nav_w: 236.0,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadow {
    pub y: f32,
    pub blur: f32,
    pub color: Color,
}

/// The families behind `text::Family` (plan.md §1.3; E22.4). Every one is bundled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fonts {
    pub ui: &'static str,
    pub serif: &'static str,
    pub mono: &'static str,
}

pub const SNAIL_FONTS: Fonts = Fonts {
    ui: "Instrument Sans",
    serif: "Newsreader",
    mono: "DM Mono",
};

/// Blackbird's IBM Plex for the interface; long-form reading keeps Snail's serif (owner,
/// 2026-12-03), since Blackbird has none.
pub const BLACKBIRD_FONTS: Fonts = Fonts {
    ui: "IBM Plex Sans",
    serif: "Newsreader",
    mono: "IBM Plex Mono",
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub mode: Mode,
    pub colors: Colors,
    pub fonts: Fonts,
    pub radii: Radii,
    pub metrics: Metrics,
    pub window_shadow: [Shadow; 2],
    pub modal_shadow: Shadow,
}

pub const LIGHT_THEME: Theme = Theme {
    mode: Mode::Light,
    colors: LIGHT,
    fonts: SNAIL_FONTS,
    radii: RADII,
    metrics: METRICS,
    window_shadow: [
        Shadow {
            y: 24.0,
            blur: 60.0,
            color: [40, 32, 20, 46],
        },
        Shadow {
            y: 2.0,
            blur: 6.0,
            color: [40, 32, 20, 26],
        },
    ],
    modal_shadow: Shadow {
        y: 24.0,
        blur: 60.0,
        color: [40, 32, 20, 87],
    },
};

pub const DARK_THEME: Theme = Theme {
    mode: Mode::Dark,
    colors: DARK,
    fonts: SNAIL_FONTS,
    radii: RADII,
    metrics: METRICS,
    window_shadow: [
        Shadow {
            y: 24.0,
            blur: 60.0,
            color: [0, 0, 0, 140],
        },
        Shadow {
            y: 2.0,
            blur: 6.0,
            color: [0, 0, 0, 90],
        },
    ],
    // On dark, elevation is carried by the surface step and a white hairline, not a shadow.
    modal_shadow: Shadow {
        y: 24.0,
        blur: 60.0,
        color: [0, 0, 0, 90],
    },
};

pub const BLACKBIRD_THEME: Theme = Theme {
    mode: Mode::Dark,
    colors: BLACKBIRD,
    fonts: BLACKBIRD_FONTS,
    radii: BLACKBIRD_RADII,
    metrics: METRICS,
    window_shadow: [
        // shadow/window: 0 24px 60px rgba(0, 0, 0, 0.5)
        Shadow {
            y: 24.0,
            blur: 60.0,
            color: [0, 0, 0, 128],
        },
        Shadow {
            y: 2.0,
            blur: 6.0,
            color: [0, 0, 0, 90],
        },
    ],
    // shadow/modal: 0 24px 60px rgba(0, 0, 0, 0.6)
    modal_shadow: Shadow {
        y: 24.0,
        blur: 60.0,
        color: [0, 0, 0, 153],
    },
};

pub const BLACKBIRD_LIGHT_THEME: Theme = Theme {
    mode: Mode::Light,
    colors: BLACKBIRD_LIGHT,
    fonts: BLACKBIRD_FONTS,
    radii: BLACKBIRD_RADII,
    metrics: METRICS,
    // Light's soft two-layer shadow, cooled to Blackbird's blue-grey.
    window_shadow: [
        Shadow {
            y: 24.0,
            blur: 60.0,
            color: [16, 22, 34, 46],
        },
        Shadow {
            y: 2.0,
            blur: 6.0,
            color: [16, 22, 34, 26],
        },
    ],
    modal_shadow: Shadow {
        y: 24.0,
        blur: 60.0,
        color: [16, 22, 34, 87],
    },
};

/// Which palette is showing. `Mode` is only light or dark (for the native chrome and gpui-kit);
/// a theme is a whole palette, and more than one can be dark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeId {
    Light,
    Dark,
    Blackbird,
    BlackbirdLight,
}

impl ThemeId {
    pub const ALL: [ThemeId; 4] = [
        ThemeId::Light,
        ThemeId::Dark,
        ThemeId::Blackbird,
        ThemeId::BlackbirdLight,
    ];
}

impl Theme {
    pub fn by_mode(mode: Mode) -> &'static Theme {
        match mode {
            Mode::Light => &LIGHT_THEME,
            Mode::Dark => &DARK_THEME,
        }
    }

    pub fn by_id(id: ThemeId) -> &'static Theme {
        match id {
            ThemeId::Light => &LIGHT_THEME,
            ThemeId::Dark => &DARK_THEME,
            ThemeId::Blackbird => &BLACKBIRD_THEME,
            ThemeId::BlackbirdLight => &BLACKBIRD_LIGHT_THEME,
        }
    }
}

// --- Contrast (E1.3b) -----------------------------------------------------------------------

/// Blend `fg` over `bg` using `fg`'s alpha, so translucent borders and tints can be measured.
pub fn composite(fg: Color, bg: Color) -> Color {
    let alpha = fg[3] as f32 / 255.0;
    let blend =
        |index: usize| (fg[index] as f32 * alpha + bg[index] as f32 * (1.0 - alpha)).round() as u8;
    [blend(0), blend(1), blend(2), 0xff]
}

fn linear(channel: u8) -> f32 {
    let value = channel as f32 / 255.0;
    if value <= 0.039_28 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

pub fn luminance(color: Color) -> f32 {
    0.2126 * linear(color[0]) + 0.7152 * linear(color[1]) + 0.0722 * linear(color[2])
}

/// WCAG contrast ratio, treating `fg` as opaque-over-`bg` when it has alpha.
pub fn contrast(fg: Color, bg: Color) -> f32 {
    let fg = if fg[3] < 255 { composite(fg, bg) } else { fg };
    let (a, b) = (luminance(fg), luminance(bg));
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEMES: [(&Theme, &str); 4] = [
        (&LIGHT_THEME, "light"),
        (&DARK_THEME, "dark"),
        (&BLACKBIRD_THEME, "blackbird"),
        (&BLACKBIRD_LIGHT_THEME, "blackbird light"),
    ];

    /// Text pairs, all of which must clear AA. `faint` and the decorative hairlines are handled by
    /// their own documented tests below rather than silently loosened here.
    fn text_pairs(colors: &Colors) -> Vec<(&'static str, Color, Color, f32)> {
        vec![
            ("ink/canvas", colors.ink, colors.canvas, 4.5),
            ("ink/card", colors.ink, colors.card, 4.5),
            ("ink/chrome", colors.ink, colors.chrome, 4.5),
            ("body_ink/canvas", colors.body_ink, colors.canvas, 4.5),
            ("secondary/canvas", colors.secondary, colors.canvas, 4.5),
            ("secondary/card", colors.secondary, colors.card, 4.5),
            ("muted/canvas", colors.muted, colors.canvas, 4.5),
            (
                "accent_text/accent_tint",
                colors.accent_text,
                colors.accent_tint,
                4.5,
            ),
            ("accent/canvas", colors.accent, colors.canvas, 4.5),
            ("ok/card", colors.ok, colors.card, 4.5),
            ("danger/card", colors.danger, colors.card, 4.5),
            // The mail list's rows and the Settings page sit on their own grounds.
            ("ink/list_ground", colors.ink, colors.list_ground, 4.5),
            ("muted/list_ground", colors.muted, colors.list_ground, 4.5),
            (
                "secondary/page_ground",
                colors.secondary,
                colors.page_ground,
                4.5,
            ),
        ]
    }

    #[test]
    fn every_theme_meets_the_text_contrast_floor() {
        for (theme, name) in THEMES {
            for (pair, fg, bg, floor) in text_pairs(&theme.colors) {
                let ratio = contrast(fg, bg);
                assert!(ratio >= floor, "{name} {pair}: {ratio:.2} < {floor:.1}");
            }
        }
    }

    #[test]
    fn filled_button_labels_are_readable() {
        // E22.1 split the fill from the accent so a theme whose accent cannot carry a label
        // (Blackbird's indigo) still gets readable buttons. Dark's white-on-blue predates that
        // split and sits below AA for 12 px text; it is pinned here, not passed, so fixing it is
        // a deliberate change.
        for (theme, name, floor) in [
            (&LIGHT_THEME, "light", 4.5),
            (&DARK_THEME, "dark", 3.0),
            (&BLACKBIRD_THEME, "blackbird", 4.5),
            (&BLACKBIRD_LIGHT_THEME, "blackbird light", 4.5),
        ] {
            let ratio = contrast(theme.colors.on_accent, theme.colors.accent_fill);
            assert!(ratio >= floor, "{name} on_accent/accent_fill: {ratio:.2}");
        }
    }

    #[test]
    fn faint_is_low_contrast_except_where_raised() {
        // Documented, not guarded: the handoff's faint micro-label tone is below AA. Blackbird
        // deliberately raised its faint tone to AA (`deviations` in its tokens.json).
        for (theme, name) in [(&LIGHT_THEME, "light"), (&DARK_THEME, "dark")] {
            let ratio = contrast(theme.colors.faint, theme.colors.canvas);
            assert!(ratio < 4.5, "{name} faint unexpectedly passes: {ratio:.2}");
        }
        for (colors, name) in [
            (&BLACKBIRD, "blackbird"),
            (&BLACKBIRD_LIGHT, "blackbird light"),
        ] {
            let ratio = contrast(colors.faint, colors.canvas);
            assert!(ratio >= 4.5, "{name} faint lost its AA raise: {ratio:.2}");
        }
    }

    #[test]
    fn hairlines_are_decorative_not_meaningful_boundaries() {
        // The handoff's dividers are deliberately faint (~1.2–1.6:1), below WCAG's 3:1 non-text
        // floor. That is acceptable only while a boundary never *carries* meaning on its own: the
        // outlined button in E1.9 paints a fill/label too, and any control whose sole cue is its
        // border must not use these tokens. This test pins the current values so a nudge is noticed.
        for (theme, name) in THEMES {
            let ratio = contrast(theme.colors.border, theme.colors.canvas);
            assert!(ratio < 3.0, "{name} border unexpectedly strong: {ratio:.2}");
        }
    }

    #[test]
    fn surfaces_are_ordered_for_their_theme() {
        // Light themes: the window ground sits between the chrome and the elevated card.
        for (light, name) in [(&LIGHT, "light"), (&BLACKBIRD_LIGHT, "blackbird light")] {
            assert!(luminance(light.desk) < luminance(light.chrome), "{name}");
            assert!(luminance(light.chrome) < luminance(light.canvas), "{name}");
            assert!(luminance(light.sunken) < luminance(light.canvas), "{name}");
            assert!(luminance(light.canvas) < luminance(light.card), "{name}");
        }

        // Dark themes: a near-black ground, with desk below it and chrome/sunken/card above
        // (owner, 2026-09-21; Blackbird keeps the same ranks).
        for (dark, name) in [(&DARK_THEME.colors, "dark"), (&BLACKBIRD, "blackbird")] {
            assert!(
                luminance(dark.canvas) < 0.02,
                "{name} canvas should be near-black"
            );
            assert!(luminance(dark.desk) < luminance(dark.canvas), "{name}");
            assert!(luminance(dark.canvas) < luminance(dark.chrome), "{name}");
            assert!(luminance(dark.chrome) < luminance(dark.sunken), "{name}");
            assert!(luminance(dark.sunken) < luminance(dark.card), "{name}");
        }
    }

    #[test]
    fn borders_are_translucent() {
        for (theme, _) in THEMES {
            let colors = theme.colors;
            assert!(colors.border[3] < 255);
            assert!(colors.search_fill[3] < 255);
            assert!(colors.personal_tint[3] < 255);
        }
    }

    #[test]
    fn only_blackbird_light_greys_the_list_and_the_settings_page() {
        // Light, Dark and Blackbird keep the grounds these surfaces always had.
        for colors in [LIGHT, DARK, BLACKBIRD] {
            assert_eq!(colors.list_ground, colors.canvas);
            assert_eq!(colors.page_ground, colors.card);
        }
        let light = BLACKBIRD_LIGHT;
        assert!(luminance(light.list_ground) < luminance(light.canvas));
        assert!(luminance(light.page_ground) < luminance(light.card));
        // The settings page stays a step lighter than its nav, so the two do not merge.
        assert!(luminance(light.chrome) < luminance(light.page_ground));
        // Timestamps (`soft`) and helper text sit on the greys; they keep AA there. (Light's own
        // `soft` is a known 3.5:1 tone on its canvas, like `faint`.)
        for (pair, bg) in [
            ("soft/list_ground", light.list_ground),
            ("soft/page_ground", light.page_ground),
        ] {
            let ratio = contrast(light.soft, bg);
            assert!(ratio >= 4.5, "blackbird light {pair}: {ratio:.2}");
        }
    }

    #[test]
    fn every_theme_id_resolves_and_blackbird_is_dark() {
        for id in ThemeId::ALL {
            let _ = Theme::by_id(id);
        }
        assert_eq!(Theme::by_id(ThemeId::Blackbird).mode, Mode::Dark);
        assert_eq!(Theme::by_id(ThemeId::BlackbirdLight).mode, Mode::Light);
        // The light variant shares Blackbird's accent, faces and corners.
        let (dark, light) = (&BLACKBIRD_THEME, &BLACKBIRD_LIGHT_THEME);
        assert_eq!(dark.colors.accent_fill, light.colors.accent_fill);
        assert_eq!(dark.colors.on_accent, light.colors.on_accent);
        assert_eq!(dark.fonts, light.fonts);
        assert_eq!(dark.radii, light.radii);
        assert_eq!(Theme::by_id(ThemeId::Light), Theme::by_mode(Mode::Light));
        assert_eq!(Theme::by_id(ThemeId::Dark), Theme::by_mode(Mode::Dark));
    }

    #[test]
    fn report() {
        // Run with `-- --nocapture` to read the table.
        for (theme, name) in THEMES {
            for (pair, fg, bg, _) in text_pairs(&theme.colors) {
                eprintln!("{name:<9} {pair:<28} {:.2}", contrast(fg, bg));
            }
            for (pair, fg, bg) in [
                ("faint/canvas", theme.colors.faint, theme.colors.canvas),
                ("border/canvas", theme.colors.border, theme.colors.canvas),
                (
                    "on_accent/accent_fill",
                    theme.colors.on_accent,
                    theme.colors.accent_fill,
                ),
            ] {
                eprintln!("{name:<9} {pair:<28} {:.2}", contrast(fg, bg));
            }
        }
    }
}
