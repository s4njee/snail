//! Mail, sending and web requests through a SOCKS5 proxy (backlogv2 S7.9). The proxy here answers
//! for servers whose names exist nowhere, so a connection that went around it could not succeed.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use snail_core::proxy::{ProxyMode, ProxySettings, apply};
use snail_services::imap::session::{Connection, ConnectionBudget, ImapConfig, Security};
use snail_services::pinned_tls::Trust;
use snail_services::smtp::{self, SmtpConfig, SmtpSecurity};

type Asked = Arc<Mutex<Vec<String>>>;

fn proxy() -> (u16, Asked) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Asked::default();
    let seen = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = seen.clone();
            std::thread::spawn(move || serve(stream, &seen));
        }
    });
    (port, asked)
}

fn serve(mut stream: TcpStream, asked: &Asked) -> Option<()> {
    let mut head = [0; 2];
    stream.read_exact(&mut head).ok()?;
    let mut methods = vec![0; head[1] as usize];
    stream.read_exact(&mut methods).ok()?;
    stream.write_all(&[5, 0]).ok()?;
    let mut request = [0; 5];
    stream.read_exact(&mut request).ok()?;
    // 3 is a name. Anything else means Snail looked the name up itself.
    assert_eq!(request[3], 3, "the proxy was given an address, not a name");
    let mut rest = vec![0; request[4] as usize + 2];
    stream.read_exact(&mut rest).ok()?;
    let port = u16::from_be_bytes([rest[rest.len() - 2], rest[rest.len() - 1]]);
    let name = String::from_utf8_lossy(&rest[..rest.len() - 2]).into_owned();
    asked.lock().unwrap().push(format!("{name}:{port}"));
    if name == "gone.example" {
        stream.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).ok()?;
        return None;
    }
    stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).ok()?;
    let mut lines = BufReader::new(stream.try_clone().ok()?).lines();
    match port {
        143 => {
            stream.write_all(b"* OK ready\r\n").ok()?;
            while let Some(Ok(line)) = lines.next() {
                let (tag, command) = line.split_once(' ')?;
                if command.to_ascii_uppercase().starts_with("CAPABILITY") {
                    stream.write_all(b"* CAPABILITY IMAP4rev1\r\n").ok()?;
                }
                write!(stream, "{tag} OK done\r\n").ok()?;
            }
        }
        25 => {
            stream.write_all(b"220 ready\r\n").ok()?;
            while let Some(Ok(line)) = lines.next() {
                let reply: &[u8] = match line.split(' ').next()? {
                    "EHLO" => b"250-here\r\n250 AUTH PLAIN\r\n",
                    "AUTH" => b"235 welcome\r\n",
                    _ => b"250 fine\r\n",
                };
                stream.write_all(reply).ok()?;
            }
        }
        _ => {
            while lines.next()?.ok()?.trim() != "" {}
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi")
                .ok()?;
        }
    }
    Some(())
}

fn imap(host: &str) -> ImapConfig {
    ImapConfig {
        host: host.into(),
        port: 143,
        security: Security::Plain,
        username: "me".into(),
        password: "test".into(),
        oauth: None,
        trust: Trust::System,
        timeout: Duration::from_secs(5),
        disable_move: false,
    }
}

// One test, because the choice of proxy belongs to the whole process.
#[test]
fn everything_goes_through_the_chosen_proxy_or_nowhere() {
    let (port, asked) = proxy();
    let use_proxy = |socks: String| {
        apply(&ProxySettings {
            mode: ProxyMode::Socks,
            socks,
        })
    };
    use_proxy(format!("127.0.0.1:{port}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let open = |host: &str| {
        let budget = ConnectionBudget::new(2);
        runtime.block_on(async { Connection::open(&imap(host), &budget).await.map(|_| ()) })
    };

    open("imap.example").unwrap();
    let refused = open("gone.example").unwrap_err().to_string();
    assert!(refused.contains("proxy could not reach"), "{refused}");
    let sending = SmtpConfig {
        host: "smtp.example".into(),
        port: 25,
        security: SmtpSecurity::Plain,
        username: "me".into(),
        password: "test".into(),
        oauth: None,
        trust: Trust::System,
        timeout: Duration::from_secs(5),
    };
    runtime.block_on(smtp::probe(&sending)).unwrap();
    let get = |client: reqwest::blocking::ClientBuilder, url: &str| {
        client
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(url)
            .send()
            .and_then(|response| response.text())
    };
    use snail_core::proxy::{http, http_for_mail_content};
    assert_eq!(get(http(), "http://web.example/").unwrap(), "hi");
    assert_eq!(
        get(http_for_mail_content(), "http://image.example/").unwrap(),
        "hi"
    );
    assert_eq!(
        *asked.lock().unwrap(),
        [
            "imap.example:143",
            "gone.example:143",
            "smtp.example:25",
            "web.example:80",
            "image.example:80"
        ]
    );

    // An address that cannot be used stops everything instead of going direct.
    use_proxy("not an address".into());
    let stopped = open("imap.example").unwrap_err().to_string();
    assert!(stopped.contains("not usable"), "{stopped}");
    assert!(get(http(), "http://web.example/").is_err());
    assert_eq!(asked.lock().unwrap().len(), 5);
}

/// A client built any other way would quietly go around the proxy.
#[test]
fn every_web_client_starts_from_the_proxy_settings() {
    fn sources(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|kind| kind == "rs") {
                found.push(path);
            }
        }
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for name in ["snail", "snail-core", "snail-services", "snail-ui"] {
        sources(&crates.join(name).join("src"), &mut files);
    }
    for file in files {
        if file.ends_with("snail-core/src/proxy.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap();
        let shipped = source.split("#[cfg(test)]\nmod ").next().unwrap();
        for direct in ["Client::builder()", "Client::new()", "blocking::get("] {
            assert!(
                !shipped.contains(direct),
                "{} uses {direct}",
                file.display()
            );
        }
    }
}
