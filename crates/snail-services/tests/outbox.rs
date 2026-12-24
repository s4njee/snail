//! A message leaves the outbox exactly once (backlogv2 S3.4), over SMTP as every account but
//! Gmail's own API uses it. Each test breaks the connection or Snail itself at one point and
//! counts what the server ended up with. Gmail's API has the same tests beside its client.
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use snail_core::paths::Paths;
use snail_core::store::Store;
use snail_services::icloud_mail::ICloudMail;
use snail_services::imap::session::{ImapConfig, Security};
use snail_services::outbox::{SendReport, confirm_sent, drain_sends_for};
use snail_services::smtp::{SmtpConfig, SmtpSecurity};

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Hang up instead of answering DATA.
    BeforeMessage,
    /// Hang up with half the message read.
    MidMessage,
    /// Take the whole message, then hang up without a word.
    AfterMessage,
    /// Take the whole message and turn it down for now.
    TryLater,
}

/// Serves one connection per fault, then behaves. Returns the port and what was delivered.
fn server(faults: Vec<Fault>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let mailbox = delivered.clone();
    std::thread::spawn(move || {
        let mut faults = faults.into_iter();
        for stream in listener.incoming().flatten() {
            let fault = faults.next().unwrap_or(Fault::None);
            serve(stream, fault, &mailbox).ok();
        }
    });
    (port, delivered)
}

fn serve(stream: TcpStream, fault: Fault, delivered: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    writer.write_all(b"220 test\r\n")?;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let command = line.to_ascii_uppercase();
        if command.starts_with("EHLO") {
            writer.write_all(b"250-test\r\n250 AUTH PLAIN\r\n")?;
        } else if command.starts_with("AUTH") {
            writer.write_all(b"235 ok\r\n")?;
        } else if command.starts_with("DATA") {
            if fault == Fault::BeforeMessage {
                return Ok(());
            }
            writer.write_all(b"354 go on\r\n")?;
            let mut message = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if line == ".\r\n" {
                    break;
                }
                message.push_str(&line);
                if fault == Fault::MidMessage && message.len() > 64 * 1024 {
                    return Ok(());
                }
            }
            if fault == Fault::TryLater {
                writer.write_all(b"451 busy\r\n")?;
                continue;
            }
            delivered.lock().unwrap().push(message);
            if fault == Fault::AfterMessage {
                return Ok(());
            }
            writer.write_all(b"250 queued\r\n")?;
        } else if command.starts_with("QUIT") {
            return writer.write_all(b"221 bye\r\n");
        } else {
            writer.write_all(b"250 ok\r\n")?;
        }
    }
}

struct Account {
    store: Arc<Store>,
    mail: ICloudMail,
    id: i64,
}

