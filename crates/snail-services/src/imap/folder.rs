//! Folder sync: one IMAP mailbox brought in line with the server (plan.md E4.13, E4.14, E4.23).
//!
//! **CONDSTORE + UID diff** (owner, 2026-12-03): flag changes come from `FETCH … (CHANGEDSINCE)`,
//! new mail from `UID SEARCH UID <uidnext>:*`, and deletions from comparing the server's UID set
//! with ours. QRESYNC would save the comparison, but no Rust crate issues it and the 30-day window
//! keeps the UID set small enough that the round trip costs nothing that matters.
//!
//! Crash safety (E4.23) comes from ordering, not transactions: imports are idempotent (keyed by
//! mailbox + UIDVALIDITY + UID), and the folder's cursor — UIDVALIDITY, HIGHESTMODSEQ, UIDNEXT — is
//! written only after everything it vouches for is in the store. A pass killed at any point
//! re-runs from the last committed cursor and converges.

use std::collections::{HashMap, HashSet};

use async_imap::imap_proto::{MailboxDatum, Response, Status};
use async_imap::types::NameAttribute;
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};

use snail_core::mime;
use snail_core::store::{NewMessage, ProviderRef, Store, SyncState};

use super::session::{Connection, ImapResult, classify, imap_date, uid_set, with_timeout};

/// `sync_state.kind` for IMAP folder cursors; `collection` is the mailbox name.
pub const STATE_KIND: &str = "imap";
/// `sync_state.kind` for a folder's complete-history walk (backlog E23.9): `uidvalidity` is the
/// epoch it walked, and `full_resync_needed` stays set until every older message is stored.
pub const HISTORY_KIND: &str = "imap-history";

/// Bodies fetched per `UID FETCH`. iCloud has no COMPRESS=DEFLATE (E4.19), so a batch is the raw
/// size on the wire; twenty keeps one round trip well under the per-command timeout.
const FETCH_BATCH: usize = 20;

/// The part of the folder cursor `sync_state` has no column for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Cursor {
    uidnext: Option<u32>,
    /// What the server said when the folder was last brought fully in line with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settled: Option<Settled>,
}

/// A folder's `SELECT` answer after a full comparison. While it stays the same nothing has
/// arrived (UIDNEXT), gone (the count, as nothing arrived) or changed its flags (HIGHESTMODSEQ),
/// so comparing again would find nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Settled {
    uidnext: u32,
    exists: u32,
    modseq: u64,
    /// When, as epoch seconds: see `COMPARE_EVERY`.
    at: i64,
}

impl Settled {
    fn still_holds(&self, now: &Settled) -> bool {
        (self.uidnext, self.exists, self.modseq) == (now.uidnext, now.exists, now.modseq)
            && (0..COMPARE_EVERY).contains(&(now.at - self.at))
    }
}

/// Compare a folder in full at least this often, in seconds, in case a server's numbers miss
/// something.
const COMPARE_EVERY: i64 = 3_600;

/// How far a folder's complete-history walk has come.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Walk {
    /// Every message with this UID or a higher one has been dealt with.
    below: Option<u32>,
}

/// UIDs the history walk asks about at a time, at first. Gaps make it ask for more.
const WALK_WINDOW: u32 = 2_000;

