//! Local triage pushed to an IMAP server (plan.md E8.4 over E4.19).
//!
//! Flags are `UID STORE`. A move is `UID MOVE` where the server has it and, on iCloud (which does
//! not), `UID COPY` + `STORE \Deleted` + `UID EXPUNGE` — UIDPLUS's `UID EXPUNGE` is what keeps the
//! expunge from also removing anything *another* client had marked deleted. Either way the server
//! hands back the message's UID in its new folder (`COPYUID`), and the row is re-pointed at it, so
//! the destination folder's next sync recognises the message instead of importing it again.

use std::collections::HashSet;

use snail_core::store::Store;
use snail_core::triage::{TriageAction, TriagePayload};

use super::session::{Connection, ImapError, ImapErrorKind, ImapResult, OwnedCode, quote};
use crate::outbox::MAX_ATTEMPTS;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushReport {
    pub pushed: usize,
    /// Refused by the server: dead-lettered, and the shell rolls the row back (E8.4).
    pub rejected: usize,
}

/// Push every settled triage op for the account, oldest first. A network failure stops the push
/// and leaves the rest pending for the next pass; a refusal dead-letters only that op.
pub async fn push_triage(
    conn: &mut Connection,
    store: &Store,
    account_id: i64,
    created_before: i64,
    now: i64,
) -> anyhow::Result<PushReport> {
    let mut report = PushReport::default();
    // Once one op for a message fails, later ops for it wait: they assume it happened.
    let mut blocked: HashSet<i64> = HashSet::new();
    for op in store.settled_ops(account_id, created_before, 100)? {
        if op.target_kind != "message" || op.operation == "send" {
            continue;
        }
        let Some(message_id) = op.target_id else {
            store.set_op_state(op.id, "done", None, now)?;
            continue;
        };
        if blocked.contains(&message_id) {
            continue;
        }
        let Some(payload) = op
            .payload_json
            .as_deref()
            .and_then(TriagePayload::from_json)
        else {
            store.set_op_state(op.id, "dead", Some("triage op without a payload"), now)?;
            report.rejected += 1;
            continue;
        };
        // Local-only rows (a sent stand-in) have no server copy to change.
        let Some(location) = store.imap_location(message_id)? else {
            store.set_op_state(op.id, "done", None, now)?;
            continue;
        };
        let (folder, uid, uidvalidity) = (
            location.server_folder.as_str(),
            location.uid,
            location.uidvalidity,
        );
        let result = match &payload.action {
            TriageAction::MarkRead(read) => {
                store_flag(conn, folder, uidvalidity, uid, "\\Seen", *read).await
            }
            TriageAction::MarkFlagged(flagged) => {
                store_flag(conn, folder, uidvalidity, uid, "\\Flagged", *flagged).await
            }
            TriageAction::Tag { tag, on } => match store.tag_keyword(*tag)? {
                Some(keyword) => store_tag(conn, folder, uidvalidity, uid, &keyword, *on).await,
                None => Ok(Moved::Nothing),
            },
            // Whatever the queued action said, the move to make is from where the server has the
            // message to where the row is filed now. Two quick moves therefore collapse into one,
            // and an undo that already put the row back needs no server move at all.
            TriageAction::Archive
            | TriageAction::Trash
            | TriageAction::Junk
            | TriageAction::NotJunk
            | TriageAction::Move { .. }
            | TriageAction::MoveTo { .. } => {
                if location.local_folder.is_empty() || location.local_folder == folder {
                    Ok(Moved::Nothing)
                } else {
                    move_row(conn, &location, uidvalidity, uid).await
                }
            }
        };
        match result {
            Ok(outcome) => {
                store.set_op_state(op.id, "done", None, now)?;
                match outcome {
                    Moved::To { uid, uidvalidity } => {
                        store.set_imap_location(
                            message_id,
                            &location.local_folder,
                            uid,
                            uidvalidity,
                        )?;
                    }
                    // No COPYUID: the server did not say where it went. Drop the row and let
                    // the destination's sync import it under its real UID.
                    Moved::Unknown => {
                        store.delete_imap_rows(&[message_id])?;
                    }
                    Moved::Nothing => {}
                }
                report.pushed += 1;
            }
            Err(error) if error.kind == ImapErrorKind::Rejected => {
                store.set_op_state(op.id, "dead", Some(&error.to_string()), now)?;
                blocked.insert(message_id);
                report.rejected += 1;
            }
            Err(error) => {
                let state = if op.attempts + 1 >= MAX_ATTEMPTS {
                    "dead"
                } else {
                    "pending"
                };
                store.set_op_state(op.id, state, Some(&error.to_string()), now)?;
                // The connection is in doubt; everything else waits for the next pass.
                return Err(error.into());
            }
        }
    }
    Ok(report)
}

