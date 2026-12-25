//! Tags on messages (backlogv2 S7.3). A tag is a `mailbox` row that messages point to through
//! `labels_json`, which is how Gmail labels have always been kept, so the sidebar and search treat
//! both alike. An IMAP tag has the kind `tag` and its keyword as `provider_key`.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension as _, Transaction, params};

use super::Store;
use crate::tags;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub id: i64,
    pub account_id: i64,
    pub name: String,
    /// The IMAP keyword or the Gmail label id.
    pub key: String,
    pub colour: u32,
}

fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tag> {
    let key: String = row.get(3)?;
    Ok(Tag {
        id: row.get(0)?,
        account_id: row.get(1)?,
        name: row.get(2)?,
        colour: tags::colour(&key),
        key,
    })
}

const COLUMNS: &str = "t.id, t.account_id, t.name, t.provider_key";

fn register(tx: &Transaction<'_>, account: i64, keyword: &str) -> Result<i64> {
    let keyword = tags::normalize(keyword);
    let existing = tx
        .query_row(
            "SELECT id FROM mailbox WHERE account_id=?1 AND provider_key=?2",
            params![account, keyword],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        return Ok(id);
    }
    // A folder may already have the name.
    let plain = tags::name(&keyword);
    let taken: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM mailbox WHERE account_id=?1 AND name=?2)",
        params![account, plain],
        |row| row.get(0),
    )?;
    let name = if taken { spare_name(&plain) } else { plain };
    tx.execute(
        "INSERT INTO mailbox(account_id,name,kind,provider_key) VALUES (?1,?2,'tag',?3)",
        params![account, name, keyword],
    )?;
    Ok(tx.last_insert_rowid())
}

fn spare_name(name: &str) -> String {
    format!("{name} (tag)")
}

/// Make room for a server folder that has the name of a tag.
pub(super) fn yield_name(conn: &rusqlite::Connection, account: i64, name: &str) -> Result<()> {
    conn.execute(
        "UPDATE mailbox SET name=?3 WHERE account_id=?1 AND name=?2 AND kind='tag'",
        params![account, name, spare_name(name)],
    )?;
    Ok(())
}

