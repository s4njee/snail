//! Dragging messages and attachments out to other apps on X11 and Windows (backlogv2 S7.6).
//!
//! GPUI hands a drag that leaves the window to macOS and to Wayland, but not to these two.

#[cfg(target_os = "linux")]
mod x11;

use gpui_kit::*;

/// Whether this mouse move takes a drag out of the window on a system GPUI does not cover, and no
/// drag has been handed over yet.
pub fn leaves(event: &MouseMoveEvent, window: &Window, cx: &App) -> bool {
    event.pressed_button == Some(MouseButton::Left)
        && !Bounds::new(Point::default(), window.viewport_size()).contains(&event.position)
        && platform::available(window, cx)
}

/// Offer the files to whatever the pointer goes to next.
pub fn start(payload: ExternalDragPayload, window: &mut Window, cx: &mut App) {
    let ExternalDragPayload::Files(files) = payload;
    let paths: Vec<std::path::PathBuf> = files
        .entries()
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    platform::start(paths, window, cx);
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::atomic::{AtomicBool, Ordering};

    static ACTIVE: AtomicBool = AtomicBool::new(false);

    fn window_id(window: &Window) -> Option<u32> {
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok(),
            _ => None,
        }
    }

    pub fn available(window: &Window, _: &App) -> bool {
        !ACTIVE.load(Ordering::Relaxed) && window_id(window).is_some()
    }

    /// GPUI's own drag carries on, so the pointer can come back and drop on a folder. A thread
    /// with its own connection follows the pointer until the button is released.
    pub fn start(paths: Vec<std::path::PathBuf>, window: &Window, _: &App) {
        let Some(source) = window_id(window) else {
            return;
        };
        if ACTIVE.swap(true, Ordering::Relaxed) {
            return;
        }
        std::thread::spawn(move || {
            if let Err(error) = super::x11::run(&paths, source) {
                log::warn!("could not drag to another app: {error:#}");
            }
            ACTIVE.store(false, Ordering::Relaxed);
        });
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use anyhow::Result;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{DROPEFFECT_COPY, IDropSource};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        BHID_DataObject, ILFree, SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
        SHParseDisplayName,
    };
    use windows::core::PCWSTR;

    pub fn available(_: &Window, cx: &App) -> bool {
        cx.has_active_drag()
    }

    /// Windows takes the drag over until the button is released.
    pub fn start(paths: Vec<std::path::PathBuf>, window: &mut Window, cx: &mut App) {
        cx.stop_active_drag(window);
        // Windows runs its own message loop until the drop, and those messages reach GPUI, so
        // the app must not be borrowed meanwhile.
        cx.spawn(async move |_| {
            if let Err(error) = drag(&paths) {
                log::warn!("could not drag to another app: {error:#}");
            }
        })
        .detach();
    }

    /// The shell's own name for a file.
    struct Item(*mut ITEMIDLIST);

    impl Item {
        fn new(path: &Path) -> Result<Self> {
            let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let mut item = std::ptr::null_mut();
            // SAFETY: the name ends in a zero and outlives the call, which fills in `item`.
            unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &mut item, 0, None)? };
            Ok(Self(item))
        }
    }

    impl Drop for Item {
        fn drop(&mut self) {
            // SAFETY: allocated by SHParseDisplayName and freed once.
            unsafe { ILFree(Some(self.0)) };
        }
    }

    fn drag(paths: &[std::path::PathBuf]) -> Result<()> {
        let items = paths
            .iter()
            .map(|path| Item::new(path))
            .collect::<Result<Vec<_>>>()?;
        let list: Vec<*const ITEMIDLIST> = items.iter().map(|item| item.0.cast_const()).collect();
        // SAFETY: `items` keeps every entry of `list` alive throughout. This runs on the main
        // thread, where GPUI has started OLE.
        unsafe {
            let data: IDataObject =
                SHCreateShellItemArrayFromIDLists(&list)?.BindToHandler(None, &BHID_DataObject)?;
            // With no drop source of ours the shell supplies one, pictures of the files included.
            SHDoDragDrop(None, &data, None::<&IDropSource>, DROPEFFECT_COPY)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    pub fn available(_: &Window, _: &App) -> bool {
        false
    }

    pub fn start(_: Vec<std::path::PathBuf>, _: &Window, _: &App) {}
}
