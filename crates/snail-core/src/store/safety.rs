//! Keeping the store safe across upgrades and damage (backlogv2 S3.1, D11.2, E18.7).
//!
//! Before a migration touches a store, a copy goes to `backups/` beside it and the newest two are
//! kept. A migration that fails puts the copy back, so the version that wrote it can still open
//! it. A store SQLite calls damaged is set aside, never deleted, and everything still readable
//! moves into a new one. Whatever was lost comes back from the server, because the rebuilt store
//! asks every account for a full sync.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, ErrorCode, OpenFlags, params};

use super::{Store, configure, schema};
use crate::atomic_file::replace_file;
use crate::paths::Paths;

/// How many pre-upgrade copies stay on disk.
const KEEP_BACKUPS: usize = 2;
/// How many damaged stores stay on disk after a rebuild.
const KEEP_DAMAGED: usize = 1;
/// Left behind when damage is noticed while running, so the next launch rebuilds.
const DAMAGE_MARKER: &str = "store-damaged";
/// The most reads spent looking for rows between damaged pages of one table.
const MAX_PROBES: usize = 4_000;

/// Set once SQLite has reported damage in this run.
static DAMAGE_SEEN: AtomicBool = AtomicBool::new(false);

/// How far opening may go to end up with a usable store.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOptions {
    /// Replace a damaged store. Only the one running app may ask for this: a command-line tool
    /// can run beside it, and must not swap the file the app is using.
    pub repair: bool,
    /// Upgrade even when no copy could be made. Only after the person said so.
    pub without_backup: bool,
}

/// What opening the store had to do beyond opening it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreRepair {
    /// Damage was found and the readable rows were moved to a new store.
    Rebuilt {
        rows: u64,
        /// The rows came from a pre-upgrade copy because the store itself was unreadable.
        from_backup: bool,
        damaged: PathBuf,
    },
}

/// Why the store could not be opened. Each one needs different words from the app.
#[derive(Debug)]
pub enum OpenError {
    /// There is no room for the copy that must exist before an upgrade.
    NoRoomForBackup {
        needed: u64,
        available: u64,
    },
    /// The upgrade failed. `restored` says the earlier store is back in place.
    UpgradeFailed {
        restored: bool,
        error: anyhow::Error,
    },
    Other(anyhow::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRoomForBackup { needed, available } => write!(
                f,
                "the pre-upgrade copy needs {needed} bytes and {available} are free"
            ),
            Self::UpgradeFailed { restored, error } => {
                write!(f, "the upgrade failed (restored: {restored}): {error:#}")
            }
            Self::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<anyhow::Error> for OpenError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Whether SQLite says the file itself is damaged, as opposed to busy, full or misused.
pub fn is_damage(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            })
    })
}

/// Whether damage has been reported since the app started.
pub fn damage_seen() -> bool {
    DAMAGE_SEEN.load(Ordering::Relaxed)
}

/// Remember damage found while running. Called for every failed store call, so it is cheap for
/// the ordinary errors.
pub(super) fn note_error(marker: Option<&Path>, error: &anyhow::Error) {
    let Some(marker) = marker.filter(|_| is_damage(error)) else {
        return;
    };
    if !DAMAGE_SEEN.swap(true, Ordering::Relaxed) {
        log::error!("the store is damaged and will be rebuilt at the next launch");
        if let Err(error) = std::fs::write(marker, b"") {
            log::warn!("could not leave the damage marker: {error}");
        }
    }
}

pub(super) fn damage_marker(paths: &Paths) -> PathBuf {
    paths.config.join(DAMAGE_MARKER)
}

pub fn backups_dir(paths: &Paths) -> PathBuf {
    paths.config.join("backups")
}

