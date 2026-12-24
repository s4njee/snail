//! The outbox (plan.md E7.11/E7.12): drain queued `send` ops through a `MailProvider`, with a
//! dead-letter state instead of an infinite silent retry (E16.5).
//!
//! Provider-agnostic on purpose — Gmail's REST send and iCloud's SMTP send sit behind the same
//! `MailProvider::send`, which is the whole point of the trait boundary.

use anyhow::{Context as _, Result};

use snail_core::providers::gmail::{ApiError, GmailError};
use snail_core::providers::{MailProvider, UncertainSendError};
use snail_core::store::{NewMessage, OpRow, ProviderRef, Store};

/// Give up after this many attempts and move the op to the dead-letter state.
pub const MAX_ATTEMPTS: i64 = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendReport {
    pub sent: usize,
    pub failed: usize,
    pub dead: usize,
    /// May have been delivered: neither retried nor counted as sent.
    pub uncertain: usize,
}

/// Send every queued message once. Failures stay `failed` until they hit the attempt cap, then go
/// `dead` so the UI can surface them rather than retrying forever.
pub fn drain_sends(
    store: &Store,
    provider: &dyn MailProvider,
    limit: u32,
    now: i64,
) -> Result<SendReport> {
    drain_sends_for(store, provider, None, limit, now)
}

/// [`drain_sends`] for one account's queue only, so each provider sends only its own mail.
pub fn drain_sends_for(
    store: &Store,
    provider: &dyn MailProvider,
    account_id: Option<i64>,
    limit: u32,
    now: i64,
) -> Result<SendReport> {
    let mut report = SendReport::default();
    store.mark_interrupted_sends(account_id, now)?;
    look_for_uncertain(store, provider, account_id, now)?;
    for op in store.due_sends(account_id, limit, now)? {
        if !store.claim_send(op.id, now)? {
            continue;
        }
        let raw = match queued_message(store, &op) {
            Ok(raw) => raw,
            // We queued it, so a missing message is a real failure, not a re-fetch signal.
            Err(error) => {
                store.set_op_state(op.id, "dead", Some(&format!("{error:#}")), now)?;
                report.dead += 1;
                continue;
            }
        };

        match provider.send(&raw) {
            Ok(()) => {
                finish(store, &op, &raw, now)?;
                report.sent += 1;
            }
            Err(error) => {
                // A disconnected account needs new credentials, not five lost send attempts.
                if needs_sign_in(&error) {
                    store.release_send_claim(op.id, &op.state)?;
                    return Err(error);
                }
                let message = format!("{error:#}");
                // It may be on its way, and a second one can't be taken back.
                if error.downcast_ref::<UncertainSendError>().is_some() {
                    store.set_op_state(op.id, "uncertain", Some(&message), now)?;
                    report.uncertain += 1;
                    continue;
                }
                let terminal = error
                    .downcast_ref::<snail_core::providers::TerminalSendError>()
                    .is_some();
                if terminal || op.attempts + 1 >= MAX_ATTEMPTS {
                    store.set_op_state(op.id, "dead", Some(&message), now)?;
                    report.dead += 1;
                } else {
                    store.set_op_state(op.id, "failed", Some(&message), now)?;
                    report.failed += 1;
                }
            }
        }
    }
    Ok(report)
}

fn queued_message(store: &Store, op: &OpRow) -> Result<Vec<u8>> {
    let hash = op
        .payload_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|value| value.get("raw_hash")?.as_str().map(str::to_string))
        .context("send op has no raw_hash")?;
    store
        .cache()
        .get(&hash)
        .context("Could not read queued message")?
        .context("raw bytes missing from cache")
}

fn needs_sign_in(error: &anyhow::Error) -> bool {
    error.downcast_ref::<crate::auth::AuthError>().is_some()
        || error
            .downcast_ref::<GmailError>()
            .is_some_and(|error| error.kind == ApiError::Auth)
}

/// A message that may have gone and is in the account's Sent mail did go. Anything else stays as
/// it is: servers need not file what they send, so its absence says nothing.
fn look_for_uncertain(
    store: &Store,
    provider: &dyn MailProvider,
    account_id: Option<i64>,
    now: i64,
) -> Result<()> {
    for op in store.uncertain_sends(account_id, now)? {
        let Ok(raw) = queued_message(store, &op) else {
            continue;
        };
        match provider.find_sent(&raw) {
            Ok(true) => finish(store, &op, &raw, now)?,
            Ok(false) => {}
            // Offline, most likely. The next pass looks again.
            Err(error) => {
                log::info!("could not look for a message in Sent: {error:#}");
                break;
            }
        }
    }
    Ok(())
}

