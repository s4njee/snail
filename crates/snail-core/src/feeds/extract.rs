//! Full article extraction (backlog-rss R5.1, R5.4): the main content of an article's web page,
//! found with a Readability port, and whether what came back is the article or only a teaser.

use super::content;

/// Fewer words than this is an excerpt, a sign-in wall or a page with no article on it.
const TEASER_WORDS: usize = 120;
/// An extraction this close to the feed's own summary added nothing: a paywall preview.
const MIN_GAIN_WORDS: usize = 60;

/// What extraction found on a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extracted {
    /// The article's HTML, with relative links and images resolved against the page. Not yet
    /// sanitized: that happens when it is shown, as for every feed body.
    pub html: String,
    pub words: usize,
}

/// The main content of `page` (HTML fetched from `url`), or `None` when there is none.
pub fn extract(page: &str, url: &str) -> Option<Extracted> {
    let mut readability = dom_smoothie::Readability::new(page, Some(url), None).ok()?;
    let article = readability.parse().ok()?;
    let words = article.text_content.split_whitespace().count();
    if words == 0 {
        return None;
    }
    Some(Extracted {
        html: content::prepare_article_html(&article.content, Some(url)),
        words,
    })
}

/// Whether an extraction is only a teaser of the article (R5.4): too short to be one, or no
/// longer than the summary the feed already sent.
pub fn is_teaser(extracted_words: usize, summary_words: usize) -> bool {
    extracted_words < TEASER_WORDS || extracted_words < summary_words + MIN_GAIN_WORDS
}

/// Decode a page's bytes using the charset from `Content-Type` or the page's own `<meta>`, and
/// UTF-8 otherwise.
pub fn decode_page(bytes: &[u8], content_type: Option<&str>) -> String {
    let declared = content_type
        .and_then(charset_of)
        .or_else(|| meta_charset(&bytes[..bytes.len().min(4096)]));
    match declared.and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes())) {
        Some(encoding) if encoding != encoding_rs::UTF_8 => encoding.decode(bytes).0.into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn charset_of(content_type: &str) -> Option<String> {
    content_type.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"').to_ascii_lowercase())
    })
}

fn meta_charset(head: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    let at = head.find("charset=")? + "charset=".len();
    let value: String = head[at..]
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(paragraphs: usize) -> String {
        let body: String = (0..paragraphs)
            .map(|n| {
                format!(
                    "<p>Paragraph {n} of the article explains, at some length and with care, \
                     what happened and why it matters to the people it affects most.</p>"
                )
            })
            .collect();
        format!(
            "<html><head><title>A story</title></head><body>\
             <nav><a href=\"/\">Home</a><a href=\"/world\">World</a></nav>\
             <article><h1>A story</h1>{body}<img src=\"/pic.jpg\"></article>\
             <footer>Copyright</footer></body></html>"
        )
    }

    #[test]
    fn the_article_is_kept_and_the_page_furniture_dropped() {
        let extracted = extract(&page(12), "https://news.test/2026/story").unwrap();
        assert!(extracted.words > 200);
        assert!(extracted.html.contains("Paragraph 11"));
        assert!(!extracted.html.contains("Copyright"));
        assert!(
            extracted.html.contains("https://news.test/pic.jpg"),
            "{}",
            extracted.html
        );
        assert!(!is_teaser(extracted.words, 30));
    }

    #[test]
    fn a_sign_in_wall_or_a_repeat_of_the_summary_is_a_teaser() {
        assert!(is_teaser(8, 30));
        assert!(is_teaser(140, 100), "barely longer than the summary");
        assert!(!is_teaser(600, 40));
    }

    #[test]
    fn pages_decode_by_their_declared_charset() {
        let latin1 = b"<html><head><meta charset=\"iso-8859-1\"></head><body>caf\xe9</body></html>";
        assert!(decode_page(latin1, None).contains("café"));
        assert!(decode_page("café".as_bytes(), Some("text/html; charset=UTF-8")).contains("café"));
        assert!(decode_page(b"caf\xe9", Some("text/html; charset=windows-1252")).contains("café"));
    }
}
