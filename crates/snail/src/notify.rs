//! New-mail notifications (plan.md E16.8), posted through GPUI's system notifications.
//!
//! macOS delivers these only to a bundled app — `scripts/bundle.sh` — so under `cargo run` GPUI
//! logs "not running from an app bundle" and drops them. The first one asks for permission;
//! Do Not Disturb and Focus are the system's to apply.

use crate::crash::SpawnGuarded as _;
use gpui_kit::{SharedString, SystemNotification};
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};

use crate::feeds_model::FeedItemRow;
use crate::mail_model::MessageRow;

#[cfg(target_os = "windows")]
mod windows_mail;

/// One app-facing notification backend. GPUI selects the native macOS/Windows/Linux delivery
/// path; the OS remains responsible for Do Not Disturb / Focus policy.
pub trait NotificationBackend {
    fn post_notification(&mut self, note: Note);
}

impl NotificationBackend for gpui_kit::App {
    fn post_notification(&mut self, note: Note) {
        post_note(note, self);
    }
}

impl<T: 'static> NotificationBackend for gpui_kit::Context<'_, T> {
    fn post_notification(&mut self, note: Note) {
        post_note(note, self);
    }
}

fn post_note(note: Note, cx: &mut gpui_kit::App) {
    #[cfg(target_os = "windows")]
    if let Some(token) = mail_alert_from_tag(&note.tag)
        && windows_mail::show_installed(token, &note)
    {
        return;
    }
    cx.show_system_notification(note.into());
}

/// Ask for permission to notify **and badge the app icon**, once, at launch. GPUI requests only
/// alerts and sounds when it posts its first notification; macOS then treats badges as off for
/// Snail and the Dock silently hides the unread label. Asking first, with all three, gets the one
/// prompt right. macOS prompts only the first time: if permission was already granted without
/// badges, it stays that way until the user turns on "Badge application icon" in System Settings →
/// Notifications → Snail.
pub fn request_permission() {
    platform::request_permission();
}

#[cfg(target_os = "macos")]
mod platform {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSBundle, NSError};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNNotificationSetting, UNNotificationSettings,
        UNUserNotificationCenter,
    };

    pub fn request_permission() {
        // Outside an app bundle `currentNotificationCenter` aborts the process (GPUI guards the
        // same way), so a `cargo run` build skips this.
        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            return;
        }
        let completion = RcBlock::new(|granted: Bool, error: *mut NSError| {
            // SAFETY: when non-null, `error` is a valid `NSError` for the callback's duration.
            if let Some(error) = unsafe { error.as_ref() } {
                log::warn!(
                    "notification permission failed: {}",
                    error.localizedDescription()
                );
            } else {
                log::info!("notification permission granted: {}", granted.as_bool());
            }
        });
        let center = UNUserNotificationCenter::currentNotificationCenter();
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Sound
                | UNAuthorizationOptions::Badge,
            &completion,
        );
        // Say so when badges are off, because the Dock gives no sign: the label is set and simply
        // not drawn.
        let report = RcBlock::new(|settings: std::ptr::NonNull<UNNotificationSettings>| {
            // SAFETY: the settings object is valid for the callback's duration.
            let settings = unsafe { settings.as_ref() };
            if settings.badgeSetting() == UNNotificationSetting::Enabled {
                log::info!("dock badge allowed");
            } else {
                log::warn!(
                    "dock badge is turned off for Snail (setting {:?}); turn on \"Badge \
                     application icon\" in System Settings → Notifications → Snail",
                    settings.badgeSetting()
                );
            }
        });
        center.getNotificationSettingsWithCompletionHandler(&report);
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn request_permission() {}
}

/// More than this many at once become one summary instead of a burst.
pub(crate) const MAX_INDIVIDUAL: usize = 3;

/// The tag a message's notification carries, so a click can open it and reading it can
/// withdraw it.
pub fn message_tag(id: i64) -> String {
    format!("message:{id}")
}

