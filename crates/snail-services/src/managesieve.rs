//! ManageSieve (RFC 5804, backlogv2 S7.10): put an account's filters on its mail server and take
//! them off again. Snail keeps one script of its own there. A server runs only one script at a
//! time, so another one that is running is only replaced when the person says so, and it is
//! switched on again when Snail's is removed.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use snail_core::sieve::{Names, SCRIPT_NAME, script};
use snail_core::store::Store;

use crate::auth::AccountStore;
use crate::imap::session::{ImapConfig, ImapStream, secure, with_timeout};
use crate::imap_account::{Preset, Settings};
use crate::mailboxes::display_imap_name;

const PORT: u16 = 4190;
const MAX_LINE: u64 = 64 * 1024;
const MAX_SCRIPT: usize = 1024 * 1024;

/// What Snail last put on the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    script: String,
    /// The script that was running before.
    previous: Option<String>,
    /// The filters it was made from, written for a server that can do everything.
    rules: String,
    included: usize,
    left_out: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    Done {
        included: usize,
        left_out: usize,
    },
    /// This script is running and was not made by this copy of Snail. Nothing was changed.
    InTheWay(String),
}

/// Whether the account's filters are on its server, and if so whether they are the current ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Unavailable,
    Off,
    /// The first `included` run there; the server cannot do the one after them.
    Current {
        included: usize,
        left_out: usize,
    },
    Changed,
}

fn saved(store: &Store, account: i64) -> Result<Option<Saved>> {
    store
        .sieve_state(account)?
        .map(|json| serde_json::from_str(&json).context("Read the saved server filters"))
        .transpose()
}

fn names(store: &Store, account: i64) -> Result<Names> {
    let mut names = Names::default();
    for folder in store
        .mailboxes()?
        .into_iter()
        .filter(|folder| folder.account_id == account)
    {
        let name = display_imap_name(&folder.name);
        match folder.kind.as_str() {
            "tag" => continue,
            "archive" => names.archive = Some(name.clone()),
            "trash" => names.trash = Some(name.clone()),
            _ => {}
        }
        names.folders.insert(folder.id, name);
    }
    names.tags = store
        .tags(account)?
        .into_iter()
        .map(|tag| (tag.id, tag.key))
        .collect();
    Ok(names)
}

fn made(
    store: &Store,
    account: i64,
    can: impl Fn(&str) -> bool,
) -> Result<snail_core::sieve::Script> {
    let filters: Vec<_> = store
        .mail_filters()?
        .into_iter()
        .filter(|filter| filter.account == account)
        .collect();
    Ok(script(&filters, &names(store, account)?, can))
}

pub fn state(store: &Store, account: i64) -> State {
    let offered =
        Settings::load(store, account).is_ok_and(|settings| settings.preset == Preset::Other);
    if !offered {
        return State::Unavailable;
    }
    match saved(store, account) {
        Ok(None) => State::Off,
        Ok(Some(saved))
            if made(store, account, |_| true).is_ok_and(|now| now.text == saved.rules) =>
        {
            State::Current {
                included: saved.included,
                left_out: saved.left_out,
            }
        }
        _ => State::Changed,
    }
}

fn config(store: &Store, accounts: &AccountStore, account: i64) -> Result<ImapConfig> {
    let row = store
        .accounts()?
        .into_iter()
        .find(|row| row.id == account)
        .context("This account is no longer connected.")?;
    let settings = Settings::load(store, account)?;
    ensure!(
        settings.preset == Preset::Other,
        "This provider does not take filters from other programs."
    );
    let password = accounts
        .imap_secret(&row.kind, &row.address)?
        .context("The password for this account is not in the keychain. Reconnect it first.")?;
    let (mut config, _) = settings.protocol_configs(&password, None)?;
    config.port = PORT;
    Ok(config)
}

fn run<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(work)
}

/// Put the filters on the server and switch them on. `replace` allows switching off a script that
/// Snail did not make.
pub fn send(
    store: &Arc<Store>,
    accounts: &AccountStore,
    account: i64,
    replace: bool,
) -> Result<Sent> {
    let config = config(store, accounts, account)?;
    send_with(store, &config, account, replace)
}