/// Move a message to where its row is filed.
async fn move_row(
    conn: &mut Connection,
    location: &snail_core::store::ImapLocation,
    uidvalidity: u32,
    uid: u32,
) -> ImapResult<Moved> {
    let (source, target) = (&location.server_folder, &location.local_folder);
    let label = location.local_kind == "label";
    if conn.caps.gmail && location.server_kind == "sent" && location.local_kind == "archive" {
        return Err(ImapError::new(
            ImapErrorKind::Rejected,
            "Gmail keeps sent mail in Sent Mail.",
        ));
    }
    let wire = if label {
        crate::mailboxes::imap_wire_name(target)
    } else {
        target.clone()
    };
    let moved = move_message(conn, source, &wire, uidvalidity, uid).await?;
    // A label's folder is not synced: the message comes back through All Mail, with its label.
    Ok(moved.filter(|_| !label).unwrap_or(Moved::Unknown))
}

enum Moved {
    Nothing,
    To { uid: u32, uidvalidity: u32 },
    Unknown,
}

/// Whether a folder whose `PERMANENTFLAGS` are these keeps a keyword for good.
fn keeps_keyword<'a>(permanent: impl IntoIterator<Item = &'a str>, keyword: &str) -> bool {
    let mut any = false;
    for flag in permanent {
        any = true;
        if flag == "\\*" || flag.eq_ignore_ascii_case(keyword) {
            return true;
        }
    }
    // RFC 3501 6.3.1: without PERMANENTFLAGS every flag is assumed to be kept.
    !any
}

async fn store_tag(
    conn: &mut Connection,
    folder: &str,
    uidvalidity: u32,
    uid: u32,
    keyword: &str,
    set: bool,
) -> ImapResult<Moved> {
    let mailbox = select_for(conn, folder, uidvalidity).await?;
    let permanent: Vec<String> = mailbox
        .permanent_flags
        .iter()
        .map(|flag| match flag {
            async_imap::types::Flag::MayCreate => "\\*".to_owned(),
            async_imap::types::Flag::Custom(name) => name.to_string(),
            _ => String::new(),
        })
        .collect();
    if set
        && snail_core::tags::label_name(keyword).is_none()
        && !keeps_keyword(permanent.iter().map(String::as_str), keyword)
    {
        return Err(ImapError::new(
            ImapErrorKind::Rejected,
            "This mail server does not keep tags.",
        ));
    }
    let sign = if set { "+" } else { "-" };
    if let Some(label) = snail_core::tags::label_name(keyword) {
        conn.command_codes(&format!(
            "UID STORE {uid} {sign}X-GM-LABELS.SILENT ({})",
            quote(label)
        ))
        .await?;
        return Ok(Moved::Nothing);
    }
    conn.command_codes(&format!("UID STORE {uid} {sign}FLAGS.SILENT ({keyword})"))
        .await?;
    Ok(Moved::Nothing)
}

/// Select a folder for writing, refusing if the UID we hold belongs to an older epoch (E4.14):
/// acting on it would touch whatever message now carries that number.
async fn select_for(
    conn: &mut Connection,
    folder: &str,
    uidvalidity: u32,
) -> ImapResult<async_imap::types::Mailbox> {
    let mailbox = conn.select(folder).await?;
    if mailbox.uid_validity != Some(uidvalidity) {
        return Err(ImapError::new(
            ImapErrorKind::Rejected,
            format!("{folder} changed UIDVALIDITY; the stored UID no longer names this message"),
        ));
    }
    Ok(mailbox)
}

async fn store_flag(
    conn: &mut Connection,
    folder: &str,
    uidvalidity: u32,
    uid: u32,
    flag: &str,
    set: bool,
) -> ImapResult<Moved> {
    select_for(conn, folder, uidvalidity).await?;
    let sign = if set { "+" } else { "-" };
    conn.command_codes(&format!("UID STORE {uid} {sign}FLAGS.SILENT ({flag})"))
        .await?;
    Ok(Moved::Nothing)
}

/// Move one message between folders. `Ok(None)` means it moved but the server reported no new
/// UID (no UIDPLUS).
async fn move_message(
    conn: &mut Connection,
    source: &str,
    destination: &str,
    uidvalidity: u32,
    uid: u32,
) -> ImapResult<Option<Moved>> {
    select_for(conn, source, uidvalidity).await?;
    let target = quote(destination);
    let codes = if conn.use_move() {
        conn.command_codes(&format!("UID MOVE {uid} {target}"))
            .await?
    } else {
        // E4.19: iCloud has no MOVE.
        let codes = conn
            .command_codes(&format!("UID COPY {uid} {target}"))
            .await?;
        conn.command_codes(&format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"))
            .await?;
        if conn.caps.uidplus {
            conn.command_codes(&format!("UID EXPUNGE {uid}")).await?;
        }
        // Without UIDPLUS a plain EXPUNGE would also purge messages another client marked
        // \Deleted, so the copy stays flagged until that client (or the server) expunges it.
        codes
    };
    Ok(codes.into_iter().find_map(|code| match code {
        OwnedCode::CopyUid {
            uidvalidity,
            source,
            destination,
        } => source
            .iter()
            .position(|moved| *moved == uid)
            .and_then(|index| destination.get(index))
            .map(|uid| Moved::To {
                uid: *uid,
                uidvalidity,
            }),
        _ => None,
    }))
}
