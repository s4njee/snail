//! The HTML message renderer (plan.md E6): sanitize → html5ever → the `snail-ui` DOM → layout →
//! GPUI elements, including inline `cid:` images (E6.8).
//!
//! Untrusted parsing and sanitization live in `snail-core`; this adapter computes the restricted
//! style subset, asks `snail-ui` for framework-free layout, then paints GPUI elements.

use snail_ui::words::tr;
use snail_ui::{tr, trn};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex};

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::reach::Press as _;
use crate::style::message_px as px;
use snail_core::html::{HtmlNode as CoreNode, SanitizedDocument};
use snail_ui::html::{
    BidiMode, Color as PageColor, DEFAULT_FONT_FAMILY, Element, FontSpec, Node, Style,
    apply_inline_style, first_strong_is_rtl, font_stack, resolve_style,
};
use snail_ui::layout::{self, Fragment, TextMeasure};

/// A decoded inline image, with the size it should occupy.
struct Placed {
    width: f32,
    height: f32,
    render: Arc<RenderImage>,
}

/// The images a document may reference, keyed by content id, and the web fonts it has loaded.
#[derive(Default)]
pub struct Images {
    map: HashMap<String, Placed>,
    /// Remote tokens of `@font-face` sources that have been fetched and registered.
    font_tokens: HashSet<String>,
    /// The stylesheet's family name, lowercased, to the private family it was registered under
    /// (see `snail_core::webfont`). Only this message's text is set in its fonts.
    font_aliases: HashMap<String, String>,
}

impl Images {
    /// Decode every inline (`cid:`) image from the raw MIME (E6.8). Remote `http(s)` images are
    /// deliberately absent, so they render as reserved-size placeholders (E6.2).
    pub fn from_message(raw: &[u8]) -> Self {
        let mut map = HashMap::new();
        for inline in snail_core::mime::inline_images(raw) {
            if let Some(placed) = decode(&inline.bytes) {
                map.insert(inline.content_id, placed);
            }
        }
        Self {
            map,
            ..Self::default()
        }
    }

    fn resolve(&self, src: &str) -> Option<&Placed> {
        let key = src
            .strip_prefix("cid:")
            .unwrap_or(src)
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        self.map.get(key)
    }

    fn size(&self, src: &str) -> Option<(f32, f32)> {
        self.resolve(src)
            .map(|placed| (placed.width, placed.height))
    }

    /// Add a remote image once it has been fetched and decoded (E6.8).
    pub fn insert_remote(&mut self, url: &str, width: f32, height: f32, render: Arc<RenderImage>) {
        self.map.insert(
            url.to_string(),
            Placed {
                width,
                height,
                render,
            },
        );
    }

    /// Record a web font registered for this document: `tokens` are all of the face's sources,
    /// so none of them is fetched again.
    pub fn insert_font(&mut self, tokens: &[String], family: &str, alias: &str) {
        self.font_tokens.extend(tokens.iter().cloned());
        self.font_aliases
            .insert(family.to_lowercase(), alias.to_string());
    }

    pub fn contains(&self, url: &str) -> bool {
        self.map.contains_key(url) || self.font_tokens.contains(url)
    }
}

/// Register a web font already renamed by `snail_core::webfont::prepare`. Registration is
/// process-wide and cannot be undone, so each distinct face is added once; reopening a message
/// reuses it. Returns whether the face is available.
pub fn register_web_font(bytes: Vec<u8>, cx: &App) -> bool {
    static REGISTERED: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    let key = hasher.finish();
    let mut registered = REGISTERED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if registered.contains(&key) {
        return true;
    }
    match cx
        .text_system()
        .add_fonts(vec![std::borrow::Cow::Owned(bytes)])
    {
        Ok(()) => {
            registered.insert(key);
            true
        }
        Err(error) => {
            log::warn!("html: web font rejected by the text system: {error}");
            false
        }
    }
}

pub fn prepare_document(html: &str) -> SanitizedDocument {
    snail_core::html::sanitize_document(html)
}

/// Decode an image to BGRA bytes plus its size, ready for gpui's `RenderImage`.
pub fn decode_to_bgra(bytes: &[u8]) -> Option<(f32, f32, Vec<u8>)> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let mut rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    // gpui's RenderImage buffer is BGRA; the image crate decodes to RGBA.
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some((width as f32, height as f32, rgba.into_raw()))
}

/// Build a gpui image from BGRA bytes, with a one-pixel [`EDGE_PAD`] around it.
///
/// GPUI samples images from a shared atlas with linear filtering and no gutter between tiles, so
/// an image drawn larger than its pixels blends its outermost row and column with whatever tile
/// sits next to it — thin grey or black lines along image edges that Apple Mail does not have.
/// Padding each image with a copy of its own edge moves that blend into the pad, which the
/// painter clips away.
pub fn render_image(width: f32, height: f32, bgra: Vec<u8>) -> Arc<RenderImage> {
    let (padded_width, padded_height) = (width as u32 + 2 * EDGE_PAD, height as u32 + 2 * EDGE_PAD);
    let padded = pad_edges(width as u32, height as u32, &bgra);
    let buffer = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(
        padded_width,
        padded_height,
        padded,
    )
    .expect("padded buffer matches its dimensions");
    Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
}

/// Texels of replicated edge around every image texture; see [`render_image`].
pub const EDGE_PAD: u32 = 1;

/// Surround a `width` × `height` 4-byte-per-pixel image with [`EDGE_PAD`] copies of its edge
/// pixels (clamp-to-edge, done by hand because the atlas cannot).
pub fn pad_edges(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    let (width, height, pad) = (width as usize, height as usize, EDGE_PAD as usize);
    let padded_width = width + 2 * pad;
    let mut out = Vec::with_capacity(padded_width * (height + 2 * pad) * 4);
    for row in 0..height + 2 * pad {
        let source_row = row.saturating_sub(pad).min(height.saturating_sub(1));
        for column in 0..padded_width {
            let source_column = column.saturating_sub(pad).min(width.saturating_sub(1));
            let at = (source_row * width + source_column) * 4;
            out.extend_from_slice(&pixels[at..at + 4]);
        }
    }
    out
}

fn decode(bytes: &[u8]) -> Option<Placed> {
    let (width, height, bgra) = decode_to_bgra(bytes)?;
    Some(Placed {
        width,
        height,
        render: render_image(width, height, bgra),
    })
}

/// A laid-out HTML document, in the display-list form the painter consumes.
pub struct HtmlView {
    fragments: Vec<Fragment>,
    width: f32,
    pub height: f32,
    selection: gpui_kit::base::TextSelectionHandle,
    /// The text a paragraph at a time, for screen readers: on screen it is one element a word,
    /// and only the words in view.
    paragraphs: Rc<[String]>,
    /// The colours `adopt_colors` last painted the fragments in.
    adopted: Option<ReaderColors>,
    page: Page,
    /// Whether the theme was dark when this was laid out, for mail that looks different then.
    laid_out_dark: Option<bool>,
}

/// The page a message is drawn on: what shows where the message sets no colour itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Page {
    /// The sender's dark rules apply.
    dark: bool,
    ground: PageColor,
    text: PageColor,
    link: PageColor,
}

impl Page {
    /// White paper, whatever the app's theme: what nearly all mail is designed for.
    fn paper() -> Self {
        let style = Style::default();
        Self {
            dark: false,
            ground: [0xff; 4],
            text: style.color,
            link: style.link_color,
        }
    }

    /// The page for the sender's dark rules. It is only dark itself when the message declares
    /// that it can stand on one; otherwise the rules must bring their own backgrounds.
    fn dark(document: &SanitizedDocument, theme: &snail_ui::theme::Theme) -> Self {
        if document.dark_page {
            Self {
                dark: true,
                ground: theme.colors.canvas,
                text: theme.colors.ink,
                link: theme.colors.accent_text,
            }
        } else {
            Self {
                dark: true,
                ..Self::paper()
            }
        }
    }
}

/// Whether the sender designed the message for dark themes too.
fn offers_dark(document: &SanitizedDocument) -> bool {
    document.dark_page
        || document
            .stylesheet
            .to_ascii_lowercase()
            .contains("prefers-color-scheme")
}

/// Build the styled tree on the page it reads best on. In a dark theme, a message that comes with
/// dark colours is shown in them. Senders write those for engines that support more CSS than this
/// one, so if any of the text would sink into its background, the message goes back on paper.
fn styled_page(
    document: &SanitizedDocument,
    images: &Images,
    show_quotes: bool,
    width: f32,
    dark_theme: Option<&snail_ui::theme::Theme>,
) -> (Vec<Node>, Page) {
    let paper = || {
        let page = Page::paper();
        let (nodes, _) = parse_to_dom_at(document, images, show_quotes, width, page);
        (nodes, page)
    };
    let Some(theme) = dark_theme.filter(|_| offers_dark(document)) else {
        return paper();
    };
    let page = Page::dark(document, theme);
    let (dark, ground) = parse_to_dom_at(document, images, show_quotes, width, page);
    let light = paper();
    if faint_letters(&dark, ground) > faint_letters(&light.0, light.1.ground) {
        return light;
    }
    (dark, Page { ground, ..page })
}

/// How many letters are too close in colour to what is behind them to be read. Some always are:
/// senders hide preview text this way.
fn faint_letters(nodes: &[Node], ground: PageColor) -> usize {
    const LEGIBLE: f32 = 2.5;
    fn visit(nodes: &[Node], color: PageColor, ground: Option<PageColor>) -> usize {
        nodes
            .iter()
            .map(|node| match node {
                Node::Text(text) => match ground {
                    Some(ground) if snail_ui::theme::contrast(color, ground) < LEGIBLE => {
                        text.chars().filter(|c| c.is_alphanumeric()).count()
                    }
                    _ => 0,
                },
                Node::Element(element) => {
                    let style = &element.style;
                    if style.display == snail_ui::html::Display::None {
                        return 0;
                    }
                    let behind = match style.background {
                        Some(color) if color[3] == 0xff => Some(color),
                        // Over a picture there is no telling.
                        _ if style.background_image.is_some() => None,
                        _ => ground,
                    };
                    visit(&element.children, style.color, behind)
                }
            })
            .sum()
    }
    visit(nodes, Style::default().color, Some(ground))
}