pub fn send_with(store: &Store, config: &ImapConfig, account: i64, replace: bool) -> Result<Sent> {
    let before = saved(store, account)?;
    let (sent, now) = run(async {
        let mut client = Client::open(config).await?;
        let scripts = client.scripts().await?;
        let active = scripts
            .iter()
            .find(|(_, active)| *active)
            .map(|(name, _)| name.clone());
        let ours = scripts.iter().any(|(name, _)| name == SCRIPT_NAME);
        let known = match (&before, ours) {
            // Another computer, or a person, may have written this one.
            (Some(before), true) => client.script(SCRIPT_NAME).await? == before.script,
            (None, true) => false,
            (_, false) => true,
        };
        let stranger = active.clone().filter(|name| name != SCRIPT_NAME);
        if !replace {
            if let Some(name) = stranger {
                return Ok((Sent::InTheWay(name), None));
            }
            if !known {
                return Ok((Sent::InTheWay(SCRIPT_NAME.into()), None));
            }
        }
        let script = made(store, account, |extension| client.can(extension))?;
        client.put(SCRIPT_NAME, &script.text).await?;
        client.activate(SCRIPT_NAME).await?;
        client.close().await;
        let now = Saved {
            script: script.text,
            previous: stranger.or_else(|| before.and_then(|before| before.previous)),
            rules: made(store, account, |_| true)?.text,
            included: script.included,
            left_out: script.left_out,
        };
        Ok((
            Sent::Done {
                included: script.included,
                left_out: script.left_out,
            },
            Some(now),
        ))
    })?;
    if let Some(now) = now {
        store.set_sieve_state(account, Some(&serde_json::to_string(&now)?))?;
    }
    Ok(sent)
}

/// Take Snail's script off the server, and switch on the one that ran before it.
pub fn remove(store: &Arc<Store>, accounts: &AccountStore, account: i64) -> Result<()> {
    let config = config(store, accounts, account)?;
    remove_with(store, &config, account)
}

pub fn remove_with(store: &Store, config: &ImapConfig, account: i64) -> Result<()> {
    let previous = saved(store, account)
        .ok()
        .flatten()
        .and_then(|saved| saved.previous);
    run(async {
        let mut client = Client::open(config).await?;
        let scripts = client.scripts().await?;
        if let Some((_, active)) = scripts.iter().find(|(name, _)| name == SCRIPT_NAME) {
            if *active {
                let next = previous
                    .filter(|previous| scripts.iter().any(|(name, _)| name == previous))
                    .unwrap_or_default();
                client.activate(&next).await?;
            }
            client
                .command(&format!("DELETESCRIPT {}", quote(SCRIPT_NAME)?))
                .await?;
        }
        client.close().await;
        Ok(())
    })?;
    store.set_sieve_state(account, None)
}

/// Script names are checked, so that one from a server cannot carry a second command back to it.
fn quote(name: &str) -> Result<String> {
    ensure!(
        name.len() <= 512 && !name.contains(char::is_control),
        "The server has a script with an unusable name."
    );
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Text(String),
    Word(String),
}

struct Client {
    stream: BufReader<ImapStream>,
    capabilities: HashMap<String, String>,
    timeout: std::time::Duration,
}

impl Client {
    async fn open(config: &ImapConfig) -> Result<Self> {
        let timeout = config.timeout;
        let tcp = with_timeout(
            timeout,
            crate::tcp::connect(&config.host, config.port),
            "connect",
        )
        .await?
        .map_err(|error| {
            anyhow!(error).context(format!(
                "{} does not take filters. It has no ManageSieve service on port {}.",
                config.host, config.port
            ))
        })?;
        let mut client = Self {
            stream: BufReader::new(ImapStream::Plain(tcp)),
            capabilities: HashMap::new(),
            timeout,
        };
        client.read_capabilities().await?;
        client.command("STARTTLS").await.context(
            "The filter service did not start an encrypted connection, so no password was sent",
        )?;
        // Anything already received came before encryption and must not be believed.
        ensure!(
            client.stream.buffer().is_empty(),
            "The filter service sent data ahead of encryption."
        );
        let ImapStream::Plain(tcp) = client.stream.into_inner() else {
            bail!("The connection was already encrypted.");
        };
        client = Self {
            stream: BufReader::new(secure(config, tcp).await?),
            capabilities: HashMap::new(),
            timeout,
        };
        client.read_capabilities().await?;
        ensure!(
            client.capabilities.get("SASL").is_some_and(|ways| ways
                .split_whitespace()
                .any(|way| way.eq_ignore_ascii_case("PLAIN"))),
            "The filter service does not accept a password sign-in."
        );
        let secret = base64::engine::general_purpose::STANDARD
            .encode(format!("\0{}\0{}", config.username, config.password));
        client
            .command(&format!("AUTHENTICATE \"PLAIN\" \"{secret}\""))
            .await
            .context("The filter service refused the account’s password")?;
        Ok(client)
    }

