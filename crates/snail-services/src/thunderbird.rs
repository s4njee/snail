//! Reading a Thunderbird profile (backlogv2 S6.1, S6.4): its accounts, addresses and signatures,
//! filters and address books. Nothing in the profile is changed, and passwords are left alone.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use snail_core::contacts::Contact;
use snail_core::filters::{FilterPlace, MailFilter};
use snail_core::store::{MailboxRow, Store};

use crate::imap_account::{Endpoint, MailServers, TlsMode};
use crate::mailboxes::display_imap_name;

#[derive(Clone, Debug)]
pub struct Profile {
    pub folder: PathBuf,
    pub accounts: Vec<Account>,
    /// The Local Folders account's mail, when it has any.
    pub local_folders: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Imap,
    Pop,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub address: String,
    pub kind: Kind,
    pub servers: Option<MailServers>,
    /// Signed in through the provider's own page instead of with a password.
    pub oauth: bool,
    pub identities: Vec<Identity>,
    rules: Option<PathBuf>,
    /// Where a POP account keeps its mail, which exists nowhere else.
    pub mail: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub address: String,
    pub name: String,
    pub reply_to: String,
    pub signature: String,
}

/// Where Thunderbird keeps its profiles on this system, the usual place first.
fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(target_os = "macos") {
        roots.extend(dirs::home_dir().map(|home| home.join("Library/Thunderbird")));
    } else if cfg!(windows) {
        roots.extend(dirs::config_dir().map(|roaming| roaming.join("Thunderbird")));
    } else if let Some(home) = dirs::home_dir() {
        roots.extend([
            home.join(".thunderbird"),
            home.join("snap/thunderbird/common/.thunderbird"),
            home.join(".var/app/org.mozilla.Thunderbird/.thunderbird"),
        ]);
    }
    roots
}

/// The profile Thunderbird opens, if it has been used here.
pub fn default_profile() -> Option<PathBuf> {
    roots().iter().find_map(|root| profile_in(root))
}

fn profile_in(root: &Path) -> Option<PathBuf> {
    let ini = std::fs::read_to_string(root.join("profiles.ini")).ok()?;
    let mut sections: Vec<(String, HashMap<String, String>)> = Vec::new();
    for line in ini.lines().map(str::trim) {
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            sections.push((name.to_owned(), HashMap::new()));
        } else if let Some((key, value)) = line.split_once('=')
            && let Some((_, values)) = sections.last_mut()
        {
            values.insert(key.to_owned(), value.to_owned());
        }
    }
    let used = |folder: PathBuf| folder.join("prefs.js").is_file().then_some(folder);
    // Each installation names the profile it opens; before Thunderbird 68 one was marked default.
    let installed = sections
        .iter()
        .filter(|(name, _)| name.starts_with("Install"))
        .filter_map(|(_, values)| values.get("Default"))
        .map(|path| root.join(path));
    let profiles = |marked: bool| {
        sections
            .iter()
            .filter(move |(name, values)| {
                name.starts_with("Profile")
                    && (!marked || values.get("Default").is_some_and(|value| value == "1"))
            })
            .filter_map(|(_, values)| values.get("Path"))
            .map(|path| root.join(path))
    };
    installed
        .chain(profiles(true))
        .chain(profiles(false))
        .find_map(used)
}

type Prefs = HashMap<String, String>;

/// `user_pref("name", value);` lines, with the value as text.
fn parse_prefs(text: &str) -> Prefs {
    text.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("user_pref(")?;
            let (key, value) = rest.strip_suffix(");")?.split_once("\",")?;
            let value = value.trim();
            let value = if value.starts_with('"') {
                serde_json::from_str(value).ok()?
            } else {
                value.to_owned()
            };
            Some((key.trim().strip_prefix('"')?.to_owned(), value))
        })
        .collect()
}

/// A folder named in the profile. `rel` is relative to the profile, which survives a move to
/// another computer; the absolute path is what old profiles have.
fn directory(profile: &Path, prefs: &Prefs, server: &str) -> Option<PathBuf> {
    let get = |key: &str| prefs.get(&format!("mail.server.{server}.{key}"));
    if let Some(inside) = get("directory-rel").and_then(|rel| rel.strip_prefix("[ProfD]")) {
        let inside = Path::new(inside);
        if inside
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Some(profile.join(inside));
        }
    }
    get("directory").map(PathBuf::from)
}

