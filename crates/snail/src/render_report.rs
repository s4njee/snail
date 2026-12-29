//! `snail render-report` (backlogv2 S5.2): how much of the stored mail the HTML renderer shows the
//! way its sender meant.
//!
//! ```text
//! snail render-report [--limit <messages> | --all] [--account <address>]
//!                     [--since <date>] [--until <date>] [--width <px>]
//!                     [--examples <count>] [--json <file>]
//! snail render-report --eml <dir> [--width <px>] [--examples <count>] [--json <file>]
//! ```
//!
//! It reads the mail already on this machine and changes nothing. The report holds counts only;
//! `--examples` adds the local ids (or file names) of a few messages for each finding, never who
//! they are from or what they say.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail, ensure};
use serde::Serialize;
use snail_core::html::{HtmlNode, SanitizedDocument};
use snail_core::mime::{self, Body};
use snail_core::store::{ExportFilter, Store};
use snail_ui::html::{FontSpec, parse_color, parse_length};
use snail_ui::layout::{self, LayoutError, TextMeasure};

use crate::archive_cli::{account_id, day_start};
use crate::html_view::{self, Declared};

const USAGE: &str = "usage: snail render-report [--limit <messages> | --all] [--account <address>] \
                     [--since YYYY-MM-DD] [--until YYYY-MM-DD] [--eml <dir>] [--width <px>] \
                     [--examples <count>] [--json <file>]";

/// Messages read unless told otherwise, spread evenly over time. Enough to put every percentage
/// within about one point.
const DEFAULT_SAMPLE: usize = 20_000;

/// CSS the renderer does nothing with, kept through sanitizing so it can be counted.
const MEASURED: &[&str] = &[
    "position",
    "flex-direction",
    "transform",
    "column-count",
    "columns",
    "text-transform",
    "letter-spacing",
    "white-space",
    "opacity",
    "max-height",
    "background-size",
    "background-position",
    "background-repeat",
    "box-shadow",
    "text-shadow",
    "object-fit",
    "border-collapse",
    "animation",
    "animation-name",
];

/// Elements the sanitizer drops, most with everything inside them.
const DROPPED: &[&str] = &[
    "form", "input", "button", "select", "svg", "video", "iframe",
];

/// What one message showed about one thing the renderer does not do.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Impact {
    /// The message uses it, and looks the same or nearly so without it.
    Used,
    /// Leaving it out changes what the reader sees.
    Visible,
}

type Findings = BTreeMap<&'static str, Impact>;

enum Source {
    Store(Arc<Store>, Vec<i64>),
    Files(Vec<PathBuf>),
}

impl Source {
    fn len(&self) -> usize {
        match self {
            Source::Store(_, ids) => ids.len(),
            Source::Files(paths) => paths.len(),
        }
    }

    fn read(&self, index: usize) -> (String, Option<Vec<u8>>) {
        match self {
            Source::Store(store, ids) => (
                ids[index].to_string(),
                store.raw_bytes(ids[index]).ok().flatten(),
            ),
            Source::Files(paths) => (
                paths[index]
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                std::fs::read(&paths[index]).ok(),
            ),
        }
    }
}

#[derive(Default, Serialize)]
struct Finding {
    used: usize,
    visible: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    examples: Vec<String>,
}

#[derive(Default, Serialize)]
struct Report {
    width: f32,
    messages: usize,
    html: usize,
    /// Not on this machine, or not readable as a message.
    unreadable: usize,
    /// HTML messages with at least one visible finding.
    degraded: usize,
    findings: BTreeMap<&'static str, Finding>,
}

impl Report {
    fn add(&mut self, name: &str, outcome: Outcome, examples: usize) {
        self.messages += 1;
        let findings = match outcome {
            Outcome::Unreadable => {
                self.unreadable += 1;
                return;
            }
            Outcome::NotHtml => return,
            Outcome::Html(findings) => findings,
        };
        self.html += 1;
        if findings.values().any(|impact| *impact == Impact::Visible) {
            self.degraded += 1;
        }
        for (feature, impact) in findings {
            let finding = self.findings.entry(feature).or_default();
            finding.used += 1;
            if impact == Impact::Visible {
                finding.visible += 1;
                if finding.examples.len() < examples {
                    finding.examples.push(name.to_string());
                }
            }
        }
    }

