//! The unread badge on the Dock, Windows taskbar, or a Linux Unity-compatible launcher.

use std::sync::atomic::{AtomicI64, Ordering};

/// The last count shown, so a refresh that changes nothing does not touch AppKit.
static SHOWN: AtomicI64 = AtomicI64::new(-1);

/// The Dock label for an unread count: nothing at zero, and capped so the badge stays small.
#[cfg(any(test, target_os = "macos"))]
pub fn badge_label(unread: i64) -> Option<String> {
    match unread {
        count if count <= 0 => None,
        count if count > 999 => Some("999+".into()),
        count => Some(count.to_string()),
    }
}

/// Categories opt in independently without changing the inbox baseline.
pub fn combined_count(mail: i64, feeds: Option<i64>, reminders: Option<i64>) -> i64 {
    mail.max(0)
        .saturating_add(feeds.unwrap_or_default().max(0))
        .saturating_add(reminders.unwrap_or_default().max(0))
}

/// Pass the actual main HWND when it becomes available, not another Snail window.
pub fn attach(window: &gpui_kit::Window) {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = HasWindowHandle::window_handle(window)
            && let RawWindowHandle::Win32(handle) = handle.as_raw()
        {
            platform::attach(handle.hwnd.get());
            SHOWN.store(-1, Ordering::Relaxed);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

pub fn set_app_id(id: &'static str) {
    #[cfg(target_os = "linux")]
    let _ = platform::APP_ID.set(id);
    #[cfg(not(target_os = "linux"))]
    let _ = id;
}

pub fn set_unread(unread: i64) {
    crate::tray::set_unread(unread);
    if SHOWN.load(Ordering::Relaxed) != unread && platform::set_label(unread) {
        SHOWN.store(unread, Ordering::Relaxed);
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;

    pub fn set_label(unread: i64) -> bool {
        let label = super::badge_label(unread);
        let Some(main_thread) = MainThreadMarker::new() else {
            log::warn!("dock badge set off the main thread; ignoring");
            return false;
        };
        let tile = NSApplication::sharedApplication(main_thread).dockTile();
        let label = label.as_deref().map(NSString::from_str);
        tile.setBadgeLabel(label.as_deref());
        true
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;
    use std::sync::{OnceLock, mpsc};
    use zbus::{blocking::Connection, zvariant::Value};

    pub static APP_ID: OnceLock<&'static str> = OnceLock::new();
    static WORKER: OnceLock<mpsc::Sender<i64>> = OnceLock::new();

    pub fn set_label(unread: i64) -> bool {
        WORKER
            .get_or_init(|| {
                let (tx, rx) = mpsc::channel::<i64>();
                std::thread::spawn(move || {
                    let mut connection = None;
                    let id = APP_ID.get().copied().unwrap_or(snail_core::paths::APP_ID);
                    let uri = format!("application://{id}.desktop");
                    for mut unread in rx.iter() {
                        // Collapse fast mail and feed refreshes to their last combined count.
                        for next in rx.try_iter() {
                            unread = next;
                        }
                        if connection.is_none() {
                            connection = Connection::session().ok();
                        }
                        if let Some(bus) = &connection {
                            let properties = HashMap::from([
                                ("count", Value::from(unread.max(0))),
                                ("count-visible", Value::from(unread > 0)),
                            ]);
                            if bus
                                .emit_signal(
                                    None::<&str>,
                                    "/com/canonical/unity/launcherentry/snail",
                                    "com.canonical.Unity.LauncherEntry",
                                    "Update",
                                    &(uri.as_str(), properties),
                                )
                                .is_err()
                            {
                                connection = None;
                            }
                        }
                    }
                });
                tx
            })
            .send(unread)
            .is_ok()
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass,
                TaskbarList,
            },
            WindowsAndMessaging::{
                CreateIcon, DestroyIcon, HICON, RegisterWindowMessageW, WM_NCDESTROY,
            },
        },
    };
    use windows::core::{PCWSTR, w};
    static MAIN: AtomicIsize = AtomicIsize::new(0);
    static LAST: super::AtomicI64 = super::AtomicI64::new(0);
    const SUBCLASS: usize = 0x534e_4149;

    pub fn attach(handle: isize) {
        MAIN.store(handle, Ordering::Relaxed);
        // SAFETY: SetWindowSubclass is called on the window's own UI thread and lives only
        // until WM_NCDESTROY. Explorer broadcasts the registered message after it is ready.
        unsafe {
            let created = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
            if created != 0 {
                let _ = SetWindowSubclass(
                    HWND(handle as *mut _),
                    Some(taskbar_event),
                    SUBCLASS,
                    created as usize,
                );
            }
        }
    }

    unsafe extern "system" fn taskbar_event(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        id: usize,
        created: usize,
    ) -> LRESULT {
        if message == created as u32 {
            let _ = set_label(LAST.load(Ordering::Relaxed));
        } else if message == WM_NCDESTROY {
            let _ = MAIN.compare_exchange(hwnd.0 as isize, 0, Ordering::Relaxed, Ordering::Relaxed);
            // SAFETY: Remove exactly the callback registered by attach.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(taskbar_event), id);
            }
        }
        // SAFETY: Forward the original message and parameters to GPUI's window proc.
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }

    const GLYPHS: [[u8; 5]; 11] = [
        [7, 5, 5, 5, 7],
        [2, 6, 2, 2, 7],
        [7, 1, 7, 4, 7],
        [7, 1, 7, 1, 7],
        [5, 5, 7, 1, 1],
        [7, 4, 7, 1, 7],
        [7, 4, 7, 5, 7],
        [7, 1, 1, 1, 1],
        [7, 5, 7, 5, 7],
        [7, 5, 7, 1, 7],
        [0, 2, 7, 2, 0],
    ];

    pub fn set_label(unread: i64) -> bool {
        LAST.store(unread, Ordering::Relaxed);
        let hwnd = HWND(MAIN.load(Ordering::Relaxed) as *mut _);
        if hwnd.0.is_null() {
            return false;
        }
        // SAFETY: Called on the GPUI thread with the main window's live HWND. COM references
        // and icon handles are released here. Explorer copies the overlay into the taskbar.
        unsafe {
            let co = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if co.is_err() && co.0 != 0x80010106u32 as i32 {
                return false;
            }
            let result = (|| {
                let taskbar: ITaskbarList3 =
                    CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
                taskbar.HrInit()?;
                if unread <= 0 {
                    return taskbar.SetOverlayIcon(hwnd, HICON::default(), PCWSTR::null());
                }
                let label = if unread > 99 {
                    "99+".into()
                } else {
                    unread.to_string()
                };
                let (mut mask, mut bgra) = ([255u8; 32], [0u8; 1024]);
                let mut pixel = |x: usize, y: usize, color: [u8; 4]| {
                    bgra[(15 - y) * 64 + x * 4..(15 - y) * 64 + x * 4 + 4].copy_from_slice(&color);
                    mask[(15 - y) * 2 + x / 8] &= !(128 >> (x % 8));
                };
                for y in 0..16 {
                    for x in 0..16 {
                        if (x >= 2 && x < 14) || (y >= 2 && y < 14) {
                            pixel(x, y, [182, 83, 31, 255]);
                        }
                    }
                }
                let scale = if label.len() == 1 { 2 } else { 1 };
                let left = (17 - label.len() * 4 * scale) / 2;
                let top = (16 - 5 * scale) / 2;
                for (index, b) in label.bytes().enumerate() {
                    let glyph = if b == b'+' { 10 } else { (b - b'0') as usize };
                    for (y, row) in GLYPHS[glyph].into_iter().enumerate() {
                        for x in 0..3 {
                            if row & (4 >> x) != 0 {
                                for py in 0..scale {
                                    for px in 0..scale {
                                        pixel(
                                            left + (index * 4 + x) * scale + px,
                                            top + y * scale + py,
                                            [255; 4],
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                let icon = CreateIcon(None, 16, 16, 1, 32, mask.as_ptr(), bgra.as_ptr())?;
                let alt: Vec<u16> = format!("{unread} unread items")
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let result = taskbar.SetOverlayIcon(hwnd, icon, PCWSTR(alt.as_ptr()));
                let _ = DestroyIcon(icon);
                result
            })();
            if co.is_ok() {
                CoUninitialize();
            }
            result.is_ok()
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    pub fn set_label(_unread: i64) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{badge_label, combined_count};

    #[test]
    fn reminders_add_to_mail_and_feeds_only_when_enabled() {
        assert_eq!(combined_count(3, Some(4), Some(2)), 9);
        assert_eq!(combined_count(3, None, Some(2)), 5);
        assert_eq!(combined_count(3, Some(4), None), 7);
        assert_eq!(combined_count(3, None, None), 3);
    }

    #[test]
    fn the_badge_hides_at_zero_and_caps_large_counts() {
        assert_eq!(badge_label(0), None);
        assert_eq!(badge_label(-3), None);
        assert_eq!(badge_label(7).as_deref(), Some("7"));
        assert_eq!(badge_label(999).as_deref(), Some("999"));
        assert_eq!(badge_label(12_345).as_deref(), Some("999+"));
    }
}