pub fn read(folder: &Path) -> Result<Profile> {
    let text = std::fs::read(folder.join("prefs.js"))
        .context("That folder has no Thunderbird profile in it.")?;
    let prefs = parse_prefs(&String::from_utf8_lossy(&text));
    let list = |key: String| -> Vec<&str> {
        prefs
            .get(&key)
            .map(|value| value.split(',').map(str::trim).collect())
            .unwrap_or_default()
    };
    let mut profile = Profile {
        folder: folder.to_owned(),
        accounts: Vec::new(),
        local_folders: None,
    };
    for account in list("mail.accountmanager.accounts".into()) {
        let Some(server) = prefs.get(&format!("mail.account.{account}.server")) else {
            continue;
        };
        let get = |key: &str| {
            prefs
                .get(&format!("mail.server.{server}.{key}"))
                .map(String::as_str)
                .filter(|value| !value.is_empty())
        };
        let mail = directory(folder, &prefs, server).filter(|path| path.is_dir());
        let kind = match get("type") {
            Some("imap") => Kind::Imap,
            Some("pop3") => Kind::Pop,
            Some("none") => {
                profile.local_folders = mail;
                continue;
            }
            _ => continue,
        };
        let ids = list(format!("mail.account.{account}.identities"));
        let identities: Vec<Identity> = ids
            .iter()
            .filter_map(|id| read_identity(&prefs, id))
            .collect();
        let Some(address) = identities.first().map(|identity| identity.address.clone()) else {
            continue;
        };
        let smtp = ids
            .iter()
            .find_map(|id| prefs.get(&format!("mail.identity.{id}.smtpServer")))
            .or_else(|| prefs.get("mail.smtp.defaultserver"));
        profile.accounts.push(Account {
            servers: (kind == Kind::Imap)
                .then(|| servers(&prefs, server, smtp?, &address))
                .flatten(),
            address,
            kind,
            oauth: get("authMethod") == Some("10"),
            identities,
            rules: mail
                .as_ref()
                .map(|folder| folder.join("msgFilterRules.dat"))
                .filter(|path| path.is_file()),
            mail: mail.filter(|_| kind == Kind::Pop),
        });
    }
    Ok(profile)
}

fn servers(prefs: &Prefs, server: &str, smtp: &str, address: &str) -> Option<MailServers> {
    let endpoint = |prefix: String, names: [&str; 3], security: Option<TlsMode>, port: u16| {
        let get = |key: &str| {
            prefs
                .get(&format!("{prefix}.{key}"))
                .filter(|value| !value.is_empty())
        };
        Some(Endpoint {
            // `real…` holds what was changed after the account was made.
            host: get(names[0]).or_else(|| get("hostname"))?.clone(),
            username: get(names[1])
                .or_else(|| get(names[2]))
                .map_or(address, String::as_str)
                .to_owned(),
            port: get("port")
                .and_then(|port| port.parse().ok())
                .unwrap_or(port),
            // Unencrypted connections are not carried over: Snail has none.
            security: security.unwrap_or(TlsMode::StartTls),
        })
    };
    let mode = |key: String| match prefs.get(&key).map(String::as_str) {
        Some("3") => Some(TlsMode::Implicit),
        _ => None,
    };
    let imap = mode(format!("mail.server.{server}.socketType"));
    let out = mode(format!("mail.smtpserver.{smtp}.try_ssl"));
    Some(MailServers {
        imap: endpoint(
            format!("mail.server.{server}"),
            ["realhostname", "realuserName", "userName"],
            imap,
            if imap.is_some() { 993 } else { 143 },
        )?,
        smtp: endpoint(
            format!("mail.smtpserver.{smtp}"),
            ["hostname", "username", "username"],
            out,
            if out.is_some() { 465 } else { 587 },
        )?,
    })
}

fn read_identity(prefs: &Prefs, id: &str) -> Option<Identity> {
    let get = |key: &str| {
        prefs
            .get(&format!("mail.identity.{id}.{key}"))
            .cloned()
            .unwrap_or_default()
    };
    let address = get("useremail");
    if !address.contains('@') {
        return None;
    }
    let mut signature = get("htmlSigText");
    let mut html = get("htmlSigFormat") == "true";
    if get("attach_signature") == "true"
        && let Ok(bytes) = std::fs::read(get("sig_file"))
        && bytes.len() <= 64 * 1024
    {
        signature = String::from_utf8_lossy(&bytes).into_owned();
        html = [".html", ".htm"]
            .iter()
            .any(|end| get("sig_file").to_ascii_lowercase().ends_with(end));
    }
    if html {
        // Snail's signatures are plain text.
        signature = snail_core::html::to_text(&signature);
    }
    Some(Identity {
        address,
        name: get("fullName"),
        reply_to: get("reply_to"),
        signature: signature.trim().to_owned(),
    })
}

