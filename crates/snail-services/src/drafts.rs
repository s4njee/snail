//! Reconcile local draft revisions against a complete provider snapshot.
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use snail_core::store::{DraftReplica, RemoteDraft, Store};

pub trait DraftProvider {
    fn list(&mut self) -> Result<Vec<RemoteDraft>>;
    fn raw(&mut self, draft: &RemoteDraft) -> Result<Vec<u8>>;
    fn write(&mut self, old: Option<&RemoteDraft>, raw: &[u8]) -> Result<RemoteDraft>;
    fn delete(&mut self, draft: &RemoteDraft) -> Result<()>;
}

impl DraftProvider for &snail_core::providers::gmail::GmailClient {
    fn list(&mut self) -> Result<Vec<RemoteDraft>> {
        self.remote_drafts()
    }
    fn raw(&mut self, draft: &RemoteDraft) -> Result<Vec<u8>> {
        self.remote_draft_raw(draft)
    }
    fn write(&mut self, old: Option<&RemoteDraft>, raw: &[u8]) -> Result<RemoteDraft> {
        self.put_remote_draft(old, raw)
    }
    fn delete(&mut self, draft: &RemoteDraft) -> Result<()> {
        self.delete_remote_draft(draft)
    }
}

pub fn reconcile(
    store: &Store,
    account: i64,
    mailbox: i64,
    provider: &mut impl DraftProvider,
    now: i64,
) -> Result<usize> {
    store.note_draft_sync_attempt(account, now)?;
    let list = provider.list()?;
    let known = list
        .iter()
        .map(|draft| (draft.id.as_str(), draft))
        .collect::<HashMap<_, _>>();
    anyhow::ensure!(
        known.len() == list.len(),
        "Draft listing repeated an identity"
    );
    let initial = store.draft_replicas(account)?;
    let linked = initial
        .iter()
        .filter_map(|item| item.remote_id.as_deref())
        .collect::<HashSet<_>>();
    let mut recovered = HashSet::new();
    let mut changed = 0;
    // Pull unknown drafts before attempting creates. This also recovers an already accepted
    // create whose response was lost, instead of blindly posting a second copy.
    for remote in list
        .iter()
        .filter(|item| !linked.contains(item.id.as_str()))
    {
        let raw = provider.raw(remote)?;
        let hash = snail_core::cache::hash_bytes(&raw);
        let stamped = snail_core::mime::draft_revision(&raw);
        let replica = initial.iter().find(|item| {
            !item.private
                && item.dirty()
                && !recovered.contains(&item.id)
                && item
                    .raw_hash
                    .as_deref()
                    .is_some_and(|local| local == hash || stamped.as_deref() == Some(local))
                && item.remote().is_none_or(|old| {
                    known
                        .get(old.id.as_str())
                        .is_none_or(|found| **found == old)
                })
        });
        if let Some(replica) = replica {
            if let Some(old) = replica
                .remote()
                .filter(|old| known.contains_key(old.id.as_str()))
            {
                provider.delete(&old)?;
            }
            store.note_draft_upload(replica.id, remote, replica.raw_hash.as_deref().unwrap())?;
            recovered.insert(replica.id);
        } else {
            changed +=
                usize::from(store.import_remote_draft(account, mailbox, None, remote, &raw, now)?);
        }
    }

    for item in initial.iter().filter(|item| !recovered.contains(&item.id)) {
        let Some(old) = item.remote() else {
            if item.message.is_none() {
                store.remove_draft_replica(item)?;
            } else if !item.private {
                upload(store, provider, item, None)?;
            }
            continue;
        };
        match known.get(old.id.as_str()).copied() {
            None if item.private || (item.message.is_some() && item.dirty()) => {
                store.unlink_draft(item.id)?;
                if !item.private {
                    upload(store, provider, item, None)?;
                }
            }
            None => changed += usize::from(store.remove_draft_replica(item)?),
            Some(current) if *current == old && (item.private || item.message.is_none()) => {
                provider.delete(current)?;
                if item.message.is_none() {
                    store.remove_draft_replica(item)?;
                } else {
                    store.unlink_draft(item.id)?;
                }
            }
            Some(current) if *current == old => {
                if item.dirty() {
                    upload(store, provider, item, Some(current))?;
                }
            }
            Some(current) => {
                let raw = provider.raw(current)?;
                if !item.private
                    && item.dirty()
                    && item.raw_hash.as_deref().is_some_and(|hash| {
                        snail_core::mime::draft_revision(&raw).as_deref() == Some(hash)
                    })
                {
                    store.note_draft_upload(item.id, current, item.raw_hash.as_deref().unwrap())?;
                } else if item.private || (item.message.is_some() && item.dirty()) {
                    // Keep both versions. The phone's newer draft keeps its identity.
                    store.unlink_draft(item.id)?;
                    changed += usize::from(
                        store.import_remote_draft(account, mailbox, None, current, &raw, now)?,
                    );
                    if !item.private {
                        upload(store, provider, item, None)?;
                    }
                } else {
                    changed += usize::from(store.import_remote_draft(
                        account,
                        mailbox,
                        Some(item),
                        current,
                        &raw,
                        now,
                    )?);
                }
            }
        }
    }
    store.remove_legacy_draft_copies(account, mailbox)?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Phone {
        next: usize,
        entries: HashMap<String, (RemoteDraft, Vec<u8>)>,
    }

    impl DraftProvider for Phone {
        fn list(&mut self) -> Result<Vec<RemoteDraft>> {
            Ok(self
                .entries
                .values()
                .map(|(entry, _)| entry.clone())
                .collect())
        }
        fn raw(&mut self, draft: &RemoteDraft) -> Result<Vec<u8>> {
            Ok(self.entries[&draft.id].1.clone())
        }
        fn write(&mut self, old: Option<&RemoteDraft>, raw: &[u8]) -> Result<RemoteDraft> {
            self.next += 1;
            let draft = RemoteDraft {
                id: old
                    .map(|old| old.id.clone())
                    .unwrap_or_else(|| self.next.to_string()),
                version: self.next.to_string(),
            };
            self.entries
                .insert(draft.id.clone(), (draft.clone(), raw.to_vec()));
            Ok(draft)
        }
        fn delete(&mut self, draft: &RemoteDraft) -> Result<()> {
            self.entries.remove(&draft.id);
            Ok(())
        }
    }

    fn raw(body: &str) -> Vec<u8> {
        format!("From: me@example.net\r\nTo: you@example.net\r\nSubject: Draft\r\nMessage-ID: <draft@snail>\r\n\r\n{body}\r\n").into_bytes()
    }

    #[test]
    fn a_phone_and_editor_round_trip_and_keep_both_conflicting_revisions() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.net", None, 0)
            .unwrap();
        let mailbox = store.ensure_mailbox(account, "Drafts", "drafts").unwrap();
        let mut phone = Phone::default();
        let remote = phone.write(None, &raw("Phone began")).unwrap();
        reconcile(&store, account, mailbox, &mut phone, 1).unwrap();
        let replica = store.draft_replicas(account).unwrap().pop().unwrap();
        let id = replica.message.unwrap();
        let (edited, hash) = store
            .save_editable_draft(
                account,
                Some((id, replica.raw_hash.as_deref().unwrap())),
                &raw("Snail edit"),
                false,
                2,
            )
            .unwrap();
        assert_eq!(edited, id);
        reconcile(&store, account, mailbox, &mut phone, 3).unwrap();
        assert_eq!(phone.raw(&remote).unwrap(), raw("Snail edit"));
        phone.write(Some(&remote), &raw("Phone continued")).unwrap();
        store
            .save_editable_draft(
                account,
                Some((id, &hash)),
                &raw("Snail continued"),
                false,
                4,
            )
            .unwrap();
        reconcile(&store, account, mailbox, &mut phone, 5).unwrap();
        assert_eq!(phone.entries.len(), 2);
        assert_eq!(phone.raw(&remote).unwrap(), raw("Phone continued"));
        assert_eq!(
            store.raw_bytes(id).unwrap().unwrap(),
            raw("Snail continued")
        );
        assert!(store.discard_editable_draft(id).unwrap());
        reconcile(&store, account, mailbox, &mut phone, 6).unwrap();
        assert_eq!(phone.entries.len(), 1);
        assert_eq!(phone.raw(&remote).unwrap(), raw("Phone continued"));
    }

    #[test]
    fn a_private_draft_never_uploads_plaintext() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.net", None, 0)
            .unwrap();
        let mailbox = store.ensure_mailbox(account, "Drafts", "drafts").unwrap();
        let mut phone = Phone::default();
        let raw = raw("Private");
        let (id, _) = store
            .save_editable_draft(account, None, &raw, true, 1)
            .unwrap();
        reconcile(&store, account, mailbox, &mut phone, 2).unwrap();
        assert!(phone.entries.is_empty());
        assert_eq!(store.raw_bytes(id).unwrap().unwrap(), raw);
    }

    #[test]
    fn a_lost_append_response_reattaches_the_existing_revision() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("imap", "me@example.net", None, 0)
            .unwrap();
        let mailbox = store.ensure_mailbox(account, "Drafts", "drafts").unwrap();
        let mut phone = Phone::default();
        let old = raw("Original");
        let updated = raw("Lost reply");
        let (id, hash) = store
            .save_editable_draft(account, None, &old, false, 1)
            .unwrap();
        reconcile(&store, account, mailbox, &mut phone, 2).unwrap();
        store
            .save_editable_draft(account, Some((id, &hash)), &updated, false, 3)
            .unwrap();
        let uploaded = phone.write(None, &updated).unwrap();
        reconcile(&store, account, mailbox, &mut phone, 4).unwrap();
        assert_eq!(phone.entries.len(), 1);
        assert_eq!(
            store.draft_replicas(account).unwrap()[0].remote(),
            Some(uploaded)
        );
        assert_eq!(store.raw_bytes(id).unwrap().unwrap(), updated);
    }
}

