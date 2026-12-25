//! Pictures of attachments, for looking at an image or a PDF without another program
//! (backlogv2 S5.4).
//!
//! A PDF comes from a stranger, so it is drawn by a copy of Snail started for that one page,
//! which touches neither the store nor the network and is stopped when it takes too long. The
//! renderer is safe Rust; the separate process keeps a file made to exhaust it from taking the
//! app along.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

/// The command line of the copy that draws one page.
pub const RENDER_PDF: &str = "--render-pdf-page";
const MAX_PDF: usize = 100 * 1024 * 1024;
const PDF_TIME: Duration = Duration::from_secs(20);
/// Pixels across a drawn page, and the most down it.
const PAGE_WIDTH: f32 = 1400.0;
const PAGE_HEIGHT: f32 = 4000.0;
const MAX_IMAGE_SIDE: u32 = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Pdf,
}

/// What can be previewed, by declared type and, for the vague types some programs send, name.
pub fn kind(content_type: Option<&str>, name: &str) -> Option<Kind> {
    let declared = content_type.unwrap_or_default().to_ascii_lowercase();
    let extension = name.rsplit_once('.').map(|(_, end)| end.to_lowercase());
    let extension = extension.as_deref().unwrap_or_default();
    let vague = matches!(
        declared.as_str(),
        "" | "application/octet-stream" | "application/x-download"
    );
    if matches!(declared.as_str(), "application/pdf" | "application/x-pdf")
        || (vague && extension == "pdf")
    {
        Some(Kind::Pdf)
    } else if matches!(
        declared.as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp" | "image/bmp"
    ) || (vague && matches!(extension, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"))
    {
        Some(Kind::Image)
    } else {
        None
    }
}

/// One drawn page, or an image, as BGRA.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub pages: usize,
}

pub fn render(kind: Kind, bytes: &[u8], page: usize) -> Result<Picture> {
    match kind {
        Kind::Image => image_picture(bytes),
        Kind::Pdf => pdf_in_child(bytes, page),
    }
}

fn image_picture(bytes: &[u8]) -> Result<Picture> {
    use image::ImageDecoder as _;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(20_000);
    limits.max_image_height = Some(20_000);
    limits.max_alloc = Some(400 * 1024 * 1024);
    reader.limits(limits);
    let unreadable = "Snail can’t show this image.";
    let mut decoder = reader.into_decoder().context(unreadable)?;
    // Phones store photos sideways and say so in the file.
    let turn = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut picture = image::DynamicImage::from_decoder(decoder).context(unreadable)?;
    if picture.width() > MAX_IMAGE_SIDE || picture.height() > MAX_IMAGE_SIDE {
        picture = picture.thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE);
    }
    picture.apply_orientation(turn);
    let mut pixels = picture.to_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Picture {
        width: pixels.width(),
        height: pixels.height(),
        pixels: pixels.into_raw(),
        pages: 1,
    })
}

