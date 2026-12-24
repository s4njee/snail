//! Searches kept in the sidebar (backlogv2 S7.7): the words as typed, run again when opened. A
//! saved search holds no messages and changes none.

use anyhow::{Result, ensure};
use rusqlite::params;

use super::Store;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSearch {
    pub id: i64,
    pub name: String,
    pub query: String,
}

/// More than this is a folder tree, which Snail does not build out of searches.
const MOST: i64 = 30;

impl Store {
    pub fn saved_searches(&self) -> Result<Vec<SavedSearch>> {
        self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT id, name, query FROM saved_search ORDER BY id")?;
            let rows = statement.query_map([], |row| {
                Ok(SavedSearch {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    query: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Keep a search. Saving the same words again only renames it.
    pub fn save_search(&self, name: &str, query: &str) -> Result<()> {
        let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
        let name = name.trim();
        ensure!(
            !query.is_empty() && !name.is_empty(),
            "Type a search first."
        );
        self.with_db(|conn| {
            let others: i64 = conn.query_row(
                "SELECT count(*) FROM saved_search WHERE query <> ?1",
                [&query],
                |row| row.get(0),
            )?;
            ensure!(
                others < MOST,
                "The sidebar holds {MOST} searches. Remove one first."
            );
            conn.execute(
                "INSERT INTO saved_search (name, query) VALUES (?1, ?2)
                 ON CONFLICT(query) DO UPDATE SET name = excluded.name",
                params![name, query],
            )?;
            Ok(())
        })
    }

    pub fn delete_saved_search(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM saved_search WHERE id = ?1", [id])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_is_kept_once_and_can_be_removed() {
        let store = Store::open_in_memory().unwrap();
        store.save_search("Bills", "from:bank  is:unread").unwrap();
        store.save_search("Bank", "from:bank is:unread ").unwrap();
        let kept = store.saved_searches().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            (kept[0].name.as_str(), kept[0].query.as_str()),
            ("Bank", "from:bank is:unread")
        );
        assert!(store.save_search("Nothing", "  ").is_err());
        store.delete_saved_search(kept[0].id).unwrap();
        assert!(store.saved_searches().unwrap().is_empty());
    }

    #[test]
    fn the_sidebar_has_a_limit() {
        let store = Store::open_in_memory().unwrap();
        for index in 0..MOST {
            store.save_search("x", &format!("word{index}")).unwrap();
        }
        assert!(store.save_search("x", "one more").is_err());
        store.save_search("renamed", "word3").unwrap();
    }
}