    fn print(&self) {
        println!(
            "{} messages read, {} with HTML, {} unreadable; laid out {}px wide",
            self.messages, self.html, self.unreadable, self.width
        );
        if self.html == 0 {
            return;
        }
        let percent = |count: usize| count as f64 * 100.0 / self.html as f64;
        println!(
            "{} of the HTML messages ({:.1}%) look different from what the sender meant\n",
            self.degraded,
            percent(self.degraded)
        );
        println!("{:<34} {:>16} {:>16}", "", "visible", "used");
        let mut rows: Vec<_> = self.findings.iter().collect();
        rows.sort_by_key(|(name, finding)| {
            (
                std::cmp::Reverse(finding.visible),
                std::cmp::Reverse(finding.used),
                **name,
            )
        });
        for (name, finding) in rows {
            println!(
                "{name:<34} {:>8} {:>6.1}% {:>8} {:>6.1}%",
                finding.visible,
                percent(finding.visible),
                finding.used,
                percent(finding.used)
            );
            if !finding.examples.is_empty() {
                println!("    e.g. {}", finding.examples.join(", "));
            }
        }
    }
}

enum Outcome {
    Html(Findings),
    NotHtml,
    Unreadable,
}

pub fn run(store: &Arc<Store>, args: &[String]) -> Result<()> {
    let mut options: BTreeMap<&str, &str> = BTreeMap::new();
    let mut everything = false;
    let mut rest = args.iter().map(String::as_str);
    while let Some(flag) = rest.next() {
        match flag {
            "--all" => everything = true,
            "--limit" | "--account" | "--since" | "--until" | "--eml" | "--width"
            | "--examples" | "--json" => {
                let value = rest
                    .next()
                    .with_context(|| format!("{flag} needs a value\n{USAGE}"))?;
                options.insert(flag, value);
            }
            _ => bail!("{USAGE}"),
        }
    }
    let number = |flag: &str, default: usize| -> Result<usize> {
        options.get(flag).map_or(Ok(default), |value| {
            value
                .parse()
                .with_context(|| format!("{flag} needs a number"))
        })
    };
    let width = number("--width", layout::DEFAULT_DOCUMENT_WIDTH as usize)? as f32;
    ensure!(
        width >= layout::MIN_DOCUMENT_WIDTH,
        "--width must be at least {}",
        layout::MIN_DOCUMENT_WIDTH
    );
    let limit = number("--limit", DEFAULT_SAMPLE)?;
    let examples = number("--examples", 0)?;

    let source = if let Some(dir) = options.get("--eml") {
        let mut paths = std::fs::read_dir(dir)
            .with_context(|| format!("read {dir}"))?
            .map(|entry| Ok(entry?.path()))
            .collect::<Result<Vec<_>>>()?;
        paths.retain(|path| path.extension().is_some_and(|extension| extension == "eml"));
        paths.sort();
        Source::Files(paths)
    } else {
        let filter = ExportFilter {
            account_id: options
                .get("--account")
                .map(|address| account_id(store, address))
                .transpose()?,
            since: options
                .get("--since")
                .map(|day| day_start(day))
                .transpose()?,
            until: options
                .get("--until")
                .map(|day| day_start(day))
                .transpose()?,
            ..ExportFilter::default()
        };
        let ids = store.stored_message_ids(&filter)?;
        let total = ids.len();
        let ids = if everything { ids } else { sample(ids, limit) };
        if ids.len() < total {
            println!("a sample of {} of {total} stored messages", ids.len());
        }
        Source::Store(store.clone(), ids)
    };

    let report = measure(&source, width, examples);
    report.print();
    if let Some(path) = options.get("--json") {
        std::fs::write(path, serde_json::to_vec_pretty(&report)?)
            .with_context(|| format!("write {path}"))?;
    }
    Ok(())
}

/// `limit` of `ids`, spread evenly: they are in date order, and mail has changed over the years.
fn sample(ids: Vec<i64>, limit: usize) -> Vec<i64> {
    if ids.len() <= limit {
        return ids;
    }
    (0..limit)
        .map(|index| ids[index * ids.len() / limit])
        .collect()
}