/// Bring the store on disk to the current schema, with a copy taken first and repaired if it is
/// damaged. Nothing else may have it open.
pub(super) fn prepare(
    paths: &Paths,
    options: OpenOptions,
) -> Result<Option<StoreRepair>, OpenError> {
    let db = paths.store_db();
    let existed = db.metadata().is_ok_and(|meta| meta.len() > 0);
    if !existed {
        return Ok(None);
    }
    let marker = damage_marker(paths);
    let marked = marker.exists();
    let version = match probe(&db, marked && options.repair) {
        Ok(version) => version,
        Err(error) if options.repair && is_damage(&error) => {
            log::error!("the store is damaged: {error:#}");
            let repair = rebuild(paths)?;
            let _ = std::fs::remove_file(&marker);
            return Ok(Some(repair));
        }
        Err(error) => return Err(error.into()),
    };
    if marked && options.repair {
        // The full check passed, so the report was about something that has since healed, such
        // as a search index that was rewritten.
        let _ = std::fs::remove_file(&marker);
    }
    if version == 0 || version >= schema::latest_version() {
        return Ok(None);
    }
    let backup = match back_up(paths, version) {
        Ok(path) => Some(path),
        Err(error) if options.without_backup => {
            log::warn!("upgrading without a copy, as asked: {error}");
            None
        }
        Err(error) => return Err(error),
    };
    if let Err(error) = migrate_file(&db) {
        if options.repair && is_damage(&error) {
            log::error!("the store is damaged: {error:#}");
            return Ok(Some(rebuild(paths)?));
        }
        let restored = match &backup {
            Some(copy) => restore(copy, &db)
                .inspect_err(|error| log::error!("could not put the copy back: {error:#}"))
                .is_ok(),
            None => false,
        };
        return Err(OpenError::UpgradeFailed { restored, error });
    }
    prune(&backups_dir(paths), "snail-v", KEEP_BACKUPS);
    Ok(None)
}

/// The schema version, and with `thorough` whether every page is sound.
fn probe(db: &Path, thorough: bool) -> Result<u32> {
    let conn = Connection::open(db).with_context(|| format!("open {}", db.display()))?;
    configure(&conn)?;
    let version = schema::version(&conn)?;
    if thorough {
        check(&conn)?;
    }
    Ok(version)
}

fn migrate_file(db: &Path) -> Result<()> {
    let mut conn = Connection::open(db)?;
    configure(&conn)?;
    schema::migrate(&mut conn, None)?;
    Ok(())
}

/// SQLite's own structural check. Reads the whole file, so it never runs on the way to a window
/// unless damage was already reported.
fn check(conn: &Connection) -> Result<()> {
    let verdict: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if verdict == "ok" {
        return Ok(());
    }
    Err(anyhow!(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(verdict),
    )))
}

fn sibling(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis())
}

/// Copy the store to `backups/`. The file is copied whole, which file systems that can clone do
/// at once and without using space.
fn back_up(paths: &Paths, version: u32) -> Result<PathBuf, OpenError> {
    let db = paths.store_db();
    let dir = backups_dir(paths);
    std::fs::create_dir_all(&dir).map_err(anyhow::Error::from)?;
    // Fold the write-ahead log into the file first, or the copy would miss the latest changes.
    // The connection is closed before the copy: closing any other handle to the file inside this
    // process would drop SQLite's locks on it.
    let settled = {
        let conn = Connection::open(&db).map_err(anyhow::Error::from)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(anyhow::Error::from)?;
        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .map_err(anyhow::Error::from)?;
        busy == 0
    };
    let size = db.metadata().map_err(anyhow::Error::from)?.len();
    let target = dir.join(format!("snail-v{version}-{}.sqlite", stamp()));
    let partial = sibling(&target, ".partial");
    let result = if settled {
        std::fs::copy(&db, &partial)
            .map(drop)
            .map_err(anyhow::Error::from)
    } else {
        // Another process is reading. SQLite can still take a consistent copy itself.
        Connection::open(&db)
            .and_then(|conn| {
                conn.execute("VACUUM INTO ?1", [partial.to_string_lossy()])
                    .map(drop)
            })
            .map_err(anyhow::Error::from)
    };
    let result = result.and_then(|()| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)?
            .sync_all()?;
        replace_file(&partial, &target)?;
        Ok(())
    });
    if let Err(error) = result {
        let _ = std::fs::remove_file(&partial);
        if let Some(space) = crate::disk::space(&dir).filter(|space| space.available < size) {
            return Err(OpenError::NoRoomForBackup {
                needed: size,
                available: space.available,
            });
        }
        return Err(error.context("copy the store before upgrading").into());
    }
    log::info!("copied the v{version} store to {}", target.display());
    Ok(target)
}

/// Move `copy` to where the store was. A rename needs no space, and a full disk is a likely
/// reason for the upgrade to have failed.
fn restore(copy: &Path, db: &Path) -> Result<()> {
    // The log belongs to the file being replaced. Left behind, SQLite would apply it to the copy.
    for suffix in ["-wal", "-shm"] {
        match std::fs::remove_file(sibling(db, suffix)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    replace_file(copy, db)?;
    Ok(())
}

fn stores_in(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "sqlite")
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(prefix))
        })
        .collect();
    // The name ends in the time it was made, and the version before it varies in width.
    found.sort_by_key(|path| {
        path.file_stem()
            .and_then(|stem| {
                stem.to_string_lossy()
                    .rsplit('-')
                    .next()?
                    .parse::<u128>()
                    .ok()
            })
            .unwrap_or(0)
    });
    found
}

