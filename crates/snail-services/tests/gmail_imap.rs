//! Gmail over IMAP (backlogv2 S2.3) against a small stand-in that shows one message in several
//! folders, the way Gmail does: every message is in All Mail or Trash, and labels are folders.
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use snail_core::store::Store;
use snail_core::triage::TriageAction;
use snail_services::icloud_mail::ICloudMail;
use snail_services::imap::session::{ImapConfig, Security};
use snail_services::smtp::{SmtpConfig, SmtpSecurity};
use snail_services::sync::SyncOptions;

const FOLDERS: [(&str, &str); 9] = [
    ("INBOX", ""),
    ("[Gmail]/All Mail", "\\All"),
    ("[Gmail]/Drafts", "\\Drafts"),
    ("[Gmail]/Important", "\\Important"),
    ("[Gmail]/Sent Mail", "\\Sent"),
    ("[Gmail]/Starred", "\\Flagged"),
    ("[Gmail]/Trash", "\\Trash"),
    ("Work", ""),
    ("Caf&AOk-", ""),
];

struct Mail {
    raw: String,
    labels: BTreeSet<String>,
    flags: BTreeSet<String>,
    modseq: u64,
}

#[derive(Default)]
struct Gmail {
    mail: Vec<Mail>,
    /// Folder to (uid, index in `mail`), and its next UID.
    folders: HashMap<String, (Vec<(u32, usize)>, u32)>,
    modseq: u64,
    unknown: Vec<String>,
}

fn label_of(folder: &str) -> &str {
    match folder {
        "INBOX" => "\\Inbox",
        "[Gmail]/Drafts" => "\\Draft",
        "[Gmail]/Important" => "\\Important",
        "[Gmail]/Sent Mail" => "\\Sent",
        "[Gmail]/Starred" => "\\Starred",
        "[Gmail]/Trash" => "\\Trash",
        other => other,
    }
}

impl Gmail {
    fn add(&mut self, subject: &str, labels: &[&str]) {
        self.modseq += 1;
        self.mail.push(Mail {
            raw: format!(
                "From: a@example.test\r\nTo: b@example.test\r\nSubject: {subject}\r\n\
                 Message-ID: <{subject}@example.test>\r\n\r\nHello\r\n"
            ),
            labels: labels.iter().map(|label| label.to_string()).collect(),
            flags: BTreeSet::new(),
            modseq: self.modseq,
        });
        self.refile();
    }

    fn change(&mut self, index: usize, add: &[&str], remove: &[&str]) {
        self.modseq += 1;
        let mail = &mut self.mail[index];
        mail.modseq = self.modseq;
        mail.labels
            .extend(add.iter().map(|label| label.to_string()));
        for label in remove {
            mail.labels.remove(*label);
        }
        self.refile();
    }

    fn labels(&self, subject: &str) -> Vec<String> {
        let wanted = format!("Subject: {subject}\r\n");
        let mail = self.mail.iter().find(|mail| mail.raw.contains(&wanted));
        mail.unwrap().labels.iter().cloned().collect()
    }

    /// Give every message a UID in each folder it has come into.
    fn refile(&mut self) {
        for (folder, _) in FOLDERS {
            let label = label_of(folder);
            let (rows, next) = self.folders.entry(folder.into()).or_insert((vec![], 1));
            let trashed = |mail: &Mail| mail.labels.contains("\\Trash");
            let has = |mail: &Mail| match folder {
                "[Gmail]/All Mail" => !trashed(mail),
                "[Gmail]/Trash" => trashed(mail),
                _ => mail.labels.contains(label) && !trashed(mail),
            };
            rows.retain(|(_, index)| has(&self.mail[*index]));
            for (index, mail) in self.mail.iter().enumerate() {
                if has(mail) && !rows.iter().any(|(_, known)| *known == index) {
                    rows.push((*next, index));
                    *next += 1;
                }
            }
        }
    }

