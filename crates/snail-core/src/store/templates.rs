//! Messages kept to start others from (backlogv2 S7.8). They stay on this computer.

use anyhow::{Result, ensure};
use rusqlite::params;

use super::Store;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    pub id: i64,
    pub name: String,
    pub subject: String,
    /// HTML when `rich`, else plain text.
    pub body: String,
    pub rich: bool,
}

impl Store {
    pub fn templates(&self) -> Result<Vec<Template>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, name, subject, body, rich FROM template ORDER BY name COLLATE NOCASE",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(Template {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    subject: row.get(2)?,
                    body: row.get(3)?,
                    rich: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Keep a template under its subject. One with the same name is replaced, and the return
    /// value says so.
    pub fn save_template(&self, subject: &str, body: &str, rich: bool) -> Result<bool> {
        let subject = subject.trim();
        ensure!(
            !subject.is_empty(),
            "Give it a subject first. The template is named after it."
        );
        self.with_db(|conn| {
            let replaced = conn.execute(
                "UPDATE template SET subject = ?1, body = ?2, rich = ?3 WHERE name = ?1",
                params![subject, body, rich],
            )? > 0;
            if !replaced {
                conn.execute(
                    "INSERT INTO template (name, subject, body, rich) VALUES (?1, ?1, ?2, ?3)",
                    params![subject, body, rich],
                )?;
            }
            Ok(replaced)
        })
    }

    pub fn delete_template(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM template WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    /// Whether a read receipt request was answered, either way.
    pub fn receipt_answered(&self, message_key: &str) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM read_receipt WHERE message_key = ?1)",
                [message_key],
                |row| row.get(0),
            )?)
        })
    }

    /// Record the answer. `false` means there already was one, so nothing more may be sent.
    pub fn answer_receipt(&self, message_key: &str, sent: bool, now: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "INSERT INTO read_receipt (message_key, sent, answered_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(message_key) DO NOTHING",
                params![message_key, sent, now],
            )? > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_template_is_replaced_by_one_of_the_same_name() {
        let store = Store::open_in_memory().unwrap();
        assert!(!store.save_template("Invoice", "one", false).unwrap());
        assert!(store.save_template("invoice ", "<b>two</b>", true).unwrap());
        let kept = store.templates().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].body.as_str(), kept[0].rich), ("<b>two</b>", true));
        assert!(store.save_template(" ", "x", false).is_err());
        store.delete_template(kept[0].id).unwrap();
        assert!(store.templates().unwrap().is_empty());
    }

    #[test]
    fn a_receipt_is_answered_once() {
        let store = Store::open_in_memory().unwrap();
        assert!(!store.receipt_answered("a@b").unwrap());
        assert!(store.answer_receipt("a@b", true, 1).unwrap());
        assert!(!store.answer_receipt("a@b", true, 2).unwrap());
        assert!(store.receipt_answered("a@b").unwrap());
    }
}
