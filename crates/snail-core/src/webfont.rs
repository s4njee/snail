//! Web fonts from a message's `@font-face` rules.
//!
//! A font's `src` is a remote URL, so it is fetched only when the reader unblocks remote content
//! for the message, exactly like an image: fetching it tells the sender the message was opened.
//! This module is the untrusted-bytes half of that. It parses the rules, decodes WOFF and WOFF2
//! into plain sfnt data, and **renames** every face before the platform sees it.
//!
//! Registering a font is process-wide. Without the rename, a message could ship a face whose
//! internal family is the UI font (or `Helvetica`) and change how Snail itself, and every other
//! message, draws text. Each face is instead registered under a private family, `SnailWeb …`,
//! derived from the declaring family and the URLs of its faces; the renderer maps the family the
//! stylesheet names to that alias only for the message that declared it.

use sha2::{Digest, Sha256};

use crate::html::{REMOTE_TOKEN_PREFIX, SanitizedDocument};

/// A compressed or decoded font larger than this is refused. Real email faces are 20–200 KB.
pub const MAX_FONT_BYTES: usize = 8 * 1024 * 1024;

/// One `@font-face` rule with at least one fetchable source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFace {
    /// The family the stylesheet declares, unquoted, as written.
    pub family: String,
    pub weight: u16,
    pub italic: bool,
    /// The `url(...)` values of `src`, in order of preference.
    pub sources: Vec<String>,
}

/// Every `@font-face` rule in `css` that names a family and at least one `url()` source.
pub fn parse_font_faces(css: &str) -> Vec<FontFace> {
    let lower = css.to_ascii_lowercase();
    let mut faces = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find("@font-face") {
        let start = cursor + relative;
        let Some(open) = lower[start..].find('{').map(|offset| start + offset) else {
            break;
        };
        let Some(close) = lower[open..].find('}').map(|offset| open + offset) else {
            break;
        };
        cursor = close + 1;
        if let Some(face) = parse_face(&css[open + 1..close]) {
            faces.push(face);
        }
    }
    faces
}