/// Delete all but the newest `keep` files made here under `prefix`.
fn prune(dir: &Path, prefix: &str, keep: usize) {
    let found = stores_in(dir, prefix);
    for old in found.iter().take(found.len().saturating_sub(keep)) {
        for path in [old.clone(), sibling(old, "-wal"), sibling(old, "-shm")] {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Set the damaged store aside and move every readable row into a new one.
fn rebuild(paths: &Paths) -> Result<StoreRepair> {
    let db = paths.store_db();
    let dir = backups_dir(paths);
    std::fs::create_dir_all(&dir)?;
    let damaged = dir.join(format!("damaged-{}.sqlite", stamp()));
    let fresh = sibling(&db, ".rebuild");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(sibling(&fresh, suffix));
    }

    // Fill the new store while the damaged one is still in place, so a crash or a full disk part
    // of the way through leaves the next launch to start again from the same file.
    let mut from_backup = false;
    let mut rows = salvage(&db, &fresh, false).unwrap_or_else(|error| {
        log::warn!("nothing could be read from the damaged store: {error:#}");
        0
    });
    if !has_accounts(&fresh) {
        // Newest first. Work that was waiting to be sent is left out: the copy is older than the
        // store, so it may already have been sent.
        for copy in stores_in(&dir, "snail-v").iter().rev() {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(sibling(&fresh, suffix));
            }
            match salvage(copy, &fresh, true) {
                Ok(count) if has_accounts(&fresh) => {
                    rows = count;
                    from_backup = true;
                    break;
                }
                Ok(_) => {}
                Err(error) => log::warn!("could not read {}: {error:#}", copy.display()),
            }
        }
    }
    if !fresh.exists() {
        let mut conn = Connection::open(&fresh)?;
        schema::migrate(&mut conn, None)?;
    }

    for suffix in ["-wal", "-shm"] {
        let from = sibling(&db, suffix);
        if from.exists() {
            std::fs::rename(from, sibling(&damaged, suffix))?;
        }
    }
    std::fs::rename(&db, &damaged)?;
    replace_file(&fresh, &db)?;
    prune(&dir, "damaged-", KEEP_DAMAGED);
    log::warn!("rebuilt the store with {rows} rows (from a backup: {from_backup})");
    Ok(StoreRepair::Rebuilt {
        rows,
        from_backup,
        damaged,
    })
}

fn has_accounts(db: &Path) -> bool {
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|conn| {
            conn.query_row("SELECT EXISTS(SELECT 1 FROM account)", [], |row| row.get(0))
        })
        .unwrap_or(false)
}

