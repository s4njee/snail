//! Conversations where the server names none (backlogv2 S3.5's IMAP side, plan.md E8.1). A message
//! belongs with every message it names in `References` and `In-Reply-To`, and with every message
//! that names it, whichever arrives first: a sync brings the newest mail first, and the first
//! message of a conversation one started is in Sent, not in the Inbox with its answers.

use anyhow::Result;
use rusqlite::{Transaction, params};
use std::collections::BTreeSet;

use super::Store;
use crate::mime::normalize_id;

/// No honest message has more ancestors than this; the nearest ones are kept.
const MAX_ANCESTORS: usize = 100;
/// Messages joined per transaction when older mail is gone through.
const JOIN_BATCH: usize = 500;

/// The ids a message names as its ancestors, oldest first.
fn ancestors(references: Option<&str>, in_reply_to: Option<&str>) -> Vec<String> {
    let ids: Vec<String> = references
        .into_iter()
        .chain(in_reply_to)
        .flat_map(str::split_whitespace)
        .map(normalize_id)
        .filter(|id| !id.is_empty())
        .collect();
    let skip = ids.len().saturating_sub(MAX_ANCESTORS);
    ids.into_iter().skip(skip).collect()
}

/// Put everything known under these ids in one thread, and remember the ids. `current` is the
/// thread the message is in already.
fn join(
    tx: &Transaction,
    account: i64,
    ids: &BTreeSet<String>,
    current: Option<i64>,
    subject: Option<&str>,
) -> Result<i64> {
    let mut threads: BTreeSet<i64> = current.into_iter().collect();
    {
        let mut known = tx.prepare_cached(
            "SELECT thread_id FROM thread_reference WHERE account_id = ?1 AND message_key = ?2",
        )?;
        for id in ids {
            let mut rows = known.query(params![account, id])?;
            while let Some(row) = rows.next()? {
                threads.insert(row.get(0)?);
            }
        }
    }
    let thread = match threads.pop_first() {
        Some(oldest) => oldest,
        None => {
            tx.execute(
                "INSERT INTO thread (account_id, subject) VALUES (?1, ?2)",
                params![account, subject],
            )?;
            tx.last_insert_rowid()
        }
    };
    for other in threads {
        tx.execute(
            "UPDATE message SET thread_id = ?1 WHERE thread_id = ?2",
            params![thread, other],
        )?;
        tx.execute(
            "UPDATE thread_reference SET thread_id = ?1 WHERE thread_id = ?2",
            params![thread, other],
        )?;
        // A conversation muted in part is muted.
        tx.execute(
            "INSERT OR IGNORE INTO muted_thread (thread_id)
             SELECT ?1 FROM muted_thread WHERE thread_id = ?2",
            params![thread, other],
        )?;
        tx.execute("DELETE FROM thread WHERE id = ?1", [other])?;
    }
    let mut remember = tx.prepare_cached(
        "INSERT OR IGNORE INTO thread_reference (account_id, message_key, thread_id)
         VALUES (?1, ?2, ?3)",
    )?;
    for id in ids {
        remember.execute(params![account, id, thread])?;
    }
    Ok(thread)
}

fn joined_key(account: i64) -> String {
    format!("threads.joined.{account}")
}

impl Store {
    /// The thread for a message about to be stored, joining threads it shows to be one.
    pub fn thread_by_headers(
        &self,
        account: i64,
        message_id: Option<&str>,
        references: Option<&str>,
        in_reply_to: Option<&str>,
        subject: Option<&str>,
    ) -> Result<i64> {
        let mut ids: BTreeSet<String> = ancestors(references, in_reply_to).into_iter().collect();
        ids.extend(message_id.map(normalize_id).filter(|id| !id.is_empty()));
        self.transaction(|tx| join(tx, account, &ids, None, subject))
    }

