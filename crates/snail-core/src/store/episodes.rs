//! Podcast episodes (backlog-rss R8.2, R8.3): where playback stopped, and downloaded files.
//! Files live in Snail's episode folder; the store keeps only their names.

use anyhow::Result;
use rusqlite::{OptionalExtension, Row, params};

use super::Store;

/// One episode, by its enclosure URL.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Episode {
    pub url: String,
    pub item_id: Option<i64>,
    /// The downloaded file's name in the episode folder.
    pub file_name: Option<String>,
    pub bytes: u64,
    pub downloaded_at: Option<i64>,
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub played_at: Option<i64>,
    pub finished: bool,
}

const EPISODE_COLUMNS: &str = "url, item_id, file_name, bytes, downloaded_at, position_secs, \
    duration_secs, played_at, finished";

fn episode_row(row: &Row) -> rusqlite::Result<Episode> {
    Ok(Episode {
        url: row.get(0)?,
        item_id: row.get(1)?,
        file_name: row.get(2)?,
        bytes: row.get::<_, i64>(3)?.max(0) as u64,
        downloaded_at: row.get(4)?,
        position_secs: row.get(5)?,
        duration_secs: row.get(6)?,
        played_at: row.get(7)?,
        finished: row.get::<_, i64>(8)? != 0,
    })
}

impl Store {
    pub fn episode(&self, url: &str) -> Result<Option<Episode>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {EPISODE_COLUMNS} FROM episode WHERE url = ?1"),
                    [url],
                    episode_row,
                )
                .optional()?)
        })
    }

    /// A download finished: `file_name` in the episode folder holds `bytes`.
    pub fn record_episode_download(
        &self,
        url: &str,
        item_id: Option<i64>,
        file_name: &str,
        bytes: u64,
        now: i64,
    ) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "INSERT INTO episode (url, item_id, file_name, bytes, downloaded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (url) DO UPDATE SET item_id = COALESCE(?2, item_id),
                     file_name = ?3, bytes = ?4, downloaded_at = ?5",
                params![url, item_id, file_name, bytes as i64, now],
            )?;
            Ok(())
        })
    }

    /// The download is gone (removed, evicted or missing). Returns its file name, to delete.
    pub fn forget_episode_download(&self, url: &str) -> Result<Option<String>> {
        self.with_db(|conn| {
            let name: Option<String> = conn
                .query_row(
                    "SELECT file_name FROM episode WHERE url = ?1",
                    [url],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            conn.execute(
                "UPDATE episode SET file_name = NULL, bytes = 0, downloaded_at = NULL
                 WHERE url = ?1",
                [url],
            )?;
            Ok(name)
        })
    }

    /// Where playback stands, so the episode resumes there (R8.2).
    pub fn save_episode_position(
        &self,
        url: &str,
        item_id: Option<i64>,
        position_secs: f64,
        duration_secs: Option<f64>,
        finished: bool,
        now: i64,
    ) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "INSERT INTO episode (url, item_id, position_secs, duration_secs, played_at,
                     finished)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (url) DO UPDATE SET item_id = COALESCE(?2, item_id),
                     position_secs = ?3, duration_secs = COALESCE(?4, duration_secs),
                     played_at = ?5, finished = ?6",
                params![url, item_id, position_secs, duration_secs, now, finished as i64],
            )?;
            Ok(())
        })
    }

    /// Downloaded episodes, the first to remove first: finished ones, then the least recently
    /// played or downloaded (R8.3).
    pub fn downloaded_episodes(&self) -> Result<Vec<Episode>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {EPISODE_COLUMNS} FROM episode WHERE file_name IS NOT NULL
                 ORDER BY finished DESC, COALESCE(played_at, downloaded_at, 0)"
            ))?;
            let rows = statement
                .query_map([], episode_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_and_positions_share_one_row_and_finished_ones_go_first() {
        let store = Store::open_in_memory().unwrap();
        store.record_episode_download("https://a/1.mp3", None, "1.mp3", 100, 10).unwrap();
        store.record_episode_download("https://a/2.mp3", None, "2.mp3", 200, 20).unwrap();
        store
            .save_episode_position("https://a/2.mp3", None, 30.5, Some(60.0), false, 30)
            .unwrap();
        store
            .save_episode_position("https://a/1.mp3", None, 120.0, Some(120.0), true, 40)
            .unwrap();
        let episode = store.episode("https://a/2.mp3").unwrap().unwrap();
        assert_eq!(episode.file_name.as_deref(), Some("2.mp3"));
        assert_eq!(episode.position_secs, 30.5);
        assert_eq!(episode.duration_secs, Some(60.0));
        let order: Vec<String> = store
            .downloaded_episodes()
            .unwrap()
            .into_iter()
            .map(|episode| episode.url)
            .collect();
        assert_eq!(order, ["https://a/1.mp3", "https://a/2.mp3"]);
        assert_eq!(
            store.forget_episode_download("https://a/1.mp3").unwrap().as_deref(),
            Some("1.mp3")
        );
        assert_eq!(store.downloaded_episodes().unwrap().len(), 1);
        // The position outlives the download.
        assert!(store.episode("https://a/1.mp3").unwrap().unwrap().finished);
    }
}
