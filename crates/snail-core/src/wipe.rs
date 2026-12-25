//! Removing everything Snail keeps on this computer (backlogv2 S3.6, D11.5).

use std::io;
use std::path::Path;

use crate::paths::{APP_ID, Paths};

/// What Snail puts in the settings folder besides one `.json` file per settings section.
const CONFIG_ENTRIES: &[&str] = &[
    "snail.sqlite",
    "snail.sqlite-wal",
    "snail.sqlite-shm",
    "snail.sqlite.rebuild",
    "snail.sqlite.rebuild-journal",
    "snail.sqlite.restore",
    "backups",
    "store-damaged",
    "store-checked",
    "secrets.enc",
    "desktop-open",
    "window-instance.lock",
];
/// What it puts in the cache folder.
const CACHE_ENTRIES: &[&str] = &["files", "archive", "episodes", "updates", "logs"];

/// Delete Snail's folders. Nothing may have them open. A folder with Snail's own name goes
/// whole. One chosen through an environment variable can hold other things, so there only what
/// Snail made is deleted.
pub fn remove_all(paths: &Paths) -> io::Result<()> {
    let mut first = Ok(());
    let mut keep = |result: io::Result<()>| {
        if let Err(error) = result
            && first.is_ok()
        {
            first = Err(error);
        }
    };
    let ours = |dir: &Path| dir.ends_with(APP_ID);
    if ours(&paths.config) {
        keep(remove(&paths.config));
    } else {
        for name in CONFIG_ENTRIES {
            keep(remove(&paths.config.join(name)));
        }
        for entry in std::fs::read_dir(&paths.config)
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry.path().extension().is_some_and(|ext| ext == "json") {
                keep(remove(&entry.path()));
            }
        }
    }
    if ours(&paths.cache) {
        keep(remove(&paths.cache));
    } else {
        for name in CACHE_ENTRIES {
            keep(remove(&paths.cache.join(name)));
        }
    }
    if !paths.log.starts_with(&paths.cache) {
        for entry in std::fs::read_dir(&paths.log)
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("snail.log")
                || name.starts_with("crash-")
                || name == "update-install.log"
            {
                keep(remove(&entry.path()));
            }
        }
    }
    first
}

fn remove(path: &Path) -> io::Result<()> {
    // A link is removed, never followed.
    let Ok(kind) = std::fs::symlink_metadata(path).map(|meta| meta.file_type()) else {
        return Ok(());
    };
    if kind.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_someone_chose_keeps_what_is_not_snails() {
        let root = std::env::temp_dir().join(format!("snail-wipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths {
            config: root.join("mine"),
            cache: root.join(APP_ID),
            log: root.join(APP_ID).join("logs"),
        };
        paths.ensure().unwrap();
        for name in ["snail.sqlite", "general.json", "secrets.enc", "novel.txt"] {
            std::fs::write(paths.config.join(name), "x").unwrap();
        }
        std::fs::create_dir_all(paths.config.join("backups")).unwrap();
        std::fs::write(paths.log_file(), "x").unwrap();
        remove_all(&paths).unwrap();
        let left: Vec<_> = std::fs::read_dir(&paths.config)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["novel.txt"]);
        assert!(!paths.cache.exists());
        remove_all(&paths).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