    fn can(&self, extension: &str) -> bool {
        self.capabilities.get("SIEVE").is_some_and(|all| {
            all.split_whitespace()
                .any(|one| one.eq_ignore_ascii_case(extension))
        })
    }

    async fn read_capabilities(&mut self) -> Result<()> {
        for line in self.response().await? {
            if let [Token::Text(name), rest @ ..] = line.as_slice() {
                let value = match rest {
                    [Token::Text(value), ..] => value.clone(),
                    _ => String::new(),
                };
                self.capabilities.insert(name.to_ascii_uppercase(), value);
            }
        }
        Ok(())
    }

    async fn scripts(&mut self) -> Result<Vec<(String, bool)>> {
        Ok(self
            .command("LISTSCRIPTS")
            .await?
            .into_iter()
            .filter_map(|line| match line.as_slice() {
                [Token::Text(name)] => Some((name.clone(), false)),
                [Token::Text(name), Token::Word(word)] => {
                    Some((name.clone(), word.eq_ignore_ascii_case("ACTIVE")))
                }
                _ => None,
            })
            .collect())
    }

    async fn script(&mut self, name: &str) -> Result<String> {
        let lines = self.command(&format!("GETSCRIPT {}", quote(name)?)).await?;
        match lines.into_iter().flatten().next() {
            Some(Token::Text(text)) => Ok(text),
            _ => bail!("The server did not return the script."),
        }
    }

    async fn put(&mut self, name: &str, text: &str) -> Result<()> {
        let head = format!("PUTSCRIPT {} {{{}+}}\r\n", quote(name)?, text.len());
        self.command(&format!("{head}{text}"))
            .await
            .context("The server did not accept the filters")?;
        Ok(())
    }

    async fn activate(&mut self, name: &str) -> Result<()> {
        self.command(&format!("SETACTIVE {}", quote(name)?)).await?;
        Ok(())
    }

    async fn close(mut self) {
        let _ = self.command("LOGOUT").await;
    }

    async fn command(&mut self, command: &str) -> Result<Vec<Vec<Token>>> {
        let timeout = self.timeout;
        with_timeout(
            timeout,
            async {
                self.stream.write_all(command.as_bytes()).await?;
                self.stream.write_all(b"\r\n").await?;
                self.stream.flush().await
            },
            "write",
        )
        .await??;
        self.response().await
    }

    /// The lines up to `OK`. `NO` and `BYE` are errors, with what the server said.
    async fn response(&mut self) -> Result<Vec<Vec<Token>>> {
        let timeout = self.timeout;
        with_timeout(timeout, self.read_response(), "answer").await?
    }

    async fn read_response(&mut self) -> Result<Vec<Vec<Token>>> {
        let mut lines = Vec::new();
        loop {
            let line = self.read_line().await?;
            ensure!(lines.len() < 10_000, "The filter service sent too much.");
            match line.first() {
                Some(Token::Word(word)) if word.eq_ignore_ascii_case("OK") => return Ok(lines),
                Some(Token::Word(word))
                    if word.eq_ignore_ascii_case("NO") || word.eq_ignore_ascii_case("BYE") =>
                {
                    let said = line
                        .iter()
                        .rev()
                        .find_map(|token| match token {
                            Token::Text(text) => Some(text.trim().replace(['\r', '\n'], " ")),
                            Token::Word(_) => None,
                        })
                        .filter(|text| !text.is_empty())
                        .unwrap_or_else(|| "The filter service refused.".into());
                    bail!("{}", said.chars().take(400).collect::<String>());
                }
                Some(_) => lines.push(line),
                None => {}
            }
        }
    }

