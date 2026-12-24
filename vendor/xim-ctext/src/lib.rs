//! COMPOUND_TEXT, the format X input methods hand over text in. See README.md for why this is
//! here, and "Compound Text Encoding" in the X11 documentation for the format.

use encoding_rs::Encoding;

const UTF8_START: &[u8] = b"\x1B%G";
const UTF8_END: &[u8] = b"\x1B%@";
const ESC: u8 = 0x1B;

/// UTF-8 text inside the escapes that say so.
pub fn utf8_to_compound_text(text: &str) -> Vec<u8> {
    [UTF8_START, text.as_bytes(), UTF8_END].concat()
}

/// Kept for callers that handle one. Nothing here returns it.
#[derive(Debug, Clone)]
pub enum DecodeError {}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

impl std::error::Error for DecodeError {}

/// What the bytes of one half, 0x21-0x7E or 0xA0-0xFF, stand for at the moment.
#[derive(Clone, Copy)]
enum Set {
    Ascii,
    JisRoman,
    JisKatakana,
    Latin1,
    /// The right half of one of the ISO 8859 sets.
    Single(&'static Encoding),
    /// Two bytes a character. `lead` goes before both in the encoding.
    Double(&'static Encoding, Option<u8>),
    /// Known by its size only.
    Unknown(usize),
}

fn set(kind: &[u8], last: u8) -> Set {
    use encoding_rs as e;
    match (kind, last) {
        (b"(" | b")", b'B') => Set::Ascii,
        (b"(" | b")", b'J') => Set::JisRoman,
        (b"(" | b")", b'I') => Set::JisKatakana,
        (b"-", b'A') => Set::Latin1,
        (b"-", b'B') => Set::Single(e::ISO_8859_2),
        (b"-", b'C') => Set::Single(e::ISO_8859_3),
        (b"-", b'D') => Set::Single(e::ISO_8859_4),
        (b"-", b'F') => Set::Single(e::ISO_8859_7),
        (b"-", b'G') => Set::Single(e::ISO_8859_6),
        (b"-", b'H') => Set::Single(e::ISO_8859_8),
        (b"-", b'L') => Set::Single(e::ISO_8859_5),
        // From 0xA0 on these two are ISO 8859-9 and TIS-620.
        (b"-", b'M') => Set::Single(e::WINDOWS_1254),
        (b"-", b'T') => Set::Single(e::WINDOWS_874),
        (b"-", b'V') => Set::Single(e::ISO_8859_10),
        (b"-", b'Y') => Set::Single(e::ISO_8859_13),
        (b"-", b'_') => Set::Single(e::ISO_8859_14),
        (b"-", b'b') => Set::Single(e::ISO_8859_15),
        (b"-", b'f') => Set::Single(e::ISO_8859_16),
        (b"$" | b"$(" | b"$)", b'A') => Set::Double(e::GBK, None),
        (b"$" | b"$(" | b"$)", b'B') => Set::Double(e::EUC_JP, None),
        (b"$(" | b"$)", b'C') => Set::Double(e::EUC_KR, None),
        (b"$(" | b"$)", b'D') => Set::Double(e::EUC_JP, Some(0x8F)),
        (b"$" | b"$(" | b"$)", _) => Set::Unknown(2),
        _ => Set::Unknown(1),
    }
}

/// Decode what an input method sent. What cannot be read becomes U+FFFD; it is never an error.
pub fn compound_text_to_utf8(bytes: &[u8]) -> Result<String, DecodeError> {
    let mut out = String::new();
    let (mut left, mut right) = (Set::Ascii, Set::Latin1);
    let mut rest = bytes;
    while let Some(&byte) = rest.first() {
        if rest.starts_with(UTF8_START) {
            let text = &rest[UTF8_START.len()..];
            let end = find(text, UTF8_END);
            out.push_str(&String::from_utf8_lossy(&text[..end.unwrap_or(text.len())]));
            rest = end.map_or(&[], |end| &text[end + UTF8_END.len()..]);
        } else if byte == ESC {
            rest = escape(&rest[1..], &mut left, &mut right, &mut out);
        } else if byte == 0x9B {
            // The direction of the text, up to a "]". The letters are in reading order anyway.
            let end = rest.iter().position(|&byte| byte == b']');
            rest = end.map_or(&[], |end| &rest[end + 1..]);
        } else if byte <= 0x20 || byte == 0x7F {
            // Controls and the space are the same in every set.
            out.push(char::from(byte));
            rest = &rest[1..];
        } else {
            let half = if byte < 0x80 { left } else { right };
            rest = character(half, rest, &mut out);
        }
    }
    Ok(out)
}

fn find(bytes: &[u8], what: &[u8]) -> Option<usize> {
    bytes.windows(what.len()).position(|part| part == what)
}

/// Follow the escape sequence after an ESC, and return what comes after it.
fn escape<'a>(rest: &'a [u8], left: &mut Set, right: &mut Set, out: &mut String) -> &'a [u8] {
    // Intermediate bytes, then the final one that names the set.
    let count = rest
        .iter()
        .take_while(|byte| (0x20..0x30).contains(*byte))
        .count();
    let (kind, tail) = rest.split_at(count);
    let Some((&last, tail)) = tail.split_first() else {
        return &[];
    };
    match kind {
        b"%/" => return extended(tail, out),
        b"(" | b"$" | b"$(" => *left = set(kind, last),
        b")" | b"-" | b"$)" => *right = set(kind, last),
        _ => {}
    }
    tail
}