/// Colours for a document drawn on the app's own ground rather than on white paper: feed
/// articles, which carry no page colour of their own (backlog-rss R4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderColors {
    pub text: snail_ui::html::Color,
    pub link: snail_ui::html::Color,
    /// Boxes with a background, such as code blocks and table headers.
    pub fill: snail_ui::html::Color,
    /// Rules and borders.
    pub line: snail_ui::html::Color,
}

impl HtmlView {
    /// Repaint every word, box and rule in the theme's colours, as a reader mode does, so text
    /// authored for white paper stays legible on a dark theme. Cheap when nothing changed.
    pub fn adopt_colors(&mut self, colors: ReaderColors) {
        if self.adopted == Some(colors) {
            return;
        }
        self.adopted = Some(colors);
        for fragment in &mut self.fragments {
            match fragment {
                Fragment::Rect { rect, color, .. } if color[3] > 0 => {
                    *color = if rect.w <= 2.0 || rect.h <= 2.0 {
                        colors.line
                    } else {
                        colors.fill
                    };
                }
                Fragment::Border { color, .. } => *color = colors.line,
                Fragment::Word { color, href, .. } => {
                    *color = if href.is_some() {
                        colors.link
                    } else {
                        colors.text
                    };
                }
                _ => {}
            }
        }
    }

    pub fn selection(&self) -> gpui_kit::base::TextSelectionHandle {
        self.selection.clone()
    }

    pub fn fragments(&self) -> &[Fragment] {
        &self.fragments
    }

    /// The width this view was laid out at, so a relayout can be skipped when it is unchanged.
    pub fn width(&self) -> f32 {
        self.width
    }

    /// Whether the app has gone from light to dark, or back, since a message with colours for both
    /// was laid out.
    pub fn theme_changed(&self, cx: &App) -> bool {
        self.laid_out_dark
            .is_some_and(|dark| dark != dark_theme(cx).is_some())
    }
}

impl HtmlView {
    /// Keep showing the colours this was laid out in, when it could not be laid out again.
    pub fn keep_colors(&mut self, cx: &App) {
        if self.laid_out_dark.is_some() {
            self.laid_out_dark = Some(dark_theme(cx).is_some());
        }
    }
}

fn dark_theme(cx: &App) -> Option<&'static snail_ui::theme::Theme> {
    let theme = crate::style::palette(cx);
    (theme.mode == snail_ui::theme::Mode::Dark).then_some(theme)
}

/// Style and lay out `document` at `width`, measuring text with the window's text system. Mail
/// that comes with dark colours is shown in them when the theme is dark.
pub fn layout_document(
    document: &SanitizedDocument,
    width: f32,
    window: &Window,
    images: &Images,
    selection: Option<gpui_kit::base::TextSelectionHandle>,
    show_quotes: bool,
    cx: &mut App,
) -> Result<HtmlView, layout::LayoutError> {
    let theme = dark_theme(cx);
    let mut view = layout_on(
        document,
        width,
        window,
        images,
        selection,
        show_quotes,
        theme,
        cx,
    )?;
    view.laid_out_dark = offers_dark(document).then_some(theme.is_some());
    Ok(view)
}

/// [`layout_document`] for printing: always the message's light colours, on white.
pub fn layout_for_paper(
    document: &SanitizedDocument,
    width: f32,
    window: &Window,
    images: &Images,
    show_quotes: bool,
    cx: &mut App,
) -> Result<HtmlView, layout::LayoutError> {
    layout_on(document, width, window, images, None, show_quotes, None, cx)
}

#[allow(clippy::too_many_arguments)]
fn layout_on(
    document: &SanitizedDocument,
    width: f32,
    window: &Window,
    images: &Images,
    selection: Option<gpui_kit::base::TextSelectionHandle>,
    show_quotes: bool,
    dark_theme: Option<&snail_ui::theme::Theme>,
    cx: &mut App,
) -> Result<HtmlView, layout::LayoutError> {
    let (mut dom, page) = styled_page(document, images, show_quotes, width, dark_theme);
    resolve_font_families(&mut dom, &images.font_aliases, window.text_system());
    let measure = GpuiMeasure {
        text_system: window.text_system(),
    };
    let result =
        layout::layout_with_limits(&dom, width, &measure, layout::LayoutLimits::default())?;
    let selection = selection.unwrap_or_else(|| {
        gpui_kit::base::TextSelectionHandle::new(document.plain_text.clone(), cx)
    });
    selection.set_fallback_copy_text(document.plain_text.clone(), cx);
    Ok(HtmlView {
        fragments: result.fragments,
        width,
        height: result.height,
        selection,
        paragraphs: crate::reach::paragraphs(&document.plain_text),
        adopted: None,
        page,
        laid_out_dark: None,
    })
}

/// Replace every element's font stack with the first family this machine actually has.
///
/// Measurement and painting both read the resolved name, so they cannot disagree about which
/// face a word is set in. Resolving here, rather than handing GPUI the stack, matters because
/// GPUI only uses a `Font`'s `fallbacks` for missing *glyphs*: a missing *family* drops straight
/// to GPUI's own fallback stack, which starts with a monospace face. A stack with nothing
/// installed becomes `None`, which both sides treat as [`DEFAULT_FONT_FAMILY`].
///
/// A family the message loaded as a web font is swapped for its private alias first, so it is
/// found only by this message (`snail_core::webfont`).
fn resolve_font_families(
    nodes: &mut [Node],
    aliases: &HashMap<String, String>,
    text_system: &WindowTextSystem,
) {
    for node in nodes {
        if let Node::Element(element) = node {
            if let Some(stack) = element.style.font_family.take() {
                let stack = if aliases.is_empty() {
                    stack
                } else {
                    font_stack(&stack)
                        .map(|family| {
                            aliases
                                .get(&family.to_lowercase())
                                .map(String::as_str)
                                .unwrap_or(family)
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                element.style.font_family = first_installed(&stack, text_system);
            }
            resolve_font_families(&mut element.children, aliases, text_system);
        }
    }
}

/// The first installed family in a normalized stack, cached per stack: a newsletter repeats
/// the same few stacks on hundreds of elements.
fn first_installed(stack: &str, text_system: &WindowTextSystem) -> Option<String> {
    static RESOLVED: LazyLock<Mutex<HashMap<String, Option<String>>>> =
        LazyLock::new(Mutex::default);
    let lock = || {
        RESOLVED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if let Some(resolved) = lock().get(stack) {
        return resolved.clone();
    }
    let resolved = font_stack(stack)
        .find(|family| family_installed(family, text_system))
        .map(str::to_string);
    lock().insert(stack.to_string(), resolved.clone());
    resolved
}

/// Whether the platform has `family`. GPUI's `font_id`, which would report a missing family,
/// is private; `resolve_font` instead substitutes GPUI's fallback face. So a family is installed
/// when it resolves to something other than that fallback — or when it *is* the fallback.
fn family_installed(family: &str, text_system: &WindowTextSystem) -> bool {
    let fallback = text_system.resolve_font(&font("\u{1}snail: no such family"));
    let id = text_system.resolve_font(&font(family.to_string()));
    id != fallback
        || text_system
            .get_font_for_id(fallback)
            .is_some_and(|face| face.family.eq_ignore_ascii_case(family))
}

pub fn has_quoted_content(document: &SanitizedDocument) -> bool {
    fn visit(nodes: &[CoreNode]) -> bool {
        nodes.iter().any(|node| match node {
            CoreNode::Element(element) => {
                element.tag.eq_ignore_ascii_case("blockquote") || visit(&element.children)
            }
            CoreNode::Text(_) => false,
        })
    }
    visit(&document.roots)
}

/// Write only the already-sanitized, network-inert document for the browser escape hatch.
pub fn browser_file(document: &SanitizedDocument) -> std::io::Result<PathBuf> {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\">\
         <style>{}</style>{}",
        document.stylesheet, document.html
    );
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    let path = std::env::temp_dir().join(format!("snail-message-{:016x}.html", hasher.finish()));
    std::fs::write(&path, body)?;
    Ok(path)
}

/// Paint only fragments intersecting the viewport (plus overscan) while retaining a full-height
/// document box so the native scroll container keeps correct geometry (E6.7).
/// The reading pane keeps the destination outside the scrollable message so it is not obscured
/// by the link itself or clipped when the message scrolls.
pub fn paint_mail(
    view: &HtmlView,
    images: &Images,
    visible_top: f32,
    visible_height: f32,
    status: &Entity<LinkStatus>,
    plain: Option<&snail_ui::theme::Theme>,
) -> AnyElement {
    let ink = plain
        .map(|palette| crate::style::color(palette.colors.ink))
        .unwrap_or_else(|| {
            if view.page.dark {
                crate::style::color(view.page.text)
            } else {
                rgb(0x202020).into()
            }
        });
    let colors = plain.map(|palette| (ink, crate::style::color(palette.colors.accent_text)));
    paint_on(
        view,
        images,
        visible_top,
        visible_height,
        plain
            .is_none()
            .then(|| crate::style::color(view.page.ground)),
        ink,
        Some(status),
        colors,
    )
}

#[derive(Default)]
pub struct LinkStatus {
    hovered: Option<(usize, SharedString)>,
}

impl LinkStatus {
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.hovered.take().is_some() {
            cx.notify();
        }
    }

    fn hover(&mut self, index: usize, target: &str, inside: bool, cx: &mut Context<Self>) {
        if inside {
            let Ok(url) = url::Url::parse(target) else {
                self.clear(cx);
                return;
            };
            if !matches!(url.scheme(), "http" | "https" | "mailto") {
                self.clear(cx);
                return;
            }
            let display = SharedString::from(url.to_string());
            if self.hovered.as_ref() != Some(&(index, display.clone())) {
                self.hovered = Some((index, display));
                cx.notify();
            }
        } else if self
            .hovered
            .as_ref()
            .is_some_and(|(hovered, _)| *hovered == index)
        {
            self.clear(cx);
        }
    }
}

impl Render for LinkStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = crate::style::palette(cx);
        div()
            .absolute()
            .bottom(px(6.))
            .left(px(8.))
            .right(px(8.))
            .when_some(self.hovered.as_ref(), |this, (_, target)| {
                this.px_2()
                    .py_1()
                    .rounded(px(palette.radii.control))
                    .border_1()
                    .border_color(crate::style::color(palette.colors.border_strong))
                    .bg(crate::style::color(palette.colors.chrome))
                    .child(
                        crate::style::text(
                            target.clone(),
                            snail_ui::text::TextRole::ReadingMeta,
                            cx,
                        )
                        .truncate(),
                    )
            })
    }
}