fn upload(
    store: &Store,
    provider: &mut impl DraftProvider,
    item: &DraftReplica,
    old: Option<&RemoteDraft>,
) -> Result<()> {
    let Some(hash) = item.raw_hash.as_deref() else {
        return Ok(());
    };
    let raw = store
        .cache()
        .get(hash)?
        .context("Local draft data is missing")?;
    let updated = provider.write(old, &raw)?;
    store.note_draft_upload(item.id, &updated, hash)
}

pub struct ImapDrafts<'a> {
    pub conn: &'a mut crate::imap::session::Connection,
    pub runtime: &'a tokio::runtime::Runtime,
    pub folder: &'a str,
}

fn imap_descriptor(validity: u32, uid: u32) -> RemoteDraft {
    let id = format!("{validity}:{uid}");
    RemoteDraft {
        id: id.clone(),
        version: id,
    }
}

fn imap_identity(draft: &RemoteDraft) -> Result<(u32, u32)> {
    let (validity, uid) = draft
        .id
        .split_once(':')
        .context("Invalid IMAP draft identity")?;
    Ok((validity.parse()?, uid.parse()?))
}

async fn remove_imap_draft(
    conn: &mut crate::imap::session::Connection,
    folder: &str,
    draft: &RemoteDraft,
) -> Result<()> {
    let (validity, uid) = imap_identity(draft)?;
    let mailbox = conn.select(folder).await?;
    anyhow::ensure!(
        mailbox.uid_validity == Some(validity),
        "IMAP Drafts changed identity during sync"
    );
    if conn.caps.gmail {
        // Gmail archives what is expunged from its folders; only Trash gets rid of a draft.
        let folders = crate::imap::folder::list_folders(conn).await?;
        let trash = folders.into_iter().find(|(_, kind)| kind == "trash");
        let (trash, _) = trash.context("Gmail’s Trash folder is hidden from IMAP.")?;
        conn.select(folder).await?;
        let target = crate::imap::session::quote(&trash);
        conn.command_codes(&format!("UID MOVE {uid} {target}"))
            .await?;
        return Ok(());
    }
    conn.command_codes(&format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"))
        .await?;
    if conn.caps.uidplus {
        conn.command_codes(&format!("UID EXPUNGE {uid}")).await?;
    }
    Ok(())
}

impl DraftProvider for ImapDrafts<'_> {
    fn list(&mut self) -> Result<Vec<RemoteDraft>> {
        self.runtime.block_on(async {
            let mailbox = self.conn.select(self.folder).await?;
            let validity = mailbox.uid_validity.context("Drafts has no UIDVALIDITY")?;
            let mut uids: Vec<_> = self
                .conn
                .uid_search("UNDELETED")
                .await?
                .into_iter()
                .collect();
            uids.sort_unstable();
            Ok(uids
                .into_iter()
                .map(|uid| imap_descriptor(validity, uid))
                .collect())
        })
    }
    fn raw(&mut self, draft: &RemoteDraft) -> Result<Vec<u8>> {
        self.runtime.block_on(async {
            let (validity, uid) = imap_identity(draft)?;
            let mailbox = self.conn.select(self.folder).await?;
            anyhow::ensure!(
                mailbox.uid_validity == Some(validity),
                "IMAP Drafts changed identity during sync"
            );
            self.conn
                .uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])")
                .await?
                .into_iter()
                .find(|item| item.uid == uid)
                .and_then(|item| item.body)
                .context("IMAP draft disappeared before download")
        })
    }
    fn write(&mut self, old: Option<&RemoteDraft>, raw: &[u8]) -> Result<RemoteDraft> {
        use crate::imap::session::{classify, quote, with_timeout};
        let message_id = snail_core::mime::parse_raw(raw)?
            .message_id
            .context("Draft must have a Message-ID")?;
        self.runtime.block_on(async {
            let locate = format!("UNDELETED HEADER Message-ID {}", quote(&message_id));
            let selected = self.conn.select(self.folder).await?;
            let validity = selected.uid_validity.context("Drafts has no UIDVALIDITY")?;
            if let Some(old) = old {
                let (expected, uid) = imap_identity(old)?;
                anyhow::ensure!(
                    expected == validity
                        && self
                            .conn
                            .uid_search(&format!("UNDELETED UID {uid}"))
                            .await?
                            .contains(&uid),
                    "IMAP draft changed during sync"
                );
            }
            // Search for an exact already-written revision before appending, for a lost response.
            let existing = self.conn.uid_search(&locate).await?;
            let mut current = None;
            for uid in existing {
                if self
                    .conn
                    .uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])")
                    .await?
                    .iter()
                    .any(|item| item.uid == uid && item.body.as_deref() == Some(raw))
                {
                    current = Some(uid);
                    break;
                }
            }
            let uid = if let Some(uid) = current {
                uid
            } else {
                with_timeout(
                    self.conn.config.timeout,
                    self.conn
                        .session
                        .append(self.folder, Some("(\\Draft \\Seen)"), None, raw),
                    "APPEND draft",
                )
                .await?
                .map_err(|error| classify(error, "APPEND draft"))?;
                let selected = self.conn.select(self.folder).await?;
                anyhow::ensure!(
                    selected.uid_validity == Some(validity),
                    "IMAP Drafts changed identity during APPEND"
                );
                let mut candidates: Vec<_> =
                    self.conn.uid_search(&locate).await?.into_iter().collect();
                candidates.sort_unstable_by(|a, b| b.cmp(a));
                let mut found = None;
                for uid in candidates {
                    if self
                        .conn
                        .uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])")
                        .await?
                        .iter()
                        .any(|item| item.uid == uid && item.body.as_deref() == Some(raw))
                    {
                        found = Some(uid);
                        break;
                    }
                }
                found.context("Could not locate the appended draft")?
            };
            let written = imap_descriptor(validity, uid);
            if let Some(old) = old.filter(|old| **old != written) {
                remove_imap_draft(self.conn, self.folder, old).await?;
            }
            Ok(written)
        })
    }
    fn delete(&mut self, draft: &RemoteDraft) -> Result<()> {
        self.runtime
            .block_on(remove_imap_draft(self.conn, self.folder, draft))
    }
}
