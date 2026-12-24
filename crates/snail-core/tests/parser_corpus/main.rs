//! Files as other people's software writes them, and what Snail must make of them: odd mail
//! (backlogv2 S5.5), feeds (backlog-rss R11.1, R11.4) and quick-add phrases (backlog-calendar
//! C8.1). Nothing here reaches the network.
//!
//! Mail and feeds are compared with a snapshot. After an intended change, rewrite them with
//! `SNAIL_UPDATE_SNAPSHOTS=1 cargo test -p snail-core --test parser_corpus` and read the diff.

mod feeds;
mod mail;
mod quick_add;

use std::path::PathBuf;

fn fixtures(folder: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(folder)
}

/// Every file in a fixture folder, by name.
fn files(folder: &str) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(fixtures(folder))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(path).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// Compare one text section per file with `fixtures/<name>`, naming the files that differ.
fn check_snapshot(name: &str, sections: &[(String, String)]) {
    let path = fixtures(name);
    let actual: String = sections
        .iter()
        .map(|(file, text)| format!("=== {file}\n{text}\n"))
        .collect();
    if std::env::var_os("SNAIL_UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\r\n", "\n");
    if expected == actual {
        return;
    }
    let mut report = String::new();
    for (file, text) in sections {
        let section = format!("=== {file}\n{text}\n");
        if !expected.contains(&section) {
            report.push_str(&section);
        }
    }
    panic!("{name} differs. The new results are:\n{report}");
}

/// Run a parser on every prefix of a file (every byte of a short one), as a download that
/// stopped there would hand it over.
fn every_truncation(bytes: &[u8], mut parse: impl FnMut(&[u8])) {
    let step = (bytes.len() / 200).max(1);
    for end in (0..bytes.len()).step_by(step) {
        parse(&bytes[..end]);
    }
}