pub fn privacy_notes(
    document: Option<&SanitizedDocument>,
    warning: Option<&snail_core::privacy::SenderWarning>,
    cx: &App,
) -> Div {
    let palette = crate::style::palette(cx);
    let tracking = document.and_then(|doc| {
        let mut notes = Vec::new();
        if doc.blocked_trackers > 0 {
            let count = doc.blocked_trackers;
            notes.push(trn!(
                count,
                "{count} tracker blocked",
                "{count} trackers blocked"
            ));
        }
        if doc.removed_link_parameters > 0 {
            let count = doc.removed_link_parameters;
            notes.push(trn!(
                count,
                "{count} tracking parameter removed",
                "{count} tracking parameters removed"
            ));
        }
        (!notes.is_empty()).then(|| notes.join(" · "))
    });
    div().flex().flex_col().gap_1()
        .when_some(tracking,|this,label|this.child(
            crate::style::text(label,snail_ui::text::TextRole::ReadingMeta,cx)))
        .when_some(warning,|this,report| {
            let spf=report.spf.unwrap_or(tr("not reported"));
            let dkim=if report.dkim.is_empty() {tr("not reported").into()} else {report.dkim.join(", ")};
            this.child(div().border_l(px(2.)).border_color(crate::style::color(palette.colors.danger))
                .pl_2().py_1()
                .child(crate::style::text(tr!("Gmail reported a sender authentication failure for {domain}.", domain = report.domain),
                    snail_ui::text::TextRole::ButtonLabel,cx))
                .child(crate::style::text(tr!("DMARC failed · SPF {spf} · DKIM {dkim}. Forwarding can also cause a failure.", spf = spf, dkim = dkim),
                    snail_ui::text::TextRole::ReadingMeta,cx)))
        })
}

/// Paint on the app's own ground, after `HtmlView::adopt_colors`: for documents written without
/// a page colour of their own, such as feed articles (backlog-rss R4.2).
pub fn paint_themed(
    view: &HtmlView,
    images: &Images,
    visible_top: f32,
    visible_height: f32,
) -> AnyElement {
    let text = view
        .adopted
        .map(|colors| rgba(to_u32(colors.text)).into())
        .unwrap_or_else(|| rgb(0x202020).into());
    paint_on(
        view,
        images,
        visible_top,
        visible_height,
        None,
        text,
        None,
        None,
    )
}

fn paint_on(
    view: &HtmlView,
    images: &Images,
    visible_top: f32,
    visible_height: f32,
    ground: Option<gpui::Hsla>,
    text: gpui::Hsla,
    status: Option<&Entity<LinkStatus>>,
    text_colors: Option<(Hsla, Hsla)>,
) -> AnyElement {
    let overscan = 320.0;
    let min_y = (visible_top - overscan).max(0.0);
    let max_y = visible_top + visible_height.max(600.0) + overscan;
    crate::reach::article(view.paragraphs.clone())
        .relative()
        .w(px(view.width))
        .h(px(view.height))
        .when_some(ground, |this, ground| this.bg(ground))
        .text_color(text)
        .children(
            view.fragments
                .iter()
                .enumerate()
                .filter_map(|(index, fragment)| {
                    fragment_intersects(fragment, min_y, max_y).then(|| {
                        paint_fragment(
                            index,
                            fragment,
                            images,
                            &view.selection,
                            status,
                            text_colors,
                            snail_ui::theme::luminance(view.page.ground) < 0.2,
                        )
                    })
                }),
        )
        .into_any_element()
}

fn fragment_intersects(fragment: &Fragment, min_y: f32, max_y: f32) -> bool {
    let (top, bottom) = match fragment {
        Fragment::Rect { rect, .. }
        | Fragment::Border { rect, .. }
        | Fragment::Image { rect, .. } => (rect.y, rect.y + rect.h),
        Fragment::Word { y, font, .. } => (*y, *y + layout::line_height(font)),
    };
    bottom >= min_y && top <= max_y
}

