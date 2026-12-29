//! Keeping the store through a bad upgrade or a damaged file (backlogv2 S3.1).
//!
//! Most of the store is a copy of what the servers hold, but unsent mail, drafts, snoozes, filters
//! and local reminders are nowhere else. So the store is copied before a migration and put back if
//! the migration fails, and a damaged store is rebuilt from every row that can still be read rather
//! than started again. Nothing here deletes a store: a damaged one is moved aside and kept.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, OpenFlags, params_from_iter};

use super::{Store, configure, schema};
use crate::atomic_file::replace_file;
use crate::paths::Paths;

/// How many copies made before an upgrade are kept.
const KEEP: usize = 2;
/// Left free on the volume after a backup, so making one never fills the disk.
const HEADROOM: u64 = 256 * 1024 * 1024;
/// Places in one table the salvage will step around before it settles for what it has.
const MAX_GAPS: usize = 400;

/// What a repair did, for telling the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// The damaged store, kept as it was found.
    pub damaged: PathBuf,
    /// Rows carried over.
    pub rows: u64,
    /// Tables that lost something.
    pub incomplete: Vec<String>,
    /// Nothing in the damaged file could be read, so the copy from the last upgrade was used.
    pub from_backup: bool,
}

/// Where copies of the store are kept, beside it.
pub fn directory(paths: &Paths) -> PathBuf {
    paths.config.join("store-backups")
}

/// Present when a check found damage in a running store; the next launch repairs it.
fn marker(paths: &Paths) -> PathBuf {
    paths.config.join("store-damaged")
}

/// A finished rebuild waiting to take the store's place.
fn rebuilt(paths: &Paths) -> PathBuf {
    paths.config.join("snail.sqlite.rebuilt")
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// Whether an error means the file itself is bad, not busy, missing or full.
pub fn is_damage(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<rusqlite::Error>())
        .any(is_damage_code)
}

