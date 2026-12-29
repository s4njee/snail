//! Keep Snail running without its window (backlogv2 S7.4): close to the tray, and start at login.
//!
//! The main window is hidden, never destroyed, so sync, Send Later, snooze and alerts go on exactly
//! as they do while it shows. Only Windows has a tray icon so far; elsewhere closing still closes.

use anyhow::Result;
use futures::StreamExt as _;
use gpui_kit::*;

use crate::mail_model::MailModel;
use crate::tray;

/// The argument the login entry passes: start in the tray, without showing the window.
pub const ARGUMENT: &str = "--background";

struct Background {
    window: AnyWindowHandle,
    _quit: Subscription,
}
impl Global for Background {}

/// Whether this platform can keep Snail running with its window closed.
pub fn supported() -> bool {
    cfg!(target_os = "windows")
}

/// Show or remove the tray icon to match the setting. Returns whether the icon is there: the
/// window may only be hidden while it is, or nothing would be left to bring it back.
pub fn apply(cx: &App) -> bool {
    if supported() && crate::settings::general(cx).keep_running {
        tray::show()
    } else {
        tray::remove();
        false
    }
}

/// Remember the main window and answer the tray icon.
pub fn install(window: AnyWindowHandle, mail: MailModel, cx: &mut App) {
    window
        .update(cx, |_, window, cx| {
            window.on_window_should_close(cx, close_main);
        })
        .ok();
    // An icon left behind by a process that has gone stays until the pointer crosses it.
    let quit = cx.on_app_quit(|_| {
        tray::remove();
        std::future::ready(())
    });
    cx.set_global(Background {
        window,
        _quit: quit,
    });
    let mut events = tray::events();
    cx.spawn(async move |cx| {
        while let Some(event) = events.next().await {
            cx.update(|cx| match event {
                tray::Event::Open => bring_forward(cx),
                tray::Event::Compose => crate::compose::open(mail.clone(), Default::default(), cx),
                tray::Event::Quit => cx.quit(),
            });
        }
    })
    .detach();
}

/// The main window was asked to close. Returns whether it should: with the tray icon showing it is
/// hidden instead.
pub fn close_main(window: &mut Window, cx: &mut App) -> bool {
    !(crate::settings::general(cx).keep_running && tray::is_shown() && tray::hide_window(window))
}

/// Bring the main window to the front, showing it first if it was closed to the tray.
pub fn bring_forward(cx: &mut App) {
    cx.activate(true);
    if !supported() {
        return;
    }
    // GPUI's `activate` does nothing on Windows. Deferred, because callers may be updating the
    // window already.
    cx.defer(|cx| {
        let Some(window) = cx.try_global::<Background>().map(|global| global.window) else {
            return;
        };
        window
            .update(cx, |_, window, _| {
                tray::unhide_window(window);
                window.activate_window();
            })
            .ok();
    });
}

/// Whether Snail starts when the user signs in to the computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginItem {
    Off,
    On,
    /// The entry exists, but the user switched it off in the system's own startup list. Snail
    /// leaves that choice alone.
    BlockedBySystem,
}

pub fn login_item() -> LoginItem {
    login::state()
}

pub fn set_login_item(on: bool) -> Result<()> {
    if on {
        login::enable()
    } else {
        login::disable()
    }
}

/// A portable copy may have moved since the entry was made. Point it here if its program is gone.
pub fn repair_login_item() {
    if let Err(error) = login::repair() {
        log::warn!("could not repair the login entry: {error:#}");
    }
}

/// The program in a login command: `"C:\path\snail.exe" --background`.
#[cfg(any(test, target_os = "windows"))]
fn program(command: &str) -> Option<&str> {
    command.strip_prefix('"')?.split('"').next()
}

/// Windows records its own on/off switch beside the entry: an odd first byte means off.
#[cfg(any(test, target_os = "windows"))]
fn approved(record: Option<&[u8]>) -> bool {
    record
        .and_then(|record| record.first())
        .is_none_or(|flag| flag & 1 == 0)
}

#[cfg(target_os = "windows")]
mod login {
    use super::{ARGUMENT, LoginItem, Result, approved, program};
    use anyhow::Context as _;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW,
        RegGetValueW, RegSetKeyValueW,
    };

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const NAME: &str = "Snail";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check(status: u32) -> Result<()> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(status as i32))
                .context("Windows refused the change to its startup list")
        }
    }

    fn read(key: &str, flags: u32) -> Option<Vec<u8>> {
        let (key, name) = (wide(key), wide(NAME));
        let mut size = 0u32;
        // SAFETY: Both strings are NUL-terminated and outlive the calls. The first call asks for
        // the size; the second writes at most that many bytes into a buffer of that length.
        unsafe {
            if RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                flags,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            ) != ERROR_SUCCESS
            {
                return None;
            }
            let mut data = vec![0u8; size as usize];
            if RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                flags,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut size,
            ) != ERROR_SUCCESS
            {
                return None;
            }
            data.truncate(size as usize);
            Some(data)
        }
    }

    fn command() -> Option<String> {
        let units: Vec<u16> = read(RUN, RRF_RT_REG_SZ)?
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16(&units).ok()
    }

    pub fn state() -> LoginItem {
        if command().is_none() {
            LoginItem::Off
        } else if approved(read(APPROVED, RRF_RT_REG_BINARY).as_deref()) {
            LoginItem::On
        } else {
            LoginItem::BlockedBySystem
        }
    }

    pub fn enable() -> Result<()> {
        let program = std::env::current_exe().context("Could not find Snail's own program")?;
        let program = program
            .to_str()
            .context("Snail's folder has a name Windows cannot start it from")?;
        let (key, name) = (wide(RUN), wide(NAME));
        let value = wide(&format!("\"{program}\" {ARGUMENT}"));
        // SAFETY: The strings are NUL-terminated and the size covers `value` with its NUL.
        check(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        })
    }

    pub fn disable() -> Result<()> {
        let (key, name) = (wide(RUN), wide(NAME));
        // SAFETY: Both strings are NUL-terminated and outlive the call.
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(status)
    }

    pub fn repair() -> Result<()> {
        let gone = command()
            .as_deref()
            .and_then(program)
            .is_some_and(|program| !std::path::Path::new(program).exists());
        if gone { enable() } else { Ok(()) }
    }
}

#[cfg(not(target_os = "windows"))]
mod login {
    use super::{LoginItem, Result};

    pub fn state() -> LoginItem {
        LoginItem::Off
    }

    pub fn enable() -> Result<()> {
        anyhow::bail!("Starting at login is only available on Windows so far")
    }

    pub fn disable() -> Result<()> {
        Ok(())
    }

    pub fn repair() -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{approved, program};

    #[test]
    fn the_login_command_names_its_program() {
        assert_eq!(
            program(r#""C:\Program Files\Snail\snail.exe" --background"#),
            Some(r"C:\Program Files\Snail\snail.exe")
        );
        assert_eq!(program(r"C:\snail.exe --background"), None);
    }

    #[test]
    fn a_switch_turned_off_in_windows_is_respected() {
        assert!(approved(None));
        assert!(approved(Some(&[2, 0, 0, 0])));
        assert!(approved(Some(&[6, 0, 0, 0])));
        assert!(!approved(Some(&[3, 0, 0, 0, 1, 2, 3, 4])));
        assert!(!approved(Some(&[7, 0, 0, 0])));
    }
}
