//! Servers with a certificate of their own (backlogv2 S2.5): nothing is sent to them until the
//! user trusts the certificate, and then only that certificate is accepted.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::ssl::{SslAcceptor, SslMethod};
use openssl::x509::{X509, X509NameBuilder};
use snail_core::store::Store;
use snail_services::auth::AccountStore;
use snail_services::imap_account::{self, MailServers, Preset, Settings, TlsMode};
use snail_services::pinned_tls::UntrustedCertificate;
use snail_services::{caldav_account, secrets::MemoryStore};

type Identity = (X509, PKey<Private>);

fn identity(serial: u32) -> Identity {
    let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "mail.home.test").unwrap();
    let name = name.build();
    let mut builder = X509::builder().unwrap();
    builder.set_version(2).unwrap();
    let serial = BigNum::from_u32(serial).unwrap().to_asn1_integer().unwrap();
    builder.set_serial_number(&serial).unwrap();
    builder.set_subject_name(&name).unwrap();
    builder.set_issuer_name(&name).unwrap();
    builder.set_pubkey(&key).unwrap();
    builder
        .set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    builder
        .set_not_after(&Asn1Time::days_from_now(30).unwrap())
        .unwrap();
    builder.sign(&key, MessageDigest::sha256()).unwrap();
    (builder.build(), key)
}

#[derive(Clone)]
struct Server {
    identity: Arc<Mutex<Identity>>,
    /// Every line received over TLS.
    heard: Arc<Mutex<Vec<String>>>,
    port: u16,
}

impl Server {
    /// `before` runs on the plain connection (STARTTLS), `after` inside TLS.
    fn start(
        identity: Identity,
        before: fn(&mut TcpStream),
        greeting: &'static str,
        answer: fn(&str) -> String,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Self {
            identity: Arc::new(Mutex::new(identity)),
            heard: Arc::default(),
            port: listener.local_addr().unwrap().port(),
        };
        let shared = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                before(&mut stream);
                let acceptor = {
                    let identity = shared.identity.lock().unwrap();
                    let mut acceptor =
                        SslAcceptor::mozilla_intermediate(SslMethod::tls_server()).unwrap();
                    acceptor.set_certificate(&identity.0).unwrap();
                    acceptor.set_private_key(&identity.1).unwrap();
                    acceptor.build()
                };
                // A client that refuses the certificate ends the handshake here.
                let Ok(tls) = acceptor.accept(stream) else {
                    continue;
                };
                let mut tls = BufReader::new(tls);
                let _ = tls.get_mut().write_all(greeting.as_bytes());
                let mut line = String::new();
                while tls.read_line(&mut line).is_ok_and(|read| read > 0) {
                    shared.heard.lock().unwrap().push(line.trim_end().into());
                    if tls.get_mut().write_all(answer(&line).as_bytes()).is_err() {
                        break;
                    }
                    line.clear();
                }
            }
        });
        server
    }

    fn heard(&self) -> usize {
        self.heard.lock().unwrap().len()
    }
}

fn imap_answer(line: &str) -> String {
    let (tag, command) = line.trim_end().split_once(' ').unwrap_or((line, ""));
    let untagged = match command.split(' ').next().unwrap_or_default() {
        "CAPABILITY" => "* CAPABILITY IMAP4rev1\r\n",
        "LIST" => "* LIST (\\HasNoChildren) \"/\" INBOX\r\n",
        _ => "",
    };
    format!("{untagged}{tag} OK done\r\n")
}

/// The plain part of an SMTP conversation, up to the answer to STARTTLS.
fn smtp_starttls(stream: &mut TcpStream) {
    let _ = stream.write_all(b"220 mail.home.test\r\n");
    let mut byte = [0];
    let mut line = Vec::new();
    while stream.read(&mut byte).is_ok_and(|read| read == 1) {
        line.push(byte[0]);
        if byte[0] != b'\n' {
            continue;
        }
        if line.starts_with(b"STARTTLS") {
            let _ = stream.write_all(b"220 go ahead\r\n");
            return;
        }
        let _ = stream.write_all(b"250-mail.home.test\r\n250 STARTTLS\r\n");
        line.clear();
    }
}

