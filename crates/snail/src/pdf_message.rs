//! Build a paginated PDF from the same sanitized display list that draws the mail reader.
use crate::crash::SpawnGuarded as _;
use snail_ui::words::tr;
use std::{collections::HashMap, path::Path, sync::LazyLock};

use anyhow::Result;
use gpui_kit::{App, Window};
use krilla::{
    Document,
    color::rgb,
    geom::{PathBuilder, Point, Rect, Size, Transform},
    image::Image,
    num::NormalizedF32,
    page::PageSettings,
    paint::{Fill, FillRule, Stroke},
    surface::Surface,
    text::{Font, TextDirection},
};
use snail_core::mime::{self, Body, ParsedMessage, Recipient};
use snail_ui::{
    html::FontSpec,
    layout::{self, Fragment},
};

const W: f32 = 612.;
const H: f32 = 792.;
const MARGIN: f32 = 44.;
const BODY_WIDTH: f32 = W - MARGIN * 2.;
const PAGE_BODY: f32 = H - MARGIN * 2.;
const LIMIT: usize = 500;
const SANS: &[u8] = include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf");
const BOLD: &[u8] = include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf");
static SYSTEM: LazyLock<fontdb::Database> = LazyLock::new(|| {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    db
});

pub fn render(raw: &[u8], window: &mut Window, cx: &mut App) -> Result<Vec<u8>> {
    let preference = crate::settings::body_preference(cx);
    let parsed = mime::parse_raw_with_preference(raw, preference)?;
    let doc = printable(&parsed);
    let display_images = crate::html_view::Images::from_message(raw);
    let view =
        crate::html_view::layout_for_paper(&doc, BODY_WIDTH, window, &display_images, false, cx)
            .map_err(|_| anyhow::anyhow!("The message is too complex to print."))?;
    let image_data = mime::inline_images(raw)
        .into_iter()
        .filter_map(|raw| {
            let bytes = raw.bytes;
            let bitmap = Image::from_png(bytes.clone().into(), true)
                .or_else(|_| Image::from_jpeg(bytes.clone().into(), true))
                .or_else(|_| Image::from_gif(bytes.clone().into(), true))
                .or_else(|_| Image::from_webp(bytes.into(), true))
                .ok()?;
            Some((raw.content_id, bitmap))
        })
        .collect();
    from_fragments(view.fragments(), view.height, &image_data)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn header_recipients(list: &[Recipient]) -> String {
    list.iter()
        .map(|item| {
            item.name.as_ref().map_or_else(
                || item.address.clone(),
                |name| format!("{name} <{}>", item.address),
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn printable(parsed: &ParsedMessage) -> snail_core::html::SanitizedDocument {
    let from = header_recipients(&[Recipient {
        name: parsed.from_name.clone(),
        address: parsed.from_addr.clone().unwrap_or_default(),
    }]);
    let date = parsed
        .date
        .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
        .map(|ts| {
            ts.with_timezone(&chrono::Local)
                .format("%a, %e %b %Y %H:%M %Z")
                .to_string()
        })
        .unwrap_or_default();
    let mut header = format!(
        "<div style='font-family: Arial; font-size: 11px; color: #222222'><h1 style='font-size: 21px; margin: 0px 0px 12px'>{}</h1>",
        escape(parsed.subject.as_deref().unwrap_or(tr("(No subject)")))
    );
    for (name, value) in [
        ("From", from),
        ("To", header_recipients(&parsed.to)),
        ("Cc", header_recipients(&parsed.cc)),
        ("Date", date),
    ] {
        if !value.is_empty() {
            header.push_str(&format!(
                "<p style='margin: 2px 0px'><b>{name}:</b> {}</p>",
                escape(&value)
            ));
        }
    }
    header.push_str("</div><hr><div style='height: 12px'></div>");
    let mut header = crate::html_view::prepare_document(&header);
    let body = match &parsed.body {
        Body::Html(html) => crate::html_view::prepare_document(html),
        Body::Text(text) => {
            let escaped = escape(text).replace("\r\n", "\n").replace('\n', "<br>");
            crate::html_view::prepare_document(&format!(
                "<div style='font-family: Arial; font-size: 12px'>{escaped}</div>"
            ))
        }
        Body::None => crate::html_view::prepare_document(""),
    };
    header.node_count += body.node_count;
    header.roots.extend(body.roots);
    header.stylesheet = body.stylesheet;
    header.remote_resources = body.remote_resources;
    header
}

fn fill(color: [u8; 4]) -> Fill {
    Fill {
        paint: rgb::Color::new(color[0], color[1], color[2]).into(),
        opacity: NormalizedF32::new(color[3] as f32 / 255.).unwrap_or(NormalizedF32::ONE),
        ..Default::default()
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Option<krilla::geom::Path> {
    let mut builder = PathBuilder::new();
    builder.push_rect(Rect::from_xywh(x, y, w, h)?);
    builder.finish()
}

struct FontCache {
    map: HashMap<(String, bool, bool), Font>,
    sans: Font,
    bold: Font,
}

impl FontCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            sans: Font::new(SANS.to_vec().into(), 0).unwrap(),
            bold: Font::new(BOLD.to_vec().into(), 0).unwrap(),
        }
    }

    fn font(&mut self, spec: &FontSpec, text: &str) -> Font {
        let family = spec.family.as_deref().unwrap_or("Arial");
        let right_to_left = snail_ui::html::first_strong_is_rtl(text) == Some(true);
        let alternate = right_to_left || text.chars().any(|c| (c as u32) >= 0x2e80);
        let key = (
            if right_to_left {
                // Hebrew and Arabic are rarely in one font.
                let arabic = text.chars().any(|c| matches!(c as u32, 0x0600..=0x08ff));
                format!("{family}:{}", if arabic { "arabic" } else { "hebrew" })
            } else if alternate {
                format!("{family}:wide")
            } else {
                family.into()
            },
            spec.bold,
            spec.italic,
        );
        let default = if spec.bold { &self.bold } else { &self.sans };
        self.map
            .entry(key)
            .or_insert_with(|| {
                let names = if right_to_left {
                    vec![
                        family,
                        "Arial",
                        "Arial Hebrew",
                        "Geeza Pro",
                        "Segoe UI",
                        "Noto Sans Hebrew",
                        "Noto Sans Arabic",
                        "DejaVu Sans",
                    ]
                } else if alternate {
                    vec![
                        "Noto Sans CJK SC",
                        "PingFang SC",
                        "Microsoft YaHei",
                        "Arial Unicode MS",
                        "Noto Sans CJK JP",
                        family,
                    ]
                } else {
                    vec![family]
                };
                for name in names {
                    let id = SYSTEM.query(&fontdb::Query {
                        families: &[fontdb::Family::Name(name)],
                        weight: if spec.bold {
                            fontdb::Weight::BOLD
                        } else {
                            fontdb::Weight::NORMAL
                        },
                        style: if spec.italic {
                            fontdb::Style::Italic
                        } else {
                            fontdb::Style::Normal
                        },
                        ..Default::default()
                    });
                    let Some(id) = id else {
                        continue;
                    };
                    let found = SYSTEM
                        .with_face_data(id, |data, index| {
                            let face = ttf_parser::Face::parse(data, index).ok()?;
                            if alternate
                                && !text
                                    .chars()
                                    .all(|c| c.is_whitespace() || face.glyph_index(c).is_some())
                            {
                                return None;
                            }
                            Font::new(data.to_vec().into(), index)
                        })
                        .flatten();
                    if let Some(font) = found {
                        return font;
                    }
                }
                default.clone()
            })
            .clone()
    }
}

fn bounds(fragment: &Fragment) -> (f32, f32) {
    match fragment {
        Fragment::Word { y, font, .. } => (*y, *y + layout::line_height(font)),
        Fragment::Image { rect, .. }
        | Fragment::Rect { rect, .. }
        | Fragment::Border { rect, .. } => (rect.y, rect.y + rect.h),
    }
}

fn from_fragments(
    fragments: &[Fragment],
    height: f32,
    images: &HashMap<String, Image>,
) -> Result<Vec<u8>> {
    anyhow::ensure!(height.is_finite() && height >= 0., "Invalid page height");
    let mut doc = Document::new();
    let mut start = 0.;
    let mut pages = 0;
    let settings = PageSettings::from_wh(W, H).unwrap();
    let clip = rect(MARGIN, MARGIN, BODY_WIDTH, PAGE_BODY).unwrap();
    let mut fonts = FontCache::new();
    loop {
        pages += 1;
        anyhow::ensure!(pages <= LIMIT, "The message exceeds 500 printed pages.");
        let nominal_end = start + PAGE_BODY;
        let end = fragments
            .iter()
            .filter_map(|fragment| {
                if !matches!(fragment, Fragment::Word { .. }) {
                    return None;
                }
                let (top, bottom) = bounds(fragment);
                (top > nominal_end - 38. && top < nominal_end && bottom > nominal_end)
                    .then_some(top)
            })
            .fold(nominal_end, f32::min)
            .max(start + 1.);
        let mut page = doc.start_page_with(settings.clone());
        let mut surface = page.surface();
        surface.push_clip_path(&clip, &FillRule::NonZero);
        surface.push_transform(&Transform::from_translate(MARGIN, MARGIN - start));
        // Clip at the chosen line break, not only at the bottom margin.
        let page_clip = rect(0., start, BODY_WIDTH, end - start).unwrap();
        surface.push_clip_path(&page_clip, &FillRule::NonZero);
        for fragment in fragments {
            let (top, bottom) = bounds(fragment);
            if top >= end || bottom <= start {
                continue;
            }
            draw_fragment(fragment, &mut surface, &mut fonts, images);
        }
        surface.pop();
        surface.pop();
        surface.pop();
        surface.finish();
        page.finish();
        if end >= height {
            break;
        }
        start = end;
    }
    doc.finish().map_err(|error| anyhow::anyhow!("{error:?}"))
}

/// Layout marks a bracket in right-to-left text with direction marks, for a text system to mirror
/// it. Fonts for Hebrew often have no brackets, so print the mirror image itself, in the
/// message's own font.
fn drawn_bracket(text: &str) -> Option<char> {
    let mut marked = text
        .strip_prefix('\u{200F}')?
        .strip_suffix('\u{200F}')?
        .chars();
    let mirrored = match marked.next()? {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        '‹' => '›',
        '›' => '‹',
        '≤' => '≥',
        '≥' => '≤',
        _ => return None,
    };
    marked.next().is_none().then_some(mirrored)
}

fn draw_fragment(
    fragment: &Fragment,
    surface: &mut Surface<'_>,
    fonts: &mut FontCache,
    images: &HashMap<String, Image>,
) {
    surface.set_fill(None);
    surface.set_stroke(None);
    match fragment {
        Fragment::Rect { rect: r, color, .. } => {
            if let Some(path) = rect(r.x, r.y, r.w, r.h) {
                surface.set_fill(Some(fill(*color)));
                surface.draw_path(&path);
            }
        }
        Fragment::Border {
            rect: r,
            color,
            width,
            ..
        } => {
            if let Some(path) = rect(r.x, r.y, r.w, r.h) {
                let color = fill(*color);
                surface.set_stroke(Some(Stroke {
                    paint: color.paint,
                    opacity: color.opacity,
                    width: *width,
                    ..Default::default()
                }));
                surface.draw_path(&path);
            }
        }
        Fragment::Word {
            x,
            y,
            text,
            font,
            color,
            space_after,
            ..
        } => {
            let line = layout::line_height(font);
            let baseline = y + (line - font.size) * 0.5 + font.size * 0.82;
            let text = if *space_after {
                format!("{text} ")
            } else {
                drawn_bracket(text).map_or_else(|| text.clone(), String::from)
            };
            surface.set_fill(Some(fill(*color)));
            surface.draw_text(
                Point::from_xy(*x, baseline),
                fonts.font(font, &text),
                font.size,
                &text,
                false,
                TextDirection::Auto,
            );
        }
        Fragment::Image { rect: r, src, .. } => {
            let key = src
                .strip_prefix("cid:")
                .unwrap_or(src)
                .trim_matches(['<', '>']);
            let Some(image) = images.get(key) else {
                return;
            };
            let Some(size) = Size::from_wh(r.w, r.h) else {
                return;
            };
            surface.push_transform(&Transform::from_translate(r.x, r.y));
            surface.draw_image(image.clone(), size);
            surface.pop();
        }
    }
}

#[cfg(target_os = "macos")]
pub fn print(path: &Path, cx: &mut App) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSString, NSURL};
    #[link(name = "PDFKit", kind = "framework")]
    unsafe extern "C" {}
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let printed = (|| unsafe {
        let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class!(PDFDocument), alloc];
        let doc: Option<objc2::rc::Retained<AnyObject>> = msg_send![allocated, initWithURL: &*url];
        let print_info: *mut AnyObject = msg_send![class!(NSPrintInfo), sharedPrintInfo];
        let doc = doc?;
        let operation: Option<objc2::rc::Retained<AnyObject>> = msg_send![&*doc, printOperationForPrintInfo: print_info, scalingMode: 1isize, autoRotate: true];
        let operation = operation?;
        let _: () = msg_send![&*operation, setShowsPrintPanel: true];
        let _: bool = msg_send![&*operation, runOperation];
        Some(())
    })();
    if printed.is_none() {
        cx.open_with_system(path);
    }
}

#[cfg(target_os = "linux")]
pub fn print(path: &Path, cx: &mut App) {
    use ashpd::desktop::print::{PreparePrintOptions, PrintOptions, PrintProxy};
    use std::os::fd::AsFd;
    let path = path.to_path_buf();
    let task_path = path.clone();
    let task = cx.background_executor().spawn_guarded(async move {
        let file = std::fs::File::open(task_path)?;
        let proxy = PrintProxy::new().await?;
        let dialog = proxy
            .prepare_print(
                None,
                "Print message",
                Default::default(),
                Default::default(),
                PreparePrintOptions::default().set_modal(true),
            )
            .await?;
        let Ok(approved) = dialog.response() else {
            return Ok::<_, anyhow::Error>(());
        };
        proxy
            .print(
                None,
                "Snail message",
                &file.as_fd(),
                PrintOptions::default()
                    .set_token(approved.token)
                    .set_modal(true),
            )
            .await?;
        Ok(())
    });
    cx.spawn(async move |cx| {
        if let Err(error) = task.await {
            log::debug!("Print portal unavailable: {error:#}");
            cx.update(|cx| cx.open_with_system(&path));
        }
    })
    .detach();
}

#[cfg(target_os = "windows")]
pub fn print(path: &Path, cx: &mut App) {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let path_wide = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let verb = "print\0".encode_utf16().collect::<Vec<_>>();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            path_wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        cx.open_with_system(path);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn print(path: &Path, cx: &mut App) {
    cx.open_with_system(path);
}

#[cfg(test)]
mod tests {
    use super::{BODY_WIDTH, FontSpec, Fragment, from_fragments};
    use snail_ui::layout::Rect;

    #[test]
    fn paginated_pdf_embeds_text_and_draws_rules() {
        let font = FontSpec {
            family: None,
            size: 18.,
            bold: false,
            italic: false,
            line_height: Some(24.),
        };
        let foreground = [32, 32, 32, 255];
        let word = |text: &str, y| Fragment::Word {
            x: 1.,
            y,
            text: text.into(),
            font: font.clone(),
            color: foreground,
            underline: false,
            strike: false,
            href: None,
            space_after: false,
        };
        let fragments = vec![
            word("Print sample - Café", 10.),
            word("From: writer@example.test", 43.),
            Fragment::Rect {
                rect: Rect {
                    x: 0.,
                    y: 75.,
                    w: BODY_WIDTH,
                    h: 1.,
                },
                color: foreground,
                radius: 0.,
            },
            word("First page contains the message body.", 104.),
            word("שלום", 140.),
            word("\u{200F}(\u{200F}", 170.),
            word("مرحبا", 200.),
            word("Second page retains the final paragraph.", 740.),
        ];
        let pdf = from_fragments(&fragments, 790., &Default::default()).unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
        assert!(
            pdf.windows(b"/Count 2".len())
                .any(|value| value == b"/Count 2")
        );
        if let Some(path) = std::env::var_os("SNAIL_TEST_MAIL_PDF") {
            std::fs::write(path, pdf).unwrap();
        }
    }
}
