//! The tray icon. Linux speaks StatusNotifierItem over D-Bus; Windows has its notification area.
//! macOS has none: a closed Snail stays in the Dock.

#[cfg(any(target_os = "linux", target_os = "windows"))]
use super::TrayCommand;
#[cfg(any(test, target_os = "linux", target_os = "windows"))]
use snail_ui::tr;

#[cfg(any(target_os = "linux", target_os = "windows"))]
const ICON: &[u8] = include_bytes!("../../../../packaging/tray.png");

#[cfg(any(test, target_os = "linux", target_os = "windows"))]
fn tooltip(unread: i64) -> String {
    match unread {
        ..=0 => "Snail".into(),
        count => tr!("Snail: {count} unread", count = count),
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
const MENU: [(&str, TrayCommand); 4] = [
    ("Open Snail", TrayCommand::Show),
    ("New message", TrayCommand::Compose),
    ("Get new mail", TrayCommand::Sync),
    ("Quit Snail", TrayCommand::Quit),
];

#[cfg(target_os = "linux")]
pub use linux::Tray;
#[cfg(target_os = "macos")]
pub use macos::Tray;
#[cfg(target_os = "windows")]
pub use windows::Tray;

#[cfg(target_os = "linux")]
mod linux {
    use super::{ICON, MENU, TrayCommand, tooltip};
    use anyhow::Result;
    use futures::channel::mpsc::UnboundedSender;
    use ksni::blocking::{Handle, TrayMethods as _};
    use ksni::menu::{MenuItem, StandardItem};

    struct Item {
        commands: UnboundedSender<TrayCommand>,
        icon: Vec<ksni::Icon>,
        unread: i64,
    }

    impl Item {
        fn send(&self, command: TrayCommand) {
            self.commands.unbounded_send(command).ok();
        }
    }

    impl ksni::Tray for Item {
        fn id(&self) -> String {
            snail_core::paths::APP_ID.into()
        }

        fn title(&self) -> String {
            "Snail".into()
        }

        fn category(&self) -> ksni::Category {
            ksni::Category::Communications
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icon.clone()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: tooltip(self.unread),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.send(TrayCommand::Show);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            MENU.into_iter()
                .map(|(label, command)| {
                    StandardItem {
                        label: snail_ui::words::tr(label).into(),
                        activate: Box::new(move |item: &mut Self| item.send(command)),
                        ..Default::default()
                    }
                    .into()
                })
                .collect()
        }
    }

    pub struct Tray(Handle<Item>);

    impl Tray {
        /// Shows as soon as the desktop has a tray, which at login may be after Snail starts.
        pub fn start(commands: UnboundedSender<TrayCommand>) -> Result<Option<Self>> {
            let image = image::load_from_memory(ICON)?.into_rgba8();
            let (width, height) = (image.width() as i32, image.height() as i32);
            let mut data = image.into_raw();
            // The protocol wants ARGB.
            for pixel in data.chunks_exact_mut(4) {
                pixel.rotate_right(1);
            }
            let item = Item {
                commands,
                icon: vec![ksni::Icon {
                    width,
                    height,
                    data,
                }],
                unread: 0,
            };
            Ok(Some(Self(
                item.assume_sni_available(true)
                    .disable_dbus_name(super::super::login::sandboxed())
                    .spawn()?,
            )))
        }

        pub fn set_unread(&self, unread: i64) {
            let handle = self.0.clone();
            // Waits for the tray's own thread, so not on this one.
            std::thread::spawn(move || handle.update(|item| item.unread = unread));
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            // Not waited for: the icon goes when the desktop hears about it.
            drop(self.0.shutdown());
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{ICON, MENU, TrayCommand, tooltip};
    use anyhow::{Context as _, Result};
    use futures::channel::mpsc::UnboundedSender;
    use std::sync::Arc;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    pub struct Tray(TrayIcon);

    impl Tray {
        /// On the main thread, whose message loop serves the icon's hidden window.
        pub fn start(commands: UnboundedSender<TrayCommand>) -> Result<Option<Self>> {
            let image = image::load_from_memory(ICON)?.into_rgba8();
            let (width, height) = image.dimensions();
            let icon = Icon::from_rgba(image.into_raw(), width, height)?;
            let menu = Menu::new();
            let mut items = Vec::new();
            for (label, command) in MENU {
                let item = MenuItem::new(label, true, None);
                menu.append(&item)
                    .context("could not build the tray menu")?;
                items.push((item.id().clone(), command));
            }
            let chosen = commands.clone();
            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                if let Some((_, command)) = items.iter().find(|(id, _)| *id == event.id) {
                    chosen.unbounded_send(*command).ok();
                }
            })));
            TrayIconEvent::set_event_handler(Some(move |event| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    commands.unbounded_send(TrayCommand::Show).ok();
                }
            }));
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .with_tooltip(tooltip(0))
                .with_icon(icon)
                .build()?;
            Ok(Some(Self(tray)))
        }

        pub fn set_unread(&self, unread: i64) {
            if let Err(error) = self.0.set_tooltip(Some(tooltip(unread))) {
                log::warn!("could not update the tray icon: {error}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::super::TrayCommand;
    use futures::channel::mpsc::UnboundedSender;

    pub struct Tray;

    impl Tray {
        pub fn start(_: UnboundedSender<TrayCommand>) -> anyhow::Result<Option<Self>> {
            Ok(None)
        }

        pub fn set_unread(&self, _: i64) {}
    }
}

#[cfg(test)]
mod tests {
    use super::tooltip;

    #[test]
    fn the_tooltip_counts_only_when_something_is_unread() {
        assert_eq!(tooltip(0), "Snail");
        assert_eq!(tooltip(-1), "Snail");
        assert_eq!(tooltip(12), "Snail: 12 unread");
    }
}
