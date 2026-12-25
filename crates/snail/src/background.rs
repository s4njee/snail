//! Running without a visible window (backlogv2 S7.4): the main window can be closed and opened
//! again while mail, calendars, feeds, Send Later, snoozes and notifications carry on.
//!
//! macOS always works this way, with the app in the Dock. Elsewhere it is a choice in
//! Settings, General, and a tray icon brings the window back. Starting Snail a second time does
//! too, for desktops without a tray.

pub mod login;
mod tray;

use std::rc::Rc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::QuitMode;
use gpui_kit::*;

use crate::crash::SpawnGuarded as _;
use crate::feeds_model::FeedsModel;
use crate::mail_model::MailModel;
use crate::notify::NotificationBackend as _;
use crate::sync_model::{SyncChanged, SyncHub};

/// Starts Snail without its window. Only the login entry passes it.
pub const HIDDEN: &str = "--hidden";

/// How long to wait before looking for due feeds again, whatever they say.
const FEEDS_AT_LEAST: u64 = 60;
const FEEDS_AT_MOST: u64 = 15 * 60;
/// An article older than this is not news.
const NEWS_SECS: i64 = 2 * 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayCommand {
    Show,
    Compose,
    Sync,
    Quit,
}

type OpenWindow = Rc<dyn Fn(&mut App) -> AnyWindowHandle>;

struct Background {
    open: OpenWindow,
    window: Option<WindowId>,
    mail: MailModel,
    feeds: FeedsModel,
    tray: Option<tray::Tray>,
    commands: mpsc::UnboundedSender<TrayCommand>,
    _closed: Subscription,
    _synced: Option<Subscription>,
}

impl Global for Background {}

/// Whether closing the last window leaves Snail running.
pub fn keeps_running(cx: &App) -> bool {
    cfg!(target_os = "macos") || crate::settings::general(cx).keep_running
}

/// Take over opening the main window, and open it unless Snail was started hidden.
pub fn install(
    open: impl Fn(&mut App) -> AnyWindowHandle + 'static,
    mail: MailModel,
    feeds: FeedsModel,
    hidden: bool,
    cx: &mut App,
) {
    let (commands, mut requests) = mpsc::unbounded();
    let closed = cx.on_window_closed(|cx, id| {
        if cx.global::<Background>().window == Some(id) {
            cx.global_mut::<Background>().window = None;
            refresh_badge(cx);
        }
    });
    let synced = SyncHub::global(cx).map(|hub| {
        cx.subscribe(&hub, |_, _: &SyncChanged, cx| {
            if !has_window(cx) {
                refresh_badge(cx);
            }
        })
    });
    cx.set_global(Background {
        open: Rc::new(open),
        window: None,
        mail,
        feeds,
        tray: None,
        commands,
        _closed: closed,
        _synced: synced,
    });
    cx.spawn(async move |cx| {
        while let Some(command) = requests.next().await {
            cx.update(|cx| run(command, cx));
        }
    })
    .detach();
    start_feeds_loop(cx);
    settings_changed(cx);
    // Hidden only makes sense while something keeps Snail running and can show it again.
    if hidden && keeps_running(cx) {
        refresh_badge(cx);
    } else {
        show(cx);
    }
}

fn has_window(cx: &App) -> bool {
    cx.global::<Background>().window.is_some()
}

/// Bring the main window forward, opening it if it was closed. Its listeners are in place when
/// this returns, so a request sent to the sync hub next reaches it.
pub fn show(cx: &mut App) {
    // Before the first window exists there is nothing to bring forward.
    let Some(background) = cx.try_global::<Background>() else {
        cx.activate(true);
        return;
    };
    let current = background.window;
    let window = cx
        .windows()
        .into_iter()
        .find(|window| Some(window.window_id()) == current);
    match window {
        Some(window) => {
            // Fails only while that same window is being updated, when it is in front already.
            window
                .update(cx, |_, window, _| window.activate_window())
                .ok();
        }
        None => {
            let open = background.open.clone();
            let window = open(cx);
            cx.global_mut::<Background>().window = Some(window.window_id());
        }
    }
    cx.activate(true);
}