/// Give a connected account the names, reply-to addresses and signatures Thunderbird had, and
/// its other addresses. What was already filled in here stays. Returns how many addresses gained
/// something.
pub fn import_identities(store: &Store, account: i64, identities: &[Identity]) -> Result<usize> {
    let mut changed = 0;
    for identity in identities {
        let filled = |text: &str| (!text.trim().is_empty()).then(|| text.trim().to_owned());
        let (id, mut new) = store.add_identity(
            account,
            &identity.address,
            filled(&identity.name).as_deref(),
            filled(&identity.reply_to).as_deref(),
        )?;
        let row = store
            .identities(account)?
            .into_iter()
            .find(|row| row.id == id)
            .context("That address is no longer here.")?;
        let name = row.display_name.clone().or_else(|| filled(&identity.name));
        let reply_to = row.reply_to.clone().or_else(|| filled(&identity.reply_to));
        if (&name, &reply_to) != (&row.display_name, &row.reply_to) {
            store.update_identity(id, name.as_deref(), reply_to.as_deref())?;
            new = true;
        }
        if row.signature.is_none_or(|text| text.trim().is_empty())
            && let Some(signature) = filled(&identity.signature)
        {
            store.set_identity_signature(id, &signature)?;
            new = true;
        }
        changed += usize::from(new);
    }
    Ok(changed)
}

/// Everyone in the profile's address books. Addresses Thunderbird collected by itself
/// (`history.sqlite`) are left: Snail learns those from the mail.
pub fn contacts(profile: &Path) -> Result<Vec<Contact>> {
    let mut people = Vec::new();
    for entry in std::fs::read_dir(profile)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("abook") && name.ends_with(".sqlite") {
            people.extend(
                read_book(&path).with_context(|| format!("Could not read Thunderbird’s {name}"))?,
            );
        }
    }
    Ok(people)
}

fn read_book(path: &Path) -> Result<Vec<Contact>> {
    // Read from a copy, with its journal: Thunderbird may be running.
    let copy = tempfile::tempdir()?;
    let target = copy.path().join("abook.sqlite");
    std::fs::copy(path, &target)?;
    let journal = PathBuf::from(format!("{}-wal", path.display()));
    if journal.is_file() {
        std::fs::copy(journal, copy.path().join("abook.sqlite-wal"))?;
    }
    snail_core::contacts::thunderbird_book(&target)
}

/// One of Thunderbird's filters as Snail's: several when any of its conditions is enough.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedRule {
    pub name: String,
    pub result: std::result::Result<Vec<MailFilter>, String>,
}

/// The account's filters, for one connected here with these folders. A filter that cannot be
/// carried over says why.
pub fn filters(
    rules: &Account,
    account: i64,
    folders: &[MailboxRow],
    tag: &mut dyn FnMut(&str) -> Result<i64>,
) -> Result<Vec<ImportedRule>> {
    let Some(path) = &rules.rules else {
        return Ok(Vec::new());
    };
    let bytes = std::fs::read(path)?;
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "The filter file is too large."
    );
    Ok(translate(
        &String::from_utf8_lossy(&bytes),
        account,
        folders,
        tag,
    ))
}

impl Account {
    pub fn has_filters(&self) -> bool {
        self.rules.is_some()
    }
}

#[derive(Default)]
struct Rule {
    name: String,
    enabled: bool,
    actions: Vec<(String, String)>,
    condition: String,
}