fn measure(source: &Source, width: f32, examples: usize) -> Report {
    use std::io::IsTerminal as _;
    let progress = std::io::stderr().is_terminal();
    let report = Mutex::new(Report {
        width,
        ..Report::default()
    });
    let next = AtomicUsize::new(0);
    // Leave a core for the rest of the machine.
    let workers = std::thread::available_parallelism()
        .map_or(1, |cores| cores.get().saturating_sub(1).max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let work = || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= source.len() {
                        return;
                    }
                    let (name, raw) = source.read(index);
                    // One message that breaks the renderer is a finding, not the end of the run.
                    let outcome = std::panic::catch_unwind(|| inspect(raw.as_deref(), width))
                        .unwrap_or_else(|_| {
                            Outcome::Html(Findings::from([(
                                "the renderer failed",
                                Impact::Visible,
                            )]))
                        });
                    let mut report = report
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    report.add(&name, outcome, examples);
                    if progress && report.messages % 100 == 0 {
                        eprint!("\r{}/{}", report.messages, source.len());
                    }
                }
            };
            // Deeply nested mail recurses as it does on the app's main thread, so give the
            // workers a stack that size.
            std::thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(scope, work)
                .expect("start a worker thread");
        }
    });
    if progress {
        eprintln!();
    }
    let mut report = report
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // The workers finish in any order.
    for finding in report.findings.values_mut() {
        finding.examples.sort();
    }
    report
}

fn inspect(raw: Option<&[u8]>, width: f32) -> Outcome {
    let Some(parsed) = raw.and_then(|raw| mime::parse_raw(raw).ok()) else {
        return Outcome::Unreadable;
    };
    match parsed.body {
        Body::Html(html) => Outcome::Html(findings(&html, width)),
        _ => Outcome::NotHtml,
    }
}

/// Glyph widths near enough to break lines about where a real font would. The app's own text
/// system needs a window.
struct Approximate;

impl TextMeasure for Approximate {
    fn width(&self, text: &str, font: &FontSpec) -> f32 {
        let ems: f32 = text
            .chars()
            .map(|character| match character {
                ' ' | 'i' | 'l' | 'j' | 't' | 'f' | '.' | ',' | '\'' | '!' | ':' | ';' => 0.28,
                'm' | 'w' | 'M' | 'W' => 0.85,
                'A'..='Z' => 0.68,
                character if character as u32 >= 0x2E80 => 1.0,
                _ => 0.55,
            })
            .sum();
        ems * font.size * if font.bold { 1.06 } else { 1.0 }
    }
}

fn findings(html: &str, width: f32) -> Findings {
    let document = snail_core::html::sanitize_keeping(html, MEASURED);
    let mut found = Findings::new();
    let mut note = |name: &'static str, visible: bool| {
        let impact = if visible {
            Impact::Visible
        } else {
            Impact::Used
        };
        let known = found.entry(name).or_insert(impact);
        *known = (*known).max(impact);
    };

    match html_view::letters_laid_out(&document, width, &Approximate) {
        // The reader falls back to the plain text for both.
        Err(LayoutError::NodeBudget { .. }) => note("too large: shown as plain text", true),
        Err(LayoutError::TimeBudget) => note("too slow: shown as plain text", true),
        Err(LayoutError::Failed) => note("the renderer failed", true),
        // List numbers are placed without being written, so only a shortfall counts.
        Ok((written, placed)) if placed + written / 50 < written => note("text left out", true),
        Ok(_) => {}
    }
    for tag in snail_core::html::elements_present(html, DROPPED) {
        match tag {
            "form" => note("<form> and its content", true),
            "svg" => note("<svg>", true),
            "video" => note("<video>", true),
            "iframe" => note("<iframe>", true),
            _ => note("form controls", true),
        }
    }
    html_view::visit_declared(&document, width, &mut |declared| {
        inspect_element(declared, &mut note)
    });
    inspect_rules(&document, width, &mut note);
    found
}

