//! Crash reports and the text behind *Copy diagnostics* (backlogv2 S3.2, D11.1).
//!
//! Everything stays on this computer. A report is a text file in the log folder that the person
//! can read, copy into a bug report, or delete.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::atomic_file::atomic_write;
use crate::paths::Paths;

/// How many crash reports are kept.
const KEEP_REPORTS: usize = 5;
/// Log lines that go with a crash report.
const CRASH_LINES: usize = 60;
/// Log lines that go with copied diagnostics.
pub const LOG_LINES: usize = 200;
/// The newest part of the log to read. Plenty for the lines above.
const TAIL_BYTES: u64 = 256 * 1024;

/// Take addresses, links and the home folder out of text that is meant to be shared. Server
/// names stay, because most sync problems cannot be understood without them.
pub fn redact(text: &str, home: Option<&Path>) -> String {
    let home = home
        .map(|home| home.to_string_lossy().into_owned())
        .filter(|home| home.len() > 1);
    let text = match &home {
        Some(home) => text.replace(home.as_str(), "~"),
        None => text.to_string(),
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.find(|c: char| !separates(c)) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(separates).unwrap_or(rest.len());
        out.push_str(&redact_word(&rest[..end]));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn separates(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '`'
        )
}

fn redact_word(word: &str) -> String {
    if let Some(scheme) = word.find("://") {
        let after = &word[scheme + 3..];
        let host_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        // A user name and password can sit before the host.
        let host = after[..host_end].rsplit('@').next().unwrap_or_default();
        let more = if host_end < after.len() { "/…" } else { "" };
        return format!("{}://{host}{more}", &word[..scheme]);
    }
    let encoded = word.to_ascii_lowercase().contains("%40");
    if word.contains('@') || encoded {
        // Keep a label such as `account=` so the line still reads.
        let label = word.find(['=', ':']).map_or("", |at| &word[..=at]);
        let label = if label.contains('@') { "" } else { label };
        return format!("{label}[address]");
    }
    word.to_string()
}

/// A panic message without the text it was about. Rust quotes the whole string when a slice falls
/// inside a character, and that string can be someone's mail.
pub fn redact_panic(message: &str) -> String {
    match (message.find('`'), message.rfind('`')) {
        (Some(first), Some(last)) if first < last => {
            format!("{}`…`{}", &message[..first], &message[last + 1..])
        }
        _ => message.to_string(),
    }
}

/// The last `lines` lines of the log, reading into the rotated file when the new one is short.
pub fn log_tail(paths: &Paths, lines: usize) -> String {
    let mut text = tail_of(&paths.log_file());
    if text.lines().count() < lines {
        text = tail_of(&paths.log_file().with_extension("log.1")) + &text;
    }
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn tail_of(path: &Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(TAIL_BYTES)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let text = String::from_utf8_lossy(&read().unwrap_or_default()).into_owned();
    if text.is_empty() || text.ends_with('\n') {
        text
    } else {
        text + "\n"
    }
}

/// What a panic hook knows.
pub struct Crash<'a> {
    pub version: &'a str,
    pub thread: &'a str,
    pub message: &'a str,
    pub location: &'a str,
    pub backtrace: &'a str,
}

/// Write a crash report to the log folder and return where it went.
pub fn write_crash(paths: &Paths, crash: &Crash<'_>, now: i64) -> std::io::Result<PathBuf> {
    let home = dirs::home_dir();
    let mut text = String::new();
    let _ = writeln!(text, "Snail {} · {}", crash.version, system());
    let _ = writeln!(text, "thread: {}", crash.thread);
    let _ = writeln!(text, "at: {}", crash.location);
    let _ = writeln!(text, "message: {}", redact_panic(crash.message));
    let _ = writeln!(text, "\n{}", crash.backtrace.trim_end());
    let _ = writeln!(text, "\nLog before it:\n{}", log_tail(paths, CRASH_LINES));
    // Two panics in one second are one after the other; keep both.
    let path = (0..100)
        .map(|n| {
            let suffix = if n == 0 {
                String::new()
            } else {
                format!("-{n}")
            };
            paths.log.join(format!("crash-{now}{suffix}.txt"))
        })
        .find(|path| !path.exists())
        .unwrap_or_else(|| paths.log.join(format!("crash-{now}.txt")));
    atomic_write(&path, redact(&text, home.as_deref()).as_bytes())?;
    let reports = crash_reports(paths);
    for old in reports
        .iter()
        .take(reports.len().saturating_sub(KEEP_REPORTS))
    {
        let _ = std::fs::remove_file(old);
    }
    Ok(path)
}

/// Crash reports, oldest first.
pub fn crash_reports(paths: &Paths) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(&paths.log) else {
        return Vec::new();
    };
    let order = |path: &Path| {
        let stem = path.file_stem()?.to_str()?.strip_prefix("crash-")?;
        let (time, more) = stem.split_once('-').unwrap_or((stem, "0"));
        Some((time.parse::<i64>().ok()?, more.parse::<u32>().ok()?))
    };
    let mut found: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
        .filter_map(|path| Some((order(&path)?, path)))
        .collect();
    found.sort();
    found.into_iter().map(|(_, path)| path).collect()
}