fn translate(
    text: &str,
    account: i64,
    folders: &[MailboxRow],
    tag: &mut dyn FnMut(&str) -> Result<i64>,
) -> Vec<ImportedRule> {
    let mut rules: Vec<Rule> = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value
            .trim()
            .trim_start_matches('"')
            .trim_end_matches('"')
            .replace("\\\"", "\"");
        if key.trim() == "name" {
            rules.push(Rule {
                name: value,
                ..Default::default()
            });
            continue;
        }
        let Some(rule) = rules.last_mut() else {
            continue;
        };
        match key.trim() {
            "enabled" => rule.enabled = value == "yes",
            "action" => rule.actions.push((value, String::new())),
            "actionValue" => {
                if let Some(action) = rule.actions.last_mut() {
                    action.1 = value;
                }
            }
            "condition" => rule.condition = value,
            _ => {}
        }
    }
    rules
        .into_iter()
        .map(|rule| ImportedRule {
            result: translate_rule(&rule, account, folders, tag),
            name: rule.name,
        })
        .collect()
}

fn translate_rule(
    rule: &Rule,
    account: i64,
    folders: &[MailboxRow],
    tag: &mut dyn FnMut(&str) -> Result<i64>,
) -> std::result::Result<Vec<MailFilter>, String> {
    let mut base = MailFilter {
        account,
        enabled: rule.enabled,
        ..Default::default()
    };
    for (action, value) in &rule.actions {
        match action.as_str() {
            "Move to folder" => {
                base.place = folder(value, folders)
                    .map(FilterPlace::Folder)
                    .ok_or("its folder is not in this account")?;
            }
            "Delete" => base.place = FilterPlace::Trash,
            "Mark read" => base.mark_read = true,
            "Mark flagged" => base.flag = true,
            "AddTag" => {
                if base.tag.is_some() {
                    return Err("it adds more than one tag".into());
                }
                base.tag = Some(tag(value).map_err(|error| format!("{error:#}"))?);
            }
            // The first matching filter is the only one used here, so there is nothing to stop.
            "Stop execution" => {}
            other => return Err(format!("Snail has no action like “{other}”")),
        }
    }
    let (any, terms) = conditions(&rule.condition)?;
    let mut filters: Vec<MailFilter> = Vec::new();
    for (field, value) in terms {
        let fresh = any || filters.is_empty();
        if fresh {
            filters.push(base.clone());
        }
        let filter = filters.last_mut().expect("just added");
        let slot = match field {
            Field::From => &mut filter.from,
            Field::To => &mut filter.to,
            Field::Subject => &mut filter.subject,
            Field::List => &mut filter.list,
            Field::Attachment => {
                filter.has_attachment = true;
                continue;
            }
        };
        if !slot.is_empty() {
            return Err("it asks two things of the same field".into());
        }
        *slot = value;
    }
    filters
        .into_iter()
        .map(|filter| filter.validated().map_err(|error| error.to_string()))
        .collect()
}

#[derive(Clone, Copy)]
enum Field {
    From,
    To,
    Subject,
    List,
    Attachment,
}

/// `AND (subject,contains,news) AND (from,is,a@b)`: whether any one is enough, and each one.
fn conditions(text: &str) -> std::result::Result<(bool, Vec<(Field, String)>), String> {
    let mut terms = Vec::new();
    let mut any = false;
    let mut rest = text.trim();
    if rest.is_empty() || rest == "ALL" {
        return Err("it applies to every message".into());
    }
    while !rest.is_empty() {
        let (joiner, after) = rest.split_once('(').ok_or("its conditions can’t be read")?;
        any |= joiner.trim() == "OR";
        // A value with a bracket or quote in it is written between quotes.
        let (field, after) = after
            .split_once(',')
            .ok_or("its conditions can’t be read")?;
        let (compare, after) = after
            .split_once(',')
            .ok_or("its conditions can’t be read")?;
        let (value, after) = match after.strip_prefix('"') {
            Some(quoted) => quoted.split_once("\")"),
            None => after.split_once(')'),
        }
        .ok_or("its conditions can’t be read")?;
        rest = after.trim_start();
        let field = match field.trim().trim_matches('"').to_ascii_lowercase().as_str() {
            "from" => Field::From,
            "to" | "to or cc" => Field::To,
            "subject" => Field::Subject,
            "list-id" => Field::List,
            "has attachment status" => {
                if compare == "is" && value == "true" {
                    terms.push((Field::Attachment, String::new()));
                    continue;
                }
                return Err("it looks for messages without an attachment".into());
            }
            other => return Err(format!("Snail does not filter by “{other}”")),
        };
        // Snail compares any part of the text, so “is” and “begins with” become a little wider.
        if !matches!(compare, "contains" | "is" | "begins with" | "ends with") {
            return Err(format!("Snail has no “{compare}”"));
        }
        terms.push((field, value.to_owned()));
    }
    Ok((any, terms))
}