    fn uids(&self, folder: &str, set: &str) -> Vec<(u32, usize)> {
        let rows = &self.folders[folder].0;
        let highest = rows.iter().map(|(uid, _)| *uid).max().unwrap_or(0);
        let end = |text: &str| match text {
            "*" => highest,
            text => text.parse().unwrap(),
        };
        let wanted = |uid: u32| {
            set.split(',').any(|part| match part.split_once(':') {
                Some((from, to)) => {
                    let (from, to) = (end(from), end(to));
                    (from.min(to)..=from.max(to)).contains(&uid)
                }
                None => end(part) == uid,
            })
        };
        rows.iter()
            .copied()
            .filter(|(uid, _)| wanted(*uid))
            .collect()
    }

    fn answer(&mut self, folder: &mut String, command: &str, reply: &mut String) -> String {
        let upper = command.to_uppercase();
        if upper == "CAPABILITY" {
            *reply +=
                "* CAPABILITY IMAP4rev1 IDLE UIDPLUS MOVE CONDSTORE SPECIAL-USE X-GM-EXT-1\r\n";
        } else if upper.starts_with("LIST") {
            for (name, attribute) in FOLDERS {
                *reply += &format!("* LIST (\\HasNoChildren {attribute}) \"/\" \"{name}\"\r\n")
                    .replace(" )", ")");
            }
            *reply += "* LIST (\\HasChildren \\Noselect) \"/\" \"[Gmail]\"\r\n";
        } else if upper.starts_with("SELECT") || upper.starts_with("EXAMINE") {
            *folder = command.split('"').nth(1).unwrap().to_string();
            let (rows, next) = &self.folders[folder.as_str()];
            *reply += &format!(
                "* FLAGS (\\Seen \\Flagged)\r\n* {} EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n\
                 * OK [UIDNEXT {next}] ok\r\n* OK [HIGHESTMODSEQ {}] ok\r\n",
                rows.len(),
                self.modseq
            );
        } else if let Some(query) = upper.strip_prefix("UID SEARCH ") {
            let set = query
                .split_once("UID ")
                .map_or("1:*", |(_, rest)| rest.split(' ').next().unwrap());
            let found: Vec<String> = self
                .uids(folder, set)
                .into_iter()
                .filter(|(_, index)| {
                    [
                        ("-IN:INBOX", "\\Inbox"),
                        ("-IN:SENT", "\\Sent"),
                        ("-IN:DRAFTS", "\\Draft"),
                    ]
                    .iter()
                    .all(|(term, label)| {
                        !query.contains(term) || !self.mail[*index].labels.contains(*label)
                    })
                })
                .map(|(uid, _)| format!(" {uid}"))
                .collect();
            *reply += &format!("* SEARCH{}\r\n", found.concat());
        } else if let Some(rest) = upper.strip_prefix("UID FETCH ") {
            let (set, items) = rest.split_once(' ').unwrap();
            let since = items
                .split_once("CHANGEDSINCE ")
                .map_or(0, |(_, n)| n.trim_end_matches(')').parse().unwrap());
            for (uid, index) in self.uids(folder, set) {
                let mail = &self.mail[index];
                if mail.modseq <= since {
                    continue;
                }
                let labels: Vec<String> = mail
                    .labels
                    .iter()
                    .filter(|label| *label != label_of(folder))
                    .map(|label| format!("\"{}\"", label.replace('\\', "\\\\")))
                    .collect();
                let flags: Vec<&str> = mail.flags.iter().map(String::as_str).collect();
                *reply += &format!("* {uid} FETCH (UID {uid} FLAGS ({})", flags.join(" "));
                if items.contains("X-GM-LABELS") {
                    *reply += &format!(" X-GM-LABELS ({})", labels.join(" "));
                }
                if items.contains("BODY") {
                    *reply += &format!(
                        " INTERNALDATE \"24-Dec-2026 09:00:00 +0000\" BODY[] {{{}}}\r\n{}",
                        mail.raw.len(),
                        mail.raw
                    );
                }
                *reply += ")\r\n";
            }
        } else if upper.starts_with("UID MOVE ") {
            let uid = command.split(' ').nth(2).unwrap();
            let target = command.split('"').nth(1).unwrap().to_string();
            let (_, index) = self.uids(folder, uid)[0];
            let from = label_of(folder).to_string();
            match target.as_str() {
                "[Gmail]/All Mail" => self.change(index, &[], &[&from]),
                "[Gmail]/Trash" => self.change(index, &["\\Trash"], &["\\Inbox"]),
                other => self.change(index, &[label_of(other)], &[&from]),
            }
            let new = self.folders[&target].0.iter().find(|row| row.1 == index);
            *reply += &format!("* OK [COPYUID 7 {uid} {}] Moved\r\n", new.unwrap().0);
        } else if upper.starts_with("UID STORE ") && upper.contains("X-GM-LABELS") {
            let uid = command.split(' ').nth(2).unwrap();
            let label = command.split('"').nth(1).unwrap().to_string();
            let (_, index) = self.uids(folder, uid)[0];
            if command.contains("+X") {
                self.change(index, &[&label], &[]);
            } else {
                self.change(index, &[], &[&label]);
            }
        } else if !["LOGIN", "NOOP", "LOGOUT"]
            .iter()
            .any(|c| upper.starts_with(c))
        {
            self.unknown.push(command.into());
            return "BAD unknown".into();
        }
        "OK done".into()
    }
}