/// One stored mailbox to sync.
#[derive(Clone, Debug)]
pub struct Folder {
    pub id: i64,
    pub account_id: i64,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderReport {
    pub inserted: usize,
    pub deleted: usize,
    pub reflagged: usize,
    /// UIDVALIDITY changed: every cached UID was discarded and the folder pulled again (E4.14).
    pub uidvalidity_reset: bool,
    /// More new mail is waiting than this pass's budget allowed.
    pub more: bool,
    /// This was the folder's first pull (or a full resync).
    pub first: bool,
    /// Older messages stored by the complete-history walk (E23.9).
    pub history_inserted: usize,
    /// The walk has more to fetch than this pass's budget allowed.
    pub history_more: bool,
}

/// Sync one folder. `budget` caps how many bodies are fetched (shared across a pass's folders) and
/// is decremented; `since` is the backfill window's start, as epoch seconds.
pub async fn sync_folder(
    conn: &mut Connection,
    store: &Store,
    folder: &Folder,
    since: i64,
    budget: &mut usize,
    progress: &mut dyn FnMut(usize, usize),
) -> anyhow::Result<FolderReport> {
    let mut report = FolderReport::default();
    let state = store.get_sync_state(folder.account_id, STATE_KIND, &folder.name)?;
    let selected = conn.select(&folder.name).await?;
    let uidvalidity = selected.uid_validity.unwrap_or_default();

    let stale_epoch = state
        .as_ref()
        .and_then(|state| state.uidvalidity)
        .is_some_and(|known| known != i64::from(uidvalidity));
    let fresh = state
        .as_ref()
        .is_none_or(|state| state.full_resync_needed || stale_epoch);
    let cursor: Cursor = state
        .as_ref()
        .filter(|_| !fresh)
        .and_then(|state| state.cursor_json.as_deref())
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let known_modseq = state
        .as_ref()
        .filter(|_| !fresh)
        .and_then(|state| state.highest_modseq)
        .map(|modseq| modseq as u64);
    report.first = fresh;

    let current = match (selected.uid_next, selected.highest_modseq) {
        (Some(uidnext), Some(modseq)) if conn.caps.condstore => Some(Settled {
            uidnext,
            exists: selected.exists,
            modseq,
            at: now(),
        }),
        _ => None,
    };
    if let (Some(settled), Some(current)) = (&cursor.settled, &current)
        && settled.still_holds(current)
        && let Some(state) = state
    {
        // Nothing to compare, but the folder was checked: the sidebar shows when.
        store.set_sync_state(&SyncState {
            last_sync: Some(now()),
            ..state
        })?;
        return Ok(report);
    }

    // E4.14: a new UIDVALIDITY means every UID we hold for this folder names nothing. Rows still
    // carrying an older epoch (from before a reset that was interrupted) go the same way. Rows
    // with a local change in flight are spared; the change resolves them.
    let rows = store.imap_rows(folder.id)?;
    let stale: Vec<i64> = rows
        .iter()
        .filter(|row| row.uidvalidity != uidvalidity && !row.outstanding)
        .map(|row| row.message_id)
        .collect();
    if !stale.is_empty() {
        report.uidvalidity_reset = stale_epoch;
        report.deleted += store.delete_imap_rows(&stale)?;
    }
    // A row with a local change in flight is skipped below, so it has to be looked at again.
    let outstanding = rows.iter().any(|row| row.outstanding);
    let local: HashMap<u32, snail_core::store::ImapRow> = rows
        .into_iter()
        .filter(|row| row.uidvalidity == uidvalidity)
        .map(|row| (row.uid, row))
        .collect();

    // Deletions: whatever we hold that the server no longer lists. `n:*` always returns at least
    // the highest UID in the folder, so the range is asked from our lowest one.
    if let Some(lowest) = local.keys().min().copied() {
        let on_server = conn.uid_search(&format!("UID {lowest}:*")).await?;
        let gone: Vec<i64> = local
            .values()
            .filter(|row| !row.outstanding && !on_server.contains(&row.uid))
            .map(|row| row.message_id)
            .collect();
        if !gone.is_empty() {
            report.deleted += store.delete_imap_rows(&gone)?;
        }
    }

    // Flags: only what changed since the last pass when CONDSTORE allows, otherwise everything we
    // hold (cheap inside the 30-day window).
    if let Some(lowest) = local.keys().min().copied() {
        let query = match (conn.caps.condstore, known_modseq) {
            (true, Some(modseq)) => format!("(UID FLAGS) (CHANGEDSINCE {modseq})"),
            _ => "(UID FLAGS)".to_string(),
        };
        let changes: Vec<(u32, bool, bool)> = conn
            .uid_fetch(&format!("{lowest}:*"), &query)
            .await?
            .into_iter()
            .map(|fetched| (fetched.uid, !fetched.seen, fetched.flagged))
            .collect();
        for (uid, unread, starred) in changes {
            let Some(row) = local.get(&uid) else { continue };
            // A local change still on its way up wins over the server's stale view (E8.4).
            if row.outstanding || (row.unread == unread && row.starred == starred) {
                continue;
            }
            store.set_message_flags(row.message_id, unread, starred)?;
            report.reflagged += 1;
        }
    }

    // New mail: everything past the last UIDNEXT, or the backfill window on a first pull.
    let candidates: HashSet<u32> = match (fresh, cursor.uidnext) {
        (false, Some(uidnext)) => conn
            .uid_search(&format!("UID {uidnext}:*"))
            .await?
            .into_iter()
            .filter(|uid| *uid >= uidnext)
            .collect(),
        _ => {
            conn.uid_search(&format!("SINCE {}", imap_date(since)))
                .await?
        }
    };
    let mut wanted: Vec<u32> = candidates
        .into_iter()
        .filter(|uid| !local.contains_key(uid))
        .collect();
    // Newest first, so a slow first pull shows today's mail before last month's.
    wanted.sort_unstable_by(|left, right| right.cmp(left));
    let total = wanted.len();
    if wanted.len() > *budget {
        wanted.truncate(*budget);
        report.more = true;
    }
    *budget -= wanted.len();

    let mut done = 0;
    for chunk in wanted.chunks(FETCH_BATCH) {
        let fetched = conn
            .uid_fetch(&uid_set(chunk), "(UID FLAGS INTERNALDATE BODY.PEEK[])")
            .await?;
        for message in fetched {
            let Some(raw) = message.body.as_deref() else {
                continue;
            };
            if import(
                store,
                folder,
                uidvalidity,
                message.uid,
                raw,
                !message.seen,
                message.flagged,
                message.internal_date,
            )? {
                report.inserted += 1;
            }
        }
        done += chunk.len();
        store.recount_mailbox(folder.id)?;
        progress(done, total);
    }

    // The cursor goes last (E4.23). UIDNEXT only advances once every new message below it is
    // stored; HIGHESTMODSEQ and UIDVALIDITY are safe to record as soon as the flags are applied.
    let complete = !report.more;
    let uidnext = if complete {
        selected.uid_next.or(cursor.uidnext)
    } else {
        cursor.uidnext
    };
    store.set_sync_state(&SyncState {
        account_id: folder.account_id,
        kind: STATE_KIND.into(),
        collection: folder.name.clone(),
        cursor_json: Some(serde_json::to_string(&Cursor {
            uidnext,
            settled: current.filter(|_| complete && !outstanding),
        })?),
        uidvalidity: Some(i64::from(uidvalidity)),
        highest_modseq: if fresh && !complete {
            // A first pull cut short has not seen every flag in the folder yet.
            None
        } else {
            selected.highest_modseq.map(|modseq| modseq as i64)
        },
        // A first pull is only finished when its whole window is in.
        full_resync_needed: fresh && !complete,
        last_sync: Some(now()),
        ..Default::default()
    })?;
    store.recount_mailbox(folder.id)?;
    Ok(report)
}

/// One slice of a folder's complete history (E23.9): every message on the server that is not
/// stored yet, newest first, up to `budget`. Runs only after the folder's live pull has finished,
/// so new mail never waits behind old. Resumable: the walk goes down through the UIDs and records
/// how far it has come, so a slice costs the same however large the folder is. A new UIDVALIDITY
/// starts it over.
pub async fn history_slice(
    conn: &mut Connection,
    store: &Store,
    folder: &Folder,
    budget: &mut usize,
    progress: &mut dyn FnMut(usize, usize),
) -> anyhow::Result<FolderReport> {
    let mut report = FolderReport::default();
    if *budget == 0 {
        report.history_more = true;
        return Ok(report);
    }
    let selected = conn.select(&folder.name).await?;
    let uidvalidity = i64::from(selected.uid_validity.unwrap_or_default());
    let live_ready = store
        .get_sync_state(folder.account_id, STATE_KIND, &folder.name)?
        .is_some_and(|state| !state.full_resync_needed && state.uidvalidity == Some(uidvalidity));
    if !live_ready {
        return Ok(report);
    }
    let state = store
        .get_sync_state(folder.account_id, HISTORY_KIND, &folder.name)?
        .filter(|state| state.uidvalidity == Some(uidvalidity));
    if state
        .as_ref()
        .is_some_and(|state| !state.full_resync_needed)
    {
        return Ok(report);
    }
    let walk: Walk = state
        .and_then(|state| state.cursor_json)
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let mut below = match walk.below.or(selected.uid_next) {
        Some(below) => below,
        // A server that does not say UIDNEXT: `*` is its highest UID.
        None => conn
            .uid_search("UID *")
            .await?
            .into_iter()
            .max()
            .map_or(1, |highest| highest.saturating_add(1)),
    };
    let left = (selected.exists as usize)
        .saturating_sub(store.imap_message_count(folder.id, uidvalidity as u32)?);
    let mut window = WALK_WINDOW;
    let mut done = 0;
    while below > 1 && *budget > 0 {
        let range = below.saturating_sub(window).max(1)..=below - 1;
        let held = store.imap_uids_in(folder.id, uidvalidity as u32, range.clone())?;
        let mut older: Vec<u32> = conn
            .uid_search(&format!("UID {}:{}", range.start(), range.end()))
            .await?
            .into_iter()
            .filter(|uid| range.contains(uid) && !held.contains(uid))
            .collect();
        older.sort_unstable_by(|left, right| right.cmp(left));
        let whole = older.len() <= *budget;
        older.truncate(*budget);
        *budget -= older.len();
        for chunk in older.chunks(FETCH_BATCH) {
            let fetched = conn
                .uid_fetch(&uid_set(chunk), "(UID FLAGS INTERNALDATE BODY.PEEK[])")
                .await?;
            for message in fetched {
                let Some(raw) = message.body.as_deref() else {
                    continue;
                };
                if import(
                    store,
                    folder,
                    uidvalidity as u32,
                    message.uid,
                    raw,
                    !message.seen,
                    message.flagged,
                    message.internal_date,
                )? {
                    report.history_inserted += 1;
                }
            }
            done += chunk.len();
            progress(done, left.max(done));
        }
        below = match older.last() {
            Some(lowest) if !whole => *lowest,
            _ => *range.start(),
        };
        // Nothing much here: messages are far apart, or stored already. Look further at a time.
        if older.len() < FETCH_BATCH {
            window = window.saturating_mul(4);
        }
    }
    report.history_more = below > 1;
    if report.history_inserted > 0 {
        store.recount_mailbox(folder.id)?;
    }
    // Recorded after the slice is stored; finished only once the walk reaches the first UID.
    store.set_sync_state(&SyncState {
        account_id: folder.account_id,
        kind: HISTORY_KIND.into(),
        collection: folder.name.clone(),
        cursor_json: Some(serde_json::to_string(&Walk { below: Some(below) })?),
        uidvalidity: Some(uidvalidity),
        full_resync_needed: report.history_more,
        last_sync: Some(now()),
        ..Default::default()
    })?;
    Ok(report)
}

/// Store one fetched message. Returns whether it was new.
#[allow(clippy::too_many_arguments)]
pub fn import(
    store: &Store,
    folder: &Folder,
    uidvalidity: u32,
    uid: u32,
    raw: &[u8],
    unread: bool,
    starred: bool,
    internal_date: Option<i64>,
) -> anyhow::Result<bool> {
    if store.imap_message_exists(folder.id, uid, uidvalidity)? {
        return Ok(false);
    }
    let parsed = match mime::parse_raw(raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            // One unparseable message must not wedge the folder: keep it, with what we know.
            log::warn!("{} UID {uid}: {error:#}", folder.name);
            mime::ParsedMessage::default()
        }
    };
    if let Some(message_id) = parsed.message_id.as_deref() {
        // Our own sent message's local stand-in, now that the real copy has arrived (E7.11).
        store.delete_sent_placeholder(folder.account_id, message_id)?;
    }
    let ancestors: Vec<String> = parsed
        .references
        .iter()
        .flat_map(|references| references.split_whitespace())
        .chain(parsed.in_reply_to.as_deref())
        .map(mime::normalize_id)
        .filter(|id| !id.is_empty())
        .collect();
    let thread_id = match store.thread_for_references(folder.account_id, &ancestors)? {
        Some(thread) => thread,
        None => store.ensure_thread(folder.account_id, None, parsed.subject.as_deref())?,
    };
    let raw_hash = store.cache().put(raw)?;
    store.insert_message_if_new(&NewMessage {
        account_id: folder.account_id,
        mailbox_id: Some(folder.id),
        thread_id: Some(thread_id),
        provider: Some(ProviderRef::Imap {
            uid,
            uidvalidity,
            modseq: None,
        }),
        message_id: parsed.message_id,
        in_reply_to: parsed.in_reply_to,
        references: parsed.references,
        subject: parsed.subject,
        from_name: parsed.from_name,
        from_addr: parsed.from_addr,
        to_json: Some(serde_json::to_string(&parsed.to)?),
        date: parsed.date.or(internal_date),
        internal_date,
        preview: parsed.preview,
        unread,
        starred,
        has_attachments: !parsed.attachments.is_empty(),
        body_text: parsed.plain.map(|plain| mime::search_text(&plain)),
        raw_hash: Some(raw_hash),
        ..Default::default()
    })
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Every selectable mailbox on the server, with its kind (E4.18: special-use first, then name).
pub async fn list_folders(conn: &mut Connection) -> ImapResult<Vec<(String, String)>> {
    let timeout = conn.config.timeout;
    if conn.caps.special_use {
        let extended =
            with_timeout(timeout, list_with_special_use(conn), "LIST SPECIAL-USE").await?;
        match extended {
            Ok(folders) => return Ok(resolve_roles(folders)),
            Err(error) if error.kind == super::session::ImapErrorKind::Rejected => {}
            Err(error) => return Err(error),
        }
    }
    let names = with_timeout(
        timeout,
        async {
            let stream = conn
                .session
                .list(None, Some("*"))
                .await
                .map_err(|error| classify(error, "LIST"))?;
            stream
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| classify(error, "LIST"))
        },
        "LIST",
    )
    .await??;
    Ok(resolve_roles(
        names
            .iter()
            .filter_map(|name| map_listed(name.name(), name.attributes()))
            .collect(),
    ))
}