/// The message a clicked notification refers to; `None` for the summary.
pub fn message_from_tag(tag: &str) -> Option<i64> {
    tag.strip_prefix("message:")?.parse().ok()
}

pub const ARCHIVE_MAIL: &str = "mail-archive";
pub const MARK_MAIL_READ: &str = "mail-mark-read";
pub const REPLY_MAIL: &str = "mail-reply";

pub fn mail_alert_tag(token: &str) -> String {
    format!("mail-alert:{token}")
}

pub fn mail_alert_from_tag(tag: &str) -> Option<&str> {
    let token = tag.strip_prefix("mail-alert:")?;
    snail_core::store::valid_alert_token(token).then_some(token)
}

fn mail_action(action: Option<&str>) -> Option<snail_core::store::AlertAction> {
    use snail_core::store::AlertAction;
    match action {
        None => Some(AlertAction::Open),
        Some(ARCHIVE_MAIL) => Some(AlertAction::Archive),
        Some(MARK_MAIL_READ) => Some(AlertAction::MarkRead),
        Some(REPLY_MAIL) => Some(AlertAction::Reply),
        _ => None,
    }
}

const MAIL_ACTION_URL: &str = "snail-mail://notification/";

/// Only opaque tokens and known action names cross the installer registered URL handler.
pub fn parse_mail_action_url(url: &str) -> Option<(String, Option<&'static str>)> {
    let (action, token) = url.strip_prefix(MAIL_ACTION_URL)?.split_once('/')?;
    if !snail_core::store::valid_alert_token(token) {
        return None;
    }
    let action = match action {
        "open" => None,
        "archive" => Some(ARCHIVE_MAIL),
        "read" => Some(MARK_MAIL_READ),
        "reply" => Some(REPLY_MAIL),
        _ => return None,
    };
    Some((token.to_owned(), action))
}

#[cfg(any(target_os = "windows", test))]
fn mail_toast_xml(token: &str, note: &Note) -> String {
    fn escape(value: &str) -> String {
        value
            .chars()
            .filter(|ch| matches!(ch, '\n' | '\r' | '\t') || !ch.is_control())
            .collect::<String>()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }
    let title = escape(&note.title);
    let body = escape(&note.body);
    let archive = escape(tr("Archive"));
    let mark = escape(tr("Mark as read"));
    let reply = escape(tr("Reply"));
    format!(
        r#"<toast activationType="protocol" launch="{MAIL_ACTION_URL}open/{token}">
      <visual><binding template="ToastGeneric"><text>{title}</text><text>{body}</text></binding></visual>
      <actions>
        <action activationType="protocol" content="{archive}" arguments="{MAIL_ACTION_URL}archive/{token}"/>
        <action activationType="protocol" content="{mark}" arguments="{MAIL_ACTION_URL}read/{token}"/>
        <action activationType="protocol" content="{reply}" arguments="{MAIL_ACTION_URL}reply/{token}"/>
      </actions>
      <audio silent="true"/>
    </toast>"#
    )
}

