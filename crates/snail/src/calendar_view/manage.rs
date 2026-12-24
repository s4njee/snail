//! Managing calendars from the sidebar (backlog-calendar C1): local calendars, subscriptions,
//! colours and names, moving events by dropping them on a calendar, ICS import and export.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use chrono::Utc;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_services::calendar_management;
use snail_services::pinned_tls::{TrustedCertificate, UntrustedCertificate};

use snail_ui::text::TextRole;

use super::keys::date_for;
use super::{CalendarDrag, CalendarWorkspace, calendar_color};
use crate::calendar_model::{
    CalendarKind, CalendarListItem, ExportRange, ImportPreview, ImportTarget,
};
use crate::style;

/// How often the workspace looks for subscriptions that are due. Each subscription keeps its
/// own interval (a day unless the feed asks otherwise); this is only how often to ask.
const SUBSCRIPTION_CHECK: Duration = Duration::from_secs(15 * 60);

macro_rules! google_holidays {
    ($id:literal) => {
        concat!(
            "https://calendar.google.com/calendar/ical/",
            $id,
            "%23holiday%40group.v.calendar.google.com/public/basic.ics"
        )
    };
}

/// Public holiday calendars offered when subscribing (C1.5). Addresses checked by hand.
const HOLIDAY_CALENDARS: &[(&str, &str)] = &[
    (
        "UK bank holidays (GOV.UK)",
        "https://www.gov.uk/bank-holidays/england-and-wales.ics",
    ),
    ("UK holidays", google_holidays!("en.uk")),
    ("US holidays", google_holidays!("en.usa")),
    ("Canada holidays", google_holidays!("en.canadian")),
    ("Australia holidays", google_holidays!("en.australian")),
    ("Ireland holidays", google_holidays!("en.irish")),
    ("India holidays", google_holidays!("en.indian")),
    ("New Zealand holidays", google_holidays!("en.new_zealand")),
    ("Germany holidays", google_holidays!("en.german")),
    ("France holidays", google_holidays!("en.french")),
    ("Japan holidays", google_holidays!("en.japanese")),
];

/// The sheet open over the calendar, if any.
pub(super) enum ManageSheet {
    NewCalendar {
        name: Entity<InputState>,
        swatch: u8,
        /// The accounts that can hold it, and the chosen one; `None` is this computer.
        accounts: Vec<(i64, String)>,
        account: Option<i64>,
        busy: bool,
        error: Option<String>,
    },
    Subscribe {
        address: Entity<InputState>,
        busy: bool,
        error: Option<String>,
    },
    Edit {
        calendar: CalendarListItem,
        name: Entity<InputState>,
        swatch: u8,
        /// The days to export (C1.4); empty means no limit on that side.
        export_from: Entity<InputState>,
        export_to: Entity<InputState>,
        confirm_delete: bool,
        busy: bool,
        error: Option<String>,
    },
    ConnectCalDav {
        server: Entity<InputState>,
        username: Entity<InputState>,
        password: Entity<InputState>,
        /// Presented by the server and waiting for the user to look at it.
        untrusted: Option<UntrustedCertificate>,
        busy: bool,
        error: Option<String>,
    },
    Import {
        preview: Arc<ImportPreview>,
        /// `None` makes a new calendar named after the file.
        target: Option<i64>,
        busy: bool,
        error: Option<String>,
    },
}

impl ManageSheet {
    fn set_error(&mut self, message: String) {
        match self {
            Self::NewCalendar { error, busy, .. }
            | Self::Subscribe { error, busy, .. }
            | Self::ConnectCalDav { error, busy, .. }
            | Self::Edit { error, busy, .. }
            | Self::Import { error, busy, .. } => {
                *error = Some(message);
                *busy = false;
            }
        }
    }
}

impl CalendarWorkspace {
    pub(super) fn swatch_of(&self, calendar_id: i64) -> u8 {
        self.load
            .as_ref()
            .and_then(|load| load.calendars.iter().find(|item| item.id == calendar_id))
            .map(|item| item.swatch)
            .unwrap_or_else(|| calendar_id.rem_euclid(5) as u8)
    }

