//! The window shown when the store cannot be opened (backlogv2 S3.1). An empty mailbox in its
//! place would look as if the mail were gone, and anything written there would be lost.

use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::component::TitleBar;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::diagnostics;
use snail_core::paths::Paths;
use snail_core::store::OpenError;
use snail_ui::text::TextRole;
use snail_ui::words::tr;
use snail_ui::{tr, words};

use crate::message_actions::button;
use crate::style;

/// Passed to the next launch after the person chose to upgrade without a copy.
pub const WITHOUT_BACKUP: &str = "--upgrade-without-backup";

struct Problem {
    title: &'static str,
    body: String,
    detail: String,
    /// Offer to go ahead without the copy.
    can_skip: bool,
    paths: Paths,
}

fn describe(error: &OpenError) -> (&'static str, String, bool) {
    match error {
        OpenError::NoRoomForBackup { needed, available } => (
            "Not enough space to upgrade safely",
            tr!("Before this version changes your mail database, it makes a copy of it. That needs {needed} and {free} is free. Nothing has been changed. Free some space and try again.", needed = size_label(*needed), free = size_label(*available)),
            true,
        ),
        OpenError::UpgradeFailed { restored: true, .. } => (
            "The upgrade didn’t work",
            tr("This version could not convert your mail database. The database is back as it was, so the version of Snail you used before still opens it.").into(),
            false,
        ),
        OpenError::UpgradeFailed {
            restored: false, ..
        } => (
            "The upgrade didn’t work",
            tr("This version could not convert your mail database, and the copy could not be put back. Copies are in the backups folder beside the database. Nothing has been deleted.").into(),
            false,
        ),
        OpenError::Other(_) => (
            "Your mail database can’t be opened",
            tr("Nothing has been changed or deleted. The reason is below. If a disk is full or missing, fix that and try again.").into(),
            false,
        ),
    }
}

fn size_label(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if bytes >= 1024 * MB {
        tr!(
            "{number} GB",
            number = words::decimal(bytes as f64 / (1024 * MB) as f64, 1)
        )
    } else {
        tr!("{number} MB", number = bytes.div_ceil(MB))
    }
}

/// Open the window. The caller has set up fonts and the theme.
pub fn open(paths: Paths, error: &OpenError, cx: &mut App) {
    let (title, body, can_skip) = describe(error);
    let reason = match error {
        OpenError::NoRoomForBackup { .. } => String::new(),
        OpenError::UpgradeFailed { error, .. } | OpenError::Other(error) => format!("{error:#}"),
    };
    // SQLite repeats the whole statement after the first line.
    let detail = diagnostics::redact(
        reason.lines().next().unwrap_or_default(),
        dirs::home_dir().as_deref(),
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(560.), px(330.)),
            cx,
        ))),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some(snail_core::paths::APP_ID.into()),
        ..TitleBar::window_options()
    };
    let opened = cx.open_window(options, move |window, cx| {
        window.set_window_title("Snail");
        window.on_window_should_close(cx, |_, cx| {
            cx.quit();
            true
        });
        let view = cx.new(|_| Problem {
            title,
            body,
            detail,
            can_skip,
            paths,
        });
        cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
    });
    if let Err(error) = opened {
        log::error!("could not show the store problem: {error:#}");
        cx.quit();
    }
}

/// Start Snail again after this process has let go of the store and the instance lock.
fn relaunch(argument: Option<&'static str>, cx: &mut App) {
    let Ok(program) = std::env::current_exe() else {
        cx.quit();
        return;
    };
    cx.on_app_quit(move |_| {
        let mut command = std::process::Command::new(&program);
        command.args(argument).env(RETRY_ENV, "1");
        if let Err(error) = command.spawn() {
            log::error!("could not start Snail again: {error}");
        }
        async {}
    })
    .detach();
    cx.quit();
}

/// Delete Snail's folders in a second process, once this one has closed them.
pub const WIPE: &str = "--remove-local-data";

pub fn wipe_and_quit(cx: &mut App) {
    relaunch(Some(WIPE), cx);
}

/// The second process. Returns the process exit code.
pub fn wipe(paths: &Paths) -> i32 {
    // Holding the lock means no Snail is running, and none starts while this one deletes.
    let lock = paths.config.join("window-instance.lock");
    for _ in 0..60 {
        let free = match std::fs::File::open(&lock) {
            Ok(file) => file.try_lock().is_ok(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if free {
            if crate::background::login::supported()
                && let Err(error) = crate::background::login::set(false)
            {
                log::warn!("could not remove Snail from what starts at login: {error:#}");
            }
            return match snail_core::wipe::remove_all(paths) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Some of Snail’s files could not be deleted: {error}");
                    1
                }
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    eprintln!("Snail is still running, so nothing was deleted.");
    1
}

/// Set for a relaunched process, which waits a moment for the first one to finish.
const RETRY_ENV: &str = "SNAIL_RELAUNCHED";

/// Give the process that started this one time to release its lock.
pub fn wait_if_relaunched() {
    if std::env::var_os(RETRY_ENV).is_some() {
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
}

impl Render for Problem {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let paths = self.paths.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.canvas))
            .text_color(style::color(palette.colors.ink))
            .child(TitleBar::new())
            .child(
                div()
                    .id("store-problem")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_6()
                    .pt_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(style::text(self.title, TextRole::ReadingSubject, cx))
                    .child(style::text(self.body.clone(), TextRole::SidebarItem, cx))
                    .child(style::text(self.detail.clone(), TextRole::ReadingMeta, cx)),
            )
            .child(
                div()
                    .p_5()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .child(button("problem-copy", "Copy diagnostics", cx).on_press(
                        move |_, _, cx| {
                            let text = diagnostics::report(&paths, env!("CARGO_PKG_VERSION"), &[]);
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        },
                    ))
                    .when(self.can_skip, |this| {
                        this.child(
                            button("problem-skip", "Upgrade without a copy", cx)
                                .on_press(|_, _, cx| relaunch(Some(WITHOUT_BACKUP), cx)),
                        )
                    })
                    .child(button("problem-quit", "Quit", cx).on_press(|_, _, cx| cx.quit()))
                    .child(
                        button("problem-retry", "Try again", cx)
                            .on_press(|_, _, cx| relaunch(None, cx)),
                    ),
            )
    }
}