impl Account {
    fn new(store: Store, port: u16) -> Self {
        let store = Arc::new(store);
        let address = "me@example.test";
        let id = match store.account_by_address("imap", address).unwrap() {
            Some(row) => row.id,
            None => store.insert_account("imap", address, None, 0).unwrap(),
        };
        // Nothing listens on port 1: Sent can't be looked at.
        let imap = ImapConfig {
            host: "127.0.0.1".into(),
            port: 1,
            security: Security::Plain,
            username: address.into(),
            password: "password".into(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(5),
            disable_move: false,
        };
        let smtp = SmtpConfig {
            host: "127.0.0.1".into(),
            port,
            security: SmtpSecurity::Plain,
            username: address.into(),
            password: "password".into(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(5),
        };
        let mail = ICloudMail::with_configs(store.clone(), id, address, imap, smtp).unwrap();
        Self { store, mail, id }
    }

    fn queue(&self) {
        let raw = format!(
            "From: me@example.test\r\nTo: you@example.test\r\nSubject: Once\r\n\
             Message-ID: <once@example.test>\r\n\r\n{}",
            "A line of a long message.\r\n".repeat(200_000)
        );
        let hash = self.store.cache().put(raw.as_bytes()).unwrap();
        self.store
            .enqueue_delivery(self.id, &hash, None, None, "Once", 0)
            .unwrap();
    }

    fn drain(&self, now: i64) -> SendReport {
        drain_sends_for(&self.store, &self.mail, Some(self.id), 20, now).unwrap()
    }
}

#[test]
fn a_connection_lost_before_the_end_of_the_message_is_tried_again() {
    let (port, delivered) = server(vec![
        Fault::BeforeMessage,
        Fault::MidMessage,
        Fault::TryLater,
    ]);
    let account = Account::new(Store::open_in_memory().unwrap(), port);
    account.queue();
    assert_eq!(account.drain(1).failed, 1);
    let half_way = account.drain(1);
    if cfg!(windows) && half_way.uncertain == 1 {
        // Windows takes a message of any size at once and says nothing of what arrived, so Snail
        // asks, as it does whenever it can't tell.
        let id = account.store.stuck_sends().unwrap()[0].id;
        assert!(account.store.send_again(id, 1).unwrap());
    } else {
        assert_eq!(half_way.failed, 1);
    }
    assert_eq!(account.drain(1).failed, 1);
    assert_eq!(account.drain(2).sent, 1);
    assert_eq!(account.drain(3), SendReport::default());
    assert_eq!(delivered.lock().unwrap().len(), 1);
}

#[test]
fn a_connection_lost_after_the_message_is_never_sent_twice_by_itself() {
    let (port, delivered) = server(vec![Fault::AfterMessage]);
    let account = Account::new(Store::open_in_memory().unwrap(), port);
    account.queue();
    assert_eq!(account.drain(1).uncertain, 1);
    // Neither the next pass nor "retry" for everything that failed touches it.
    assert_eq!(account.drain(2), SendReport::default());
    account.store.requeue_failed_ops().unwrap();
    assert_eq!(account.drain(3), SendReport::default());
    assert_eq!(delivered.lock().unwrap().len(), 1);

    let stuck = account.store.stuck_sends().unwrap();
    assert_eq!((stuck.len(), stuck[0].maybe_sent), (1, true));
    assert_eq!(stuck[0].subject, "Once");
    confirm_sent(&account.store, stuck[0].id, 4).unwrap();
    assert!(account.store.stuck_sends().unwrap().is_empty());
    let sent = account.store.mailbox_by_kind(account.id, "sent").unwrap();
    assert_eq!(account.store.page(sent.unwrap().0, 5, 0).unwrap().len(), 1);
}

#[test]
fn a_message_that_may_have_gone_is_sent_again_only_when_asked() {
    let (port, delivered) = server(vec![Fault::AfterMessage]);
    let account = Account::new(Store::open_in_memory().unwrap(), port);
    account.queue();
    account.drain(1);
    let id = account.store.stuck_sends().unwrap()[0].id;
    assert!(account.store.send_again(id, 2).unwrap());
    assert_eq!(account.drain(3).sent, 1);
    assert_eq!(delivered.lock().unwrap().len(), 2);
    assert!(!account.store.send_again(id, 4).unwrap());
}

#[test]
fn snail_stopping_while_it_sends_does_not_send_again_at_the_next_start() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths {
        config: temp.path().join("config"),
        cache: temp.path().join("cache"),
        log: temp.path().join("log"),
    };
    let (port, delivered) = server(Vec::new());
    let account = Account::new(Store::open(&paths).unwrap(), port);
    account.queue();
    let op = &account.store.due_sends(None, 1, 10).unwrap()[0];
    assert!(account.store.claim_send(op.id, 10).unwrap());
    // Another process, such as the command line tool, can't take it as well.
    assert!(!account.store.claim_send(op.id, 10).unwrap());
    drop(account);

    let account = Account::new(Store::open(&paths).unwrap(), port);
    assert_eq!(account.drain(20), SendReport::default());
    assert_eq!(account.drain(10 + 1800), SendReport::default());
    assert!(account.store.stuck_sends().unwrap()[0].maybe_sent);
    assert!(delivered.lock().unwrap().is_empty());
}

#[test]
fn a_stuck_message_can_go_back_to_drafts() {
    let (port, _) = server(vec![Fault::AfterMessage]);
    let account = Account::new(Store::open_in_memory().unwrap(), port);
    account.queue();
    account.drain(1);
    let id = account.store.stuck_sends().unwrap()[0].id;
    assert!(account.store.cancel_scheduled_send(id, 2).unwrap());
    assert!(account.store.stuck_sends().unwrap().is_empty());
    assert_eq!(account.store.draft_replicas(account.id).unwrap().len(), 1);
}