fn smtp_answer(line: &str) -> String {
    match line.split_whitespace().next().unwrap_or_default() {
        "EHLO" => "250-mail.home.test\r\n250 AUTH PLAIN\r\n",
        "AUTH" => "235 welcome\r\n",
        _ => "221 bye\r\n",
    }
    .into()
}

fn accounts() -> (Arc<Store>, AccountStore) {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let accounts = AccountStore::new(store.clone(), Arc::new(MemoryStore::new()));
    (store, accounts)
}

fn untrusted<T>(result: anyhow::Result<T>) -> UntrustedCertificate {
    let error = result
        .err()
        .expect("an unknown certificate must stop the connection");
    error
        .downcast_ref::<UntrustedCertificate>()
        .unwrap_or_else(|| panic!("{error:#}"))
        .clone()
}

#[test]
fn a_mail_server_is_trusted_by_fingerprint_and_only_with_that_certificate() {
    let first = identity(1);
    let imap = Server::start(first.clone(), |_| {}, "* OK ready\r\n", imap_answer);
    let smtp = Server::start(first.clone(), smtp_starttls, "", smtp_answer);
    let (store, accounts) = accounts();
    let address = "me@home.test";
    let mut settings = Settings {
        preset: Preset::Other,
        servers: MailServers::new(
            address,
            ("localhost", imap.port, TlsMode::Implicit),
            ("localhost", smtp.port, TlsMode::StartTls),
        ),
        bridge_certificate: None,
        microsoft_client_id: None,
        trusted: Vec::new(),
    };
    let cancel = AtomicBool::new(false);
    let connect = |settings: &Settings, reconnect| {
        imap_account::connect(
            &accounts,
            address,
            settings.clone(),
            "secret",
            reconnect,
            &cancel,
            1,
        )
    };

    let found = untrusted(connect(&settings, None));
    let printed = first.0.digest(MessageDigest::sha256()).unwrap();
    let printed: Vec<_> = printed.iter().map(|byte| format!("{byte:02X}")).collect();
    assert_eq!(found.certificate.fingerprint(), printed.join(":"));
    assert_eq!(found.certificate.port, imap.port);
    assert!(!found.changed);
    assert_eq!(
        imap.heard(),
        0,
        "nothing is sent to a server nobody trusted"
    );
    assert!(store.accounts().unwrap().is_empty());

    // The sending server has the same certificate on the same machine, so it does not ask again.
    settings.trusted.push(found.certificate);
    let connected = connect(&settings, None).unwrap();
    let saved = Settings::load(&store, connected.id).unwrap();
    assert_eq!(saved.trusted.len(), 2);

    // A new certificate stops both syncing and reconnecting until the user looks at it.
    let second = identity(2);
    *imap.identity.lock().unwrap() = second.clone();
    let heard = imap.heard();
    let row = store.account_by_address("imap", address).unwrap().unwrap();
    let accounts_ref = &accounts;
    let changed = untrusted(imap_account::connect(
        accounts_ref,
        address,
        saved,
        "secret",
        Some(row.id),
        &cancel,
        2,
    ));
    assert!(changed.changed);
    assert_eq!(imap.heard(), heard);

    // A provider with a public certificate never gets the offer.
    settings.preset = Preset::Fastmail;
    settings.trusted.clear();
    let error = connect(&settings, Some(row.id)).err().unwrap();
    assert!(error.downcast_ref::<UntrustedCertificate>().is_none());
    assert!(!cancel.load(Ordering::Relaxed));
}

#[test]
fn a_calendar_server_is_trusted_the_same_way() {
    let server = Server::start(
        identity(3),
        |_| {},
        "",
        |line| {
            if line == "\r\n" {
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
            } else {
                String::new()
            }
        },
    );
    let (_, accounts) = accounts();
    let address = format!("https://localhost:{}/", server.port);
    let connect = |trust| caldav_account::connect(&accounts, &address, "me", "secret", trust, 1);

    let found = untrusted(connect(None));
    assert_eq!(server.heard(), 0);
    // The server is reached now, and refuses the password.
    let error = connect(Some(found.certificate.clone())).unwrap_err();
    assert!(error.to_string().contains("refused"), "{error:#}");

    *server.identity.lock().unwrap() = identity(4);
    let changed = untrusted(connect(Some(found.certificate)));
    assert!(changed.changed);
}