fn paint_fragment(
    index: usize,
    fragment: &Fragment,
    images: &Images,
    selection: &gpui_kit::base::TextSelectionHandle,
    status: Option<&Entity<LinkStatus>>,
    text_colors: Option<(Hsla, Hsla)>,
    dark_page: bool,
) -> AnyElement {
    match fragment {
        Fragment::Rect {
            rect,
            color,
            radius,
        } => div()
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .h(px(rect.h))
            .bg(rgba(to_u32(*color)))
            .rounded(px(*radius))
            .into_any_element(),
        Fragment::Border {
            rect,
            color,
            width,
            radius,
        } => div()
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .h(px(rect.h))
            .border(px((*width).max(0.75)))
            .border_color(rgba(to_u32(*color)))
            .rounded(px(*radius))
            .into_any_element(),
        Fragment::Word {
            x,
            y,
            text,
            font,
            color,
            strike,
            href,
            space_after,
            ..
        } => {
            // Paint each word in a box exactly its CSS line height tall, so GPUI centres the
            // glyphs where layout put the line. Without it GPUI used its own default line height
            // (about 1.6×), which drew every line of email text lower than laid out and left a
            // `line-height: 50px` button's label at the top instead of in the middle.
            let line = layout::line_height(font);
            let selectable = gpui_kit::base::SelectableText::with_handle(
                format!("html-word-{index}"),
                selection.clone(),
                // The trailing space is only for copying; layout draws underlines, so it is never
                // decorated.
                if *space_after {
                    format!("{text} ")
                } else {
                    text.clone()
                },
            )
            .document_order(index as u64);
            let weight = if font.bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            };
            let family = font
                .family
                .clone()
                .unwrap_or_else(|| DEFAULT_FONT_FAMILY.into());
            let color = text_colors
                .map(|(ink, link)| if href.is_some() { link } else { ink })
                .unwrap_or_else(|| rgba(to_u32(*color)).into());
            if let Some(href) = href {
                let target = href.clone();
                let tooltip = target.clone();
                let visible = text.clone();
                gpui_kit::base::Link::new(format!("html-link-{index}"))
                    .absolute()
                    .left(px(*x))
                    .top(px(*y))
                    .font_family(family)
                    .text_size(px(font.size))
                    .text_color(color)
                    .font_weight(weight)
                    .line_height(px(line))
                    .when(*strike, |this| this.line_through())
                    .when(font.italic, |this| this.italic())
                    .href(target.clone())
                    .accessibility_label(visible.clone())
                    .when_some(status.cloned(), |this, status| {
                        let target = target.clone();
                        this.on_hover(move |inside, _, cx| {
                            status
                                .update(cx, |status, cx| status.hover(index, &target, *inside, cx))
                        })
                    })
                    .when(status.is_none(), |this| {
                        this.tooltip(move |window, cx| link_tooltip(&tooltip, window, cx))
                    })
                    .open_with(move |href, _, window, cx| {
                        open_link(visible.clone(), href.to_string(), window, cx)
                    })
                    .child(selectable)
                    .into_any_element()
            } else {
                div()
                    .absolute()
                    .left(px(*x))
                    .top(px(*y))
                    .font_family(family)
                    .text_size(px(font.size))
                    .text_color(color)
                    .font_weight(weight)
                    .line_height(px(line))
                    .when(*strike, |this| this.line_through())
                    .when(font.italic, |this| this.italic())
                    .child(selectable)
                    .into_any_element()
            }
        }
        Fragment::Image {
            rect,
            src,
            href,
            background,
        } => {
            // A CSS background that cannot be shown leaves its box as it is, as in a browser. A
            // placeholder here drew only its 1px frame, because the box's own content covers the
            // rest — thin grey lines along table cells that Apple Mail does not have.
            if *background && images.resolve(src).is_none() {
                return div().into_any_element();
            }
            // The box is placed in document space; the picture fills it.
            let picture = match images.resolve(src) {
                // A real inline image (E6.8).
                // `Fill` is HTML's default `object-fit`. GPUI's own default is `Contain`, which
                // shrank the picture to fit inside any box whose aspect ratio differed.
                // The texture carries an EDGE_PAD border; draw it that much larger and let the
                // frame clip it, so the filtered edge lands outside the box.
                Some(placed) => {
                    let pad_x = rect.w / placed.width.max(1.0) * EDGE_PAD as f32;
                    let pad_y = rect.h / placed.height.max(1.0) * EDGE_PAD as f32;
                    img(ImageSource::Render(placed.render.clone()))
                        .object_fit(ObjectFit::Fill)
                        .absolute()
                        .left(px(-pad_x))
                        .top(px(-pad_y))
                        .w(px(rect.w + 2.0 * pad_x))
                        .h(px(rect.h + 2.0 * pad_y))
                        .into_any_element()
                }
                // A blocked remote image or a missing part: reserved size, no fetch (E6.2).
                None => div()
                    .size_full()
                    .bg(rgb(if dark_page { 0x2e2e2e } else { 0xefefef }))
                    .border_1()
                    .border_color(rgb(if dark_page { 0x484848 } else { 0xd5d5d5 }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(rgb(0x848484))
                    .when(rect.w >= 120.0 && rect.h >= 48.0, |this| {
                        this.child(if src.is_empty() {
                            "[image]"
                        } else {
                            "[remote image blocked]"
                        })
                    })
                    .into_any_element(),
            };
            let frame = div()
                .id(format!("html-image-{index}"))
                .absolute()
                .left(px(rect.x))
                .top(px(rect.y))
                .w(px(rect.w))
                .h(px(rect.h))
                .overflow_hidden()
                .child(picture);
            match href {
                // A linked image (an email's buttons, logos and banners): the whole box is the
                // link, with its target on hover, like Apple Mail.
                Some(target) => {
                    let tooltip = target.clone();
                    let target = target.clone();
                    frame
                        .cursor_pointer()
                        .when_some(status.cloned(), |this, status| {
                            let target = target.clone();
                            this.on_hover(move |inside, _, cx| {
                                status.update(cx, |status, cx| {
                                    status.hover(index, &target, *inside, cx)
                                })
                            })
                        })
                        .when(status.is_none(), |this| {
                            this.tooltip(move |window, cx| link_tooltip(&tooltip, window, cx))
                        })
                        .on_press(move |_, window, cx| {
                            // No visible text to disagree with the target, so nothing to confirm.
                            open_link(String::new(), target.clone(), window, cx)
                        })
                        .into_any_element()
                }
                None => frame.into_any_element(),
            }
        }
    }
}

/// A link's target on hover, wrapped at a readable width. Tracking links run to hundreds of
/// characters with no spaces; on one line they ran off the window.
fn link_tooltip(target: &str, window: &mut Window, cx: &mut App) -> AnyView {
    let target = SharedString::from(target.to_string());
    gpui_kit::component::tooltip::Tooltip::element(move |_, _| {
        div().max_w(px(LINK_TOOLTIP_WIDTH)).child(target.clone())
    })
    .build(window, cx)
}

/// About Apple Mail's link-tooltip width.
const LINK_TOOLTIP_WIDTH: f32 = 420.0;

pub fn open_link(visible: String, target: String, window: &mut Window, cx: &mut App) {
    let (target, _) = snail_core::privacy::clean_link(&target);
    if !matches!(
        target.to_ascii_lowercase().split(':').next(),
        Some("http" | "https" | "mailto")
    ) {
        return;
    }
    if !link_needs_confirmation(&visible, &target) {
        cx.open_url(&target);
        return;
    }
    let detail = tr!(
        "The link text says “{visible}”, but it opens:\n{target}",
        visible = visible,
        target = target
    );
    let answer = window.prompt(
        PromptLevel::Warning,
        "Open a different link target?",
        Some(&detail),
        &[
            PromptButton::ok(tr("Open link")),
            PromptButton::cancel(tr("Cancel")),
        ],
        cx,
    );
    cx.spawn(async move |cx| {
        if answer.await.ok() == Some(0) {
            cx.update(|cx| cx.open_url(&target));
        }
    })
    .detach();
}

fn link_needs_confirmation(visible: &str, target: &str) -> bool {
    snail_core::privacy::link_needs_confirmation(visible, target)
}

fn to_u32(color: [u8; 4]) -> u32 {
    (color[0] as u32) << 24 | (color[1] as u32) << 16 | (color[2] as u32) << 8 | color[3] as u32
}

#[cfg(test)]
fn parse_to_dom(document: &SanitizedDocument, images: &Images, show_quotes: bool) -> Vec<Node> {
    parse_to_dom_at(
        document,
        images,
        show_quotes,
        layout::DEFAULT_DOCUMENT_WIDTH,
        Page::paper(),
    )
    .0
}

/// Build the styled tree for a document laid out `width` wide. The width decides which `@media`
/// blocks apply, as the viewport does in a browser: mobile-first mail keeps its desktop layout
/// (side-by-side columns, wider containers) behind `@media (min-width: …)`. Also returns the
/// colour of the page under it, which a dark message may set on its `body`.
fn parse_to_dom_at(
    document: &SanitizedDocument,
    images: &Images,
    show_quotes: bool,
    width: f32,
    page: Page,
) -> (Vec<Node>, PageColor) {
    let mut sheet = parse_sheet(&document.stylesheet, width, page.dark);
    let mut roots = Vec::new();
    let mut parent = Style {
        color: page.text,
        link_color: page.link,
        ..Style::default()
    };
    let mut ground = page.ground;
    if page.dark {
        // Dark designs start from the body: a black page and pale text for everything on it.
        let mut body = parent.clone();
        let none = HashMap::new();
        for important in [false, true] {
            apply_sheet(&mut body, "body", &none, &[], &sheet, important);
        }
        parent.color = body.color;
        ground = body
            .background
            .filter(|color| color[3] == 0xff)
            .unwrap_or(ground);
        // Where the body had attributes, a `<div>` carries them, and has to follow too.
        for compound in sheet.iter_mut().flat_map(|rule| &mut rule.compounds) {
            if compound
                .tag
                .as_deref()
                .is_some_and(|tag| tag.eq_ignore_ascii_case("body"))
            {
                compound.tag = None;
                compound.classes.push(snail_core::html::BODY_CLASS.into());
            }
        }
    }
    let ancestors = Vec::new();
    build_children(
        &document.roots,
        &parent,
        images,
        &sheet,
        show_quotes,
        None,
        &ancestors,
        &mut roots,
    );
    (roots, ground)
}

/// The direction of the first letter in `nodes`: what `dir="auto"` means.
fn automatic_direction(nodes: &[CoreNode]) -> Option<bool> {
    nodes.iter().find_map(|node| match node {
        CoreNode::Text(text) => first_strong_is_rtl(text),
        CoreNode::Element(element) => automatic_direction(&element.children),
    })
}

fn build_children(
    source: &[CoreNode],
    parent: &Style,
    images: &Images,
    sheet: &[Rule],
    show_quotes: bool,
    inherited_cell_padding: Option<f32>,
    ancestors: &[(String, HashMap<String, String>)],
    out: &mut Vec<Node>,
) -> bool {
    for child in source {
        match child {
            // White space between elements separates the words on either side of it
            // (`<span>0</span> <span>item(s)</span>`), so it is kept, collapsed to one space.
            CoreNode::Text(text) if text.trim().is_empty() => {
                if !text.is_empty() {
                    out.push(Node::Text(" ".to_string()));
                }
            }
            CoreNode::Text(text) => out.push(Node::Text(text.clone())),
            CoreNode::Element(element) => {
                let tag = element.tag.clone();
                if !show_quotes && tag.eq_ignore_ascii_case("blockquote") {
                    return true;
                }
                let map = element.attrs.clone();

                // Precedence (E6.3/E6.4): tag + presentational attrs, then <style>/class rules in
                // specificity order, then the inline style attribute. resolve_style applies the
                // inline style itself, so it is withheld here and applied last.
                let mut presentational = map.clone();
                presentational.remove("style");
                let mut style = resolve_style(&tag, &presentational, parent);
                let direction = map.get("dir").map(|dir| dir.trim().to_ascii_lowercase());
                if direction.as_deref() == Some("auto") || (tag == "bdi" && direction.is_none()) {
                    style.rtl = automatic_direction(&element.children).unwrap_or(false);
                    style.bidi = BidiMode::Isolate;
                }
                // CSS's order: sheet, inline, then `!important` sheet, then `!important` inline —
                // which is how a `@media` rule overrides an inline width.
                let (inline_normal, inline_important) = map
                    .get("style")
                    .map(|inline| split_important(inline))
                    .unwrap_or_default();
                apply_sheet(&mut style, &tag, &map, ancestors, sheet, false);
                apply_inline_style(&mut style, &inline_normal);
                apply_sheet(&mut style, &tag, &map, ancestors, sheet, true);
                apply_inline_style(&mut style, &inline_important);
                if matches!(tag.as_str(), "td" | "th")
                    && let Some(padding) = inherited_cell_padding
                    && style.padding_top == 0.0
                    && style.padding_right == 0.0
                    && style.padding_bottom == 0.0
                    && style.padding_left == 0.0
                {
                    style.padding_top = padding;
                    style.padding_right = padding;
                    style.padding_bottom = padding;
                    style.padding_left = padding;
                }

                // Hand the layout engine the image's *natural* size, kept separate from the
                // sender's specified width/height (E6.8). Layout completes a single specified
                // dimension from the natural aspect ratio, as a browser does. Remote images are
                // keyed by their `snail-remote:` token and resolve once fetched; a blocked one
                // stays unknown and layout reserves its placeholder box.
                if tag == "img" {
                    style.natural_size = map.get("src").and_then(|src| images.size(src));
                }

                let mut children = Vec::new();
                let mut child_ancestors = ancestors.to_vec();
                child_ancestors.push((tag.clone(), map.clone()));
                let child_cell_padding = if tag == "table" {
                    Some(style.cell_padding)
                } else {
                    inherited_cell_padding
                };
                let quote_boundary = build_children(
                    &element.children,
                    &style,
                    images,
                    sheet,
                    show_quotes,
                    child_cell_padding,
                    &child_ancestors,
                    &mut children,
                );
                out.push(Node::Element(Element {
                    tag,
                    attrs: map,
                    style,
                    children,
                }));
                if quote_boundary {
                    return true;
                }
            }
        }
    }
    false
}

// --- The `<style>` subset (E6.3/E6.4) --------------------------------------------------------

/// One parsed rule. Selectors are approximated: descendant combinators are ignored and only the
/// last compound is matched, which is the common case in mail.
struct Rule {
    compounds: Vec<Compound>,
    /// The rule's declarations, split by `!important`, which cascades after inline style.
    normal: String,
    important: String,
    specificity: u32,
}

/// Split a declaration block into its normal and `!important` halves.
fn split_important(declarations: &str) -> (String, String) {
    let mut normal = String::new();
    let mut important = String::new();
    for declaration in declarations.split(';') {
        let declaration = declaration.trim();
        if declaration.is_empty() {
            continue;
        }
        let target = if snail_ui::html::strip_important(declaration).is_some() {
            &mut important
        } else {
            &mut normal
        };
        target.push_str(declaration);
        target.push(';');
    }
    (normal, important)
}

#[derive(Clone)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

fn without_comments(css: &str) -> String {
    let mut cleaned = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        cleaned.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return cleaned,
        }
    }
    cleaned.push_str(rest);
    cleaned
}