fn parse_face(body: &str) -> Option<FontFace> {
    let mut family = None;
    let mut weight = 400;
    let mut italic = false;
    let mut sources = Vec::new();
    for declaration in split_top_level(body, ';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "font-family" => {
                let unquoted = unquote(value).trim();
                if !unquoted.is_empty() {
                    family = Some(unquoted.to_string());
                }
            }
            "font-weight" => weight = parse_weight(value),
            "font-style" => {
                let value = value.to_ascii_lowercase();
                italic = value.starts_with("italic") || value.starts_with("oblique");
            }
            "src" => {
                for source in split_top_level(value, ',') {
                    if let Some(url) = url_value(source) {
                        sources.push(url.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let family = family?;
    (!sources.is_empty()).then_some(FontFace {
        family,
        weight,
        italic,
        sources,
    })
}

/// `bold` → 700, `450` → 450, and the first value of a variable font's `100 900` range.
fn parse_weight(value: &str) -> u16 {
    let first = value.split_whitespace().next().unwrap_or("");
    match first.to_ascii_lowercase().as_str() {
        "bold" | "bolder" => 700,
        "normal" | "lighter" => 400,
        number => number
            .parse::<f32>()
            .ok()
            .map(|weight| weight.clamp(1.0, 1000.0) as u16)
            .unwrap_or(400),
    }
}

fn url_value(source: &str) -> Option<&str> {
    let lower = source.to_ascii_lowercase();
    let start = lower.find("url(")? + 4;
    let end = start + lower[start..].find(')')?;
    let value = unquote(source[start..end].trim()).trim();
    (!value.is_empty()).then_some(value)
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

/// Split on `separator` outside quotes and parentheses, so `url('a;b')` stays whole.
fn split_top_level(input: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (index, character) in input.char_indices() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, _) if character == separator && depth == 0 => {
                parts.push(&input[start..index]);
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

/// One face to fetch for a message: its sources as (remote token, URL) in order of preference,
/// the family its stylesheet uses, and the private family it is registered under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontRequest {
    pub sources: Vec<(String, String)>,
    pub family: String,
    pub alias: String,
}

/// The faces `document` declares whose sources are remote (and so were rewritten to tokens by
/// the sanitizer). Local `local()` sources and `data:` URLs are ignored.
pub fn font_requests(document: &SanitizedDocument) -> Vec<FontRequest> {
    let url_of = |token: &str| {
        document
            .remote_resources
            .iter()
            .find(|resource| resource.token == token)
            .map(|resource| resource.url.clone())
    };
    let faces: Vec<(FontFace, Vec<(String, String)>)> = parse_font_faces(&document.stylesheet)
        .into_iter()
        .filter_map(|face| {
            let sources: Vec<(String, String)> = face
                .sources
                .iter()
                .filter(|source| source.starts_with(REMOTE_TOKEN_PREFIX))
                .filter_map(|token| Some((token.clone(), url_of(token)?)))
                .collect();
            (!sources.is_empty()).then_some((face, sources))
        })
        .collect();
    faces
        .iter()
        .map(|(face, sources)| {
            let family_urls: Vec<&str> = faces
                .iter()
                .filter(|(other, _)| other.family.eq_ignore_ascii_case(&face.family))
                .flat_map(|(_, sources)| sources.iter().map(|(_, url)| url.as_str()))
                .collect();
            FontRequest {
                sources: sources.clone(),
                family: face.family.clone(),
                alias: alias_family(&face.family, &family_urls),
            }
        })
        .collect()
}

/// The private family a message's `family` is registered under. It depends on the family and on
/// the URLs of all of its faces, so two messages that both declare `Brand Sans` with different
/// files never share (or overwrite) each other's faces, while reopening a message reuses them.
pub fn alias_family(family: &str, sources: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(family.to_lowercase().as_bytes());
    let mut sources = sources.to_vec();
    sources.sort_unstable();
    for source in sources {
        hasher.update([0]);
        hasher.update(source.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest[..6].iter().map(|byte| format!("{byte:02x}")).collect();
    format!("SnailWeb {hex}")
}

/// Decode `bytes` (WOFF2, WOFF, TrueType or OpenType) and rename it to `alias`. `None` for
/// anything that is not a single, parseable font.
pub fn prepare(bytes: &[u8], alias: &str) -> Option<Vec<u8>> {
    if bytes.len() > MAX_FONT_BYTES {
        return None;
    }
    let sfnt = match bytes.get(..4)? {
        b"wOF2" => wuff::decompress_woff2(bytes).ok()?,
        b"wOFF" => wuff::decompress_woff1(bytes).ok()?,
        [0, 1, 0, 0] | b"OTTO" | b"true" => bytes.to_vec(),
        _ => return None,
    };
    if sfnt.len() > MAX_FONT_BYTES {
        return None;
    }
    // Refuse anything ttf-parser cannot read before the platform's own parser sees it.
    let face = ttf_parser::Face::parse(&sfnt, 0).ok()?;
    let subfamily = if face.is_bold() && face.is_italic() {
        "Bold Italic"
    } else if face.is_bold() {
        "Bold"
    } else if face.is_italic() {
        "Italic"
    } else {
        "Regular"
    };
    let weight = face.weight().to_number();
    let italic = face.is_italic();
    let postscript = format!(
        "{}-{weight}{}",
        alias.replace(' ', ""),
        if italic { "i" } else { "" }
    );
    let renamed = replace_name_table(&sfnt, &name_table(alias, subfamily, &postscript))?;
    ttf_parser::Face::parse(&renamed, 0).ok()?;
    Some(renamed)
}

/// A `name` table (format 0) with Windows Unicode records for the naming IDs the platform matches
/// on: family (1, 16), subfamily (2, 17), full name (4) and PostScript name (6).
fn name_table(family: &str, subfamily: &str, postscript: &str) -> Vec<u8> {
    let full = format!("{family} {subfamily}");
    let records: [(u16, &str); 6] = [
        (1, family),
        (2, subfamily),
        (4, &full),
        (6, postscript),
        (16, family),
        (17, subfamily),
    ];
    let encoded: Vec<Vec<u8>> = records
        .iter()
        .map(|(_, value)| {
            value
                .encode_utf16()
                .flat_map(|unit| unit.to_be_bytes())
                .collect()
        })
        .collect();
    let header = 6 + 12 * records.len();
    let mut table = Vec::new();
    table.extend(0u16.to_be_bytes());
    table.extend((records.len() as u16).to_be_bytes());
    table.extend((header as u16).to_be_bytes());
    let mut offset = 0usize;
    for ((id, _), bytes) in records.iter().zip(&encoded) {
        for field in [3u16, 1, 0x0409, *id, bytes.len() as u16, offset as u16] {
            table.extend(field.to_be_bytes());
        }
        offset += bytes.len();
    }
    for bytes in &encoded {
        table.extend(bytes);
    }
    table
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// Rebuild an sfnt with its `name` table replaced (or added), every other table byte-for-byte,
/// four-byte aligned, with fresh checksums and `head.checkSumAdjustment`.
fn replace_name_table(font: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    let version = read_u32(font, 0)?;
    let count = read_u16(font, 4)? as usize;
    let mut tables: Vec<([u8; 4], &[u8])> = Vec::with_capacity(count + 1);
    for index in 0..count {
        let record = 12 + index * 16;
        let tag: [u8; 4] = font.get(record..record + 4)?.try_into().ok()?;
        let offset = read_u32(font, record + 8)? as usize;
        let length = read_u32(font, record + 12)? as usize;
        let data = font.get(offset..offset.checked_add(length)?)?;
        if &tag != b"name" {
            tables.push((tag, data));
        }
    }
    tables.push((*b"name", name));
    tables.sort_by_key(|(tag, _)| *tag);

    let count = tables.len();
    let power = 1usize << (usize::BITS - 1 - count.leading_zeros());
    let mut out = Vec::new();
    out.extend(version.to_be_bytes());
    out.extend((count as u16).to_be_bytes());
    out.extend(((power * 16) as u16).to_be_bytes());
    out.extend((power.trailing_zeros() as u16).to_be_bytes());
    out.extend(((count * 16 - power * 16) as u16).to_be_bytes());
    let mut offset = 12 + count * 16;
    let mut head_offset = None;
    for (tag, data) in &tables {
        let mut sum_input = data.to_vec();
        if tag == b"head" {
            head_offset = Some(offset);
            // The checksum of `head` is taken with its adjustment field zeroed.
            sum_input.get_mut(8..12)?.fill(0);
        }
        out.extend(tag);
        out.extend(checksum(&sum_input).to_be_bytes());
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (tag, data) in &tables {
        let start = out.len();
        out.extend(*data);
        if tag == b"head" {
            out.get_mut(start + 8..start + 12)?.fill(0);
        }
        out.resize(out.len().next_multiple_of(4), 0);
    }
    if let Some(head) = head_offset {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out.get_mut(head + 8..head + 12)?
            .copy_from_slice(&adjustment.to_be_bytes());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPOTIFY: &str = "
      @font-face {
        font-family: SpotifyMixUI;
        font-weight: 700;
        font-display: swap;
        src: url('snail-remote:3')
          format('woff2');
      }
      @font-face {
        font-family: \"Spotify Mix UI Title\";
        font-weight: 800;
        font-style: italic;
        src: local('x'), url(snail-remote:5) format('woff2'), url(\"snail-remote:6\");
      }
      @font-face { font-family: NoSource; font-weight: 400; }
      .x { color: red }";

    #[test]
    fn font_face_rules_are_parsed_with_their_sources() {
        let faces = parse_font_faces(SPOTIFY);
        assert_eq!(
            faces,
            vec![
                FontFace {
                    family: "SpotifyMixUI".into(),
                    weight: 700,
                    italic: false,
                    sources: vec!["snail-remote:3".into()],
                },
                FontFace {
                    family: "Spotify Mix UI Title".into(),
                    weight: 800,
                    italic: true,
                    sources: vec!["snail-remote:5".into(), "snail-remote:6".into()],
                },
            ]
        );
    }

    #[test]
    fn requests_share_one_alias_per_family_and_only_use_remote_sources() {
        let document = crate::html::sanitize_document(
            "<html><head><style>
              @font-face { font-family: Brand; font-weight: 400;
                           src: url('https://cdn.test/brand-regular.woff2') format('woff2'); }
              @font-face { font-family: Brand; font-weight: 700;
                           src: url('https://cdn.test/brand-bold.woff2') format('woff2'); }
              @font-face { font-family: Local; src: local('Helvetica'); }
              p { font-family: Brand, Helvetica }
            </style></head><body><p>Hello</p></body></html>",
        );
        let requests = font_requests(&document);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].alias, requests[1].alias);
        assert_eq!(requests[0].family, "Brand");
        assert!(requests[0].sources[0].0.starts_with(REMOTE_TOKEN_PREFIX));
        assert_eq!(requests[1].sources[0].1, "https://cdn.test/brand-bold.woff2");
    }

    #[test]
    fn weights_accept_keywords_numbers_and_ranges() {
        assert_eq!(parse_weight("bold"), 700);
        assert_eq!(parse_weight("normal"), 400);
        assert_eq!(parse_weight("450"), 450);
        assert_eq!(parse_weight("100 900"), 100);
        assert_eq!(parse_weight("nonsense"), 400);
    }

    #[test]
    fn aliases_are_private_stable_and_distinct_per_source() {
        let a = alias_family("Brand", &["https://a/x.woff2", "https://a/y.woff2"]);
        assert!(a.starts_with("SnailWeb "));
        assert_eq!(
            a,
            alias_family("brand", &["https://a/y.woff2", "https://a/x.woff2"])
        );
        assert_ne!(a, alias_family("Brand", &["https://b/x.woff2"]));
    }

    #[test]
    fn non_fonts_are_refused() {
        assert!(prepare(b"GIF89a....", "SnailWeb 00").is_none());
        assert!(prepare(b"wOF2 truncated", "SnailWeb 00").is_none());
        assert!(prepare(&[0, 1, 0, 0, 0, 0], "SnailWeb 00").is_none());
    }

    /// Decode whatever WOFF/WOFF2 files are named in `SNAIL_WEBFONT_SAMPLES` (comma-separated).
    /// Opt-in, because web fonts are not checked in.
    #[test]
    fn sample_web_fonts_decode_and_rename() {
        let Ok(list) = std::env::var("SNAIL_WEBFONT_SAMPLES") else {
            return;
        };
        for path in list.split(',') {
            let bytes = std::fs::read(path).unwrap();
            let renamed = prepare(&bytes, "SnailWeb 0123456789ab")
                .unwrap_or_else(|| panic!("{path} did not decode"));
            let face = ttf_parser::Face::parse(&renamed, 0).unwrap();
            assert!(face.number_of_glyphs() > 10, "{path}");
            assert_eq!(checksum(&renamed), 0xB1B0_AFBA, "{path}");
        }
    }

    /// A system font is renamed, stays parseable, and keeps every other table unchanged.
    #[test]
    fn a_real_face_is_renamed_and_otherwise_untouched() {
        let candidates = [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "C:\\Windows\\Fonts\\arial.ttf",
        ];
        let Some(original) = candidates.iter().find_map(|path| std::fs::read(path).ok()) else {
            return;
        };
        let renamed = prepare(&original, "SnailWeb 0123456789ab").expect("renamed");
        let face = ttf_parser::Face::parse(&renamed, 0).unwrap();
        let family = face
            .names()
            .into_iter()
            .find(|name| name.name_id == ttf_parser::name_id::FAMILY && name.is_unicode())
            .and_then(|name| name.to_string());
        assert_eq!(family.as_deref(), Some("SnailWeb 0123456789ab"));
        let before = ttf_parser::Face::parse(&original, 0).unwrap();
        assert_eq!(face.number_of_glyphs(), before.number_of_glyphs());
        assert_eq!(face.units_per_em(), before.units_per_em());
        assert_eq!(face.ascender(), before.ascender());
        // The whole-font checksum invariant holds after the rewrite.
        assert_eq!(checksum(&renamed), 0xB1B0_AFBA);
    }
}