    /// Join the conversations of mail stored before threads were joined this way. Goes through
    /// the account's mail once, and resumes where it stopped.
    pub fn join_older_threads(&self, account: i64) -> Result<()> {
        let key = joined_key(account);
        let mut after = match self.meta(&key)?.as_deref() {
            Some("done") => return Ok(()),
            Some(at) => at.parse().unwrap_or(0),
            None => 0i64,
        };
        loop {
            let next = self.transaction(|tx| {
                type Row = (
                    i64,
                    Option<i64>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                );
                let rows: Vec<Row> = tx
                    .prepare_cached(
                        "SELECT id, thread_id, message_id, references_header, in_reply_to
                         FROM message WHERE account_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
                    )?
                    .query_map(params![account, after, JOIN_BATCH as i64], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                for (id, _, message_id, references, in_reply_to) in &rows {
                    let mut ids: BTreeSet<String> =
                        ancestors(references.as_deref(), in_reply_to.as_deref())
                            .into_iter()
                            .collect();
                    ids.extend(
                        message_id
                            .as_deref()
                            .map(normalize_id)
                            .filter(|id| !id.is_empty()),
                    );
                    // A message earlier in this batch may have moved it.
                    let current: Option<i64> =
                        tx.query_row("SELECT thread_id FROM message WHERE id = ?1", [id], |row| {
                            row.get(0)
                        })?;
                    let thread = join(tx, account, &ids, current, None)?;
                    if current != Some(thread) {
                        tx.execute(
                            "UPDATE message SET thread_id = ?2 WHERE id = ?1",
                            params![id, thread],
                        )?;
                    }
                }
                Ok((rows.len() == JOIN_BATCH)
                    .then(|| rows.last().map(|row| row.0))
                    .flatten())
            })?;
            match next {
                Some(id) => {
                    after = id;
                    self.set_meta(&key, &id.to_string())?;
                }
                None => return self.set_meta(&key, "done"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewMessage, ProviderRef};
    use std::collections::{BTreeMap, BTreeSet};

    fn account(store: &Store) -> (i64, i64) {
        let account = store.insert_account("imap", "me@x.test", None, 0).unwrap();
        let inbox = store.ensure_mailbox(account, "INBOX", "inbox").unwrap();
        (account, inbox)
    }

    fn put(store: &Store, (account, inbox): (i64, i64), uid: u32, message: &Message, thread: i64) {
        store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(inbox),
                thread_id: Some(thread),
                provider: Some(ProviderRef::Imap {
                    uid,
                    uidvalidity: 1,
                    modseq: None,
                }),
                message_id: Some(message.id.clone()),
                references: Some(message.references.clone()),
                in_reply_to: message.parent.clone(),
                ..Default::default()
            })
            .unwrap();
    }

    #[derive(Clone, Debug)]
    struct Message {
        id: String,
        references: String,
        parent: Option<String>,
        conversation: usize,
    }

    /// The conversations as sets of message ids.
    fn groups(store: &Store) -> BTreeSet<BTreeSet<String>> {
        let rows: Vec<(i64, String)> = store
            .with_db(|conn| {
                Ok(conn
                    .prepare("SELECT thread_id, message_id FROM message")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        let mut threads: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
        for (thread, id) in rows {
            threads.entry(thread).or_default().insert(id);
        }
        threads.into_values().collect()
    }

    fn random(state: &mut u64, below: usize) -> usize {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state % below as u64) as usize
    }

    /// Five conversations of replies to random earlier messages. Some name only their parent.
    fn mail(seed: &mut u64) -> Vec<Message> {
        let mut all: Vec<Message> = Vec::new();
        for index in 0..30 {
            let conversation = if index < 5 { index } else { random(seed, 5) };
            let earlier: Vec<&Message> = all
                .iter()
                .filter(|message| message.conversation == conversation)
                .collect();
            let parent = (!earlier.is_empty()).then(|| earlier[random(seed, earlier.len())]);
            let short = random(seed, 3) == 0;
            let references = parent.map_or(String::new(), |parent| {
                if short {
                    String::new()
                } else {
                    format!("{} <{}>", parent.references, parent.id)
                }
            });
            let parent = parent.map(|parent| parent.id.clone());
            all.push(Message {
                id: format!("m{index}@x"),
                references,
                parent,
                conversation,
            });
        }
        all
    }

    #[test]
    fn conversations_are_the_same_whatever_order_mail_arrives_in() {
        let mut seed = 0x5EED_5EED_u64;
        for _ in 0..25 {
            let mut messages = mail(&mut seed);
            let mut expected: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
            for message in &messages {
                expected
                    .entry(message.conversation)
                    .or_default()
                    .insert(message.id.clone());
            }
            let expected: BTreeSet<_> = expected.into_values().collect();
            for index in (1..messages.len()).rev() {
                messages.swap(index, random(&mut seed, index + 1));
            }

            let store = Store::open_in_memory().unwrap();
            let place = account(&store);
            for (uid, message) in messages.iter().enumerate() {
                let thread = store
                    .thread_by_headers(
                        place.0,
                        Some(&message.id),
                        Some(&message.references),
                        message.parent.as_deref(),
                        None,
                    )
                    .unwrap();
                put(&store, place, uid as u32 + 1, message, thread);
            }
            assert_eq!(groups(&store), expected);

            // The same mail, stored when every message had a thread of its own.
            let store = Store::open_in_memory().unwrap();
            let place = account(&store);
            for (uid, message) in messages.iter().enumerate() {
                let thread = store.ensure_thread(place.0, None, None).unwrap();
                put(&store, place, uid as u32 + 1, message, thread);
            }
            store.join_older_threads(place.0).unwrap();
            assert_eq!(groups(&store), expected);
        }
    }

    #[test]
    fn two_answers_to_mail_that_is_not_here_are_together_and_stay_muted() {
        let store = Store::open_in_memory().unwrap();
        let (account, _) = account(&store);
        let thread = |id: &str, references: &str| {
            store
                .thread_by_headers(account, Some(id), Some(references), None, None)
                .unwrap()
        };
        let first = thread("a@x", "<root@x>");
        assert_eq!(thread("b@x", "<root@x>"), first);
        let other = thread("c@x", "<d@x>");
        assert_ne!(other, first);
        store
            .with_db(|conn| {
                Ok(conn.execute("INSERT INTO muted_thread (thread_id) VALUES (?1)", [other])?)
            })
            .unwrap();
        assert_eq!(thread("d@x", "<root@x>"), first);
        let muted: i64 = store
            .with_db(|conn| {
                Ok(conn.query_row("SELECT thread_id FROM muted_thread", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(muted, first);
    }
}