fn parse_sheet(css: &str, viewport_width: f32, dark: bool) -> Vec<Rule> {
    let css = resolve_at_rules(css, viewport_width, dark);
    let cleaned = without_comments(&css);

    let mut rules = Vec::new();
    for block in cleaned.split('}') {
        let Some((selectors, declarations)) = block.split_once('{') else {
            continue;
        };
        let declarations = declarations.trim();
        if declarations.is_empty() {
            continue;
        }
        for selector in selectors.split(',') {
            let selector = selector.trim();
            let (selector, declarations) = match clearfix(selector, declarations) {
                Some(element) => (element, "overflow:hidden"),
                None => (selector, declarations),
            };
            if selector.is_empty()
                || selector
                    .chars()
                    .any(|character| matches!(character, '@' | ':' | '[' | '+' | '~'))
            {
                continue;
            }
            let compounds = selector
                .replace('>', " ")
                .split_whitespace()
                .map(|compound| {
                    let (tag, id, classes) = parse_compound_selector(compound);
                    Compound { tag, id, classes }
                })
                .filter(|compound| {
                    compound.tag.is_some() || compound.id.is_some() || !compound.classes.is_empty()
                })
                .collect::<Vec<_>>();
            if compounds.is_empty() {
                continue;
            }
            let specificity = compounds.iter().fold(0, |specificity, compound| {
                specificity
                    + (compound.id.is_some() as u32) * 100
                    + compound.classes.len() as u32 * 10
                    + compound.tag.is_some() as u32
            });
            let (normal, important) = split_important(declarations);
            rules.push(Rule {
                compounds,
                normal,
                important,
                specificity,
            });
        }
    }
    rules
}

/// `.row:after { content: ""; clear: both }`, the usual way to make a box cover the floats in it,
/// needs a generated element, which this renderer has none of. It means the same as `overflow` on
/// the box, whose selector this returns.
fn clearfix<'a>(selector: &'a str, declarations: &str) -> Option<&'a str> {
    let element = selector.strip_suffix("after")?.trim_end_matches(':');
    let clears = declarations.split(';').any(|declaration| {
        declaration
            .split_once(':')
            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("clear"))
    });
    (clears && element.len() + "after".len() < selector.len()).then_some(element)
}

/// Unwrap the `@media` blocks that apply at `viewport_width` and drop every other at-rule
/// (`@font-face`, `@import`, `@supports`, non-matching media).
fn resolve_at_rules(css: &str, viewport_width: f32, dark: bool) -> String {
    unwrap_media(css, viewport_width, dark, 0)
}

fn unwrap_media(css: &str, viewport_width: f32, dark: bool, depth: usize) -> String {
    /// Nobody nests media queries this deep except to exhaust the stack.
    const MAX_NESTING: usize = 8;
    if depth > MAX_NESTING {
        return String::new();
    }
    let bytes = css.as_bytes();
    let mut output = String::with_capacity(css.len());
    let mut index = 0;
    let mut copy_start = 0;
    while index < bytes.len() {
        if bytes[index] != b'@' {
            index += 1;
            continue;
        }
        output.push_str(&css[copy_start..index]);
        let mut cursor = index + 1;
        while cursor < bytes.len() && !matches!(bytes[cursor], b'{' | b';') {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            copy_start = bytes.len();
            index = bytes.len();
            continue;
        }
        if bytes[cursor] == b';' {
            index = cursor + 1;
            copy_start = index;
            continue;
        }
        let prelude = &css[index + 1..cursor];
        let body_start = cursor + 1;
        let mut depth = 1usize;
        cursor += 1;
        while cursor < bytes.len() && depth > 0 {
            match bytes[cursor] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            cursor += 1;
        }
        let body_end = if depth == 0 { cursor - 1 } else { cursor };
        if let Some(query) = prelude
            .trim()
            .strip_prefix("media")
            .filter(|_| prelude.trim().len() > "media".len())
        {
            if media_matches(query, viewport_width, dark) {
                output.push_str(&unwrap_media(
                    &css[body_start..body_end],
                    viewport_width,
                    dark,
                    depth + 1,
                ));
                output.push(' ');
            }
        }
        index = cursor;
        copy_start = index;
    }
    output.push_str(&css[copy_start..]);
    output
}

/// Whether a media query list applies to a screen `viewport_width` px wide, for a message shown on
/// a light or a dark page. Any part it does not understand fails the query, so an unknown feature
/// never switches layouts.
fn media_matches(query: &str, viewport_width: f32, dark: bool) -> bool {
    query.split(',').any(|single| {
        let single = single.trim().to_ascii_lowercase();
        let (negated, single) = match single.strip_prefix("not ") {
            Some(rest) => (true, rest.trim().to_string()),
            None => (
                false,
                single
                    .strip_prefix("only ")
                    .unwrap_or(&single)
                    .trim()
                    .to_string(),
            ),
        };
        let mut matched = true;
        for part in single.split(" and ") {
            let part = part.trim();
            let ok = match part {
                "" | "screen" | "all" => true,
                "print" | "speech" | "tv" | "handheld" => false,
                feature if feature.starts_with('(') && feature.ends_with(')') => {
                    feature_matches(&feature[1..feature.len() - 1], viewport_width, dark)
                }
                _ => false,
            };
            matched &= ok;
        }
        matched != negated
    })
}

fn feature_matches(feature: &str, viewport_width: f32, dark: bool) -> bool {
    let Some((name, value)) = feature.split_once(':') else {
        return false;
    };
    let (name, value) = (name.trim(), value.trim());
    let px = || -> Option<f32> {
        let number = value
            .strip_suffix("px")
            .map(|n| n.trim().parse::<f32>().ok())
            .unwrap_or_else(|| {
                value
                    .strip_suffix("em")
                    .and_then(|n| n.trim().parse::<f32>().ok())
                    .map(|em| em * 16.0)
            });
        number
    };
    match name {
        "min-width" | "min-device-width" => px().is_some_and(|min| viewport_width >= min),
        "max-width" | "max-device-width" => px().is_some_and(|max| viewport_width <= max),
        // Follows the page the message is on, which is not always the app's theme; see
        // `styled_page`.
        "prefers-color-scheme" => value == if dark { "dark" } else { "light" },
        _ => false,
    }
}

fn parse_compound_selector(compound: &str) -> (Option<String>, Option<String>, Vec<String>) {
    fn commit(
        mode: char,
        token: &mut String,
        tag: &mut Option<String>,
        id: &mut Option<String>,
        classes: &mut Vec<String>,
    ) {
        if token.is_empty() {
            return;
        }
        let value = std::mem::take(token);
        match mode {
            '.' => classes.push(value),
            '#' => *id = Some(value),
            _ if value != "*" => *tag = Some(value),
            _ => {}
        }
    }

    let compound = compound.split(':').next().unwrap_or(compound);
    let mut tag = None;
    let mut id = None;
    let mut classes = Vec::new();
    let mut token = String::new();
    let mut mode = 't';
    for character in compound.chars() {
        match character {
            '.' | '#' => {
                commit(mode, &mut token, &mut tag, &mut id, &mut classes);
                mode = character;
            }
            '[' => break,
            character if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') => {
                token.push(character)
            }
            _ => {}
        }
    }
    commit(mode, &mut token, &mut tag, &mut id, &mut classes);
    (tag, id, classes)
}

/// The rules that apply to an element, in cascade order.
fn matching_rules<'a>(
    tag: &str,
    attrs: &HashMap<String, String>,
    ancestors: &[(String, HashMap<String, String>)],
    sheet: &'a [Rule],
) -> Vec<&'a Rule> {
    fn matches(compound: &Compound, tag: &str, attrs: &HashMap<String, String>) -> bool {
        let id = attrs.get("id").map(String::as_str).unwrap_or("");
        let class_attr = attrs.get("class").map(String::as_str).unwrap_or("");
        let classes: Vec<&str> = class_attr.split_whitespace().collect();
        compound
            .tag
            .as_deref()
            .is_none_or(|expected| expected.eq_ignore_ascii_case(tag))
            && compound.id.as_deref().is_none_or(|expected| expected == id)
            && compound
                .classes
                .iter()
                .all(|class| classes.iter().any(|candidate| candidate == class))
    }

    let mut matching: Vec<&Rule> = sheet
        .iter()
        .filter(|rule| {
            let Some(current) = rule.compounds.last() else {
                return false;
            };
            if !matches(current, tag, attrs) {
                return false;
            }
            let mut ancestor_index = ancestors.len();
            for required in rule.compounds[..rule.compounds.len() - 1].iter().rev() {
                let Some(found) = ancestors[..ancestor_index]
                    .iter()
                    .rposition(|(tag, attrs)| matches(required, tag, attrs))
                else {
                    return false;
                };
                ancestor_index = found;
            }
            true
        })
        .collect();
    matching.sort_by_key(|rule| rule.specificity);
    matching
}

fn apply_sheet(
    style: &mut Style,
    tag: &str,
    attrs: &HashMap<String, String>,
    ancestors: &[(String, HashMap<String, String>)],
    sheet: &[Rule],
    important: bool,
) {
    for rule in matching_rules(tag, attrs, ancestors, sheet) {
        apply_inline_style(
            style,
            if important {
                &rule.important
            } else {
                &rule.normal
            },
        );
    }
}

/// An element as the sender styled it, including what this renderer does not support.
pub(crate) struct Declared<'a> {
    pub element: &'a snail_core::html::HtmlElement,
    /// Every property set on it by the stylesheet or its `style`, after the cascade.
    pub properties: HashMap<String, String>,
}