fn serve(gmail: Arc<Mutex<Gmail>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let gmail = gmail.clone();
            std::thread::spawn(move || talk(stream.unwrap(), &gmail));
        }
    });
    port
}

fn talk(mut stream: TcpStream, gmail: &Mutex<Gmail>) {
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let mut folder = String::from("INBOX");
    stream.write_all(b"* OK Gimap ready\r\n").unwrap();
    while let Some(Ok(line)) = lines.next() {
        let (tag, command) = line.split_once(' ').unwrap();
        let mut reply = String::new();
        let result = gmail
            .lock()
            .unwrap()
            .answer(&mut folder, command, &mut reply);
        reply += &format!("{tag} {result}\r\n");
        if stream.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

struct Client {
    store: Arc<Store>,
    mail: ICloudMail,
}

impl Client {
    fn new(port: u16) -> Self {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let account = store
            .insert_account("imap", "b@example.test", None, 0)
            .unwrap();
        let imap = ImapConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::Plain,
            username: "b@example.test".into(),
            password: "app password".into(),
            oauth: None,
            trust: Default::default(),
            timeout: Duration::from_secs(10),
            disable_move: false,
        };
        let smtp = SmtpConfig {
            host: "127.0.0.1".into(),
            port: 1,
            username: String::new(),
            password: String::new(),
            security: SmtpSecurity::Plain,
            timeout: Duration::from_secs(1),
            trust: Default::default(),
            oauth: None,
        };
        let mail =
            ICloudMail::with_configs(store.clone(), account, "b@example.test", imap, smtp).unwrap();
        Self { store, mail }
    }

    fn sync(&self) {
        let options = SyncOptions {
            settle_secs: 0,
            ..Default::default()
        };
        self.mail.sync(&options, &mut |_, _| {}).unwrap();
    }

    /// Every stored message as `subject: folder [tags]`.
    fn mail(&self) -> Vec<String> {
        let mut found = Vec::new();
        for folder in self.store.mailboxes().unwrap() {
            if matches!(folder.kind.as_str(), "label" | "tag") {
                continue;
            }
            for row in self.store.imap_rows(folder.id).unwrap() {
                let id = row.message_id;
                let subject = self.store.message(id).unwrap().unwrap().subject.unwrap();
                let tags = self.store.message_tags(&[id]).unwrap();
                let tags: Vec<&str> = tags
                    .values()
                    .flatten()
                    .map(|tag| tag.name.as_str())
                    .collect();
                found.push(format!("{subject}: {} {tags:?}", folder.kind));
            }
        }
        found.sort();
        found
    }

    fn message(&self, subject: &str) -> i64 {
        self.store
            .mailboxes()
            .unwrap()
            .iter()
            .flat_map(|folder| self.store.imap_rows(folder.id).unwrap())
            .map(|row| row.message_id)
            .find(|id| {
                self.store.message(*id).unwrap().unwrap().subject.as_deref() == Some(subject)
            })
            .unwrap()
    }

    fn label(&self, name: &str) -> i64 {
        let rows = self.store.mailboxes().unwrap();
        let row = rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row.kind, "label");
        row.id
    }

    fn triage(&self, subject: &str, action: TriageAction) {
        self.store
            .apply_triage(self.message(subject), &action, subject, 0)
            .unwrap();
    }
}

