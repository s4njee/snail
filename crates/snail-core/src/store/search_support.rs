//! Read-only inputs for queries that supplement the local mail index.

use anyhow::Result;
use rusqlite::params;
use std::collections::HashSet;

use super::Store;

impl Store {
    pub fn search_suggestion_pool(
        &self,
        fragment: &str,
        account: Option<i64>,
    ) -> Result<SuggestionPool> {
        let fragment = fragment.to_lowercase();
        if fragment.trim().is_empty() {
            return Ok(SuggestionPool::default());
        }
        let mut pool = self.with_db(|conn| {
            // Do not read MIME, previews, or body text to suggest a subject.
            let mut subjects = conn.prepare(
                "SELECT trim(m.subject) FROM message m JOIN mailbox b ON b.id=m.mailbox_id
                 WHERE (?1 IS NULL OR m.account_id=?1) AND b.kind NOT IN ('trash','junk','spam','drafts','outbox')
                   AND length(COALESCE(m.subject,'')) BETWEEN 1 AND 250 AND instr(lower(m.subject),?2)>0
                 GROUP BY lower(trim(m.subject)) ORDER BY max(m.date) DESC LIMIT 64"
            )?;
            let subjects = subjects.query_map(params![account,fragment], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            let mut people = conn.prepare(
                "SELECT COALESCE(NULLIF(trim(m.from_name),''),m.from_addr),m.from_addr
                 FROM message m JOIN mailbox b ON b.id=m.mailbox_id
                 WHERE (?1 IS NULL OR m.account_id=?1) AND b.kind NOT IN ('trash','junk','spam','drafts','outbox')
                   AND m.from_addr IS NOT NULL AND (instr(lower(m.from_addr),?2)>0 OR instr(lower(m.from_name),?2)>0)
                 GROUP BY lower(m.from_addr) ORDER BY max(m.date) DESC LIMIT 64"
            )?;
            let people = people.query_map(params![account,fragment], |row| Ok((row.get(0)?,row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String,String)>>>()?;
            let mut boxes = conn.prepare(
                "SELECT name FROM mailbox WHERE (?1 IS NULL OR account_id=?1) AND kind<>'outbox'
                 AND NOT (kind='label' AND sync_enabled=0) AND (instr(lower(name),?2)>0 OR instr(lower(kind),?2)>0)
                 GROUP BY lower(name) ORDER BY min(id) LIMIT 64"
            )?;
            let mailboxes = boxes.query_map(params![account,fragment], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            Ok(SuggestionPool { people, subjects, mailboxes })
        })?;
        // Include saved and frequent correspondents even if no mail is currently downloaded.
        let accounts = account.map(|id| vec![id]).unwrap_or(
            self.accounts()?
                .into_iter()
                .take(32)
                .map(|row| row.id)
                .collect(),
        );
        let mut saved = Vec::new();
        for account in accounts {
            saved.extend(
                self.suggest_contacts(account, &fragment, 8)?
                    .into_iter()
                    .map(|row| (row.name.unwrap_or_else(|| row.address.clone()), row.address)),
            );
        }
        saved.append(&mut pool.people);
        pool.people = saved;
        Ok(pool)
    }

    pub fn cached_gmail_search_ids(&self, account: i64, ids: &[String]) -> Result<HashSet<String>> {
        let ids = serde_json::to_string(ids)?;
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT gmail_id FROM message WHERE account_id=?1 AND provider='gmail'
                 AND gmail_id IN (SELECT value FROM json_each(?2)) AND raw_hash IS NOT NULL",
            )?;
            Ok(statement
                .query_map(params![account, ids], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn cached_imap_search_uids(
        &self,
        account: i64,
        folder: &str,
        validity: u32,
    ) -> Result<HashSet<u32>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT m.imap_uid FROM message m JOIN mailbox b ON b.id=m.mailbox_id
                 WHERE m.account_id=?1 AND b.name=?2 AND m.provider='imap'
                   AND m.imap_uidvalidity=?3 AND m.imap_uid IS NOT NULL AND m.raw_hash IS NOT NULL",
            )?;
            Ok(statement
                .query_map(params![account, folder, validity], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
}

/// A bounded pool; the UI uses the same ordering as the command palette.
#[derive(Default)]
pub struct SuggestionPool {
    pub people: Vec<(String, String)>,
    pub subjects: Vec<String>,
    pub mailboxes: Vec<String>,
}

pub struct DesktopSearchRow {
    pub token: String,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_addr: Option<String>,
}

const INDEXABLE: &str = "m.raw_hash IS NOT NULL AND b.kind NOT IN ('trash','junk','spam','drafts','outbox')
    AND m.local_blocked=0 AND NOT EXISTS (SELECT 1 FROM blocked_sender bs
        WHERE bs.account_id=m.account_id AND bs.local_enabled=1 AND bs.address=trim(m.from_addr) COLLATE NOCASE)
    AND (m.snoozed_until IS NULL OR m.snoozed_until<=unixepoch())
    AND (COALESCE(m.subject,'')<>'' OR COALESCE(m.from_name,'')<>'' OR COALESCE(m.from_addr,'')<>'')";

impl Store {
    pub fn desktop_search_rows(&self, limit: usize) -> Result<Vec<DesktopSearchRow>> {
        self.transaction(|tx| {
            let sql = format!(
                "SELECT m.id,s.token,m.subject,m.from_name,m.from_addr FROM message m
                 JOIN mailbox b ON b.id=m.mailbox_id
                 LEFT JOIN desktop_search_entry s ON s.message_id=m.id
                 WHERE {INDEXABLE} ORDER BY m.date DESC,m.id DESC LIMIT ?1"
            );
            let mut stmt=tx.prepare(&sql)?;
            let rows=stmt.query_map([limit as i64],|row| Ok((
                row.get::<_,i64>(0)?,row.get::<_,Option<String>>(1)?,
                row.get::<_,Option<String>>(2)?,row.get::<_,Option<String>>(3)?,row.get::<_,Option<String>>(4)?
            )))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let active=serde_json::to_string(&rows.iter().map(|row|row.0).collect::<Vec<_>>())?;
            tx.execute("DELETE FROM desktop_search_entry WHERE message_id NOT IN (SELECT value FROM json_each(?1))",[active])?;
            let mut results=Vec::with_capacity(rows.len());
            for (id,token,subject,from_name,from_addr) in rows {
                let token=match token {
                    Some(token)=>token,
                    None=>tx.query_row(
                        "INSERT INTO desktop_search_entry(message_id,token)
                         VALUES (?1,lower(hex(randomblob(16)))) RETURNING token",[id],|row|row.get(0))?,
                };
                results.push(DesktopSearchRow { token,subject,from_name,from_addr });
            }
            Ok(results)
        })
    }

    pub fn desktop_search_message(&self, token: &str) -> Result<Option<i64>> {
        use rusqlite::OptionalExtension as _;
        self.with_db(|conn| {
            let sql = format!(
                "SELECT m.id FROM desktop_search_entry s JOIN message m ON m.id=s.message_id
                 JOIN mailbox b ON b.id=m.mailbox_id WHERE s.token=?1 AND {INDEXABLE}
                 AND EXISTS (SELECT 1 FROM meta WHERE key='desktop-search-directory' AND value<>'')"
            );
            Ok(conn.query_row(&sql, [token], |row| row.get(0)).optional()?)
        })
    }

    pub fn clear_desktop_search_rows(&self) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM desktop_search_entry", [])?;
            Ok(())
        })
    }
}