async fn list_with_special_use(conn: &mut Connection) -> ImapResult<Vec<ListedFolder>> {
    use super::session::{ImapError, ImapErrorKind};
    let tag = conn
        .session
        .run_command(r#"LIST "" "*" RETURN (SPECIAL-USE)"#)
        .await
        .map_err(|error| classify(error, "LIST SPECIAL-USE"))?;
    let mut folders = Vec::new();
    while let Some(response) = conn.session.read_response().await.map_err(|error| {
        ImapError::new(ImapErrorKind::Network, format!("read folder list: {error}"))
    })? {
        match response.parsed() {
            Response::MailboxData(MailboxDatum::List {
                name_attributes,
                name,
                ..
            }) => {
                if let Some(folder) = map_listed(name, name_attributes) {
                    folders.push(folder);
                }
            }
            Response::Done {
                tag: response_tag,
                status,
                ..
            } if response_tag == &tag => {
                if status == &Status::Ok {
                    return Ok(folders);
                }
                return Err(ImapError::new(
                    ImapErrorKind::Rejected,
                    "The server did not accept LIST SPECIAL-USE.",
                ));
            }
            _ => {}
        }
    }
    Err(ImapError::new(
        ImapErrorKind::Network,
        "The mail server closed while listing folders.",
    ))
}

struct ListedFolder {
    name: String,
    kind: snail_core::labels::MailboxKind,
    explicit_role: bool,
}

fn resolve_roles(folders: Vec<ListedFolder>) -> Vec<(String, String)> {
    let explicit = folders
        .iter()
        .filter(|folder| folder.explicit_role)
        .map(|folder| folder.kind.as_str())
        .collect::<HashSet<_>>();
    folders
        .into_iter()
        .map(|folder| {
            let kind = folder.kind.as_str();
            let kind = if !folder.explicit_role && explicit.contains(kind) {
                "other"
            } else {
                kind
            };
            (folder.name, kind.to_string())
        })
        .collect()
}

fn map_listed(name: &str, attributes: &[NameAttribute<'_>]) -> Option<ListedFolder> {
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::NoSelect))
    {
        return None;
    }
    let attributes: Vec<String> = attributes
        .iter()
        .map(|attribute| match attribute {
            NameAttribute::Sent => "\\Sent".into(),
            NameAttribute::Trash => "\\Trash".into(),
            NameAttribute::Drafts => "\\Drafts".into(),
            NameAttribute::Archive => "\\Archive".into(),
            NameAttribute::Junk => "\\Junk".into(),
            NameAttribute::All => "\\All".into(),
            other => format!("{other:?}"),
        })
        .collect();
    let kind = snail_core::providers::imap::resolve_kind(name, &attributes);
    Some(ListedFolder {
        name: name.to_string(),
        kind,
        explicit_role: name.eq_ignore_ascii_case("INBOX")
            || snail_core::labels::special_use(&attributes).is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_use_wins_over_localized_names_and_placeholders_are_skipped() {
        let folders = resolve_roles(
            [
                map_listed("Verzonden", &[NameAttribute::Sent]),
                map_listed("Sent", &[]),
                map_listed("Papierkorb", &[NameAttribute::Trash]),
                map_listed("Folder", &[NameAttribute::NoSelect]),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );
        assert_eq!(
            folders,
            [
                ("Verzonden".into(), "sent".into()),
                ("Sent".into(), "other".into()),
                ("Papierkorb".into(), "trash".into()),
            ]
        );
    }
}
