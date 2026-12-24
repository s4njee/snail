//! Crash reports, and background work that survives a panic (backlogv2 S3.2, D11.1).
//!
//! The hook writes a report for every panic. Work on the background executor that would hand its
//! panic to whoever awaits it, usually the window, goes through [`SpawnGuarded`] and comes back
//! as an ordinary error instead.

use std::cell::Cell;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;

use futures::FutureExt as _;
use gpui_kit::{BackgroundExecutor, Task};
use snail_core::diagnostics::{self, Crash};
use snail_core::paths::Paths;
use snail_services::sync::SyncError;

/// Marks the newest report the person has already been told about.
const SEEN: &str = "crash-seen";

thread_local! {
    /// Work on this thread is inside a guard, so a panic here does not end the app.
    static GUARDED: Cell<bool> = const { Cell::new(false) };
}

/// Write a report for every panic from here on.
pub fn install(paths: &Paths) {
    let paths = paths.clone();
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        usual(info);
        let message = info.payload_as_str().unwrap_or("(no message)");
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        let thread = std::thread::current();
        let crash = Crash {
            version: env!("CARGO_PKG_VERSION"),
            thread: thread.name().unwrap_or("background"),
            message,
            location: &location,
            backtrace: &std::backtrace::Backtrace::force_capture().to_string(),
        };
        let now = chrono::Utc::now().timestamp();
        match diagnostics::write_crash(&paths, &crash, now) {
            Ok(path) => {
                log::error!("panic at {location}; report in {}", path.display());
                if GUARDED.get() {
                    // Snail carries on, so there is nothing to explain at the next launch.
                    let _ = mark_seen(&paths, &path);
                }
            }
            Err(error) => log::error!("panic at {location}; no report written: {error}"),
        }
        if !GUARDED.get() {
            crate::no_graphics::explain_panic(message, &location);
        }
    }));
}

fn mark_seen(paths: &Paths, report: &std::path::Path) -> std::io::Result<()> {
    let name = report.file_name().unwrap_or_default().to_string_lossy();
    // A guarded panic must not hide an earlier one that did end the app.
    if unseen(paths).is_some_and(|earlier| earlier != report) {
        return Ok(());
    }
    std::fs::write(paths.log.join(SEEN), name.as_bytes())
}

fn unseen(paths: &Paths) -> Option<PathBuf> {
    let seen = std::fs::read_to_string(paths.log.join(SEEN)).unwrap_or_default();
    let reports = diagnostics::crash_reports(paths);
    let after = reports
        .iter()
        .position(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy() == seen)
        })
        .map_or(0, |at| at + 1);
    reports.get(after).cloned()
}

/// Whether the last run ended in a crash nobody has been told about. Asking counts as telling.
pub fn take_unseen(paths: &Paths) -> bool {
    let crashed = unseen(paths).is_some();
    if crashed && let Some(newest) = diagnostics::crash_reports(paths).last() {
        let name = newest.file_name().unwrap_or_default().to_string_lossy();
        let _ = std::fs::write(paths.log.join(SEEN), name.as_bytes());
    }
    crashed
}

/// The error a panic turns into.
#[derive(Debug)]
pub struct Panicked;

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Snail hit a problem of its own. Settings → Advanced has the details.")
    }
}

impl std::error::Error for Panicked {}

/// What a caller gets instead of the panic.
pub trait FromPanic {
    fn from_panic() -> Self;
}

impl<T> FromPanic for anyhow::Result<T> {
    fn from_panic() -> Self {
        Err(anyhow::Error::new(Panicked))
    }
}

impl<T> FromPanic for Result<T, SyncError> {
    fn from_panic() -> Self {
        Err(SyncError::Other(anyhow::Error::new(Panicked)))
    }
}

impl<T> FromPanic for Result<T, String> {
    fn from_panic() -> Self {
        Err(Panicked.to_string())
    }
}

impl<T> FromPanic for Option<T> {
    fn from_panic() -> Self {
        None
    }
}

impl<T> FromPanic for Vec<T> {
    fn from_panic() -> Self {
        Vec::new()
    }
}

impl<T> FromPanic for std::io::Result<T> {
    fn from_panic() -> Self {
        Err(std::io::Error::other(Panicked))
    }
}

