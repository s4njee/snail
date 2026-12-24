//! Checks the translations in `locales/` against the source.
//!
//! To see what a language is missing, ready to paste into its file:
//! `cargo test -p snail-ui --test translations -- --ignored --nocapture`

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const LOCALES: [(&str, &str); 2] = [
    ("de", include_str!("../locales/de.po")),
    ("fr", include_str!("../locales/fr.po")),
];

#[derive(Default, Clone, Debug)]
struct Entry {
    context: String,
    id: String,
    plural: Option<String>,
    texts: Vec<String>,
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        match (letter, letters.as_str().chars().next()) {
            ('\\', Some(next)) => {
                letters.next();
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    // A line that goes on: Rust leaves out the break and the indent after it.
                    '\n' => letters = letters.as_str().trim_start().chars(),
                    other => out.push(other),
                }
            }
            _ => out.push(letter),
        }
    }
    out
}

fn entries(po: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    for block in po.split("\n\n") {
        let mut entry = Entry::default();
        let mut field = "";
        for line in block.lines().filter(|line| !line.starts_with('#')) {
            let Some((keyword, text)) = line.split_once('"') else {
                continue;
            };
            let keyword = keyword.trim();
            let text = unescape(text.strip_suffix('"').expect("a closing quote"));
            if !keyword.is_empty() {
                field = keyword;
            }
            match field {
                "msgctxt" => entry.context += &text,
                "msgid" => entry.id += &text,
                "msgid_plural" => *entry.plural.get_or_insert_default() += &text,
                _ if keyword.is_empty() => *entry.texts.last_mut().expect("a msgstr") += &text,
                _ => entry.texts.push(text),
            }
        }
        if !entry.id.is_empty() {
            entries.push(entry);
        }
    }
    entries
}

fn placeholders(text: &str) -> BTreeSet<&str> {
    text.split('{')
        .skip(1)
        .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
        .collect()
}

/// The string literals of a Rust file, each with the code before it. Tests and comments are out.
fn literals(source: &str) -> Vec<(&str, String)> {
    let source = source
        .split_once("#[cfg(test)]\nmod tests {")
        .map_or(source, |(code, _)| code);
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &source[at..];
        if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with('\'') {
            // A character, or a lifetime.
            let inner = rest[1..].chars().next().map_or(0, char::len_utf8);
            at += if rest[1..].starts_with('\\') {
                rest[3..].find('\'').map_or(1, |end| end + 4)
            } else if rest[1 + inner..].starts_with('\'') {
                inner + 2
            } else {
                1
            };
        } else if rest.starts_with("r#\"") {
            at += rest.find("\"#").map_or(rest.len(), |end| end + 2);
        } else if rest.starts_with('"') {
            let mut end = at + 1;
            while end < bytes.len() && bytes[end] != b'"' {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            found.push((&source[..at], unescape(&source[at + 1..end])));
            at = end + 1;
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    found
}

fn sources() -> Vec<(PathBuf, String)> {
    fn walk(folder: &Path, out: &mut Vec<(PathBuf, String)>) {
        for entry in std::fs::read_dir(folder).expect("the sources") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|it| it == "rs") && !path.ends_with("tests.rs") {
                let text = std::fs::read_to_string(&path).expect("a source file");
                out.push((path, text));
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut out = Vec::new();
    for name in ["snail", "snail-core", "snail-services", "snail-ui"] {
        walk(&crates.join(name).join("src"), &mut out);
    }
    out
}

/// The texts the code asks for by name. A second one is the plural.
fn marked() -> BTreeMap<String, (Option<String>, String)> {
    let mut marked = BTreeMap::new();
    for (path, source) in sources() {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let mut singular: Option<String> = None;
        for (before, text) in literals(&source) {
            let before = before.trim_end();
            if let Some(one) = singular.take() {
                marked.insert(one, (Some(text), file.clone()));
                continue;
            }
            // The call this is an argument of, as far as it is on the same statement.
            let call = &before[before.rfind(';').map_or(0, |at| at + 1)..];
            let first = [
                "tr(",
                "tr!(",
                "style::text(",
                ".named(",
                "spoken(",
                "wrapping_text(",
            ]
            .iter()
            .any(|call| {
                // `tr(` but not `push_str(`.
                before.strip_suffix(call).is_some_and(|rest| {
                    !call.starts_with('t')
                        || !rest.ends_with(|letter: char| letter.is_alphanumeric() || letter == '_')
                })
            });
            let counted = call
                .rfind("trn!(")
                .is_some_and(|at| before.ends_with(',') && !call[at..].contains('"'));
            let dated = call
                .rfind("words::date(")
                .is_some_and(|at| before.ends_with(',') && !call[at..].contains('"'));
            if counted {
                singular = Some(text);
            } else if first || dated {
                if text.chars().filter(|letter| letter.is_alphabetic()).count() > 1 {
                    marked.entry(text).or_insert((None, file.clone()));
                }
            }
        }
    }
    marked
}

#[test]
fn translations_keep_the_values_of_the_text() {
    for (language, po) in LOCALES {
        for entry in entries(po) {
            let english = placeholders(entry.plural.as_ref().unwrap_or(&entry.id));
            for text in entry.texts.iter().filter(|text| !text.is_empty()) {
                let translated = placeholders(text);
                // "one message" may leave the number out.
                let left: Vec<_> = english.difference(&translated).collect();
                assert!(
                    translated.is_subset(&english)
                        && (left.is_empty() || entry.plural.is_some() && left == [&"count"]),
                    "{language}: “{}” became “{text}”",
                    entry.id
                );
                let edges = |text: &str| {
                    let space = char::is_whitespace;
                    (text.starts_with(space), text.ends_with(space))
                };
                assert_eq!(edges(text), edges(&entry.id), "{language}: “{text}”");
            }
        }
    }
}

#[test]
fn every_translation_is_of_a_text_in_use() {
    // The names and descriptions of the suggested feeds are texts too.
    let directory = include_str!("../../snail/assets/feeds/directory.json");
    let used: BTreeSet<String> = sources()
        .iter()
        .map(|(_, source)| source.as_str())
        .chain([directory])
        .flat_map(literals)
        .map(|(_, text)| text)
        .collect();
    for (language, po) in LOCALES {
        let mut seen = BTreeSet::new();
        for entry in entries(po) {
            assert!(
                used.contains(&entry.id),
                "{language}: “{}” is gone",
                entry.id
            );
            assert!(
                entry.plural.iter().all(|text| used.contains(text)),
                "{language}: “{:?}” is gone",
                entry.plural
            );
            assert!(
                seen.insert((entry.context.clone(), entry.id.clone())),
                "{language}: “{}” is twice",
                entry.id
            );
        }
    }
}

/// Not a failure: English shows where a translation is missing.
#[test]
#[ignore = "a list for translators"]
fn missing_texts() {
    let marked = marked();
    for (language, po) in LOCALES {
        let done: BTreeSet<_> = entries(po)
            .into_iter()
            .filter(|entry| entry.context.is_empty())
            .filter(|entry| entry.texts.iter().all(|text| !text.is_empty()))
            .map(|entry| entry.id)
            .collect();
        println!("# {language}");
        for (text, (plural, file)) in marked.iter().filter(|(text, _)| !done.contains(*text)) {
            println!("#: {file}\nmsgid {text:?}");
            match plural {
                Some(plural) => {
                    println!("msgid_plural {plural:?}\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n");
                }
                None => println!("msgstr \"\"\n"),
            }
        }
    }
}
