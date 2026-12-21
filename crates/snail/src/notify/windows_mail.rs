//! Installed Windows builds use protocol actions, so a mail toast remains actionable after Snail
//! exits. The portable build stays on GPUI's live-process activation path.

use std::sync::OnceLock;
use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    core::HSTRING,
};

use super::{Note, mail_toast_xml};

const APP_ID: &str = snail_core::paths::APP_ID;
const GROUP: &str = "mail";

fn installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        std::env::current_exe().ok().is_some_and(|exe| {
            exe.parent()
                .is_some_and(|folder| folder.join(".snail-installed").is_file())
        })
    })
}

pub(super) fn show_installed(token: &str, note: &Note) -> bool {
    if !installed() {
        return false;
    }
    let result = (|| -> windows::core::Result<()> {
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(mail_toast_xml(token, note)))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        toast.SetTag(&HSTRING::from(token))?;
        toast.SetGroup(&HSTRING::from(GROUP))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
    })();
    if let Err(error) = result {
        log::warn!("Installed mail notification failed; trying live activation: {error}");
        return false;
    }
    true
}

pub(super) fn dismiss_installed(token: &str) {
    if installed() {
        let result = ToastNotificationManager::History().and_then(|history| {
            history.RemoveGroupedTagWithId(
                &HSTRING::from(token),
                &HSTRING::from(GROUP),
                &HSTRING::from(APP_ID),
            )
        });
        if let Err(error) = result {
            log::debug!("Could not dismiss the Windows mail notification: {error}");
        }
    }
}