/// Types whose empty value means "nothing was done".
macro_rules! empty_from_panic {
    ($($kind:ty),* $(,)?) => {
        $(impl FromPanic for $kind {
            fn from_panic() -> Self {
                Default::default()
            }
        })*
    };
}
empty_from_panic!(
    (),
    bool,
    usize,
    u64,
    i64,
    String,
    crate::feeds_model::Sources,
    snail_core::store::MailFeedSync,
);

impl FromPanic for snail_core::store::FullArticleState {
    fn from_panic() -> Self {
        Self::Failed
    }
}

impl<K, V> FromPanic for std::collections::HashMap<K, V> {
    fn from_panic() -> Self {
        Self::new()
    }
}

impl<A: FromPanic, B: FromPanic> FromPanic for (A, B) {
    fn from_panic() -> Self {
        (A::from_panic(), B::from_panic())
    }
}

impl<A: FromPanic, B: FromPanic, C: FromPanic> FromPanic for (A, B, C) {
    fn from_panic() -> Self {
        (A::from_panic(), B::from_panic(), C::from_panic())
    }
}

/// Restores the flag on the way out, by return or by panic.
struct Within(bool);

impl Within {
    fn enter() -> Self {
        Self(GUARDED.replace(true))
    }
}

impl Drop for Within {
    fn drop(&mut self) {
        GUARDED.set(self.0);
    }
}

/// Run blocking work, turning a panic into its error.
pub fn guard<R: FromPanic>(work: impl FnOnce() -> R) -> R {
    let _within = Within::enter();
    std::panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| R::from_panic())
}

/// Whether an error is a panic that was caught.
pub fn is_panic(error: &SyncError) -> bool {
    matches!(error, SyncError::Other(error) if error.is::<Panicked>())
}

pub trait SpawnGuarded {
    /// `spawn`, for work whose panic should reach the caller as an error.
    fn spawn_guarded<R>(&self, work: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: FromPanic + Send + 'static;
}

impl SpawnGuarded for BackgroundExecutor {
    fn spawn_guarded<R>(&self, work: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: FromPanic + Send + 'static,
    {
        let mut work = Box::pin(AssertUnwindSafe(work).catch_unwind());
        self.spawn(async move {
            std::future::poll_fn(|cx| {
                // The task can move to another thread between polls, so the flag is per poll.
                let _within = Within::enter();
                work.poll_unpin(cx)
            })
            .await
            .unwrap_or_else(|_| R::from_panic())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guarded_panic_is_an_error_and_is_not_announced() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: root.path().join("config"),
            cache: root.path().join("cache"),
            log: root.path().join("log"),
        };
        paths.ensure().unwrap();
        assert!(!take_unseen(&paths));

        install(&paths);
        let caught: anyhow::Result<()> = guard(|| panic!("a test panic"));
        assert!(caught.unwrap_err().is::<Panicked>());
        assert!(!GUARDED.get());
        assert!(!take_unseen(&paths), "the app carried on");
        std::thread::Builder::new()
            .name("a-worker".into())
            .spawn(|| panic!("nobody caught this"))
            .unwrap()
            .join()
            .unwrap_err();
        drop(std::panic::take_hook());
        assert!(take_unseen(&paths));
        let reports = diagnostics::crash_reports(&paths);
        assert_eq!(reports.len(), 2);
        let text = std::fs::read_to_string(&reports[1]).unwrap();
        for part in ["a-worker", "nobody caught this", "crash.rs"] {
            assert!(text.contains(part), "{part} in {text}");
        }
        for report in reports {
            std::fs::remove_file(report).unwrap();
        }
        std::fs::remove_file(paths.log.join(SEEN)).unwrap();

        let crash = Crash {
            version: "1",
            thread: "main",
            message: "",
            location: "",
            backtrace: "",
        };
        // One that ended the app stays unannounced through a later one that did not.
        let first = diagnostics::write_crash(&paths, &crash, 1).unwrap();
        let second = diagnostics::write_crash(&paths, &crash, 2).unwrap();
        mark_seen(&paths, &second).unwrap();
        assert_eq!(unseen(&paths), Some(first));
        assert!(take_unseen(&paths));
        assert!(!take_unseen(&paths));

        let third = diagnostics::write_crash(&paths, &crash, 3).unwrap();
        mark_seen(&paths, &third).unwrap();
        assert!(!take_unseen(&paths));
    }
}
