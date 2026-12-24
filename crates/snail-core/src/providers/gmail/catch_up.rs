//! Catching up after Gmail's change history has run out (backlogv2 S3.5, D11.3).
//!
//! Gmail keeps about a week of history. A computer that was off for longer gets no list of what
//! changed, only a fresh start, and the messages already stored would keep the labels they had
//! and outlive their own deletion. This compares everything stored with what Gmail lists now.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;

use super::{ApplyReport, GmailClient, mailbox_kind_for_labels, message_meta_path};
use crate::store::Store;

/// How many messages missing from Gmail's list are looked up in one pass.
const LOOKUPS: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatchUp {
    pub applied: ApplyReport,
    /// More messages than one pass looks up are missing: run it again.
    pub more: bool,
}

impl GmailClient {
    /// Bring stored messages in line with Gmail. Run it only after the history cursor has been
    /// taken again, so that a change made while this lists is replayed by the next pass.
    pub fn catch_up(&self, store: &Store, account_id: i64) -> Result<CatchUp> {
        let held = store.gmail_ids(account_id)?;
        if held.is_empty() {
            return Ok(CatchUp::default());
        }
        let mut report = CatchUp::default();
        let present = self.held_ids(None, &held)?;
        let mut labels: HashMap<String, Vec<String>> = HashMap::new();
        for label in self.labels()? {
            for id in self.held_ids(Some(&label.id), &held)? {
                labels.entry(id).or_default().push(label.id.clone());
            }
        }

        let mut lookups = 0;
        for id in &held {
            if present.contains(id) {
                let now = labels.remove(id).unwrap_or_default();
                report.applied.relabelled += usize::from(relabel(store, account_id, id, now)?);
                continue;
            }
            // Missing from a list is not proof: only Gmail saying that this one message does
            // not exist removes the copy here.
            if lookups == LOOKUPS {
                report.more = true;
                continue;
            }
            lookups += 1;
            match self.get_json(&format!("{}{}", self.base(), message_meta_path(id))) {
                Ok(_) => {}
                Err(error) if error.status == 404 => {
                    report.applied.deleted +=
                        usize::from(store.delete_gmail_message(account_id, id)?);
                }
                Err(error) => return Err(error.into()),
            }
        }
        store.recount_account(account_id)?;
        Ok(report)
    }

    /// The stored messages that Gmail lists, under one label or anywhere.
    fn held_ids(&self, label: Option<&str>, held: &BTreeSet<String>) -> Result<HashSet<String>> {
        let mut found = HashSet::new();
        let mut page: Option<String> = None;
        loop {
            let mut url = reqwest::Url::parse(&format!("{}/messages", self.base()))?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("maxResults", "500");
                query.append_pair("includeSpamTrash", "true");
                if let Some(label) = label {
                    query.append_pair("labelIds", label);
                }
                if let Some(token) = &page {
                    query.append_pair("pageToken", token);
                }
            }
            let list = super::parse_message_list(&self.get_json(url.as_str())?);
            found.extend(list.ids.into_iter().filter(|id| held.contains(id)));
            match list.next_page_token {
                Some(token) => page = Some(token),
                None => return Ok(found),
            }
        }
    }
}

/// Give a stored message the labels Gmail has for it. A local change on its way up wins.
fn relabel(store: &Store, account_id: i64, id: &str, now: Vec<String>) -> Result<bool> {
    let Some((message_id, before)) = store.gmail_message_labels(account_id, id)? else {
        return Ok(false);
    };
    let same = before.len() == now.len() && before.iter().all(|label| now.contains(label));
    if same || store.has_outstanding_ops(message_id)? {
        return Ok(false);
    }
    let kind = mailbox_kind_for_labels(&now);
    let mailbox = store.ensure_mailbox(account_id, kind.display_name(), kind.as_str())?;
    store.set_gmail_labels(message_id, &now, mailbox)?;
    Ok(true)
}
