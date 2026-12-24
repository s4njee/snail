//! iCloud-shaped IMAP sync against a real server (plan.md E4.10–E4.24).
//!
//! The server is Dovecot in Docker, configured with iCloud's folder names and special-use flags
//! (`scripts/imap-test`). Each test logs in as a fresh user, so tests never see each other's mail.
//! SMTP goes to an in-process sink that records envelopes and can be told to refuse.
//!
//! ```sh
//! scripts/imap-test/run.sh
//! cargo test -p snail-services --test imap_dovecot -- --ignored --test-threads 4
//! scripts/imap-test/run.sh stop
//! ```
//!
//! `SNAIL_IMAP_TEST_ADDR` overrides the server address (default `127.0.0.1:14143`).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::TryStreamExt;

use snail_core::archive::pack::PackCodec;
use snail_core::paths::Paths;
use snail_core::providers::{MailProvider, TerminalSendError};
use snail_core::store::{NewOp, Store};
use snail_core::triage::TriageAction;
use snail_services::icloud_mail::ICloudMail;
use snail_services::imap::session::{Connection, ConnectionBudget, ImapConfig, Security};
use snail_services::imap::{IdleEvent, ImapErrorKind};
use snail_services::smtp::{Limits, SmtpConfig, SmtpSecurity};
use snail_services::sync::SyncOptions;

const IGNORE: &str = "needs the Dovecot test server: scripts/imap-test/run.sh";

// --- Fixtures --------------------------------------------------------------------------------

fn server() -> (String, u16) {
    let addr =
        std::env::var("SNAIL_IMAP_TEST_ADDR").unwrap_or_else(|_| "127.0.0.1:14143".to_string());
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    (host.to_string(), port.parse().expect("port"))
}

fn unique_user(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{tag}-{nanos}")
}

