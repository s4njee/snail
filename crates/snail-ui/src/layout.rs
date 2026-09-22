//! A minimal block/inline/table layout for the E0.3/E6 prototype: it turns the resolved DOM into a
//! flat display list of positioned fragments, using a `TextMeasure` for word advance widths.
//!
//! This is the seed of plan.md E6.5 (and a first cut at 6.6). It is deliberately small: block
//! stacking, greedy inline wrapping with alignment, and table columns with padding and borders.
//! Geometry is unit-tested against a fake metrics implementation, which is the whole reason layout
//! lives here rather than in the GPUI crate.

use std::time::{Duration, Instant};

use crate::html::{
    Align, Color, Display, Element, FontSpec, ListStyle, Node, Style, VerticalAlign, primary_family,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Fragment {
    /// A filled rectangle (background).
    Rect {
        rect: Rect,
        color: Color,
        radius: f32,
    },
    /// A stroked rectangle border, rounded by `radius`.
    Border {
        rect: Rect,
        color: Color,
        width: f32,
        radius: f32,
    },
    /// A single laid-out word, positioned by its top-left corner.
    Word {
        x: f32,
        y: f32,
        text: String,
        font: FontSpec,
        color: Color,
        underline: bool,
        strike: bool,
        href: Option<String>,
        /// Collapsible white space followed this word in the source. It is painted as a trailing
        /// space so a selection copies `contact us.` and `contact us .` differently, as written.
        space_after: bool,
    },
    /// A reserved image box, and the link it opens when it sits inside `<a href>`.
    Image {
        rect: Rect,
        src: String,
        href: Option<String>,
        /// A CSS `background-image` rather than an `<img>`. One that cannot be shown draws
        /// nothing — the box keeps its background colour — where a missing `<img>` gets a
        /// placeholder.
        background: bool,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub width: f32,
    pub height: f32,
    pub fragments: Vec<Fragment>,
}

impl Layout {
    pub fn words(&self) -> impl Iterator<Item = (&str, f32, f32, f32)> {
        self.fragments.iter().filter_map(|fragment| match fragment {
            Fragment::Word {
                x, y, text, font, ..
            } => Some((text.as_str(), *x, *y, font.size)),
            _ => None,
        })
    }
}

/// Measures the natural advance width of a string in a font, with no wrapping.
pub trait TextMeasure {
    fn width(&self, text: &str, font: &FontSpec) -> f32;

    /// How far below the top of a `line_height`-tall line box an underline is drawn. Layout
    /// draws underlines itself, as one rule per run of underlined words, so the rule crosses the
    /// spaces inside a link and stops at its last glyph. This default approximates a Latin face;
    /// the app asks the real font.
    fn underline_offset(&self, font: &FontSpec, line_height: f32) -> f32 {
        line_height / 2.0 + font.size * 0.4
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LayoutLimits {
    pub max_nodes: usize,
    pub max_duration: Duration,
}

impl Default for LayoutLimits {
    fn default() -> Self {
        Self {
            max_nodes: 50_000,
            max_duration: Duration::from_millis(40),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    NodeBudget { nodes: usize, limit: usize },
    TimeBudget,
}

/// The width a document is laid out at before the reading pane has been measured — only the
/// first frame of the first HTML message after launch; every later layout uses the pane's real
/// width.
pub const DEFAULT_DOCUMENT_WIDTH: f32 = 640.0;

/// The narrowest width a document is laid out at. 320px is the narrowest layout responsive email
/// templates target; below it, table layouts degenerate into one word per line, which is worse
/// than letting a narrow pane clip the right edge.
pub const MIN_DOCUMENT_WIDTH: f32 = 320.0;

/// The width to lay a document out at, given the reading pane's measured content width (its
/// width inside its padding). Floored to whole pixels: at fractional scale factors the measured
/// width can differ by a fraction of a pixel between frames, and the document must never be a
/// fraction wider than the box it sits in.
pub fn document_width(content_width: f32) -> f32 {
    if content_width.is_finite() {
        content_width.floor().max(MIN_DOCUMENT_WIDTH)
    } else {
        DEFAULT_DOCUMENT_WIDTH
    }
}

/// Whether a document laid out at `laid_out` needs laying out again for `target`. Both come from
/// [`document_width`], so any real change is at least a whole pixel.
pub fn width_changed(laid_out: f32, target: f32) -> bool {
    (laid_out - target).abs() >= 0.5
}

/// A line's height: the specified `line-height`, else the font's `normal` line height.
pub fn line_height(font: &FontSpec) -> f32 {
    font.line_height
        .unwrap_or_else(|| font.size * normal_line_factor(font.family.as_deref()))
}

/// CSS `line-height: normal` as a multiple of the font size, for the families email uses.
///
/// Measured from the installed fonts with WebKit's macOS rule (`FontCocoa`): ascent + descent +
/// line gap, with Times, Helvetica and Courier given 15% extra ascent to match their Microsoft
/// metrics. The rule reproduces the published browser values (Arial 1.149, Georgia 1.136,
/// Verdana 1.215). Unlisted families use 1.2, the usual approximation. This replaces a flat
/// 1.45, which made every unstyled line 25–30% looser than Apple Mail.
pub fn normal_line_factor(family: Option<&str>) -> f32 {
    match primary_family(family).to_ascii_lowercase().as_str() {
        "helvetica" | "arial" | "times" | "times new roman" | "courier" => 1.15,
        "georgia" => 1.136,
        "verdana" => 1.215,
        "tahoma" => 1.207,
        "trebuchet ms" => 1.161,
        "courier new" => 1.133,
        "menlo" => 1.164,
        "helvetica neue" => 1.193,
        ".applesystemuifont" | "lucida grande" => 1.178,
        "palatino" => 1.1,
        "gill sans" => 1.148,
        "futura" => 1.328,
        "avenir" => 1.366,
        _ => 1.2,
    }
}

#[derive(Clone, Debug)]
enum Token {
    Word {
        text: String,
        font: FontSpec,
        color: Color,
        underline: bool,
        strike: bool,
        href: Option<String>,
        vertical_align: VerticalAlign,
    },
    Image {
        src: String,
        width: f32,
        height: f32,
        vertical_align: VerticalAlign,
        href: Option<String>,
    },
    /// Collapsible white space, in the font it was written in: the only place a line of words
    /// may break, and one space wide unless it starts a line. Text runs with none between them
    /// are glued (`<a>contact us</a>.`).
    Space(FontSpec),
    /// The edges of an inline element that draws something or takes room: a background, a
    /// border, or horizontal padding or margin (a footer's `|` separators are empty spans).
    BoxStart(Box<InlineBox>),
    BoxEnd,
    Break,
}

#[derive(Clone, Debug)]
struct InlineBox {
    style: Style,
    font: FontSpec,
}

impl InlineBox {
    /// Room taken before the first child: margin, border and padding on the left.
    fn leading(&self) -> (f32, f32) {
        let border = border_widths(&self.style)[3];
        (
            self.style.margin_left,
            border + self.style.padding_left,
        )
    }

    /// Room taken after the last child: padding and border, then margin, on the right.
    fn trailing(&self) -> (f32, f32) {
        let border = border_widths(&self.style)[1];
        (
            self.style.padding_right + border,
            self.style.margin_right,
        )
    }
}

#[derive(Clone, Debug)]
enum LineItem {
    Word {
        x: f32,
        width: f32,
        space_after: bool,
        text: String,
        font: FontSpec,
        color: Color,
        underline: bool,
        strike: bool,
        href: Option<String>,
        vertical_align: VerticalAlign,
    },
    Image {
        x: f32,
        src: String,
        width: f32,
        height: f32,
        vertical_align: VerticalAlign,
        href: Option<String>,
    },
    /// Where inline box `id`'s border edge starts (after its left margin) on this line.
    BoxStart { x: f32, id: usize },
    /// Where its border edge ends (before its right margin).
    BoxEnd { x: f32, id: usize },
}

impl LineItem {
    fn shift(&mut self, dx: f32) {
        match self {
            LineItem::Word { x, .. }
            | LineItem::Image { x, .. }
            | LineItem::BoxStart { x, .. }
            | LineItem::BoxEnd { x, .. } => *x += dx,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Line {
    items: Vec<LineItem>,
    width: f32,
}

/// Lay a list of top-level nodes into a display list of the given width.
pub fn layout(roots: &[Node], width: f32, measure: &dyn TextMeasure) -> Layout {
    let mut fragments = Vec::new();
    let base = Style::default();
    let height = layout_children(roots, 0.0, 0.0, width, &base, &mut fragments, measure);
    Layout {
        width,
        height,
        fragments,
    }
}

pub fn layout_with_limits(
    roots: &[Node],
    width: f32,
    measure: &dyn TextMeasure,
    limits: LayoutLimits,
) -> Result<Layout, LayoutError> {
    fn count(nodes: &[Node]) -> usize {
        nodes
            .iter()
            .map(|node| match node {
                Node::Text(_) => 1,
                Node::Element(element) => 1 + count(&element.children),
            })
            .sum()
    }
    let nodes = count(roots);
    if nodes > limits.max_nodes {
        return Err(LayoutError::NodeBudget {
            nodes,
            limit: limits.max_nodes,
        });
    }
    let started = Instant::now();
    let result = layout(roots, width, measure);
    if started.elapsed() > limits.max_duration {
        Err(LayoutError::TimeBudget)
    } else {
        Ok(result)
    }
}

fn layout_children(
    nodes: &[Node],
    x: f32,
    y: f32,
    width: f32,
    parent: &Style,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    let mut cursor = y;
    let mut tokens: Vec<Token> = Vec::new();
    let mut list_index = 0usize;

    let mut index = 0;
    while index < nodes.len() {
        let node = &nodes[index];
        index += 1;
        // A run of side-by-side boxes: `<table align="left">` columns, or `inline-block`
        // columns with a set width. Laid out in rows, wrapping when the next one does not fit.
        if let Node::Element(element) = node
            && sits_side_by_side(element, width)
        {
            let mut run = vec![element];
            while let Some(next) = nodes.get(index) {
                match next {
                    Node::Text(text) if text.trim().is_empty() => index += 1,
                    Node::Element(next) if next.style.display == Display::None => index += 1,
                    Node::Element(next) if sits_side_by_side(next, width) => {
                        run.push(next);
                        index += 1;
                    }
                    // A table right after a float takes the space beside it, as a block that
                    // starts a new formatting context does in CSS. It ends the run.
                    Node::Element(next)
                        if next.style.display == Display::Table
                            && is_floated(run[run.len() - 1]) =>
                    {
                        run.push(next);
                        index += 1;
                        break;
                    }
                    _ => break,
                }
            }
            cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
            cursor += layout_side_by_side(&run, x, cursor, width, parent, out, measure);
            continue;
        }
        match node {
            Node::Text(text) => push_words(text, parent, None, &mut tokens),
            Node::Element(element) => {
                if element.style.display == Display::None {
                    continue;
                }
                // An `<a href>` laid out as a block (the usual `<a><img style="display:block"></a>`
                // of email) links everything drawn inside it that has no link of its own.
                let link = (element.tag == "a")
                    .then(|| element.attrs.get("href"))
                    .flatten();
                if element.tag == "img" {
                    cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
                    cursor += layout_standalone_image(element, x, cursor, width, out);
                    continue;
                }
                if element.tag == "li" {
                    cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
                    list_index += 1;
                    cursor += layout_list_item(element, list_index, x, cursor, width, out, measure);
                    continue;
                }
                if element.style.display == Display::InlineBlock && has_box_decoration(element) {
                    cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
                    let start = out.len();
                    cursor += layout_inline_box(element, x, cursor, width, out, measure);
                    link_fragments(&mut out[start..], link);
                    continue;
                }
                match element.style.display {
                    Display::Inline if element.tag == "br" => tokens.push(Token::Break),
                    Display::Inline | Display::InlineBlock if has_block_content(element) => {
                        cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
                        let start = out.len();
                        cursor += layout_children(
                            &element.children,
                            x,
                            cursor,
                            width,
                            &element.style,
                            out,
                            measure,
                        );
                        link_fragments(&mut out[start..], link);
                    }
                    Display::Inline | Display::InlineBlock => {
                        collect_inline(std::slice::from_ref(node), parent, None, width, &mut tokens)
                    }
                    Display::Table => {
                        cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
                        let start = out.len();
                        cursor += layout_table(element, x, cursor, width, out, measure);
                        link_fragments(&mut out[start..], link);
                    }
                    _ => {
                        cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
                        let start = out.len();
                        cursor += layout_block(element, x, cursor, width, out, measure);
                        link_fragments(&mut out[start..], link);
                    }
                }
            }
        }
    }
    cursor += flush(&mut tokens, x, cursor, width, parent, out, measure);
    cursor - y
}

/// Give `href` to every word and image in `fragments` that is not already a link. Inner links
/// win, as in HTML, where the innermost `<a>` is the one that is followed.
fn link_fragments(fragments: &mut [Fragment], href: Option<&String>) {
    let Some(href) = href else {
        return;
    };
    for fragment in fragments {
        match fragment {
            Fragment::Word { href: slot, .. } | Fragment::Image { href: slot, .. }
                if slot.is_none() =>
            {
                *slot = Some(href.clone());
            }
            _ => {}
        }
    }
}

/// Whether `element` is laid out beside its neighbours rather than below them: a table floated
/// with the legacy `align="left|right"` attribute (how older mail puts an image beside its
/// text), or an `inline-block` block container narrower than the line (how "hybrid" mail builds
/// columns that stack on phones).
fn sits_side_by_side(element: &Element, available: f32) -> bool {
    let floated = is_floated(element);
    let column = element.style.display == Display::InlineBlock
        && has_block_content(element)
        && (element.style.width.is_some() || element.style.width_percent.is_some());
    (floated || column) && resolved_width(&element.style, available) < available - 0.5
}

/// A table floated with the legacy `align="left|right"` attribute.
fn is_floated(element: &Element) -> bool {
    element.style.display == Display::Table
        && element
            .attrs
            .get("align")
            .is_some_and(|align| matches!(align.to_ascii_lowercase().as_str(), "left" | "right"))
}

/// Lay a run of side-by-side boxes out in rows. Each box takes its own width; a box that does not
/// fit starts a new row; a row is as tall as its tallest box. Right-floated tables sit at the
/// right edge; `inline-block` columns follow the parent's `text-align`, as inline content does.
fn layout_side_by_side(
    run: &[&Element],
    x: f32,
    y: f32,
    available: f32,
    parent: &Style,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    struct Placed {
        fragments: Vec<Fragment>,
        width: f32,
        right: bool,
    }
    let mut rows: Vec<(Vec<Placed>, f32)> = Vec::new();
    let mut row: Vec<Placed> = Vec::new();
    let mut row_width = 0.0f32;
    let mut row_height = 0.0f32;
    let mut row_top = y;
    for element in run {
        // The table after a float (see the run above) gets whatever the row has left, and
        // centres or aligns itself inside that, the way `layout_table` does in any container.
        let beside = !is_floated(element) && element.style.display == Display::Table;
        let remaining = available - row_width;
        let fits_beside = beside
            && !row.is_empty()
            && resolved_width(&element.style, remaining) <= remaining + 0.5
            && element
                .style
                .width
                .is_none_or(|width| width <= remaining + 0.5);
        let width = if fits_beside {
            remaining
        } else if beside {
            available
        } else {
            resolved_width(&element.style, available)
        };
        if !row.is_empty() && (row_width + width > available + 0.5 || (beside && !fits_beside)) {
            rows.push((std::mem::take(&mut row), row_height));
            row_top += row_height;
            row_width = 0.0;
            row_height = 0.0;
        }
        let mut fragments = Vec::new();
        let height = if element.style.display == Display::Table {
            layout_table(element, 0.0, row_top, width, &mut fragments, measure)
        } else {
            layout_block(element, 0.0, row_top, width, &mut fragments, measure)
        };
        let right = element.style.display == Display::Table
            && element
                .attrs
                .get("align")
                .is_some_and(|align| align.eq_ignore_ascii_case("right"));
        row.push(Placed {
            fragments,
            width,
            right,
        });
        row_width += width;
        row_height = row_height.max(height);
    }
    if !row.is_empty() {
        rows.push((row, row_height));
    }
    let mut total = 0.0;
    for (row, height) in rows {
        let used: f32 = row.iter().map(|placed| placed.width).sum();
        let columns = row.iter().all(|placed| !placed.right);
        let mut left = x + match parent.align {
            Align::Center if columns => ((available - used) / 2.0).max(0.0),
            Align::Right if columns => (available - used).max(0.0),
            _ => 0.0,
        };
        let mut right_edge = x + available;
        for mut placed in row {
            let at = if placed.right {
                right_edge -= placed.width;
                right_edge
            } else {
                let at = left;
                left += placed.width;
                at
            };
            translate_fragments(&mut placed.fragments, at, 0.0);
            out.append(&mut placed.fragments);
        }
        total += height;
    }
    total
}

fn has_box_decoration(element: &Element) -> bool {
    let style = &element.style;
    style.background.is_some()
        || style.background_image.is_some()
        || style.padding_top > 0.0
        || style.padding_right > 0.0
        || style.padding_bottom > 0.0
        || style.padding_left > 0.0
        || border_widths(style).iter().any(|width| *width > 0.0)
        || style.width.is_some()
        || style.width_percent.is_some()
        || style.height.is_some()
}

fn layout_inline_box(
    element: &Element,
    x: f32,
    y: f32,
    available: f32,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    let [border_top, border_right, border_bottom, border_left] = border_widths(&element.style);
    let horizontal_inset =
        border_left + border_right + element.style.padding_left + element.style.padding_right;
    let natural = natural_width(&element.children, measure) + horizontal_inset;
    let width = if element.style.width.is_some() || element.style.width_percent.is_some() {
        resolved_width(&element.style, available)
    } else {
        natural.min(available)
    }
    .max(horizontal_inset + 1.0);
    let box_x = match element.style.align {
        Align::Left => x,
        Align::Center => x + ((available - width) / 2.0).max(0.0),
        Align::Right => x + (available - width).max(0.0),
    };
    let y = y + element.style.margin_top;
    let content_x = box_x + border_left + element.style.padding_left;
    let content_y = y + border_top + element.style.padding_top;
    let content_width = (width - horizontal_inset).max(1.0);
    let mut inner = Vec::new();
    // An inline-block may hold blocks: LinkedIn's badge is a `display: inline-block` cell around
    // a table of icon and label. Collecting only its inline content dropped the table.
    let content_height = if has_block_content(element) {
        layout_children(
            &element.children,
            content_x,
            content_y,
            content_width,
            &element.style,
            &mut inner,
            measure,
        )
    } else {
        let mut tokens = Vec::new();
        collect_inline(
            &element.children,
            &element.style,
            element.attrs.get("href").map(String::as_str),
            content_width,
            &mut tokens,
        );
        flush(
            &mut tokens,
            content_x,
            content_y,
            content_width,
            &element.style,
            &mut inner,
            measure,
        )
    };
    let height = element
        .style
        .height
        .unwrap_or(
            content_height
                + border_top
                + border_bottom
                + element.style.padding_top
                + element.style.padding_bottom,
        )
        .max(element.style.min_height.unwrap_or(0.0))
        .max(1.0);
    let rect = Rect {
        x: box_x,
        y,
        w: width,
        h: height,
    };
    if let Some(color) = element.style.background {
        out.push(Fragment::Rect {
            rect,
            color,
            radius: resolve_radius(&element.style, rect),
        });
    }
    if let Some(src) = &element.style.background_image {
        out.push(Fragment::Image {
            rect,
            src: src.clone(),
            href: None,
            background: true,
        });
    }
    emit_border(out, rect, &element.style);
    out.extend(inner);
    element.style.margin_top + height + element.style.margin_bottom
}

fn layout_list_item(
    element: &Element,
    index: usize,
    x: f32,
    y: f32,
    width: f32,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    let marker = match element.style.list_style {
        ListStyle::None => None,
        ListStyle::Disc => Some("•".to_string()),
        ListStyle::Decimal => Some(format!("{index}.")),
    };
    let indent = if marker.is_some() { 22.0 } else { 0.0 };
    if let Some(marker) = marker {
        let font = FontSpec {
            family: element.style.font_family.clone(),
            size: element.style.font_size,
            bold: element.style.bold,
            italic: element.style.italic,
            line_height: element.style.line_height,
        };
        out.push(Fragment::Word {
            x,
            y,
            text: marker,
            font,
            color: element.style.color,
            underline: false,
            strike: false,
            href: None,
            space_after: true,
        });
    }
    let height = layout_children(
        &element.children,
        x + indent,
        y,
        (width - indent).max(0.0),
        &element.style,
        out,
        measure,
    );
    height.max(line_height(&FontSpec {
        family: element.style.font_family.clone(),
        size: element.style.font_size,
        bold: element.style.bold,
        italic: element.style.italic,
        line_height: element.style.line_height,
    }))
}

/// The box reserved for an image whose pixels are not known yet (a blocked remote image, or one
/// still loading). Only its *aspect ratio* matters once the sender specifies a dimension.
pub const PLACEHOLDER_IMAGE: (f32, f32) = (240.0, 140.0);

/// CSS sizing for a replaced element (`<img>`), per CSS 2.1 §10.3.2 / §10.6.2 and the
/// `max-width` rules of §10.4 — the same algorithm WebKit, and therefore Apple Mail, runs:
///
/// - both dimensions specified: use them as given (the image is then stretched to fill);
/// - one specified: complete the other from the image's **natural aspect ratio**;
/// - neither: use the natural size;
/// - then `max-width` clamps the width, and the height follows the ratio unless it was specified.
///
/// Percentage heights are treated as `auto`: email containers have no definite height, which is
/// exactly the case CSS resolves a percentage height to `auto`.
fn replaced_size(element: &Element, available: f32) -> (f32, f32) {
    let style = &element.style;
    let specified_w = style
        .width
        .or_else(|| style.width_percent.map(|percent| available * percent));
    let specified_h = style.height;
    let (mut width, mut height) = match (style.natural_size, specified_w, specified_h) {
        (_, Some(width), Some(height)) => (width, height),
        // The pixels are known: complete a missing dimension from the real aspect ratio.
        (Some((natural_w, natural_h)), Some(width), None) => {
            (width, width * ratio(natural_w, natural_h))
        }
        (Some((natural_w, natural_h)), None, Some(height)) => {
            (height / ratio(natural_w, natural_h), height)
        }
        (Some(natural), None, None) => natural,
        // Not known yet (blocked or still loading): reserve a guessed box. This is the only
        // place a guess is allowed, and it is replaced by the real size as soon as the image
        // decodes.
        (None, Some(width), None) => (width, placeholder_height(element, width)),
        (None, None, Some(height)) => (height, height),
        (None, None, None) => PLACEHOLDER_IMAGE,
    };
    let max_width = style
        .max_width
        .or_else(|| style.max_width_percent.map(|percent| available * percent));
    if let Some(max_width) = max_width
        && width > max_width
        && width > 0.0
    {
        // `max-width` clamps the width; an auto height follows proportionally, while a
        // specified height stays as specified (so the image stretches, as it does in a browser).
        if specified_h.is_none() {
            height *= max_width / width;
        }
        width = max_width;
    }
    (width.max(0.0), height.max(0.0))
}

fn ratio(width: f32, height: f32) -> f32 {
    if width > 0.0 { height / width } else { 1.0 }
}

/// A guessed height for an image of known width but unknown pixels. Wide images named like
/// logos or headers are usually banners, so a banner-shaped box reserves far less empty space.
/// Otherwise the placeholder's fixed height: a blocked image must never reserve *more* space
/// than a fixed placeholder does, or a newsletter full of blocked heroes becomes mostly gaps.
fn placeholder_height(element: &Element, width: f32) -> f32 {
    let hint = format!(
        "{} {}",
        element.attrs.get("src").map(String::as_str).unwrap_or(""),
        element.attrs.get("alt").map(String::as_str).unwrap_or("")
    )
    .to_ascii_lowercase();
    if width >= 200.0 && (hint.contains("logo") || hint.contains("header")) {
        (width * 0.12).clamp(32.0, 120.0)
    } else {
        PLACEHOLDER_IMAGE
            .1
            .min(width * ratio(PLACEHOLDER_IMAGE.0, PLACEHOLDER_IMAGE.1))
    }
}

fn layout_standalone_image(
    element: &Element,
    x: f32,
    y: f32,
    available: f32,
    out: &mut Vec<Fragment>,
) -> f32 {
    let (mut width, mut height) = replaced_size(element, available);
    if width > available {
        let scale = available / width;
        width = available;
        height *= scale;
    }
    // The image's own box: `width`/`height` are its content; padding and border sit outside,
    // as for any CSS box (the product-image frame `border: 1px solid #eee; border-radius: 4px`).
    let style = &element.style;
    let [border_top, border_right, border_bottom, border_left] = border_widths(style);
    let inset_x = border_left + border_right + style.padding_left + style.padding_right;
    let inset_y = border_top + border_bottom + style.padding_top + style.padding_bottom;
    let box_width = width + inset_x;
    let box_x = match style.align {
        Align::Left => x,
        Align::Center => x + ((available - box_width) / 2.0).max(0.0),
        Align::Right => x + (available - box_width).max(0.0),
    };
    let frame = Rect {
        x: box_x,
        y,
        w: box_width,
        h: height + inset_y,
    };
    if let Some(color) = style.background {
        out.push(Fragment::Rect {
            rect: frame,
            color,
            radius: resolve_radius(style, frame),
        });
    }
    out.push(Fragment::Image {
        rect: Rect {
            x: box_x + border_left + style.padding_left,
            y: y + border_top + style.padding_top,
            w: width,
            h: height,
        },
        src: element.attrs.get("src").cloned().unwrap_or_default(),
        href: None,
        background: false,
    });
    emit_border(out, frame, style);
    height + inset_y
}

fn layout_block(
    element: &Element,
    x: f32,
    y: f32,
    available: f32,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    let style = &element.style;
    let box_w = resolved_width(style, available);
    let box_x = if style.margin_auto_horizontal {
        x + ((available - box_w) / 2.0).max(0.0)
    } else {
        x
    };
    let [border_top, border_right, border_bottom, border_left] = border_widths(style);
    let horizontal_inset = border_left + border_right + style.padding_left + style.padding_right;
    let vertical_inset = border_top + border_bottom + style.padding_top + style.padding_bottom;
    let content_w = (box_w - horizontal_inset).max(0.0);
    let content_x = box_x + border_left + style.padding_left;
    let content_y = y + style.margin_top + border_top + style.padding_top;

    // Lay content out first so the background can be emitted behind it.
    let mut inner = Vec::new();
    let inner_h = layout_children(
        &element.children,
        content_x,
        content_y,
        content_w,
        style,
        &mut inner,
        measure,
    );
    // A percentage height is `auto`: email containers never have a definite height for it to
    // resolve against (CSS 2.1 §10.5). It used to resolve against the *width*, which turned a
    // `height: 100%` spacer into a 280px gap.
    let requested_height = style.height.unwrap_or(0.0);
    let total_h = (inner_h + vertical_inset)
        .max(requested_height)
        .max(style.min_height.unwrap_or(0.0));

    if let Some(background) = style.background {
        let rect = Rect {
            x: box_x,
            y: y + style.margin_top,
            w: box_w,
            h: total_h,
        };
        out.push(Fragment::Rect {
            rect,
            color: background,
            radius: resolve_radius(style, rect),
        });
    }
    // A CSS background image sits above the colour and below the content (E6.8).
    if let Some(src) = &style.background_image {
        out.push(Fragment::Image {
            rect: Rect {
                x: box_x,
                y: y + style.margin_top,
                w: box_w,
                h: total_h,
            },
            src: src.clone(),
            href: None,
            background: true,
        });
    }
    emit_border(
        out,
        Rect {
            x: box_x,
            y: y + style.margin_top,
            w: box_w,
            h: total_h,
        },
        style,
    );
    out.append(&mut inner);
    style.margin_top + total_h + style.margin_bottom
}

fn resolved_width(style: &Style, available: f32) -> f32 {
    let width = style
        .width
        .or_else(|| style.width_percent.map(|percent| available * percent))
        .unwrap_or(available);
    let max = style
        .max_width
        .or_else(|| style.max_width_percent.map(|percent| available * percent))
        .unwrap_or(available);
    width.min(max).min(available).max(0.0)
}

fn border_widths(style: &Style) -> [f32; 4] {
    [
        style.border_top.unwrap_or(style.border),
        style.border_right.unwrap_or(style.border),
        style.border_bottom.unwrap_or(style.border),
        style.border_left.unwrap_or(style.border),
    ]
}

/// The corner radius for a box of `rect`'s size: CSS clamps it to half the shorter side, which is
/// what turns `border-radius: 50px` on a short button into a pill.
pub fn resolve_radius(style: &Style, rect: Rect) -> f32 {
    let half = rect.w.min(rect.h) / 2.0;
    let radius = if style.border_radius < 0.0 {
        // A percentage, of the shorter side.
        -style.border_radius / 100.0 * rect.w.min(rect.h)
    } else {
        style.border_radius
    };
    radius.min(half).max(0.0)
}

fn emit_border(out: &mut Vec<Fragment>, rect: Rect, style: &Style) {
    let widths = border_widths(style);
    let fallback = style.border_color.unwrap_or(style.color);
    let colors = style.border_colors.map(|side| side.unwrap_or(fallback));
    // A side painted the same colour as the box's background is already drawn by the background,
    // which covers the border box. Drawing it again as a square-cornered strip would square off a
    // rounded button whose "padding" is a same-coloured border (a common email-button trick).
    let visible: [bool; 4] =
        std::array::from_fn(|side| widths[side] > 0.0 && Some(colors[side]) != style.background);
    if !visible.iter().any(|shown| *shown) {
        return;
    }
    let radius = resolve_radius(style, rect);
    let uniform = visible.iter().all(|shown| *shown)
        && widths.iter().all(|width| *width == widths[0])
        && colors.iter().all(|color| *color == colors[0]);
    if uniform {
        out.push(Fragment::Border {
            rect,
            color: colors[0],
            width: widths[0],
            radius,
        });
        return;
    }
    let [top, right, bottom, left] = widths;
    let edges = [
        Rect {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: top,
        },
        Rect {
            x: rect.x + rect.w - right,
            y: rect.y,
            w: right,
            h: rect.h,
        },
        Rect {
            x: rect.x,
            y: rect.y + rect.h - bottom,
            w: rect.w,
            h: bottom,
        },
        Rect {
            x: rect.x,
            y: rect.y,
            w: left,
            h: rect.h,
        },
    ];
    for (side, edge) in edges.into_iter().enumerate() {
        if visible[side] && edge.w > 0.0 && edge.h > 0.0 {
            out.push(Fragment::Rect {
                rect: edge,
                color: colors[side],
                radius: 0.0,
            });
        }
    }
}

fn layout_table(
    table: &Element,
    x: f32,
    y: f32,
    available: f32,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    let rows = collect_rows(table);
    if rows.is_empty() {
        return 0.0;
    }
    let row_cells: Vec<Vec<&Element>> = rows.iter().map(|row| row.cells.clone()).collect();
    let (grid, columns) = build_table_grid(&row_cells);
    let spacing = table.style.cell_spacing.max(0.0);
    let horizontal_spacing = spacing * (columns as f32 + 1.0);

    let mut widths = vec![0f32; columns];
    let mut fixed = vec![false; columns];
    let [
        table_border_top,
        table_border_right,
        table_border_bottom,
        table_border_left,
    ] = border_widths(&table.style);
    let table_inset = table_border_left
        + table_border_right
        + table.style.padding_left
        + table.style.padding_right;
    let provisional_target = (available - table_inset - horizontal_spacing).max(1.0);
    for placement in &grid {
        let cell = placement.element;
        let [_, border_right, _, border_left] = border_widths(&cell.style);
        let inset = border_left + border_right + cell.style.padding_left + cell.style.padding_right;
        let natural = natural_width(&cell.children, measure) + inset;
        let preferred = cell
            .style
            .width
            .or_else(|| {
                cell.style
                    .width_percent
                    .map(|percent| provisional_target * percent)
            })
            // A cell's width is a minimum, as in every browser: content that cannot wrap
            // widens it (LinkedIn's 16px badge icon in an 8px-wide cell).
            .map(|width| (width + inset).max(min_content_width(&cell.children, measure) + inset));
        let desired = preferred.unwrap_or(natural);
        let end = (placement.column + placement.colspan).min(columns);
        let current: f32 = widths[placement.column..end].iter().sum();
        if desired > current {
            let extra = (desired - current) / (end - placement.column).max(1) as f32;
            for width in &mut widths[placement.column..end] {
                *width += extra;
            }
        }
        if preferred.is_some() {
            for column in placement.column..end {
                fixed[column] = true;
            }
        }
    }
    let total: f32 = widths.iter().sum();
    let auto_width = table
        .attrs
        .get("width")
        .is_some_and(|width| width.eq_ignore_ascii_case("auto"))
        || table.attrs.get("style").is_some_and(|style| {
            style
                .split(';')
                .any(|part| part.trim().eq_ignore_ascii_case("width:auto"))
        });
    let table_width = if auto_width {
        (total + table_inset + horizontal_spacing).min(available)
    } else {
        resolved_width(&table.style, available)
    }
    .max(table_inset + 1.0);
    let target = (table_width - table_inset - horizontal_spacing).max(1.0);
    if total <= f32::EPSILON {
        widths.fill(target / columns as f32);
    } else if total > target {
        let scale = target / total;
        for width in &mut widths {
            *width *= scale;
        }
    } else if total < target && !auto_width {
        let flexible = fixed.iter().filter(|fixed| !**fixed).count();
        if flexible > 0 {
            let extra = (target - total) / flexible as f32;
            for (width, fixed) in widths.iter_mut().zip(&fixed) {
                if !fixed {
                    *width += extra;
                }
            }
        } else {
            let extra = (target - total) / columns as f32;
            for width in &mut widths {
                *width += extra;
            }
        }
    }

    let table_x = match if table.style.margin_auto_horizontal {
        Align::Center
    } else {
        table.style.table_align.unwrap_or(table.style.align)
    } {
        Align::Left => x,
        Align::Center => x + ((available - table_width) / 2.0).max(0.0),
        Align::Right => x + (available - table_width).max(0.0),
    };
    let top = y + table.style.margin_top;
    let content_top = top + table_border_top + table.style.padding_top;
    let content_left = table_x + table_border_left + table.style.padding_left;
    let mut column_offsets = Vec::with_capacity(columns + 1);
    column_offsets.push(spacing);
    for width in &widths {
        column_offsets.push(column_offsets.last().copied().unwrap_or(0.0) + width + spacing);
    }

    struct LaidCell<'a> {
        placement: &'a GridCell<'a>,
        x: f32,
        width: f32,
        natural_height: f32,
        inner: Vec<Fragment>,
    }
    let mut laid = Vec::with_capacity(grid.len());
    let mut row_heights = vec![0.0f32; rows.len()];
    for placement in &grid {
        let cell = placement.element;
        let end_column = (placement.column + placement.colspan).min(columns);
        let cell_x = content_left + column_offsets[placement.column];
        let width = column_offsets[end_column] - column_offsets[placement.column] - spacing;
        let [border_top, border_right, border_bottom, border_left] = border_widths(&cell.style);
        let horizontal_inset =
            border_left + border_right + cell.style.padding_left + cell.style.padding_right;
        let vertical_inset =
            border_top + border_bottom + cell.style.padding_top + cell.style.padding_bottom;
        let mut inner = Vec::new();
        let inner_h = layout_children(
            &cell.children,
            cell_x + border_left + cell.style.padding_left,
            border_top + cell.style.padding_top,
            (width - horizontal_inset).max(0.0),
            &cell.style,
            &mut inner,
            measure,
        );
        // Percentage heights are `auto`, as for blocks (see `layout_block`).
        let requested = cell.style.height.unwrap_or(0.0);
        let natural_height = (inner_h + vertical_inset).max(requested);
        if placement.rowspan == 1 {
            row_heights[placement.row] = row_heights[placement.row].max(natural_height);
        }
        laid.push(LaidCell {
            placement,
            x: cell_x,
            width,
            natural_height,
            inner,
        });
    }
    for cell in laid.iter().filter(|cell| cell.placement.rowspan > 1) {
        let end = (cell.placement.row + cell.placement.rowspan).min(row_heights.len());
        let current: f32 = row_heights[cell.placement.row..end].iter().sum();
        if cell.natural_height > current {
            let extra = (cell.natural_height - current) / (end - cell.placement.row).max(1) as f32;
            for height in &mut row_heights[cell.placement.row..end] {
                *height += extra;
            }
        }
    }
    for height in &mut row_heights {
        *height = height.max(1.0);
    }
    // A table's `height` and `min-height` are both minimums (CSS 2.1 §17.5.3). The extra goes
    // to the rows evenly, and middle-aligned cells stay centred in it: a bulletproof button is a
    // 48px `min-height` table around one line of text.
    let minimum = table
        .style
        .min_height
        .unwrap_or(0.0)
        .max(table.style.height.unwrap_or(0.0));
    let natural = table_border_top
        + table_border_bottom
        + table.style.padding_top
        + table.style.padding_bottom
        + row_heights.iter().sum::<f32>()
        + spacing * (row_heights.len() as f32 + 1.0);
    if minimum > natural && !row_heights.is_empty() {
        let extra = (minimum - natural) / row_heights.len() as f32;
        for height in &mut row_heights {
            *height += extra;
        }
    }
    let mut row_offsets = Vec::with_capacity(row_heights.len() + 1);
    row_offsets.push(spacing);
    for height in &row_heights {
        row_offsets.push(row_offsets.last().copied().unwrap_or(0.0) + height + spacing);
    }

    let backgrounds = out.len();
    for mut cell in laid {
        let placement = cell.placement;
        let element = placement.element;
        let end_row = (placement.row + placement.rowspan).min(row_heights.len());
        let cell_y = content_top + row_offsets[placement.row];
        let height = row_offsets[end_row] - row_offsets[placement.row] - spacing;
        let spare = (height - cell.natural_height).max(0.0);
        let vertical_shift = match element.style.vertical_align {
            VerticalAlign::Top | VerticalAlign::Baseline => 0.0,
            VerticalAlign::Middle => spare / 2.0,
            VerticalAlign::Bottom => spare,
        };
        translate_fragments(&mut cell.inner, 0.0, cell_y + vertical_shift);
        let rect = Rect {
            x: cell.x,
            y: cell_y,
            w: cell.width,
            h: height,
        };
        if let Some(background) = element.style.background {
            out.push(Fragment::Rect {
                rect,
                color: background,
                radius: resolve_radius(&element.style, rect),
            });
        }
        if let Some(src) = &element.style.background_image {
            out.push(Fragment::Image {
                rect,
                src: src.clone(),
                href: None,
                background: true,
            });
        }
        emit_border(out, rect, &element.style);
        out.extend(cell.inner);
    }

    let content_height = row_offsets.last().copied().unwrap_or(0.0);
    let table_height = table_border_top
        + table.style.padding_top
        + content_height
        + table.style.padding_bottom
        + table_border_bottom;

    // The table's own background and each row's sit under the cells, in that order (CSS 2.1
    // §17.5.1's table layers). Only cells used to paint, so a `background-color` or `bgcolor` on
    // a `<table>` or `<tr>` (a newsletter's grey footer band) was lost.
    let mut layers = Vec::new();
    let table_rect = Rect {
        x: table_x,
        y: top,
        w: table_width,
        h: table_height,
    };
    if let Some(color) = table.style.background {
        layers.push(Fragment::Rect {
            rect: table_rect,
            color,
            radius: resolve_radius(&table.style, table_rect),
        });
    }
    for (index, row) in rows.iter().enumerate() {
        if let Some(color) = row.element.and_then(|row| row.style.background) {
            layers.push(Fragment::Rect {
                rect: Rect {
                    x: content_left,
                    y: content_top + row_offsets[index],
                    w: table_width
                        - table_border_left
                        - table_border_right
                        - table.style.padding_left
                        - table.style.padding_right,
                    h: row_heights[index],
                },
                color,
                radius: 0.0,
            });
        }
    }
    out.splice(backgrounds..backgrounds, layers);
    emit_border(
        out,
        Rect {
            x: table_x,
            y: top,
            w: table_width,
            h: table_height,
        },
        &table.style,
    );
    table.style.margin_top + table_height + table.style.margin_bottom
}

struct GridCell<'a> {
    element: &'a Element,
    row: usize,
    column: usize,
    colspan: usize,
    rowspan: usize,
}

fn build_table_grid<'a>(rows: &'a [Vec<&'a Element>]) -> (Vec<GridCell<'a>>, usize) {
    let mut grid = Vec::new();
    let mut occupied: Vec<usize> = Vec::new();
    let mut columns = 0usize;
    for (row_index, row) in rows.iter().enumerate() {
        let mut column = 0usize;
        for element in row {
            let colspan = element.style.colspan.max(1);
            let rowspan = element.style.rowspan.max(1);
            loop {
                if occupied.len() < column + colspan {
                    occupied.resize(column + colspan, 0);
                }
                if occupied[column..column + colspan]
                    .iter()
                    .all(|remaining| *remaining == 0)
                {
                    break;
                }
                column += 1;
            }
            for remaining in &mut occupied[column..column + colspan] {
                *remaining = (*remaining).max(rowspan);
            }
            grid.push(GridCell {
                element,
                row: row_index,
                column,
                colspan,
                rowspan,
            });
            column += colspan;
            columns = columns.max(column);
        }
        for remaining in &mut occupied {
            *remaining = remaining.saturating_sub(1);
        }
        columns = columns.max(occupied.len());
    }
    (grid, columns.max(1))
}

fn translate_fragments(fragments: &mut [Fragment], dx: f32, dy: f32) {
    for fragment in fragments {
        match fragment {
            Fragment::Rect { rect, .. }
            | Fragment::Border { rect, .. }
            | Fragment::Image { rect, .. } => {
                rect.x += dx;
                rect.y += dy;
            }
            Fragment::Word { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
    }
}

/// A row of a table: a `<tr>` (or `display: table-row`), or the anonymous row CSS wraps around
/// cells that sit directly in a table or row group.
struct TableRow<'a> {
    element: Option<&'a Element>,
    cells: Vec<&'a Element>,
}

fn collect_rows(table: &Element) -> Vec<TableRow<'_>> {
    fn close_loose<'a>(loose: &mut Vec<&'a Element>, rows: &mut Vec<TableRow<'a>>) {
        if !loose.is_empty() {
            rows.push(TableRow {
                element: None,
                cells: std::mem::take(loose),
            });
        }
    }
    let mut rows = Vec::new();
    // Consecutive cells with no row of their own: `<div style="display:table">` straight around
    // `<div style="display:table-cell">`, as Klaviyo builds its sections. Without the anonymous
    // row the table had no rows at all and its whole content was dropped.
    let mut loose: Vec<&Element> = Vec::new();
    for child in table.children.iter().filter_map(as_element) {
        match child.style.display {
            Display::TableCell => loose.push(child),
            Display::TableRow => {
                close_loose(&mut loose, &mut rows);
                // Anything else in a row is wrapped in an anonymous cell, so it is laid out as
                // one: GitHub restyles its cells `display: block !important`, and keeping only
                // true cells dropped the whole card once that `!important` was honoured.
                rows.push(TableRow {
                    element: Some(child),
                    cells: child
                        .children
                        .iter()
                        .filter_map(as_element)
                        .filter(|cell| cell.style.display != Display::None)
                        .collect(),
                });
            }
            // Row groups may sit between a table and its rows. Never recurse through cells: doing
            // so flattens rows from a nested table into the parent table and lays them out twice.
            Display::TableRowGroup => {
                close_loose(&mut loose, &mut rows);
                rows.extend(collect_rows(child));
            }
            _ => {}
        }
    }
    close_loose(&mut loose, &mut rows);
    rows
}

fn as_element(node: &Node) -> Option<&Element> {
    match node {
        Node::Element(element) => Some(element),
        Node::Text(_) => None,
    }
}

fn has_block_content(element: &Element) -> bool {
    element.children.iter().any(|child| match child {
        Node::Element(child) => !matches!(
            child.style.display,
            Display::Inline | Display::InlineBlock | Display::None
        ),
        Node::Text(_) => false,
    })
}

/// Longest word width, capped by a single-line width so short cells do not become a whole column.
fn natural_width(nodes: &[Node], measure: &dyn TextMeasure) -> f32 {
    let (longest, total) = content_widths(nodes, measure);
    longest.max(total.min(220.0))
}

/// The min-content width: the widest thing that cannot wrap (a word, a fixed-size image).
fn min_content_width(nodes: &[Node], measure: &dyn TextMeasure) -> f32 {
    content_widths(nodes, measure).0
}

/// (longest unbreakable item, single-line width) of `nodes`.
fn content_widths(nodes: &[Node], measure: &dyn TextMeasure) -> (f32, f32) {
    fn visit(nodes: &[Node], style: &Style, measure: &dyn TextMeasure) -> (f32, f32) {
        let mut longest = 0f32;
        let mut total = 0f32;
        for node in nodes {
            match node {
                Node::Text(text) => {
                    let font = FontSpec {
                        family: style.font_family.clone(),
                        size: style.font_size,
                        bold: style.bold,
                        italic: style.italic,
                        line_height: style.line_height,
                    };
                    for word in text.split_whitespace() {
                        let width = measure.width(word, &font);
                        longest = longest.max(width);
                        total += width + measure.width(" ", &font);
                    }
                }
                Node::Element(element) if element.style.display == Display::None => {}
                Node::Element(element) if element.tag == "img" => {
                    // Measure with percentages set aside: they resolve against the container,
                    // which is exactly what is being measured here.
                    let mut fixed = element.clone();
                    fixed.style.width_percent = None;
                    fixed.style.max_width_percent = None;
                    let (width, _) = replaced_size(&fixed, 0.0);
                    // Per CSS Sizing, an image whose width or max-width is a percentage is
                    // "compressible": it contributes nothing to min-content and its size to
                    // max-content. (This used to resolve percentages against a guessed 220px,
                    // which under-sized any auto-layout column holding a full-width image.)
                    let compressible = element.style.width_percent.is_some()
                        || element.style.max_width_percent.is_some();
                    if !compressible {
                        longest = longest.max(width);
                    }
                    total += width;
                }
                Node::Element(element) => {
                    let (child_longest, child_total) =
                        visit(&element.children, &element.style, measure);
                    let [_, border_right, _, border_left] = border_widths(&element.style);
                    let inset = border_left
                        + border_right
                        + element.style.padding_left
                        + element.style.padding_right;
                    longest = longest.max(child_longest + inset);
                    total += child_total + inset;
                }
            }
        }
        (longest, total)
    }
    visit(nodes, &Style::default(), measure)
}

fn collect_inline(
    nodes: &[Node],
    parent: &Style,
    href: Option<&str>,
    available: f32,
    out: &mut Vec<Token>,
) {
    for node in nodes {
        match node {
            Node::Text(text) => push_words(text, parent, href, out),
            Node::Element(element) => match element.style.display {
                Display::None => {}
                Display::Inline if element.tag == "br" => out.push(Token::Break),
                // `display:inline-block` on an `<img>` changes nothing about it — it is already an
                // atomic inline box. Taking only `Inline` here dropped every icon styled that way.
                Display::Inline | Display::InlineBlock if element.tag == "img" => {
                    let (width, height) = replaced_size(element, available);
                    out.push(Token::Image {
                        src: element.attrs.get("src").cloned().unwrap_or_default(),
                        width,
                        height,
                        vertical_align: element.style.vertical_align,
                        href: href.map(str::to_string),
                    });
                }
                Display::Inline | Display::InlineBlock => {
                    let child_href = element.attrs.get("href").map(String::as_str).or(href);
                    let decorated = element.style.display == Display::Inline
                        && has_inline_decoration(&element.style);
                    if decorated {
                        out.push(Token::BoxStart(Box::new(InlineBox {
                            style: element.style.clone(),
                            font: font_of(&element.style),
                        })));
                    }
                    collect_inline(
                        &element.children,
                        &element.style,
                        child_href,
                        available,
                        out,
                    );
                    if decorated {
                        out.push(Token::BoxEnd);
                    }
                }
                Display::Block => {
                    if out.iter().any(|token| !matches!(token, Token::Space(_))) {
                        out.push(Token::Break);
                    }
                    collect_inline(&element.children, &element.style, href, available, out);
                    out.push(Token::Break);
                }
                _ => {}
            },
        }
    }
}

fn font_of(style: &Style) -> FontSpec {
    FontSpec {
        family: style.font_family.clone(),
        size: style.font_size,
        bold: style.bold,
        italic: style.italic,
        line_height: style.line_height,
    }
}

/// Whether an inline element draws a box or takes horizontal room of its own.
fn has_inline_decoration(style: &Style) -> bool {
    style.background.is_some()
        || border_widths(style).iter().any(|width| *width > 0.0)
        || style.margin_left > 0.0
        || style.margin_right > 0.0
        || style.padding_left > 0.0
        || style.padding_right > 0.0
}

fn push_words(text: &str, style: &Style, href: Option<&str>, out: &mut Vec<Token>) {
    let font = font_of(style);
    if text.starts_with(char::is_whitespace) {
        out.push(Token::Space(font.clone()));
    }
    for (index, word) in text.split_whitespace().enumerate() {
        if index > 0 {
            out.push(Token::Space(font.clone()));
        }
        out.push(Token::Word {
            text: word.to_string(),
            font: font.clone(),
            color: style.color,
            underline: style.underline,
            strike: style.strike,
            href: href.map(str::to_string),
            vertical_align: style.vertical_align,
        });
    }
    if text.ends_with(char::is_whitespace) {
        out.push(Token::Space(font));
    }
}

/// Greedy line breaking that only breaks where the source allows it: at white space, and
/// around images. Everything between two break opportunities is one unbreakable run.
struct LineBuilder {
    width: f32,
    lines: Vec<Line>,
    line: Line,
    /// White space seen since the last item, and how wide it is.
    pending_space: Option<f32>,
    /// Where the unbreakable run being built starts: an index into `line.items`, the x its first
    /// item starts at, and where the line ended before the break opportunity in front of it.
    /// `run_start == 0` means the run started the line, so it cannot move down.
    run_start: usize,
    run_x: f32,
    run_line_end: f32,
}

impl LineBuilder {
    fn new(width: f32) -> Self {
        Self {
            width,
            lines: Vec::new(),
            line: Line::default(),
            pending_space: None,
            run_start: 0,
            run_x: 0.0,
            run_line_end: 0.0,
        }
    }

    /// Reserve `advance` px for the next item and return the x it starts at. A pending space
    /// is a break opportunity; otherwise the item is glued to the run before it, and a run that
    /// overflows moves to the next line whole.
    fn place(&mut self, advance: f32, breakable_before: bool) -> f32 {
        let space = match self.pending_space.take() {
            Some(space) if !self.line.items.is_empty() => Some(space),
            _ => None,
        };
        if space.is_some() || breakable_before {
            self.run_start = self.line.items.len();
            self.run_line_end = self.line.width;
            self.run_x = self.line.width + space.unwrap_or(0.0);
        }
        let x = self.line.width + space.unwrap_or(0.0);
        if !self.line.items.is_empty() && x + advance > self.width {
            if self.run_start == self.line.items.len() {
                // Breaking right here: the space before this item is dropped.
                self.end_line();
                self.line.width = advance;
                return 0.0;
            }
            if self.run_start > 0 {
                // Carry the glued run (`contact us` + `.`) down with this item.
                let mut moved = self.line.items.split_off(self.run_start);
                let shift = self.run_x;
                for item in &mut moved {
                    item.shift(-shift);
                }
                let carried = self.line.width - shift;
                self.line.width = self.run_line_end;
                self.end_line();
                self.line.items = moved;
                self.line.width = carried + advance;
                return carried;
            }
        }
        self.line.width = x + advance;
        x
    }

    /// Allow a break after the item just placed (after an image).
    fn break_after(&mut self) {
        self.run_start = self.line.items.len();
        self.run_line_end = self.line.width;
        self.run_x = self.line.width;
    }

    fn end_line(&mut self) {
        self.lines.push(std::mem::take(&mut self.line));
        self.pending_space = None;
        self.run_start = 0;
        self.run_x = 0.0;
        self.run_line_end = 0.0;
    }
}

/// Lay out the pending inline tokens as one paragraph; returns its height.
fn flush(
    tokens: &mut Vec<Token>,
    x: f32,
    y: f32,
    width: f32,
    style: &Style,
    out: &mut Vec<Fragment>,
    measure: &dyn TextMeasure,
) -> f32 {
    if tokens.is_empty() {
        return 0.0;
    }
    let tokens = std::mem::take(tokens);
    let mut boxes: Vec<InlineBox> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut builder = LineBuilder::new(width);
    for token in tokens {
        match token {
            Token::Break => builder.end_line(),
            Token::Space(font) => {
                if let Some(LineItem::Word { space_after, .. }) = builder.line.items.last_mut() {
                    *space_after = true;
                }
                if builder.pending_space.is_none() {
                    builder.pending_space = Some(measure.width(" ", &font));
                }
            }
            Token::Word {
                text,
                font,
                color,
                underline,
                strike,
                href,
                vertical_align,
            } => {
                let word_width = measure.width(&text, &font);
                let item_x = builder.place(word_width, false);
                builder.line.items.push(LineItem::Word {
                    x: item_x,
                    width: word_width,
                    space_after: false,
                    text,
                    font,
                    color,
                    underline,
                    strike,
                    href,
                    vertical_align,
                });
            }
            Token::Image {
                src,
                width: mut image_width,
                height: mut image_height,
                vertical_align,
                href,
            } => {
                if image_width > width {
                    let scale = width / image_width;
                    image_width = width;
                    image_height *= scale;
                }
                let item_x = builder.place(image_width, true);
                builder.line.items.push(LineItem::Image {
                    x: item_x,
                    src,
                    width: image_width,
                    height: image_height,
                    vertical_align,
                    href,
                });
                builder.break_after();
            }
            Token::BoxStart(inline) => {
                let (margin, inset) = inline.leading();
                let id = boxes.len();
                boxes.push(*inline);
                open.push(id);
                let item_x = builder.place(margin + inset, false);
                builder.line.items.push(LineItem::BoxStart {
                    x: item_x + margin,
                    id,
                });
            }
            Token::BoxEnd => {
                let Some(id) = open.pop() else { continue };
                let (inset, margin) = boxes[id].trailing();
                let item_x = builder.place(inset + margin, false);
                builder.line.items.push(LineItem::BoxEnd {
                    x: item_x + inset,
                    id,
                });
            }
        }
    }
    // A trailing `<br>` ends the paragraph without adding an empty line after it.
    if !builder.line.items.is_empty() {
        builder.end_line();
    }

    let base_height = line_height(&font_of(style));
    let mut cursor = y;
    let mut carried: Vec<usize> = Vec::new();
    for line in builder.lines {
        let height = line
            .items
            .iter()
            .map(|item| match item {
                LineItem::Word { font, .. } => line_height(font),
                LineItem::Image { height, .. } => *height,
                LineItem::BoxStart { .. } | LineItem::BoxEnd { .. } => 0.0,
            })
            .fold(base_height, f32::max);
        let offset = match style.align {
            Align::Left => 0.0,
            Align::Center => ((width - line.width) / 2.0).max(0.0),
            Align::Right => (width - line.width).max(0.0),
        };

        // Inline box decoration first, so text paints over it. A box broken across lines draws
        // one piece per line, open on the side where it continues.
        let mut starts: Vec<(usize, f32, bool)> =
            carried.iter().map(|id| (*id, 0.0, true)).collect();
        let mut pieces: Vec<(usize, f32, f32, bool, bool)> = Vec::new();
        for item in &line.items {
            match item {
                LineItem::BoxStart { x, id } => starts.push((*id, *x, false)),
                LineItem::BoxEnd { x, id } => {
                    if let Some(position) = starts.iter().position(|start| start.0 == *id) {
                        let (id, start, continued) = starts.remove(position);
                        pieces.push((id, start, *x, continued, false));
                    }
                }
                _ => {}
            }
        }
        carried.clear();
        for (id, start, continued) in starts {
            pieces.push((id, start, line.width, continued, true));
            carried.push(id);
        }
        for (id, start, end, continued, continues) in pieces {
            let inline = &boxes[id];
            let mut decoration = inline.style.clone();
            if continued {
                decoration.border_left = Some(0.0);
            }
            if continues {
                decoration.border_right = Some(0.0);
            }
            let [border_top, _, border_bottom, _] = border_widths(&decoration);
            let box_line = line_height(&inline.font);
            let content = inline.font.size * normal_line_factor(inline.font.family.as_deref());
            let middle = cursor + vertical_offset(VerticalAlign::Baseline, height, box_line)
                + box_line / 2.0;
            let top = middle - content / 2.0 - decoration.padding_top - border_top;
            let rect = Rect {
                x: x + offset + start,
                y: top,
                w: (end - start).max(0.0),
                h: content
                    + decoration.padding_top
                    + decoration.padding_bottom
                    + border_top
                    + border_bottom,
            };
            if let Some(color) = decoration.background {
                out.push(Fragment::Rect {
                    rect,
                    color,
                    radius: resolve_radius(&decoration, rect),
                });
            }
            emit_border(out, rect, &decoration);
        }

        let items = &line.items;
        for (index, item) in items.iter().enumerate() {
            match item {
                LineItem::Word {
                    x: item_x,
                    width: word_width,
                    space_after,
                    text,
                    font,
                    color,
                    underline,
                    strike,
                    href,
                    vertical_align,
                } => {
                    let word_line = line_height(font);
                    let word_y = cursor + vertical_offset(*vertical_align, height, word_line);
                    out.push(Fragment::Word {
                        x: x + offset + item_x,
                        y: word_y,
                        text: text.clone(),
                        font: font.clone(),
                        color: *color,
                        underline: *underline,
                        strike: *strike,
                        href: href.clone(),
                        space_after: *space_after,
                    });
                    if *underline {
                        // Continue across the space to the next word when it is underlined in
                        // the same colour: one rule under a whole link, none after its end.
                        let next = items[index + 1..].iter().find_map(|next| match next {
                            LineItem::Word {
                                x,
                                underline: true,
                                color: next_color,
                                ..
                            } if next_color == color => Some(Some(*x)),
                            LineItem::BoxStart { .. } | LineItem::BoxEnd { .. } => None,
                            _ => Some(None),
                        });
                        let end = next.flatten().unwrap_or(item_x + word_width);
                        let thickness = (font.size / 16.0).clamp(1.0, 2.0);
                        out.push(Fragment::Rect {
                            rect: Rect {
                                x: x + offset + item_x,
                                y: word_y + measure.underline_offset(font, word_line),
                                w: (end - item_x).max(0.0),
                                h: thickness,
                            },
                            color: *color,
                            radius: 0.0,
                        });
                    }
                }
                LineItem::Image {
                    x: item_x,
                    src,
                    width,
                    height: image_height,
                    vertical_align,
                    href,
                } => out.push(Fragment::Image {
                    href: href.clone(),
                    background: false,
                    rect: Rect {
                        x: x + offset + item_x,
                        y: cursor + vertical_offset(*vertical_align, height, *image_height),
                        w: *width,
                        h: *image_height,
                    },
                    src: src.clone(),
                }),
                LineItem::BoxStart { .. } | LineItem::BoxEnd { .. } => {}
            }
        }
        cursor += height;
    }
    cursor - y
}

fn vertical_offset(align: VerticalAlign, line_height: f32, item_height: f32) -> f32 {
    let spare = (line_height - item_height).max(0.0);
    match align {
        VerticalAlign::Top => 0.0,
        VerticalAlign::Middle => spare / 2.0,
        VerticalAlign::Bottom | VerticalAlign::Baseline => spare,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::resolve_style;
    use std::collections::HashMap;

    /// Every glyph is 10px wide and every space 5px; deterministic and GPUI-free.
    struct Fake;
    impl TextMeasure for Fake {
        fn width(&self, text: &str, _font: &FontSpec) -> f32 {
            text.chars().count() as f32 * 10.0
        }
    }

    fn element(tag: &str, children: Vec<Node>) -> Element {
        let style = resolve_style(tag, &HashMap::new(), &Style::default());
        Element {
            tag: tag.to_string(),
            attrs: HashMap::new(),
            style,
            children,
        }
    }

    fn styled(tag: &str, css: &str, children: Vec<Node>) -> Element {
        let attrs = HashMap::from([("style".to_string(), css.to_string())]);
        let style = resolve_style(tag, &attrs, &Style::default());
        Element {
            tag: tag.to_string(),
            attrs,
            style,
            children,
        }
    }

    fn text(value: &str) -> Node {
        Node::Text(value.to_string())
    }

    fn word_x(layout: &Layout, wanted: &str) -> (f32, f32) {
        layout
            .words()
            .find(|(text, ..)| *text == wanted)
            .map(|(_, x, y, _)| (x, y))
            .unwrap_or_else(|| panic!("no word {wanted:?}"))
    }

    fn rects(layout: &Layout) -> Vec<(Rect, Color)> {
        layout
            .fragments
            .iter()
            .filter_map(|fragment| match fragment {
                Fragment::Rect { rect, color, .. } => Some((*rect, *color)),
                _ => None,
            })
            .collect()
    }

    // Regression (Spotify): `<a>contact us</a>.` drew as "contact us ." — every text run was
    // separated by a space whether or not the source had one.
    #[test]
    fn text_runs_without_white_space_between_them_are_glued() {
        let link = styled("a", "text-decoration: none", vec![text("contact us")]);
        let p = element("p", vec![text("please "), Node::Element(link), text(".")]);
        let layout = layout(&[Node::Element(p)], 500.0, &Fake);
        let (us, _) = word_x(&layout, "us");
        let (dot, _) = word_x(&layout, ".");
        assert_eq!(dot, us + 20.0);
        let (contact, _) = word_x(&layout, "contact");
        let (please, _) = word_x(&layout, "please");
        assert_eq!(contact, please + 60.0 + 10.0, "source spaces still separate words");
    }

    #[test]
    fn a_glued_run_wraps_as_a_whole() {
        // "aaaa bb" + "." glued: at 75px the "." does not fit after "bb", so "bb." moves down.
        let span = styled("span", "", vec![text("bb")]);
        let p = element("p", vec![text("aaaa "), Node::Element(span), text(".")]);
        let layout = layout(&[Node::Element(p)], 75.0, &Fake);
        let (bb_x, bb_y) = word_x(&layout, "bb");
        let (dot_x, dot_y) = word_x(&layout, ".");
        let (_, aaaa_y) = word_x(&layout, "aaaa");
        assert!(bb_y > aaaa_y, "bb should move to the second line");
        assert_eq!((bb_x, dot_y), (0.0, bb_y));
        assert_eq!(dot_x, 20.0);
    }

    #[test]
    fn copying_keeps_only_the_spaces_the_source_had() {
        let p = element("p", vec![text("a "), text("b"), text("c")]);
        let layout = layout(&[Node::Element(p)], 500.0, &Fake);
        let spaces: Vec<(String, bool)> = layout
            .fragments
            .iter()
            .filter_map(|fragment| match fragment {
                Fragment::Word {
                    text, space_after, ..
                } => Some((text.clone(), *space_after)),
                _ => None,
            })
            .collect();
        assert_eq!(
            spaces,
            vec![("a".into(), true), ("b".into(), false), ("c".into(), false)]
        );
    }

    // Regression (Spotify): the footer's `<table style="background-color:#f7f7f7">` was white;
    // only cells painted their backgrounds.
    #[test]
    fn table_and_row_backgrounds_paint_under_the_cells() {
        let cell = styled("td", "padding: 10px", vec![text("x")]);
        let row = styled("tr", "background-color: #00ff00", vec![Node::Element(cell)]);
        let table = styled(
            "table",
            "background-color: #f7f7f7; width: 200px",
            vec![Node::Element(row)],
        );
        let layout = layout(&[Node::Element(table)], 400.0, &Fake);
        let rects = rects(&layout);
        assert_eq!(rects[0].1, [0xf7, 0xf7, 0xf7, 0xff]);
        assert_eq!((rects[0].0.w, rects[0].0.h), (200.0, layout.height));
        assert_eq!(rects[1].1, [0x00, 0xff, 0x00, 0xff]);
        let first_word = layout
            .fragments
            .iter()
            .position(|fragment| matches!(fragment, Fragment::Word { .. }))
            .unwrap();
        assert!(first_word > 1, "backgrounds come before the text");
    }

    // Regression (Spotify): `<hr>` never drew — it resolved to inline and nothing handled it.
    #[test]
    fn a_styled_rule_draws_its_own_height_and_colour() {
        let hr = styled(
            "hr",
            "height: 1px; background-color: #d1d5d9; border: none; margin: 0",
            vec![],
        );
        let layout = layout(&[Node::Element(hr)], 300.0, &Fake);
        assert_eq!(
            rects(&layout),
            vec![(
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 300.0,
                    h: 1.0
                },
                [0xd1, 0xd5, 0xd9, 0xff]
            )]
        );
        assert_eq!(layout.height, 1.0);
    }

    #[test]
    fn an_unstyled_rule_is_webkits_two_pixel_inset_line() {
        let hr = element("hr", vec![]);
        let layout = layout(&[Node::Element(hr)], 300.0, &Fake);
        // 8px margins (0.5em) around a 1px top and 1px bottom border.
        assert_eq!(layout.height, 18.0);
        assert!(!rects(&layout).is_empty());
    }

    // Regression (Spotify): the CONFIRM EMAIL button is a `min-height: 48px` table; it was one
    // text line tall, and its label must stay centred in the taller row.
    #[test]
    fn min_height_grows_a_table_and_cells_centre_their_content() {
        let cell = styled("td", "", vec![text("go")]);
        let row = element("tr", vec![Node::Element(cell)]);
        let table = styled("table", "min-height: 48px", vec![Node::Element(row)]);
        let layout = layout(&[Node::Element(table)], 300.0, &Fake);
        assert_eq!(layout.height, 48.0);
        let (_, y) = word_x(&layout, "go");
        let line = line_height(&FontSpec {
            family: None,
            size: 16.0,
            bold: false,
            italic: false,
            line_height: None,
        });
        assert!((y - (48.0 - line) / 2.0).abs() < 0.01, "label at {y}");
    }

    #[test]
    fn a_rows_valign_still_reaches_its_cells() {
        let cell = styled("td", "", vec![text("go")]);
        let mut row = element("tr", vec![]);
        row.style.vertical_align = VerticalAlign::Top;
        let cell = Element {
            style: resolve_style("td", &HashMap::new(), &row.style),
            ..cell
        };
        row.children.push(Node::Element(cell));
        let table = styled("table", "min-height: 48px", vec![Node::Element(row)]);
        let layout = layout(&[Node::Element(table)], 300.0, &Fake);
        assert_eq!(word_x(&layout, "go").1, 0.0);
    }

    // Regression (Spotify): `iPhone | iPad` separators are empty spans with a left border and
    // `margin: 0 7px`; they drew nothing and took no room.
    #[test]
    fn an_empty_inline_span_draws_its_border_and_takes_its_margins() {
        let separator = styled(
            "span",
            "border-left: solid 1px #c3c3c3; border-right: solid 1px transparent; \
             margin: 0 7px; padding: 4px 0",
            vec![],
        );
        let a = styled("a", "", vec![text("ab")]);
        let b = styled("a", "", vec![text("cd")]);
        let p = element(
            "p",
            vec![Node::Element(a), Node::Element(separator), Node::Element(b)],
        );
        let layout = layout(&[Node::Element(p)], 500.0, &Fake);
        // 20px word, 7px margin, 1px + 1px borders, 7px margin.
        assert_eq!(word_x(&layout, "cd").0, 20.0 + 7.0 + 2.0 + 7.0);
        let border = rects(&layout)
            .into_iter()
            .find(|(_, color)| *color == [0xc3, 0xc3, 0xc3, 0xff])
            .expect("the separator line");
        assert_eq!((border.0.x, border.0.w), (27.0, 1.0));
        assert!(border.0.h > 16.0, "padding makes it taller than the text: {}", border.0.h);
    }

    // Regression (GitHub): a `<td style="display: block">` is still laid out in its row, inside
    // an anonymous cell, instead of vanishing with its content.
    #[test]
    fn a_block_inside_a_row_is_laid_out_as_a_cell() {
        let cell = styled("td", "display: block; padding: 4px", vec![text("kept")]);
        let hidden = styled("td", "display: none", vec![text("hidden")]);
        let row = element("tr", vec![Node::Element(cell), Node::Element(hidden)]);
        let table = styled("table", "width: 200px", vec![Node::Element(row)]);
        let layout = layout(&[Node::Element(table)], 200.0, &Fake);
        assert_eq!(word_x(&layout, "kept"), (4.0, 4.0));
        assert!(layout.words().all(|(word, ..)| word != "hidden"));
    }

    // Regression (Klaviyo): cells directly inside a `display: table` get an anonymous row;
    // without one the table had no rows and drew nothing.
    #[test]
    fn cells_without_a_row_get_an_anonymous_one() {
        let left = styled("div", "display: table-cell; width: 50%", vec![text("left")]);
        let right = styled("div", "display: table-cell; width: 50%", vec![text("right")]);
        let table = styled(
            "div",
            "display: table; width: 100%; background-color: #eeeeee",
            vec![Node::Element(left), Node::Element(right)],
        );
        let layout = layout(&[Node::Element(table)], 200.0, &Fake);
        assert_eq!(word_x(&layout, "left"), (0.0, 0.0));
        assert_eq!(word_x(&layout, "right"), (100.0, 0.0));
        assert!(layout.height > 0.0);
    }

    // Regression (Klaviyo): `height: 100%` resolved against the *width*, so a spacer cell in a
    // 280px-wide column was 280px tall. With no definite container height it is `auto`.
    #[test]
    fn percentage_heights_are_auto() {
        let spacer = styled("td", "height: 100%", vec![]);
        let row = element("tr", vec![Node::Element(spacer)]);
        let table = styled("table", "width: 280px", vec![Node::Element(row)]);
        let block = styled("div", "height: 50%", vec![text("x")]);
        let layout = layout(&[Node::Element(table), Node::Element(block)], 300.0, &Fake);
        let (_, y) = word_x(&layout, "x");
        assert!(y <= 1.0, "the spacer row collapses: x at {y}");
        assert!(layout.height < 30.0, "height {}", layout.height);
    }

    // Regression (LinkedIn, MJML): an inline-block holding a table dropped the table, so badges
    // were empty bars and MJML columns (`display: inline-block; width: 100%`) lost their content.
    #[test]
    fn an_inline_block_lays_out_the_blocks_inside_it() {
        let cell = styled("td", "", vec![text("inside")]);
        let row = element("tr", vec![Node::Element(cell)]);
        let table = styled("table", "", vec![Node::Element(row)]);
        let badge = styled(
            "div",
            "display: inline-block; background-color: #f5f7f9; padding: 4px; margin-top: 4px",
            vec![Node::Element(table)],
        );
        let layout = layout(&[Node::Element(badge)], 300.0, &Fake);
        let (x, y) = word_x(&layout, "inside");
        assert_eq!((x, y), (4.0, 8.0));
        let (background, _) = rects(&layout)[0];
        assert_eq!(background.y, 4.0, "the top margin moves the box down");
        assert!(background.h > 16.0);
    }

    // Regression (LinkedIn): a 16px icon in a `width: 8px` cell was squeezed to 8px. A cell's
    // width is a minimum; content that cannot wrap widens it.
    #[test]
    fn a_cell_is_never_narrower_than_what_cannot_wrap() {
        let narrow = styled("td", "width: 8px", vec![text("wide")]);
        let rest = styled("td", "", vec![text("x")]);
        let row = element("tr", vec![Node::Element(narrow), Node::Element(rest)]);
        let table = styled("table", "width: 300px", vec![Node::Element(row)]);
        let layout = layout(&[Node::Element(table)], 300.0, &Fake);
        let (x, _) = word_x(&layout, "x");
        assert!(x >= 40.0, "the first column holds \"wide\" (40px): x = {x}");
    }

    // Regression (Spotify): the link underline had gaps between words and ran past the last one.
    #[test]
    fn a_link_underline_is_continuous_and_stops_at_its_last_word() {
        let link = element("a", vec![text("click this")]);
        let p = element("p", vec![Node::Element(link), text(" after")]);
        let layout = layout(&[Node::Element(p)], 500.0, &Fake);
        let underlines: Vec<Rect> = rects(&layout).into_iter().map(|(rect, _)| rect).collect();
        assert_eq!(underlines.len(), 2);
        // "click" runs to where "this" starts; "this" stops at its own end.
        assert_eq!((underlines[0].x, underlines[0].w), (0.0, 60.0));
        assert_eq!((underlines[1].x, underlines[1].w), (60.0, 40.0));
    }

    #[test]
    fn paragraph_wraps_at_the_available_width() {
        // five 5-char words at 50px each = 250px + spaces; needs >= 2 lines at 200px.
        let text = "aaaaa bbbbb ccccc ddddd".to_string();
        let layout = layout(&[Node::Text(text)], 200.0, &Fake);
        let ys: std::collections::BTreeSet<i32> =
            layout.words().map(|(_, _, y, _)| y as i32).collect();
        assert!(ys.len() >= 2, "expected wrapping, got {ys:?}");
        for (_, x, _, _) in layout.words() {
            assert!(x <= 200.0, "word at x={x} escaped the column");
        }
    }

    #[test]
    fn center_alignment_offsets_the_line() {
        let mut p = element("p", vec![Node::Text("aa".to_string())]);
        p.style.align = Align::Center;
        let layout = layout(&[Node::Element(p)], 100.0, &Fake);
        let x = layout.words().next().unwrap().1;
        // "aa" is 20px, so centered in 100px means x = 40.
        assert!((x - 40.0).abs() < 0.5, "x={x}");
    }

    #[test]
    fn table_columns_fill_the_available_width() {
        let row = |cells: &[&str]| {
            let mut tr = element("tr", vec![]);
            for cell in cells {
                tr.children.push(Node::Element(element(
                    "td",
                    vec![Node::Text(cell.to_string())],
                )));
            }
            Node::Element(tr)
        };
        let mut table = element("table", vec![row(&["a", "b", "c"])]);
        table.style.border = 1.0;
        let layout = layout(&[Node::Element(table)], 300.0, &Fake);
        let words = layout.words().count();
        assert_eq!(words, 3);
        // All three columns are on one row (same y).
        let ys: std::collections::BTreeSet<i32> =
            layout.words().map(|(_, _, y, _)| y as i32).collect();
        assert_eq!(ys.len(), 1);
        // The widest cell's x is within the table width.
        for (_, x, _, _) in layout.words() {
            assert!(x < 300.0, "cell word at x={x}");
        }
    }

    #[test]
    fn background_and_border_are_emitted_for_a_cell() {
        let mut td = element("td", vec![Node::Text("x".to_string())]);
        td.style.background = Some([1, 2, 3, 255]);
        let mut tr = element("tr", vec![]);
        tr.children.push(Node::Element(td));
        let table = element("table", vec![Node::Element(tr)]);
        let layout = layout(&[Node::Element(table)], 200.0, &Fake);
        assert!(
            layout
                .fragments
                .iter()
                .any(|f| matches!(f, Fragment::Rect { color, .. } if *color == [1, 2, 3, 255])),
            "cell background missing"
        );
    }

    #[test]
    fn nested_table_rows_are_not_flattened_or_painted_twice() {
        let row = |cells: &[&str]| {
            let mut tr = element("tr", vec![]);
            for cell in cells {
                tr.children.push(Node::Element(element(
                    "td",
                    vec![Node::Text(cell.to_string())],
                )));
            }
            Node::Element(tr)
        };
        let nested = element("table", vec![row(&["left", "right"])]);
        let outer = element(
            "table",
            vec![Node::Element(element(
                "tr",
                vec![Node::Element(element("td", vec![Node::Element(nested)]))],
            ))],
        );

        let layout = layout(&[Node::Element(outer)], 200.0, &Fake);
        let words: Vec<_> = layout.words().map(|(word, _, _, _)| word).collect();
        assert_eq!(words, ["left", "right"]);
    }

    #[test]
    fn images_wrapped_in_links_participate_in_inline_layout() {
        let mut image = element("img", vec![]);
        image.style.width = Some(80.0);
        image.style.height = Some(40.0);
        image.attrs.insert("src".into(), "cid:hero".into());
        let link = element("a", vec![Node::Element(image)]);

        let layout = layout(&[Node::Element(link)], 200.0, &Fake);
        assert!(matches!(
            layout.fragments.as_slice(),
            [Fragment::Image { rect, src, .. }] if *rect == Rect { x: 0.0, y: 0.0, w: 80.0, h: 40.0 } && src == "cid:hero"
        ));
        assert_eq!(layout.height, 40.0);
    }

    #[test]
    fn document_width_is_the_panes_content_width_floored_with_a_minimum() {
        assert_eq!(document_width(812.6), 812.0);
        assert_eq!(document_width(1400.0), 1400.0);
        // Narrow panes and the zero width of a pane that is not laid out yet hit the floor.
        assert_eq!(document_width(200.0), MIN_DOCUMENT_WIDTH);
        assert_eq!(document_width(0.0), MIN_DOCUMENT_WIDTH);
        assert_eq!(document_width(f32::NAN), DEFAULT_DOCUMENT_WIDTH);
        assert_eq!(document_width(f32::INFINITY), DEFAULT_DOCUMENT_WIDTH);
    }

    #[test]
    fn only_whole_pixel_width_changes_trigger_a_relayout() {
        assert!(!width_changed(640.0, 640.0));
        assert!(!width_changed(640.0, 640.4));
        assert!(width_changed(640.0, 641.0));
        assert!(width_changed(900.0, 640.0));
        // Sub-pixel jitter in the measured width never survives `document_width`.
        assert!(!width_changed(document_width(812.2), document_width(812.9)));
    }

    // A document takes the width it is given: text wraps to it and a full-width image fills it,
    // which is what lets the reading pane use its real width instead of a fixed 640px.
    #[test]
    fn layout_uses_the_width_it_is_given() {
        let paragraph = || Node::Element(element("p", vec![Node::Text("word ".repeat(80))]));
        let narrow = layout(&[paragraph()], 400.0, &Fake);
        let wide = layout(&[paragraph()], 1000.0, &Fake);
        assert!(narrow.height > wide.height);
        // `words()` yields each word's origin; `Fake` sets every glyph 10px wide.
        let right_edge = |layout: &Layout| {
            layout
                .words()
                .map(|(word, x, _, _)| x + word.chars().count() as f32 * 10.0)
                .fold(0.0, f32::max)
        };
        assert!(right_edge(&narrow) <= 400.0);
        assert!(right_edge(&wide) <= 1000.0 && right_edge(&wide) > 400.0);

        let mut image = element("img", vec![]);
        image.style.display = Display::Block;
        image.style.width_percent = Some(1.0);
        image.style.natural_size = Some((1200.0, 600.0));
        let rect = image_box(image, 900.0);
        assert_eq!((rect.w, rect.h), (900.0, 450.0));
    }

    // `line-height: normal` is per font, as WebKit measures it; it was a flat 1.45.
    #[test]
    fn normal_line_height_follows_the_font() {
        let spec = |family: Option<&str>| FontSpec {
            family: family.map(str::to_string),
            size: 20.0,
            bold: false,
            italic: false,
            line_height: None,
        };
        assert!((line_height(&spec(Some("Helvetica"))) - 23.0).abs() < 0.01);
        assert!((line_height(&spec(Some("georgia"))) - 22.72).abs() < 0.01);
        assert!((line_height(&spec(Some("Verdana, Arial"))) - 24.3).abs() < 0.01);
        // The default family is Helvetica, so no family means Helvetica's metrics.
        assert!((line_height(&spec(None)) - 23.0).abs() < 0.01);
        assert!((line_height(&spec(Some("Some Unknown Face"))) - 24.0).abs() < 0.01);
        // A specified line height always wins.
        let explicit = FontSpec {
            line_height: Some(31.0),
            ..spec(Some("Helvetica"))
        };
        assert_eq!(line_height(&explicit), 31.0);
    }

    /// The single image box a lone `<img>` lays out to.
    fn image_box(image: Element, available: f32) -> Rect {
        let layout = layout(&[Node::Element(image)], available, &Fake);
        match layout.fragments.as_slice() {
            [Fragment::Image { rect, .. }] => *rect,
            other => panic!("expected one image fragment, got {other:?}"),
        }
    }

    fn block_image(natural: Option<(f32, f32)>) -> Element {
        let mut image = element("img", vec![]);
        image.style.display = Display::Block;
        image.style.natural_size = natural;
        image
    }

    // Regression (NYT breaking-news hero): `width="600" style="width:100%;height:auto"` on a
    // 1050x700 photo. This rendered at 240x140 — the placeholder — even after the image loaded,
    // and GPUI's `Contain` fit then shrank the photo inside that box to about 210x140.
    #[test]
    fn width_only_image_takes_its_height_from_the_natural_aspect_ratio() {
        let mut image = block_image(Some((1050.0, 700.0)));
        image.style.width_percent = Some(1.0);
        let rect = image_box(image, 600.0);
        assert_eq!((rect.w, rect.h), (600.0, 400.0));
    }

    // Regression (LinkedIn header icons): only `height="25"`. The missing width used to fall to
    // the 240px placeholder, putting three 25px icons in 720px of a 512px email.
    #[test]
    fn height_only_image_takes_its_width_from_the_natural_aspect_ratio() {
        let mut image = block_image(Some((50.0, 50.0)));
        image.style.height = Some(25.0);
        let rect = image_box(image, 512.0);
        assert_eq!((rect.w, rect.h), (25.0, 25.0));
    }

    // Regression (NYT header): `max-width:600px` on a 1200x110 retina asset, no height. The
    // width clamps and the auto height must follow it down rather than stay at the natural 110.
    #[test]
    fn max_width_clamp_carries_an_auto_height_down_proportionally() {
        let mut image = block_image(Some((1200.0, 110.0)));
        image.style.max_width = Some(600.0);
        let rect = image_box(image, 640.0);
        assert_eq!((rect.w, rect.h), (600.0, 55.0));
    }

    // Regression (NYT footer "Zeta" / AdChoices logos): `width="150"` on a 300x30 image. These
    // were padded out to 140px tall, which is most of the "huge spacing between items".
    #[test]
    fn small_width_only_logo_does_not_reserve_a_placeholder_height_once_loaded() {
        let mut image = block_image(Some((300.0, 30.0)));
        image.style.width = Some(150.0);
        let rect = image_box(image, 600.0);
        assert_eq!((rect.w, rect.h), (150.0, 15.0));
    }

    #[test]
    fn unsized_image_uses_its_natural_size() {
        let rect = image_box(block_image(Some((320.0, 180.0))), 600.0);
        assert_eq!((rect.w, rect.h), (320.0, 180.0));
    }

    // Both dimensions specified is the one case a browser distorts rather than preserving the
    // ratio; matching it is what makes `object-fit: fill` the correct paint mode.
    #[test]
    fn fully_specified_image_keeps_the_senders_box() {
        let mut image = block_image(Some((1050.0, 700.0)));
        image.style.width = Some(200.0);
        image.style.height = Some(50.0);
        let rect = image_box(image, 600.0);
        assert_eq!((rect.w, rect.h), (200.0, 50.0));
    }

    #[test]
    fn wide_logo_without_height_uses_a_banner_aspect_ratio() {
        let mut image = element("img", vec![]);
        image.style.display = Display::Block;
        image.style.width = Some(600.0);
        image
            .attrs
            .insert("src".into(), "https://example.test/header-logo.png".into());

        let layout = layout(&[Node::Element(image)], 600.0, &Fake);
        assert!(matches!(
            layout.fragments.as_slice(),
            [Fragment::Image { rect, .. }] if *rect == Rect { x: 0.0, y: 0.0, w: 600.0, h: 72.0 }
        ));
        assert_eq!(layout.height, 72.0);
    }

    #[test]
    fn auto_table_honors_a_fixed_content_column() {
        let mut middle = element("td", vec![Node::Text("content".into())]);
        middle.style.width = Some(200.0);
        let mut row = element("tr", vec![]);
        row.children.push(Node::Element(element("td", vec![])));
        row.children.push(Node::Element(middle));
        row.children.push(Node::Element(element("td", vec![])));
        let mut table = element("table", vec![Node::Element(row)]);
        table.attrs.insert("width".into(), "auto".into());
        table.style.align = Align::Center;

        let layout = layout(&[Node::Element(table)], 400.0, &Fake);
        let (_, x, _, _) = layout.words().next().unwrap();
        assert_eq!(x, 100.0, "the fixed 200px column should be centered");
    }

    #[test]
    fn colspan_and_rowspan_place_each_cell_once() {
        let mut spanning = element("td", vec![Node::Text("wide".into())]);
        spanning.style.colspan = 2;
        let first = element(
            "tr",
            vec![
                Node::Element(spanning),
                Node::Element(element("td", vec![Node::Text("right".into())])),
            ],
        );
        let mut tall = element("td", vec![Node::Text("tall".into())]);
        tall.style.rowspan = 2;
        let second = element(
            "tr",
            vec![
                Node::Element(tall),
                Node::Element(element("td", vec![Node::Text("middle".into())])),
                Node::Element(element("td", vec![Node::Text("end".into())])),
            ],
        );
        let third = element(
            "tr",
            vec![
                Node::Element(element("td", vec![Node::Text("below".into())])),
                Node::Element(element("td", vec![Node::Text("last".into())])),
            ],
        );
        let table = element(
            "table",
            vec![
                Node::Element(first),
                Node::Element(second),
                Node::Element(third),
            ],
        );
        let result = layout(&[Node::Element(table)], 360.0, &Fake);
        let words: Vec<_> = result.words().map(|(word, _, _, _)| word).collect();
        assert_eq!(
            words,
            ["wide", "right", "tall", "middle", "end", "below", "last"]
        );
    }

    #[test]
    fn four_deep_nested_tables_do_not_duplicate_content() {
        let mut node = Node::Text("deep".into());
        for _ in 0..4 {
            node = Node::Element(element(
                "table",
                vec![Node::Element(element(
                    "tr",
                    vec![Node::Element(element("td", vec![node]))],
                ))],
            ));
        }
        let result = layout(&[node], 320.0, &Fake);
        assert_eq!(
            result
                .words()
                .map(|(word, _, _, _)| word)
                .collect::<Vec<_>>(),
            ["deep"]
        );
    }

    #[test]
    fn percentages_lists_and_link_targets_reach_the_display_list() {
        let mut block = element("div", vec![Node::Text("half".into())]);
        block.style.width_percent = Some(0.5);
        let mut link = element("a", vec![Node::Text("site".into())]);
        link.attrs
            .insert("href".into(), "https://example.com".into());
        let mut item = element("li", vec![Node::Text("one".into())]);
        item.style.list_style = ListStyle::Decimal;
        let mut list = element("ol", vec![Node::Element(item)]);
        list.style.list_style = ListStyle::Decimal;
        let result = layout(
            &[
                Node::Element(block),
                Node::Element(link),
                Node::Element(list),
            ],
            200.0,
            &Fake,
        );
        assert!(result.fragments.iter().any(|fragment| matches!(
            fragment,
            Fragment::Word { text, href: Some(target), .. }
                if text == "site" && target == "https://example.com"
        )));
        assert!(result.words().any(|(word, _, _, _)| word == "1."));
        let half_x = result
            .words()
            .find(|(word, _, _, _)| *word == "half")
            .unwrap()
            .1;
        assert!(half_x <= 100.0);
    }

    #[test]
    fn node_and_time_budgets_fail_closed() {
        let nodes = vec![Node::Text("a".into()), Node::Text("b".into())];
        assert!(matches!(
            layout_with_limits(
                &nodes,
                100.0,
                &Fake,
                LayoutLimits {
                    max_nodes: 1,
                    max_duration: Duration::from_secs(1)
                },
            ),
            Err(LayoutError::NodeBudget { nodes: 2, limit: 1 })
        ));
        assert!(matches!(
            layout_with_limits(
                &nodes,
                100.0,
                &Fake,
                LayoutLimits {
                    max_nodes: 10,
                    max_duration: Duration::ZERO
                },
            ),
            Err(LayoutError::TimeBudget)
        ));
    }

    #[test]
    fn decorated_inline_block_paints_a_content_sized_link_box() {
        let mut button = element("a", vec![Node::Text("Go now".into())]);
        button.style.display = Display::InlineBlock;
        button.style.background = Some([1, 2, 3, 255]);
        button.style.padding_left = 10.0;
        button.style.padding_right = 10.0;
        button
            .attrs
            .insert("href".into(), "https://example.com".into());
        let result = layout(&[Node::Element(button)], 300.0, &Fake);
        assert!(result.fragments.iter().any(|fragment| matches!(
            fragment,
            Fragment::Rect { rect, color, .. }
                if *color == [1, 2, 3, 255] && rect.w < 300.0
        )));
        assert!(result.fragments.iter().any(|fragment| matches!(
            fragment,
            Fragment::Word { href: Some(target), .. } if target == "https://example.com"
        )));
    }

    fn linked(tag_display: Display) -> Node {
        let mut image = element("img", vec![]);
        image.style.display = Display::Block;
        image.attrs.insert("src".into(), "cid:logo".into());
        image.attrs.insert("width".into(), "120".into());
        image.attrs.insert("height".into(), "40".into());
        let mut link = element("a", vec![]);
        link.style.display = tag_display;
        link.attrs
            .insert("href".into(), "https://shop.example".into());
        link.children.push(Node::Element(image));
        Node::Element(link)
    }

    // Regression (Samsung): `<a href><img style="display:block"></a>` — every logo, nav item and
    // banner in a marketing email — drew the image but dropped the link.
    #[test]
    fn a_block_image_inside_a_link_is_the_link() {
        for display in [Display::Inline, Display::Block] {
            let layout = layout(&[linked(display)], 600.0, &Fake);
            let hrefs: Vec<_> = layout
                .fragments
                .iter()
                .filter_map(|fragment| match fragment {
                    Fragment::Image { href, .. } => Some(href.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                hrefs,
                vec![Some("https://shop.example".to_string())],
                "{display:?}"
            );
        }
    }

    #[test]
    fn an_inline_image_inside_a_link_is_the_link_and_inner_links_win() {
        let mut image = element("img", vec![]);
        image.attrs.insert("src".into(), "cid:icon".into());
        image.attrs.insert("width".into(), "16".into());
        image.attrs.insert("height".into(), "16".into());
        let mut inner = element("a", vec![]);
        inner
            .attrs
            .insert("href".into(), "https://inner.example".into());
        inner.children.push(Node::Text("inner".into()));
        let mut outer = element("a", vec![]);
        outer.style.display = Display::Block;
        outer
            .attrs
            .insert("href".into(), "https://outer.example".into());
        outer.children.push(Node::Element(image));
        outer.children.push(Node::Element(inner));
        let layout = layout(&[Node::Element(outer)], 600.0, &Fake);
        let image_href = layout.fragments.iter().find_map(|fragment| match fragment {
            Fragment::Image { href, .. } => Some(href.clone()),
            _ => None,
        });
        assert_eq!(image_href, Some(Some("https://outer.example".into())));
        let word_href = layout.fragments.iter().find_map(|fragment| match fragment {
            Fragment::Word { text, href, .. } if text == "inner" => Some(href.clone()),
            _ => None,
        });
        assert_eq!(word_href, Some(Some("https://inner.example".into())));
    }

    #[test]
    fn a_radius_is_clamped_to_a_pill_and_percentages_resolve_on_the_short_side() {
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            w: 300.0,
            h: 50.0,
        };
        let mut style = Style::default();
        style.border_radius = 50.0;
        assert_eq!(resolve_radius(&style, rect), 25.0);
        style.border_radius = -50.0;
        assert_eq!(resolve_radius(&style, rect), 25.0);
        style.border_radius = 8.0;
        assert_eq!(resolve_radius(&style, rect), 8.0);
    }

    // The Slickdeals button: its border is its background colour, so only the rounded background
    // is drawn — no square-cornered strips over the pill.
    #[test]
    fn a_border_matching_the_background_is_not_drawn_again() {
        let mut style = Style::default();
        style.background = Some([0x14, 0x6f, 0xf5, 0xff]);
        style.border_top = Some(12.0);
        style.border_left = Some(23.0);
        style.border_colors = [Some([0x14, 0x6f, 0xf5, 0xff]); 4];
        let mut out = Vec::new();
        emit_border(
            &mut out,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 200.0,
                h: 40.0,
            },
            &style,
        );
        assert!(out.is_empty(), "{out:?}");
        // A different colour still draws, per side.
        style.border_colors[0] = Some([0, 0, 0, 0xff]);
        emit_border(
            &mut out,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 200.0,
                h: 40.0,
            },
            &style,
        );
        assert_eq!(out.len(), 1);
    }

    fn one_cell_table(text: &str, width: f32, align: Option<&str>) -> Node {
        let cell = element("td", vec![Node::Text(text.into())]);
        let row = element("tr", vec![Node::Element(cell)]);
        let mut table = element("table", vec![Node::Element(row)]);
        table.style.width = Some(width);
        if let Some(align) = align {
            table.attrs.insert("align".into(), align.into());
        }
        Node::Element(table)
    }

    fn x_of(layout: &Layout, word: &str) -> (f32, f32) {
        layout
            .words()
            .find(|(text, ..)| *text == word)
            .map(|(_, x, y, _)| (x, y))
            .unwrap()
    }

    // Regression (Slickdeals): an image column `<table align="left">` and the text table after
    // it sit side by side when they fit, as in Apple Mail — and stack when they do not.
    #[test]
    fn a_floated_table_and_the_table_after_it_share_a_row_when_they_fit() {
        let nodes = [
            one_cell_table("image", 200.0, Some("left")),
            one_cell_table("text", 300.0, None),
        ];
        let wide = layout(&nodes, 600.0, &Fake);
        let (image_x, image_y) = x_of(&wide, "image");
        let (text_x, text_y) = x_of(&wide, "text");
        assert_eq!(image_y, text_y, "same row");
        assert!(text_x >= image_x + 200.0, "text beside the image: {text_x}");

        let narrow = layout(&nodes, 400.0, &Fake);
        assert!(
            x_of(&narrow, "text").1 > x_of(&narrow, "image").1,
            "stacked when it cannot fit"
        );
    }

    #[test]
    fn a_right_floated_table_sits_at_the_right_edge() {
        let nodes = [
            one_cell_table("left", 100.0, Some("left")),
            one_cell_table("right", 100.0, Some("right")),
        ];
        let out = layout(&nodes, 600.0, &Fake);
        assert_eq!(x_of(&out, "left").1, x_of(&out, "right").1);
        assert!(x_of(&out, "right").0 >= 500.0, "{:?}", x_of(&out, "right"));
    }
}
