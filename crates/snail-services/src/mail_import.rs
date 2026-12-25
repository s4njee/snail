//! Import mail files into folders on this computer (backlogv2 S6.2): mbox files from any program,
//! single `.eml` messages, and Thunderbird's mail folders, which are how a POP account's mail is
//! kept. Nothing that is read is changed, and importing again adds only what is new.

use std::fs::{self, File};
use std::io::{BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result};
use snail_core::archive::mbox::{MboxMessage, MboxReader, looks_like_mbox};
use snail_core::store::{LocalMessage, Store};

/// Thunderbird nests folders in a `Name.sbd` directory next to the file `Name`.
const MAX_DEPTH: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Form {
    Mbox,
    /// A directory with a file per message.
    Maildir,
    Message,
}

/// One folder's worth of mail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    path: PathBuf,
    /// The folder's name, with `/` between nested ones.
    pub folder: String,
    form: Form,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub folders: usize,
    pub added: usize,
    /// Imported before.
    pub known: usize,
    pub failed: Vec<String>,
    pub cancelled: bool,
}

/// What to import from files the user picked: mbox files and messages, or a Thunderbird folder.
pub fn from_paths(paths: &[PathBuf]) -> Result<Vec<Source>> {
    let mut found = Vec::new();
    for path in paths {
        if path.is_dir() {
            walk(path, "", 0, &mut found)?;
        } else {
            let form =
                form(path).with_context(|| format!("{} is not a mail file.", path.display()))?;
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let folder = match form {
                Form::Message => "Imported".to_owned(),
                _ => stem.trim_matches('/').to_owned(),
            };
            found.push(Source {
                path: path.clone(),
                folder,
                form,
            });
        }
    }
    Ok(found)
}

/// Everything in one of Thunderbird's mail directories. `under` names a folder to keep it in.
pub fn from_thunderbird(mail: &Path, under: &str) -> Result<Vec<Source>> {
    let mut found = Vec::new();
    walk(mail, under, 0, &mut found)?;
    Ok(found)
}

/// What kind of mail file this is, by looking inside.
fn form(path: &Path) -> Option<Form> {
    let mut start = Vec::new();
    File::open(path)
        .ok()?
        .take(4096)
        .read_to_end(&mut start)
        .ok()?;
    if looks_like_mbox(&start) {
        return Some(Form::Mbox);
    }
    let text = String::from_utf8_lossy(&start);
    let message = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("eml"))
        && text.lines().next().is_some_and(|line| line.contains(':'));
    message.then_some(Form::Message)
}

fn walk(directory: &Path, under: &str, depth: usize, found: &mut Vec<Source>) -> Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)
        .with_context(|| format!("Could not open {}.", directory.display()))?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let folder = |name: &str| match under {
            "" => name.to_owned(),
            under => format!("{under}/{name}"),
        };
        // A link could lead anywhere, and in a circle.
        let Ok(kind) = fs::symlink_metadata(&path) else {
            continue;
        };
        if kind.is_dir() {
            if let Some(parent) = name.strip_suffix(".sbd") {
                if depth < MAX_DEPTH {
                    walk(&path, &folder(parent), depth + 1, found)?;
                }
            } else if path.join("cur").is_dir() {
                found.push(Source {
                    folder: folder(&name),
                    form: Form::Maildir,
                    path,
                });
            }
        } else if kind.is_file() && form(&path) == Some(Form::Mbox) {
            found.push(Source {
                folder: folder(&name),
                form: Form::Mbox,
                path,
            });
        }
    }
    Ok(())
}

/// Import these folders. `progress` gets the folder and how many messages were read in all.
pub fn import(
    store: &Store,
    sources: &[Source],
    now: i64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str, usize),
) -> Result<Report> {
    let mut report = Report::default();
    for source in sources {
        progress(&source.folder, report.added + report.known);
        let folder = store.local_folder(&source.folder, now)?;
        let mut file = |message: MboxMessage| -> Result<bool> {
            if message.deleted || message.raw.is_empty() {
                return Ok(true);
            }
            let received = fallback_date(source);
            let added = store.import_local(
                folder,
                &LocalMessage {
                    raw: &message.raw,
                    // Mail of unknown state is old mail, not news.
                    unread: message.read == Some(false),
                    starred: message.starred,
                    received,
                    tags: message.tags,
                },
            )?;
            if added.is_some() {
                report.added += 1;
            } else {
                report.known += 1;
            }
            let read = report.added + report.known;
            if read.is_multiple_of(100) {
                progress(&source.folder, read);
            }
            Ok(!cancel.load(Ordering::Relaxed))
        };
        let result = read(source, &mut file);
        store.recount_mailbox(folder)?;
        match result {
            Ok(()) => report.folders += 1,
            Err(error) => report.failed.push(format!("{}: {error:#}", source.folder)),
        }
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
    }
    Ok(report)
}

