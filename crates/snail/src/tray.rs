//! The notification-area icon that stands in for a closed window (backlogv2 S7.4).
//!
//! The icon has a hidden window of its own rather than sharing the main one: opening its menu must
//! make the owner the foreground window, which would otherwise pull Snail to the front. What the
//! user picks goes through a channel, so nothing touches GPUI from inside a window procedure.

/// What the user asked of the icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Open,
    Compose,
    Quit,
}

pub use platform::{events, hide_window, is_shown, remove, set_unread, show, unhide_window};

/// The icon's tooltip.
#[cfg(any(test, target_os = "windows"))]
fn tooltip(unread: i64) -> String {
    if unread > 0 {
        format!("Snail: {unread} unread")
    } else {
        "Snail".into()
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::cell::{Cell, RefCell};

    use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
    use windows::Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                GetCursorPos, GetSystemMetrics, HICON, IDI_APPLICATION, IMAGE_ICON,
                LR_DEFAULTCOLOR, LoadIconW, LoadImageW, MF_SEPARATOR, MF_STRING, PostMessageW,
                RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SW_HIDE, SW_SHOW,
                SetForegroundWindow, ShowWindowAsync, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
                TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_NULL, WNDCLASSW, WS_EX_TOOLWINDOW,
                WS_POPUP,
            },
        },
    };
    use windows::core::{PCWSTR, w};

    use super::Event;

    const CALLBACK: u32 = WM_APP + 1;
    const ICON: u32 = 1;
    /// Pressing Enter on the icon; `NIN_SELECT` with the keyboard bit (shellapi.h).
    const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
    /// The icon in `assets/windows/snail.rc`.
    const RESOURCE: usize = 101;

    thread_local! {
        static OWNER: Cell<isize> = const { Cell::new(0) };
        static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
        static SHOWN: Cell<bool> = const { Cell::new(false) };
        static HIDDEN: Cell<bool> = const { Cell::new(false) };
        static UNREAD: Cell<i64> = const { Cell::new(0) };
        static EVENTS: RefCell<Option<UnboundedSender<Event>>> = const { RefCell::new(None) };
    }

    /// The icon's requests, from now on.
    pub fn events() -> UnboundedReceiver<Event> {
        let (sender, receiver) = unbounded();
        EVENTS.with(|events| *events.borrow_mut() = Some(sender));
        receiver
    }

    fn send(event: Event) {
        EVENTS.with(|events| {
            if let Some(events) = &*events.borrow() {
                let _ = events.unbounded_send(event);
            }
        });
    }

    fn instance() -> HINSTANCE {
        // SAFETY: A null name asks for this process's own module, which is never unloaded.
        unsafe { GetModuleHandleW(None) }
            .map(Into::into)
            .unwrap_or_default()
    }

    /// The hidden window that owns the icon, made on first use. A message-only window would not
    /// hear Explorer announce a new taskbar.
    fn owner() -> Option<HWND> {
        let existing = OWNER.get();
        if existing != 0 {
            return Some(HWND(existing as *mut _));
        }
        let class = w!("SnailTrayOwner");
        // SAFETY: The class name is static, `owner_proc` matches WNDPROC, and the window belongs
        // to this thread, whose message loop GPUI runs. It lives until the process ends.
        unsafe {
            TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(owner_proc),
                hInstance: instance(),
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class,
                w!("Snail"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance()),
                None,
            )
            .map_err(|error| log::warn!("could not create the tray icon's window: {error}"))
            .ok()?;
            OWNER.set(hwnd.0 as isize);
            Some(hwnd)
        }
    }

    fn icon() -> HICON {
        // SAFETY: The resource id is one this program embeds. LoadImageW returns an icon that the
        // caller owns; it is loaded once per icon shown and kept for the life of the process.
        unsafe {
            LoadImageW(
                Some(instance()),
                PCWSTR(RESOURCE as *const u16),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            )
            .map(|handle| HICON(handle.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
        }
    }

    fn data(owner: HWND) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: owner,
            uID: ICON,
            uFlags: NIF_TIP | NIF_SHOWTIP,
            ..Default::default()
        };
        let room = data.szTip.len() - 1;
        for (slot, unit) in data
            .szTip
            .iter_mut()
            .zip(super::tooltip(UNREAD.get()).encode_utf16().take(room))
        {
            *slot = unit;
        }
        data
    }

    pub fn is_shown() -> bool {
        SHOWN.get()
    }

    /// Put the icon in the notification area. Returns whether it is there.
    pub fn show() -> bool {
        if SHOWN.get() {
            return true;
        }
        let Some(owner) = owner() else {
            return false;
        };
        add(owner)
    }

    fn add(owner: HWND) -> bool {
        thread_local!(static LOADED: HICON = icon());
        let mut data = data(owner);
        data.uFlags |= NIF_MESSAGE | NIF_ICON;
        data.uCallbackMessage = CALLBACK;
        data.hIcon = LOADED.with(|icon| *icon);
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `data` is a complete NOTIFYICONDATAW naming this thread's own window.
        let shown = unsafe {
            Shell_NotifyIconW(NIM_ADD, &data).as_bool()
                && Shell_NotifyIconW(NIM_SETVERSION, &data).as_bool()
        };
        SHOWN.set(shown);
        if !shown {
            log::warn!("Windows did not accept the tray icon");
        }
        shown
    }

    pub fn remove() {
        if SHOWN.replace(false) {
            let data = data(HWND(OWNER.get() as *mut _));
            // SAFETY: Names the icon `add` registered.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        }
    }

    /// The same count as the taskbar badge, which is out of sight while the window is hidden.
    pub fn set_unread(unread: i64) {
        if UNREAD.replace(unread) != unread && SHOWN.get() {
            let data = data(HWND(OWNER.get() as *mut _));
            // SAFETY: Names the icon `add` registered.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    fn handle(window: &gpui_kit::Window) -> Option<HWND> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
            _ => None,
        }
    }

    /// Hide the window, returning whether it could be.
    pub fn hide_window(window: &gpui_kit::Window) -> bool {
        let Some(hwnd) = handle(window) else {
            return false;
        };
        HIDDEN.set(true);
        // SAFETY: A live window. Asynchronous, so GPUI is not re-entered while it is updating.
        let _ = unsafe { ShowWindowAsync(hwnd, SW_HIDE) };
        true
    }

    /// Undo [`hide_window`]; `SW_SHOW` keeps a maximized window maximized. A window that has never
    /// been shown is left to GPUI, which still holds the place it should open at.
    pub fn unhide_window(window: &gpui_kit::Window) {
        if HIDDEN.replace(false)
            && let Some(hwnd) = handle(window)
        {
            // SAFETY: As for `hide_window`.
            let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOW) };
        }
    }

    fn menu(owner: HWND) {
        const OPEN: usize = 1;
        const COMPOSE: usize = 2;
        const QUIT: usize = 3;
        // SAFETY: The menu is created, shown and destroyed here, on the owner's thread. Making the
        // owner foreground first, and posting WM_NULL after, is what lets a click elsewhere
        // dismiss it (documented under TrackPopupMenu).
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open Snail"));
            let _ = AppendMenuW(menu, MF_STRING, COMPOSE, w!("New message"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, QUIT, w!("Quit Snail"));
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            let _ = SetForegroundWindow(owner);
            let chosen = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                at.x,
                at.y,
                None,
                owner,
                None,
            );
            let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            chosen.0 as usize
        };
        match chosen {
            OPEN => send(Event::Open),
            COMPOSE => send(Event::Compose),
            QUIT => send(Event::Quit),
            _ => {}
        }
    }

    unsafe extern "system" fn owner_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == CALLBACK {
            match lparam.0 as u32 & 0xffff {
                NIN_SELECT | NIN_KEYSELECT => send(Event::Open),
                WM_CONTEXTMENU => menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        // Explorer restarted, and its new taskbar has none of the old icons.
        // It says the same after a change of scaling, when they are still there.
        if message != 0 && message == TASKBAR_CREATED.get() && SHOWN.get() {
            remove();
            if !add(hwnd) {
                // Without an icon a hidden window could not be reached again.
                send(Event::Open);
            }
        }
        // SAFETY: Forwards the original message.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use futures::channel::mpsc::{UnboundedReceiver, unbounded};

    use super::Event;

    pub fn events() -> UnboundedReceiver<Event> {
        unbounded().1
    }

    pub fn show() -> bool {
        false
    }

    pub fn remove() {}

    pub fn is_shown() -> bool {
        false
    }

    pub fn set_unread(_unread: i64) {}

    pub fn hide_window(_window: &gpui_kit::Window) -> bool {
        false
    }

    pub fn unhide_window(_window: &gpui_kit::Window) {}
}

#[cfg(test)]
mod tests {
    use super::tooltip;

    #[test]
    fn the_tooltip_counts_unread_only_when_there_is_some() {
        assert_eq!(tooltip(0), "Snail");
        assert_eq!(tooltip(-1), "Snail");
        assert_eq!(tooltip(12), "Snail: 12 unread");
    }
}