pub fn respond_mail_alert(
    mail: crate::mail_model::MailModel,
    token: String,
    action: Option<&str>,
    cx: &mut gpui_kit::App,
) {
    use snail_core::store::{AlertAction, AlertResponse};
    let Some(action) = mail_action(action) else {
        return;
    };
    let tag = mail_alert_tag(&token);
    let model = mail.clone();
    let job = cx.background_executor().spawn_guarded(async move {
        let found = model.respond_mail_alert(&token, action)?;
        let mut draft = None;
        if let Some(AlertResponse::Reply { sender, raw_hash }) = &found {
            draft = Some(model.reply_to_mail_alert(sender, raw_hash)?);
        }
        anyhow::Ok((found, draft))
    });
    cx.spawn(async move |cx| {
        let response = job.await;
        cx.update(|cx| {
            dismiss_mail_alert(&tag, cx);
            match response {
                Ok((Some(AlertResponse::Open(id)), _)) => {
                    crate::background::show(cx);
                    if let Some(hub) = crate::sync_model::SyncHub::global(cx) {
                        hub.update(cx, |hub, cx| hub.open_message(id, cx));
                    }
                }
                Ok((
                    Some(AlertResponse::Triage {
                        message,
                        operation: Some(operation),
                    }),
                    _,
                )) => {
                    if let Some(hub) = crate::sync_model::SyncHub::global(cx) {
                        hub.update(cx, |hub, cx| {
                            hub.finish_mail_notification(message, operation, action, cx)
                        });
                    }
                }
                Ok((Some(AlertResponse::Reply { .. }), Some(draft))) => {
                    cx.activate(true);
                    crate::compose::open(mail, draft, cx);
                }
                Ok(_) => {}
                Err(error) => {
                    log::warn!("A mail notification action could not finish: {error}");
                    if matches!(action, AlertAction::Open | AlertAction::Reply) {
                        cx.activate(true);
                        crate::local_message::show_error(words::error_text(&error), cx);
                    } else {
                        cx.post_notification(Note {
                            tag: "mail-action-failed".into(),
                            title: tr("Mail action didn’t finish").into(),
                            body: tr("Open Snail to try again.").into(),
                            join: None,
                        });
                    }
                }
            }
        });
    })
    .detach();
}

pub fn dismiss_mail_alert(tag: &str, cx: &mut gpui_kit::App) {
    #[cfg(target_os = "windows")]
    if let Some(token) = mail_alert_from_tag(tag) {
        windows_mail::dismiss_installed(token);
    }
    cx.dismiss_system_notification(tag);
}

pub const EVENT_SNOOZE_5: &str = "event-snooze-5";
pub const EVENT_SNOOZE_10: &str = "event-snooze-10";
pub const EVENT_SNOOZE_START: &str = "event-snooze-start";
pub const OPEN_TIMELINE: &str = "open-timeline";

pub fn event_alert_tag(
    item: &snail_core::store::DueReminder,
    can_snooze_until_start: bool,
) -> String {
    format!(
        "event-alert:{}:{}:{}:{}:{}",
        item.event_id,
        item.occurrence_start,
        item.reminder_id,
        item.due_utc,
        u8::from(can_snooze_until_start)
    )
}

pub fn event_alert_from_tag(tag: &str) -> Option<(snail_core::store::DueReminder, bool)> {
    let mut parts = tag.strip_prefix("event-alert:")?.split(':');
    let item = snail_core::store::DueReminder {
        event_id: parts.next()?.parse().ok()?,
        occurrence_start: parts.next()?.parse().ok()?,
        reminder_id: parts.next()?.parse().ok()?,
        due_utc: parts.next()?.parse().ok()?,
        title: String::new(),
    };
    let can_snooze = match parts.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    parts.next().is_none().then_some((item, can_snooze))
}

pub fn morning_summary_tag(day: chrono::NaiveDate) -> String {
    format!("morning-summary:{day}")
}

pub fn morning_summary_from_tag(tag: &str) -> Option<chrono::NaiveDate> {
    tag.strip_prefix("morning-summary:")?.parse().ok()
}

pub fn reminder_from_tag(tag: &str) -> Option<(i64, i64)> {
    if let Some((item, _)) = event_alert_from_tag(tag) {
        return Some((item.event_id, item.occurrence_start));
    }
    // A notification posted by an older build can still open its event.
    let mut parts = tag.strip_prefix("calendar-reminder:")?.split(':');
    let event_id = parts.next()?.parse().ok()?;
    let occurrence_start = parts.next()?.parse().ok()?;
    (parts.next().is_none()).then_some((event_id, occurrence_start))
}

pub fn reminder_item_tag(item: &snail_core::store::ReminderItemDelivery) -> String {
    format!(
        "reminder-item:{}:{}:{}:{}",
        item.id, item.reminder_id, item.due_utc, item.occurrence
    )
}