/// Put a tag on a message, or take it off. Returns whether that changed anything.
pub(super) fn set_tag(tx: &Transaction<'_>, message: i64, tag: i64, on: bool) -> Result<bool> {
    let key: Option<String> = tx
        .query_row(
            "SELECT t.provider_key FROM mailbox t JOIN message m ON m.account_id=t.account_id
             WHERE m.id=?1 AND t.id=?2 AND t.kind IN ('tag','label')",
            params![message, tag],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let key = key.context("That tag belongs to another account.")?;
    let mut labels = labels(tx, message)?;
    let had = labels.contains(&key);
    if had == on {
        return Ok(false);
    }
    if on {
        labels.push(key);
    } else {
        labels.retain(|label| *label != key);
    }
    write(tx, message, &labels)?;
    Ok(true)
}

pub(super) fn has_tag(conn: &rusqlite::Connection, message: i64, tag: i64) -> Result<bool> {
    let key: Option<String> = conn
        .query_row(
            "SELECT provider_key FROM mailbox WHERE id=?1",
            [tag],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(key.is_some_and(|key| labels(conn, message).is_ok_and(|labels| labels.contains(&key))))
}

fn labels(conn: &rusqlite::Connection, message: i64) -> Result<Vec<String>> {
    let json: Option<String> = conn.query_row(
        "SELECT labels_json FROM message WHERE id=?1",
        [message],
        |row| row.get(0),
    )?;
    Ok(json
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

fn write(conn: &rusqlite::Connection, message: i64, labels: &[String]) -> Result<()> {
    let json = (!labels.is_empty())
        .then(|| serde_json::to_string(labels))
        .transpose()?;
    conn.execute(
        "UPDATE message SET labels_json=?2 WHERE id=?1",
        params![message, json],
    )?;
    Ok(())
}

impl Store {
    /// The tags that can be put on mail in an account: its Gmail labels, or for other servers the
    /// tags in use and Thunderbird's five.
    pub fn tags(&self, account: i64) -> Result<Vec<Tag>> {
        self.transaction(|tx| {
            let kind: String =
                tx.query_row("SELECT kind FROM account WHERE id=?1", [account], |row| {
                    row.get(0)
                })?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {COLUMNS} FROM mailbox t
                 WHERE t.account_id=?1 AND t.kind IN ('tag','label') AND t.provider_key IS NOT NULL
                 ORDER BY t.name COLLATE NOCASE"
            ))?;
            let mut found = stmt
                .query_map([account], read)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if kind != "gmail" {
                let position = |tag: &Tag| {
                    tags::BUILT_IN
                        .iter()
                        .position(|(key, ..)| *key == tag.key)
                        .unwrap_or(tags::BUILT_IN.len())
                };
                for (key, name, colour) in tags::BUILT_IN {
                    if !found.iter().any(|tag| tag.key == key) {
                        // Not in the sidebar until a message has it.
                        found.push(Tag {
                            id: 0,
                            account_id: account,
                            name: name.into(),
                            key: key.into(),
                            colour,
                        });
                    }
                }
                found.sort_by_key(position);
            }
            Ok(found)
        })
    }

    /// The id of an IMAP tag, made on first use.
    pub fn ensure_tag(&self, account: i64, keyword: &str) -> Result<i64> {
        ensure!(tags::is_tag(keyword), "That name can’t be used for a tag.");
        self.transaction(|tx| register(tx, account, keyword))
    }

    /// The tags on each of these messages, for the list and the reader. Messages without tags are
    /// left out.
    pub fn message_tags(&self, messages: &[i64]) -> Result<HashMap<i64, Vec<Tag>>> {
        self.with_db(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {COLUMNS}, m.id FROM json_each(?1) wanted
                 JOIN message m ON m.id=wanted.value
                 JOIN json_each(CASE WHEN json_valid(m.labels_json) THEN m.labels_json END) l
                 JOIN mailbox t ON t.account_id=m.account_id AND t.provider_key=l.value
                 WHERE t.kind IN ('tag','label')
                 ORDER BY m.id, l.key"
            ))?;
            let mut result: HashMap<i64, Vec<Tag>> = HashMap::new();
            let rows = stmt.query_map([serde_json::to_string(messages)?], |row| {
                Ok((row.get::<_, i64>(4)?, read(row)?))
            })?;
            for row in rows {
                let (message, tag) = row?;
                result.entry(message).or_default().push(tag);
            }
            Ok(result)
        })
    }

    /// Record the keywords an IMAP server has for a message.
    pub fn set_message_keywords(&self, message: i64, keywords: &[String]) -> Result<()> {
        self.transaction(|tx| {
            let account: i64 = tx.query_row(
                "SELECT account_id FROM message WHERE id=?1",
                [message],
                |row| row.get(0),
            )?;
            for keyword in keywords {
                register(tx, account, keyword)?;
            }
            write(tx, message, keywords)
        })
    }

    /// Rename a Gmail label read over IMAP, and the labels nested in it, after the server has.
    /// Each side is the IMAP name and the name shown.
    pub fn rename_imap_label(
        &self,
        account: i64,
        old: (&str, &str),
        new: (&str, &str),
    ) -> Result<()> {
        let swap = |value: &str, old: &str, new: &str| {
            let rest = value.strip_prefix(old)?;
            (rest.is_empty() || rest.starts_with('/')).then(|| format!("{new}{rest}"))
        };
        self.transaction(|tx| {
            let rows: Vec<(i64, String, String)> = tx
                .prepare(
                    "SELECT id, name, provider_key FROM mailbox
                     WHERE account_id=?1 AND kind='label' AND provider_key IS NOT NULL",
                )?
                .query_map([account], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (id, name, key) in rows {
                let Some(wire) = tags::label_name(&key).and_then(|w| swap(w, old.0, new.0)) else {
                    continue;
                };
                let new_key = tags::label_key(&wire);
                let new_name = swap(&name, old.1, new.1).unwrap_or(name);
                yield_name(tx, account, &new_name)?;
                tx.execute(
                    "UPDATE mailbox SET name=?2, provider_key=?3 WHERE id=?1",
                    params![id, new_name, new_key],
                )?;
                tx.execute(
                    "UPDATE message SET labels_json=(
                         SELECT json_group_array(CASE value WHEN ?2 THEN ?3 ELSE value END)
                         FROM json_each(message.labels_json))
                     WHERE account_id=?1 AND json_valid(labels_json)
                       AND EXISTS(SELECT 1 FROM json_each(message.labels_json) WHERE value=?2)",
                    params![account, key, new_key],
                )?;
            }
            Ok(())
        })
    }

    /// The IMAP keyword behind a tag, or the key of a Gmail label.
    pub fn tag_keyword(&self, tag: i64) -> Result<Option<String>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT provider_key FROM mailbox WHERE id=?1 AND kind IN ('tag','label')",
                    [tag],
                    |row| row.get(0),
                )
                .optional()?
                .flatten())
        })
    }
}
