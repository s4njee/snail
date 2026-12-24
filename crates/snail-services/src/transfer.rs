//! Uploads mail that was moved or copied from another account (backlogv2 S7.5). The store keeps
//! the queue; each provider says how a message gets into one of its folders.

use anyhow::Result;
use snail_core::store::{Store, Transfer};

/// Send what waits for this account. `upload` returns `Ok(Some(reason))` when the server refused
/// the message for good. Any other error ends this run, to be tried again on the next pass, and
/// does not keep the account from fetching mail.
pub fn push(
    store: &Store,
    account: i64,
    now: i64,
    mut upload: impl FnMut(&Transfer) -> Result<Option<String>>,
) -> Result<usize> {
    let mut done = 0;
    let mut after = 0;
    while let Some(transfer) = store.next_transfer(account, after, now)? {
        after = transfer.op;
        match upload(&transfer) {
            Ok(None) => {
                store.finish_transfer(transfer.op, now)?;
                done += 1;
            }
            Ok(Some(refused)) => store.fail_transfer(transfer.op, &refused, true, now)?,
            Err(error) => {
                log::warn!("upload of a moved message: {error:#}");
                store.fail_transfer(transfer.op, &format!("{error:#}"), false, now)?;
                break;
            }
        }
    }
    Ok(done)
}

/// The Message-ID to look for when an earlier try may have got through.
pub fn sent_before(transfer: &Transfer) -> Option<String> {
    transfer
        .retry
        .then(|| snail_core::mime::parse_raw(&transfer.raw).ok()?.message_id)
        .flatten()
}