pub fn reminder_item_from_tag(tag: &str) -> Option<snail_core::store::ReminderItemDelivery> {
    let mut fields = tag.strip_prefix("reminder-item:")?.splitn(4, ':');
    Some(snail_core::store::ReminderItemDelivery {
        id: fields.next()?.parse().ok()?,
        reminder_id: fields.next()?.parse().ok()?,
        due_utc: fields.next()?.parse().ok()?,
        occurrence: fields.next()?.into(),
        title: String::new(),
    })
}

pub const REMINDER_DONE: &str = "reminder-done";
pub const REMINDER_SNOOZE_10: &str = "reminder-snooze-10";
pub const REMINDER_SNOOZE_HOUR: &str = "reminder-snooze-hour";
pub const REMINDER_SNOOZE_MORNING: &str = "reminder-snooze-morning";
pub const REMINDER_OPEN: &str = "reminder-open";

pub fn day_plan_tag(day: chrono::NaiveDate) -> String {
    format!("day-plan:{day}")
}

pub fn day_plan_from_tag(tag: &str) -> Option<chrono::NaiveDate> {
    tag.strip_prefix("day-plan:")?.parse().ok()
}

/// The tag of the "N new messages" summary. Reusing it replaces an older summary.
pub const SUMMARY_TAG: &str = "new-mail";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub tag: String,
    pub title: String,
    pub body: String,
    /// A calendar alert's meeting service (C2.6): the notification gets a "Join …" button.
    pub join: Option<&'static str>,
}

impl From<Note> for SystemNotification {
    fn from(note: Note) -> Self {
        // A single article can be opened or marked read from the notification itself (R7.1).
        let actions = if reminder_item_from_tag(&note.tag).is_some() {
            [
                (REMINDER_DONE, "Done"),
                (REMINDER_SNOOZE_10, "Snooze 10 min"),
                (REMINDER_SNOOZE_HOUR, "Snooze 1 hour"),
                (REMINDER_SNOOZE_MORNING, "Tomorrow morning"),
                (REMINDER_OPEN, "Open"),
            ]
            .into_iter()
            .map(|(id, label)| gpui_kit::SystemNotificationAction {
                id: id.into(),
                label: tr(label).into(),
            })
            .collect()
        } else if day_plan_from_tag(&note.tag).is_some() {
            vec![gpui_kit::SystemNotificationAction {
                id: "plan-day".into(),
                label: tr("Plan my day").into(),
            }]
        } else if morning_summary_from_tag(&note.tag).is_some() {
            vec![gpui_kit::SystemNotificationAction {
                id: OPEN_TIMELINE.into(),
                label: tr("Open Timeline").into(),
            }]
        } else if let Some((_, until_start)) = event_alert_from_tag(&note.tag) {
            let mut actions = vec![
                gpui_kit::SystemNotificationAction {
                    id: EVENT_SNOOZE_5.into(),
                    label: tr("Snooze 5 min").into(),
                },
                gpui_kit::SystemNotificationAction {
                    id: EVENT_SNOOZE_10.into(),
                    label: tr("Snooze 10 min").into(),
                },
            ];
            if until_start {
                actions.push(gpui_kit::SystemNotificationAction {
                    id: EVENT_SNOOZE_START.into(),
                    label: tr("Snooze until start").into(),
                });
            }
            if let Some(service) = note.join {
                actions.insert(
                    0,
                    gpui_kit::SystemNotificationAction {
                        id: JOIN_ACTION.into(),
                        label: tr!("Join {service}", service = service).into(),
                    },
                );
            }
            actions
        } else if let Some(service) = note.join {
            vec![gpui_kit::SystemNotificationAction {
                id: SharedString::from(JOIN_ACTION),
                label: tr!("Join {service}", service = service).into(),
            }]
        } else if mail_alert_from_tag(&note.tag).is_some() {
            [
                (ARCHIVE_MAIL, "Archive"),
                (MARK_MAIL_READ, "Mark as read"),
                (REPLY_MAIL, "Reply"),
            ]
            .into_iter()
            .map(|(id, label)| gpui_kit::SystemNotificationAction {
                id: id.into(),
                label: tr(label).into(),
            })
            .collect()
        } else if feed_item_from_tag(&note.tag).is_some() {
            vec![
                gpui_kit::SystemNotificationAction {
                    id: SharedString::from("open"),
                    label: SharedString::from(tr("Open")),
                },
                gpui_kit::SystemNotificationAction {
                    id: SharedString::from(MARK_READ_ACTION),
                    label: SharedString::from(tr("Mark as read")),
                },
            ]
        } else {
            Vec::new()
        };
        Self {
            tag: SharedString::from(note.tag),
            title: SharedString::from(note.title),
            body: SharedString::from(note.body),
            actions,
        }
    }
}