    async fn read_line(&mut self) -> Result<Vec<Token>> {
        let mut tokens = Vec::new();
        loop {
            let mut raw = Vec::new();
            (&mut self.stream)
                .take(MAX_LINE)
                .read_until(b'\n', &mut raw)
                .await?;
            ensure!(
                raw.ends_with(b"\n"),
                "The filter service closed the connection."
            );
            let text = String::from_utf8_lossy(&raw);
            let Some(length) = tokenize(text.trim_end(), &mut tokens) else {
                return Ok(tokens);
            };
            ensure!(
                length <= MAX_SCRIPT,
                "The script on the server is too large."
            );
            let mut literal = vec![0; length];
            self.stream.read_exact(&mut literal).await?;
            tokens.push(Token::Text(String::from_utf8_lossy(&literal).into_owned()));
        }
    }
}

/// Split one line. A line that ends in `{n}` continues with that many bytes, returned here.
fn tokenize(line: &str, tokens: &mut Vec<Token>) -> Option<usize> {
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '(' | ')' => {}
            '"' => {
                let mut text = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => text.extend(chars.next()),
                        c => text.push(c),
                    }
                }
                tokens.push(Token::Text(text));
            }
            '{' => {
                let rest: String = chars.by_ref().collect();
                return rest
                    .trim_end_matches('}')
                    .trim_end_matches('+')
                    .parse()
                    .ok();
            }
            c => {
                let mut word = String::from(c);
                while let Some(c) = chars.next_if(|c| !matches!(c, ' ' | '(' | ')')) {
                    word.push(c);
                }
                tokens.push(Token::Word(word));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs the Dovecot test server: scripts/imap-test/run.sh"]
    fn a_script_someone_else_wrote_is_asked_about_and_comes_back() {
        let store = Store::open_in_memory().unwrap();
        let account = store.insert_account("imap", "a@b.test", None, 0).unwrap();
        let config = ImapConfig {
            host: "127.0.0.1".into(),
            port: std::env::var("SNAIL_SIEVE_TEST_PORT")
                .map_or(14190, |port| port.parse().unwrap()),
            security: crate::imap::session::Security::TlsAcceptInvalid,
            username: format!("own-{:x}", rand::random::<u64>()),
            password: "test".into(),
            oauth: None,
            trust: Default::default(),
            timeout: std::time::Duration::from_secs(10),
            disable_move: false,
        };
        let theirs = "keep; # é\r\n";
        let scripts = || {
            run(async {
                let mut client = Client::open(&config).await?;
                let scripts = client.scripts().await?;
                assert_eq!(client.script("my \"rules\"").await?, theirs);
                Ok(scripts)
            })
            .unwrap()
        };
        run(async {
            let mut client = Client::open(&config).await?;
            client.put("my \"rules\"", theirs).await?;
            client.activate("my \"rules\"").await
        })
        .unwrap();

        let name = "my \"rules\"".to_string();
        assert_eq!(
            send_with(&store, &config, account, false).unwrap(),
            Sent::InTheWay(name.clone())
        );
        assert_eq!(scripts(), [(name.clone(), true)]);
        for replace in [true, false] {
            let sent = send_with(&store, &config, account, replace).unwrap();
            assert!(matches!(sent, Sent::Done { .. }));
        }
        assert!(scripts().contains(&(name.clone(), false)));
        assert!(scripts().contains(&(SCRIPT_NAME.into(), true)));
        remove_with(&store, &config, account).unwrap();
        assert_eq!(scripts(), [(name, true)]);
    }

    #[test]
    fn answers_are_split_into_strings_and_words() {
        let mut tokens = Vec::new();
        assert_eq!(tokenize(r#""a \"b\" c" ACTIVE"#, &mut tokens), None);
        assert_eq!(
            tokens,
            [
                Token::Text("a \"b\" c".into()),
                Token::Word("ACTIVE".into())
            ]
        );
        tokens.clear();
        assert_eq!(tokenize("NO (QUOTA/MAXSIZE) {12}", &mut tokens), Some(12));
        assert_eq!(tokens.len(), 2);
        assert!(quote("a\r\nLOGOUT").is_err());
        assert_eq!(quote("a\"b").unwrap(), "\"a\\\"b\"");
    }
}