fn pdf_in_child(bytes: &[u8], page: usize) -> Result<Picture> {
    ensure!(
        bytes.len() <= MAX_PDF,
        "This PDF is too large to preview. Open it instead."
    );
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([RENDER_PDF, &page.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().context("no input pipe")?;
    let output = child.stdout.take().context("no output pipe")?;
    let answer = std::thread::scope(|scope| {
        // The copy may stop reading early; its answer says why.
        scope.spawn(move || input.write_all(bytes));
        let reader = scope.spawn(move || {
            let mut answer = Vec::new();
            output
                .take(64 * 1024 * 1024)
                .read_to_end(&mut answer)
                .map(|_| answer)
        });
        let started = Instant::now();
        while !reader.is_finished() {
            if started.elapsed() > PDF_TIME {
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        reader.join()
    });
    let finished = child.wait()?.success();
    let answer = answer.map_err(|_| anyhow::anyhow!("the preview stopped"))??;
    if !finished {
        bail!("Snail can’t show this PDF. Open it instead.");
    }
    read_answer(&answer)
}

fn read_answer(answer: &[u8]) -> Result<Picture> {
    let (head, pixels) = answer.split_at_checked(12).context("no preview")?;
    let number = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().expect("four bytes"));
    let (pages, width, height) = (number(0), number(4), number(8));
    ensure!(
        width > 0 && height > 0 && pixels.len() as u64 == u64::from(width) * u64::from(height) * 4,
        "the preview is incomplete"
    );
    Ok(Picture {
        width,
        height,
        pixels: pixels.to_vec(),
        pages: pages as usize,
    })
}

/// The copy's whole job: a PDF on standard input, one page's pixels on standard output. Returns
/// whether it worked.
pub fn render_pdf_command(page: &str) -> bool {
    let done = (|| {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(MAX_PDF as u64)
            .read_to_end(&mut bytes)?;
        let picture = pdf_page(bytes, page.parse()?)?;
        let mut out = std::io::stdout().lock();
        for number in [picture.pages as u32, picture.width, picture.height] {
            out.write_all(&number.to_le_bytes())?;
        }
        out.write_all(&picture.pixels)?;
        anyhow::Ok(out.flush()?)
    })();
    done.is_ok()
}

fn pdf_page(bytes: Vec<u8>, page: usize) -> Result<Picture> {
    use hayro::vello_cpu::color::palette::css::WHITE;
    use hayro::{PixmapSettings, RenderCache, RenderSettings, hayro_syntax::Pdf};

    let pdf = Pdf::new(bytes).map_err(|_| anyhow::anyhow!("not a readable PDF"))?;
    let pages = pdf.pages();
    let found = pages.get(page).context("no such page")?;
    let (width, height) = found.render_dimensions();
    ensure!(width >= 1.0 && height >= 1.0, "an empty page");
    let scale = (PAGE_WIDTH / width).min(PAGE_HEIGHT / height);
    let pixmap = hayro::render(
        found,
        &RenderCache::new(),
        &Default::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    let mut pixels = pixmap.data_as_u8_slice().to_vec();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Picture {
        width,
        height,
        pixels,
        pages: pages.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two pages, the first with a black square in its lower left quarter.
    fn pdf() -> Vec<u8> {
        let mut document = krilla::Document::new();
        for filled in [true, false] {
            let settings = krilla::page::PageSettings::from_wh(200.0, 100.0).unwrap();
            let mut page = document.start_page_with(settings);
            let mut surface = page.surface();
            if filled {
                let mut path = krilla::geom::PathBuilder::new();
                path.push_rect(krilla::geom::Rect::from_xywh(0.0, 50.0, 100.0, 50.0).unwrap());
                surface.draw_path(&path.finish().unwrap());
            }
            surface.finish();
            page.finish();
        }
        document.finish().unwrap()
    }

    #[test]
    fn a_pdf_page_is_drawn_to_fit() {
        let first = pdf_page(pdf(), 0).unwrap();
        assert_eq!((first.width, first.height, first.pages), (1400, 700, 2));
        let at = |x: usize, y: usize| &first.pixels[(y * 1400 + x) * 4..][..4];
        assert_eq!(at(100, 600), [0, 0, 0, 255]);
        assert_eq!(at(1000, 600), [255, 255, 255, 255]);
        assert_eq!(at(100, 100), [255, 255, 255, 255]);
        assert!(pdf_page(pdf(), 2).is_err());
        assert!(pdf_page(b"not a pdf".to_vec(), 0).is_err());
    }

    #[test]
    fn a_short_answer_is_refused() {
        let mut answer = Vec::new();
        for number in [1u32, 2, 1] {
            answer.extend(number.to_le_bytes());
        }
        answer.extend([1; 8]);
        assert_eq!(read_answer(&answer).unwrap().pixels.len(), 8);
        assert!(read_answer(&answer[..19]).is_err());
        assert!(read_answer(b"").is_err());
    }

    #[test]
    fn previews_go_by_type_and_then_by_name() {
        assert_eq!(kind(Some("application/pdf"), "x"), Some(Kind::Pdf));
        assert_eq!(
            kind(Some("application/octet-stream"), "A.PDF"),
            Some(Kind::Pdf)
        );
        assert_eq!(kind(None, "photo.jpeg"), Some(Kind::Image));
        assert_eq!(kind(Some("image/svg+xml"), "x.svg"), None);
        assert_eq!(kind(Some("text/html"), "x.pdf"), None);
    }
}