/// The action that joins a calendar alert's meeting (C2.6).
pub const JOIN_ACTION: &str = "join";

/// The action that marks a notified article read without opening it.
pub const MARK_READ_ACTION: &str = "mark-read";
/// The tag of the "N new articles" summary.
pub const FEEDS_SUMMARY_TAG: &str = "new-articles";

pub fn feed_item_tag(id: i64) -> String {
    format!("feed-item:{id}")
}

pub fn feed_item_from_tag(tag: &str) -> Option<i64> {
    tag.strip_prefix("feed-item:")?.parse().ok()
}

/// What to post for new articles in feeds that notify (R7.1): one note per article, or one
/// summary naming the feeds when several arrive together.
pub fn new_articles(fresh: &[FeedItemRow]) -> Vec<Note> {
    if fresh.len() > MAX_INDIVIDUAL {
        let mut feeds: Vec<String> = Vec::new();
        for row in fresh {
            if !feeds.contains(&row.feed_title) {
                feeds.push(row.feed_title.clone());
            }
        }
        let body = match feeds.as_slice() {
            [one] => tr!("From {one}", one = one),
            [one, two] => tr!("From {one} and {two}", one = one, two = two),
            [one, two, rest @ ..] => trn!(
                rest.len(),
                "From {one}, {two} and {count} other feed",
                "From {one}, {two} and {count} other feeds",
                one = one,
                two = two
            ),
            [] => String::new(),
        };
        return vec![Note {
            tag: FEEDS_SUMMARY_TAG.into(),
            title: trn!(fresh.len(), "{count} new article", "{count} new articles"),
            body,
            join: None,
        }];
    }
    fresh
        .iter()
        .map(|row| Note {
            tag: feed_item_tag(row.id),
            title: snail_ui::preview::single_line(&row.feed_title),
            body: snail_ui::preview::single_line(row.title.as_deref().unwrap_or(tr("New article"))),
            join: None,
        })
        .collect()
}

fn sender(row: &MessageRow) -> String {
    snail_ui::preview::single_line(
        row.from_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(row.from_addr.as_deref())
            .unwrap_or(tr("Unknown sender")),
    )
}

/// What to post for the mail that just arrived: one note per message, or a single summary.
pub fn notes(fresh: &[MessageRow]) -> Vec<Note> {
    if fresh.len() > MAX_INDIVIDUAL {
        let mut senders: Vec<String> = Vec::new();
        for name in fresh.iter().rev().map(sender) {
            if !senders.contains(&name) {
                senders.push(name);
            }
        }
        let body = match senders.as_slice() {
            [one] => tr!("From {one}", one = one),
            [one, two] => tr!("From {one} and {two}", one = one, two = two),
            [one, two, rest @ ..] => trn!(
                rest.len(),
                "From {one}, {two} and {count} other",
                "From {one}, {two} and {count} others",
                one = one,
                two = two
            ),
            [] => String::new(),
        };
        return vec![Note {
            tag: SUMMARY_TAG.into(),
            title: trn!(fresh.len(), "{count} new message", "{count} new messages"),
            body,
            join: None,
        }];
    }
    fresh
        .iter()
        .map(|row| {
            let subject = snail_ui::preview::single_line(
                row.subject.as_deref().unwrap_or(tr("(no subject)")),
            );
            let preview = snail_ui::preview::single_line(row.preview.as_deref().unwrap_or(""));
            let body = if preview.is_empty() {
                subject
            } else {
                format!("{subject}\n{preview}")
            };
            Note {
                tag: message_tag(row.id),
                title: sender(row),
                body,
                join: None,
            }
        })
        .collect()
}