/// Apply Settings, General: whether closing the window quits, and whether there is a tray icon.
pub fn settings_changed(cx: &mut App) {
    let keep = keeps_running(cx);
    cx.set_quit_mode(if keep {
        QuitMode::Explicit
    } else {
        QuitMode::Default
    });
    let background = cx.global_mut::<Background>();
    if !keep {
        background.tray = None;
    } else if background.tray.is_none() {
        match tray::Tray::start(background.commands.clone()) {
            Ok(tray) => background.tray = tray,
            Err(error) => log::warn!("could not show the tray icon: {error:#}"),
        }
    }
}

/// The unread count, for the tray icon's tooltip.
pub fn set_unread(unread: i64, cx: &App) {
    if let Some(tray) = cx
        .try_global::<Background>()
        .and_then(|background| background.tray.as_ref())
    {
        tray.set_unread(unread);
    }
}

fn run(command: TrayCommand, cx: &mut App) {
    match command {
        TrayCommand::Show => show(cx),
        TrayCommand::Compose => {
            let mail = cx.global::<Background>().mail.clone();
            crate::compose::open(mail, Default::default(), cx);
            cx.activate(true);
        }
        TrayCommand::Sync => {
            if let Some(hub) = SyncHub::global(cx) {
                hub.update(cx, |hub, cx| hub.sync_now(cx));
            }
        }
        TrayCommand::Quit => cx.quit(),
    }
}

/// With no main window to count for it, work out the unread badge here.
fn refresh_badge(cx: &mut App) {
    let background = cx.global::<Background>();
    let (mail, feeds) = (background.mail.clone(), background.feeds.clone());
    let prefs = crate::settings::feeds(cx);
    let task = cx.background_executor().spawn_guarded(async move {
        (
            mail.unread_in_inboxes(),
            (prefs.show && prefs.in_badge).then(|| feeds.unread()),
        )
    });
    cx.spawn(async move |cx| {
        let (mail, feeds) = task.await;
        cx.update(|cx| {
            if !has_window(cx) {
                show_badge(mail, feeds, cx);
            }
        });
    })
    .detach();
}

/// Put the combined count on the Dock, taskbar or launcher, and in the tray.
pub fn show_badge(mail: i64, feeds: Option<i64>, cx: &App) {
    let reminders = crate::settings::calendar(cx).reminders_in_badge.then(|| {
        crate::reminder_model::ReminderHub::global(cx)
            .map_or(0, |hub| hub.read(cx).glance().due_today)
    });
    let unread = crate::dock::combined_count(mail, feeds, reminders);
    crate::dock::set_unread(unread);
    set_unread(unread, cx);
}

/// The Feeds workspace refreshes feeds while the window is open. This does while it is not.
fn start_feeds_loop(cx: &mut App) {
    cx.spawn(async move |cx| {
        let mut wait = FEEDS_AT_LEAST;
        loop {
            cx.background_executor()
                .timer(Duration::from_secs(wait))
                .await;
            wait = FEEDS_AT_LEAST;
            let model = cx.update(|cx| {
                (!has_window(cx) && crate::settings::feeds_enabled(cx))
                    .then(|| cx.global::<Background>().feeds.clone())
            });
            let Some(model) = model else { continue };
            let started = chrono::Utc::now().timestamp();
            let (fresh, due) = cx
                .background_executor()
                .spawn_guarded(async move {
                    let new = model
                        .refresh_due()
                        .iter()
                        .any(|report| report.new_items > 0);
                    let mut fresh = Vec::new();
                    if new {
                        fresh = model.items_to_notify(started);
                        fresh.retain(|item| item.published >= started - NEWS_SECS);
                        model.fetch_pending_full_articles();
                    }
                    (fresh, model.seconds_until_due())
                })
                .await;
            wait = due.map_or(FEEDS_AT_MOST, |seconds| seconds.max(0) as u64);
            wait = wait.clamp(FEEDS_AT_LEAST, FEEDS_AT_MOST);
            cx.update(|cx| {
                for note in crate::notify::new_articles(&fresh) {
                    cx.post_notification(note);
                }
                if !has_window(cx) {
                    refresh_badge(cx);
                }
            });
        }
    })
    .detach();
}

/// "Mark as read" on an article's notification while no window is there to do it. False when
/// there is one.
pub fn mark_article_read(id: i64, cx: &mut App) -> bool {
    if has_window(cx) {
        return false;
    }
    let feeds = cx.global::<Background>().feeds.clone();
    let task = cx
        .background_executor()
        .spawn_guarded(async move { feeds.set_read(&[id], true) });
    cx.spawn(async move |cx| {
        task.await;
        cx.update(refresh_badge);
    })
    .detach();
    true
}