/// Visit every element that is not inside a `display: none` one, with its declarations.
pub(crate) fn visit_declared(
    document: &SanitizedDocument,
    width: f32,
    visit: &mut dyn FnMut(&Declared),
) {
    fn walk(
        nodes: &[CoreNode],
        ancestors: &mut Vec<(String, HashMap<String, String>)>,
        sheet: &[Rule],
        visit: &mut dyn FnMut(&Declared),
    ) {
        for node in nodes {
            let CoreNode::Element(element) = node else {
                continue;
            };
            let mut properties = HashMap::new();
            let mut add = |declarations: &str| {
                for declaration in declarations.split(';') {
                    if let Some((name, value)) = declaration.split_once(':') {
                        let value = snail_ui::html::strip_important(value).unwrap_or(value);
                        properties.insert(
                            name.trim().to_ascii_lowercase(),
                            value.trim().to_ascii_lowercase(),
                        );
                    }
                }
            };
            let rules = matching_rules(&element.tag, &element.attrs, ancestors, sheet);
            let (inline, inline_important) = element
                .attrs
                .get("style")
                .map(|inline| split_important(inline))
                .unwrap_or_default();
            rules.iter().for_each(|rule| add(&rule.normal));
            add(&inline);
            rules.iter().for_each(|rule| add(&rule.important));
            add(&inline_important);
            if properties
                .get("display")
                .is_some_and(|value| value == "none")
            {
                continue;
            }
            visit(&Declared {
                element,
                properties,
            });
            ancestors.push((element.tag.clone(), element.attrs.clone()));
            walk(&element.children, ancestors, sheet, visit);
            ancestors.pop();
        }
    }
    let sheet = parse_sheet(&document.stylesheet, width, false);
    walk(&document.roots, &mut Vec::new(), &sheet, visit);
}

/// The selectors and declarations of the rules [`parse_sheet`] passes over at `width` because of
/// their selector, with whether the element each one starts from is in the message.
pub(crate) fn skipped_rules(
    document: &SanitizedDocument,
    width: f32,
) -> Vec<(String, String, bool)> {
    fn present(nodes: &[CoreNode], sheet: &[Rule]) -> bool {
        fn walk(
            nodes: &[CoreNode],
            ancestors: &mut Vec<(String, HashMap<String, String>)>,
            sheet: &[Rule],
        ) -> bool {
            nodes.iter().any(|node| {
                let CoreNode::Element(element) = node else {
                    return false;
                };
                if !matching_rules(&element.tag, &element.attrs, ancestors, sheet).is_empty() {
                    return true;
                }
                ancestors.push((element.tag.clone(), element.attrs.clone()));
                let found = walk(&element.children, ancestors, sheet);
                ancestors.pop();
                found
            })
        }
        walk(nodes, &mut Vec::new(), sheet)
    }
    let css = without_comments(&resolve_at_rules(&document.stylesheet, width, false));
    let mut skipped = Vec::new();
    for block in css.split('}') {
        let Some((selectors, declarations)) = block.split_once('{') else {
            continue;
        };
        for selector in selectors.split(',').map(str::trim) {
            if !selector.contains([':', '[', '+', '~'])
                || selector.contains('@')
                || clearfix(selector, declarations).is_some()
            {
                continue;
            }
            // `td.card[width]:hover` starts from `td.card`.
            let plain = selector
                .replace(['+', '~', '>'], " ")
                .split_whitespace()
                .map(|compound| compound.split([':', '[']).next().unwrap_or_default())
                .filter(|compound| !compound.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let start = if plain.is_empty() {
                "*"
            } else {
                plain.as_str()
            };
            let probe = parse_sheet(&format!("{start} {{ color: red }}"), width, false);
            let found = start == "*" || present(&document.roots, &probe);
            skipped.push((selector.to_string(), declarations.trim().to_string(), found));
        }
    }
    skipped
}

/// How a message comes out: the letters it should show, and those the layout placed.
pub(crate) fn letters_laid_out(
    document: &SanitizedDocument,
    width: f32,
    measure: &dyn TextMeasure,
) -> Result<(usize, usize), layout::LayoutError> {
    let letters = |text: &str| text.chars().filter(|c| c.is_alphanumeric()).count();
    fn shown(nodes: &[Node], letters: &dyn Fn(&str) -> usize) -> usize {
        nodes
            .iter()
            .map(|node| match node {
                Node::Text(text) => letters(text),
                Node::Element(element)
                    if element.style.display == snail_ui::html::Display::None =>
                {
                    0
                }
                Node::Element(element) => shown(&element.children, letters),
            })
            .sum()
    }
    let page = Page::paper();
    let (nodes, _) = parse_to_dom_at(document, &Images::default(), true, width, page);
    let output =
        layout::layout_with_limits(&nodes, width, measure, layout::LayoutLimits::default())?;
    // List markers are drawn but not written.
    let placed = output.words().map(|(word, ..)| letters(word)).sum();
    Ok((shown(&nodes, &letters), placed))
}

struct GpuiMeasure<'a> {
    text_system: &'a WindowTextSystem,
}