pub fn new_mail(fresh: &[snail_core::store::MailAlert]) -> Vec<Note> {
    let rows = fresh
        .iter()
        .map(|alert| alert.message.clone())
        .collect::<Vec<_>>();
    let mut notes = notes(&rows);
    if fresh.len() <= MAX_INDIVIDUAL {
        for (note, alert) in notes.iter_mut().zip(fresh) {
            if let Some(token) = &alert.token {
                note.tag = mail_alert_tag(token);
            }
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, name: &str, subject: &str) -> MessageRow {
        MessageRow {
            id,
            subject: Some(subject.into()),
            from_name: Some(name.into()),
            from_addr: Some("x@example.com".into()),
            date: Some(0),
            preview: Some("Hello\nthere".into()),
            unread: true,
            body_hash: None,
        }
    }

    fn article(id: i64, feed: &str, title: &str) -> FeedItemRow {
        FeedItemRow {
            id,
            feed_id: 1,
            feed_title: feed.into(),
            title: Some(title.into()),
            author: None,
            link: None,
            published: 0,
            summary: None,
            thumbnail_url: None,
            read: false,
            starred: false,
            updated_after_read: false,
            has_enclosures: false,
        }
    }

    #[test]
    fn event_alert_actions_keep_join_and_only_offer_start_in_the_future() {
        let item = snail_core::store::DueReminder {
            reminder_id: 19,
            event_id: 8,
            occurrence_start: 1700,
            due_utc: 1100,
            title: String::new(),
        };
        let actions = |upcoming| {
            let tag = event_alert_tag(&item, upcoming);
            assert_eq!(event_alert_from_tag(&tag), Some((item.clone(), upcoming)));
            assert_eq!(reminder_from_tag(&tag), Some((8, 1700)));
            let note: SystemNotification = Note {
                tag,
                title: "Planning".into(),
                body: "Calendar reminder".into(),
                join: Some("Zoom"),
            }
            .into();
            note.actions
                .into_iter()
                .map(|action| action.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            actions(true),
            [
                JOIN_ACTION,
                EVENT_SNOOZE_5,
                EVENT_SNOOZE_10,
                EVENT_SNOOZE_START
            ]
        );
        assert_eq!(
            actions(false),
            [JOIN_ACTION, EVENT_SNOOZE_5, EVENT_SNOOZE_10]
        );
        assert_eq!(
            reminder_from_tag("calendar-reminder:8:1700"),
            Some((8, 1700))
        );
    }

    #[test]
    fn new_articles_are_announced_singly_or_grouped_by_feed() {
        let notes = new_articles(&[article(4, "BBC World", "Talks resume")]);
        assert_eq!(notes[0].title, "BBC World");
        assert_eq!(feed_item_from_tag(&notes[0].tag), Some(4));
        let actions = SystemNotification::from(notes[0].clone()).actions;
        assert_eq!(actions.len(), 2, "Open and Mark as read");

        let burst: Vec<_> = (1..=5)
            .map(|id| {
                article(
                    id,
                    ["BBC World", "NYT World", "BBC World", "Ars", "Verge"][id as usize - 1],
                    "t",
                )
            })
            .collect();
        let notes = new_articles(&burst);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "5 new articles");
        assert_eq!(notes[0].body, "From BBC World, NYT World and 2 other feeds");
        assert!(
            SystemNotification::from(notes[0].clone())
                .actions
                .is_empty()
        );
    }

    #[test]
    fn actionable_mail_has_three_native_buttons_and_summary_has_none() {
        let token = "0a23456789abcdef0123456789abcdef".to_owned();
        let alert = snail_core::store::MailAlert {
            message: row(42, "Ada", "An alert"),
            token: Some(token.clone()),
        };
        let note = new_mail(&[alert]).remove(0);
        assert_eq!(mail_alert_from_tag(&note.tag), Some(token.as_str()));
        let note = SystemNotification::from(note);
        assert_eq!(
            note.actions
                .iter()
                .map(|action| action.id.as_ref())
                .collect::<Vec<&str>>(),
            [ARCHIVE_MAIL, MARK_MAIL_READ, REPLY_MAIL]
        );
        assert!(mail_action(Some("join")).is_none());
        assert!(mail_alert_from_tag("mail-alert:../../42").is_none());

        let burst = (1..=4)
            .map(|id| snail_core::store::MailAlert {
                message: row(id, "Ada", "An alert"),
                token: None,
            })
            .collect::<Vec<_>>();
        let summary = new_mail(&burst).remove(0);
        assert_eq!(summary.tag, SUMMARY_TAG);
        assert!(SystemNotification::from(summary).actions.is_empty());
    }

    #[test]
    fn windows_activation_urls_are_opaque_and_xml_is_normal_priority() {
        let token = "0a23456789abcdef0123456789abcdef";
        let note = Note {
            tag: mail_alert_tag(token),
            title: "<& Ada".into(),
            body: "Click \"Example\"".into(),
            join: None,
        };
        let xml = mail_toast_xml(token, &note);
        assert!(xml.contains("&lt;&amp; Ada"));
        assert!(xml.contains("Click &quot;Example&quot;"));
        assert!(!xml.contains("scenario="));
        assert!(!xml.contains("priority="));
        for (key, expected) in [
            ("open", None),
            ("archive", Some(ARCHIVE_MAIL)),
            ("read", Some(MARK_MAIL_READ)),
            ("reply", Some(REPLY_MAIL)),
        ] {
            let url = format!("{MAIL_ACTION_URL}{key}/{token}");
            assert!(xml.contains(&url));
            assert_eq!(parse_mail_action_url(&url), Some((token.into(), expected)));
        }
        assert!(parse_mail_action_url(&format!("{MAIL_ACTION_URL}trash/{token}")).is_none());
        assert!(
            parse_mail_action_url(&format!("{MAIL_ACTION_URL}reply/{token}?redirect=1")).is_none()
        );
    }

    #[test]
    fn a_few_messages_are_announced_one_by_one() {
        let notes = notes(&[row(7, "Ada", "Lunch?"), row(8, "Grace", "Re: compilers")]);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].title, "Ada");
        assert_eq!(notes[0].body, "Lunch?\nHello there");
        assert_eq!(message_from_tag(&notes[1].tag), Some(8));
    }

    #[test]
    fn a_burst_becomes_one_summary_naming_the_newest_senders() {
        let fresh: Vec<_> = (1..=6)
            .map(|id| {
                row(
                    id,
                    ["Ada", "Grace", "Ada", "Linus", "Ken", "Barbara"][id as usize - 1],
                    "s",
                )
            })
            .collect();
        let notes = notes(&fresh);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "6 new messages");
        assert_eq!(notes[0].body, "From Barbara, Ken and 3 others");
        assert_eq!(message_from_tag(&notes[0].tag), None);
    }

    #[test]
    fn a_missing_name_falls_back_to_the_address() {
        let mut anonymous = row(1, "", "Hi");
        anonymous.from_name = None;
        assert_eq!(notes(&[anonymous])[0].title, "x@example.com");
    }

    #[test]
    fn reminder_tags_round_trip_for_click_navigation() {
        assert_eq!(
            reminder_from_tag("calendar-reminder:12:1770000000"),
            Some((12, 1_770_000_000))
        );
        assert_eq!(reminder_from_tag("calendar-reminder:bad:1"), None);
    }
}