#[test]
fn a_message_with_labels_is_stored_once() {
    let gmail = Arc::new(Mutex::new(Gmail::default()));
    {
        let mut gmail = gmail.lock().unwrap();
        gmail.add("new", &["\\Inbox", "\\Important", "Work", "Caf&AOk-"]);
        gmail.add("kept", &["Work"]);
        gmail.add("to-myself", &["\\Inbox", "\\Sent"]);
        gmail.add("sent", &["\\Sent", "\\Starred"]);
        gmail.add("gone", &["\\Trash"]);
    }
    let client = Client::new(serve(gmail.clone()));
    client.sync();
    let first = [
        "gone: trash []",
        "kept: archive [\"Work\"]",
        "new: inbox [\"Café\", \"Work\"]",
        "sent: sent []",
        "to-myself: inbox []",
    ];
    assert_eq!(client.mail(), first);
    client.sync();
    assert_eq!(client.mail(), first, "a second pass changes nothing");

    // Another client archives one message, labels another and puts a third back in the Inbox.
    {
        let mut gmail = gmail.lock().unwrap();
        gmail.change(0, &[], &["\\Inbox"]);
        gmail.change(3, &["Work"], &[]);
        gmail.change(1, &["\\Inbox"], &["Work"]);
    }
    client.sync();
    assert_eq!(
        client.mail(),
        [
            "gone: trash []",
            "kept: inbox []",
            "new: archive [\"Café\", \"Work\"]",
            "sent: sent [\"Work\"]",
            "to-myself: inbox []",
        ]
    );
    assert_eq!(gmail.lock().unwrap().unknown, Vec::<String>::new());
}

#[test]
fn archiving_and_labelling_reach_gmail() {
    let gmail = Arc::new(Mutex::new(Gmail::default()));
    {
        let mut gmail = gmail.lock().unwrap();
        gmail.add("archive-me", &["\\Inbox", "Work"]);
        gmail.add("label-me", &["\\Inbox"]);
        gmail.add("file-me", &["\\Inbox"]);
        gmail.add("bin-me", &["Work"]);
    }
    let client = Client::new(serve(gmail.clone()));
    client.sync();

    client.triage("archive-me", TriageAction::Archive);
    client.triage("bin-me", TriageAction::Trash);
    let cafe = client.label("Café");
    client.triage(
        "label-me",
        TriageAction::Tag {
            tag: cafe,
            on: true,
        },
    );
    client.triage(
        "file-me",
        TriageAction::MoveTo {
            target: client.label("Work"),
            source: None,
        },
    );
    client.sync();
    client.sync();
    {
        let gmail = gmail.lock().unwrap();
        assert_eq!(gmail.unknown, Vec::<String>::new());
        assert_eq!(gmail.labels("archive-me"), ["Work"]);
        assert_eq!(gmail.labels("label-me"), ["Caf&AOk-", "\\Inbox"]);
        assert_eq!(gmail.labels("file-me"), ["Work"]);
        assert!(gmail.labels("bin-me").contains(&"\\Trash".to_string()));
    }
    assert_eq!(
        client.mail(),
        [
            "archive-me: archive [\"Work\"]",
            "bin-me: trash [\"Work\"]",
            "file-me: archive [\"Work\"]",
            "label-me: inbox [\"Café\"]",
        ]
    );
}