fn inspect_element(declared: &Declared, note: &mut impl FnMut(&'static str, bool)) {
    let element = declared.element;
    let get = |name: &str| declared.properties.get(name).map(String::as_str);
    let length = |name: &str| get(name).and_then(parse_length);
    let has_content = has_content(&element.children);

    if matches!(get("position"), Some("absolute" | "fixed")) {
        note("position: absolute", has_content);
    }
    if let Some(display) = get("display") {
        // One item in a row, or items in a column, stack the way blocks do.
        let items = element
            .children
            .iter()
            .filter(|child| has_content_node(child))
            .count();
        if display.contains("flex") {
            let column = get("flex-direction").is_some_and(|value| value.starts_with("column"));
            note("display: flex", items > 1 && !column);
        } else if display.contains("grid") {
            note("display: grid", items > 1);
        }
    }
    if get("transform").is_some_and(|value| value != "none") {
        note("transform", has_content);
    }
    if get("column-count")
        .or(get("columns"))
        .is_some_and(|value| value.starts_with(|c: char| ('2'..='9').contains(&c)))
    {
        note("text columns", has_content);
    }
    let own_text: String = element
        .children
        .iter()
        .filter_map(|child| match child {
            HtmlNode::Text(text) => Some(text.as_str()),
            HtmlNode::Element(_) => None,
        })
        .collect();
    match get("text-transform") {
        Some("uppercase") => note("text-transform", own_text.chars().any(char::is_lowercase)),
        Some("lowercase") => note("text-transform", own_text.chars().any(char::is_uppercase)),
        Some("capitalize") => note(
            "text-transform",
            own_text
                .split_whitespace()
                .any(|word| word.starts_with(char::is_lowercase)),
        ),
        _ => {}
    }
    if let Some(spacing) = length("letter-spacing").filter(|spacing| *spacing != 0.0) {
        note(
            "letter-spacing",
            spacing.abs() >= 1.0 && !own_text.trim().is_empty(),
        );
    }
    if get("white-space").is_some_and(|value| value.starts_with("pre")) {
        let kept = own_text.trim_matches(['\n', '\r']);
        note(
            "white-space: pre",
            !own_text.trim().is_empty() && (kept.contains('\n') || kept.contains("  ")),
        );
    }
    if let Some(opacity) = get("opacity").and_then(|value| value.parse::<f32>().ok())
        && opacity < 1.0
    {
        note("opacity", opacity < 0.9 && has_content);
    }
    // Hidden by being given no room, as preview text often is.
    if length("max-height").is_some_and(|height| height <= 1.0) {
        note("hidden with max-height: 0", has_content);
    }

    let background = get("background").unwrap_or_default();
    let image = get("background-image").unwrap_or(background);
    if image.contains("gradient(") {
        // A plain colour behind it stands in well enough.
        let colored = get("background-color").is_some_and(|value| parse_color(value).is_some())
            || element.attrs.contains_key("bgcolor");
        note("gradient background", !colored);
    }
    if image.contains("url(")
        && [
            "background-size",
            "background-position",
            "background-repeat",
        ]
        .iter()
        .any(|name| get(name).is_some())
    {
        note("background image placement", true);
    }
    for (name, label) in [
        ("box-shadow", "box-shadow"),
        ("text-shadow", "text-shadow"),
        ("border-collapse", "border-collapse"),
        ("animation", "animation"),
        ("animation-name", "animation"),
    ] {
        if get(name).is_some_and(|value| !matches!(value, "none" | "separate" | "initial")) {
            note(label, false);
        }
    }
    if element.tag == "img" && get("object-fit").is_some_and(|value| value != "fill") {
        note("object-fit", element.attrs.contains_key("height"));
    }
}

/// Rules the renderer skips because it does not have their kind of selector.
fn inspect_rules(
    document: &SanitizedDocument,
    width: f32,
    note: &mut impl FnMut(&'static str, bool),
) {
    // Generators repeat the same fixes for other mail programs in every message.
    let mut seen = HashSet::new();
    for (selector, declarations, found) in html_view::skipped_rules(document, width) {
        if !found || !seen.insert((selector.clone(), declarations.clone())) {
            continue;
        }
        let shows = !declarations.is_empty();
        if selector.contains(":before") || selector.contains(":after") {
            let generated = declarations.split(';').any(|declaration| {
                declaration.split_once(':').is_some_and(|(name, value)| {
                    name.trim().eq_ignore_ascii_case("content")
                        && !matches!(value.trim(), "" | "\"\"" | "''" | "none" | "normal")
                })
            });
            note("::before and ::after", generated);
        } else if [":hover", ":focus", ":active", ":visited", ":link"]
            .iter()
            .any(|state| selector.contains(state))
        {
            note(":hover and other states", false);
        } else if selector.contains('[') {
            // `[data-ogsc]` and `[x-apple-…]` address other mail programs, not this one.
            let foreign = ["data-ogs", "x-apple", "owa", "data-outlook", "class~=\"x_"]
                .iter()
                .any(|other| selector.contains(other));
            if !foreign {
                note("attribute selectors", shows);
            }
        } else if selector.contains(['+', '~']) {
            note("sibling selectors", shows);
        } else if [":first", ":last", ":nth", ":only", ":not"]
            .iter()
            .any(|kind| selector.contains(kind))
        {
            note(":first-child and similar", shows);
        }
    }
}

fn has_content(nodes: &[HtmlNode]) -> bool {
    nodes.iter().any(has_content_node)
}

fn has_content_node(node: &HtmlNode) -> bool {
    match node {
        HtmlNode::Text(text) => text.chars().any(char::is_alphanumeric),
        HtmlNode::Element(element) => element.tag == "img" || has_content(&element.children),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impact(html: &str, feature: &str) -> Option<bool> {
        findings(html, 640.0)
            .get(feature)
            .map(|impact| *impact == Impact::Visible)
    }

    #[test]
    fn supported_mail_has_no_findings() {
        let html = r#"<style>.row:after { content: ""; clear: both } .col { float: left }</style>
            <div class="row"><div class="col" dir="rtl">שלום (1)</div></div>
            <ol><li>one</li></ol><table><tr><td>cell</td></tr></table>"#;
        assert!(findings(html, 640.0).is_empty());
    }

    #[test]
    fn a_feature_counts_as_visible_only_where_it_changes_something() {
        let flex = "display: flex";
        let row = |items: &str| format!("<div style=\"display:flex\">{items}</div>");
        assert_eq!(impact(&row("<p>a</p><p>b</p>"), flex), Some(true));
        assert_eq!(impact(&row("<p>a</p>"), flex), Some(false));
        assert_eq!(impact("<p>a</p>", flex), None);

        let case = "text-transform";
        let upper = |text: &str| format!("<p style=\"text-transform:uppercase\">{text}</p>");
        assert_eq!(impact(&upper("sale"), case), Some(true));
        assert_eq!(impact(&upper("SALE"), case), Some(false));

        let hidden = "<div style=\"display:none\"><p style=\"position:absolute\">x</p></div>";
        assert_eq!(impact(hidden, "position: absolute"), None);
    }

    #[test]
    fn declarations_are_judged_after_the_cascade() {
        let html = r#"<style>.a { opacity: 0.2 } .b { position: absolute }</style>
            <p class="a" style="opacity: 1">x</p>"#;
        assert!(findings(html, 640.0).is_empty());
    }

    #[test]
    fn skipped_selectors_count_when_they_could_have_matched() {
        let rule = |selector: &str| {
            format!("<style>{selector} {{ color: red }}</style><p class=\"a\">x</p>")
        };
        let structural = ":first-child and similar";
        assert_eq!(impact(&rule("p:first-child"), structural), Some(true));
        assert_eq!(impact(&rule("h1:first-child"), structural), None);
        assert_eq!(
            impact(&rule("p[class=a]"), "attribute selectors"),
            Some(true)
        );
        assert_eq!(impact(&rule("[data-ogsc] p"), "attribute selectors"), None);
        assert_eq!(
            impact(&rule("p:hover"), ":hover and other states"),
            Some(false)
        );
    }

    #[test]
    fn dropped_content_is_found_outside_comments() {
        let form = "<form> and its content";
        assert_eq!(
            impact("<form action=x>Answer <input></form>", form),
            Some(true)
        );
        assert_eq!(impact("<!-- <form> --><p>formal</p>", form), None);
    }

    #[test]
    fn a_report_counts_messages_and_names_examples() {
        let dir = tempfile::tempdir().unwrap();
        let mail = |name: &str, kind: &str, body: &str| {
            let raw = format!("From: a@example.com\r\nContent-Type: text/{kind}\r\n\r\n{body}\r\n");
            std::fs::write(dir.path().join(name), raw).unwrap();
        };
        mail(
            "1.eml",
            "html",
            "<div style=\"display:flex\"><p>a</p><p>b</p></div>",
        );
        mail("2.eml", "html", "<p>plain enough</p>");
        mail("3.eml", "plain", "text");
        let paths = ["1.eml", "2.eml", "3.eml"].map(|name| dir.path().join(name));
        let report = measure(&Source::Files(paths.to_vec()), 640.0, 5);
        assert_eq!((report.messages, report.html, report.degraded), (3, 2, 1));
        assert_eq!(report.findings["display: flex"].examples, ["1.eml"]);
    }

    #[test]
    fn a_sample_is_spread_over_all_the_mail() {
        assert_eq!(sample((0..10).collect(), 5), [0, 2, 4, 6, 8]);
        assert_eq!(sample((0..3).collect(), 5), [0, 1, 2]);
    }
}