fn is_damage_code(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

// --- Upgrades -------------------------------------------------------------------------------

/// Bring `conn` up to date. An existing store is copied first and put back if any step fails, so
/// the version of Snail that wrote it can still open it.
pub(super) fn upgrade(
    mut conn: Connection,
    paths: &Paths,
    target: Option<u32>,
) -> Result<Connection> {
    let from = schema::version(&conn)?;
    let to = target.unwrap_or_else(schema::latest_version);
    if from == 0 || from >= to {
        schema::migrate(&mut conn, target)?;
        return Ok(conn);
    }
    let backup = back_up(&conn, paths, from).context(
        "Snail could not back up its mail database before updating it, so it was left as it is",
    )?;
    if let Err(error) = schema::migrate(&mut conn, target) {
        drop(conn);
        restore(&backup, &paths.store_db()).with_context(|| {
            format!(
                "the update failed ({error:#}) and the copy at {} could not be put back",
                backup.display()
            )
        })?;
        return Err(error.context(
            "Snail could not update its mail database. It was put back as it was before the update",
        ));
    }
    prune(paths);
    Ok(conn)
}

/// Copy the open store, including anything still in its write-ahead log.
fn back_up(conn: &Connection, paths: &Paths, version: u32) -> Result<PathBuf> {
    let directory = directory(paths);
    std::fs::create_dir_all(&directory)?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let needed = (pages * page_size) as u64 + HEADROOM;
    if let Some(space) = crate::disk::space(&directory)
        && space.available < needed
    {
        bail!(
            "it needs {} MB free and the disk has {} MB",
            needed / 1_000_000,
            space.available / 1_000_000
        );
    }
    let path = directory.join(format!("snail-v{version}-{}.sqlite", stamp()));
    let part = sidecar(&path, ".part");
    let result = (|| -> Result<()> {
        {
            let mut copy = Connection::open(&part)?;
            match Backup::new(conn, &mut copy)?.step(-1)? {
                StepResult::Done => {}
                _ => bail!("another copy of Snail is using the database"),
            }
            // A copy that cannot be read back is no backup.
            ensure!(
                schema::version(&copy)? == version,
                "the copy is not readable"
            );
        }
        std::fs::File::options()
            .write(true)
            .open(&part)?
            .sync_all()?;
        replace_file(&part, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.map(|()| path)
}

/// Put a copy in the store's place. Every connection to the store must be closed.
fn restore(backup: &Path, store: &Path) -> Result<()> {
    let part = sidecar(store, ".restore");
    std::fs::copy(backup, &part)?;
    // The log belongs to the store being replaced; left behind, it would be replayed into the copy.
    remove_if_present(&sidecar(store, "-wal"))?;
    remove_if_present(&sidecar(store, "-shm"))?;
    replace_file(&part, store)?;
    Ok(())
}

/// The copies made before upgrades, newest first.
fn backups(paths: &Paths) -> Vec<PathBuf> {
    let mut found: Vec<(u128, PathBuf)> = std::fs::read_dir(directory(paths))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let rest = name.strip_prefix("snail-v")?.strip_suffix(".sqlite")?;
            let (_, at) = rest.split_once('-')?;
            Some((at.parse().ok()?, entry.path()))
        })
        .collect();
    found.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    found.into_iter().map(|(_, path)| path).collect()
}

fn prune(paths: &Paths) {
    for old in backups(paths).into_iter().skip(KEEP) {
        if let Err(error) = std::fs::remove_file(&old) {
            log::warn!("could not remove an old store backup: {error}");
        }
    }
}

// --- Damage ---------------------------------------------------------------------------------

impl Store {
    /// Open the store, repairing it first if it is damaged. `Some` says what a repair did.
    pub fn open_or_recover(paths: &Paths) -> Result<(Self, Option<Recovery>)> {
        paths.ensure()?;
        let flagged = marker(paths).exists() && paths.store_db().exists();
        if !flagged {
            match Self::open(paths) {
                Err(error) if is_damage(&error) => {
                    log::error!("the store is damaged: {error:#}");
                }
                opened => return opened.map(|store| (store, None)),
            }
        }
        let recovery = recover(paths).context("Snail’s mail database is damaged")?;
        remove_if_present(&marker(paths))?;
        Ok((Self::open(paths)?, Some(recovery)))
    }

    /// Read every page of the store looking for damage, on a connection of its own so the app
    /// carries on. Damage is noted for the next launch to repair. Returns whether it is sound.
    pub fn check_for_damage(paths: &Paths) -> Result<bool> {
        let sound = (|| -> Result<bool> {
            let conn = Connection::open_with_flags(
                paths.store_db(),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            quick_check(&conn)
        })();
        let sound = match sound {
            Err(error) if is_damage(&error) => false,
            other => other?,
        };
        if !sound {
            std::fs::write(marker(paths), b"")?;
        }
        Ok(sound)
    }
}

fn quick_check(conn: &Connection) -> Result<bool> {
    let answer: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    Ok(answer == "ok")
}

/// A repair stopped between moving the damaged store away and moving the rebuilt one in.
pub(super) fn finish_interrupted(paths: &Paths) -> Result<()> {
    let ready = rebuilt(paths);
    if ready.exists() && !paths.store_db().exists() {
        std::fs::rename(&ready, paths.store_db())?;
    }
    Ok(())
}

fn recover(paths: &Paths) -> Result<Recovery> {
    let store = paths.store_db();
    let part = paths.config.join("snail.sqlite.part");
    let clear = || -> Result<()> {
        for path in [part.clone(), sidecar(&part, "-wal"), sidecar(&part, "-shm")] {
            remove_if_present(&path)?;
        }
        Ok(())
    };
    clear()?;
    let mut fresh = fresh_store(&part)?;
    let mut outcome = match Connection::open(&store) {
        Ok(source) => salvage(&source, &fresh)?,
        Err(_) => Salvaged::default(),
    };
    let mut from_backup = false;
    if !outcome.has_anything() {
        // Not one row: the file is not a database any more. Fall back to the last upgrade's copy.
        for backup in backups(paths) {
            drop(fresh);
            clear()?;
            std::fs::copy(&backup, &part)?;
            let older = Connection::open(&part)
                .map_err(anyhow::Error::from)
                .and_then(|mut conn| {
                    configure(&conn)?;
                    schema::migrate(&mut conn, None)?;
                    // These were waiting when the copy was made. By now they have been sent, or given
                    // up; sending them again would be worse than forgetting them.
                    conn.execute("DELETE FROM pending_op", [])?;
                    Ok(conn)
                });
            match older {
                Ok(conn) => {
                    let messages: i64 =
                        conn.query_row("SELECT count(*) FROM message", [], |row| row.get(0))?;
                    outcome.rows = messages as u64;
                    fresh = conn;
                    from_backup = true;
                    break;
                }
                Err(error) => {
                    log::warn!("a store backup could not be used: {error:#}");
                    clear()?;
                    fresh = fresh_store(&part)?;
                }
            }
        }
    }
    // The servers fill in whatever is missing.
    fresh.execute(
        "UPDATE sync_state SET full_resync_needed = 1, cursor_json = NULL, history_id = NULL,
            sync_token = NULL, ctag = NULL",
        [],
    )?;
    ensure!(
        quick_check(&fresh)?,
        "the rebuilt database did not check out"
    );
    let _: String = fresh.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    drop(fresh);
    std::fs::File::options()
        .write(true)
        .open(&part)?
        .sync_all()?;
    replace_file(&part, &rebuilt(paths))?;

    let directory = directory(paths);
    std::fs::create_dir_all(&directory)?;
    let damaged = directory.join(format!("damaged-{}.sqlite", stamp()));
    for suffix in ["-wal", "-shm"] {
        let from = sidecar(&store, suffix);
        if from.exists() {
            std::fs::rename(&from, sidecar(&damaged, suffix))?;
        }
    }
    std::fs::rename(&store, &damaged)?;
    finish_interrupted(paths)?;
    Ok(Recovery {
        damaged,
        rows: outcome.rows,
        incomplete: outcome.incomplete,
        from_backup,
    })
}

fn fresh_store(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    configure(&conn)?;
    schema::migrate(&mut conn, None)?;
    Ok(conn)
}

#[derive(Default)]
struct Salvaged {
    rows: u64,
    incomplete: Vec<String>,
}

impl Salvaged {
    fn has_anything(&self) -> bool {
        self.rows > 0
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn strings(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The store's own tables: not SQLite's, and not the search indexes, which are rebuilt.
fn tables(conn: &Connection) -> Result<Vec<String>> {
    strings(
        conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
           AND name NOT LIKE '%\\_fts' ESCAPE '\\' AND name NOT LIKE '%\\_fts\\_%' ESCAPE '\\'
         ORDER BY rowid",
    )
}

fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    strings(
        conn,
        &format!("SELECT name FROM pragma_table_info({})", quoted_text(table)),
    )
}

fn quoted_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Copy every readable row of `source` into the empty, up-to-date store `fresh`.
fn salvage(source: &Connection, fresh: &Connection) -> Result<Salvaged> {
    let mut outcome = Salvaged::default();
    fresh.pragma_update(None, "foreign_keys", "OFF")?;
    let tx = fresh.unchecked_transaction()?;
    // Triggers would act on each copied row as if it had just arrived. They come back at the end.
    let triggers = strings(
        fresh,
        "SELECT sql FROM sqlite_master WHERE type = 'trigger'",
    )?;
    for name in strings(
        fresh,
        "SELECT name FROM sqlite_master WHERE type = 'trigger'",
    )? {
        tx.execute_batch(&format!("DROP TRIGGER {}", quoted(&name)))?;
    }
    for table in tables(fresh)? {
        let (rows, complete) = copy_table(source, fresh, &table)?;
        outcome.rows += rows;
        if !complete {
            outcome.incomplete.push(table);
        }
    }
    drop_dangling(fresh)?;
    for trigger in triggers {
        tx.execute_batch(&trigger)?;
    }
    tx.execute_batch(REBUILD_SEARCH)?;
    tx.commit()?;
    fresh.pragma_update(None, "foreign_keys", "ON")?;
    Ok(outcome)
}

/// Fill the search indexes from the tables, as their triggers would have.
const REBUILD_SEARCH: &str = "
INSERT INTO message_fts (message_fts) VALUES ('rebuild');
INSERT INTO feed_item_fts (feed_item_fts) VALUES ('rebuild');
DELETE FROM event_fts;
INSERT INTO event_fts (rowid, title, location, notes, people)
    SELECT e.id, coalesce(e.summary, ''), coalesce(e.location, ''), coalesce(e.description, ''),
        (SELECT coalesce(group_concat(email || ' ' || coalesce(display_name, ''), ' '), '')
         FROM attendee WHERE event_id = e.id)
    FROM event e;
DELETE FROM reminder_item_fts;
INSERT INTO reminder_item_fts (rowid, title, notes)
    SELECT id, title, coalesce(notes, '') FROM reminder_item;
";

/// Copy one table, returning how many rows came over and whether that was all of them.
fn copy_table(source: &Connection, fresh: &Connection, table: &str) -> Result<(u64, bool)> {
    let wanted = columns(fresh, table)?;
    let Ok(available) = columns(source, table) else {
        return Ok((0, false));
    };
    let shared: Vec<String> = wanted
        .into_iter()
        .filter(|name| available.contains(name))
        .map(|name| quoted(&name))
        .collect();
    if shared.is_empty() {
        // Absent from an older store, or lost with the list of tables.
        return Ok((0, false));
    }
    let name = quoted(table);
    let list = shared.join(", ");
    let marks = vec!["?"; shared.len()].join(", ");
    let has_rowid = fresh
        .prepare(&format!("SELECT rowid FROM {name} LIMIT 0"))
        .is_ok();
    // The new store's version stays; its seeded rows give way to the user's own.
    let replaced = std::cell::Cell::new(false);
    let filter = if table == "meta" {
        "key <> 'schema_version'"
    } else {
        "1"
    };
    let mut insert = fresh.prepare(
        &if has_rowid && !shared.iter().any(|name| name == "\"rowid\"") {
            format!("INSERT OR IGNORE INTO {name} (rowid, {list}) VALUES (?, {marks})")
        } else {
            format!("INSERT OR IGNORE INTO {name} ({list}) VALUES ({marks})")
        },
    )?;
    let mut rows = 0u64;
    let mut keep = |values: Vec<Value>| -> Result<()> {
        if !replaced.replace(true) {
            fresh.execute(&format!("DELETE FROM {name} WHERE {filter}"), [])?;
        }
        rows += insert.execute(params_from_iter(values))? as u64;
        Ok(())
    };

    if !has_rowid {
        let complete = scan(
            source,
            &format!("SELECT {list} FROM {name} WHERE {filter}"),
            &[],
            shared.len(),
            &mut keep,
        )?
        .1;
        return Ok((rows, complete));
    }

    // Read forwards to the first bad place, backwards to the last, then look between them.
    let width = shared.len() + 1;
    let mut ranges = vec![(i64::MIN, i64::MAX)];
    let mut gaps = 0;
    while let Some((low, high)) = ranges.pop() {
        let select = format!(
            "SELECT rowid, {list} FROM {name} WHERE rowid BETWEEN ? AND ? AND {filter} ORDER BY rowid"
        );
        let (first, complete) = scan(source, &select, &[low, high], width, &mut keep)?;
        if complete {
            continue;
        }
        gaps += 1;
        let low = first.map_or(low, |last| last.saturating_add(1));
        let (last, _) = scan(
            source,
            &format!("{select} DESC"),
            &[low, high],
            width,
            &mut keep,
        )?;
        let high = last.map_or(high, |first| first.saturating_sub(1));
        if low >= high || gaps >= MAX_GAPS {
            continue;
        }
        // Row ids are positive and dense, so an open end would only be halved to no purpose.
        let (low, high) = (low.max(0), high.min(1 << 40));
        if low < high {
            let middle = low + (high - low) / 2;
            ranges.push((low, middle));
            ranges.push((middle + 1, high));
        }
    }
    Ok((rows, gaps == 0))
}

/// Read rows until the end or the first bad page. Returns the last row id read, and whether the end
/// was reached. Only damage stops it quietly; any other error is the caller's.
fn scan(
    source: &Connection,
    sql: &str,
    bounds: &[i64],
    width: usize,
    keep: &mut impl FnMut(Vec<Value>) -> Result<()>,
) -> Result<(Option<i64>, bool)> {
    let mut last = None;
    let mut statement = match source.prepare(sql) {
        Ok(statement) => statement,
        Err(error) if is_damage_code(&error) => return Ok((None, false)),
        Err(error) => return Err(error.into()),
    };
    let mut rows = statement.query(params_from_iter(bounds))?;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => return Ok((last, true)),
            Err(error) if is_damage_code(&error) => return Ok((last, false)),
            Err(error) => return Err(error.into()),
        };
        let mut values = Vec::with_capacity(width);
        for index in 0..width {
            // Text that is no longer UTF-8 is damage too, but only to this row.
            match row.get::<_, Value>(index) {
                Ok(value) => values.push(value),
                Err(_) => values.push(Value::Null),
            }
        }
        if let Some(Value::Integer(id)) = values.first() {
            last = Some(*id);
        }
        keep(values)?;
    }
}

/// Rows whose parent was lost: let go of the parent where the schema allows it, otherwise drop
/// them, as deleting the parent would have.
fn drop_dangling(conn: &Connection) -> Result<()> {
    let mut rules = Vec::new();
    for table in tables(conn)? {
        let mut statement = conn.prepare(&format!(
            "SELECT id, \"table\", \"from\", \"to\", on_delete FROM pragma_foreign_key_list({})
             ORDER BY id, seq",
            quoted_text(&table)
        ))?;
        let found = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut last = None;
        for (id, parent, from, to, on_delete) in found {
            let to = match to {
                Some(to) => to,
                None => strings(
                    conn,
                    &format!(
                        "SELECT name FROM pragma_table_info({}) WHERE pk = 1",
                        quoted_text(&parent)
                    ),
                )?
                .pop()
                .context("a parent table has no key")?,
            };
            if last != Some(id) {
                rules.push((table.clone(), parent, Vec::new(), on_delete));
                last = Some(id);
            }
            if let Some(rule) = rules.last_mut() {
                rule.2.push((from, to));
            }
        }
    }
    loop {
        let mut changed = 0;
        for (table, parent, keys, on_delete) in &rules {
            let table = quoted(table);
            let present: Vec<String> = keys
                .iter()
                .map(|(from, _)| format!("{table}.{} IS NOT NULL", quoted(from)))
                .collect();
            let matches: Vec<String> = keys
                .iter()
                .map(|(from, to)| format!("parent.{} = {table}.{}", quoted(to), quoted(from)))
                .collect();
            let orphaned = format!(
                "{} AND NOT EXISTS (SELECT 1 FROM {} AS parent WHERE {})",
                present.join(" AND "),
                quoted(parent),
                matches.join(" AND ")
            );
            changed += if on_delete == "SET NULL" {
                let cleared: Vec<String> = keys
                    .iter()
                    .map(|(from, _)| format!("{} = NULL", quoted(from)))
                    .collect();
                conn.execute(
                    &format!("UPDATE {table} SET {} WHERE {orphaned}", cleared.join(", ")),
                    [],
                )?
            } else {
                conn.execute(&format!("DELETE FROM {table} WHERE {orphaned}"), [])?
            };
        }
        if changed == 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NewMessage;

    struct Root(PathBuf, Paths);
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn root() -> Root {
        let root = std::env::temp_dir().join(format!(
            "snail-safety-{}-{}-{:?}",
            std::process::id(),
            stamp(),
            std::thread::current().id()
        ));
        let paths = Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        };
        paths.ensure().unwrap();
        Root(root, paths)
    }

    fn raw(paths: &Paths) -> Connection {
        Connection::open(paths.store_db()).unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Mail, plus the things that exist nowhere but here.
    fn fill(paths: &Paths, messages: usize) -> Vec<String> {
        let store = Store::open(paths).unwrap();
        let account = store
            .insert_account("gmail", "a@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        for index in 0..messages {
            store
                .insert_message(&NewMessage {
                    account_id: account,
                    mailbox_id: Some(inbox),
                    subject: Some(format!("Message {index} zebra")),
                    body_text: Some("lorem ipsum ".repeat(40)),
                    ..Default::default()
                })
                .unwrap();
        }
        store
            .with_db(|conn| {
                conn.execute_batch(
                    "UPDATE message SET snoozed_until = 99 WHERE id = 1;
                     INSERT INTO reminder_item (title, created_at) VALUES ('Buy milk', 0);
                     INSERT INTO meta (key, value) VALUES ('kept', 'yes');",
                )?;
                tables(conn)
            })
            .unwrap()
    }

    fn contents(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
        let width = columns(conn, table).unwrap().len();
        let order = if width > 1 { "1, 2" } else { "1" };
        let mut statement = conn
            .prepare(&format!("SELECT * FROM {} ORDER BY {order}", quoted(table)))
            .unwrap();
        statement
            .query_map([], |row| (0..width).map(|index| row.get(index)).collect())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Overwrite pages in the middle of the file.
    fn scribble(paths: &Paths, pages: std::ops::Range<u64>) {
        use std::io::{Seek, SeekFrom, Write};
        let conn = raw(paths);
        let size = count(&conn, "PRAGMA page_size") as u64;
        let _: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
            .unwrap();
        drop(conn);
        let mut file = std::fs::File::options()
            .write(true)
            .open(paths.store_db())
            .unwrap();
        file.seek(SeekFrom::Start(pages.start * size)).unwrap();
        file.write_all(&vec![0xAB; ((pages.end - pages.start) * size) as usize])
            .unwrap();
    }

    #[test]
    fn an_upgrade_leaves_a_copy_of_the_store_it_changed() {
        let root = root();
        let paths = &root.1;
        let old = schema::latest_version() - 1;
        let mut conn = raw(paths);
        schema::migrate(&mut conn, Some(old)).unwrap();
        conn.execute("INSERT INTO meta (key, value) VALUES ('kept', 'yes')", [])
            .unwrap();
        drop(conn);
        for _ in 0..KEEP + 2 {
            std::fs::create_dir_all(directory(paths)).unwrap();
            std::fs::write(
                directory(paths).join(format!("snail-v1-{}.sqlite", stamp())),
                b"",
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }

        let store = Store::open(paths).unwrap();
        assert_eq!(store.schema_version().unwrap(), schema::latest_version());
        let kept = backups(paths);
        assert_eq!(kept.len(), KEEP);
        let copy = Connection::open(&kept[0]).unwrap();
        assert_eq!(schema::version(&copy).unwrap(), old);
        assert_eq!(
            count(&copy, "SELECT count(*) FROM meta WHERE key = 'kept'"),
            1
        );
        drop(store);
        // Nothing to upgrade, nothing to copy.
        drop(Store::open(paths).unwrap());
        assert_eq!(backups(paths), kept);
    }

    #[test]
    fn a_failed_upgrade_puts_the_store_back() {
        let root = root();
        let paths = &root.1;
        let old = schema::latest_version() - 2;
        let mut conn = raw(paths);
        configure(&conn).unwrap();
        schema::migrate(&mut conn, Some(old)).unwrap();
        // The step before last succeeds; the last one trips over this.
        conn.execute_batch(
            "CREATE TABLE feed_service (mine TEXT); INSERT INTO feed_service VALUES ('x');",
        )
        .unwrap();
        drop(conn);

        let error = Store::open(paths).err().expect("the upgrade fails");
        assert!(format!("{error:#}").contains("put back"), "{error:#}");
        assert!(!is_damage(&error));
        let conn = raw(paths);
        assert_eq!(schema::version(&conn).unwrap(), old);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM feed_service WHERE mine = 'x'"),
            1
        );
        assert!(quick_check(&conn).unwrap());
    }

    #[test]
    fn a_full_disk_stops_a_migration_without_changing_the_store() {
        let root = root();
        let mut conn = raw(&root.1);
        schema::migrate(&mut conn, Some(1)).unwrap();
        let pages = count(&conn, "PRAGMA page_count");
        let _: i64 = conn
            .query_row(&format!("PRAGMA max_page_count = {pages}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        let error = schema::migrate(&mut conn, None).unwrap_err();
        assert!(!is_damage(&error), "{error:#}");
        let reached = schema::version(&conn).unwrap();
        assert!(reached < schema::latest_version());
        assert!(quick_check(&conn).unwrap());
        // With room again it carries on from there.
        let _: i64 = conn
            .query_row("PRAGMA max_page_count = 1000000", [], |row| row.get(0))
            .unwrap();
        schema::migrate(&mut conn, None).unwrap();
        assert_eq!(schema::version(&conn).unwrap(), schema::latest_version());
    }

    #[test]
    fn a_process_killed_mid_write_loses_only_what_was_not_committed() {
        let root = root();
        let paths = &root.1;
        fill(paths, 20);
        let conn = raw(paths);
        configure(&conn).unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('committed', '1')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "PRAGMA cache_size = 2; BEGIN; UPDATE message SET subject = 'half done';",
        )
        .unwrap();
        // What the disk holds at this instant is what a killed process leaves behind.
        let after = self::root();
        std::fs::copy(paths.store_db(), after.1.store_db()).unwrap();
        std::fs::copy(
            sidecar(&paths.store_db(), "-wal"),
            sidecar(&after.1.store_db(), "-wal"),
        )
        .unwrap();

        let (store, recovery) = Store::open_or_recover(&after.1).unwrap();
        assert_eq!(recovery, None);
        store
            .with_db(|conn| {
                assert!(quick_check(conn)?);
                assert_eq!(
                    count(conn, "SELECT count(*) FROM meta WHERE key = 'committed'"),
                    1
                );
                assert_eq!(
                    count(
                        conn,
                        "SELECT count(*) FROM message WHERE subject = 'half done'"
                    ),
                    0
                );
                assert_eq!(count(conn, "SELECT count(*) FROM message"), 20);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_repair_carries_over_everything_that_can_be_read() {
        let root = root();
        let paths = &root.1;
        let tables = fill(paths, 50);
        let before = raw(paths);
        let expected: Vec<_> = tables
            .iter()
            .filter(|table| *table != "sync_state")
            .map(|table| (table.clone(), contents(&before, table)))
            .collect();
        let triggers = count(
            &before,
            "SELECT count(*) FROM sqlite_master WHERE type = 'trigger'",
        );
        drop(before);
        std::fs::write(marker(paths), b"").unwrap();

        let (store, recovery) = Store::open_or_recover(paths).unwrap();
        let recovery = recovery.expect("a flagged store is repaired");
        assert_eq!(recovery.incomplete, Vec::<String>::new());
        assert!(!recovery.from_backup && recovery.damaged.exists() && !marker(paths).exists());
        store
            .with_db(|conn| {
                for (table, rows) in &expected {
                    assert_eq!(&contents(conn, table), rows, "{table}");
                }
                assert_eq!(count(conn, "SELECT count(*) FROM sqlite_master WHERE type = 'trigger'"), triggers);
                assert_eq!(count(conn, "SELECT count(*) FROM message_fts WHERE message_fts MATCH 'zebra'"), 50);
                assert_eq!(count(conn, "SELECT count(*) FROM reminder_item_fts WHERE reminder_item_fts MATCH 'milk'"), 1);
                Ok(())
            })
            .unwrap();
        drop(store);
        assert_eq!(
            Store::open_or_recover(paths).unwrap().1,
            None,
            "repaired once"
        );
    }

    #[test]
    fn a_damaged_page_costs_only_what_was_on_it() {
        let root = root();
        let paths = &root.1;
        fill(paths, 3000);
        let conn = raw(paths);
        let pages = count(&conn, "PRAGMA page_count") as u64;
        drop(conn);
        // Message bodies fill most of the file, so these land among them.
        for quarter in 1..4 {
            scribble(paths, pages * quarter / 4..pages * quarter / 4 + 1);
        }
        assert!(!Store::check_for_damage(paths).unwrap());
        assert!(marker(paths).exists());

        let (store, recovery) = Store::open_or_recover(paths).unwrap();
        let recovery = recovery.expect("repaired");
        assert!(!recovery.from_backup);
        assert!(
            recovery.incomplete.contains(&"message".to_string()),
            "{recovery:?}"
        );
        store
            .with_db(|conn| {
                assert!(quick_check(conn)?);
                let messages = count(conn, "SELECT count(*) FROM message");
                assert!((2900..3000).contains(&messages), "{messages} of 3000");
                assert_eq!(count(conn, "SELECT count(*) FROM account"), 1);
                assert_eq!(
                    count(
                        conn,
                        "SELECT count(*) FROM reminder_item WHERE title = 'Buy milk'"
                    ),
                    1
                );
                assert_eq!(
                    count(conn, "SELECT count(*) FROM pragma_foreign_key_check"),
                    0
                );
                Ok(())
            })
            .unwrap();
        drop(store);
        assert!(Store::check_for_damage(paths).unwrap());
    }

    #[test]
    fn a_file_that_is_no_database_falls_back_to_the_last_copy() {
        let root = root();
        let paths = &root.1;
        fill(paths, 5);
        let conn = raw(paths);
        conn.execute(
            "INSERT INTO pending_op (account_id, target_kind, operation, idempotency_key, created_at, updated_at)
             VALUES (1, 'message', 'send', 'k', 0, 0)",
            [],
        )
        .unwrap();
        back_up(&conn, paths, schema::latest_version()).unwrap();
        drop(conn);
        for suffix in ["-wal", "-shm"] {
            remove_if_present(&sidecar(&paths.store_db(), suffix)).unwrap();
        }
        std::fs::write(paths.store_db(), vec![7u8; 40_000]).unwrap();

        let (store, recovery) = Store::open_or_recover(paths).unwrap();
        let recovery = recovery.expect("repaired");
        assert!(recovery.from_backup);
        assert_eq!(std::fs::read(&recovery.damaged).unwrap(), vec![7u8; 40_000]);
        store
            .with_db(|conn| {
                assert_eq!(count(conn, "SELECT count(*) FROM message"), 5);
                // Sent long ago, for all anyone knows: never sent twice.
                assert_eq!(count(conn, "SELECT count(*) FROM pending_op"), 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_repair_cut_short_is_finished_at_the_next_start() {
        let root = root();
        let paths = &root.1;
        fill(paths, 3);
        let conn = raw(paths);
        let _: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
            .unwrap();
        drop(conn);
        std::fs::rename(paths.store_db(), rebuilt(paths)).unwrap();
        let store = Store::open(paths).unwrap();
        store
            .with_db(|conn| {
                assert_eq!(count(conn, "SELECT count(*) FROM message"), 3);
                Ok(())
            })
            .unwrap();
        assert!(!rebuilt(paths).exists());
    }
}
