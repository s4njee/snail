//! What went wrong, kept on this computer (backlogv2 S3.2). A panic leaves a small text file beside
//! the log. Nothing is ever sent: *Copy diagnostics* puts the text on the clipboard, and the user
//! decides where it goes.

use std::io::{Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, PanicHookInfo, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::paths::Paths;

/// Crash files kept; the oldest go first.
const KEEP: usize = 5;
/// How much of the end of the log goes with a crash or into diagnostics.
const LOG_TAIL: u64 = 12 * 1024;

/// Places that have already been written up in this run. Something that fails on every message
/// must not fill the folder and push out a different crash.
static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Write a file for every panic from now on, then let the usual report go ahead.
pub fn install(paths: &Paths) {
    let paths = paths.clone();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The log is read from disk and never written here: the panic may have come from inside it.
        record(&paths, info);
        previous(info);
    }));
}

fn record(paths: &Paths, info: &PanicHookInfo) {
    let place = info
        .location()
        .map(ToString::to_string)
        .unwrap_or_else(|| "unknown place".into());
    let Ok(mut seen) = SEEN.try_lock() else {
        return;
    };
    if seen.contains(&place) || seen.len() >= KEEP {
        return;
    }
    seen.push(place.clone());
    drop(seen);
    let thread = std::thread::current();
    let text = format!(
        "{}Thread: {}\nPlace: {place}\nMessage: {}\n\n{}\n\nLast log lines:\n{}\n",
        about(),
        thread.name().unwrap_or("unnamed"),
        message(info.payload()),
        std::backtrace::Backtrace::force_capture(),
        log_tail(&paths.log_file()),
    );
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let _ = std::fs::write(paths.log.join(format!("crash-{at}.txt")), text);
    for old in files(paths).into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
}

fn message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

fn about() -> String {
    format!(
        "Snail {} on {} {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// Crash files, newest first.
pub fn files(paths: &Paths) -> Vec<PathBuf> {
    let mut found: Vec<(u128, PathBuf)> = std::fs::read_dir(&paths.log)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let at = name.strip_prefix("crash-")?.strip_suffix(".txt")?;
            Some((at.parse().ok()?, entry.path()))
        })
        .collect();
    found.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    found.into_iter().map(|(_, path)| path).collect()
}

fn log_tail(path: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(LOG_TAIL)))?;
        let mut bytes = Vec::new();
        file.take(LOG_TAIL).read_to_end(&mut bytes)?;
        // Start at a whole line, unless the log is shorter than the tail.
        if length > LOG_TAIL
            && let Some(end) = bytes.iter().position(|byte| *byte == b'\n')
        {
            bytes.drain(..=end);
        }
        Ok(bytes)
    };
    match read() {
        Ok(bytes) => without_addresses(&String::from_utf8_lossy(&bytes)),
        Err(_) => "(no log)".into(),
    }
}

/// Mail addresses out of text that is meant to be passed on.
fn without_addresses(text: &str) -> String {
    let part = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let before = &rest[..at];
        let start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| part(*c))
            .last()
            .map_or(at, |(index, _)| index);
        let after = &rest[at + 1..];
        let end = after.find(|c: char| !part(c)).unwrap_or(after.len());
        if start < at && end > 0 {
            out.push_str(&rest[..start]);
            out.push_str("[address]");
        } else {
            out.push_str(&rest[..at + 1 + end]);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// What *Copy diagnostics* copies: the version, `facts` from the app, the newest crash and the end
/// of the log, without mail addresses.
pub fn diagnostics(paths: &Paths, facts: &str) -> String {
    let crash = files(paths)
        .first()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_else(|| "(none)\n".into());
    format!(
        "{}{}\n\nLast crash:\n{}\nLog:\n{}",
        about(),
        without_addresses(facts),
        without_addresses(&crash),
        log_tail(&paths.log_file())
    )
}

/// Run something that handles untrusted input or long background work, so that a panic in it ends
/// that piece of work and not Snail. The panic hook has already written it up.
pub fn contained<T>(work: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(work)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_left_out() {
        assert_eq!(
            without_addresses("sync <ann.b+x@example.co.uk> ok, bob@example.com."),
            "sync <[address]> ok, [address]"
        );
        assert_eq!(without_addresses("a @ b, @here, x@"), "a @ b, @here, x@");
        assert_eq!(without_addresses("żółw@example.pl"), "[address]");
    }

    /// One test, because the panic hook belongs to the whole process.
    #[test]
    fn a_contained_panic_leaves_a_file_and_the_work_goes_on() {
        let root = std::env::temp_dir().join(format!("snail-crash-{}", std::process::id()));
        let paths = Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        };
        paths.ensure().unwrap();
        std::fs::write(paths.log_file(), "signed in as me@example.com\n").unwrap();
        for at in 1..=KEEP {
            std::fs::write(paths.log.join(format!("crash-{at}.txt")), "old").unwrap();
        }
        std::fs::write(paths.log.join("crash-notes.txt"), "mine").unwrap();
        install(&paths);
        for _ in 0..3 {
            assert_eq!(contained(|| -> u8 { panic!("worker {} failed", 7) }), None);
        }
        assert_eq!(contained(|| 5), Some(5));

        let found = files(&paths);
        assert_eq!(found.len(), KEEP, "the oldest made room");
        assert!(!paths.log.join("crash-1.txt").exists());
        assert!(
            paths.log.join("crash-2.txt").exists(),
            "one file for one place"
        );
        assert!(paths.log.join("crash-notes.txt").exists());
        let text = std::fs::read_to_string(&found[0]).unwrap();
        assert!(
            text.contains("worker 7 failed") && text.contains("crash.rs"),
            "{text}"
        );
        assert!(text.contains("signed in as [address]"), "{text}");
        let copied = diagnostics(&paths, "2 accounts");
        assert!(copied.contains("2 accounts") && copied.contains("worker 7 failed"));
        let _ = std::panic::take_hook();
        let _ = std::fs::remove_dir_all(&root);
    }
}