/// Text in an encoding given by name: two bytes of length, the name, an STX and the text.
fn extended<'a>(rest: &'a [u8], out: &mut String) -> &'a [u8] {
    let [high, low, tail @ ..] = rest else {
        return &[];
    };
    let length = usize::from(high & 0x7F) * 128 + usize::from(low & 0x7F);
    let (segment, tail) = tail.split_at(length.min(tail.len()));
    let split = segment.iter().position(|&byte| byte == 0x02);
    let (name, text) = segment.split_at(split.unwrap_or(0));
    // "big5-0" and "iso8859-15" in the names of X.
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    let label = name.strip_suffix("-0").unwrap_or(&name);
    match Encoding::for_label(label.as_bytes()) {
        Some(encoding) => {
            let text = text.get(1..).unwrap_or_default();
            out.push_str(&encoding.decode_without_bom_handling(text).0);
        }
        None => out.push(char::REPLACEMENT_CHARACTER),
    }
    tail
}

/// Read one character of `set` and return what comes after it.
fn character<'a>(set: Set, rest: &'a [u8], out: &mut String) -> &'a [u8] {
    let byte = rest[0];
    let mut taken = 1;
    match set {
        Set::Latin1 => out.push(char::from(byte | 0x80)),
        Set::Ascii => out.push(char::from(byte & 0x7F)),
        Set::JisRoman => out.push(match byte & 0x7F {
            0x5C => '¥',
            0x7E => '‾',
            byte => char::from(byte),
        }),
        Set::JisKatakana => out.push(
            char::from_u32(0xFF61 + u32::from(byte & 0x7F) - 0x21)
                .filter(|letter| *letter <= '\u{FF9F}')
                .unwrap_or(char::REPLACEMENT_CHARACTER),
        ),
        Set::Single(encoding) => {
            out.push_str(&encoding.decode_without_bom_handling(&[byte | 0x80]).0)
        }
        Set::Double(encoding, lead) => match rest.get(1) {
            Some(&second) if second & 0x7F > 0x20 => {
                taken = 2;
                let mut pair = [0; 3];
                let start = usize::from(lead.is_none());
                pair[0] = lead.unwrap_or_default();
                pair[1] = byte | 0x80;
                pair[2] = second | 0x80;
                out.push_str(&encoding.decode_without_bom_handling(&pair[start..]).0);
            }
            _ => out.push(char::REPLACEMENT_CHARACTER),
        },
        Set::Unknown(size) => {
            taken = size.min(rest.len());
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    &rest[taken..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &[u8]) -> String {
        compound_text_to_utf8(bytes).unwrap()
    }

    #[test]
    fn everything_xlib_writes_is_read_back() {
        for line in include_str!("xlib.tsv").lines() {
            let (text, hex) = line.split_once('\t').unwrap();
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect();
            assert_eq!(read(&bytes), text, "{hex}");
        }
    }

    #[test]
    fn our_own_text_comes_back() {
        assert_eq!(read(&utf8_to_compound_text("가나다 é")), "가나다 é");
        assert_eq!(read(b""), "");
    }

    #[test]
    fn a_named_encoding_is_read() {
        // Big5, as older traditional Chinese input methods send it.
        let mut bytes = b"\x1B%/2\x80\x8Bbig5-0\x02\xA7\x41\xA6\x6E".to_vec();
        bytes.extend_from_slice(b"ok");
        assert_eq!(read(&bytes), "你好ok");
    }

    #[test]
    fn nonsense_and_cut_off_text_never_panic() {
        let whole = b"a\x1B$(ADc\x1B%/2\x80\x8Bbig5-0\x02\xA7\x41\xA6\x6E\x1B%G\xE5\xA6\xB3\x1B%@\x9B1]\x1B-L\xBF";
        for end in 0..whole.len() {
            read(&whole[..end]);
            read(&whole[end..]);
        }
        let mut seed = 1u32;
        for _ in 0..20_000 {
            let bytes: Vec<u8> = (0..12)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let byte = (seed >> 24) as u8;
                    [ESC, b'%', b'$', b'(', b'/', byte, byte, byte][(seed >> 16) as usize % 8]
                })
                .collect();
            read(&bytes);
        }
    }
}