fn gpui_font(font: &FontSpec) -> Font {
    Font {
        family: font
            .family
            .as_deref()
            .unwrap_or(DEFAULT_FONT_FAMILY)
            .to_string()
            .into(),
        weight: if font.bold {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        },
        style: if font.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Fragment, Images, Node, Page, TextMeasure, browser_file, link_needs_confirmation,
        media_matches, pad_edges, parse_to_dom, parse_to_dom_at, prepare_document,
        resolve_at_rules,
    };
    use serde_json::{Value, json};
    use snail_ui::html::FontSpec;
    use snail_ui::layout;

    struct FakeMeasure;
    impl TextMeasure for FakeMeasure {
        fn width(&self, text: &str, font: &FontSpec) -> f32 {
            text.chars().count() as f32 * font.size * 0.55
        }
    }

    fn words(nodes: &[Node]) -> Vec<String> {
        layout::layout(nodes, 640.0, &FakeMeasure)
            .words()
            .map(|(word, _, _, _)| word.to_string())
            .collect()
    }

    #[test]
    fn html_quote_folding_stops_at_the_first_boundary() {
        let document = prepare_document(
            "<p>New answer</p><blockquote><p>Old answer</p></blockquote><p>signature</p>",
        );
        assert_eq!(
            words(&parse_to_dom(&document, &Images::default(), false)),
            ["New", "answer"]
        );
        assert_eq!(
            words(&parse_to_dom(&document, &Images::default(), true)),
            ["New", "answer", "Old", "answer", "signature"]
        );
    }

    #[test]
    fn phishing_check_only_warns_for_disagreeing_visible_hosts() {
        assert!(!link_needs_confirmation(
            "https://example.com/account",
            "https://example.com/login"
        ));
        assert!(link_needs_confirmation(
            "https://example.com",
            "https://evil.test/login"
        ));
        assert!(!link_needs_confirmation(
            "Read the story",
            "https://example.com"
        ));
    }

    #[test]
    fn css_compound_selectors_keep_class_id_and_tag_roles() {
        assert_eq!(
            super::parse_compound_selector(".cta"),
            (None, None, vec!["cta".into()])
        );
        assert_eq!(
            super::parse_compound_selector("td.card#primary:hover"),
            (
                Some("td".into()),
                Some("primary".into()),
                vec!["card".into()]
            )
        );
    }

    #[test]
    fn descendant_rules_do_not_leak_and_media_queries_are_dropped() {
        let document = prepare_document(
            r#"<head><style>
                .hidden table { display:none }
                @media (max-width: 600px) { .mobile { display:none } }
            </style></head>
            <table><tr><td>shown</td></tr></table>
            <div class="hidden"><table><tr><td>hidden</td></tr></table></div>
            <p class="mobile">desktop</p>"#,
        );
        assert_eq!(
            words(&parse_to_dom(&document, &Images::default(), true)),
            ["shown", "desktop"]
        );
    }

    #[test]
    fn media_queries_follow_the_width_mail_is_laid_out_at() {
        assert!(media_matches(
            " screen and (min-width: 600px)",
            640.0,
            false
        ));
        assert!(!media_matches(
            " screen and (min-width: 600px)",
            480.0,
            false
        ));
        assert!(media_matches(" (max-width:600px)", 480.0, false));
        assert!(!media_matches(
            " only screen and (max-width: 600px)",
            640.0,
            false
        ));
        assert!(!media_matches(" print", 640.0, false));
        assert!(!media_matches(
            " (prefers-color-scheme: dark)",
            640.0,
            false
        ));
        assert!(media_matches(
            " print, screen and (min-width: 30em)",
            640.0,
            false
        ));
        assert!(!media_matches(
            " screen and (-webkit-min-device-pixel-ratio: 2)",
            640.0,
            false
        ));
        assert!(media_matches(" not print", 640.0, false));
    }

    // Regression (Slickdeals): a mobile-first card's desktop layout is `@media (min-width)` rules
    // marked `!important`, which must beat the inline mobile widths, as they do in Apple Mail.
    #[test]
    fn important_media_rules_override_inline_style_at_desktop_width() {
        let document = prepare_document(
            r#"<head><style>
                @media screen and (min-width: 600px) { .dtop-w-580 { width: 580px !important; } }
                .plain { width: 100px; }
            </style></head>
            <table class="dtop-w-580" style="width:290px"><tr><td>card</td></tr></table>
            <table class="plain" style="width:200px"><tr><td>inline wins</td></tr></table>"#,
        );
        fn tables(nodes: &[Node], out: &mut Vec<Option<f32>>) {
            for node in nodes {
                if let Node::Element(element) = node {
                    if element.tag == "table" {
                        out.push(element.style.width);
                    }
                    tables(&element.children, out);
                }
            }
        }
        let widths_at = |width: f32| {
            let mut out = Vec::new();
            tables(
                &parse_to_dom_at(&document, &Images::default(), true, width, Page::paper()).0,
                &mut out,
            );
            out.into_iter().flatten().collect::<Vec<_>>()
        };
        assert_eq!(widths_at(640.0), vec![580.0, 200.0]);
        assert_eq!(widths_at(400.0), vec![290.0, 200.0]);
    }

    fn styled_for_dark(html: &str) -> (Vec<Node>, Page) {
        super::styled_page(
            &prepare_document(html),
            &Images::default(),
            true,
            640.0,
            Some(&snail_ui::theme::DARK_THEME),
        )
    }

    fn color_of(nodes: &[Node], word: &str) -> [u8; 4] {
        layout::layout(nodes, 640.0, &FakeMeasure)
            .fragments
            .into_iter()
            .find_map(|fragment| match fragment {
                Fragment::Word { text, color, .. } if text == word => Some(color),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn a_senders_dark_colours_are_used_in_a_dark_theme() {
        let (nodes, page) = styled_for_dark(
            r#"<head><style>@media (prefers-color-scheme: dark) {
                body { background: #101010 !important; color: #eeeeee !important }
                .card { background-color: #202020 !important }
            }</style></head><body style="background:#ffffff;color:#111111">
            <div class="card" style="background-color:#fafafa"><p>words</p></div></body>"#,
        );
        assert!(page.dark);
        assert_eq!(page.ground, [0x10, 0x10, 0x10, 0xff]);
        assert_eq!(color_of(&nodes, "words"), [0xee, 0xee, 0xee, 0xff]);
    }

    #[test]
    fn a_declared_dark_page_brings_its_own_text_and_link_colours() {
        let theme = &snail_ui::theme::DARK_THEME.colors;
        let (nodes, page) = styled_for_dark(
            r#"<head><meta name="color-scheme" content="light dark"></head>
            <p>words <a href="https://example.com">link</a></p>"#,
        );
        assert_eq!(page.ground, theme.canvas);
        assert_eq!(color_of(&nodes, "words"), theme.ink);
        assert_eq!(color_of(&nodes, "link"), theme.accent_text);
    }

    #[test]
    fn mail_without_dark_colours_or_with_unreadable_ones_stays_on_paper() {
        assert_eq!(styled_for_dark("<p>words</p>").1, Page::paper());
        // The rule that would lighten the text uses a selector this renderer does not have.
        let (nodes, page) = styled_for_dark(
            r#"<head><style>@media (prefers-color-scheme: dark) {
                .card { background: #000000 !important }
                .card p:not(.x) { color: #ffffff !important }
            }</style></head><div class="card"><p style="color:#222222">words</p></div>"#,
        );
        assert_eq!(page, Page::paper());
        assert_eq!(color_of(&nodes, "words"), [0x22, 0x22, 0x22, 0xff]);
        // Preview text hidden in the page's own colour does not count against a dark design.
        let (_, page) = styled_for_dark(
            r#"<head><meta name="color-scheme" content="light dark"></head>
            <body><div style="background:#ffffff;color:#ffffff">hidden</div><p>words</p></body>"#,
        );
        assert!(page.dark);
    }

    /// The deepest mail the sanitizer lets through, in the most stack-hungry shape, has to fit on
    /// the smallest main thread there is: 1 MB, on Windows.
    #[test]
    fn the_deepest_mail_fits_on_the_stack() {
        let work = || {
            for unit in [
                "<table><tr><td>",
                "<div style='float:left'>",
                "<div style='display:inline-block;padding:1px'><p>",
                "<ul><li>",
                "<span dir='rtl'>",
            ] {
                let html = format!("{}deep", unit.repeat(2_000));
                let document = prepare_document(&html);
                let nodes = parse_to_dom(&document, &Images::default(), true);
                // Out of time is a fine answer; out of stack is not.
                let _ = layout::layout_with_limits(
                    &nodes,
                    640.0,
                    &FakeMeasure,
                    layout::LayoutLimits::default(),
                );
            }
            let media = "@media screen {".repeat(20_000);
            assert_eq!(resolve_at_rules(&media, 640.0, false).trim(), "");
        };
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(work)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn a_clearfix_rule_makes_its_box_cover_its_floats() {
        let document = prepare_document(
            r#"<style>.row::after { content: ""; display: table; clear: both }
                .col { float: left; width: 200px }</style>
            <div class="row"><div class="col">one</div><div class="col">two</div></div>
            <p>after</p>"#,
        );
        let nodes = parse_to_dom(&document, &Images::default(), true);
        let output = layout::layout(&nodes, 640.0, &FakeMeasure);
        let at = |word: &str| {
            let (_, x, y, _) = output.words().find(|(text, ..)| *text == word).unwrap();
            (x, y)
        };
        assert_eq!(at("one"), (0.0, 0.0));
        assert_eq!(at("two"), (200.0, 0.0));
        assert_eq!(at("after").0, 0.0);
        assert!(at("after").1 > 0.0);
    }

    #[test]
    fn an_automatic_direction_comes_from_the_text() {
        let place = |html: &str| {
            let nodes = parse_to_dom(&prepare_document(html), &Images::default(), true);
            layout::layout(&nodes, 640.0, &FakeMeasure)
                .words()
                .next()
                .map(|(_, x, _, _)| x)
                .unwrap()
        };
        assert_eq!(place("<p dir='auto'>hello</p>"), 0.0);
        assert!(place("<p dir='auto'><b>שלום</b></p>") > 500.0);
        assert!(place("<html dir='rtl'><body><p>hello</p></body></html>") > 500.0);
    }

    #[test]
    fn nested_and_unknown_at_rules_are_resolved_or_dropped() {
        let css = "@font-face { font-family: x; src: url(y) } \
                   @media screen { @media (min-width: 100px) { .a { color: red } } } \
                   @supports (display: grid) { .b { color: blue } } .c { color: green }";
        let resolved = resolve_at_rules(css, 640.0, false);
        assert!(resolved.contains(".a { color: red }"), "{resolved}");
        assert!(
            !resolved.contains(".b") && !resolved.contains("font-face"),
            "{resolved}"
        );
        assert!(resolved.contains(".c { color: green }"));
    }

    #[test]
    fn browser_escape_hatch_writes_only_sanitized_inert_html() {
        let document = prepare_document(
            r#"<script>alert(1)</script><img src="https://tracker.test/p.gif"><p>safe</p>"#,
        );
        let path = browser_file(&document).unwrap();
        let output = std::fs::read_to_string(&path).unwrap();
        assert!(!output.contains("<script"));
        assert!(!output.contains("https://tracker.test"));
        assert!(output.contains("snail-remote:"));
        assert!(output.contains("safe"));
        let _ = std::fs::remove_file(path);
    }

    fn fingerprint(layout: &layout::Layout) -> String {
        let mut hash = 0xcbf29ce484222325u64;
        let mut feed = |value: &str| {
            for byte in value.as_bytes() {
                hash ^= *byte as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
        };
        for fragment in &layout.fragments {
            let value = match fragment {
                Fragment::Rect {
                    rect,
                    color,
                    radius,
                } => format!(
                    "r:{:.1}:{:.1}:{:.1}:{:.1}:{color:?}:{radius:.1}",
                    rect.x, rect.y, rect.w, rect.h
                ),
                Fragment::Border {
                    rect, color, width, ..
                } => format!(
                    "b:{:.1}:{:.1}:{:.1}:{:.1}:{color:?}:{width:.1}",
                    rect.x, rect.y, rect.w, rect.h
                ),
                Fragment::Word {
                    x,
                    y,
                    text,
                    font,
                    color,
                    underline,
                    href,
                    ..
                } => format!(
                    "w:{x:.1}:{y:.1}:{text}:{:?}:{:.1}:{}:{}:{:?}:{underline}:{href:?}",
                    font.family, font.size, font.bold, font.italic, color
                ),
                Fragment::Image { rect, src, .. } => format!(
                    "i:{:.1}:{:.1}:{:.1}:{:.1}:{src}",
                    rect.x, rect.y, rect.w, rect.h
                ),
            };
            feed(&value);
        }
        format!("{hash:016x}")
    }

    fn snapshot(nodes: &[Node], node_count: usize) -> Value {
        let output = layout::layout_with_limits(
            nodes,
            640.0,
            &FakeMeasure,
            layout::LayoutLimits {
                max_nodes: 100_000,
                max_duration: std::time::Duration::from_secs(2),
            },
        )
        .expect("corpus item must stay inside the renderer budget");
        json!({
            "nodes": node_count,
            "fragments": output.fragments.len(),
            "height_tenths": (output.height * 10.0).round() as i64,
            "fingerprint": fingerprint(&output),
        })
    }

    // Regression (Samsung): 1px grey lines along image edges, from GPUI's unpadded atlas.
    #[test]
    fn image_textures_are_padded_with_their_own_edges() {
        // A 2x1 image: red then blue.
        let pixels = [255, 0, 0, 255, 0, 0, 255, 255];
        let padded = pad_edges(2, 1, &pixels);
        let pixel = |x: usize, y: usize| &padded[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4];
        assert_eq!(padded.len(), 4 * 3 * 4);
        for y in 0..3 {
            assert_eq!(pixel(0, y), &pixels[0..4], "left pad copies the left edge");
            assert_eq!(pixel(1, y), &pixels[0..4]);
            assert_eq!(pixel(2, y), &pixels[4..8]);
            assert_eq!(
                pixel(3, y),
                &pixels[4..8],
                "right pad copies the right edge"
            );
        }
    }

    #[test]
    fn e0_3_corpus_box_trees_match_the_checked_in_snapshot() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut actual = serde_json::Map::new();

        // The corpus is the owner's real mail and is deliberately **not** in the repo, so it is
        // present on the owner's machine and absent in CI. When it is absent we still verify every
        // fixture that ships — the checked-in regressions below — against the same snapshot.
        let corpus = root.join("spikes/corpus");
        let corpus_present = corpus.is_dir();
        if corpus_present {
            let mut paths = std::fs::read_dir(&corpus)
                .expect("corpus directory")
                .map(|entry| entry.expect("corpus entry").path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "eml"))
                .collect::<Vec<_>>();
            paths.sort();
            for path in paths {
                let raw = std::fs::read(&path).unwrap();
                let parsed = snail_core::mime::parse_raw(&raw).unwrap();
                let value = match parsed.body {
                    snail_core::mime::Body::Html(html) => {
                        let document = prepare_document(&html);
                        let nodes = parse_to_dom(&document, &Images::default(), true);
                        let value = snapshot(&nodes, document.node_count);
                        assert_ne!(
                            value["fragments"],
                            0,
                            "{} rendered empty; stylesheet:\n{}",
                            path.display(),
                            document.stylesheet
                        );
                        value
                    }
                    snail_core::mime::Body::Text(text) => {
                        let nodes = vec![Node::Text(text)];
                        snapshot(&nodes, 1)
                    }
                    snail_core::mime::Body::None => panic!("{} has no body", path.display()),
                };
                actual.insert(
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    value,
                );
            }
        }

        let regressions = root.join("crates/snail/tests/fixtures/e6-regressions");
        let mut paths = std::fs::read_dir(regressions)
            .expect("e6-regressions directory (checked in)")
            .map(|entry| entry.expect("regression entry").path())
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let document = prepare_document(&std::fs::read_to_string(&path).unwrap());
            let nodes = parse_to_dom(&document, &Images::default(), true);
            actual.insert(
                path.file_name().unwrap().to_string_lossy().into_owned(),
                snapshot(&nodes, document.node_count),
            );
        }

        let expected: Value =
            serde_json::from_str(include_str!("../tests/fixtures/e6-corpus-snapshot.json"))
                .unwrap();
        let expected = expected.as_object().expect("snapshot is an object");

        if !corpus_present {
            // Compare the subset both sides have. The corpus entries cannot be reproduced here,
            // but every shipped fixture must still match its recorded box tree.
            assert!(!actual.is_empty(), "no shipped fixtures to verify");
            for (name, expected_value) in expected {
                if let Some(actual_value) = actual.get(name) {
                    assert_eq!(
                        actual_value, expected_value,
                        "snapshot mismatch for {name}: update e6-corpus-snapshot.json only after \
                         reviewing the box-tree diff"
                    );
                }
            }
            for name in actual.keys() {
                assert!(
                    expected.contains_key(name),
                    "{name} is not in e6-corpus-snapshot.json"
                );
            }
            return;
        }

        let actual = Value::Object(actual);
        assert_eq!(
            actual,
            Value::Object(expected.clone()),
            "update e6-corpus-snapshot.json only after reviewing this box-tree diff:\n{}",
            serde_json::to_string_pretty(&actual).unwrap()
        );
    }
    // Regression (Washington Post): `font: 300 18px/130% …` read the weight as a 300px size,
    // and the byline's `font-size: 16px !important` — rewritten `! important` by the sanitizer —
    // was dropped, so "By Jamie Ross" filled the pane.
    #[test]
    fn washington_post_byline_keeps_its_important_size() {
        let html = include_str!("../tests/fixtures/e6-regressions/washington-post-byline.html");
        let document = prepare_document(html);
        let nodes = parse_to_dom(&document, &Images::default(), true);
        let out = layout::layout(&nodes, 640.0, &FakeMeasure);
        let size = |wanted: &str| {
            out.words()
                .find(|(word, ..)| *word == wanted)
                .map(|(.., size)| size)
                .unwrap_or_else(|| panic!("no {wanted:?}"))
        };
        assert_eq!(size("By"), 16.0);
        assert_eq!(size("Jamie"), 16.0);
        assert_eq!(size("light"), 18.0);
        assert!(out.words().all(|(.., size)| size <= 18.0));
    }

    // Regression (Klaviyo / lululemon): every section is `display:table` straight around
    // `display:table-cell` with no row, so the email drew only its footer; a `height: 100%`
    // spacer opened a 280px gap under each product; and an `@import` counted as a failed image.
    #[test]
    fn klaviyo_sections_render_with_their_images() {
        let html = include_str!("../tests/fixtures/e6-regressions/klaviyo-product-grid.html");
        let document = prepare_document(html);
        assert_eq!(
            document.remote_resources.len(),
            3,
            "three images, no stylesheet"
        );
        let nodes = parse_to_dom(&document, &Images::default(), true);
        let out = layout::layout(&nodes, 640.0, &FakeMeasure);
        let images: Vec<layout::Rect> = out
            .fragments
            .iter()
            .filter_map(|fragment| match fragment {
                Fragment::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 3);
        let product = images[1];
        assert_eq!(images[2].y, product.y, "the two products sit side by side");
        let (_, _, shop_y, _) = out
            .words()
            .find(|(word, ..)| *word == "shop")
            .expect("the product button");
        let gap = shop_y - (product.y + product.h);
        assert!((0.0..60.0).contains(&gap), "button {gap}px below its image");
    }

    // Regression (LinkedIn job alert, against Apple Mail): `<table align="center">` centred all of
    // its text, `<strong>` broke the heading onto two lines, and the badge — an inline-block cell
    // around a table — drew an empty 8px bar with a squashed icon.
    #[test]
    fn linkedin_job_alert_is_left_aligned_with_whole_badges() {
        let html = include_str!("../tests/fixtures/e6-regressions/linkedin-job-alert.html");
        let document = prepare_document(html);
        let nodes = parse_to_dom(&document, &Images::default(), true);
        let out = layout::layout(&nodes, 640.0, &FakeMeasure);
        let word = |wanted: &str| {
            out.words()
                .find(|(text, ..)| *text == wanted)
                .map(|(_, x, y, _)| (x, y))
                .unwrap_or_else(|| panic!("no {wanted:?}"))
        };
        let (your_x, your_y) = word("Your");
        let (_, devops_y) = word("devops");
        assert_eq!(devops_y, your_y, "the <strong> stays on the heading's line");
        // The 512px table is centred in 640px; its text starts at its 24px padding, not centred.
        assert_eq!(your_x, 64.0 + 24.0);
        let (software_x, _) = word("Software");
        assert_eq!(software_x, 64.0 + 24.0 + 48.0 + 8.0);

        let (alumni_x, alumni_y) = word("alumni");
        // Remote URLs are tokens by now; the badge icon is the document's last image.
        let icon = out
            .fragments
            .iter()
            .filter_map(|fragment| match fragment {
                Fragment::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .last()
            .expect("badge icon");
        assert_eq!((icon.w, icon.h), (16.0, 16.0));
        let pill = out
            .fragments
            .iter()
            .find_map(|fragment| match fragment {
                Fragment::Rect { rect, color, .. } if *color == [0xf5, 0xf7, 0xf9, 0xff] => {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("badge background");
        assert!(pill.h >= 16.0 + 8.0, "the pill holds its icon: {pill:?}");
        assert!(alumni_y >= pill.y && alumni_y < pill.y + pill.h);
        assert!(alumni_x < pill.x + pill.w);
    }

    // Regression (Spotify, against Apple Mail): no footer band, no rules, a 15px button, missing
    // `|` separators, "contact us ." and the body's font lost with `<body>`.
    #[test]
    fn spotify_footer_button_and_spacing_match_apple_mail() {
        let html = include_str!("../tests/fixtures/e6-regressions/spotify.html");
        let document = prepare_document(html);
        let nodes = parse_to_dom(&document, &Images::default(), true);
        let out = layout::layout(&nodes, 640.0, &FakeMeasure);
        let rect = |wanted: [u8; 4]| {
            out.fragments.iter().find_map(|fragment| match fragment {
                Fragment::Rect { rect, color, .. } if *color == wanted => Some(*rect),
                _ => None,
            })
        };
        assert!(rect([0xf7, 0xf7, 0xf7, 0xff]).is_some(), "footer band");
        assert_eq!(rect([0xd1, 0xd5, 0xd9, 0xff]).map(|rule| rule.h), Some(1.0));
        let button = rect([0x1d, 0xb9, 0x54, 0xff]).expect("button");
        assert_eq!((button.w, button.h), (240.0, 48.0));
        assert!(rect([0xc3, 0xc3, 0xc3, 0xff]).is_some(), "separator");

        let word = |wanted: &str| {
            out.fragments.iter().find_map(|fragment| match fragment {
                Fragment::Word {
                    x,
                    y,
                    text,
                    font,
                    space_after,
                    ..
                } if text == wanted => Some((*x, *y, font.clone(), *space_after)),
                _ => None,
            })
        };
        let (us_x, us_y, us_font, us_space) = word("us").expect("us");
        let (dot_x, dot_y, _, _) = word(".").expect(".");
        assert!(!us_space);
        assert_eq!(dot_y, us_y);
        assert!((dot_x - (us_x + FakeMeasure.width("us", &us_font))).abs() < 0.01);
        let (_, label_y, label_font, _) = word("CONFIRM").expect("label");
        let label_middle = label_y + layout::line_height(&label_font) / 2.0;
        assert!(
            (label_middle - (button.y + 24.0)).abs() < 0.5,
            "label centred"
        );
        let (_, _, body_font, _) = word("If").expect("body text");
        assert!(
            body_font
                .family
                .as_deref()
                .is_some_and(|family| family.starts_with("BrandUI")),
            "the body's font stack reaches its text: {body_font:?}"
        );
    }
}

impl TextMeasure for GpuiMeasure<'_> {
    /// Where GPUI would draw the underline: the glyphs are centred in the line box, and GPUI puts
    /// the rule 0.618 of the descent below the baseline.
    fn underline_offset(&self, font: &FontSpec, line_height: f32) -> f32 {
        let id = self.text_system.resolve_font(&gpui_font(font));
        let size = gpui_kit::px(font.size);
        let descent: f32 = self.text_system.descent(id, size).into();
        let baseline: f32 = self
            .text_system
            .baseline_offset(id, size, gpui_kit::px(line_height))
            .into();
        baseline + descent.abs() * 0.618
    }

    fn width(&self, text: &str, font: &FontSpec) -> f32 {
        let gpu_font = gpui_font(font);
        let run = TextRun {
            len: text.len(),
            font: gpu_font,
            color: rgb(0x000000).into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = self.text_system.shape_line(
            text.to_string().into(),
            gpui_kit::px(font.size),
            &[run],
            None,
        );
        line.width().into()
    }
}