/// The folder a filter's `imap://user@host/Path/To` names, by its path in the account.
fn folder(uri: &str, folders: &[MailboxRow]) -> Option<i64> {
    let (_, path) = uri.split_once("://")?.1.split_once('/')?;
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    // Thunderbird writes `/` whatever the server's own separator is.
    let plain = |name: &str| {
        let name = display_imap_name(name).replace('.', "/").to_lowercase();
        name.strip_prefix("inbox/").unwrap_or(&name).to_owned()
    };
    let wanted = plain(&path);
    folders
        .iter()
        .find(|folder| plain(&folder.name) == wanted)
        .map(|folder| folder.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFS: &str = r#"// Mozilla User Preferences
user_pref("mail.accountmanager.accounts", "account1,account2,account3");
user_pref("mail.account.account1.identities", "id1,id2");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.account.account3.identities", "id3");
user_pref("mail.account.account3.server", "server3");
user_pref("mail.identity.id1.fullName", "Ada \"Countess\" Lovelace");
user_pref("mail.identity.id1.useremail", "ada@example.test");
user_pref("mail.identity.id1.smtpServer", "smtp1");
user_pref("mail.identity.id1.htmlSigText", "<b>Ada</b><br>Analyst");
user_pref("mail.identity.id1.htmlSigFormat", true);
user_pref("mail.identity.id2.useremail", "sales@example.test");
user_pref("mail.identity.id2.reply_to", "team@example.test");
user_pref("mail.identity.id3.useremail", "old@pop.test");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.hostname", "old.example.test");
user_pref("mail.server.server1.realhostname", "imap.example.test");
user_pref("mail.server.server1.userName", "ada");
user_pref("mail.server.server1.port", 993);
user_pref("mail.server.server1.socketType", 3);
user_pref("mail.server.server1.directory-rel", "[ProfD]ImapMail/imap.example.test");
user_pref("mail.server.server2.type", "none");
user_pref("mail.server.server2.directory-rel", "[ProfD]Mail/Local Folders");
user_pref("mail.server.server3.type", "pop3");
user_pref("mail.server.server3.hostname", "pop.test");
user_pref("mail.server.server3.directory-rel", "[ProfD]../../outside");
user_pref("mail.smtpserver.smtp1.hostname", "smtp.example.test");
user_pref("mail.smtpserver.smtp1.try_ssl", 2);
user_pref("mail.smtpserver.smtp1.username", "ada");
"#;

    fn profile() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Profiles/abc.default");
        std::fs::create_dir_all(folder.join("ImapMail/imap.example.test")).unwrap();
        std::fs::create_dir_all(folder.join("Mail/Local Folders")).unwrap();
        std::fs::write(folder.join("prefs.js"), PREFS).unwrap();
        std::fs::write(
            root.path().join("profiles.ini"),
            "[Profile1]\nName=unused\nIsRelative=1\nPath=Profiles/none\nDefault=1\n\n\
             [Profile0]\nIsRelative=1\nPath=Profiles/abc.default\n\n\
             [InstallFDC34C9F]\nDefault=Profiles/abc.default\nLocked=1\n",
        )
        .unwrap();
        (root, folder)
    }

    #[test]
    fn a_profile_gives_its_accounts_servers_and_signatures() {
        let (root, folder) = profile();
        assert_eq!(profile_in(root.path()), Some(folder.clone()));
        let found = read(&folder).unwrap();
        assert_eq!(found.accounts.len(), 2);
        assert_eq!(found.local_folders, Some(folder.join("Mail/Local Folders")));

        let ada = &found.accounts[0];
        assert_eq!(ada.address, "ada@example.test");
        let servers = ada.servers.clone().unwrap();
        assert_eq!(servers.imap.host, "imap.example.test");
        assert_eq!(servers.imap.username, "ada");
        assert_eq!(servers.imap.security, TlsMode::Implicit);
        assert_eq!(servers.smtp.host, "smtp.example.test");
        assert_eq!(servers.smtp.port, 587);
        assert_eq!(servers.smtp.security, TlsMode::StartTls);
        assert_eq!(ada.identities[0].name, "Ada \"Countess\" Lovelace");
        assert_eq!(ada.identities[0].signature, "Ada\nAnalyst");
        assert_eq!(ada.identities[1].reply_to, "team@example.test");

        // A POP account has no servers here, and a path out of the profile is not followed.
        assert_eq!(found.accounts[1].kind, Kind::Pop);
        assert!(found.accounts[1].servers.is_none() && found.accounts[1].mail.is_none());
        assert!(read(root.path()).is_err());
    }

    #[test]
    fn identities_fill_gaps_and_keep_what_is_here() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("imap", "ada@example.test", None, 0)
            .unwrap();
        let (own, _) = store
            .add_identity(account, "ada@example.test", Some("Ada here"), None)
            .unwrap();
        let (_root, folder) = profile();
        let identities = &read(&folder).unwrap().accounts[0].identities;
        assert_eq!(import_identities(&store, account, identities).unwrap(), 2);
        assert_eq!(import_identities(&store, account, identities).unwrap(), 0);
        let rows = store.identities(account).unwrap();
        assert_eq!(rows.len(), 2);
        let own = rows.iter().find(|row| row.id == own).unwrap();
        assert_eq!(own.display_name.as_deref(), Some("Ada here"));
        assert_eq!(own.signature.as_deref(), Some("Ada\nAnalyst"));
    }

    #[test]
    fn filters_are_translated_or_say_why_not() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("imap", "ada@example.test", None, 0)
            .unwrap();
        let work = store
            .ensure_mailbox(account, "INBOX/Caf&AOk-", "folder")
            .unwrap();
        let rules = r#"version="9"
