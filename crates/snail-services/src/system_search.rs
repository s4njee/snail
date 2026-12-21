//! Small HTML index cards for Spotlight and Windows Search's existing file indexers.
//! The only mail fields exported are subject and sender. The link is an opaque local token.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use snail_core::store::{DesktopSearchRow, Store};
use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

const KEY: &str = "desktop-search-directory";
const MARKER: &str = ".snail-index-owner";
const LIMIT: usize = 5_000;
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Serialize, Deserialize)]
struct Index {
    folder: PathBuf,
    owner: String,
}

pub fn supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

pub fn valid_token(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

pub fn folder(store: &Store) -> Result<Option<PathBuf>> {
    Ok(load(store)?.map(|config| config.folder))
}

fn load(store: &Store) -> Result<Option<Index>> {
    store
        .meta(KEY)?
        .filter(|v| !v.is_empty())
        .map(|v| serde_json::from_str(&v).map_err(Into::into))
        .transpose()
}

pub fn enable(store: &Store, selected: &Path) -> Result<usize> {
    let _guard = LOCK.lock().unwrap();
    let root = selected
        .canonicalize()
        .context("That folder is not accessible.")?;
    ensure!(root.is_dir(), "Choose a folder for system search.");
    if load(store)?.is_some() {
        bail!("Turn off system search before choosing a new folder.");
    }
    let owner = format!("{:032x}", rand::random::<u128>());
    let folder = root.join(format!("Snail Mail Search {}", &owner[..8]));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&folder)?;
    let index = Index { folder, owner };
    let result = (|| {
        fs::write(index.folder.join(MARKER), index.owner.as_bytes())?;
        store.set_meta(KEY, &serde_json::to_string(&index)?)?;
        reconcile(store, &index)
    })();
    if result.is_err() && clean(&index).is_ok() {
        let _ = store.set_meta(KEY, "");
        let _ = store.clear_desktop_search_rows();
    }
    result
}

pub fn disable(store: &Store) -> Result<()> {
    let _guard = LOCK.lock().unwrap();
    if let Some(index) = load(store)? {
        clean(&index)?;
    }
    store.set_meta(KEY, "")?;
    store.clear_desktop_search_rows()
}

pub fn refresh(store: &Store) -> Result<Option<usize>> {
    let _guard = LOCK.lock().unwrap();
    load(store)?
        .map(|index| reconcile(store, &index))
        .transpose()
}

fn validate_folder(index: &Index) -> Result<bool> {
    let kind = match fs::symlink_metadata(&index.folder) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        kind.is_dir() && index.folder.canonicalize()? == index.folder,
        "Snail’s system-search folder changed. Choose the original local folder."
    );
    let marker = index.folder.join(MARKER);
    let metadata = fs::symlink_metadata(&marker)
        .context("Could not identify Snail’s system-search folder.")?;
    ensure!(
        metadata.file_type().is_file()
            && metadata.len() == 32
            && valid_token(&index.owner)
            && fs::read(marker)? == index.owner.as_bytes(),
        "Snail could not identify its system-search folder."
    );
    Ok(true)
}

