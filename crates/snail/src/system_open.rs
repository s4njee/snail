//! Desktop activation. The per-profile lock prevents a second shell from opening the same store.
//! An activation from a different process leaves only a bounded, local request for the first one.

use anyhow::{Context as _, Result, ensure};
use gpui_kit::*;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;

use crate::mail_model::MailModel;
use crate::sync_model::{OpenExternal, SyncHub};

const MAX_QUEUE_FILE: u64 = 256 * 1024;
const MAX_TARGETS: usize = 24;

#[derive(Debug, PartialEq)]
enum Target {
    Compose(snail_core::compose::Draft),
    Message(PathBuf),
    IndexedMessage(String),
    MailAlert(String, Option<&'static str>),
    Calendar(PathBuf),
    CalendarLink(String),
    Feed(String),
    FeedList(PathBuf),
}

/// The kinds of file Snail opens, by extension.
fn file_target(path: PathBuf) -> Option<Target> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "eml" => Some(Target::Message(path)),
        "ics" | "ical" => Some(Target::Calendar(path)),
        "opml" => Some(Target::FeedList(path)),
        _ => None,
    }
}

fn has_scheme(value: &str, scheme: &str) -> bool {
    value
        .split_once(':')
        .is_some_and(|(found, _)| found.eq_ignore_ascii_case(scheme))
}

fn parse(target: &str) -> Result<Target> {
    if target.starts_with("snail-mail://notification/") {
        let (token, action) = crate::notify::parse_mail_action_url(target)
            .context("Invalid Snail notification action.")?;
        return Ok(Target::MailAlert(token, action));
    }
    if let Some(token) = target.strip_prefix("snail-mail://open/") {
        ensure!(
            snail_services::system_search::valid_token(token),
            "Invalid Snail search result."
        );
        return Ok(Target::IndexedMessage(token.to_owned()));
    }
    if has_scheme(target, "mailto") {
        return snail_core::mailto::parse(target).map(Target::Compose);
    }
    if has_scheme(target, "feed") || has_scheme(target, "feeds") {
        return snail_core::feeds::discover::subscribe_link(target)
            .map(Target::Feed)
            .context("That feed link has no web address Snail can open.");
    }
    if has_scheme(target, "webcal") || has_scheme(target, "webcals") {
        let url = Url::parse(target).context("Not a calendar link")?;
        ensure!(
            url.host_str().is_some_and(|host| !host.is_empty()),
            "That calendar link has no web address."
        );
        return Ok(Target::CalendarLink(target.to_owned()));
    }
    let url = Url::parse(target).context("Not a file or link Snail can open")?;
    ensure!(
        url.scheme() == "file"
            && url
                .host_str()
                .is_none_or(|host| host.eq_ignore_ascii_case("localhost"))
            && url.query().is_none()
            && url.fragment().is_none(),
        "Only files on this computer can be opened"
    );
    let path = url
        .to_file_path()
        .map_err(|_| anyhow::anyhow!("Invalid local file URL"))?;
    file_target(path).context("Snail opens .eml, .ics and .opml files")
}

pub fn arguments(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<String> {
    let mut literal = false;
    args.into_iter()
        .filter_map(|arg| {
            if arg == "--" && !literal {
                literal = true;
                return None;
            }
            if !literal && let Some(value) = arg.to_str() {
                if value.starts_with('-') {
                    return None;
                }
                if [
                    "mailto",
                    "feed",
                    "feeds",
                    "webcal",
                    "webcals",
                    "file",
                    "snail-mail",
                ]
                .iter()
                .any(|scheme| has_scheme(value, scheme))
                {
                    return (value.len() as u64 <= MAX_QUEUE_FILE).then(|| value.to_string());
                }
            }
            let path = PathBuf::from(arg);
            file_target(path.clone())?;
            let path = if path.is_absolute() {
                path
            } else {
                std::env::current_dir().ok()?.join(path)
            };
            Url::from_file_path(path).ok().map(|url| url.into())
        })
        .take(MAX_TARGETS)
        .collect()
}

pub enum Instance {
    Primary(Primary),
    Forwarded,
}

pub struct Primary {
    _lock: File,
    inbox: PathBuf,
}

/// Take the profile, or hand `args` to the instance that has it. A `quiet` start (at login) leaves
/// a running Snail as it is.
pub fn elect(config: &Path, args: &[String], quiet: bool) -> Result<Instance> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.join("window-instance.lock"))?;
    let inbox = config.join("desktop-open");
    private_directory(&inbox)?;
    match lock.try_lock() {
        Ok(()) => Ok(Instance::Primary(Primary { _lock: lock, inbox })),
        Err(std::fs::TryLockError::WouldBlock) => {
            if !quiet || !args.is_empty() {
                enqueue(&inbox, args)?;
            }
            Ok(Instance::Forwarded)
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(path)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_dir(),
        "Invalid desktop activation directory"
    );
    Ok(())
}