logging="no"
name="Two senders"
enabled="yes"
type="17"
action="Move to folder"
actionValue="imap://ada%40example.test@imap.example.test/INBOX/Caf%26AOk-"
action="Mark read"
action="Stop execution"
condition="OR (from,contains,shop) OR (subject,is,\"Sale (today)\")"
name="Both"
enabled="no"
type="17"
action="AddTag"
actionValue="$label1"
condition="AND (to or cc,contains,team@) AND (subject,begins with,[ops])"
name="Old mail"
enabled="yes"
type="17"
action="Delete"
condition="AND (age in days,is greater than,30)"
name="Elsewhere"
enabled="yes"
type="17"
action="Move to folder"
actionValue="mailbox://nobody@Local%20Folders/Kept"
condition="AND (from,contains,x)"
"#;
        let done = translate(
            rules,
            account,
            &store.mailboxes().unwrap(),
            &mut |keyword| store.ensure_tag(account, keyword),
        );
        assert_eq!(done.len(), 4);
        let two = done[0].result.as_ref().unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!(
            (two[0].from.as_str(), two[0].subject.as_str()),
            ("shop", "")
        );
        assert_eq!(two[1].subject, "Sale (today)");
        assert!(
            two.iter().all(|rule| rule.enabled
                && rule.mark_read
                && rule.place == FilterPlace::Folder(work))
        );
        let both = &done[1].result.as_ref().unwrap()[..];
        assert!(both.len() == 1 && !both[0].enabled && both[0].tag.is_some());
        assert_eq!(
            (both[0].to.as_str(), both[0].subject.as_str()),
            ("team@", "[ops]")
        );
        assert!(done[2].result.as_ref().unwrap_err().contains("age in days"));
        assert!(done[3].result.as_ref().unwrap_err().contains("folder"));
    }

    #[test]
    fn both_kinds_of_address_book_are_read() {
        let (_root, folder) = profile();
        let book = rusqlite::Connection::open(folder.join("abook.sqlite")).unwrap();
        book.execute_batch(
            "CREATE TABLE properties (card TEXT, name TEXT, value TEXT);
             INSERT INTO properties VALUES
              ('a','DisplayName','Ada'),('a','PrimaryEmail','ada@example.test'),
              ('a','PopularityIndex','4'),('a','CellularNumber','555'),
              ('b','DisplayName','Stale'),
              ('b','_vCard','BEGIN:VCARD'||char(13,10)||'VERSION:4.0'||char(13,10)||
                'FN:Bob'||char(13,10)||'EMAIL:bob@example.test'||char(13,10)||'END:VCARD'||char(13,10)),
              ('c','LastModifiedDate','0');",
        )
        .unwrap();
        let mut people = contacts(&folder).unwrap();
        people.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].phones, ["555"]);
        assert_eq!(people[1].name.as_deref(), Some("Bob"));
        assert_eq!(people[1].emails, ["bob@example.test"]);
    }
}
