//! Start at login. The system's own list is the only record, so turning Snail off there shows
//! as off in Settings too.

use anyhow::{Context as _, Result};
use std::path::PathBuf;

/// A Flatpak can't add itself: what it writes stays inside its sandbox. Neither should a test
/// profile start with the computer.
pub fn supported() -> bool {
    !sandboxed() && std::env::var_os("SNAIL_CONFIG_DIR").is_none()
}

pub fn sandboxed() -> bool {
    cfg!(target_os = "linux") && std::path::Path::new("/.flatpak-info").exists()
}

pub fn enabled() -> bool {
    platform::enabled()
}

pub fn set(on: bool) -> Result<()> {
    if on {
        platform::add(&program()?)
    } else {
        platform::remove()
    }
}

/// What to start: the AppImage itself rather than the copy it unpacked for this run.
fn program() -> Result<PathBuf> {
    match std::env::var_os("APPIMAGE").filter(|_| cfg!(target_os = "linux")) {
        Some(image) => Ok(image.into()),
        None => std::env::current_exe().context("could not find where Snail is installed"),
    }
}

/// Write or remove a file that starts Snail.
#[cfg(unix)]
mod file {
    use anyhow::{Context as _, Result};
    use snail_ui::tr;
    use std::path::Path;

    pub fn write(path: &Path, text: &str) -> Result<()> {
        let folder = path.parent().context("no folder for login items")?;
        std::fs::create_dir_all(folder)?;
        std::fs::write(path, text)
            .with_context(|| tr!("could not write {path}", path = path.display()))
    }

    pub fn remove(path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
fn desktop_entry(program: &std::path::Path) -> Result<String> {
    let program = program.to_str().context("Snail’s path is not text")?;
    anyhow::ensure!(
        !program.contains(['\n', '\r']),
        "Snail’s path has a line break in it"
    );
    // Quoted for the Exec key, then escaped again as every string in the file is.
    let mut quoted = String::new();
    for c in program.chars() {
        match c {
            '"' | '`' | '$' => quoted.extend(["\\\\", c.to_string().as_str()]),
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=Snail\nIcon={}\nExec=\"{quoted}\" {}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        snail_core::paths::APP_ID,
        super::HIDDEN,
    ))
}

/// Whether a desktop entry is switched on: desktops turn one off in place.
#[cfg(any(test, target_os = "linux"))]
fn entry_is_on(text: &str) -> bool {
    !text.lines().any(|line| {
        let line = line.replace(' ', "").to_ascii_lowercase();
        line == "hidden=true" || line == "x-gnome-autostart-enabled=false"
    })
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    fn path() -> Result<PathBuf> {
        Ok(dirs::config_dir()
            .context("no configuration folder")?
            .join("autostart")
            .join(format!("{}.desktop", snail_core::paths::APP_ID)))
    }

    pub fn enabled() -> bool {
        path()
            .ok()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .is_some_and(|text| entry_is_on(&text))
    }

    pub fn add(program: &std::path::Path) -> Result<()> {
        file::write(&path()?, &desktop_entry(program)?)
    }

    pub fn remove() -> Result<()> {
        file::remove(&path()?)
    }
}

#[cfg(any(test, target_os = "macos"))]
fn launch_agent(program: &std::path::Path) -> Result<String> {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    // Inside a bundle, open the bundle, so macOS treats it as the app and not a bare program.
    let bundle = program
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"));
    let mut arguments: Vec<&str> = match bundle {
        Some(bundle) => vec![
            "/usr/bin/open",
            "-g",
            "-a",
            bundle.to_str().context("Snail’s path is not text")?,
            "--args",
        ],
        None => vec![program.to_str().context("Snail’s path is not text")?],
    };
    arguments.push(super::HIDDEN);
    let arguments: String = arguments
        .into_iter()
        .map(|argument| format!("    <string>{}</string>\n", escape(argument)))
        .collect();
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{}.login</string>\n  \
         <key>ProgramArguments</key>\n  <array>\n{arguments}  </array>\n  \
         <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n",
        snail_core::paths::APP_ID,
    ))
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn path() -> Result<PathBuf> {
        Ok(dirs::home_dir()
            .context("no home folder")?
            .join("Library/LaunchAgents")
            .join(format!("{}.login.plist", snail_core::paths::APP_ID)))
    }

    pub fn enabled() -> bool {
        path().is_ok_and(|path| path.exists())
    }

    pub fn add(program: &std::path::Path) -> Result<()> {
        file::write(&path()?, &launch_agent(program)?)
    }

    pub fn remove() -> Result<()> {
        file::remove(&path()?)
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn names() -> (Vec<u16>, Vec<u16>) {
        (
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            wide("Snail"),
        )
    }

    pub fn enabled() -> bool {
        let (key, value) = names();
        // SAFETY: both names end in a zero, and with no buffer only the value's presence and
        // type are checked.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        status == ERROR_SUCCESS
    }

    pub fn add(program: &std::path::Path) -> Result<()> {
        let program = program.to_str().context("Snail’s path is not text")?;
        let (key, value) = names();
        let command = wide(&format!("\"{program}\" {}", super::super::HIDDEN));
        let bytes = u32::try_from(command.len() * 2)?;
        // SAFETY: the names and the command end in a zero, and `bytes` is the command's size.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                REG_SZ,
                command.as_ptr().cast(),
                bytes,
            )
        };
        check(status)
    }

    pub fn remove() -> Result<()> {
        let (key, value) = names();
        // SAFETY: both names end in a zero.
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(status)
    }

    fn check(status: u32) -> Result<()> {
        if status == ERROR_SUCCESS {
            return Ok(());
        }
        Err(std::io::Error::from_raw_os_error(status as i32).into())
    }
}

#[cfg(test)]
mod tests {
    use super::{desktop_entry, entry_is_on, launch_agent};
    use std::path::Path;

    #[test]
    fn a_desktop_entry_quotes_the_program_and_starts_hidden() {
        let entry = desktop_entry(Path::new("/home/a b/50% $new/snail")).unwrap();
        assert!(entry.contains("Exec=\"/home/a b/50%% \\\\$new/snail\" --hidden\n"));
        assert!(entry_is_on(&entry));
        assert!(!entry_is_on("[Desktop Entry]\nHidden = true\n"));
        assert!(!entry_is_on(
            "[Desktop Entry]\nX-GNOME-Autostart-enabled=false\n"
        ));
        assert!(desktop_entry(Path::new("/tmp/a\nExec=evil")).is_err());
    }

    #[test]
    fn a_launch_agent_opens_the_bundle_rather_than_the_program_inside() {
        let agent = launch_agent(Path::new(
            "/Applications/A&B/Snail.app/Contents/MacOS/snail",
        ))
        .unwrap();
        assert!(agent.contains("<string>/Applications/A&amp;B/Snail.app</string>"));
        assert!(agent.contains("<string>--args</string>\n    <string>--hidden</string>"));
        let bare = launch_agent(Path::new("/usr/local/bin/snail")).unwrap();
        assert!(!bare.contains("/usr/bin/open"));
        assert!(bare.contains("<string>/usr/local/bin/snail</string>"));
    }
}