fn enqueue(inbox: &Path, args: &[String]) -> Result<()> {
    let blob = serde_json::to_vec(args)?;
    ensure!(
        blob.len() as u64 <= MAX_QUEUE_FILE,
        "Desktop open request is too large"
    );
    let id = format!("{:032x}", rand::random::<u128>());
    let temp = inbox.join(format!("{id}.part"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let outcome = (|| -> std::io::Result<()> {
        file.write_all(&blob)?;
        drop(file);
        fs::rename(&temp, inbox.join(format!("{id}.json")))
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(temp);
    }
    outcome?;
    Ok(())
}

fn take(inbox: &Path) -> Vec<Vec<String>> {
    let Ok(files) = fs::read_dir(inbox) else {
        return Vec::new();
    };
    files
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() || path.extension()?.to_str()? != "json" {
                return None;
            }
            let mut blob = Vec::new();
            let read = File::open(&path)
                .and_then(|file| file.take(MAX_QUEUE_FILE + 1).read_to_end(&mut blob));
            let _ = fs::remove_file(&path);
            read.ok()?;
            if blob.len() as u64 > MAX_QUEUE_FILE {
                return None;
            }
            serde_json::from_slice::<Vec<String>>(&blob).ok()
        })
        .take(MAX_TARGETS)
        .collect()
}

pub fn install(
    primary: Primary,
    native: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    args: Vec<String>,
    mail: MailModel,
    cx: &mut App,
) {
    if !args.is_empty() {
        dispatch(args, &mail, cx);
    }
    cx.spawn(async move |cx| {
        // Keep the per-profile OS lock for as long as this UI process runs.
        let primary = primary;
        loop {
            let inbox = primary.inbox.clone();
            let queued = cx
                .background_executor()
                .spawn(async move { take(&inbox) })
                .await;
            let native = std::mem::take(&mut *native.borrow_mut());
            if !native.is_empty() || !queued.is_empty() {
                cx.update(|cx| {
                    if !native.is_empty() {
                        dispatch(native, &mail, cx);
                    }
                    for batch in queued {
                        dispatch(batch, &mail, cx);
                    }
                });
            }
            cx.background_executor()
                .timer(Duration::from_millis(450))
                .await;
        }
    })
    .detach();
}

/// Calendars and feeds open in the main window, which listens to the sync hub.
fn hand_over(target: OpenExternal, cx: &mut App) {
    crate::background::bring_forward(cx);
    if let Some(hub) = SyncHub::global(cx) {
        hub.update(cx, |hub, cx| hub.open_external(target, cx));
    }
}

fn dispatch(args: Vec<String>, mail: &MailModel, cx: &mut App) {
    if args.is_empty() {
        crate::background::bring_forward(cx);
    }
    for item in args.into_iter().take(MAX_TARGETS) {
        match parse(&item) {
            Ok(Target::MailAlert(token, action)) => {
                crate::notify::respond_mail_alert(mail.clone(), token, action, cx);
            }
            Ok(target) => {
                cx.activate(true);
                match target {
                    Target::Compose(draft) => crate::compose::open(mail.clone(), draft, cx),
                    Target::Message(path) => crate::local_message::open(path, mail.clone(), cx),
                    Target::IndexedMessage(token) => {
                        crate::local_message::open_indexed(mail.clone(), token, cx)
                    }
                    Target::Calendar(path) => hand_over(OpenExternal::Calendar(path), cx),
                    Target::CalendarLink(link) => hand_over(OpenExternal::CalendarLink(link), cx),
                    Target::Feed(url) => hand_over(OpenExternal::Feed(url), cx),
                    Target::FeedList(path) => hand_over(OpenExternal::FeedList(path), cx),
                    Target::MailAlert(_, _) => unreachable!(),
                }
            }
            Err(error) => {
                cx.activate(true);
                log::warn!("Could not open a desktop request: {error:#}");
                crate::local_message::show_error(error.to_string(), cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Instance, Target, elect, parse, take};
    use std::fs;
    use url::Url;
    #[test]
    fn only_local_files_and_mailto_are_accepted() {
        assert!(parse("mailto:hello@example.test?subject=hello").is_ok());
        assert!(parse("file://server/share/example.eml").is_err());
        assert!(parse("https://example.test/file.eml").is_err());
        let path = std::env::current_dir()
            .unwrap()
            .join("Message with a space.EML");
        let url = Url::from_file_path(&path).unwrap();
        assert_eq!(parse(url.as_str()).unwrap(), Target::Message(path));
    }

    #[test]
    fn calendars_and_feeds_open_from_files_and_links() {
        let file = |name: &str| std::env::current_dir().unwrap().join(name);
        let url = |name: &str| Url::from_file_path(file(name)).unwrap();
        assert_eq!(
            parse(url("Team.ICS").as_str()).unwrap(),
            Target::Calendar(file("Team.ICS"))
        );
        assert_eq!(
            parse(url("feeds.opml").as_str()).unwrap(),
            Target::FeedList(file("feeds.opml"))
        );
        assert!(parse(url("notes.txt").as_str()).is_err());
        assert!(parse("file://server/share/team.ics").is_err());
        assert_eq!(
            parse("feed://example.com/rss").unwrap(),
            Target::Feed("https://example.com/rss".into())
        );
        assert!(parse("feed:javascript:alert(1)").is_err());
        assert_eq!(
            parse("webcal://example.com/team.ics").unwrap(),
            Target::CalendarLink("webcal://example.com/team.ics".into())
        );
        assert_eq!(
            super::arguments(
                ["feeds.opml", "notes.txt", "webcal://example.com/a.ics"].map(Into::into)
            ),
            [
                url("feeds.opml").to_string(),
                "webcal://example.com/a.ics".into()
            ]
        );
    }

    #[test]
    fn an_index_result_accepts_only_an_opaque_local_token() {
        let token = "0a23456789abcdef0123456789abcdef";
        let url = format!("snail-mail://open/{token}");
        assert_eq!(parse(&url).unwrap(), Target::IndexedMessage(token.into()));
        assert_eq!(super::arguments([url.clone().into()]), [url.clone()]);
        for invalid in [
            format!("{url}?id=5"),
            format!("{url}/other"),
            format!("{url}#frag"),
            format!("snail-mail://remote/{token}"),
            "snail-mail://open/../1".into(),
        ] {
            assert!(parse(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn activations_forward_without_opening_a_second_profile() {
        let inbox =
            std::env::temp_dir().join(format!("snail-open-{:032x}", rand::random::<u128>()));
        fs::create_dir(&inbox).unwrap();
        let Instance::Primary(primary) = elect(&inbox, &[], false).unwrap() else {
            panic!("primary")
        };
        let request = vec!["mailto:example@example.test".to_string()];
        assert!(matches!(
            elect(&inbox, &request, false).unwrap(),
            Instance::Forwarded
        ));
        assert_eq!(take(&primary.inbox), vec![request]);
        assert!(take(&primary.inbox).is_empty());
        // Opening Snail again brings it forward; starting at login does not.
        assert!(matches!(
            elect(&inbox, &[], true).unwrap(),
            Instance::Forwarded
        ));
        assert!(take(&primary.inbox).is_empty());
        assert!(matches!(
            elect(&inbox, &[], false).unwrap(),
            Instance::Forwarded
        ));
        assert_eq!(take(&primary.inbox), vec![Vec::<String>::new()]);
        drop(primary);
        assert!(matches!(
            elect(&inbox, &[], false).unwrap(),
            Instance::Primary(_)
        ));
        fs::remove_dir_all(inbox).unwrap();
    }
}

pub fn can_request_default() -> bool {
    #[cfg(target_os = "linux")]
    {
        !Path::new("/.flatpak-info").exists()
    }
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSBundle::mainBundle()
            .bundleIdentifier()
            .is_some_and(|id| id.to_string() == snail_core::paths::APP_ID)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        true
    }
}

pub fn default_mail_help() -> &'static str {
    if !can_request_default() {
        return "Choose Snail for email links in your system’s Default Apps settings after installing it.";
    }
    if cfg!(target_os = "windows") {
        "Open Windows Default Apps and choose Snail for MAILTO. You can also keep your current mail app."
    } else {
        "Make Snail open mailto links from other apps, or keep your current mail app."
    }
}

/// Only called following an explicit click. Registration during installation never changes the
/// user's default handler on its own.
pub fn request_default(cx: &mut App) {
    #[cfg(target_os = "windows")]
    cx.open_url("ms-settings:defaultapps?registeredAppUser=Snail");
    #[cfg(target_os = "linux")]
    {
        let task = cx.background_executor().spawn(async move {
            let output = std::process::Command::new("xdg-mime")
                .args([
                    "default",
                    "dev.snail.app.desktop",
                    "x-scheme-handler/mailto",
                ])
                .output()
                .context("Could not open the default mail settings")?;
            ensure!(
                output.status.success(),
                "Choose Snail under email apps in your desktop’s Default Apps settings."
            );
            let output = std::process::Command::new("xdg-mime")
                .args(["query", "default", "x-scheme-handler/mailto"])
                .output()?;
            ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).trim() == "dev.snail.app.desktop",
                "Choose Snail under email apps in your desktop’s Default Apps settings."
            );
            Ok::<_, anyhow::Error>(())
        });
        cx.spawn(async move |cx| {
            if let Err(error) = task.await {
                cx.update(|cx| crate::local_message::show_error(error.to_string(), cx));
            }
        })
        .detach();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = cx;
        use objc2_foundation::{NSBundle, NSError, NSString};
        let bundle = NSBundle::mainBundle().bundleURL();
        let callback = block2::RcBlock::new(|error: *mut NSError| {
            if !error.is_null() {
                log::warn!("macOS could not set Snail as the default mail app");
            }
        });
        objc2_app_kit::NSWorkspace::sharedWorkspace()
            .setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
                &bundle,
                &NSString::from_str("mailto"),
                Some(&callback),
            );
    }
}