/// Copy what can be read of `source` into a new store at `target`, and return the row count.
fn salvage(source: &Path, target: &Path, drop_queue: bool) -> Result<u64> {
    let from = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let version = schema::version(&from)
        .ok()
        .filter(|version| *version > 0)
        .unwrap_or_else(schema::latest_version);

    let mut to = Connection::open(target)?;
    // One file at the end, with no log beside it to move as well.
    let _mode: String = to.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    // Build the same version the rows were written for, then upgrade it like any other store.
    schema::migrate(&mut to, Some(version))?;
    to.pragma_update(None, "foreign_keys", "OFF")?;

    let mut total = 0;
    {
        let tx = to.transaction()?;
        // Triggers already did their work on these rows once. Only the ones that fill the search
        // indexes run again, because the indexes are built afresh.
        let paused = {
            let mut statement = tx.prepare(
                "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' AND name NOT LIKE '%fts%'",
            )?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (name, _) in &paused {
            tx.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
        }
        for table in plain_tables(&tx)? {
            if drop_queue && matches!(table.as_str(), "pending_op" | "feed_service_op") {
                continue;
            }
            match copy_table(&from, &tx, &table) {
                Ok(count) => total += count,
                Err(error) if is_damage(&error) => {
                    log::warn!("could not read {table}: {error:#}");
                }
                // A full disk has to stop the rebuild, not end it short.
                Err(error) => return Err(error.context(format!("salvage {table}"))),
            }
        }
        drop_dangling(&tx)?;
        copy_counters(&from, &tx)?;
        for (_, sql) in &paused {
            tx.execute_batch(sql)?;
        }
        tx.commit()?;
    }
    to.pragma_update(None, "foreign_keys", "ON")?;
    schema::migrate(&mut to, None)?;
    ask_for_everything(&to)?;
    Ok(total)
}

/// Every table that holds rows of its own, parents before the tables that refer to them.
fn plain_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT name FROM pragma_table_list
         WHERE schema = 'main' AND type = 'table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let mut names = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    names.sort();
    let mut ordered: Vec<String> = Vec::new();
    while !names.is_empty() {
        let before = names.len();
        let mut waiting = Vec::new();
        for name in names {
            let mut parents = conn.prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")?;
            let ready = parents
                .query_map([&name], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .all(|parent| parent == &name || ordered.contains(parent));
            if ready {
                ordered.push(name);
            } else {
                waiting.push(name);
            }
        }
        if waiting.len() == before {
            // Tables that refer to each other. Their order only affects the search text.
            ordered.append(&mut waiting);
        }
        names = waiting;
    }
    Ok(ordered)
}

fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?;
    let names = statement
        .query_map([table], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

fn copy_table(from: &Connection, to: &Connection, table: &str) -> Result<u64> {
    let theirs = columns(from, table)?;
    let shared: Vec<String> = columns(to, table)?
        .into_iter()
        .filter(|name| theirs.contains(name))
        .collect();
    if shared.is_empty() {
        return Ok(0);
    }
    let without_rowid: bool = to.query_row(
        "SELECT wr FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    let list = shared
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let marks = vec!["?"; shared.len()].join(", ");
    let mut insert = to.prepare(&format!(
        "INSERT OR REPLACE INTO \"{table}\" ({list}) VALUES ({marks})"
    ))?;
    let width = shared.len();
    let version_key = (table == "meta").then(|| shared.iter().position(|name| name == "key"));
    let mut copied = 0;
    let mut store = |row: &rusqlite::Row<'_>, first: usize| -> Result<()> {
        let values = (first..first + width)
            .map(|index| row.get::<_, rusqlite::types::Value>(index))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if let Some(Some(key)) = version_key
            && values[key] == rusqlite::types::Value::Text("schema_version".into())
        {
            return Ok(());
        }
        match insert.execute(rusqlite::params_from_iter(values)) {
            Ok(_) => copied += 1,
            // A damaged row can break a rule the schema has. Leave that one behind.
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                log::warn!("a damaged {table} row was left out");
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    };

    if without_rowid {
        // No row numbers to step around damage with, so read what lies on either side of it.
        let key = {
            let mut statement =
                to.prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")?;
            statement
                .query_map([table], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for direction in ["", " DESC"] {
            let order = key
                .iter()
                .map(|name| format!("\"{name}\"{direction}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement =
                from.prepare(&format!("SELECT {list} FROM \"{table}\" ORDER BY {order}"))?;
            let mut rows = statement.query([])?;
            loop {
                match rows.next() {
                    Ok(Some(row)) => store(row, 0)?,
                    Ok(None) => {
                        drop(rows);
                        return Ok(copied);
                    }
                    Err(error) => {
                        log::warn!("{table} is damaged: {error}");
                        break;
                    }
                }
            }
        }
        return Ok(copied);
    }

    // Read forward to the first damaged page and backward to the last, then look for more between
    // them by halving the gap.
    let forward = format!(
        "SELECT rowid, {list} FROM \"{table}\" NOT INDEXED
         WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid"
    );
    let backward = format!("{forward} DESC");
    let mut gaps = std::collections::VecDeque::from([(i64::MIN, i64::MAX)]);
    let mut probes = 0;
    while let Some((low, high)) = gaps.pop_front() {
        probes += 1;
        if probes > MAX_PROBES {
            log::warn!("{table} has more damage than the rebuild searches through");
            break;
        }
        let (reached, clean) = scan(from, &forward, low, high, &mut store)?;
        if clean {
            continue;
        }
        let low = reached.map_or(low, |id| id.saturating_add(1));
        let (reached, clean) = scan(from, &backward, low, high, &mut store)?;
        if clean {
            continue;
        }
        let mut high = reached.map_or(high, |id| id.saturating_sub(1));
        let mut low = low;
        if low == i64::MIN {
            low = 0;
        }
        if high == i64::MAX {
            // Nothing readable at the end says how far the table goes. Its counter may.
            high = from
                .query_row(
                    "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap_or(low.saturating_add(50_000_000));
        }
        if low < high {
            let middle = low + (high - low) / 2;
            gaps.push_back((low, middle));
            gaps.push_back((middle + 1, high));
        }
    }
    Ok(copied)
}

/// Read one direction until the end or the first damaged page. Returns the last row id reached
/// and whether the end was reached.
fn scan(
    from: &Connection,
    sql: &str,
    low: i64,
    high: i64,
    store: &mut impl FnMut(&rusqlite::Row<'_>, usize) -> Result<()>,
) -> Result<(Option<i64>, bool)> {
    let mut last = None;
    let mut statement = match from.prepare_cached(sql) {
        Ok(statement) => statement,
        Err(error) => return Err(error.into()),
    };
    let mut rows = statement.query(params![low, high])?;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let id = row.get(0)?;
                store(row, 1)?;
                last = Some(id);
            }
            Ok(None) => return Ok((last, true)),
            Err(_) => return Ok((last, false)),
        }
    }
}

/// Carry the never-reused id counters over, so a cursor that points past a lost row still works.
fn copy_counters(from: &Connection, to: &Connection) -> Result<()> {
    let counters = from
        .prepare("SELECT name, seq FROM sqlite_sequence")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    for (name, seq) in counters {
        let changed = to.execute(
            "UPDATE sqlite_sequence SET seq = max(seq, ?2) WHERE name = ?1",
            params![name, seq],
        )?;
        if changed == 0 && !columns(to, &name)?.is_empty() {
            to.execute(
                "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                params![name, seq],
            )?;
        }
    }
    Ok(())
}

/// Clear or delete rows whose parent was lost, until every reference resolves.
fn drop_dangling(conn: &Connection) -> Result<()> {
    loop {
        let broken = {
            let mut statement =
                conn.prepare("SELECT \"table\", rowid, fkid FROM pragma_foreign_key_check")?;
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if broken.is_empty() {
            return Ok(());
        }
        for (table, rowid, key) in broken {
            let (column, parent, action): (String, String, String) = conn.query_row(
                "SELECT \"from\", \"table\", on_delete FROM pragma_foreign_key_list(?1)
                 WHERE id = ?2 AND seq = 0",
                params![table, key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            // The same thing deleting the parent would have done.
            match rowid {
                Some(rowid) if action == "SET NULL" => conn.execute(
                    &format!("UPDATE \"{table}\" SET \"{column}\" = NULL WHERE rowid = ?1"),
                    [rowid],
                )?,
                Some(rowid) => {
                    conn.execute(&format!("DELETE FROM \"{table}\" WHERE rowid = ?1"), [rowid])?
                }
                // A table without row numbers. All of them refer to a parent's `id`.
                None => conn.execute(
                    &format!(
                        "DELETE FROM \"{table}\" WHERE \"{column}\" NOT IN (SELECT id FROM \"{parent}\")"
                    ),
                    [],
                )?,
            };
        }
    }
}

/// Forget how far every sync had got, so the next one fetches whatever the damage took.
fn ask_for_everything(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "UPDATE sync_state SET full_resync_needed = 1, cursor_json = NULL,
             history_id = NULL, sync_token = NULL, ctag = NULL;
         INSERT INTO sync_state (account_id, kind, collection, full_resync_needed, last_sync)
             SELECT id, 'account', '', 1, 0 FROM account
             WHERE id NOT IN (SELECT account_id FROM sync_state WHERE account_id IS NOT NULL);
         UPDATE feed SET etag = NULL, last_modified = NULL;",
    )?;
    Ok(())
}

/// When the store was last read through, as seconds since the epoch.
const CHECKED_FILE: &str = "store-checked";
const CHECK_EVERY: i64 = 7 * 86_400;

impl Store {
    /// [`Self::check_for_damage`], at most once a week.
    pub fn check_if_due(paths: &Paths, now: i64) -> Result<Option<bool>> {
        let file = paths.config.join(CHECKED_FILE);
        let last = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        // A date in the future is a clock that was wrong.
        if last.is_some_and(|last| (0..CHECK_EVERY).contains(&(now - last))) {
            return Ok(None);
        }
        let sound = Self::check_for_damage(paths)?;
        std::fs::write(&file, now.to_string())?;
        Ok(Some(sound))
    }

    /// Read the whole store looking for damage, on a connection of its own so the app stays
    /// usable. Damage is remembered for the next launch. Returns whether the store is sound.
    pub fn check_for_damage(paths: &Paths) -> Result<bool> {
        let conn = Connection::open_with_flags(
            paths.store_db(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        match check(&conn) {
            Ok(()) => Ok(true),
            Err(error) if is_damage(&error) => {
                note_error(Some(&damage_marker(paths)), &error);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