fn clean(index: &Index) -> Result<()> {
    if !validate_folder(index)? {
        return Ok(());
    }
    for entry in fs::read_dir(&index.folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.file_name().to_str().is_some_and(card_filename) {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_file(index.folder.join(MARKER))?;
    match fs::remove_dir(&index.folder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => Ok(()), // Leave unrelated files untouched.
        Err(error) => Err(error.into()),
    }
}

fn reconcile(store: &Store, index: &Index) -> Result<usize> {
    ensure!(
        validate_folder(index)?,
        "Snail’s system-search folder is missing."
    );
    let rows = store.desktop_search_rows(LIMIT)?;
    let mut want = HashSet::new();
    for row in &rows {
        let (filename, content) = card(row)?;
        let path = index.folder.join(&filename);
        want.insert(filename);
        let current = match fs::symlink_metadata(&path) {
            Ok(stat) => {
                ensure!(
                    stat.is_file(),
                    "A system-search card was replaced by another kind of file."
                );
                if stat.len() == content.len() as u64 {
                    fs::read(&path).ok()
                } else {
                    None
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if current.as_deref() != Some(content.as_bytes()) {
            snail_core::atomic_file::atomic_write(&path, content.as_bytes())?;
        }
    }
    for entry in fs::read_dir(&index.folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(filename) = entry.file_name().to_str()
            && card_filename(filename)
            && !want.contains(filename)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(rows.len())
}

fn card_filename(filename: &str) -> bool {
    filename.get(..32).is_some_and(valid_token)
        && filename.get(32..34) == Some("--")
        && filename.ends_with(".html")
}

fn field(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(1024)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn file_part(value: &str) -> String {
    let mut output = String::new();
    let mut width = 0;
    for ch in value.chars() {
        if width + ch.len_utf8() > 42 {
            break;
        }
        output.push(
            if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                ' '
            } else {
                ch
            },
        );
        width += ch.len_utf8();
    }
    output.trim().trim_matches('.').to_owned()
}

fn escaped(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn card(row: &DesktopSearchRow) -> Result<(String, String)> {
    ensure!(valid_token(&row.token), "Invalid system-search entry.");
    let subject = field(row.subject.as_deref().unwrap_or("(No subject)"));
    let from_name = field(row.from_name.as_deref().unwrap_or(""));
    let from_addr = field(row.from_addr.as_deref().unwrap_or(""));
    let sender = match (from_name.is_empty(), from_addr.is_empty()) {
        (false, false) => format!("{from_name} <{from_addr}>"),
        (false, true) => from_name.clone(),
        (true, false) => from_addr.clone(),
        _ => String::new(),
    };
    let file_sender = if from_name.is_empty() {
        &from_addr
    } else {
        &from_name
    };
    let filename = format!(
        "{}--{} - {}.html",
        row.token,
        file_part(&subject),
        file_part(file_sender)
    );
    let subject = escaped(&subject);
    let sender = escaped(&sender);
    let body = format!(
        r#"<!doctype html>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; base-uri 'none'; form-action 'none'">
<title>{subject}</title>
<meta name="author" content="{sender}">
<h1>{subject}</h1>
<p>{sender}</p>
<p><a href="snail-mail://open/{}">Open in Snail</a></p>
"#,
        row.token
    );
    Ok((filename, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::store::NewMessage;

    #[test]
    fn exports_only_subject_and_sender_and_removes_stale_cards() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "owner@example.test", None, 0)
            .unwrap();
        let mailbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        let raw = store
            .cache()
            .put_loose(b"Subject: Message From Lu\r\n\r\nBODY SECRET")
            .unwrap();
        let id = store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(mailbox),
                subject: Some("<script>Budget & Plan</script>".into()),
                from_name: Some("Lu Example".into()),
                from_addr: Some("lu@example.test".into()),
                raw_hash: Some(raw),
                preview: Some("PREVIEW SECRET".into()),
                body_text: Some("BODY SECRET".into()),
                to_json: Some(r#"[{"address":"recipient-secret@example.test"}]"#.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(enable(&store, temp.path()).unwrap(), 1);
        let folder = folder(&store).unwrap().unwrap();
        let found = fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_str().is_some_and(card_filename))
            .unwrap();
        let input = fs::read_to_string(found.path()).unwrap();
        assert!(input.contains("&lt;script&gt;Budget &amp; Plan"));
        assert!(input.contains("lu@example.test"));
        for secret in [
            "BODY SECRET",
            "PREVIEW SECRET",
            "recipient-secret",
            "owner@example.test",
            "<script>",
        ] {
            assert!(!input.contains(secret));
        }
        let token = found.file_name().to_str().unwrap()[..32].to_owned();
        assert_eq!(store.desktop_search_message(&token).unwrap(), Some(id));
        store
            .with_db(|conn| Ok(conn.execute("DELETE FROM message WHERE id=?1", [id])?))
            .unwrap();
        assert_eq!(store.desktop_search_message(&token).unwrap(), None);
        assert_eq!(refresh(&store).unwrap(), Some(0));
        assert!(!found.path().exists());
        fs::write(folder.join("unrelated.txt"), b"keep").unwrap();
        disable(&store).unwrap();
        assert!(folder.join("unrelated.txt").exists());
        assert!(!folder.join(MARKER).exists());
    }
}