/// The operating system and processor, and the desktop session on Linux.
pub fn system() -> String {
    let mut text = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    if cfg!(target_os = "linux") {
        for name in ["XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP"] {
            if let Ok(value) = std::env::var(name) {
                let _ = write!(text, " {value}");
            }
        }
        if let Some(name) = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                    .map(|name| name.trim_matches('"').to_string())
            })
        {
            let _ = write!(text, " ({name})");
        }
    }
    text
}

/// The whole of *Copy diagnostics*. `facts` are lines about the store, with no names in them.
pub fn report(paths: &Paths, version: &str, facts: &[String]) -> String {
    let mut text = format!("Snail {version} · {}\n", system());
    for fact in facts {
        text.push_str(fact);
        text.push('\n');
    }
    if let Some(crash) = crash_reports(paths)
        .last()
        .and_then(|path| std::fs::read_to_string(path).ok())
    {
        let _ = write!(text, "\nLatest crash report:\n{}\n", crash.trim_end());
    }
    let _ = write!(text, "\nLog:\n{}\n", log_tail(paths, LOG_LINES));
    redact(&text, dirs::home_dir().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_text_keeps_the_server_and_loses_the_person() {
        let home = PathBuf::from("/home/ada");
        let redacted = redact(
            "open /home/ada/.config/x failed; account=ada@example.test at \
             https://ada:secret@dav.example.test/calendars/ada?token=1 (<Ada.L@Example.test>) \
             folder ada%40example.test via imap.example.test:993",
            Some(&home),
        );
        assert_eq!(
            redacted,
            "open ~/.config/x failed; account=[address] at https://dav.example.test/… \
             (<[address]>) folder [address] via imap.example.test:993"
        );
        assert_eq!(redact("https://a.test", None), "https://a.test");
        assert_eq!(redact("  naïve – text\n", None), "  naïve – text\n");
    }

    #[test]
    fn a_panic_message_does_not_quote_mail() {
        assert_eq!(
            redact_panic(
                "byte index 5 is not a char boundary; it is inside 'é' (bytes 4..6) of `my `private` text`"
            ),
            "byte index 5 is not a char boundary; it is inside 'é' (bytes 4..6) of `…`"
        );
        assert_eq!(redact_panic("index out of bounds"), "index out of bounds");
    }

    #[test]
    fn reports_are_written_with_the_log_and_the_oldest_go() {
        let root = std::env::temp_dir().join(format!("snail-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        };
        paths.ensure().unwrap();
        std::fs::write(paths.log_file(), "one\ntwo ada@example.test\n").unwrap();
        let crash = Crash {
            version: "1.2.3",
            thread: "main",
            message: "boom",
            location: "src/x.rs:1:2",
            backtrace: "0: somewhere",
        };
        for now in [9, 10, 10, 11, 12, 13, 14] {
            write_crash(&paths, &crash, now).unwrap();
        }
        let names: Vec<_> = crash_reports(&paths)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "crash-10-1.txt",
                "crash-11.txt",
                "crash-12.txt",
                "crash-13.txt",
                "crash-14.txt"
            ]
        );
        let text = report(&paths, "1.2.3", &["accounts: 1 imap".into()]);
        for part in [
            "Snail 1.2.3",
            "accounts: 1 imap",
            "src/x.rs:1:2",
            "boom",
            "two [address]",
        ] {
            assert!(text.contains(part), "{part} in {text}");
        }
        assert!(!text.contains("ada@"));
        assert_eq!(log_tail(&paths, 1), "two ada@example.test");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
