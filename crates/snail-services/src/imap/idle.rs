//! IMAP IDLE push for one mailbox (plan.md E4.15).
//!
//! IDLE covers a single mailbox per connection, so only the Inbox is watched; every other folder
//! is polled on the account's ordinary sync cadence, which is also the fallback when a server has
//! no IDLE at all. The watcher owns a connection (one slot of the account's ceiling) on a thread
//! of its own, re-issues IDLE well inside the 29-minute limit servers enforce, reconnects with
//! backoff, and only ever *signals* — the sync pass does the fetching.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use async_imap::extensions::idle::IdleResponse;
use async_imap::imap_proto::{MailboxDatum, Response};
use tokio::sync::Notify;

use super::session::{
    Backoff, Connection, ConnectionBudget, ImapConfig, ImapErrorKind, classify, with_timeout,
};

/// Re-issue IDLE this often. RFC 2177 lets a server drop an IDLE after 29 minutes, and NAT boxes
/// forget quiet connections well before that.
pub const RENEW_EVERY: Duration = Duration::from_secs(10 * 60);

/// What the watcher tells its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleEvent {
    /// The mailbox changed: sync this account now.
    Changed,
    /// The server has no IDLE; the ordinary poll is all there is. The watcher has stopped.
    Unsupported,
    /// The password was refused; the watcher has stopped until the account is fixed.
    AuthFailed,
}

pub struct IdleWatcher {
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl IdleWatcher {
    /// Watch `folder` until stopped. `on_event` runs on the watcher's thread.
    pub fn spawn(
        config: ImapConfig,
        budget: ConnectionBudget,
        folder: String,
        on_event: Arc<dyn Fn(IdleEvent) + Send + Sync>,
    ) -> Self {
        let stop = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            let stopped = stopped.clone();
            std::thread::Builder::new()
                .name(format!("imap-idle:{}", config.username))
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            log::warn!("IDLE watcher could not start: {error}");
                            return;
                        }
                    };
                    runtime.block_on(watch(config, budget, folder, on_event, stop, stopped));
                })
                .ok()
        };
        Self {
            stop,
            stopped,
            thread,
        }
    }

    pub fn is_running(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst)
            && self
                .thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
    }

    /// Stop and wait for the thread (it leaves IDLE and logs out).
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for IdleWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn watch(
    config: ImapConfig,
    budget: ConnectionBudget,
    folder: String,
    on_event: Arc<dyn Fn(IdleEvent) + Send + Sync>,
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
) {
    let mut backoff = Backoff::default();
    while !stopped.load(Ordering::SeqCst) {
        if let Err(error) = backoff.check(Instant::now()) {
            log::debug!("IDLE {folder}: {error}");
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = stop.notified() => break,
            }
            continue;
        }
        let mut conn = match Connection::open(&config, &budget).await {
            Ok(conn) => conn,
            Err(error) if error.kind == ImapErrorKind::Auth => {
                on_event(IdleEvent::AuthFailed);
                break;
            }
            Err(error) => {
                log::info!("IDLE {folder}: {error}");
                if error.kind != ImapErrorKind::Busy {
                    backoff.failed(error.kind, Instant::now());
                } else {
                    // The sync pass holds the slots; try again shortly without counting it.
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        _ = stop.notified() => break,
                    }
                }
                continue;
            }
        };
        if !conn.caps.idle {
            on_event(IdleEvent::Unsupported);
            conn.close().await;
            break;
        }
        // EXAMINE, not SELECT: watching must not clear anyone's \Recent flags.
        let examined = with_timeout(
            conn.config.timeout,
            conn.session.examine(&folder),
            "EXAMINE",
        )
        .await
        .and_then(|result| result.map_err(|error| classify(error, "EXAMINE")));
        if let Err(error) = examined {
            log::info!("IDLE {folder}: {error}");
            backoff.failed(error.kind, Instant::now());
            continue;
        }
        backoff.succeeded();
        // Anything that landed while we were not watching.
        on_event(IdleEvent::Changed);

        let mut conn = Some(conn);
        'renew: while let Some(current) = conn.take() {
            let mut idle = match current.idle().await {
                Ok(idle) => idle,
                Err(error) => {
                    log::info!("IDLE {folder}: {error}");
                    backoff.failed(error.kind, Instant::now());
                    break 'renew;
                }
            };
            let renew_at = Instant::now() + RENEW_EVERY;
            loop {
                let remaining = renew_at.saturating_duration_since(Instant::now());
                let (wait, interrupt) = idle.handle.wait_with_timeout(remaining);
                let outcome = tokio::select! {
                    outcome = wait => Some(outcome),
                    _ = stop.notified() => None,
                };
                drop(interrupt);
                match outcome {
                    None => {
                        if let Ok(conn) = idle.done().await {
                            conn.close().await;
                        }
                        return;
                    }
                    Some(Ok(IdleResponse::NewData(data))) => {
                        if is_change(data.parsed()) {
                            on_event(IdleEvent::Changed);
                        }
                    }
                    Some(Ok(IdleResponse::Timeout)) => {
                        // Time to renew: leave IDLE and enter it again on the same connection.
                        match idle.done().await {
                            Ok(next) => conn = Some(next),
                            Err(error) => {
                                log::info!("IDLE {folder}: {error}");
                                backoff.failed(error.kind, Instant::now());
                            }
                        }
                        continue 'renew;
                    }
                    Some(Ok(IdleResponse::ManualInterrupt)) | Some(Err(_)) => {
                        // The server ended it or the connection dropped: start over.
                        log::info!("IDLE {folder}: connection ended; reconnecting");
                        backoff.failed(ImapErrorKind::Network, Instant::now());
                        break 'renew;
                    }
                }
            }
        }
    }
}

/// Whether an unsolicited response means the mailbox changed. Keepalives (`* OK Still here`) do
/// not; new mail (EXISTS), removal (EXPUNGE, VANISHED) and flag changes (FETCH) do.
fn is_change(response: &Response<'_>) -> bool {
    matches!(
        response,
        Response::MailboxData(MailboxDatum::Exists(_))
            | Response::MailboxData(MailboxDatum::Recent(_))
            | Response::Expunge(_)
            | Response::Vanished { .. }
            | Response::Fetch(..)
    )
}
