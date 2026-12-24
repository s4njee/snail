use super::*;
use std::io::{Seek, SeekFrom, Write};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("snail-safety-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Self(root)
    }

    fn paths(&self) -> Paths {
        Paths {
            config: self.0.join("config"),
            cache: self.0.join("cache"),
            log: self.0.join("log"),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const REPAIR: OpenOptions = OpenOptions {
    repair: true,
    without_backup: false,
};

/// A store as the previous release left it, with one account in it.
fn earlier_store(paths: &Paths) -> u32 {
    paths.ensure().unwrap();
    let mut conn = Connection::open(paths.store_db()).unwrap();
    configure(&conn).unwrap();
    let version = schema::latest_version() - 1;
    schema::migrate(&mut conn, Some(version)).unwrap();
    conn.execute(
        "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'imap', 'a@example.test', 0)",
        [],
    )
    .unwrap();
    version
}

fn addresses(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT address FROM account ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn an_upgrade_leaves_a_copy_of_the_earlier_store() {
    let scratch = Scratch::new("copy");
    let paths = scratch.paths();
    let version = earlier_store(&paths);
    let store = Store::open(&paths).unwrap();
    assert_eq!(store.schema_version().unwrap(), schema::latest_version());

    let copies = stores_in(&backups_dir(&paths), "snail-v");
    assert_eq!(copies.len(), 1);
    let copy = Connection::open(&copies[0]).unwrap();
    assert_eq!(schema::version(&copy).unwrap(), version);
    assert_eq!(addresses(&copy), ["a@example.test"]);
    drop(store);

    // Opening a current store again has nothing to copy.
    Store::open(&paths).unwrap();
    assert_eq!(stores_in(&backups_dir(&paths), "snail-v").len(), 1);
}

#[test]
fn only_the_newest_two_copies_stay() {
    let scratch = Scratch::new("prune");
    let dir = scratch.0.clone();
    std::fs::create_dir_all(&dir).unwrap();
    // The version in the name must not decide the order: v9 sorts after v10 as text.
    for name in ["snail-v9-300", "snail-v10-100", "snail-v8-200", "other-1"] {
        std::fs::write(dir.join(format!("{name}.sqlite")), b"x").unwrap();
    }
    prune(&dir, "snail-v", 2);
    let left: Vec<_> = stores_in(&dir, "snail-v")
        .iter()
        .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["snail-v8-200", "snail-v9-300"]);
    assert!(dir.join("other-1.sqlite").exists());
}

#[test]
fn a_failed_upgrade_puts_the_earlier_store_back() {
    let scratch = Scratch::new("rollback");
    let paths = scratch.paths();
    paths.ensure().unwrap();
    {
        let mut conn = Connection::open(paths.store_db()).unwrap();
        configure(&conn).unwrap();
        // Several versions back, so some migrations commit before one of them fails.
        schema::migrate(&mut conn, Some(36)).unwrap();
        conn.execute(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'imap', 'a@example.test', 0)",
            [],
        )
        .unwrap();
        conn.execute_batch("CREATE TABLE feed_service (in_the_way)")
            .unwrap();
    }
    let Err(OpenError::UpgradeFailed { restored, .. }) = Store::open_with(&paths, REPAIR) else {
        panic!("the upgrade should fail")
    };
    assert!(restored);
    let conn = Connection::open(paths.store_db()).unwrap();
    assert_eq!(schema::version(&conn).unwrap(), 36);
    assert_eq!(addresses(&conn), ["a@example.test"]);
}

/// Overwrite whole pages of the file, as a failing disk would.
fn damage(db: &Path, pages: impl IntoIterator<Item = u64>) {
    let conn = Connection::open(db).unwrap();
    let size: u64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
        .unwrap() as u64;
    let _: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    drop(conn);
    let mut file = std::fs::OpenOptions::new().write(true).open(db).unwrap();
    for page in pages {
        file.seek(SeekFrom::Start((page - 1) * size)).unwrap();
        file.write_all(&vec![0xA5; size as usize]).unwrap();
    }
}

/// The leaf pages of one table, in the order their rows come.
fn leaves(db: &Path, table: &str) -> Vec<u64> {
    // The bundled SQLite has no `dbstat`, so find the pages by what is written in them.
    let bytes = std::fs::read(db).unwrap();
    let size = Connection::open(db)
        .unwrap()
        .query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
        .unwrap() as usize;
    bytes
        .chunks(size)
        .enumerate()
        .filter(|(_, page)| {
            page[0] == 0x0D
                && page
                    .windows(table.len())
                    .any(|part| part == table.as_bytes())
        })
        .map(|(index, _)| index as u64 + 1)
        .collect()
}

fn filled_store(paths: &Paths, messages: usize) {
    let store = Store::open(paths).unwrap();
    store
        .with_db(|conn| {
            conn.execute_batch(
                "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'imap', 'a@example.test', 0);
                 INSERT INTO mailbox (id, account_id, name, kind) VALUES (1, 1, 'Inbox', 'inbox');
                 INSERT INTO sync_state (account_id, kind, collection, uidvalidity, highest_modseq, cursor_json)
                     VALUES (1, 'mailbox', 'INBOX', 7, 99, '{}');
                 INSERT INTO project (id, name, created_at) VALUES (900, 'Home', 0);
                 INSERT INTO reminder_item (id, project_id, title, created_at) VALUES (1, 900, 'water the plants', 0);
                 BEGIN;",
            )?;
            let mut insert = conn.prepare(
                "INSERT INTO message (id, account_id, mailbox_id, provider, imap_uid, subject, snoozed_until)
                 VALUES (?1, 1, 1, 'imap', ?1, ?2, ?3)",
            )?;
            for id in 1..=messages {
                let subject = format!("needle{id} {}", "zq-padding ".repeat(60));
                insert.execute(params![id as i64, subject, (id == 3).then_some(4_000_000_000_i64)])?;
            }
            conn.execute_batch("COMMIT")?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_damaged_store_is_rebuilt_from_its_readable_rows() {
    let scratch = Scratch::new("rebuild");
    let paths = scratch.paths();
    filled_store(&paths, 400);
    // Two separate gaps, so rows between them only turn up by searching the middle.
    Connection::open(paths.store_db())
        .unwrap()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let pages = leaves(&paths.store_db(), "zq-padding");
    assert!(pages.len() > 40, "{}", pages.len());
    damage(
        &paths.store_db(),
        [pages[pages.len() / 4], pages[pages.len() / 2]],
    );

    assert_eq!(Store::check_if_due(&paths, 1_000).unwrap(), Some(false));
    assert_eq!(Store::check_if_due(&paths, 2_000).unwrap(), None);
    assert!(damage_marker(&paths).exists());
    let (store, repair) = Store::open_with(&paths, REPAIR).unwrap();
    let Some(StoreRepair::Rebuilt {
        rows,
        from_backup,
        damaged,
    }) = repair
    else {
        panic!("a damaged store is rebuilt")
    };
    assert!(rows > 300 && !from_backup, "{rows}");
    assert!(damaged.exists(), "the damaged file is kept");
    assert!(!damage_marker(&paths).exists());

    store
        .with_db(|conn| {
            check(conn)?;
            let (messages, resync, snoozed, task): (i64, i64, i64, String) = conn.query_row(
                "SELECT (SELECT count(*) FROM message),
                        (SELECT min(full_resync_needed) FROM sync_state),
                        (SELECT count(*) FROM message WHERE snoozed_until IS NOT NULL),
                        (SELECT title FROM reminder_item)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            assert!((370..400).contains(&messages), "{messages}");
            assert_eq!((resync, snoozed, task.as_str()), (1, 1, "water the plants"));
            // The search index holds the rows that were kept, and the triggers are back.
            let hits: i64 = conn.query_row(
                "SELECT count(*) FROM message_fts WHERE message_fts MATCH 'needle400'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(hits, 1);
            let triggers = |conn: &Connection| -> rusqlite::Result<i64> {
                conn.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger'",
                    [],
                    |row| row.get(0),
                )
            };
            let whole = Store::open_in_memory()?;
            assert_eq!(triggers(conn)?, whole.with_db(|conn| Ok(triggers(conn)?))?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn an_unreadable_store_falls_back_to_the_last_copy_without_its_queue() {
    let scratch = Scratch::new("unreadable");
    let paths = scratch.paths();
    earlier_store(&paths);
    Connection::open(paths.store_db())
        .unwrap()
        .execute(
            "INSERT INTO pending_op (account_id, target_kind, operation, idempotency_key, created_at, updated_at)
             VALUES (1, 'message', 'send', 'once', 0, 0)",
            [],
        )
        .unwrap();
    drop(Store::open(&paths).unwrap());
    std::fs::write(paths.store_db(), vec![0x5A; 64 * 1024]).unwrap();

    // A command-line tool never swaps the file.
    assert!(Store::open(&paths).is_err());
    assert_eq!(std::fs::read(paths.store_db()).unwrap()[0], 0x5A);

    let (store, repair) = Store::open_with(&paths, REPAIR).unwrap();
    assert!(matches!(
        repair,
        Some(StoreRepair::Rebuilt {
            from_backup: true,
            ..
        })
    ));
    store
        .with_db(|conn| {
            assert_eq!(addresses(conn), ["a@example.test"]);
            let queued: i64 =
                conn.query_row("SELECT count(*) FROM pending_op", [], |row| row.get(0))?;
            assert_eq!(queued, 0, "an old copy must not send mail again");
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_store_with_nothing_left_opens_empty_instead_of_not_at_all() {
    let scratch = Scratch::new("nothing");
    let paths = scratch.paths();
    paths.ensure().unwrap();
    std::fs::write(paths.store_db(), vec![0x5A; 8192]).unwrap();
    let (store, repair) = Store::open_with(&paths, REPAIR).unwrap();
    assert!(repair.is_some());
    assert_eq!(store.schema_version().unwrap(), schema::latest_version());
}

#[test]
fn a_full_disk_loses_only_the_change_that_did_not_fit() {
    let scratch = Scratch::new("full");
    let paths = scratch.paths();
    filled_store(&paths, 20);
    let store = Store::open(&paths).unwrap();
    store
        .with_db(|conn| {
            let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            conn.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))?;
            Ok(())
        })
        .unwrap();
    let error = store
        .transaction(|tx| {
            tx.execute("DELETE FROM message WHERE id = 1", [])?;
            tx.execute(
                "INSERT INTO account (kind, address, display_name, created_at) VALUES ('imap', 'b@example.test', ?1, 0)",
                ["x".repeat(4 << 20)],
            )?;
            Ok(())
        })
        .unwrap_err();
    assert!(!is_damage(&error), "a full disk is not damage: {error:#}");
    drop(store);
    let (store, repair) = Store::open_with(&paths, REPAIR).unwrap();
    assert!(repair.is_none());
    store
        .with_db(|conn| {
            check(conn)?;
            let kept: i64 = conn.query_row("SELECT count(*) FROM message", [], |row| row.get(0))?;
            assert_eq!(kept, 20);
            Ok(())
        })
        .unwrap();
}

const VICTIM: &str = "SNAIL_TEST_KILL_STORE";

/// The process the next test kills. Does nothing in an ordinary run.
#[test]
fn killed_while_writing_child() {
    let Some(root) = std::env::var_os(VICTIM) else {
        return;
    };
    // The parent owns the folder, so this must not delete it.
    let scratch = std::mem::ManuallyDrop::new(Scratch(root.into()));
    let store = Store::open(&scratch.paths()).unwrap();
    println!("ready");
    for round in 0_i64.. {
        // What a sync page does: rows and the cursor that covers them, in one transaction.
        store
            .transaction(|tx| {
                for offset in 0..50 {
                    let id = round * 50 + offset + 1;
                    tx.execute(
                        "INSERT INTO message (id, account_id, mailbox_id, provider, imap_uid, subject)
                         VALUES (?1, 1, 1, 'imap', ?1, 'page')",
                        [id],
                    )?;
                }
                tx.execute(
                    "UPDATE sync_state SET highest_modseq = ?1",
                    [(round + 1) * 50],
                )?;
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_kill_during_sync_never_leaves_the_cursor_ahead_of_the_mail() {
    use std::io::BufRead as _;
    let scratch = Scratch::new("kill");
    let paths = scratch.paths();
    filled_store(&paths, 0);
    for delay in [40, 90, 150] {
        Connection::open(paths.store_db())
            .unwrap()
            .execute_batch("DELETE FROM message; UPDATE sync_state SET highest_modseq = 0;")
            .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::safety::tests::killed_while_writing_child",
                "--nocapture",
            ])
            .env(VICTIM, &scratch.0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().contains("ready")));
        std::thread::sleep(std::time::Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();

        let store = Store::open(&paths).unwrap();
        store
            .with_db(|conn| {
                check(conn)?;
                let (messages, cursor): (i64, i64) = conn.query_row(
                    "SELECT (SELECT count(*) FROM message), (SELECT highest_modseq FROM sync_state)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert!(messages > 0);
                assert_eq!(messages, cursor);
                Ok(())
            })
            .unwrap();
    }
}