fn imap_config(user: &str) -> ImapConfig {
    let (host, port) = server();
    ImapConfig {
        host,
        port,
        security: Security::Plain,
        username: user.to_string(),
        password: "test".into(),
        oauth: None,
        trust: Default::default(),
        timeout: Duration::from_secs(20),
        // iCloud has no MOVE; exercise COPY + STORE + UID EXPUNGE unless a test opts back in.
        disable_move: true,
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A direct connection standing in for "another client" (the phone, the web).
struct Other {
    runtime: tokio::runtime::Runtime,
    conn: Connection,
}

impl Other {
    fn new(user: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let conn = runtime
            .block_on(Connection::open(
                &imap_config(user),
                &ConnectionBudget::new(10),
            ))
            .expect("connect to the test server; is scripts/imap-test/run.sh running?");
        Self { runtime, conn }
    }

    fn append(&mut self, folder: &str, raw: &[u8], flags: &str, internal_date: Option<&str>) {
        self.runtime
            .block_on(
                self.conn
                    .session
                    .append(folder, Some(flags), internal_date, raw),
            )
            .unwrap();
    }

    fn uids(&mut self, folder: &str) -> Vec<u32> {
        self.runtime.block_on(async {
            self.conn.session.select(folder).await.unwrap();
            let mut uids: Vec<u32> = self
                .conn
                .session
                .uid_search("ALL")
                .await
                .unwrap()
                .into_iter()
                .collect();
            uids.sort_unstable();
            uids
        })
    }

    fn uidvalidity(&mut self, folder: &str) -> u32 {
        self.runtime.block_on(async {
            self.conn
                .session
                .select(folder)
                .await
                .unwrap()
                .uid_validity
                .unwrap()
        })
    }

    fn seen(&mut self, folder: &str, uid: u32) -> bool {
        self.runtime.block_on(async {
            self.conn.session.select(folder).await.unwrap();
            let fetched: Vec<_> = self
                .conn
                .session
                .uid_fetch(uid.to_string(), "(UID FLAGS)")
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            fetched.iter().any(|fetch| {
                fetch
                    .flags()
                    .any(|flag| flag == async_imap::types::Flag::Seen)
            })
        })
    }

    fn command(&mut self, folder: Option<&str>, command: &str) {
        self.runtime.block_on(async {
            if let Some(folder) = folder {
                self.conn.session.select(folder).await.unwrap();
            }
            self.conn
                .session
                .run_command_and_check_ok(command)
                .await
                .unwrap();
        });
    }
}

fn message(subject: &str, message_id: &str) -> Vec<u8> {
    message_with_date(subject, message_id, "Thu, 03 Dec 2026 09:00:00 +0000")
}

fn message_with_date(subject: &str, message_id: &str, date: &str) -> Vec<u8> {
    format!(
        "From: Maya <maya@example.com>\r\nTo: me@icloud.com\r\nSubject: {subject}\r\n\
         Message-ID: <{message_id}>\r\nDate: {date}\r\n\r\n\
         Body of {subject}.\r\n"
    )
    .into_bytes()
}

fn reply(subject: &str, message_id: &str, parent: &str) -> Vec<u8> {
    format!(
        "From: Me <me@icloud.com>\r\nTo: maya@example.com\r\nSubject: Re: {subject}\r\n\
         Message-ID: <{message_id}>\r\nIn-Reply-To: <{parent}>\r\nReferences: <{parent}>\r\n\
         Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\r\nReply.\r\n"
    )
    .into_bytes()
}

/// An IMAP internal date `days` before now, for messages outside the backfill window.
fn days_ago(days: i64) -> String {
    let date = chrono::DateTime::from_timestamp(now() - days * 86_400, 0).unwrap();
    date.format("\"%d-%b-%Y %H:%M:%S +0000\"").to_string()
}

struct Account {
    store: Arc<Store>,
    mail: ICloudMail,
    id: i64,
}

fn account(user: &str, smtp: Option<&Sink>) -> Account {
    account_with_store(user, Arc::new(Store::open_in_memory().unwrap()), smtp)
}

fn account_with_store(user: &str, store: Arc<Store>, smtp: Option<&Sink>) -> Account {
    let id = match store
        .account_by_address("icloud", &format!("{user}@icloud.com"))
        .unwrap()
    {
        Some(row) => row.id,
        None => store
            .insert_account("icloud", &format!("{user}@icloud.com"), None, 0)
            .unwrap(),
    };
    let smtp = SmtpConfig {
        host: "127.0.0.1".into(),
        port: smtp.map(|sink| sink.port).unwrap_or(1),
        security: SmtpSecurity::Plain,
        username: format!("{user}@icloud.com"),
        password: "test".into(),
        oauth: None,
        trust: Default::default(),
        timeout: Duration::from_secs(10),
    };
    let mail = ICloudMail::with_configs(
        store.clone(),
        id,
        &format!("{user}@icloud.com"),
        imap_config(user),
        smtp,
    )
    .unwrap();
    Account { store, mail, id }
}

/// Options for a pass that pushes everything immediately (no undo window).
fn eager() -> SyncOptions {
    SyncOptions {
        settle_secs: 0,
        ..SyncOptions::default()
    }
}

fn sync(account: &Account) -> snail_services::sync::SyncReport {
    account
        .mail
        .sync(&eager(), &mut |_, _| {})
        .unwrap_or_else(|error| panic!("sync failed: {error}"))
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn inbox_hygiene_reads_muted_replies_and_hides_blocked_mail_without_changing_the_server() {
    use snail_core::store::{SearchQuery, SmartMailbox};
    let user = unique_user("inbox-hygiene");
    let account = account(&user, None);
    let mut other = Other::new(&user);
    other.append(
        "INBOX",
        &message("Original", "hygiene-parent@example.com"),
        "(\\Seen)",
        None,
    );
    sync(&account);
    let inbox = mailbox(&account, "inbox");
    let original = message_by_subject(&account, "Original");
    account.store.set_thread_muted(original, true).unwrap();
    account
        .store
        .set_blocked_sender(account.id, "blocked@example.com", true)
        .unwrap();
    other.append(
        "INBOX",
        &reply(
            "Original",
            "hygiene-reply@example.com",
            "hygiene-parent@example.com",
        ),
        "()",
        None,
    );
    let blocked = String::from_utf8(message("Blocked", "hygiene-blocked@example.com"))
        .unwrap()
        .replace("maya@example.com", "BLOCKED@example.com");
    other.append("INBOX", blocked.as_bytes(), "()", None);
    sync(&account);
    let matched = account
        .store
        .search(
            &SearchQuery {
                smart: Some(SmartMailbox::Blocked),
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(
        account.store.message_mailbox(matched[0].id).unwrap(),
        Some(inbox)
    );
    let reply = message_by_subject(&account, "Re: Original");
    assert!(!account.store.message(reply).unwrap().unwrap().unread);
    assert!(
        account
            .store
            .new_unread_inbox(original, 0, 10)
            .unwrap()
            .is_empty()
    );
    let uids = other.uids("INBOX");
    assert_eq!(uids.len(), 3);
    assert!(!other.seen("INBOX", uids[1]));
    let at = now();
    account.store.snooze_message(original, at + 60, at).unwrap();
    assert!(
        !account
            .store
            .page(inbox, 10, 0)
            .unwrap()
            .iter()
            .any(|row| row.id == original)
    );
    sync(&account);
    assert!(!account.store.message(reply).unwrap().unwrap().unread);
    assert_eq!(account.store.wake_mail_snoozes(at + 60).unwrap(), 1);
    assert_eq!(account.store.page(inbox, 10, 0).unwrap()[0].id, original);
    assert!(account.store.message(original).unwrap().unwrap().unread);
    assert_eq!(other.uids("INBOX"), uids);
    assert!(other.seen("INBOX", uids[0]));
    assert!(account.store.pending_ops(10).unwrap().is_empty());
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn drafts_go_both_directions_over_imap_and_preserve_independent_edits() {
    let user = unique_user("drafts");
    let account = account(&user, None);
    let mut phone = Other::new(&user);
    let raw = |subject: &str, id: &str| {
        format!(
            "From: author@example.net\r\nTo: reader@example.net\r\nMessage-ID: <{id}@example.net>\r\nSubject: {subject}\r\n\r\nThe body is {subject}.\r\n"
        )
    };
    phone.append(
        "Drafts",
        raw("Phone", "phone").as_bytes(),
        "(\\Draft)",
        None,
    );
    sync(&account);
    let mailbox = mailbox(&account, "drafts");
    let page = account.store.page(mailbox, 20, 0).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].subject.as_deref(), Some("Phone"));
    let original = phone.uids("Drafts")[0];

    let (local, hash) = account
        .store
        .save_editable_draft(
            account.id,
            None,
            raw("Snail", "snail").as_bytes(),
            false,
            now(),
        )
        .unwrap();
    sync(&account);
    let uids = phone.uids("Drafts");
    assert_eq!(uids.len(), 2);
    let uploaded = *uids.iter().find(|uid| **uid != original).unwrap();
    let (same, _) = account
        .store
        .save_editable_draft(
            account.id,
            Some((local, &hash)),
            raw("Snail revised", "snail").as_bytes(),
            false,
            now(),
        )
        .unwrap();
    assert_eq!(same, local);
    sync(&account);
    let uids = phone.uids("Drafts");
    assert_eq!(uids.len(), 2, "revision replaces the old UID");
    assert!(!uids.contains(&uploaded));

    phone.append(
        "Drafts",
        raw("Phone revised", "phone").as_bytes(),
        "(\\Draft)",
        None,
    );
    phone.command(
        Some("Drafts"),
        &format!("UID STORE {original} +FLAGS.SILENT (\\Deleted)"),
    );
    phone.command(Some("Drafts"), &format!("UID EXPUNGE {original}"));
    sync(&account);
    let subjects: HashSet<_> = account
        .store
        .page(mailbox, 20, 0)
        .unwrap()
        .into_iter()
        .filter_map(|row| row.subject)
        .collect();
    assert_eq!(
        subjects,
        HashSet::from(["Phone revised".to_owned(), "Snail revised".to_owned()])
    );
    assert!(account.store.discard_editable_draft(local).unwrap());
    sync(&account);
    assert_eq!(
        phone.uids("Drafts").len(),
        1,
        "discard propagates to the phone"
    );
}

fn mailbox(account: &Account, kind: &str) -> i64 {
    account
        .store
        .mailbox_by_kind(account.id, kind)
        .unwrap()
        .unwrap_or_else(|| panic!("no {kind} mailbox"))
        .0
}

fn subjects(account: &Account, mailbox_id: i64) -> Vec<String> {
    let mut subjects: Vec<String> = account
        .store
        .page(mailbox_id, 500, 0)
        .unwrap()
        .into_iter()
        .filter_map(|row| row.subject)
        .collect();
    subjects.sort();
    subjects
}

fn message_by_subject(account: &Account, subject: &str) -> i64 {
    account
        .store
        .with_db(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM message WHERE account_id = ?1 AND subject = ?2",
                rusqlite::params![account.id, subject],
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

// --- SMTP sink --------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Received {
    from: String,
    rcpt: Vec<String>,
    data: String,
}

struct Sink {
    port: u16,
    received: Arc<Mutex<Vec<Received>>>,
    attempts: Arc<AtomicUsize>,
}

/// A minimal SMTP server: EHLO, AUTH PLAIN, MAIL, RCPT, DATA, QUIT. `refuse_data` makes DATA
/// fail with that reply, the way a provider refuses an over-quota message.
fn sink(refuse_data: Option<&'static str>) -> Sink {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    {
        let received = received.clone();
        let attempts = attempts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                attempts.fetch_add(1, Ordering::SeqCst);
                let _ = serve_smtp(stream, refuse_data, &received);
            }
        });
    }
    Sink {
        port,
        received,
        attempts,
    }
}

fn serve_smtp(
    stream: TcpStream,
    refuse_data: Option<&str>,
    received: &Mutex<Vec<Received>>,
) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut current = Received::default();
    writer.write_all(b"220 sink ESMTP\r\n")?;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("EHLO") || upper.starts_with("HELO") {
            writer.write_all(b"250-sink\r\n250-AUTH PLAIN\r\n250 8BITMIME\r\n")?;
        } else if upper.starts_with("AUTH") {
            writer.write_all(b"235 2.7.0 Authenticated\r\n")?;
        } else if upper.starts_with("MAIL FROM:") {
            current = Received {
                from: address(&line),
                ..Default::default()
            };
            writer.write_all(b"250 OK\r\n")?;
        } else if upper.starts_with("RCPT TO:") {
            current.rcpt.push(address(&line));
            writer.write_all(b"250 OK\r\n")?;
        } else if upper.starts_with("DATA") {
            writer.write_all(b"354 go ahead\r\n")?;
            let mut data = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line)?;
                if line == ".\r\n" || line == ".\n" {
                    break;
                }
                data.push_str(&line);
            }
            match refuse_data {
                Some(reply) => writer.write_all(format!("{reply}\r\n").as_bytes())?,
                None => {
                    current.data = data;
                    received.lock().unwrap().push(current.clone());
                    writer.write_all(b"250 2.0.0 queued\r\n")?;
                }
            }
        } else if upper.starts_with("QUIT") {
            writer.write_all(b"221 bye\r\n")?;
            return Ok(());
        } else {
            writer.write_all(b"250 OK\r\n")?;
        }
    }
}

fn address(line: &str) -> String {
    line.split(['<', '>']).nth(1).unwrap_or("").to_string()
}