/// The person says a message that may have gone did arrive.
pub fn confirm_sent(store: &Store, id: i64, now: i64) -> Result<()> {
    let op = store
        .uncertain_sends(None, now)?
        .into_iter()
        .find(|op| op.id == id);
    match op {
        Some(op) => match queued_message(store, &op) {
            Ok(raw) => finish(store, &op, &raw, now),
            Err(_) => store.set_op_state(id, "done", None, now),
        },
        None => store.set_op_state(id, "done", None, now),
    }
}

/// Delivered: the copy goes to the local Sent mailbox so it is visible offline (E7.11).
fn finish(store: &Store, op: &OpRow, raw: &[u8], now: i64) -> Result<()> {
    if let Err(error) = record_sent_copy(store, op.account_id, raw, now) {
        log::warn!("could not record the sent copy: {error:#}");
    }
    store.set_op_state(op.id, "done", None, now)
}

/// Insert the just-sent message into the local Sent mailbox (E7.11). Best-effort: a failure here
/// must not turn a delivered send into a retry.
fn record_sent_copy(store: &Store, account_id: i64, raw: &[u8], now: i64) -> Result<()> {
    let parsed = snail_core::mime::parse_raw(raw).ok();
    // The account's own Sent folder (iCloud's is `Sent Messages`), not a second local one.
    let mailbox = match store.mailbox_by_kind(account_id, "sent")? {
        Some((id, _)) => id,
        None => store.ensure_mailbox(account_id, "Sent", "sent")?,
    };
    let hash = store.cache().put(raw)?;
    let message = NewMessage {
        account_id,
        mailbox_id: Some(mailbox),
        provider: Some(ProviderRef::Gmail {
            id: format!("sent-{hash}"),
            thread_id: None,
            history_id: None,
        }),
        // The Message-ID is how the real copy finds and replaces this stand-in when the
        // provider's Sent folder syncs (`Store::delete_sent_placeholder`).
        message_id: parsed.as_ref().and_then(|parsed| parsed.message_id.clone()),
        in_reply_to: parsed
            .as_ref()
            .and_then(|parsed| parsed.in_reply_to.clone()),
        references: parsed.as_ref().and_then(|parsed| parsed.references.clone()),
        subject: parsed.as_ref().and_then(|parsed| parsed.subject.clone()),
        from_name: parsed.as_ref().and_then(|parsed| parsed.from_name.clone()),
        from_addr: parsed.as_ref().and_then(|parsed| parsed.from_addr.clone()),
        to_json: parsed
            .as_ref()
            .and_then(|parsed| serde_json::to_string(&parsed.to).ok()),
        date: Some(now),
        preview: parsed.as_ref().and_then(|parsed| parsed.preview.clone()),
        unread: false,
        has_attachments: parsed
            .as_ref()
            .is_some_and(|parsed| !parsed.attachments.is_empty()),
        body_text: parsed
            .as_ref()
            .and_then(|parsed| parsed.plain.clone())
            .map(|plain| snail_core::mime::search_text(&plain)),
        raw_hash: Some(hash),
        ..Default::default()
    };
    store.insert_message_if_new(&message)?;
    store.recount_mailbox(mailbox)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, bail};
    use snail_core::providers::{Changes, OpOutcome, RawMessage, RemoteOp};
    use snail_core::store::{NewOp, SyncState};

    struct FakeProvider {
        succeeds: bool,
    }

    impl MailProvider for FakeProvider {
        fn list_changes(&self, _cursor: &SyncState) -> Result<Changes> {
            Ok(Changes::default())
        }
        fn fetch_raw(&self, _ids: &[String]) -> Result<Vec<RawMessage>> {
            Ok(Vec::new())
        }
        fn apply(&self, _ops: &[RemoteOp]) -> Result<Vec<OpOutcome>> {
            Ok(Vec::new())
        }
        fn send(&self, _raw: &[u8]) -> Result<()> {
            if self.succeeds {
                Ok(())
            } else {
                bail!("smtp said no")
            }
        }
    }

    fn queued_send(store: &Store, raw: &[u8], key: &str) {
        let hash = store.cache().put(raw).unwrap();
        store
            .enqueue_op(&NewOp {
                account_id: 1,
                target_kind: "message".into(),
                target_id: None,
                operation: "send".into(),
                payload_json: Some(format!("{{\"raw_hash\":\"{hash}\"}}")),
                idempotency_key: key.into(),
                now: 0,
            })
            .unwrap();
    }

    #[test]
    fn scheduled_delivery_survives_restart_but_never_drains_early_or_for_the_wrong_account() {
        let temp = tempfile::tempdir().unwrap();
        let paths = snail_core::paths::Paths {
            config: temp.path().join("config"),
            cache: temp.path().join("cache"),
            log: temp.path().join("log"),
        };
        let store = Store::open(&paths).unwrap();
        let scheduled = store
            .insert_account("gmail", "later@example.com", None, 0)
            .unwrap();
        let immediate = store
            .insert_account("gmail", "now@example.com", None, 0)
            .unwrap();
        let hash = store
            .cache()
            .put(b"Subject: Scheduled\r\n\r\nMessage")
            .unwrap();
        store
            .enqueue_delivery(scheduled, &hash, None, Some(120), "Scheduled", 100)
            .unwrap();
        store
            .enqueue_delivery(immediate, &hash, None, None, "Now", 101)
            .unwrap();
        drop(store);
        let store = Store::open(&paths).unwrap();
        let provider = FakeProvider { succeeds: true };
        assert_eq!(store.scheduled_sends().unwrap()[0].subject, "Scheduled");
        assert_eq!(
            drain_sends_for(&store, &provider, Some(immediate), 1, 110)
                .unwrap()
                .sent,
            1
        );
        assert_eq!(
            drain_sends_for(&store, &provider, Some(scheduled), 1, 119)
                .unwrap()
                .sent,
            0
        );
        assert_eq!(
            store.due_scheduled_send_accounts(120).unwrap(),
            vec![scheduled]
        );
        assert_eq!(
            drain_sends_for(&store, &provider, Some(scheduled), 1, 120)
                .unwrap()
                .sent,
            1
        );
        assert_eq!(
            drain_sends_for(&store, &provider, Some(scheduled), 1, 121)
                .unwrap()
                .sent,
            0
        );
    }

    #[test]
    fn cancelling_a_scheduled_send_restores_its_editable_draft() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "later@example.com", None, 0)
            .unwrap();
        let raw = b"From: later@example.com\r\nSubject: Scheduled\r\n\r\nEditable";
        let (id, hash) = store
            .save_editable_draft(account, None, raw, true, 100)
            .unwrap();
        store
            .enqueue_delivery(
                account,
                &hash,
                Some((id, &hash)),
                Some(120),
                "Scheduled",
                101,
            )
            .unwrap();
        let queue = store.scheduled_sends().unwrap();
        assert!(store.cancel_scheduled_send(queue[0].id, 110).unwrap());
        assert!(!store.cancel_scheduled_send(queue[0].id, 111).unwrap());
        let drafts = store.draft_replicas(account).unwrap();
        let restored = drafts.iter().find(|draft| draft.message.is_some()).unwrap();
        assert!(restored.private);
        assert_eq!(
            store
                .raw_bytes(restored.message.unwrap())
                .unwrap()
                .as_deref(),
            Some(raw.as_slice())
        );
        assert!(store.due_sends(None, 10, 120).unwrap().is_empty());
    }

    #[test]
    fn a_queued_send_is_delivered_and_marked_done() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        queued_send(&store, b"raw message", "send:1");

        let report = drain_sends(&store, &FakeProvider { succeeds: true }, 10, 0).unwrap();
        assert_eq!(
            report,
            SendReport {
                sent: 1,
                ..Default::default()
            }
        );
        // A delivered op is no longer pending.
        assert!(store.pending_ops(10).unwrap().is_empty());
        // The sent copy landed in the local Sent mailbox (E7.11).
        let sent = store.mailbox_id(1, "Sent").unwrap().unwrap();
        assert_eq!(store.page(sent, 10, 0).unwrap().len(), 1);
    }

    #[test]
    fn failures_retry_until_the_cap_then_go_dead() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        queued_send(&store, b"raw message", "send:1");
        let provider = FakeProvider { succeeds: false };

        // The first four attempts leave it retryable.
        for _ in 0..MAX_ATTEMPTS - 1 {
            let report = drain_sends(&store, &provider, 10, 0).unwrap();
            assert_eq!(report.failed, 1);
        }
        // The fifth moves it to the dead-letter state.
        let report = drain_sends(&store, &provider, 10, 0).unwrap();
        assert_eq!(report.dead, 1);
        assert_eq!(store.op_counts().unwrap().dead, 1);
        assert!(
            store.pending_ops(10).unwrap().is_empty(),
            "dead ops are not retried"
        );
    }

    #[test]
    fn an_op_with_no_raw_hash_is_dead_lettered_rather_than_looping() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        store
            .enqueue_op(&NewOp {
                account_id: 1,
                target_kind: "message".into(),
                target_id: None,
                operation: "send".into(),
                payload_json: Some("{}".into()),
                idempotency_key: "send:bad".into(),
                now: 0,
            })
            .unwrap();
        let report = drain_sends(&store, &FakeProvider { succeeds: true }, 10, 0).unwrap();
        assert_eq!(report.dead, 1);
    }
}