    /// Look for due subscriptions now and every few minutes after (C1.5).
    pub(super) fn start_subscription_refresh(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let model = model.clone();
                let reports = cx
                    .background_executor()
                    .spawn_guarded(async move {
                        model.refresh_subscriptions(Utc::now().timestamp(), false)
                    })
                    .await;
                let changed = reports
                    .iter()
                    .any(|report| report.events.is_some() || report.error.is_some());
                if this
                    .update(cx, |this, cx| {
                        if changed {
                            this.request_load(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(SUBSCRIPTION_CHECK).await;
            }
        })
        .detach();
    }

    /// Run a model call off the UI thread, then reload. An error goes back to the open sheet,
    /// or to the sidebar's notice line when no sheet is open.
    fn run_then_reload<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(crate::calendar_model::CalendarModel) -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { work(model) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(value) => done(this, value, cx),
                    Err(error) => {
                        let message = words::error_text(&error);
                        match &mut this.sheet {
                            Some(sheet) => sheet.set_error(message),
                            None => this.notice = Some(message),
                        }
                    }
                }
                this.request_load(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn text_input(
        &mut self,
        placeholder: &'static str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(placeholder))
                .default_value(value)
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_sheet(cx);
                }
            },
        );
        self.sheet_subscriptions.push(sub);
        input.update(cx, |state, cx| state.focus(window, cx));
        input
    }

    pub(super) fn close_sheet(&mut self, cx: &mut Context<Self>) {
        self.sheet = None;
        self.sheet_subscriptions.clear();
        cx.notify();
    }

    pub(super) fn open_new_calendar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_menu_open = false;
        self.sheet_subscriptions.clear();
        let name = self.text_input("Calendar name", "", window, cx);
        let used: Vec<u8> = self
            .load
            .as_ref()
            .map(|load| load.calendars.iter().map(|item| item.swatch).collect())
            .unwrap_or_default();
        let swatch = (0..5u8).find(|swatch| !used.contains(swatch)).unwrap_or(1);
        self.sheet = Some(ManageSheet::NewCalendar {
            name,
            swatch,
            accounts: if self.sync.is_some() {
                self.model.calendar_accounts()
            } else {
                Vec::new()
            },
            account: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    pub(super) fn open_subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_subscribe_link("", window, cx);
    }

    /// The Subscribe sheet with an address filled in: a `webcal:` link another app opened. The
    /// user still chooses to subscribe.
    pub fn open_subscribe_link(&mut self, link: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.add_menu_open = false;
        self.sheet_subscriptions.clear();
        let address = self.text_input("webcal:// or https:// address", link, window, cx);
        self.sheet = Some(ManageSheet::Subscribe {
            address,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    /// Development hook (`SNAIL_OPEN_CALENDAR`): open a calendar sheet without input.
    pub fn dev_open(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        match value {
            "new" => self.open_new_calendar(window, cx),
            "subscribe" => self.open_subscribe(window, cx),
            "caldav" => self.open_connect_caldav(window, cx),
            "menu" => {
                self.add_menu_open = true;
                cx.notify();
            }
            // Views: `month`, `week`, `day`, `agenda`.
            "month" => self.set_view(snail_ui::calendar::CalendarView::Month, cx),
            "week" => self.set_view(snail_ui::calendar::CalendarView::Week, cx),
            "day" => self.set_view(snail_ui::calendar::CalendarView::Day, cx),
            "timeline" => self.set_view(snail_ui::calendar::CalendarView::Timeline, cx),
            "agenda" => self.set_view(snail_ui::calendar::CalendarView::Agenda, cx),
            // A new event at 10:00 today, in Week.
            "new-event" => {
                self.set_view(snail_ui::calendar::CalendarView::Week, cx);
                self.open_new_editor(self.today, 600, window, cx);
            }
            // Reminders (C3): `inbox`, `today`, `project:<id>`, `label:<name>`, `edit:<id>`.
            "inbox" => self.show_reminders(snail_core::store::ReminderList::Inbox, window, cx),
            "today" => {
                let today = self.today.to_naive();
                self.show_reminders(snail_core::store::ReminderList::Today(today), window, cx)
            }
            "upcoming" => self.show_upcoming(window, cx),
            "completed" => self.show_completed(window, cx),
            other if other.starts_with("find-reminders:") => {
                self.find_reminders(&other["find-reminders:".len()..], window, cx);
            }
            other if other.starts_with("saved-filter:") => {
                if let Ok(id) = other["saved-filter:".len()..].parse() {
                    self.show_reminders(
                        snail_core::store::ReminderList::SavedFilter(id),
                        window,
                        cx,
                    );
                }
            }
            other if other.starts_with("project:") => {
                if let Ok(id) = other["project:".len()..].parse() {
                    self.show_reminders(snail_core::store::ReminderList::Project(id), window, cx)
                }
            }
            other if other.starts_with("label:") => self.show_reminders(
                snail_core::store::ReminderList::Label(other["label:".len()..].to_string()),
                window,
                cx,
            ),
            other if other.starts_with("edit:") => {
                if let Ok(id) = other["edit:".len()..].parse() {
                    self.show_reminders(snail_core::store::ReminderList::Inbox, window, cx);
                    self.open_reminder_editor(id, window, cx);
                }
            }
            // `sub:<address>` subscribes straight away.
            other if other.starts_with("sub:") => {
                self.subscribe_to(other["sub:".len()..].to_string(), None, cx);
            }
            // The keyboard's overlays (C2.1): `keys`, `goto:<text>`, `search:<text>`,
            // `quick-event:<text>`.
            other => {
                self.dev_key(other, window, cx);
            }
        }
    }

    /// Connect Fastmail, Nextcloud, Radicale or any CalDAV server (C1.6).
    pub fn open_connect_caldav(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_menu_open = false;
        self.sheet_subscriptions.clear();
        let server = self.text_input("Server, e.g. https://caldav.fastmail.com", "", window, cx);
        let username = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Username")));
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Password or app password"))
                .masked(true)
        });
        for input in [&username, &password] {
            let sub = cx.subscribe_in(
                input,
                window,
                |this: &mut Self, _state, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_sheet(cx);
                    }
                },
            );
            self.sheet_subscriptions.push(sub);
        }
        self.sheet = Some(ManageSheet::ConnectCalDav {
            server,
            username,
            password,
            untrusted: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    fn connect_caldav(
        &mut self,
        server: String,
        username: String,
        password: String,
        trust: Option<TrustedCertificate>,
        cx: &mut Context<Self>,
    ) {
        let Some(hub) = self.sync.clone() else {
            if let Some(sheet) = &mut self.sheet {
                sheet.set_error(tr("Snail cannot connect accounts right now.").into());
            }
            return;
        };
        let task = hub.update(cx, |hub, cx| {
            hub.connect_caldav(server, username, password, trust, cx)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(count) => {
                        this.notice = Some(trn!(
                            count,
                            "Connected: {count} calendar. Events arrive with the first sync.",
                            "Connected: {count} calendars. Events arrive with the first sync."
                        ));
                        this.close_sheet(cx);
                    }
                    Err(error) => match (
                        &mut this.sheet,
                        error.downcast_ref::<UntrustedCertificate>(),
                    ) {
                        (
                            Some(ManageSheet::ConnectCalDav {
                                untrusted, busy, ..
                            }),
                            Some(found),
                        ) => {
                            *untrusted = Some(found.clone());
                            *busy = false;
                        }
                        (Some(sheet), _) => sheet.set_error(words::error_text(&error)),
                        (None, _) => {}
                    },
                }
                this.request_load(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn open_calendar_settings(
        &mut self,
        calendar_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(calendar) = self
            .load
            .as_ref()
            .and_then(|load| load.calendars.iter().find(|item| item.id == calendar_id))
            .cloned()
        else {
            return;
        };
        self.sheet_subscriptions.clear();
        let name = self.text_input("Calendar name", &calendar.name, window, cx);
        let export_from = cx.new(|cx| InputState::new(window, cx).placeholder(tr("First day")));
        let export_to = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Last day")));
        self.sheet = Some(ManageSheet::Edit {
            swatch: calendar.swatch,
            export_from,
            export_to,
            calendar,
            name,
            confirm_delete: false,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    /// Pick a calendar file and show what it holds before importing (C1.4).
    pub fn open_import(&mut self, cx: &mut Context<Self>) {
        self.add_menu_open = false;
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Import calendar"))
            .add_filter(tr("Calendar"), &["ics", "ical", "ifb", "icalendar"])
            .pick_file()
        else {
            cx.notify();
            return;
        };
        self.open_import_file(path, cx);
    }

    /// Preview a calendar file the user opened from the file manager (C1.4).
    pub fn open_import_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.preview_import(move |model| model.read_import(&path), cx);
    }

    /// Preview a calendar attached to a message (C1.4).
    pub fn open_import_attachment(
        &mut self,
        name: String,
        raw: Arc<Vec<u8>>,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        self.preview_import(
            move |model| {
                let bytes = snail_core::mime::attachment_bytes(&raw, index)
                    .context("That attachment is unavailable.")?;
                model.read_import_bytes(Path::new(&name), &bytes)
            },
            cx,
        );
    }

    /// Preview the calendar part of a message.
    pub fn open_import_bytes(&mut self, name: String, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.preview_import(
            move |model| model.read_import_bytes(Path::new(&name), &bytes),
            cx,
        );
    }

    fn preview_import(
        &mut self,
        read: impl FnOnce(crate::calendar_model::CalendarModel) -> anyhow::Result<ImportPreview>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        self.close_sheet(cx);
        self.run_then_reload(
            read,
            |this, preview, cx| {
                let target = this.load.as_ref().and_then(|load| {
                    // Import into a calendar of the same name if there is one.
                    let name = preview.suggested_name();
                    let mut writable = load.calendars.iter().filter(|item| !item.read_only);
                    let named = writable
                        .clone()
                        .find(|item| item.name.eq_ignore_ascii_case(&name));
                    // One event, as from a mail, does not need a calendar of its own.
                    let single = preview.parsed.events.len() == 1;
                    named
                        .or_else(|| single.then(|| writable.next()).flatten())
                        .map(|item| item.id)
                });
                this.sheet = Some(ManageSheet::Import {
                    preview: Arc::new(preview),
                    target,
                    busy: false,
                    error: None,
                });
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn export_calendar(&mut self, calendar: &CalendarListItem, cx: &mut Context<Self>) {
        let range = match self.export_range(cx) {
            Ok(range) => range,
            Err(message) => {
                if let Some(sheet) = &mut self.sheet {
                    sheet.set_error(message);
                }
                cx.notify();
                return;
            }
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Export calendar"))
            .set_file_name(format!("{}.ics", calendar.name))
            .add_filter(tr("Calendar"), &["ics"])
            .save_file()
        else {
            return;
        };
        let id = calendar.id;
        let name = calendar.name.clone();
        self.run_then_reload(
            move |model| model.export_calendar(id, range.as_ref(), &path),
            move |this, count, cx| {
                this.notice = Some(trn!(
                    count,
                    "Exported {count} event from {name}.",
                    "Exported {count} events from {name}.",
                    name = name
                ));
                cx.notify();
            },
            cx,
        );
    }

    /// The days typed in the open calendar sheet, or `None` to export everything.
    fn export_range(&self, cx: &App) -> Result<Option<ExportRange>, String> {
        let Some(ManageSheet::Edit {
            export_from,
            export_to,
            ..
        }) = &self.sheet
        else {
            return Ok(None);
        };
        let day = |input: &Entity<InputState>| {
            let text = input.read(cx).value().trim().to_string();
            if text.is_empty() {
                return Ok(None);
            }
            date_for(&text, self.today)
                .map(Some)
                .ok_or_else(|| tr!("“{text}” isn't a day Snail understands.", text = text))
        };
        let (from, to) = (day(export_from)?, day(export_to)?);
        if from.is_none() && to.is_none() {
            return Ok(None);
        }
        if let (Some(from), Some(to)) = (from, to)
            && to < from
        {
            return Err(tr("The last day is before the first.").into());
        }
        Ok(Some(ExportRange {
            from,
            to,
            timezone: self.local_timezone.clone(),
        }))
    }

    /// Every calendar and reminder into a folder the user picks (C1.8).
    pub fn export_everything(&mut self, cx: &mut Context<Self>) {
        let Some(parent) = rfd::FileDialog::new()
            .set_title(tr("Choose where to save the export"))
            .pick_folder()
        else {
            return;
        };
        self.run_then_reload(
            move |model| model.export_everything(&parent, Utc::now().timestamp()),
            |this, report, cx| {
                this.notice = Some(tr!(
                    "Exported {calendars}, {events} and {reminders} to {folder}.",
                    calendars = trn!(report.calendars, "{count} calendar", "{count} calendars"),
                    events = trn!(report.events, "{count} event", "{count} events"),
                    reminders = trn!(report.tasks, "{count} reminder", "{count} reminders"),
                    folder = report.folder.display()
                ));
                cx.notify();
            },
            cx,
        );
    }

    /// An event dropped on a calendar in the sidebar moves there; with Alt (Option) held it is
    /// copied (C1.7).
    pub(super) fn drop_on_calendar(
        &mut self,
        payload: &CalendarDrag,
        calendar_id: i64,
        copy: bool,
        cx: &mut Context<Self>,
    ) {
        self.drag_preview = None;
        self.drag_preview_day = None;
        let Some(event_id) = payload.0.event_id else {
            cx.notify();
            return;
        };
        self.run_then_reload(
            move |model| model.move_event(event_id, calendar_id, copy, Utc::now().timestamp()),
            move |this, _, cx| {
                this.notice = Some(tr(if copy { "Copied." } else { "Moved." }).into());
                cx.emit(super::CalendarRequest::Sync);
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn submit_sheet(&mut self, cx: &mut Context<Self>) {
        self.submit_sheet_trusting(None, cx);
    }

    /// `trust` is the server certificate the user just accepted.
    fn submit_sheet_trusting(&mut self, trust: Option<TrustedCertificate>, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.sheet else { return };
        match sheet {
            ManageSheet::NewCalendar {
                name,
                swatch,
                account,
                busy,
                error,
                ..
            } => {
                if *busy {
                    return;
                }
                let name = name.read(cx).value().trim().to_string();
                if name.is_empty() {
                    *error = Some(tr("A calendar needs a name.").into());
                    cx.notify();
                    return;
                }
                let (swatch, account) = (*swatch, *account);
                *busy = true;
                *error = None;
                let accounts = self
                    .sync
                    .as_ref()
                    .map(|hub| hub.read(cx).reminder_accounts());
                self.run_then_reload(
                    move |model| {
                        let now = Utc::now().timestamp();
                        match account.zip(accounts) {
                            Some((account, accounts)) => {
                                calendar_management::create(&accounts, account, &name, swatch, now)
                            }
                            None => model.create_calendar(&name, Some(swatch), now),
                        }
                    },
                    |this, _, cx| this.close_sheet(cx),
                    cx,
                );
                cx.notify();
            }
            ManageSheet::Subscribe {
                address,
                busy,
                error,
            } => {
                if *busy {
                    return;
                }
                let address = address.read(cx).value().trim().to_string();
                if address.is_empty() {
                    *error =
                        Some(tr("Paste a calendar address, or pick a holiday calendar.").into());
                    cx.notify();
                    return;
                }
                *busy = true;
                *error = None;
                self.subscribe_to(address, None, cx);
            }
            ManageSheet::ConnectCalDav {
                server,
                username,
                password,
                untrusted,
                busy,
                error,
            } => {
                if *busy {
                    return;
                }
                let server = server.read(cx).value().trim().to_string();
                let username = username.read(cx).value().trim().to_string();
                let password = password.read(cx).value().to_string();
                if server.is_empty() || username.is_empty() || password.is_empty() {
                    *error = Some(tr("Fill in the server, username and password.").into());
                    cx.notify();
                    return;
                }
                *busy = true;
                *error = None;
                *untrusted = None;
                self.connect_caldav(server, username, password, trust, cx);
            }
            ManageSheet::Edit {
                calendar,
                name,
                swatch,
                busy,
                ..
            } => {
                let id = calendar.id;
                let new_name = name.read(cx).value().trim().to_string();
                let rename = (new_name != calendar.name).then_some(new_name);
                let recolour = (*swatch != calendar.swatch).then_some(*swatch);
                if *busy {
                    return;
                }
                let Some(accounts) = self
                    .sync
                    .as_ref()
                    .map(|hub| hub.read(cx).reminder_accounts())
                else {
                    return;
                };
                if rename.is_none() && recolour.is_none() {
                    self.close_sheet(cx);
                    return;
                }
                *busy = true;
                self.run_then_reload(
                    move |_| calendar_management::edit(&accounts, id, rename.as_deref(), recolour),
                    |this, refused, cx| {
                        if let Some(reason) = refused {
                            this.notice = Some(tr!(
                                "Changed on this computer only. {reason}",
                                reason = reason
                            ));
                        }
                        this.close_sheet(cx);
                    },
                    cx,
                );
                cx.notify();
            }
            ManageSheet::Import {
                preview,
                target,
                busy,
                ..
            } => {
                if *busy {
                    return;
                }
                *busy = true;
                let preview = preview.clone();
                let target = match target {
                    Some(id) => ImportTarget::Calendar(*id),
                    None => ImportTarget::NewCalendar(preview.suggested_name()),
                };
                self.run_then_reload(
                    move |model| model.import(&preview, &target, Utc::now().timestamp()),
                    |this, report, cx| {
                        let mut notice = trn!(
                            report.added,
                            "Imported {count} event.",
                            "Imported {count} events."
                        );
                        if report.duplicates > 0 {
                            notice.push_str(&trn!(
                                report.duplicates,
                                " {count} already there.",
                                " {count} already there."
                            ));
                        }
                        if report.skipped > 0 {
                            notice.push_str(&trn!(
                                report.skipped,
                                " {count} could not be read.",
                                " {count} could not be read."
                            ));
                        }
                        this.notice = Some(notice);
                        this.close_sheet(cx);
                    },
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn subscribe_to(&mut self, address: String, name: Option<String>, cx: &mut Context<Self>) {
        self.run_then_reload(
            move |model| model.subscribe(&address, name.as_deref(), Utc::now().timestamp()),
            |this, _, cx| this.close_sheet(cx),
            cx,
        );
    }

    fn delete_calendar(&mut self, calendar_id: i64, cx: &mut Context<Self>) {
        self.run_then_reload(
            move |model| model.delete_calendar(calendar_id),
            |this, _, cx| this.close_sheet(cx),
            cx,
        );
    }

    fn refresh_subscription(&mut self, calendar_id: i64, cx: &mut Context<Self>) {
        if let Some(ManageSheet::Edit { busy, error, .. }) = &mut self.sheet {
            *busy = true;
            *error = None;
        }
        self.run_then_reload(
            move |model| model.refresh_subscription(calendar_id, Utc::now().timestamp()),
            |this, report, cx| {
                match report.error {
                    Some(message) => {
                        if let Some(sheet) = &mut this.sheet {
                            sheet.set_error(message);
                        }
                    }
                    None => this.close_sheet(cx),
                }
                cx.notify();
            },
            cx,
        );
    }

    // ----- sidebar ----------------------------------------------------------------------------

    /// The Calendars section: grouped by account, each calendar a drop target, with a "+" menu.
    pub(super) fn calendar_list(
        &self,
        calendars: Vec<CalendarListItem>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let menu_open = self.add_menu_open;
        let mut list = div().flex().flex_col().gap(px(1.0)).child(
            div()
                .pt_3()
                .border_t_1()
                .border_color(style::color(palette.colors.border_soft))
                .flex()
                .items_center()
                .justify_between()
                .child(style::text("Calendars", TextRole::WeekdayLabel, cx))
                .child(
                    div()
                        .id("calendar-add")
                        .named("Add a calendar")
                        .size(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(palette.radii.button))
                        .cursor_pointer()
                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                        .on_press(cx.listener(|this, _, _, cx| {
                            this.add_menu_open = !this.add_menu_open;
                            cx.notify();
                        }))
                        .child("+"),
                ),
        );
        if menu_open {
            let item = |id: &'static str, label: &'static str, cx: &mut Context<Self>| {
                div()
                    .id(id)
                    .px_2()
                    .py_1()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .child(style::text(label, TextRole::SidebarItem, cx))
            };
            list = list.child(
                div()
                    .my_1()
                    .p_1()
                    .rounded(px(palette.radii.button))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .bg(style::color(palette.colors.card))
                    .child(item("calendar-new", "New calendar", cx).on_press(
                        cx.listener(|this, _, window, cx| this.open_new_calendar(window, cx)),
                    ))
                    .child(
                        item("calendar-subscribe", "Subscribe to a calendar…", cx).on_press(
                            cx.listener(|this, _, window, cx| this.open_subscribe(window, cx)),
                        ),
                    )
                    .child(
                        item("calendar-import", "Import a calendar file…", cx)
                            .on_press(cx.listener(|this, _, _, cx| this.open_import(cx))),
                    )
                    .child(
                        item("calendar-caldav", "Connect a CalDAV server…", cx).on_press(
                            cx.listener(|this, _, window, cx| this.open_connect_caldav(window, cx)),
                        ),
                    ),
            );
        }
        let grouped = calendars
            .iter()
            .map(|calendar| calendar.group.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            > 1;
        let mut group: Option<String> = None;
        for calendar in calendars {
            if grouped && group.as_deref() != Some(calendar.group.as_str()) {
                group = Some(calendar.group.clone());
                list = list.child(div().pt_2().px_1().child(style::text(
                    calendar.group.clone(),
                    TextRole::SidebarCount,
                    cx,
                )));
            }
            list = list.child(self.calendar_row(calendar, cx));
        }
        list.into_any_element()
    }

    fn calendar_row(&self, calendar: CalendarListItem, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let id = calendar.id;
        let color = calendar_color(calendar.swatch, palette);
        let writable = !calendar.read_only;
        let group: SharedString = format!("calendar-row-{id}").into();
        div()
            .id(("calendar-toggle", id as u64))
            .group(group.clone())
            .flex()
            .items_center()
            .gap_2()
            .px_1()
            .py_1()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .when(writable, |this| {
                this.drag_over::<CalendarDrag>(move |style, _, _, _| {
                    style.bg(style::color(palette.colors.accent_tint))
                })
                .on_drop(cx.listener(
                    move |this, payload: &CalendarDrag, window, cx| {
                        let copy = window.modifiers().alt;
                        this.drop_on_calendar(payload, id, copy, cx);
                    },
                ))
            })
            .on_press(cx.listener(move |this, _, _, cx| this.toggle_calendar(id, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_calendar_settings(id, window, cx);
                }),
            )
            .child(
                div()
                    .flex_none()
                    .size(px(10.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(color)
                    .when(calendar.visible, |this| this.bg(color)),
            )
            .child(
                div().flex_1().min_w_0().child(
                    style::text(calendar.name.clone(), TextRole::SidebarItem, cx).truncate(),
                ),
            )
            .when(calendar.error.is_some(), |this| {
                this.child(
                    div()
                        .text_color(style::color(palette.colors.danger))
                        .child(style::text("!", TextRole::SidebarCount, cx)),
                )
            })
            .when(calendar.kind == CalendarKind::Subscription, |this| {
                this.child(style::text("↻", TextRole::SidebarCount, cx))
            })
            .child(
                div()
                    .flex_none()
                    .group_hover(group.clone(), |this| this.invisible())
                    .child(style::text(
                        calendar.event_count.to_string(),
                        TextRole::SidebarCount,
                        cx,
                    )),
            )
            .child(
                div()
                    .id(("calendar-settings", id as u64))
                    .named("Calendar settings")
                    .absolute()
                    .right(px(4.0))
                    .px_1()
                    .rounded(px(palette.radii.button))
                    .invisible()
                    .group_hover(group, |this| this.visible())
                    .hover(|this| this.bg(style::color(palette.colors.card)))
                    .on_press(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_calendar_settings(id, window, cx);
                    }))
                    .child(style::text("⋯", TextRole::SidebarCount, cx)),
            )
            .relative()
            .into_any_element()
    }

    // ----- sheets -----------------------------------------------------------------------------

    pub(super) fn manage_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sheet = self.sheet.as_ref()?;
        let palette = style::palette(cx);
        let (title, body, primary, busy, error): (&str, AnyElement, &str, bool, Option<String>) =
            match sheet {
                ManageSheet::NewCalendar {
                    name,
                    swatch,
                    accounts,
                    account,
                    busy,
                    error,
                } => (
                    "New calendar",
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(self.field(reach::field(name).into_any_element(), cx))
                        .child(self.swatch_picker(*swatch, cx))
                        .when(!accounts.is_empty(), |this| {
                            this.child(self.calendar_homes(accounts, *account, cx))
                        })
                        .child(style::text(
                            if account.is_some() {
                                "Made in that account, so your other devices show it too."
                            } else {
                                "Kept on this computer. Export it any time from its ⋯ menu."
                            },
                            TextRole::SettingsRowHelper,
                            cx,
                        ))
                        .into_any_element(),
                    if *busy { "Creating…" } else { "Create" },
                    *busy,
                    error.clone(),
                ),
                ManageSheet::Subscribe {
                    address,
                    busy,
                    error,
                } => {
                    (
                        "Subscribe to a calendar",
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(self.field(reach::field(address).into_any_element(), cx))
                            .child(style::text(
                                "Read-only, refreshed once a day or as often as the calendar asks. \
                             Or pick a public holiday calendar:",
                                TextRole::SettingsRowHelper,
                                cx,
                            ))
                            .child(div().flex().flex_wrap().gap_1().children(
                                HOLIDAY_CALENDARS.iter().enumerate().map(
                                    |(index, (label, url))| {
                                        let url = url.to_string();
                                        let name = tr(label).to_string();
                                        self.chip(
                                            ("holiday", index),
                                            *label,
                                            false,
                                            cx.listener(move |this, _, _, cx| {
                                                if let Some(ManageSheet::Subscribe {
                                                    busy,
                                                    error,
                                                    ..
                                                }) = &mut this.sheet
                                                {
                                                    if *busy {
                                                        return;
                                                    }
                                                    *busy = true;
                                                    *error = None;
                                                }
                                                this.subscribe_to(
                                                    url.clone(),
                                                    Some(name.clone()),
                                                    cx,
                                                );
                                                cx.notify();
                                            }),
                                            cx,
                                        )
                                    },
                                ),
                            ))
                            .into_any_element(),
                        if *busy { "Subscribing…" } else { "Subscribe" },
                        *busy,
                        error.clone(),
                    )
                }
                ManageSheet::ConnectCalDav {
                    server,
                    username,
                    password,
                    untrusted,
                    busy,
                    error,
                } => (
                    "Connect a calendar server",
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(self.field(reach::field(server).into_any_element(), cx))
                        .child(self.field(reach::field(username).into_any_element(), cx))
                        .child(self.field(reach::field(password).into_any_element(), cx))
                        .child(style::text(
                            "Any CalDAV server over https: Fastmail (caldav.fastmail.com), \
                             Nextcloud (your-server/remote.php/dav), Radicale, a work server. \
                             The password is kept in the system keychain.",
                            TextRole::SettingsRowHelper,
                            cx,
                        ))
                        .when_some(untrusted.as_ref(), |this, untrusted| {
                            let accepted = untrusted.certificate.clone();
                            this.child(crate::certificate::question(
                                untrusted,
                                cx.listener(move |this, _, _, cx| {
                                    this.submit_sheet_trusting(Some(accepted.clone()), cx)
                                }),
                                cx,
                            ))
                        })
                        .into_any_element(),
                    if *busy { "Connecting…" } else { "Connect" },
                    *busy,
                    error.clone(),
                ),
                ManageSheet::Edit {
                    calendar,
                    name,
                    swatch,
                    export_from,
                    export_to,
                    confirm_delete,
                    busy,
                    error,
                } => (
                    "Calendar",
                    self.edit_body(
                        calendar,
                        name,
                        *swatch,
                        (export_from, export_to),
                        *confirm_delete,
                        cx,
                    ),
                    "Done",
                    *busy,
                    error.clone(),
                ),
                ManageSheet::Import {
                    preview,
                    target,
                    busy,
                    error,
                } => (
                    "Import calendar",
                    self.import_body(preview, *target, cx),
                    if *busy { "Importing…" } else { "Import" },
                    *busy,
                    error.clone(),
                ),
            };

        Some(
            reach::dialog("manage-dialog", "Calendars")
                .bg(hsla(0.0, 0.0, 0.0, 0.34))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(88.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_sheet(cx)),
                )
                .child(
                    div()
                        .id("calendar-manage-sheet")
                        .w(px(440.0))
                        .rounded(px(palette.radii.modal))
                        .shadow_2xl()
                        .bg(style::color(palette.colors.card))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .p(px(22.0))
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(style::text(title, TextRole::ListHeaderTitle, cx))
                        .child(body)
                        .when_some(error, |this, error| {
                            this.child(
                                div()
                                    .text_color(style::color(palette.colors.danger))
                                    .child(style::text(error, TextRole::SettingsRowHelper, cx)),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(self.button(
                                    "manage-cancel",
                                    "Cancel",
                                    false,
                                    cx.listener(|this, _, _, cx| this.close_sheet(cx)),
                                    cx,
                                ))
                                .child(self.button(
                                    "manage-submit",
                                    primary,
                                    !busy,
                                    cx.listener(|this, _, _, cx| this.submit_sheet(cx)),
                                    cx,
                                )),
                        ),
                )
                .into_any_element(),
        )
    }

    fn edit_body(
        &self,
        calendar: &CalendarListItem,
        name: &Entity<InputState>,
        swatch: u8,
        (export_from, export_to): (&Entity<InputState>, &Entity<InputState>),
        confirm_delete: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = calendar.id;
        let where_text = match calendar.kind {
            CalendarKind::Local => tr("On this computer.").to_string(),
            CalendarKind::Subscription => match &calendar.error {
                Some(error) => tr!(
                    "Subscribed, read-only. Last refresh failed: {error}",
                    error = error
                ),
                None => tr("Subscribed, read-only. Refreshed automatically.").to_string(),
            },
            CalendarKind::Provider => tr!(
                "From {account}. A new name or colour is changed there too, if the account allows it.",
                account = calendar.group
            ),
        };
        let removable = calendar.kind != CalendarKind::Provider;
        let remove_label = match (calendar.kind, confirm_delete) {
            (CalendarKind::Subscription, false) => "Unsubscribe",
            (CalendarKind::Subscription, true) => "Unsubscribe, and remove its events",
            (_, false) => "Delete calendar",
            (_, true) => "Delete it and its events for good",
        };
        let listed = calendar.clone();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.field(reach::field(name).into_any_element(), cx))
            .child(self.swatch_picker(swatch, cx))
            .child(style::text(where_text, TextRole::SettingsRowHelper, cx))
            .child(style::text(
                "Export only these days, such as 2026-01-01 or 25 dec. Leave empty for \
                 everything. A repeating event is exported whole.",
                TextRole::SettingsRowHelper,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(self.field(reach::field(export_from).into_any_element(), cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(self.field(reach::field(export_to).into_any_element(), cx)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(self.button(
                        "calendar-export",
                        "Export .ics…",
                        true,
                        cx.listener(move |this, _, _, cx| this.export_calendar(&listed, cx)),
                        cx,
                    ))
                    .when(calendar.kind == CalendarKind::Subscription, |this| {
                        this.child(self.button(
                            "calendar-refresh",
                            "Refresh now",
                            true,
                            cx.listener(move |this, _, _, cx| this.refresh_subscription(id, cx)),
                            cx,
                        ))
                    })
                    .when(removable, |this| {
                        this.child(self.button(
                            "calendar-delete",
                            remove_label,
                            true,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(ManageSheet::Edit { confirm_delete, .. }) =
                                    &mut this.sheet
                                {
                                    if *confirm_delete {
                                        this.delete_calendar(id, cx);
                                    } else {
                                        *confirm_delete = true;
                                    }
                                }
                                cx.notify();
                            }),
                            cx,
                        ))
                    }),
            )
            .into_any_element()
    }

    fn import_body(
        &self,
        preview: &ImportPreview,
        target: Option<i64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = preview.event_count();
        let mut summary = trn!(
            count,
            "{file} has {count} event.",
            "{file} has {count} events.",
            file = preview
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        if preview.parsed.skipped > 0 {
            summary.push_str(&trn!(
                preview.parsed.skipped,
                " {count} could not be read and will be left out.",
                " {count} could not be read and will be left out."
            ));
        }
        let writable: Vec<CalendarListItem> = self
            .load
            .as_ref()
            .map(|load| {
                load.calendars
                    .iter()
                    .filter(|item| !item.read_only)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let new_name = preview.suggested_name();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(style::text(summary, TextRole::SettingsRowTitle, cx))
            .child(style::text("Add them to:", TextRole::SettingsRowHelper, cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(self.chip(
                        ("import-new", 0usize),
                        tr!("New calendar “{new_name}”", new_name = new_name),
                        target.is_none(),
                        cx.listener(|this, _, _, cx| {
                            if let Some(ManageSheet::Import { target, .. }) = &mut this.sheet {
                                *target = None;
                            }
                            cx.notify();
                        }),
                        cx,
                    ))
                    .children(writable.into_iter().map(|calendar| {
                        let id = calendar.id;
                        self.chip(
                            ("import-into", id as usize),
                            calendar.name,
                            target == Some(id),
                            cx.listener(move |this, _, _, cx| {
                                if let Some(ManageSheet::Import { target, .. }) = &mut this.sheet {
                                    *target = Some(id);
                                }
                                cx.notify();
                            }),
                            cx,
                        )
                    })),
            )
            .child(style::text(
                "Events already in the calendar (same UID) are skipped.",
                TextRole::SettingsRowHelper,
                cx,
            ))
            .into_any_element()
    }

    fn field(&self, input: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .h(px(34.0))
            .px_2()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(div().flex_1().child(input))
            .into_any_element()
    }

    /// Where a new calendar goes: this computer, or an account.
    fn calendar_homes(
        &self,
        accounts: &[(i64, String)],
        chosen: Option<i64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let homes = std::iter::once((None, tr(crate::calendar_model::LOCAL_GROUP).to_string()))
            .chain(accounts.iter().map(|(id, name)| (Some(*id), name.clone())));
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(homes.enumerate().map(|(index, (home, name))| {
                self.chip(
                    ("calendar-home", index),
                    name,
                    home == chosen,
                    cx.listener(move |this, _, _, cx| {
                        if let Some(ManageSheet::NewCalendar { account, .. }) = &mut this.sheet {
                            *account = home;
                        }
                        cx.notify();
                    }),
                    cx,
                )
            }))
            .into_any_element()
    }

    fn swatch_picker(&self, selected: u8, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .flex()
            .gap_2()
            .children((0..5u8).map(|swatch| {
                let color = calendar_color(swatch, palette);
                div()
                    .id(("swatch", swatch as usize))
                    .chosen(swatch == selected)
                    .named(tr!("Colour {number}", number = swatch + 1))
                    .size(px(22.0))
                    .rounded(px(11.0))
                    .bg(color)
                    .cursor_pointer()
                    .border_2()
                    .border_color(if swatch == selected {
                        style::color(palette.colors.ink)
                    } else {
                        color
                    })
                    .on_press(cx.listener(move |this, _, _, cx| {
                        match &mut this.sheet {
                            Some(ManageSheet::NewCalendar { swatch: chosen, .. })
                            | Some(ManageSheet::Edit { swatch: chosen, .. }) => *chosen = swatch,
                            _ => {}
                        }
                        cx.notify();
                    }))
            }))
            .into_any_element()
    }

    fn chip(
        &self,
        id: impl Into<ElementId>,
        label: impl style::Words,
        selected: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id(id)
            .chosen(selected)
            .px_2()
            .py_1()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(if selected {
                palette.colors.accent
            } else {
                palette.colors.border_soft
            }))
            .when(selected, |this| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(on_click)
            .child(style::text(label, TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let primary = id == "manage-submit";
        div()
            .id(id)
            .h(px(30.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .when(primary, |this| {
                this.bg(style::color(palette.colors.accent_fill))
            })
            .when(!primary, |this| {
                this.border_1()
                    .border_color(style::color(palette.colors.border_soft))
            })
            .when(!enabled, |this| this.opacity(0.55))
            .when(enabled, |this| this.cursor_pointer().on_press(on_click))
            .child(style::text(
                label,
                if primary {
                    TextRole::CalendarButtonLabelFilled
                } else {
                    TextRole::ButtonLabel
                },
                cx,
            ))
            .into_any_element()
    }
}