// --- Sync -------------------------------------------------------------------------------------

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn first_sync_pulls_the_window_into_icloud_named_folders() {
    let _ = IGNORE;
    let user = unique_user("first");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Today", "today@x"), "()", None);
    other.append(
        "INBOX",
        &message("Read already", "read@x"),
        "(\\Seen \\Flagged)",
        None,
    );
    other.append(
        "INBOX",
        &message("Two months old", "old@x"),
        "()",
        Some(&days_ago(60)),
    );
    other.append("Archive", &message("Filed", "filed@x"), "(\\Seen)", None);
    other.append(
        "Sent Messages",
        &message("Sent one", "sent@x"),
        "(\\Seen)",
        None,
    );

    let account = account(&user, None);
    let report = sync(&account);
    assert!(report.backfilled);
    assert_eq!(report.inserted, 4, "{report:?}");

    let inbox = mailbox(&account, "inbox");
    assert_eq!(subjects(&account, inbox), ["Read already", "Today"]);
    assert_eq!(subjects(&account, mailbox(&account, "archive")), ["Filed"]);
    // Special-use and name mapping both landed (E4.18).
    let (sent, sent_name) = account
        .store
        .mailbox_by_kind(account.id, "sent")
        .unwrap()
        .unwrap();
    assert_eq!(sent_name, "Sent Messages");
    assert_eq!(subjects(&account, sent), ["Sent one"]);
    assert_eq!(
        account
            .store
            .mailbox_by_kind(account.id, "trash")
            .unwrap()
            .unwrap()
            .1,
        "Deleted Messages"
    );

    let read = account
        .store
        .message(message_by_subject(&account, "Read already"))
        .unwrap()
        .unwrap();
    assert!(!read.unread);
    let today = account
        .store
        .message(message_by_subject(&account, "Today"))
        .unwrap()
        .unwrap();
    assert!(today.unread);

    // A second pass with nothing new changes nothing.
    let again = sync(&account);
    assert_eq!((again.inserted, again.deleted, again.relabelled), (0, 0, 0));
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn incremental_sync_picks_up_new_mail_flag_changes_and_deletions() {
    let user = unique_user("incremental");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Stays", "stays@x"), "()", None);
    other.append("INBOX", &message("Gets read", "read@x"), "()", None);
    other.append("INBOX", &message("Gets deleted", "gone@x"), "()", None);
    let account = account(&user, None);
    sync(&account);

    let uids = other.uids("INBOX");
    other.command(
        Some("INBOX"),
        &format!("UID STORE {} +FLAGS.SILENT (\\Seen)", uids[1]),
    );
    other.command(
        Some("INBOX"),
        &format!("UID STORE {} +FLAGS.SILENT (\\Deleted)", uids[2]),
    );
    other.command(Some("INBOX"), "EXPUNGE");
    other.append("INBOX", &message("Arrived", "new@x"), "()", None);

    let report = sync(&account);
    assert_eq!(
        (report.inserted, report.deleted, report.relabelled),
        (1, 1, 1),
        "{report:?}"
    );
    assert!(!report.backfilled);
    assert_eq!(
        subjects(&account, mailbox(&account, "inbox")),
        ["Arrived", "Gets read", "Stays"]
    );
    let read = account
        .store
        .message(message_by_subject(&account, "Gets read"))
        .unwrap()
        .unwrap();
    assert!(!read.unread);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_new_uidvalidity_discards_cached_uids_and_refetches() {
    let user = unique_user("uidvalidity");
    let mut other = Other::new(&user);
    other.append("Junk", &message("Old epoch", "old-epoch@x"), "()", None);
    let account = account(&user, None);
    sync(&account);
    let junk = account
        .store
        .mailbox_id(account.id, "Junk")
        .unwrap()
        .unwrap();
    assert_eq!(subjects(&account, junk), ["Old epoch"]);
    let before = other.uidvalidity("Junk");

    // Recreating a folder is how a server ends up with a new UIDVALIDITY for the same name.
    other.command(None, "SELECT INBOX");
    other.command(None, "DELETE Junk");
    other.command(None, "CREATE Junk");
    other.append("Junk", &message("New epoch", "new-epoch@x"), "()", None);
    assert_ne!(other.uidvalidity("Junk"), before);

    let report = sync(&account);
    assert_eq!(subjects(&account, junk), ["New epoch"], "{report:?}");
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_reply_threads_with_its_parent() {
    let user = unique_user("thread");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Plans", "plans@x"), "()", None);
    other.append(
        "Sent Messages",
        &reply("Plans", "re-plans@x", "plans@x"),
        "(\\Seen)",
        None,
    );
    // A conversation begun here: its first message is in Sent, which syncs after the Inbox.
    other.append("INBOX", &reply("Lunch", "yes@x", "lunch@x"), "()", None);
    other.append(
        "Sent Messages",
        &message("Lunch", "lunch@x"),
        "(\\Seen)",
        None,
    );
    let account = account(&user, None);
    sync(&account);
    let thread = |subject: &str| {
        let id = message_by_subject(&account, subject);
        account.store.thread_id_of(id).unwrap()
    };
    assert!(thread("Lunch").is_some());
    assert_eq!(thread("Lunch"), thread("Re: Lunch"));
    let parent = account
        .store
        .thread_id_of(message_by_subject(&account, "Plans"))
        .unwrap();
    let child = account
        .store
        .thread_id_of(message_by_subject(&account, "Re: Plans"))
        .unwrap();
    assert!(parent.is_some());
    assert_eq!(parent, child);
}

// --- Triage (E4.19) ---------------------------------------------------------------------------

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn archive_without_move_is_copy_store_expunge_and_does_not_duplicate() {
    let user = unique_user("archive");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("File me", "file@x"), "()", None);
    other.append("INBOX", &message("Leave me", "leave@x"), "()", None);
    let account = account(&user, None);
    sync(&account);
    let id = message_by_subject(&account, "File me");
    account
        .store
        .apply_triage(id, &TriageAction::Archive, "archive-1", now())
        .unwrap();

    let report = sync(&account);
    assert_eq!(report.pushed, 1, "{report:?}");
    assert_eq!(other.uids("INBOX").len(), 1, "expunged from the source");
    assert_eq!(other.uids("Archive").len(), 1, "copied to the destination");
    let location = account.store.imap_location(id).unwrap().unwrap();
    assert_eq!(location.server_folder, "Archive");
    assert_eq!(
        location.uid,
        other.uids("Archive")[0],
        "COPYUID re-pointed the row"
    );

    // The destination's next sync recognises the row instead of importing it again.
    let again = sync(&account);
    assert_eq!(again.inserted, 0, "{again:?}");
    assert_eq!(
        subjects(&account, mailbox(&account, "archive")),
        ["File me"]
    );
    assert_eq!(subjects(&account, mailbox(&account, "inbox")), ["Leave me"]);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn trash_uses_move_where_the_server_has_it() {
    let user = unique_user("trash");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Bin me", "bin@x"), "()", None);
    let store = Arc::new(Store::open_in_memory().unwrap());
    let account = account_with_store(&user, store, None);
    // Same account, MOVE allowed this time.
    let mut config = imap_config(&user);
    config.disable_move = false;
    let mail = ICloudMail::with_configs(
        account.store.clone(),
        account.id,
        &format!("{user}@icloud.com"),
        config,
        SmtpConfig {
            host: "127.0.0.1".into(),
            port: 1,
            security: SmtpSecurity::Plain,
            username: String::new(),
            password: String::new(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(1),
        },
    )
    .unwrap();
    let account = Account { mail, ..account };
    sync(&account);
    let id = message_by_subject(&account, "Bin me");
    account
        .store
        .apply_triage(id, &TriageAction::Trash, "trash-1", now())
        .unwrap();
    sync(&account);
    assert!(other.uids("INBOX").is_empty());
    assert_eq!(other.uids("Deleted Messages").len(), 1);
    assert_eq!(
        account
            .store
            .imap_location(id)
            .unwrap()
            .unwrap()
            .server_folder,
        "Deleted Messages"
    );
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn read_then_archive_inside_the_undo_window_lands_both() {
    let user = unique_user("race");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Quick", "quick@x"), "()", None);
    let account = account(&user, None);
    sync(&account);
    let id = message_by_subject(&account, "Quick");
    account
        .store
        .apply_triage(id, &TriageAction::MarkRead(true), "read-1", now())
        .unwrap();
    account
        .store
        .apply_triage(id, &TriageAction::Archive, "archive-1", now())
        .unwrap();
    let report = sync(&account);
    assert_eq!((report.pushed, report.rejected), (2, 0), "{report:?}");
    let archived = other.uids("Archive");
    assert_eq!(archived.len(), 1);
    assert!(other.seen("Archive", archived[0]));
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn undoing_an_archive_that_already_reached_the_server_moves_it_back() {
    let user = unique_user("undo");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Oops", "oops@x"), "()", None);
    let account = account(&user, None);
    sync(&account);
    let id = message_by_subject(&account, "Oops");
    let op = account
        .store
        .apply_triage(id, &TriageAction::Archive, "archive-1", now())
        .unwrap();
    sync(&account);
    assert_eq!(other.uids("Archive").len(), 1);

    assert!(
        account.store.undo_triage(op, now()).unwrap(),
        "an inverse is queued"
    );
    sync(&account);
    assert_eq!(other.uids("INBOX").len(), 1);
    assert!(other.uids("Archive").is_empty());
    assert_eq!(subjects(&account, mailbox(&account, "inbox")), ["Oops"]);
}

// --- What must never be hit (backlogv2 S3.5) --------------------------------------------------

/// Make a folder again under the same name, as a server or another client can, holding one
/// message whose UID is one that Snail knows from the old folder.
fn replace_folder(other: &mut Other, folder: &str, raw: &[u8]) {
    let before = (other.uidvalidity(folder), other.uids(folder)[0]);
    other.command(None, "SELECT INBOX");
    other.command(None, &format!("DELETE \"{folder}\""));
    other.command(None, &format!("CREATE \"{folder}\""));
    other.append(folder, raw, "()", None);
    assert_ne!(other.uidvalidity(folder), before.0);
    assert_eq!(
        other.uids(folder)[0],
        before.1,
        "the old UID names new mail"
    );
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_change_queued_for_a_replaced_folder_does_not_touch_the_new_mail() {
    for (index, action) in [
        TriageAction::Trash,
        TriageAction::Archive,
        TriageAction::MarkRead(true),
    ]
    .into_iter()
    .enumerate()
    {
        let user = unique_user(&format!("stale{index}"));
        let mut other = Other::new(&user);
        other.append("Junk", &message("Old", "old@x"), "()", None);
        let account = account(&user, None);
        sync(&account);
        let id = message_by_subject(&account, "Old");
        account
            .store
            .apply_triage(id, &action, "stale", now())
            .unwrap();
        replace_folder(&mut other, "Junk", &message("New", "new@x"));

        let report = sync(&account);
        assert_eq!((report.pushed, report.rejected), (0, 1), "{action:?}");
        let uids = other.uids("Junk");
        assert_eq!(uids.len(), 1, "{action:?}");
        assert!(!other.seen("Junk", uids[0]), "{action:?}");
        assert!(other.uids("Deleted Messages").is_empty());
        assert!(other.uids("Archive").is_empty());
        let _ = sync(&account);
        assert!(message_by_subject(&account, "New") > 0);
    }
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn moving_a_message_leaves_mail_another_client_marked_deleted() {
    let user = unique_user("expunge");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Move me", "move@x"), "()", None);
    other.append("INBOX", &message("Marked", "marked@x"), "(\\Deleted)", None);
    let marked = other.uids("INBOX")[1];
    let account = account(&user, None);
    sync(&account);
    let id = message_by_subject(&account, "Move me");
    account
        .store
        .apply_triage(id, &TriageAction::Trash, "trash-1", now())
        .unwrap();
    assert_eq!(sync(&account).pushed, 1);
    assert_eq!(other.uids("INBOX"), [marked]);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn discarding_a_draft_from_a_replaced_folder_leaves_the_new_drafts() {
    let user = unique_user("stale-draft");
    let mut other = Other::new(&user);
    let account = account(&user, None);
    let raw = message("Mine", "mine@example.net");
    let (local, _) = account
        .store
        .save_editable_draft(account.id, None, &raw, false, now())
        .unwrap();
    sync(&account);
    assert_eq!(other.uids("Drafts").len(), 1);
    // Snail is restarted in between. Its connection still has Drafts open, and Dovecot now and
    // then corrupts its index when a folder is replaced under someone who has it open.
    let store = account.store.clone();
    drop(account);
    let account = account_with_store(&user, store, None);
    replace_folder(
        &mut other,
        "Drafts",
        &message("Theirs", "theirs@example.net"),
    );
    assert!(account.store.discard_editable_draft(local).unwrap());
    sync(&account);
    assert_eq!(other.uids("Drafts").len(), 1);
    assert_eq!(subjects(&account, mailbox(&account, "drafts")), ["Theirs"]);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_folder_replaced_on_the_server_is_not_deleted() {
    use snail_services::mailboxes::Edit;
    let user = unique_user("stale-folder");
    let mut other = Other::new(&user);
    other.command(None, "CREATE Projects");
    other.append("Projects", &message("Old", "old@x"), "()", None);
    let account = account(&user, None);
    sync(&account);
    let folder = account
        .store
        .mailboxes()
        .unwrap()
        .into_iter()
        .find(|row| row.name == "Projects")
        .unwrap();
    replace_folder(&mut other, "Projects", &message("New", "new@x"));
    let delete = || {
        account.mail.change_mailbox(Edit::Delete {
            folder: folder.clone(),
        })
    };
    assert!(delete().is_err());
    assert_eq!(other.uids("Projects").len(), 1);
    // Once the new folder has been seen, deleting it is what the person asked for.
    other.command(None, "SELECT INBOX");
    sync(&account);
    delete().unwrap();
    assert!(
        account
            .store
            .mailbox_id(account.id, "Projects")
            .unwrap()
            .is_none()
    );
}

// --- Send (E4.17, E4.20) ----------------------------------------------------------------------

fn outgoing(user: &str, message_id: &str) -> Vec<u8> {
    format!(
        "From: Me <{user}@icloud.com>\r\nTo: Maya <maya@example.com>\r\n\
         Bcc: hidden@example.com\r\nSubject: Outgoing\r\nMessage-ID: <{message_id}>\r\n\
         Date: Thu, 03 Dec 2026 11:00:00 +0000\r\n\r\nHello.\r\n"
    )
    .into_bytes()
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn send_delivers_bcc_only_in_the_envelope_and_files_one_sent_copy() {
    let user = unique_user("send");
    let smtp = sink(None);
    let account = account(&user, Some(&smtp));
    sync(&account);
    account
        .mail
        .send(&outgoing(&user, "out-1@snail"))
        .expect("send");

    let received = smtp.received.lock().unwrap().clone();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].from, format!("{user}@icloud.com"));
    assert_eq!(received[0].rcpt, ["maya@example.com", "hidden@example.com"]);
    assert!(!received[0].data.contains("hidden@example.com"));

    let mut other = Other::new(&user);
    assert_eq!(other.uids("Sent Messages").len(), 1, "Snail filed the copy");
}

/// The answer to a send was lost, and the message turns up in Sent.
#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_message_that_may_have_gone_counts_as_sent_once_it_is_in_sent() {
    let user = unique_user("maybe");
    let account = account(&user, None);
    sync(&account);
    let raw = outgoing(&user, "maybe-1@snail");
    let hash = account.store.cache().put(&raw).unwrap();
    account
        .store
        .enqueue_delivery(account.id, &hash, None, None, "Outgoing", now())
        .unwrap();
    let op = account.store.due_sends(None, 1, now()).unwrap()[0].id;
    account
        .store
        .set_op_state(op, "uncertain", Some("lost"), now())
        .unwrap();
    assert!(!account.mail.find_sent(&raw).unwrap());
    sync(&account);
    assert_eq!(account.store.stuck_sends().unwrap().len(), 1);

    let mut other = Other::new(&user);
    other.append("Sent Messages", &raw, "(\\Seen)", None);
    sync(&account);
    assert!(account.store.stuck_sends().unwrap().is_empty());
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_copy_the_server_already_filed_is_not_filed_again() {
    let user = unique_user("sentcopy");
    let smtp = sink(None);
    let account = account(&user, Some(&smtp));
    sync(&account);
    let raw = outgoing(&user, "out-2@snail");
    // What iCloud may do itself after accepting a submission.
    let mut other = Other::new(&user);
    other.append("Sent Messages", &raw, "(\\Seen)", None);
    account.mail.send(&raw).expect("send");
    assert_eq!(other.uids("Sent Messages").len(), 1);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_quota_rejection_is_dead_lettered_after_one_attempt() {
    let user = unique_user("quota");
    let smtp = sink(Some("550 5.7.1 Daily message quota exceeded"));
    let account = account(&user, Some(&smtp));
    sync(&account);
    let raw = outgoing(&user, "out-3@snail");
    let hash = account.store.cache().put(&raw).unwrap();
    account
        .store
        .enqueue_op(&NewOp {
            account_id: account.id,
            target_kind: "message".into(),
            target_id: None,
            operation: "send".into(),
            payload_json: Some(format!("{{\"raw_hash\":\"{hash}\"}}")),
            idempotency_key: "send-1".into(),
            now: now(),
        })
        .unwrap();
    let report = sync(&account);
    assert_eq!(report.send_failed, 1, "{report:?}");
    // And it stays dead: the next pass must not try again.
    sync(&account);
    assert_eq!(smtp.attempts.load(Ordering::SeqCst), 1);
    let error = account
        .store
        .latest_dead_op_error(account.id)
        .unwrap()
        .unwrap();
    assert!(error.contains("sending limit"), "{error}");
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn limits_refuse_before_anything_reaches_the_server() {
    let user = unique_user("limits");
    let smtp = sink(None);
    let account = account(&user, Some(&smtp));
    let mail = account.mail.with_limits(Limits {
        max_message_bytes: 100,
        max_recipients_per_message: 500,
        max_messages_per_day: 1000,
        max_recipients_per_day: 1000,
    });
    let error = mail.send(&outgoing(&user, "out-4@snail")).unwrap_err();
    assert!(
        error.downcast_ref::<TerminalSendError>().is_some(),
        "{error:#}"
    );
    assert_eq!(smtp.attempts.load(Ordering::SeqCst), 0);
}

// --- Push, connections (E4.15, E4.16, E4.21) --------------------------------------------------

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn idle_signals_new_mail_in_the_inbox() {
    let user = unique_user("idle");
    let account = account(&user, None);
    sync(&account);
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let watcher = account.mail.watch_inbox(Arc::new(move |event| {
        let _ = tx.lock().unwrap().send(event);
    }));
    // The watcher reports once on connecting, for anything that arrived while it was away.
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        IdleEvent::Changed
    );
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Pushed", "pushed@x"), "()", None);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        IdleEvent::Changed
    );
    assert!(watcher.is_running());
    let started = Instant::now();
    watcher.stop();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stopping is prompt"
    );
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn the_sync_connection_is_reused_and_counted_against_the_ceiling() {
    let user = unique_user("pool");
    let account = account(&user, None);
    sync(&account);
    assert_eq!(account.mail.budget().open(), 1, "kept open between passes");
    sync(&account);
    assert_eq!(account.mail.budget().open(), 1, "and reused, not reopened");
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_refused_connection_is_its_own_error() {
    let mut config = imap_config("nobody");
    // Nothing listens here.
    config.port = 1;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let error = runtime
        .block_on(Connection::open(&config, &ConnectionBudget::new(1)))
        .unwrap_err();
    assert_eq!(error.kind, ImapErrorKind::Refused);
    let mut wrong = imap_config("someone");
    wrong.password = "wrong".into();
    let error = runtime
        .block_on(Connection::open(&wrong, &ConnectionBudget::new(1)))
        .unwrap_err();
    assert_eq!(error.kind, ImapErrorKind::Auth);
}

// --- Crash safety and full resync (E4.23, E4.24) ----------------------------------------------

fn store_at(dir: &Path) -> Arc<Store> {
    let paths = Paths {
        config: dir.join("config"),
        cache: dir.join("cache"),
        log: dir.join("log"),
    };
    paths.ensure().unwrap();
    Arc::new(Store::open(&paths).unwrap())
}

/// The child half of the kill test: one sync pass against the store in `SNAIL_CRASH_DIR`.
#[test]
#[ignore = "run by killed_mid_sync_converges_without_duplicates"]
fn crash_child() {
    let (Ok(dir), Ok(user)) = (
        std::env::var("SNAIL_CRASH_DIR"),
        std::env::var("SNAIL_CRASH_USER"),
    ) else {
        return;
    };
    let account = account_with_store(&user, store_at(Path::new(&dir)), None);
    let options = SyncOptions {
        backfill_limit: 1000,
        ..eager()
    };
    let _ = account.mail.sync(&options, &mut |_, _| {});
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn killed_mid_sync_converges_without_duplicates() {
    let user = unique_user("crash");
    let mut other = Other::new(&user);
    for index in 0..150 {
        other.append(
            "INBOX",
            &message(&format!("Bulk {index:03}"), &format!("bulk-{index}@x")),
            if index % 3 == 0 { "(\\Seen)" } else { "()" },
            None,
        );
    }
    let dir: PathBuf = std::env::temp_dir().join(unique_user("snail-crash"));
    let exe = std::env::current_exe().unwrap();
    let mut killed = 0;
    for round in 0..8u64 {
        let mut child = std::process::Command::new(&exe)
            .args(["--ignored", "--exact", "crash_child", "--nocapture"])
            .env("SNAIL_CRASH_DIR", &dir)
            .env("SNAIL_CRASH_USER", &user)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Spread the kills across connect, list, fetch and the cursor write.
        std::thread::sleep(Duration::from_millis(60 + round * 45));
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
            killed += 1;
        }
        child.wait().unwrap();
    }
    assert!(
        killed > 0,
        "no run was interrupted; the kill timings need adjusting"
    );

    let account = account_with_store(&user, store_at(&dir), None);
    let options = SyncOptions {
        backfill_limit: 1000,
        ..eager()
    };
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    let inbox = mailbox(&account, "inbox");
    let stored = subjects(&account, inbox);
    let unique: HashSet<&String> = stored.iter().collect();
    assert_eq!(stored.len(), 150, "every message, once");
    assert_eq!(unique.len(), 150, "no duplicates");
    let rows = account.store.imap_rows(inbox).unwrap();
    let seen = rows.iter().filter(|row| !row.unread).count();
    assert_eq!(seen, 50, "flags converge too");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_full_disk_stops_the_sync_and_loses_nothing() {
    let user = unique_user("full");
    let mut other = Other::new(&user);
    for index in 0..120 {
        let body = format!("{index} ").repeat(400);
        let mut mail = message(&format!("Bulk {index:03}"), &format!("bulk-{index}@x"));
        mail.extend(body.as_bytes());
        other.append("INBOX", &mail, "()", None);
    }
    let account = account(&user, None);
    // SQLite answers a store that may not grow just as it answers a full disk.
    let limit = |pages: i64| {
        account
            .store
            .with_db(|conn| {
                let used: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
                conn.query_row(
                    &format!("PRAGMA max_page_count = {}", used + pages),
                    [],
                    |_| Ok(()),
                )?;
                Ok(())
            })
            .unwrap()
    };
    let options = SyncOptions {
        backfill_limit: 1000,
        ..eager()
    };
    limit(60);
    for _ in 0..2 {
        let error = account
            .mail
            .sync(&options, &mut |_, _| {})
            .expect_err("the store is full");
        assert!(format!("{error:?}").contains("full"), "{error:?}");
    }
    let inbox = mailbox(&account, "inbox");
    let kept = subjects(&account, inbox).len();
    assert!(
        kept < 120,
        "{kept} fitted, so the limit is too large to test with"
    );

    limit(1_000_000);
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    let stored = subjects(&account, inbox);
    let unique: HashSet<&String> = stored.iter().collect();
    assert_eq!((stored.len(), unique.len()), (120, 120));
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_full_resync_keeps_local_state() {
    let user = unique_user("resync");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Keep my change", "keep@x"), "()", None);
    other.append("INBOX", &message("Untouched", "untouched@x"), "()", None);
    let account = account(&user, None);
    sync(&account);
    let id = message_by_subject(&account, "Keep my change");
    // A local change still inside its undo window, so not pushed yet.
    account
        .store
        .apply_triage(id, &TriageAction::MarkRead(true), "read-1", now())
        .unwrap();
    account.store.force_full_resync(account.id, now()).unwrap();
    let options = SyncOptions {
        settle_secs: 3600,
        ..SyncOptions::default()
    };
    let report = account.mail.sync(&options, &mut |_, _| {}).unwrap();
    assert!(report.backfilled, "{report:?}");
    assert_eq!(report.inserted, 0, "rows are kept, not re-imported");
    let row = account.store.message(id).unwrap().unwrap();
    assert!(!row.unread, "the pending local change survived the resync");
    assert!(account.store.has_outstanding_ops(id).unwrap());
    assert_eq!(subjects(&account, mailbox(&account, "inbox")).len(), 2);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn all_mail_walks_older_messages_after_new_ones_and_resumes() {
    use snail_core::store::OfflineHistory;
    let user = unique_user("history");
    let mut other = Other::new(&user);
    other.append("INBOX", &message("Today", "today@x"), "()", None);
    for index in 0..7 {
        other.append(
            "INBOX",
            &message(&format!("Old {index}"), &format!("old{index}@x")),
            "(\\Seen)",
            Some(&days_ago(400 + index)),
        );
    }
    other.append(
        "Archive",
        &message("Filed long ago", "filed@x"),
        "(\\Seen)",
        Some(&days_ago(3000)),
    );
    let account = account(&user, None);

    // Last 30 days: the window only.
    let report = sync(&account);
    let inbox = mailbox(&account, "inbox");
    assert_eq!(
        (report.inserted, report.history_inserted),
        (1, 0),
        "{report:?}"
    );
    assert_eq!(
        account.store.imap_history_progress(account.id).unwrap().0,
        0
    );

    // All mail, with a budget smaller than the history: a slice, then the rest next pass.
    let all = SyncOptions {
        history: OfflineHistory::All,
        backfill_limit: 1,
        ..eager()
    };
    let first = account.mail.sync(&all, &mut |_, _| {}).unwrap();
    assert_eq!(first.history_inserted, 4, "{first:?}");
    assert!(first.history_more);
    // New mail still comes first while the walk is under way.
    other.append("INBOX", &message("Arrived", "arrived@x"), "()", None);
    let second = account.mail.sync(&all, &mut |_, _| {}).unwrap();
    assert_eq!(second.inserted, 1, "{second:?}");
    assert_eq!(second.history_inserted, 3);
    let third = account.mail.sync(&all, &mut |_, _| {}).unwrap();
    assert_eq!(third.history_inserted, 1, "{third:?}");
    assert!(!third.history_more);
    let (walked, total) = account.store.imap_history_progress(account.id).unwrap();
    assert_eq!(walked, total);
    assert_eq!(subjects(&account, inbox).len(), 9);
    assert_eq!(
        subjects(&account, mailbox(&account, "archive")),
        ["Filed long ago"]
    );
    let old = account
        .store
        .message(message_by_subject(&account, "Old 6"))
        .unwrap()
        .unwrap();
    assert!(!old.unread);

    // Finished: later passes do not walk again.
    let quiet = account.mail.sync(&all, &mut |_, _| {}).unwrap();
    assert_eq!(
        (quiet.inserted, quiet.history_inserted),
        (0, 0),
        "{quiet:?}"
    );
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn repair_refetches_damaged_mail_from_the_server_and_repacks_it() {
    use snail_core::store::{ArchiveWork, OfflineHistory};
    let user = unique_user("repair");
    let mut other = Other::new(&user);
    let old = chrono::DateTime::from_timestamp(now() - 400 * 86_400, 0).unwrap();
    for index in 0..3 {
        let raw = format!(
            "From: Maya <maya@example.com>\r\nTo: me@icloud.com\r\nSubject: Old {index}\r\n\
             Message-ID: <repair-old{index}@x>\r\nDate: {}\r\n\r\n{}",
            old.to_rfc2822(),
            "A paragraph that compresses well alongside its neighbours.\r\n".repeat(20)
        );
        other.append("INBOX", raw.as_bytes(), "(\\Seen)", Some(&days_ago(400)));
    }
    other.append("INBOX", &message("Today", "repair-today@x"), "()", None);

    let root = std::env::temp_dir().join(format!("snail-repair-{user}"));
    let paths = Paths {
        config: root.join("config"),
        cache: root.join("cache"),
        log: root.join("log"),
    };
    let store = Arc::new(Store::open(&paths).unwrap());
    let account = account_with_store(&user, store.clone(), None);
    let all = SyncOptions {
        history: OfflineHistory::All,
        ..eager()
    };
    while account
        .mail
        .sync(&all, &mut |_, _| {})
        .unwrap()
        .history_more
    {}
    assert!(matches!(
        store
            .pack_step(PackCodec::Zstd { level: 9 }, now())
            .unwrap(),
        ArchiveWork::Packed { messages: 3, .. }
    ));

    // Damage both tiers: today's loose object, and the old month's pack.
    let today_id = message_by_subject(&account, "Today");
    let today_hash: String = store
        .with_db(|conn| {
            Ok(conn.query_row(
                "SELECT raw_hash FROM message WHERE id = ?1",
                [today_id],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    std::fs::write(store.cache().path(&today_hash), b"not mail").unwrap();
    let pack = std::fs::read_dir(root.join("cache/archive").join(account.id.to_string()))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[30] ^= 0x55;
    std::fs::write(&pack, bytes).unwrap();
    store.cache().archive().unwrap().forget_frames();

    let report = store.verify_archive(now(), &mut |_, _| {}).unwrap();
    assert_eq!(report.damaged.len(), 4, "{report:?}");
    let repair = account.mail.repair_damaged(&report.damaged, now()).unwrap();
    assert_eq!((repair.repaired, repair.repacked), (4, 1), "{repair:?}");
    assert!(repair.unrepaired.is_empty());

    let clean = store.verify_archive(now(), &mut |_, _| {}).unwrap();
    assert!(clean.damaged.is_empty(), "{clean:?}");
    assert_eq!(clean.packed_messages, 3);
    assert!(store.cache().get(&today_hash).unwrap().is_some());
    drop(account);
    drop(store);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn d3_manages_nested_server_folders_and_moves_mail_in_and_out_of_junk() {
    use snail_services::mailboxes::{Edit, imap_wire_name};
    let user = unique_user("d3-folders");
    let mut other = Other::new(&user);
    let account = account(&user, None);
    account
        .mail
        .change_mailbox(Edit::Create {
            name: "D3 Projects".into(),
        })
        .unwrap();
    let child = "D3 Projects/旅行";
    account
        .mail
        .change_mailbox(Edit::Create { name: child.into() })
        .unwrap();
    let folder = account
        .store
        .mailboxes()
        .unwrap()
        .into_iter()
        .find(|row| row.name == "D3 Projects")
        .unwrap();
    account
        .mail
        .change_mailbox(Edit::Rename {
            folder,
            name: "D3 Updated".into(),
        })
        .unwrap();
    let child = account
        .store
        .mailboxes()
        .unwrap()
        .into_iter()
        .find(|row| row.name == imap_wire_name("D3 Updated/旅行"))
        .unwrap();
    assert!(other.uids(&child.name).is_empty());
    account
        .mail
        .change_mailbox(Edit::Delete {
            folder: child.clone(),
        })
        .unwrap();
    assert!(
        account
            .store
            .mailbox_id(account.id, &child.name)
            .unwrap()
            .is_none()
    );

    // Dovecot closes a session which had the now-deleted folder selected.
    let mut other = Other::new(&user);
    let raw = b"From: sender@example.test\r\nTo: receiver@example.test\r\nSubject: Junk action fixture\r\nMessage-ID: <junk@example.test>\r\n\r\nBody.";
    other.append("INBOX", raw, "", None);
    let mut options = SyncOptions::default();
    options.settle_secs = 0;
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    let inbox = account
        .store
        .mailbox_by_kind(account.id, "inbox")
        .unwrap()
        .unwrap()
        .0;
    let junk = account
        .store
        .mailbox_by_kind(account.id, "junk")
        .unwrap()
        .unwrap();
    let message = account
        .store
        .page(inbox, 10, 0)
        .unwrap()
        .into_iter()
        .find(|m| m.subject.as_deref() == Some("Junk action fixture"))
        .unwrap();
    account
        .store
        .apply_triage(message.id, &TriageAction::Junk, "move-to-junk", now())
        .unwrap();
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    assert!(other.uids("INBOX").is_empty());
    assert_eq!(other.uids(&junk.1).len(), 1);
    let message = account.store.page(junk.0, 10, 0).unwrap().remove(0);
    account
        .store
        .apply_triage(
            message.id,
            &TriageAction::NotJunk,
            "move-out-of-junk",
            now(),
        )
        .unwrap();
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    assert_eq!(other.uids("INBOX").len(), 1);
    assert!(other.uids(&junk.1).is_empty());
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn server_search_is_read_only_and_does_not_import_opened_mail() {
    use snail_core::store::SearchQuery;
    use snail_services::remote_search::Key;

    let user = unique_user("read-only-search");
    let mut other = Other::new(&user);
    let available = message("Budget for Rome", "budget-remote@x");
    let recent = message("Recent budget", "budget-cached@x");
    other.append("Archive", &available, "()", Some(&days_ago(90)));
    other.append("INBOX", &recent, "()", None);
    other.append("Junk", &message("Budget junk", "budget-junk@x"), "()", None);
    let account = account(&user, None);
    account
        .mail
        .sync(&SyncOptions::default(), &mut |_, _| {})
        .unwrap();
    let before = account.store.search(&SearchQuery::default(), 50).unwrap();
    let query = SearchQuery {
        subject: vec!["budget".into()],
        from: vec!["maya@example.com".into()],
        unread: Some(true),
        ..Default::default()
    };
    let results = account.mail.search_remote(&query).unwrap();
    assert_eq!(results.hits.len(), 1, "{:?}", results.hits);
    assert_eq!(results.hits[0].subject.as_deref(), Some("Budget for Rome"));
    let Key::ICloud {
        folder,
        uidvalidity,
        uid,
    } = &results.hits[0].key
    else {
        panic!("not an IMAP result")
    };
    assert_eq!(folder, "Archive");
    assert!(
        account
            .mail
            .open_remote(folder, uidvalidity.wrapping_add(1), *uid)
            .is_err()
    );
    let read = account
        .mail
        .open_remote(folder, *uidvalidity, *uid)
        .unwrap();
    assert_eq!(read.bytes, available);
    assert!(!other.seen(folder, *uid));
    assert_eq!(
        account
            .store
            .search(&SearchQuery::default(), 50)
            .unwrap()
            .len(),
        before.len()
    );
    assert!(
        account
            .store
            .cache()
            .get(&snail_core::cache::hash_bytes(&available))
            .unwrap()
            .is_none()
    );
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn notification_archive_and_mark_read_use_the_imap_undo_queue() {
    use snail_core::store::{AlertAction, AlertResponse, NotificationRange};
    let user = unique_user("notification-actions");
    let mut other = Other::new(&user);
    let account = account(&user, None);
    let mut options = SyncOptions::default();
    options.settle_secs = 0;
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    let after = account.store.notification_watermark().unwrap();

    let old_date = chrono::DateTime::from_timestamp(now() - 3 * 86400, 0)
        .unwrap()
        .to_rfc2822();
    // The server receives these messages today even though the senders dated them earlier.
    other.append(
        "INBOX",
        &message_with_date("Alert to mark read", "notice-read@x", &old_date),
        "()",
        None,
    );
    other.append(
        "INBOX",
        &message_with_date("Alert to archive", "notice-archive@x", &old_date),
        "()",
        None,
    );
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    let through = account.store.notification_watermark().unwrap();
    let alerts = account
        .store
        .collect_mail_alerts(
            &[NotificationRange {
                account: account.id,
                after,
                through,
            }],
            now(),
            2 * 86400,
            10,
            3,
        )
        .unwrap();
    assert_eq!(alerts.len(), 2);
    for (subject, action) in [
        ("Alert to mark read", AlertAction::MarkRead),
        ("Alert to archive", AlertAction::Archive),
    ] {
        let token = alerts
            .iter()
            .find(|alert| alert.message.subject.as_deref() == Some(subject))
            .unwrap()
            .token
            .as_deref()
            .unwrap();
        let acted = account
            .store
            .respond_to_mail_alert(token, action, now())
            .unwrap();
        assert!(matches!(
            acted,
            Some(AlertResponse::Triage {
                operation: Some(_),
                ..
            })
        ));
    }
    let pending = account.store.op_counts_for_account(account.id).unwrap();
    assert_eq!(pending.pending, 2);
    account.mail.sync(&options, &mut |_, _| {}).unwrap();
    let remaining = other.uids("INBOX");
    assert_eq!(remaining.len(), 1);
    assert!(other.seen("INBOX", remaining[0]));
    assert_eq!(other.uids("Archive").len(), 1);
    assert_eq!(
        account
            .store
            .op_counts_for_account(account.id)
            .unwrap()
            .pending,
        0
    );
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn tags_come_from_and_go_to_the_servers_keywords() {
    let user = unique_user("tags");
    let account = account(&user, None);
    let mut other = Other::new(&user);
    other.append(
        "INBOX",
        &message("Tagged elsewhere", "tag-1@example.com"),
        "($label1 $Forwarded NonJunk)",
        None,
    );
    other.append("INBOX", &message("Plain", "tag-2@example.com"), "()", None);
    sync(&account);
    let names = |message: i64| -> Vec<String> {
        account
            .store
            .message_tags(&[message])
            .unwrap()
            .remove(&message)
            .unwrap_or_default()
            .into_iter()
            .map(|tag| tag.name)
            .collect()
    };
    let tagged = message_by_subject(&account, "Tagged elsewhere");
    let plain = message_by_subject(&account, "Plain");
    assert_eq!(names(tagged), ["Important"]);
    assert!(names(plain).is_empty());

    // Tagged here, seen there; and another client's change comes back.
    let trip = account
        .store
        .ensure_tag(account.id, "trip_to_rome")
        .unwrap();
    let tag = |on| TriageAction::Tag { tag: trip, on };
    account
        .store
        .apply_triage(plain, &tag(true), "tag-on", now())
        .unwrap();
    assert_eq!(names(plain), ["Trip to rome"]);
    assert_eq!(sync(&account).pushed, 1);
    let uids = other.uids("INBOX");
    let found = other
        .runtime
        .block_on(async { other.conn.uid_search("KEYWORD trip_to_rome").await })
        .unwrap();
    assert_eq!(found, HashSet::from([uids[1]]));
    other.command(
        Some("INBOX"),
        &format!("UID STORE {} +FLAGS ($Label3)", uids[1]),
    );
    other.command(
        Some("INBOX"),
        &format!("UID STORE {} -FLAGS ($label1)", uids[0]),
    );
    sync(&account);
    let mut both = names(plain);
    both.sort();
    assert_eq!(both, ["Personal", "Trip to rome"]);
    assert!(names(tagged).is_empty());

    // A tag lists its mail from every folder, and Undo takes it off the server again.
    let op = account
        .store
        .apply_triage(tagged, &tag(true), "tag-too", now())
        .unwrap();
    sync(&account);
    let query = snail_core::store::SearchQuery {
        mailbox_id: Some(trip),
        ..Default::default()
    };
    assert_eq!(account.store.search(&query, 10).unwrap().len(), 2);
    account.store.undo_triage(op, now()).unwrap();
    sync(&account);
    let found = other
        .runtime
        .block_on(async { other.conn.uid_search("KEYWORD trip_to_rome").await })
        .unwrap();
    assert_eq!(found.len(), 1);

    // Moving keeps the tag, and the tag's own row is never taken for a server folder.
    account
        .store
        .apply_triage(plain, &TriageAction::Archive, "move", now())
        .unwrap();
    sync(&account);
    sync(&account);
    let archived = message_by_subject(&account, "Plain");
    assert_eq!(names(archived).len(), 2);
    assert_eq!(account.store.search(&query, 10).unwrap().len(), 1);
}

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn a_message_from_this_computer_moves_to_a_server_folder_once() {
    use snail_core::store::LocalMessage;
    let user = unique_user("transfer");
    let account = account(&user, None);
    sync(&account);
    let folder = account.store.local_folder("Saved", now()).unwrap();
    let raw = message("From another account", "transfer@example.com");
    let id = account
        .store
        .import_local(
            folder,
            &LocalMessage {
                raw: &raw,
                starred: true,
                received: Some(1_764_252_180),
                tags: vec!["$label2".into()],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let archive = mailbox(&account, "archive");
    let target = account
        .store
        .mailboxes()
        .unwrap()
        .into_iter()
        .find(|row| row.id == archive)
        .unwrap();
    let op = account
        .store
        .transfer_message(id, &target, true, now())
        .unwrap()[0];
    // A try that reached the server but whose answer was lost does not make a second copy.
    let mut other = Other::new(&user);
    other.append(&target.name, &raw, "(\\Seen \\Flagged $label2)", None);
    let started = account.store.next_transfer(account.id, 0, now()).unwrap();
    assert_eq!(started.unwrap().op, op);
    sync(&account);
    sync(&account);
    assert_eq!(other.uids(&target.name).len(), 1);
    let stored = account.store.page(archive, 10, 0).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(account.store.page(folder, 10, 0).unwrap().len(), 0);

    // And one that goes up for the first time keeps its flags and tags.
    account.store.undo_triage(op + 1, now()).unwrap();
    let inbox = mailbox(&account, "inbox");
    let target = account
        .store
        .mailboxes()
        .unwrap()
        .into_iter()
        .find(|row| row.id == inbox)
        .unwrap();
    account
        .store
        .transfer_message(id, &target, false, now())
        .unwrap();
    sync(&account);
    let copy = account.store.page(inbox, 10, 0).unwrap().remove(0);
    assert!(!copy.unread && account.store.message_flagged(copy.id).unwrap());
    let tags = account.store.message_tags(&[copy.id]).unwrap();
    assert_eq!(tags[&copy.id][0].name, "Work");
    assert_eq!(account.store.raw_bytes(copy.id).unwrap().unwrap(), raw);
}

// --- Filters on the server (backlogv2 S7.10) ---------------------------------------------------

#[test]
#[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
fn filters_go_to_the_server_and_come_off_again() {
    use snail_core::filters::{FilterPlace, MailFilter};
    use snail_services::managesieve::{Sent, remove_with, send_with};

    let user = unique_user("sieve");
    let port =
        std::env::var("SNAIL_SIEVE_TEST_PORT").map_or(14190, |port| port.parse().expect("a port"));
    let config = ImapConfig {
        port,
        security: Security::TlsAcceptInvalid,
        ..imap_config(&user)
    };
    let filters = |store: &Store, account: i64, flag: bool| {
        store
            .register_imap_folder(account, "Caf&AOk-", "other")
            .unwrap();
        let folder = store
            .mailboxes()
            .unwrap()
            .into_iter()
            .find(|row| row.name == "Caf&AOk-")
            .unwrap();
        for filter in [
            MailFilter {
                from: "shop \"one\"".into(),
                place: FilterPlace::Folder(folder.id),
                mark_read: true,
                ..Default::default()
            },
            MailFilter {
                has_attachment: true,
                flag,
                quiet: true,
                ..Default::default()
            },
        ] {
            let filter = MailFilter {
                account,
                enabled: true,
                ..filter
            };
            store.save_mail_filter(&filter, now()).unwrap();
        }
    };
    let mine = account(&user, None);
    filters(&mine.store, mine.id, true);
    let done = Sent::Done {
        included: 2,
        left_out: 0,
    };
    assert_eq!(
        send_with(&mine.store, &config, mine.id, false).unwrap(),
        done
    );
    // Sending again after a change needs no question.
    mine.store
        .save_mail_filter(
            &MailFilter {
                account: mine.id,
                enabled: true,
                subject: "invoice".into(),
                flag: true,
                ..Default::default()
            },
            now(),
        )
        .unwrap();
    assert!(matches!(
        send_with(&mine.store, &config, mine.id, false).unwrap(),
        Sent::Done { included: 3, .. }
    ));

    // A second computer does not write over the first one's filters unasked.
    let other = account(&user, None);
    filters(&other.store, other.id, false);
    assert_eq!(
        send_with(&other.store, &config, other.id, false).unwrap(),
        Sent::InTheWay("Snail".into())
    );
    assert_eq!(other.store.sieve_state(other.id).unwrap(), None);
    assert_eq!(
        send_with(&other.store, &config, other.id, true).unwrap(),
        done
    );
    assert_eq!(
        send_with(&mine.store, &config, mine.id, false).unwrap(),
        Sent::InTheWay("Snail".into())
    );

    remove_with(&other.store, &config, other.id).unwrap();
    assert_eq!(other.store.sieve_state(other.id).unwrap(), None);
    remove_with(&other.store, &config, other.id).unwrap();

    let refused = send_with(
        &mine.store,
        &ImapConfig {
            password: "wrong".into(),
            ..config
        },
        mine.id,
        true,
    )
    .unwrap_err();
    assert!(format!("{refused:#}").contains("password"), "{refused:#}");
}
