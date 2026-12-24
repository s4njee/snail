//! The message for a computer Snail cannot draw on (backlogv2 S1.3).
//!
//! GPUI needs Vulkan or OpenGL on Linux and Direct3D on Windows. Without them no window of Snail's
//! own can open, not even one that says so, so another program shows the message.

use std::sync::atomic::{AtomicBool, Ordering};

use snail_ui::words::tr;

/// Say why Snail cannot open its window, and end it.
pub fn end(error: &anyhow::Error) -> ! {
    log::error!("no window could be opened: {error:#}");
    explain(&format!("{error:#}"));
    std::process::exit(1);
}

/// Say so after a panic, if drawing is what panicked.
pub fn explain_panic(message: &str, location: &str) {
    if location.contains("wgpu") || message.contains("wgpu") {
        explain(message);
    }
}

fn explain(error: &str) {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.swap(true, Ordering::Relaxed) {
        return;
    }
    let help = if cfg!(target_os = "linux") {
        tr(
            "Snail found no graphics driver it can draw with. It needs Vulkan or OpenGL.\n\nInstall the Mesa drivers of your distribution, then start Snail again. On Debian, Ubuntu and Fedora the package is mesa-vulkan-drivers, on Arch Linux it is vulkan-swrast. They also work without a graphics card, only slower.",
        )
    } else {
        tr(
            "Snail could not start drawing its window. Update the graphics driver of this computer, then start Snail again.",
        )
    };
    let text = format!("{help}\n\n{error}");
    eprintln!("{text}");
    show(&text);
}

/// The first of the usual small dialog programs that is installed, or else a notification.
#[cfg(target_os = "linux")]
fn show(text: &str) {
    use std::process::{Command, Stdio};
    let dialogs: [(&str, &[&str]); 3] = [
        (
            "zenity",
            &["--error", "--no-markup", "--title=Snail", "--text"],
        ),
        ("kdialog", &["--title", "Snail", "--error"]),
        ("xmessage", &["-center", "-title", "Snail"]),
    ];
    let shown = dialogs.iter().any(|(program, arguments)| {
        Command::new(program)
            .args(*arguments)
            .arg(text)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    });
    if !shown && let Err(error) = notify(text) {
        log::warn!("no way to show the message: {error}");
    }
}

#[cfg(target_os = "linux")]
fn notify(text: &str) -> zbus::Result<()> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;
    // The time out of 0 leaves it on the screen.
    let hints: HashMap<&str, Value<'_>> = HashMap::from([("urgency", Value::U8(2))]);
    zbus::blocking::Connection::session()?.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "Snail",
            0u32,
            snail_core::paths::APP_ID,
            "Snail",
            text,
            Vec::<&str>::new(),
            hints,
            0i32,
        ),
    )?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn show(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Snail"));
    // SAFETY: both strings end in a zero and live until the box is closed.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(target_os = "macos")]
fn show(_text: &str) {}