/// For a message without a date of its own.
fn fallback_date(source: &Source) -> Option<i64> {
    let modified = fs::metadata(&source.path).ok()?.modified().ok()?;
    let age = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(age.as_secs() as i64)
}

/// Hand each message to `file` until it returns false.
fn read(source: &Source, file: &mut dyn FnMut(MboxMessage) -> Result<bool>) -> Result<()> {
    match source.form {
        Form::Mbox => {
            for message in MboxReader::new(BufReader::new(File::open(&source.path)?)) {
                if !file(message?)? {
                    break;
                }
            }
        }
        Form::Message => {
            file(single(&source.path)?)?;
        }
        Form::Maildir => {
            for part in ["cur", "new"] {
                let Ok(entries) = fs::read_dir(source.path.join(part)) else {
                    continue;
                };
                for entry in entries {
                    let path = entry?.path();
                    if path.is_file() && !file(single(&path)?)? {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
}

/// A file that is one message, without what Thunderbird wrote into the headers.
fn single(path: &Path) -> Result<MboxMessage> {
    let raw = fs::read(path)?;
    let mut message = MboxReader::whole(&raw)?;
    // Maildir keeps the flags in the name: `…:2,FS`.
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if let Some((_, flags)) = name.rsplit_once("2,").filter(|(_, f)| f.len() < 8) {
        message.read = Some(flags.contains('S'));
        message.starred |= flags.contains('F');
        message.deleted |= flags.contains('T');
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATE: &str = "From - Thu Nov 27 14:03:00 2025\n";

    fn folders(store: &Store) -> Vec<(String, i64, i64)> {
        store
            .mailboxes()
            .unwrap()
            .into_iter()
            .filter(|row| row.kind != "tag")
            .map(|row| (row.name, row.total, row.unread))
            .collect()
    }

    #[test]
    fn thunderbirds_local_folders_come_in_with_their_nesting() {
        let root = tempfile::tempdir().unwrap();
        let mail = root.path();
        fs::create_dir_all(mail.join("Projects.sbd/Old/cur")).unwrap();
        let one = |status: &str, subject: &str| {
            format!("{DATE}X-Mozilla-Status: {status}\nSubject: {subject}\n\nHello\n\n")
        };
        fs::write(mail.join("Projects"), "").unwrap();
        fs::write(mail.join("Projects.msf"), "// <!-- <mdb:mork:z v=\"1.4\"/>").unwrap();
        fs::write(
            mail.join("Inbox"),
            [
                one("0001", "read"),
                one("0000", "new"),
                one("0009", "deleted"),
            ]
            .concat(),
        )
        .unwrap();
        // Windows allows no colon in a name.
        let flags = if cfg!(windows) { ";2,FS" } else { ":2,FS" };
        fs::write(
            mail.join(format!("Projects.sbd/Old/cur/1.host{flags}")),
            "Subject: maildir\r\n\r\nHello\r\n",
        )
        .unwrap();

        let store = Store::open_in_memory().unwrap();
        let sources = from_thunderbird(mail, "").unwrap();
        let run = || {
            let cancel = AtomicBool::new(false);
            import(&store, &sources, 5, &cancel, &mut |_, _| {}).unwrap()
        };
        let first = run();
        assert_eq!((first.folders, first.added, first.known), (2, 3, 0));
        assert_eq!(first.failed, Vec::<String>::new());
        let expected = [("Inbox".into(), 2, 1), ("Projects/Old".into(), 1, 0)];
        assert_eq!(folders(&store), expected);
        let second = run();
        assert_eq!((second.added, second.known), (0, 3));
        assert_eq!(folders(&store), expected);
    }

    #[test]
    fn picked_files_become_folders_and_other_files_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let mbox = root.path().join("Letters.mbox");
        fs::write(&mbox, format!("{DATE}Subject: a\n\nHello\n")).unwrap();
        let eml = root.path().join("one.eml");
        fs::write(&eml, "Subject: b\n\nHello\n").unwrap();
        let other = root.path().join("notes.txt");
        fs::write(&other, "Dear diary: nothing").unwrap();
        assert!(from_paths(&[other]).is_err());

        let store = Store::open_in_memory().unwrap();
        let sources = from_paths(&[mbox, eml]).unwrap();
        let cancel = AtomicBool::new(false);
        import(&store, &sources, 5, &cancel, &mut |_, _| {}).unwrap();
        assert_eq!(
            folders(&store),
            [("Letters".into(), 1, 0), ("Imported".into(), 1, 0)]
        );
    }
}
