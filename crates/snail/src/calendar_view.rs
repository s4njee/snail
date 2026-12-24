//! The five calendar surfaces from plan.md E12.
//!
//! Date math and packing live in `snail-ui`; this module only coordinates background loads and
//! paints the shared focused date into month, time-grid and agenda presentations.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::calendar::{CalendarEvent, EventEditScope};
use snail_core::ical::expand_event_between;
use snail_core::store::{AttendeeRow, ReminderKind};
use snail_ui::calendar::{
    CalendarView, CivilDate, EventDrag, GridPitch, Interval, MINI_MONTH_CELL_PX, apply_drag,
    month_grid, now_line, pack_overlaps, range_plan, time_rect,
};
use snail_ui::commands::{CommandId, ShortcutPlatform, command, display_binding};
use snail_ui::text::{Family, TextRole};

use crate::calendar_model::{
    CalendarLoad, CalendarModel, CalendarOccurrence, EventDetails, EventDraft, GuestMail,
};
use crate::icons::{Icon, icon};
use crate::style;

mod keys;
mod manage;
mod read_out;
mod reminder_grid;
mod reminders;
use reminder_grid::{ReminderDays, reminder_end_minute};
mod timeline;

use manage::ManageSheet;
use reminders::RemindersState;
use snail_core::store::Reminder;

const SIDEBAR_WIDTH: f32 = 232.0;
const AGENDA_DATE_WIDTH: f32 = 132.0;
const AGENDA_ROW_HEIGHT: f32 = 62.0;

/// Show the mail from a month, or one day of it (backlog E21.7, experimental). The shell switches
/// to Mail with that scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShowMailFor {
    pub year: i32,
    pub month: u32,
    pub day: Option<u32>,
}

impl EventEmitter<ShowMailFor> for CalendarWorkspace {}

/// Things the calendar asks the shell for: quick add over the whole window (C3.3), or a message
/// a reminder links to (C3.9), or a sync because something changed that others wait for.
pub enum CalendarRequest {
    Sync,
    QuickAdd(crate::quick_add::QuickAddContext),
    OpenMessage(i64),
}

impl EventEmitter<CalendarRequest> for CalendarWorkspace {}

/// Below this window width a day's title is written short, to leave room for the buttons.
const SHORT_TITLE_BELOW: f32 = 1260.0;

pub struct CalendarWorkspace {
    /// The window is too narrow for "Wednesday, September 23" beside the header's buttons.
    short_title: bool,
    focus: FocusHandle,
    model: CalendarModel,
    view: CalendarView,
    focused: CivilDate,
    today: CivilDate,
    local_timezone: String,
    load: Option<Arc<CalendarLoad>>,
    loading: bool,
    generation: u64,
    time_scroll: ScrollHandle,
    agenda_scroll: UniformListScrollHandle,
    initial_scroll_pending: bool,
    minute_scheduled: bool,
    now_minute: u32,
    show_tasks: bool,
    drag_preview: Option<EventDrag>,
    drag_preview_day: Option<usize>,
    editor: Option<EventEditor>,
    /// Reminders (backlog-calendar C3).
    reminders: RemindersState,
    /// New calendar, subscribe, calendar settings or import (C1).
    sheet: Option<ManageSheet>,
    sheet_subscriptions: Vec<Subscription>,
    add_menu_open: bool,
    /// The last thing a calendar action did, or why it failed, under the calendar list.
    notice: Option<String>,
    /// For connecting a CalDAV server from the calendar (C1.6).
    sync: Option<Entity<crate::sync_model::SyncHub>>,
    /// Calendar settings as last applied (C2.4).
    prefs: crate::settings::CalendarSettings,
    _prefs_sub: Subscription,
    /// The keyboard: selection, go to date, search, delete with undo, copy (C2.1, C2.2, C2.7).
    keys: keys::KeysState,
    timeline: timeline::TimelineState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepeatFrequency {
    Never,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl RepeatFrequency {
    const ALL: [Self; 5] = [
        Self::Never,
        Self::Daily,
        Self::Weekly,
        Self::Monthly,
        Self::Yearly,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Never => "Never",
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
            Self::Monthly => "Monthly",
            Self::Yearly => "Yearly",
        }
    }

    fn next(self) -> Self {
        Self::ALL
            [(Self::ALL.iter().position(|item| *item == self).unwrap_or(0) + 1) % Self::ALL.len()]
    }
}

struct EventEditor {
    event_id: Option<i64>,
    occurrence_start_utc: Option<i64>,
    calendar_id: i64,
    title: Entity<InputState>,
    date: Entity<InputState>,
    start: Entity<InputState>,
    end: Entity<InputState>,
    /// The zone the times are typed in (C2.5): the event's own, or the calendar's for a new one.
    zone: Entity<InputState>,
    location: Entity<InputState>,
    notes: Entity<TextareaState>,
    repeat_end: Entity<InputState>,
    attendee: Entity<InputState>,
    all_day: bool,
    all_day_span: u64,
    frequency: RepeatFrequency,
    repeat_days: [bool; 7],
    /// The rule as it was. The form shows only part of what a rule can say.
    kept_rule: Option<KeptRule>,
    reminders: Vec<ReminderKind>,
    attendees: Vec<AttendeeRow>,
    /// People on the event this one was copied from (C2.7), invited only when asked.
    held_attendees: Vec<AttendeeRow>,
    /// The event's own colour (C2.8), and whether it was changed here.
    color: Option<u8>,
    color_changed: bool,
    /// The link to join by (C2.6).
    meeting: Option<snail_core::meeting::MeetingLink>,
    scope: EventEditScope,
    recurring: bool,
    saving: bool,
    conflict_probe: Option<(RangePlanForConflicts, Vec<CalendarOccurrence>)>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// A repetition, and what the form showed of it.
struct KeptRule {
    rule: Option<String>,
    frequency: RepeatFrequency,
    days: [bool; 7],
    end: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RangePlanForConflicts {
    first: CivilDate,
    end: CivilDate,
}

#[derive(Clone)]
struct CalendarDrag(EventDrag, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GridAppointment {
    Event(i64, i64),
    Reminder(i64),
}

struct CalendarDragPreview(CalendarDrag);

#[derive(Clone)]
enum AgendaRowItem {
    Event(CalendarOccurrence),
    Task(Reminder),
}

impl Render for CalendarDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div()
            .w(px(150.0))
            .px_3()
            .py_2()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.accent))
            .bg(style::color(palette.colors.accent_tint))
            .child(style::text(
                format!(
                    "{:02}:{:02}–{:02}:{:02}",
                    self.0.0.start_minute / 60,
                    self.0.0.start_minute % 60,
                    self.0.0.end_minute / 60,
                    self.0.0.end_minute % 60
                ),
                TextRole::EventTime,
                cx,
            ))
    }
}

impl CalendarWorkspace {
    pub fn new(model: CalendarModel, cx: &mut Context<Self>) -> Self {
        let local_timezone = zone_setting(&crate::settings::calendar(cx));
        let (today, now_minute) = local_now(&local_timezone);
        let mut this = Self {
            focus: cx.focus_handle(),
            model,
            view: CalendarView::Month,
            focused: today,
            today,
            local_timezone,
            load: None,
            loading: false,
            generation: 0,
            time_scroll: ScrollHandle::new(),
            agenda_scroll: UniformListScrollHandle::new(),
            initial_scroll_pending: true,
            minute_scheduled: false,
            now_minute,
            short_title: false,
            show_tasks: false,
            drag_preview: None,
            drag_preview_day: None,
            editor: None,
            reminders: RemindersState::new(cx),
            sheet: None,
            sheet_subscriptions: Vec::new(),
            add_menu_open: false,
            notice: None,
            sync: None,
            prefs: crate::settings::calendar(cx),
            _prefs_sub: cx.observe_global::<crate::settings::CalendarPrefs>(|this, cx| {
                this.prefs_changed(cx)
            }),
            keys: keys::KeysState::default(),
            timeline: timeline::TimelineState::new(cx),
        };
        this.request_load(cx);
        this.start_subscription_refresh(cx);
        this
    }

    /// Calendar settings changed (C2.4): a new zone, week start or filter means a new load.
    fn prefs_changed(&mut self, cx: &mut Context<Self>) {
        let prefs = crate::settings::calendar(cx);
        if prefs == self.prefs {
            return;
        }
        self.local_timezone = zone_setting(&prefs);
        let (today, minute) = local_now(&self.local_timezone);
        self.today = today;
        self.now_minute = minute;
        self.prefs = prefs;
        self.request_load(cx);
        cx.notify();
    }

    /// The second zone's labels for the time grid starting on `date` (C2.5).
    fn second_zone(&self, date: CivilDate) -> Option<(String, String, Vec<String>)> {
        second_zone_hours(
            &self.local_timezone,
            self.prefs.second_timezone.as_deref(),
            date,
        )
    }

    /// Width of the hour gutter left of the time grid.
    fn gutter(&self) -> f32 {
        if self.second_zone(self.focused).is_some() {
            GUTTER + SECOND_GUTTER
        } else {
            GUTTER
        }
    }

    pub fn set_sync_hub(&mut self, hub: Entity<crate::sync_model::SyncHub>) {
        self.sync = Some(hub);
    }

    /// Load again, after something outside the workspace changed the calendars.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.request_load(cx);
    }

    pub fn view(&self) -> CalendarView {
        self.view
    }

    pub fn set_view(&mut self, view: CalendarView, cx: &mut Context<Self>) {
        self.close_reminders(cx);
        if self.view == view {
            return;
        }
        self.timeline.reset_selection();
        self.view = view;
        self.initial_scroll_pending = true;
        self.request_load(cx);
        cx.notify();
    }

    pub fn step(&mut self, direction: i32, cx: &mut Context<Self>) {
        self.focused = self.view.step(self.focused, direction);
        self.timeline.reset_selection();
        self.request_load(cx);
        cx.notify();
    }

    pub fn go_today(&mut self, cx: &mut Context<Self>) {
        if self.prefs.today_opens_timeline {
            self.set_view(CalendarView::Timeline, cx);
        }
        self.focused = self.today;
        self.timeline.reset_selection();
        self.initial_scroll_pending = true;
        self.request_load(cx);
        cx.notify();
    }

    pub fn go_to_date(&mut self, date: CivilDate, cx: &mut Context<Self>) {
        self.close_reminders(cx);
        if self.focused != date {
            self.timeline.reset_selection();
        }
        self.focused = date;
        self.initial_scroll_pending = true;
        self.request_load(cx);
        cx.notify();
    }

    pub fn go_to_epoch(&mut self, epoch: i64, cx: &mut Context<Self>) {
        let zone: Tz = self.local_timezone.parse().unwrap_or(chrono_tz::UTC);
        let date = Utc
            .timestamp_opt(epoch, 0)
            .single()
            .unwrap_or_else(Utc::now)
            .with_timezone(&zone);
        if let Some(date) = CivilDate::new(date.year(), date.month(), date.day()) {
            self.go_to_date(date, cx);
        }
    }

    pub fn open_event(
        &mut self,
        event_id: i64,
        occurrence_start: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_event_editor(event_id, occurrence_start, true, window, cx);
    }

    pub fn show_calendar(&mut self, id: i64, cx: &mut Context<Self>) {
        if self
            .load
            .as_ref()
            .and_then(|load| load.calendars.iter().find(|calendar| calendar.id == id))
            .is_some_and(|calendar| !calendar.visible)
            && let Err(error) = self.model.set_visible(id, true)
        {
            log::warn!("could not reveal calendar from palette: {error:#}");
        }
        self.request_load(cx);
        cx.notify();
    }

    pub fn has_editor(&self) -> bool {
        self.editor.is_some()
            || self.reminder_editor_open()
            || self.key_overlay_open()
            || self.timeline_modal_open()
    }

    pub fn save_open_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.is_some() {
            self.save_editor(window, cx);
        } else if self.reminder_editor_open() {
            self.save_reminder_editor(window, cx);
        }
    }

    pub fn cancel_open_editor(&mut self, cx: &mut Context<Self>) {
        if self.editor.take().is_some() {
            cx.notify();
        } else if self.reminder_editor_open() {
            self.cancel_reminder_editor(cx);
        } else if self.timeline_modal_open() {
            self.close_timeline_sheet(cx);
        } else {
            self.close_key_overlay(cx);
        }
    }

    /// Where keys go once an editor or prompt closes.
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn select_date(&mut self, date: CivilDate, cx: &mut Context<Self>) {
        self.close_reminders(cx);
        if self.focused != date {
            self.timeline.reset_selection();
        }
        self.focused = date;
        self.request_load(cx);
        cx.notify();
    }

    pub(super) fn open_new_editor(
        &mut self,
        date: CivilDate,
        start_minute: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(calendar_id) = self.load.as_ref().and_then(|load| {
            load.calendars
                .iter()
                .find(|calendar| calendar.visible && !calendar.read_only)
                .or_else(|| load.calendars.iter().find(|calendar| !calendar.read_only))
                .map(|calendar| calendar.id)
        }) else {
            // Nothing to write to yet: make the Personal calendar on this computer (C1.2), then
            // open the editor on it.
            let model = self.model.clone();
            let plan = range_plan(self.view, self.focused);
            let timezone = self.local_timezone.clone();
            let show_declined = crate::settings::calendar(cx).show_declined;
            let task = cx.background_executor().spawn_guarded(async move {
                model.ensure_standalone_calendar(Utc::now().timestamp())?;
                model.load(plan, &timezone, show_declined)
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                this.update_in(cx, |this, window, cx| match result {
                    Ok(load) if load.calendars.iter().any(|item| !item.read_only) => {
                        this.load = Some(Arc::new(load));
                        this.open_new_editor(date, start_minute, window, cx);
                    }
                    Ok(_) => {
                        this.notice =
                            Some(tr("Make a calendar first: + next to Calendars.").into());
                        cx.notify();
                    }
                    Err(error) => {
                        this.notice = Some(words::error_text(&error));
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
            return;
        };
        let zone: Tz = self.local_timezone.parse().unwrap_or(chrono_tz::UTC);
        let local = date
            .to_naive()
            .and_hms_opt((start_minute / 60) as u32, (start_minute % 60) as u32, 0)
            .and_then(|value| zone.from_local_datetime(&value).earliest());
        let Some(start) = local.map(|value| value.timestamp()) else {
            return;
        };
        let draft = EventDraft {
            event_id: None,
            occurrence_start_utc: None,
            calendar_id,
            title: String::new(),
            location: String::new(),
            notes: String::new(),
            start_utc: start,
            end_utc: start + i64::from(self.prefs.default_minutes.max(5)) * 60,
            all_day: false,
            timezone: self.local_timezone.clone(),
            rrule: None,
            reminders: self.prefs.default_alerts(false),
            attendees: Vec::new(),
            scope: EventEditScope::All,
        };
        self.install_editor(
            EventDetails {
                draft,
                is_recurring: false,
                color: None,
                conference: None,
            },
            window,
            cx,
        );
    }

    fn open_existing_editor(
        &mut self,
        event_id: i64,
        occurrence_start_utc: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_event_editor(event_id, occurrence_start_utc, false, window, cx);
    }

    fn load_event_editor(
        &mut self,
        event_id: i64,
        occurrence_start_utc: i64,
        jump_to_date: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // C2.1: the event stays selected once the editor closes, for Enter, Delete and Ctrl+D.
        self.keys.selected = Some((event_id, occurrence_start_utc));
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.event_details(event_id, occurrence_start_utc) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(Some(details)) => {
                    if jump_to_date {
                        if details.draft.all_day {
                            if let Some(at) = DateTime::from_timestamp(occurrence_start_utc, 0) {
                                this.go_to_date(CivilDate::from_naive(at.date_naive()), cx);
                            }
                        } else {
                            this.go_to_epoch(occurrence_start_utc, cx);
                        }
                    }
                    this.install_editor(details, window, cx);
                }
                Ok(None) => {}
                Err(error) => log::warn!("could not load event editor: {error:#}"),
            })
            .ok();
        })
        .detach();
    }

    fn install_editor(
        &mut self,
        details: EventDetails,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let zone = if details.draft.all_day {
            chrono_tz::UTC
        } else {
            details.draft.timezone.parse().unwrap_or(chrono_tz::UTC)
        };
        let start = Utc
            .timestamp_opt(details.draft.start_utc, 0)
            .single()
            .unwrap_or_else(Utc::now)
            .with_timezone(&zone);
        let end = Utc
            .timestamp_opt(details.draft.end_utc, 0)
            .single()
            .unwrap_or_else(Utc::now)
            .with_timezone(&zone);
        let title = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Event title"))
                .default_value(details.draft.title.clone())
        });
        let date = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("YYYY-MM-DD")
                .default_value(start.format("%Y-%m-%d").to_string())
        });
        let start_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("09:00")
                .default_value(start.format("%H:%M").to_string())
        });
        let end_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("10:00")
                .default_value(end.format("%H:%M").to_string())
        });
        let zone_name = if details.draft.timezone.parse::<Tz>().is_ok() {
            details.draft.timezone.clone()
        } else {
            self.local_timezone.clone()
        };
        let zone_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Europe/London"))
                .default_value(zone_name)
        });
        let location = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Location"))
                .default_value(details.draft.location.clone())
        });
        let notes = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr("Notes"))
                .default_value(details.draft.notes.clone())
        });
        let repeat_end = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("YYYY-MM-DD")
                .default_value(
                    rrule_until(details.draft.rrule.as_deref()).unwrap_or_else(|| {
                        start
                            .date_naive()
                            .checked_add_months(chrono::Months::new(6))
                            .unwrap_or(start.date_naive())
                            .format("%Y-%m-%d")
                            .to_string()
                    }),
                )
        });
        let attendee =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("person@example.com")));
        let mut subscriptions = Vec::new();
        for input in [
            &title,
            &date,
            &start_input,
            &end_input,
            &zone_input,
            &location,
            &repeat_end,
            &attendee,
        ] {
            subscriptions.push(cx.subscribe(input, |this, _state, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_editor_conflicts(cx);
                    cx.notify();
                }
            }));
        }
        subscriptions.push(cx.subscribe(&notes, |_this, _state, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        }));
        let (frequency, repeat_days) =
            parse_repeat(details.draft.rrule.as_deref(), start.weekday());
        let kept_rule = details.draft.event_id.map(|_| KeptRule {
            rule: details.draft.rrule.clone(),
            frequency,
            days: repeat_days,
            end: repeat_end.read(cx).value().to_string(),
        });
        title.update(cx, |input, cx| input.focus(window, cx));
        self.editor = Some(EventEditor {
            event_id: details.draft.event_id,
            occurrence_start_utc: details.draft.occurrence_start_utc,
            calendar_id: details.draft.calendar_id,
            title,
            date,
            start: start_input,
            end: end_input,
            zone: zone_input,
            location,
            notes,
            repeat_end,
            attendee,
            all_day: details.draft.all_day,
            all_day_span: if details.draft.all_day {
                (details
                    .draft
                    .end_utc
                    .saturating_sub(details.draft.start_utc)
                    / 86_400)
                    .max(1) as u64
            } else {
                1
            },
            frequency,
            repeat_days,
            kept_rule,
            reminders: details.draft.reminders,
            attendees: details.draft.attendees,
            held_attendees: Vec::new(),
            color: details.color,
            color_changed: details.draft.event_id.is_none() && details.color.is_some(),
            meeting: details.conference,
            scope: details.draft.scope,
            recurring: details.is_recurring,
            saving: false,
            conflict_probe: None,
            error: None,
            _subscriptions: subscriptions,
        });
        self.refresh_editor_conflicts(cx);
        cx.notify();
    }

    fn editor_conflict_range(&self, draft: &EventDraft) -> Option<RangePlanForConflicts> {
        if draft.all_day {
            return None;
        }
        let zone: Tz = self.local_timezone.parse().ok()?;
        let local_day = |at| {
            DateTime::from_timestamp(at, 0)
                .map(|at| CivilDate::from_naive(at.with_timezone(&zone).date_naive()))
        };
        let first = local_day(draft.start_utc)?;
        let end = local_day(draft.end_utc)?.add_days(1);
        (!self.load.as_ref().is_some_and(|load| {
            load.plan.load_start <= first
                && load.plan.load_end >= end
                && load.local_timezone == self.local_timezone
        }))
        .then_some(RangePlanForConflicts { first, end })
    }

    fn refresh_editor_conflicts(&mut self, cx: &mut Context<Self>) {
        let Some(range) = self
            .editor_preview_draft(cx)
            .ok()
            .and_then(|draft| self.editor_conflict_range(&draft))
        else {
            return;
        };
        let Some(editor) = &mut self.editor else {
            return;
        };
        if editor
            .conflict_probe
            .as_ref()
            .is_some_and(|(prior, _)| *prior == range)
        {
            return;
        }
        editor.conflict_probe = Some((range, Vec::new()));
        let title = editor.title.clone();
        let model = self.model.clone();
        let timezone = self.local_timezone.clone();
        let executor = cx.background_executor().clone();
        let timer = executor.timer(Duration::from_millis(120));
        cx.spawn(async move |this, cx| {
            timer.await;
            let still_current = this
                .update(cx, |this, _| {
                    this.editor.as_ref().is_some_and(|editor| {
                        editor.title == title
                            && editor
                                .conflict_probe
                                .as_ref()
                                .is_some_and(|(prior, _)| *prior == range)
                    })
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let load = executor
                .spawn(async move {
                    let plan = snail_ui::calendar::RangePlan {
                        visible_start: range.first,
                        visible_end: range.end,
                        load_start: range.first,
                        load_end: range.end,
                    };
                    model.load(plan, &timezone, false)
                })
                .await;
            this.update(cx, |this, cx| {
                if let (Ok(mut load), Some(editor)) = (load, &this.editor)
                    && editor.title == title
                    && editor
                        .conflict_probe
                        .as_ref()
                        .is_some_and(|(prior, _)| *prior == range)
                {
                    this.hide_pending_delete(&mut load);
                    if let Some(editor) = &mut this.editor {
                        editor.conflict_probe = Some((range, load.occurrences));
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn request_load(&mut self, cx: &mut Context<Self>) {
        self.load_reminders(cx);
        self.generation += 1;
        let generation = self.generation;
        self.reload_timeline_tray(generation, cx);
        self.loading = true;
        let model = self.model.clone();
        let timezone = self.local_timezone.clone();
        let plan = range_plan(self.view, self.focused);
        let show_declined = crate::settings::calendar(cx).show_declined;
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.load(plan, &timezone, show_declined) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(mut load) => {
                        this.hide_pending_delete(&mut load);
                        this.load = Some(Arc::new(load));
                    }
                    Err(error) => log::warn!("calendar range load failed: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_calendar(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(load) = &self.load else { return };
        let Some(calendar) = load.calendars.iter().find(|calendar| calendar.id == id) else {
            return;
        };
        let visible = !calendar.visible;

        // The current frame drops hidden events immediately; persistence and the authoritative
        // reload happen off the UI thread.
        let mut next = (**load).clone();
        if let Some(calendar) = next.calendars.iter_mut().find(|calendar| calendar.id == id) {
            calendar.visible = visible;
        }
        if !visible {
            next.occurrences.retain(|event| event.calendar_id != id);
        }
        self.load = Some(Arc::new(next));
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        let model = self.model.clone();
        let timezone = self.local_timezone.clone();
        let plan = range_plan(self.view, self.focused);
        let show_declined = crate::settings::calendar(cx).show_declined;
        let task = cx.background_executor().spawn_guarded(async move {
            model.set_visible(id, visible)?;
            model.load(plan, &timezone, show_declined)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(mut load) => {
                        this.hide_pending_delete(&mut load);
                        this.load = Some(Arc::new(load));
                    }
                    Err(error) => log::warn!("calendar visibility update failed: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn editor_draft(&self, cx: &App) -> Result<EventDraft, String> {
        self.editor_draft_with_validation(cx, true)
    }

    fn editor_preview_draft(&self, cx: &App) -> Result<EventDraft, String> {
        self.editor_draft_with_validation(cx, false)
    }

    fn editor_draft_with_validation(
        &self,
        cx: &App,
        require_title: bool,
    ) -> Result<EventDraft, String> {
        let editor = self.editor.as_ref().ok_or(tr("The editor is closed"))?;
        let title = editor.title.read(cx).value().trim().to_string();
        if require_title && title.is_empty() {
            return Err(tr("Add a title before saving.").into());
        }
        let date = NaiveDate::parse_from_str(editor.date.read(cx).value().trim(), "%Y-%m-%d")
            .map_err(|_| tr("Use YYYY-MM-DD for the date.").to_string())?;
        let parse_time = |value: &str| {
            chrono::NaiveTime::parse_from_str(value.trim(), "%H:%M")
                .map_err(|_| tr("Use HH:MM for event times.").to_string())
        };
        let start_time = if editor.all_day {
            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        } else {
            parse_time(&editor.start.read(cx).value())?
        };
        let end_time = if editor.all_day {
            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        } else {
            parse_time(&editor.end.read(cx).value())?
        };
        let zone_name = match editor.zone.read(cx).value().trim() {
            "" => self.local_timezone.clone(),
            zone => zone.to_string(),
        };
        let zone: Tz = if editor.all_day {
            chrono_tz::UTC
        } else {
            zone_name.parse().map_err(|_| {
                tr!(
                    "“{zone_name}” is not a time zone Snail knows.",
                    zone_name = zone_name
                )
            })?
        };
        let start = zone
            .from_local_datetime(&date.and_time(start_time))
            .earliest()
            .ok_or_else(|| tr("That start time does not exist in this timezone.").to_string())?;
        let mut end_date = date;
        if editor.all_day {
            end_date = date
                .checked_add_days(chrono::Days::new(editor.all_day_span))
                .ok_or(tr("The date is out of range"))?;
        } else if end_time <= start_time {
            end_date = date.succ_opt().ok_or(tr("The date is out of range"))?;
        }
        let end = zone
            .from_local_datetime(&end_date.and_time(end_time))
            .earliest()
            .ok_or_else(|| tr("That end time does not exist in this timezone.").to_string())?;
        let rrule = build_rrule(editor, date, cx)?;
        Ok(EventDraft {
            event_id: editor.event_id,
            occurrence_start_utc: editor.occurrence_start_utc,
            calendar_id: editor.calendar_id,
            title,
            location: editor.location.read(cx).value().trim().to_string(),
            notes: editor.notes.read(cx).value().trim().to_string(),
            start_utc: start.timestamp(),
            end_utc: end.timestamp(),
            all_day: editor.all_day,
            timezone: if editor.all_day {
                zone_name
            } else {
                zone.name().to_string()
            },
            rrule,
            reminders: editor.reminders.clone(),
            attendees: editor.attendees.clone(),
            scope: editor.scope,
        })
    }

    fn save_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.saving || self.calendar_read_only(editor.calendar_id))
        {
            return;
        }
        let draft = match self.editor_draft(cx) {
            Ok(draft) => draft,
            Err(error) => {
                if let Some(editor) = &mut self.editor {
                    editor.error = Some(error);
                }
                cx.notify();
                return;
            }
        };
        let mut color_change = None;
        if let Some(editor) = &mut self.editor {
            editor.saving = true;
            editor.error = None;
            color_change = editor.color_changed.then_some(editor.color);
        }
        let model = self.model.clone();
        let now = Utc::now().timestamp();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.save_event_with_color(&draft, color_change, now) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(_) => {
                    this.editor = None;
                    window.focus(&this.focus, cx);
                    this.request_load(cx);
                    cx.emit(CalendarRequest::Sync);
                }
                Err(error) => {
                    if let Some(editor) = &mut this.editor {
                        editor.saving = false;
                        editor.error = Some(tr!(
                            "Could not save: {error}",
                            error = words::error_text(&error)
                        ));
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn display_timezone(&self) -> &str {
        &self.local_timezone
    }

    /// Capture a follow-up from the saved occurrence, not unsaved edits in the event sheet.
    fn follow_up_event(&mut self, cx: &mut Context<Self>) {
        let Some((event_id, occurrence)) = self
            .editor
            .as_ref()
            .and_then(|editor| Some((editor.event_id?, editor.occurrence_start_utc?)))
        else {
            return;
        };
        let model = self.model.clone();
        let zone = self.local_timezone.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.capture_event_reminder(event_id, occurrence, &zone, Utc::now().timestamp())
        });
        self.editor = None;
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok((id, title, due)) => {
                    this.request_load(cx);
                    cx.emit(CalendarRequest::QuickAdd(
                        crate::quick_add::QuickAddContext {
                            prefill: format!("{title} "),
                            source_title: Some(title),
                            existing_reminder: Some(id),
                            due,
                            event_id: Some(event_id),
                            event_occurrence_start: Some(occurrence),
                            link_label: Some(tr("Follow-up · saved to Inbox").into()),
                            ..Default::default()
                        },
                    ));
                }
                Err(error) => {
                    this.notice = Some(words::error_text(&error));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn calendar_read_only(&self, id: i64) -> bool {
        self.load
            .as_ref()
            .and_then(|load| load.calendars.iter().find(|calendar| calendar.id == id))
            .is_some_and(|calendar| calendar.read_only)
    }

    fn delete_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        let (Some(event_id), Some(occurrence)) = (editor.event_id, editor.occurrence_start_utc)
        else {
            return;
        };
        if editor.saving || self.calendar_read_only(editor.calendar_id) {
            return;
        }
        let scope = editor.scope;
        let title = editor.title.read(cx).value().to_string();
        self.editor = None;
        window.focus(&self.focus, cx);
        self.queue_event_delete(event_id, occurrence, scope, title, cx);
    }

    fn add_attendee(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let email = editor.attendee.read(cx).value().trim().to_ascii_lowercase();
        if !email.contains('@') || editor.attendees.iter().any(|item| item.email == email) {
            return;
        }
        editor.attendees.push(AttendeeRow {
            id: 0,
            event_id: editor.event_id.unwrap_or_default(),
            email,
            display_name: None,
            role: "required".into(),
            status: "needs-action".into(),
            is_self: false,
        });
        editor
            .attendee
            .update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    fn schedule_minute_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.minute_scheduled {
            return;
        }
        self.minute_scheduled = true;
        // GPUI requires this handoff to start in render. The background timer wakes exactly at the
        // next minute boundary and the next render schedules the following tick.
        cx.on_next_frame(window, |_this, _window, cx| {
            let wait = Duration::from_secs(60 - (Utc::now().timestamp() as u64 % 60));
            let timer = cx.background_executor().timer(wait);
            cx.spawn(async move |this, cx| {
                timer.await;
                this.update(cx, |this, cx| {
                    if this.prefs.timezone.is_none() {
                        let zone = CalendarModel::local_timezone();
                        if this.local_timezone != zone {
                            this.local_timezone = zone;
                            this.request_load(cx);
                        }
                    }
                    let (today, minute) = local_now(&this.local_timezone);
                    if this.today != today {
                        this.today = today;
                        if matches!(
                            this.reminders.list,
                            Some(snail_core::store::ReminderList::Today(_))
                        ) {
                            this.reminders.list =
                                Some(snail_core::store::ReminderList::Today(today.to_naive()));
                        }
                        this.load_reminders(cx);
                    }
                    this.now_minute = minute;
                    this.minute_scheduled = false;
                    cx.notify();
                })
                .ok();
            })
            .detach();
        });
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let grid = month_grid(self.focused);
        let month_name = words::date(&self.focused.to_naive(), "%B %Y");
        let mut mini = div().grid().grid_cols(7).grid_rows(6).w_full();
        for cell in grid {
            let selected = cell.date == self.focused;
            let today = cell.date == self.today;
            let date = cell.date;
            mini = mini.child(
                div()
                    .id(("mini-day", date_key(cell.date)))
                    .named(day_name(date))
                    .chosen(selected)
                    .h(px(MINI_MONTH_CELL_PX))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(MINI_MONTH_CELL_PX / 2.0))
                    .cursor_pointer()
                    .when(selected && !today, |this| {
                        this.bg(style::color(palette.colors.accent_tint))
                    })
                    .when(today, |this| {
                        this.bg(style::color(palette.colors.accent_fill))
                    })
                    .when(!cell.in_month && !today, |this| {
                        this.text_color(style::color(palette.colors.faint))
                    })
                    .on_press(cx.listener(move |this, _, _, cx| this.select_date(date, cx)))
                    // Every day is in the main part as well.
                    .tab_stop(false)
                    .child(style::text(
                        cell.date.day.to_string(),
                        if today {
                            TextRole::MonthDayToday
                        } else if cell.in_month {
                            TextRole::MonthDayNumeral
                        } else {
                            TextRole::MonthDayOutside
                        },
                        cx,
                    )),
            );
        }

        let calendars = self
            .load
            .as_ref()
            .map(|load| load.calendars.clone())
            .unwrap_or_default();
        let column = div()
            .flex_none()
            .w_full()
            .min_h_full()
            .flex()
            .flex_col()
            .px_3()
            .py_3()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(style::text(month_name, TextRole::ListHeaderTitle, cx))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(self.sidebar_arrow("mini-prev", "‹", -1, cx))
                            .child(self.sidebar_arrow("mini-next", "›", 1, cx)),
                    ),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(7)
                    .children(snail_ui::calendar::week_days().map(|day| {
                        let day = words::weekday_letter(day);
                        div()
                            .h(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(style::text(day, TextRole::WeekdayLabel, cx))
                    })),
            )
            .child(mini)
            .child(self.calendar_list(calendars, cx))
            .when_some(self.notice.clone(), |this, notice| {
                this.child(
                    div()
                        .id("calendar-notice")
                        .px_1()
                        .cursor_pointer()
                        .on_press(cx.listener(|this, _, _, cx| {
                            this.notice = None;
                            cx.notify();
                        }))
                        .child(style::text(notice, TextRole::SidebarCount, cx)),
                )
            })
            .child(self.reminders_sidebar(cx))
            .child(div().flex_1())
            .when(self.loading, |this| {
                this.child(style::text("Loading…", TextRole::SidebarCount, cx))
            })
            .child(style::text(
                self.local_timezone.clone(),
                TextRole::SidebarCount,
                cx,
            ));
        // The reminders below the calendars can run past the window: the sidebar scrolls.
        div()
            .id("calendar-sidebar")
            .overflow_y_scroll()
            .flex_none()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .bg(style::color(palette.colors.chrome))
            .border_r_1()
            .border_color(style::sidebar_edge(palette))
            .child(column)
            .into_any_element()
    }

    fn sidebar_arrow(
        &self,
        id: &'static str,
        label: &'static str,
        direction: i32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id(id)
            .named(if direction < 0 {
                "Previous month"
            } else {
                "Next month"
            })
            .size(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
            .on_press(cx.listener(move |this, _, _, cx| {
                this.focused = this.focused.add_months(direction);
                this.request_load(cx);
                cx.notify();
            }))
            .child(label)
            .into_any_element()
    }

    fn header(&self, height: f32, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let short =
            self.short_title && matches!(self.view, CalendarView::Day | CalendarView::Timeline);
        let title = match self.view {
            CalendarView::Month => words::date(&self.focused.to_naive(), "%B"),
            CalendarView::Week => tr!("Week {number}", number = self.focused.iso_week()),
            CalendarView::ThreeDay => words::date(&self.focused.to_naive(), "%b %-d"),
            CalendarView::Day | CalendarView::Timeline if short => {
                words::date(&self.focused.to_naive(), "%a, %b %-d")
            }
            CalendarView::Day => words::date(&self.focused.to_naive(), "%A, %B %-d"),
            CalendarView::Agenda => tr("Agenda").into(),
            CalendarView::Timeline => words::date(&self.focused.to_naive(), "%A, %B %-d"),
        };
        div()
            .h(px(height))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px_5()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(
                // A long date gives way to the buttons in a narrow window.
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_baseline()
                    .gap_3()
                    .child(
                        style::text(
                            title,
                            if self.view == CalendarView::Month {
                                TextRole::CalendarMonthTitle
                            } else if short {
                                TextRole::CalendarTitleShort
                            } else {
                                TextRole::CalendarTitle
                            },
                            cx,
                        )
                        .min_w_0()
                        .truncate(),
                    )
                    // The month beside it says the year when there is no room here.
                    .when(!short, |this| {
                        this.child(style::text(
                            self.focused.year.to_string(),
                            TextRole::CalendarYear,
                            cx,
                        ))
                    })
                    .when(self.view == CalendarView::Month, |this| {
                        this.child(style::text(
                            tr!("W{number}", number = self.focused.iso_week()),
                            TextRole::CalendarYear,
                            cx,
                        ))
                        .child(style::text(
                            trn!(
                                self.load
                                    .as_ref()
                                    .map(|load| load
                                        .calendars
                                        .iter()
                                        .filter(|calendar| calendar.visible)
                                        .count())
                                    .unwrap_or(0),
                                "{count} calendar",
                                "{count} calendars"
                            ),
                            TextRole::CalendarYear,
                            cx,
                        ))
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("calendar-new-event")
                            .h(px(30.0))
                            .px_3()
                            .mr_2()
                            .flex()
                            .items_center()
                            .rounded(px(palette.radii.button))
                            .cursor_pointer()
                            .bg(style::color(palette.colors.accent_fill))
                            .on_press(cx.listener(|this, _, window, cx| {
                                this.open_new_editor(this.focused, 9 * 60, window, cx)
                            }))
                            .child(style::text(
                                "+ New event",
                                TextRole::CalendarButtonLabelFilled,
                                cx,
                            )),
                    )
                    .when(
                        crate::settings::mail_by_month(cx) && self.view() == CalendarView::Month,
                        |this| this.child(self.month_mail_button(cx)),
                    )
                    .child(self.step_button("calendar-prev", "‹", -1, cx))
                    .child(self.today_button(cx))
                    .child(self.step_button("calendar-next", "›", 1, cx)),
            )
            .into_any_element()
    }

    fn step_button(
        &self,
        id: &'static str,
        label: &'static str,
        direction: i32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id(id)
            .named(if direction < 0 { "Previous" } else { "Next" })
            .size(px(30.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(move |this, _, _, cx| this.step(direction, cx)))
            .child(label)
            .into_any_element()
    }

    /// E21.7: open Mail on the month on show.
    fn month_mail_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let focused = self.focused;
        div()
            .id("calendar-month-mail")
            .h(px(30.0))
            .px_3()
            .mr_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(move |_this, _, _, cx| {
                cx.emit(ShowMailFor {
                    year: focused.year,
                    month: focused.month,
                    day: None,
                })
            }))
            .child(icon(Icon::Envelope).text_color(style::color(palette.colors.secondary)))
            .child(style::text("Mail", TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    fn today_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id("calendar-today")
            .h(px(30.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(|this, _, window, cx| {
                this.go_today(cx);
                if this.prefs.plan_my_day {
                    this.open_day_plan(window, cx);
                }
            }))
            .child(style::text("Today", TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    fn month_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let occurrences = self.occurrences();
        let reminder_days = self.grid_reminders(self.prefs.reminders_in_month);
        let mut cells = div().grid().grid_cols(7).grid_rows(6).flex_1().min_h_0();
        for cell in month_grid(self.focused) {
            let events: Vec<_> = occurrences
                .iter()
                .filter(|event| event.rendered.local_date == cell.date)
                .collect();
            let reminders = reminder_days
                .get(&cell.date)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut chips: Vec<(Option<u16>, AnyElement)> = Vec::new();
            for event in events {
                chips.push((
                    (!event.rendered.all_day).then_some(event.rendered.local_start_minute),
                    self.month_chip(event, cx),
                ));
            }
            for (reminder, due) in reminders {
                chips.push((due.minute, self.reminder_chip(reminder, due.minute, cx)));
            }
            chips.sort_by_key(|(time, _)| *time);
            let overflow = chips.len().saturating_sub(3);
            let date = cell.date;
            let week_number =
                (self.prefs.week_numbers && cell.column == 0).then_some(cell.iso_week);
            cells = cells.child(
                div()
                    .id(("month-cell", date_key(cell.date)))
                    .named(day_name(date))
                    .chosen(date == self.focused)
                    .min_h_0()
                    .p_2()
                    .overflow_hidden()
                    .border_r_1()
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .cursor_pointer()
                    .when(cell.date == self.today, |this| {
                        this.bg(style::color(palette.colors.accent_tint))
                    })
                    .on_press(cx.listener(move |this, _, _, cx| this.select_date(date, cx)))
                    // The arrows go from day to day, so Tab stops at one of them only.
                    .tab_stop(date == self.focused)
                    .group("month-cell")
                    .relative()
                    // C2.4: the ISO week number, in the first cell of each row.
                    .when_some(week_number, |this, week| {
                        this.child(div().absolute().bottom(px(4.0)).right(px(6.0)).child(
                            style::text(
                                tr!("W{number}", number = week),
                                TextRole::SidebarCount,
                                cx,
                            ),
                        ))
                    })
                    // E21.7: this day's mail, from a small envelope that appears on hover.
                    .when(crate::settings::mail_by_month(cx), |this| {
                        this.child(
                            div()
                                .id(("month-cell-mail", date_key(date)))
                                .named("Mail from this day")
                                .absolute()
                                .top(px(6.0))
                                .right(px(6.0))
                                .size(px(22.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(palette.radii.button))
                                .invisible()
                                .group_hover("month-cell", |this| this.visible())
                                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                .on_press(cx.listener(move |_this, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(ShowMailFor {
                                        year: date.year,
                                        month: date.month,
                                        day: Some(date.day),
                                    })
                                }))
                                // The Day view has the same button in plain sight.
                                .tab_stop(false)
                                .child(
                                    icon(Icon::Envelope)
                                        .text_color(style::color(palette.colors.soft)),
                                ),
                        )
                    })
                    .child(
                        div()
                            .size(px(25.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(13.0))
                            .when(cell.date == self.today, |this| {
                                this.bg(style::color(palette.colors.accent_fill))
                            })
                            .when(!cell.in_month && cell.date != self.today, |this| {
                                this.text_color(style::color(palette.colors.faint))
                            })
                            .child(style::text(
                                cell.date.day.to_string(),
                                if cell.date == self.today {
                                    TextRole::MonthDayToday
                                } else if cell.in_month {
                                    TextRole::MonthDayNumeral
                                } else {
                                    TextRole::MonthDayOutside
                                },
                                cx,
                            )),
                    )
                    .children(chips.into_iter().take(3).map(|(_, chip)| chip))
                    .when(overflow > 0, |this| {
                        this.child(
                            div()
                                .id(("month-more-items", date_key(date)))
                                // Keep the route to the complete day visible in compact cells,
                                // even when three chips already fill the space below the date.
                                .absolute()
                                .left(px(40.0))
                                .top(px(12.0))
                                .cursor_pointer()
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_view(CalendarView::Day, cx);
                                    this.go_to_date(date, cx);
                                }))
                                .child(style::text(
                                    tr!("+{overflow} more", overflow = overflow),
                                    TextRole::SidebarCount,
                                    cx,
                                )),
                        )
                    }),
            );
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(88.0, cx))
            .child(
                div()
                    .h(px(30.0))
                    .flex_none()
                    .grid()
                    .grid_cols(7)
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .children(
                        snail_ui::calendar::week_days()
                            .map(weekday_name)
                            .map(|day| {
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(style::text(day, TextRole::WeekdayLabel, cx))
                            }),
                    ),
            )
            .child(cells)
            .into_any_element()
    }

    fn month_chip(&self, event: &CalendarOccurrence, cx: &mut Context<Self>) -> AnyElement {
        self.event_chip(event, TextRole::EventNotes, cx)
    }

    fn event_chip(
        &self,
        event: &CalendarOccurrence,
        title_role: TextRole,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let event_id = event.event_id;
        let occurrence_start = event.occurrence_start_utc;
        div()
            .id(("month-event", occurrence_start as u64))
            .named(read_out::event(event))
            .mt_1()
            .h(px(20.0))
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(palette.radii.label))
            .bg(event_tint(event, palette))
            .when(self.is_selected(event), |this| {
                this.border_1()
                    .border_color(style::color(palette.colors.accent))
            })
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_press(cx.listener(move |this, _, window, cx| {
                this.open_existing_editor(event_id, occurrence_start, window, cx)
            }))
            .child(
                div()
                    .size(px(6.0))
                    .rounded(px(3.0))
                    .bg(event_accent(event, palette)),
            )
            .child(style::text(event.title.clone(), title_role, cx).truncate())
            .when(self.has_conflict(event), |this| {
                this.child(self.conflict_dot(cx))
            })
            .into_any_element()
    }

    fn time_grid_view(
        &mut self,
        days: usize,
        pitch: GridPitch,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let header_height = if days == 7 {
            78.0
        } else if days == 3 {
            78.0
        } else {
            106.0
        };
        let start = if days == 7 {
            self.focused.start_of_week()
        } else {
            self.focused
        };
        let dates: Vec<_> = (0..days).map(|day| start.add_days(day as i64)).collect();
        let all_day: Vec<_> = self
            .occurrences()
            .iter()
            .filter(|event| event.rendered.all_day && dates.contains(&event.rendered.local_date))
            .cloned()
            .collect();
        let grid_height = pitch.pixels() * 24.0;
        if self.initial_scroll_pending {
            // A found event (C2.2) rather than now.
            let anchor = self.keys.scroll_to_minute.take().unwrap_or(self.now_minute);
            let target = (anchor.saturating_sub(60) as f32 / 60.0) * pitch.pixels();
            self.time_scroll.set_offset(point(px(0.0), px(-target)));
            self.initial_scroll_pending = false;
        }

        let reminder_days = self.grid_reminders(if days == 1 {
            self.prefs.reminders_in_day
        } else {
            self.prefs.reminders_in_week
        });
        let gutter = self.gutter();
        let second_zone = self.second_zone(start);
        let mut columns = div()
            .relative()
            .ml(px(gutter))
            .h(px(grid_height))
            .grid()
            .grid_cols(days as u16);
        for (index, date) in dates.iter().copied().enumerate() {
            let day_events: Vec<_> = self
                .occurrences()
                .iter()
                .filter(|event| !event.rendered.all_day && event.rendered.local_date == date)
                .cloned()
                .collect();
            let timed_reminders = reminder_days
                .get(&date)
                .into_iter()
                .flatten()
                .filter_map(|(item, due)| due.minute.map(|minute| (item, minute)))
                .collect::<Vec<_>>();
            let mut intervals: Vec<_> = day_events
                .iter()
                .map(|event| Interval {
                    id: GridAppointment::Event(event.event_id, event.occurrence_start_utc),
                    start: event.rendered.local_start_minute as i64,
                    end: end_minute(event) as i64,
                })
                .collect();
            intervals.extend(timed_reminders.iter().map(|(item, minute)| Interval {
                id: GridAppointment::Reminder(item.id),
                start: i64::from(*minute),
                end: i64::from(reminder_end_minute(item, *minute)),
            }));
            let packed = pack_overlaps(&intervals);
            let mut column = div()
                .id(("time-day", index))
                .relative()
                .h(px(grid_height))
                .border_r_1()
                .border_color(style::color(palette.colors.border_soft))
                .when(date == self.today, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                });
            // C2.4: shade the hours outside working hours.
            let (work_start, work_end) = (self.prefs.work_start, self.prefs.work_end.min(24 * 60));
            if work_start < work_end {
                let shade = style::color(palette.colors.sunken).opacity(0.7);
                column = column
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(f32::from(work_start) / 60.0 * pitch.pixels()))
                            .bg(shade),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(f32::from(work_end) / 60.0 * pitch.pixels()))
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .bg(shade),
                    );
            }
            for hour in 0..24 {
                column = column.child(
                    div()
                        .absolute()
                        .top(px(hour as f32 * pitch.pixels()))
                        .left_0()
                        .right_0()
                        .border_t_1()
                        .border_color(style::color(palette.colors.border_hairline)),
                );
            }
            for quarter in 0..96 {
                let start_minute = quarter * 15;
                let payload = CalendarDrag(
                    EventDrag {
                        event_id: None,
                        kind: snail_ui::calendar::DragKind::Create,
                        start_minute,
                        end_minute: start_minute + 15,
                    },
                    index,
                );
                column = column.child(
                    div()
                        .id(("create-slot", index * 96 + quarter as usize))
                        .absolute()
                        .top(px(start_minute as f32 / 60.0 * pitch.pixels()))
                        .left_0()
                        .right_0()
                        .h(px(pitch.pixels() / 4.0))
                        .cursor_crosshair()
                        .on_drag(payload, |payload, _, _, cx| {
                            cx.new(|_| CalendarDragPreview(payload.clone()))
                        })
                        .on_drag_move(cx.listener(
                            move |this, event: &DragMoveEvent<CalendarDrag>, _, cx| {
                                let payload = event.drag(cx).0.clone();
                                let relative_y =
                                    style::units(event.event.position.y - event.bounds.top());
                                let target = payload.start_minute
                                    + (relative_y / pitch.pixels() * 60.0) as i32;
                                this.drag_preview =
                                    Some(apply_drag(&payload, target - payload.end_minute));
                                this.drag_preview_day = Some(index);
                                cx.notify();
                            },
                        )),
                );
            }
            for event in day_events {
                let Some(slot) = packed.iter().find(|slot| {
                    slot.id == GridAppointment::Event(event.event_id, event.occurrence_start_utc)
                }) else {
                    continue;
                };
                let rect = time_rect(
                    event.rendered.local_start_minute as i32,
                    end_minute(&event) as i32,
                    0,
                    pitch,
                    3.0,
                );
                column = column.child(self.timed_event(
                    event,
                    slot.left_fraction,
                    slot.width_fraction,
                    rect.top,
                    rect.height,
                    index,
                    pitch,
                    cx,
                ));
            }
            for (item, minute) in timed_reminders {
                if let Some(slot) = packed
                    .iter()
                    .find(|slot| slot.id == GridAppointment::Reminder(item.id))
                {
                    let rect = time_rect(
                        i32::from(minute),
                        i32::from(reminder_end_minute(item, minute)),
                        0,
                        pitch,
                        2.0,
                    );
                    column = column.child(self.timed_reminder(
                        item,
                        minute,
                        slot.left_fraction,
                        slot.width_fraction,
                        rect.top,
                        rect.height,
                        cx,
                    ));
                }
            }
            if date == self.today {
                let top = now_line(self.now_minute, 0, pitch);
                column = column.child(
                    div()
                        .absolute()
                        .top(px(top))
                        .left_0()
                        .right_0()
                        .h(px(1.5))
                        .bg(style::color(palette.colors.accent))
                        .child(
                            div()
                                .absolute()
                                .left(px(-4.0))
                                .top(px(-3.25))
                                .size(px(8.0))
                                .rounded(px(4.0))
                                .bg(style::color(palette.colors.accent)),
                        ),
                );
            }
            if self.drag_preview_day == Some(index)
                && let Some(preview) = self.drag_preview.clone()
            {
                let rect = time_rect(preview.start_minute, preview.end_minute, 0, pitch, 3.0);
                column = column.child(
                    div()
                        .absolute()
                        .top(px(rect.top))
                        .left(px(3.0))
                        .right(px(3.0))
                        .h(px(rect.height))
                        .rounded(px(palette.radii.label))
                        .border_1()
                        .border_color(style::color(palette.colors.accent))
                        .bg(style::color(palette.colors.accent_tint))
                        .child(style::text(
                            "Preview · 15 min snap",
                            TextRole::EventNotes,
                            cx,
                        )),
                );
            }
            columns = columns.child(column);
        }

        let drag_pitch = pitch;
        let drag_days = days;
        let time_scroll = self.time_scroll.clone();
        let body = div()
            .id("calendar-time-scroll")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.time_scroll)
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<CalendarDrag>, _, cx| {
                    let payload = event.drag(cx).0.clone();
                    let scroll_y = -style::units(time_scroll.offset().y);
                    let relative_y =
                        style::units(event.event.position.y - event.bounds.top()) + scroll_y;
                    let target = (relative_y / drag_pitch.pixels() * 60.0) as i32;
                    let available_width = (style::units(event.bounds.size.width) - gutter).max(1.0);
                    let relative_x = (style::units(event.event.position.x - event.bounds.left())
                        - gutter)
                        .clamp(0.0, available_width - 1.0);
                    this.drag_preview_day = Some(
                        (relative_x / (available_width / drag_days as f32))
                            .floor()
                            .clamp(0.0, drag_days.saturating_sub(1) as f32)
                            as usize,
                    );
                    let anchor = match payload.kind {
                        snail_ui::calendar::DragKind::Create
                        | snail_ui::calendar::DragKind::ResizeEnd => payload.end_minute,
                        snail_ui::calendar::DragKind::Move
                        | snail_ui::calendar::DragKind::ResizeStart => payload.start_minute,
                    };
                    this.drag_preview = Some(apply_drag(&payload, target - anchor));
                    cx.notify();
                }),
            )
            .on_drop(cx.listener(|this, payload: &CalendarDrag, _, cx| {
                if this.drag_preview.is_none() {
                    this.drag_preview = Some(payload.0.clone());
                    this.drag_preview_day = Some(payload.1);
                }
                cx.notify();
            }))
            .child(
                div()
                    .relative()
                    .h(px(grid_height))
                    .children((0..24).map(|hour| {
                        div()
                            .absolute()
                            .top(px(hour as f32 * pitch.pixels() - 7.0))
                            .left(px(gutter - GUTTER))
                            .w(px(52.0))
                            .flex()
                            .justify_end()
                            .pr_2()
                            .child(style::text(
                                format!("{hour:02}:00"),
                                TextRole::HourGutter,
                                cx,
                            ))
                    }))
                    .when_some(second_zone.as_ref(), |this, (_, _, hours)| {
                        this.children(hours.iter().enumerate().map(|(hour, label)| {
                            div()
                                .absolute()
                                .top(px(hour as f32 * pitch.pixels() - 7.0))
                                .left_0()
                                .w(px(SECOND_GUTTER))
                                .flex()
                                .justify_end()
                                .pr_1()
                                .opacity(0.6)
                                .child(style::text(label.clone(), TextRole::HourGutter, cx))
                        }))
                    })
                    .child(columns)
                    .when(
                        pitch == GridPitch::ThreeDay && dates.contains(&self.today),
                        |this| {
                            let top = now_line(self.now_minute, 0, pitch);
                            this.child(
                                div()
                                    .absolute()
                                    .top(px(top - 10.0))
                                    .left(px(gutter - GUTTER + 5.0))
                                    .w(px(48.0))
                                    .h(px(20.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(palette.radii.label))
                                    .bg(style::color(palette.colors.accent_fill))
                                    .child(style::text(
                                        format!(
                                            "{:02}:{:02}",
                                            self.now_minute / 60,
                                            self.now_minute % 60
                                        ),
                                        TextRole::CalendarButtonLabelFilled,
                                        cx,
                                    )),
                            )
                        },
                    ),
            );

        let calendar = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(self.header(header_height, cx))
            .child(self.day_headers(&dates, cx))
            .child(self.all_day_band(&dates, &all_day, &reminder_days, cx))
            .child(body);

        if days == 1 {
            div()
                .size_full()
                .flex()
                .child(calendar)
                .child(self.day_rail(cx))
                .into_any_element()
        } else {
            calendar.into_any_element()
        }
    }

    fn day_headers(&self, dates: &[CivilDate], cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let gutter = self.gutter();
        let zones = dates.first().and_then(|date| self.second_zone(*date));
        div()
            .relative()
            .h(px(52.0))
            .flex_none()
            .pl(px(gutter))
            .when_some(zones, |this, (primary, second, _)| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .bottom(px(6.0))
                        .w(px(gutter))
                        .flex()
                        .child(
                            div()
                                .w(px(SECOND_GUTTER))
                                .flex()
                                .justify_end()
                                .pr_1()
                                .opacity(0.6)
                                .child(style::text(second, TextRole::HourGutter, cx)),
                        )
                        .child(
                            div()
                                .w(px(52.0))
                                .flex()
                                .justify_end()
                                .pr_2()
                                .child(style::text(primary, TextRole::HourGutter, cx)),
                        ),
                )
            })
            .grid()
            .grid_cols(dates.len() as u16)
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .children(dates.iter().copied().map(|date| {
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .border_r_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .when(date == self.today, |this| {
                        this.text_color(style::color(palette.colors.accent))
                    })
                    .child(style::text(
                        words::date(&date.to_naive(), "%a"),
                        TextRole::WeekdayLabel,
                        cx,
                    ))
                    .child(style::text(
                        date.day.to_string(),
                        TextRole::MonthDayNumeral,
                        cx,
                    ))
            }))
            .into_any_element()
    }

    fn all_day_band(
        &self,
        dates: &[CivilDate],
        events: &[CalendarOccurrence],
        reminders: &ReminderDays<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let show_reminders = dates.iter().any(|date| {
            reminders
                .get(date)
                .is_some_and(|items| items.iter().any(|(_, due)| due.minute.is_none()))
        });
        div()
            .h(px(if show_reminders { 86.0 } else { 40.0 }))
            .flex_none()
            .pl(px(self.gutter()))
            .grid()
            .grid_cols(dates.len() as u16)
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .children(dates.iter().copied().map(|date| {
                div()
                    .min_w_0()
                    .border_r_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .children(
                        events
                            .iter()
                            .filter(move |event| event.rendered.local_date == date)
                            .take(1)
                            .map(|event| self.month_chip(event, cx)),
                    )
                    .children(
                        reminders
                            .get(&date)
                            .into_iter()
                            .flatten()
                            .filter(|(_, due)| due.minute.is_none())
                            .take(2)
                            .map(|(item, _)| self.reminder_chip(item, None, cx)),
                    )
                    .when(
                        reminders.get(&date).is_some_and(|items| {
                            items.iter().filter(|(_, due)| due.minute.is_none()).count() > 2
                        }),
                        |this| {
                            this.child(
                                div()
                                    .id(("all-day-more-reminders", date_key(date)))
                                    .cursor_pointer()
                                    .px_1()
                                    .on_press(cx.listener(move |this, _, window, cx| {
                                        this.show_day_reminders(date, window, cx)
                                    }))
                                    .child(style::text(
                                        "More reminders…",
                                        TextRole::SidebarCount,
                                        cx,
                                    )),
                            )
                        },
                    )
            }))
            .into_any_element()
    }

    fn timed_event(
        &self,
        event: CalendarOccurrence,
        left: f32,
        width: f32,
        top: f32,
        height: f32,
        day_index: usize,
        pitch: GridPitch,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let event_id = event.event_id;
        let occurrence_start = event.occurrence_start_utc;
        let payload = CalendarDrag(
            EventDrag {
                event_id: Some(event.event_id),
                kind: snail_ui::calendar::DragKind::Move,
                start_minute: event.rendered.local_start_minute as i32,
                end_minute: end_minute(&event) as i32,
            },
            day_index,
        );
        let resize_start = CalendarDrag(
            EventDrag {
                kind: snail_ui::calendar::DragKind::ResizeStart,
                ..payload.0.clone()
            },
            day_index,
        );
        let resize_end = CalendarDrag(
            EventDrag {
                kind: snail_ui::calendar::DragKind::ResizeEnd,
                ..payload.0.clone()
            },
            day_index,
        );
        div()
            .id(("timed-event", event.event_id as u64))
            .named(read_out::event(&event))
            .absolute()
            .top(px(top))
            .left(relative(left))
            .w(relative(width))
            .h(px(height))
            .px_2()
            .py_1()
            .overflow_hidden()
            .cursor_grab()
            .rounded(px(palette.radii.label))
            .border_l_2()
            .border_color(event_accent(&event, palette))
            .bg(event_tint(&event, palette))
            .when(self.has_conflict(&event), |this| {
                this.child(
                    div()
                        .absolute()
                        .top(px(3.0))
                        .right(px(4.0))
                        .size(px(7.0))
                        .rounded(px(3.5))
                        .bg(style::color(palette.colors.home)),
                )
            })
            .when(self.is_selected(&event), |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(palette.radii.label))
                        .border_2()
                        .border_color(style::color(palette.colors.accent)),
                )
            })
            .on_press(cx.listener(move |this, _, window, cx| {
                this.open_existing_editor(event_id, occurrence_start, window, cx)
            }))
            .on_drag(payload, |payload, _, _, cx| {
                cx.new(|_| CalendarDragPreview(payload.clone()))
            })
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<CalendarDrag>, _, cx| {
                    let payload = event.drag(cx).0.clone();
                    let relative_y = style::units(event.event.position.y - event.bounds.top());
                    let delta = (relative_y / pitch.pixels() * 60.0) as i32;
                    this.drag_preview = Some(apply_drag(&payload, delta));
                    this.drag_preview_day = Some(day_index);
                    cx.notify();
                }),
            )
            .child(style::text(event.title, TextRole::EventTitle, cx).truncate())
            .child(style::text(
                event.rendered.local_label,
                TextRole::EventTime,
                cx,
            ))
            .when_some(event.rendered.original_label, |this, original| {
                this.child(style::text(original, TextRole::EventNotes, cx))
            })
            .child(
                div()
                    .id(("resize-start", event.event_id as u64))
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(5.0))
                    .cursor_row_resize()
                    .on_drag(resize_start, |payload, _, _, cx| {
                        cx.new(|_| CalendarDragPreview(payload.clone()))
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<CalendarDrag>, _, cx| {
                            let payload = event.drag(cx).0.clone();
                            let relative_y =
                                style::units(event.event.position.y - event.bounds.top());
                            let delta = (relative_y / pitch.pixels() * 60.0) as i32;
                            this.drag_preview = Some(apply_drag(&payload, delta));
                            this.drag_preview_day = Some(day_index);
                            cx.notify();
                        },
                    )),
            )
            .child(
                div()
                    .id(("resize-end", event.event_id as u64))
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(px(5.0))
                    .cursor_row_resize()
                    .on_drag(resize_end, |payload, _, _, cx| {
                        cx.new(|_| CalendarDragPreview(payload.clone()))
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<CalendarDrag>, _, cx| {
                            let payload = event.drag(cx).0.clone();
                            let relative_y =
                                style::units(event.event.position.y - event.bounds.top());
                            let delta = (relative_y / pitch.pixels() * 60.0) as i32;
                            this.drag_preview = Some(apply_drag(&payload, delta));
                            this.drag_preview_day = Some(day_index);
                            cx.notify();
                        },
                    )),
            )
            .into_any_element()
    }

    fn day_rail(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let reminders: Vec<_> = self
            .occurrences()
            .iter()
            .filter(|event| event.rendered.local_date == self.focused)
            .cloned()
            .collect();
        let tasks = self.grid_reminders(self.prefs.reminders_in_day);
        let tasks = tasks
            .get(&self.focused)
            .map(Vec::as_slice)
            .unwrap_or_default();
        div()
            .w(px(palette.metrics.rail_w))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(style::color(palette.colors.border_soft))
            .bg(style::color(palette.colors.card))
            .p_4()
            .gap_4()
            .child(
                div()
                    .id("day-rail-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .when(self.prefs.reminders_in_day, |this| {
                                this.child(self.task_rail_section(tasks, cx))
                            })
                            .child(self.rail_section("Events", &reminders, cx)),
                    ),
            )
            .child(
                div()
                    .id("calendar-add-to-day")
                    .h(px(46.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_dashed()
                    .border_color(style::color(palette.colors.border_strong))
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .on_press(cx.listener(|this, _, window, cx| {
                        this.open_new_editor(this.focused, 9 * 60, window, cx)
                    }))
                    .child(style::text("+ Add to this day", TextRole::ButtonLabel, cx)),
            )
            .into_any_element()
    }

    fn rail_section(
        &self,
        title: &'static str,
        events: &[CalendarOccurrence],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(style::text(title, TextRole::WeekdayLabel, cx))
            .when(events.is_empty(), |this| {
                this.child(style::text("Nothing here", TextRole::EventNotes, cx))
            })
            .children(events.iter().map(|event| {
                div()
                    .flex()
                    .gap_2()
                    .child(style::text(
                        event.rendered.local_label.clone(),
                        TextRole::EventTime,
                        cx,
                    ))
                    .child(style::text(event.title.clone(), TextRole::EventNotes, cx))
            }))
            .into_any_element()
    }

    fn task_rail_section(
        &self,
        reminders: &[(&Reminder, snail_core::reminders::Due)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(style::text("Reminders", TextRole::WeekdayLabel, cx))
            .when(reminders.is_empty(), |this| {
                this.child(style::text("Nothing here", TextRole::EventNotes, cx))
            })
            .children(reminders.iter().map(|(reminder, due)| {
                let id = reminder.id;
                let done = reminder.is_done();
                div()
                    .id(("rail-task", id as u64))
                    .flex()
                    .gap_2()
                    .cursor_pointer()
                    .on_press(cx.listener(move |this, _, _, cx| this.toggle_reminder(id, cx)))
                    .child(if done { "✓" } else { "○" })
                    .when_some(due.minute, |this, minute| {
                        this.child(style::text(
                            format!("{:02}:{:02}", minute / 60, minute % 60),
                            TextRole::EventTime,
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .when(done, |this| this.opacity(0.55).line_through())
                            .child(style::text(
                                reminder.title.clone(),
                                TextRole::EventNotes,
                                cx,
                            )),
                    )
            }))
            .into_any_element()
    }

    fn agenda_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut entries: Vec<_> = self
            .occurrences()
            .iter()
            .cloned()
            .map(|event| {
                (
                    event.rendered.local_date,
                    event.rendered.local_start_minute,
                    AgendaRowItem::Event(event),
                )
            })
            .collect();
        if self.show_tasks {
            entries.extend(
                self.load
                    .as_ref()
                    .into_iter()
                    .flat_map(|load| load.reminders.iter())
                    .filter_map(|reminder| {
                        let due = reminder.due.as_ref()?;
                        let date =
                            CivilDate::new(due.date.year(), due.date.month(), due.date.day())?;
                        let minute = due.minute.unwrap_or(24 * 60 - 1);
                        Some((date, minute, AgendaRowItem::Task(reminder.clone())))
                    }),
            );
        }
        entries.sort_by_key(|(date, minute, item)| {
            let kind = matches!(item, AgendaRowItem::Task(_)) as u8;
            (*date, *minute, kind)
        });
        let mut previous = None;
        let rows: Vec<_> = entries
            .into_iter()
            .map(|(date, _, item)| {
                let first = previous != Some(date);
                previous = Some(date);
                (date, first, item)
            })
            .collect();
        if std::mem::take(&mut self.keys.scroll_to_agenda_selection)
            && let Some(index) = rows.iter().position(|(_, _, item)| {
                matches!(item, AgendaRowItem::Event(event) if self.is_selected(event))
            })
        {
            self.agenda_scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        let rows = Arc::new(rows);
        let row_count = rows.len();
        let list_rows = rows.clone();
        let selected = self.keys.selected;
        let workspace = cx.weak_entity();
        let load = self.load.clone();
        let list = uniform_list("calendar-agenda", row_count, move |range, _, cx| {
            let palette = style::palette(cx);
            range
                .map(|index| {
                    let (date, first, item) = &list_rows[index];
                    let meeting = match item {
                        AgendaRowItem::Event(event) => event.meeting.clone(),
                        AgendaRowItem::Task(_) => None,
                    };
                    let event_key = match item {
                        AgendaRowItem::Event(event) => {
                            Some((event.event_id, event.occurrence_start_utc))
                        }
                        AgendaRowItem::Task(_) => None,
                    };
                    let conflict = match item {
                        AgendaRowItem::Event(event)
                            if !event.rendered.all_day && !event.declined =>
                        {
                            load.as_ref().is_some_and(|load| {
                                load.occurrences.iter().any(|other| {
                                    conflicts_with(
                                        other,
                                        event.occurrence_start_utc,
                                        event.occurrence_end_utc,
                                        Some(event.event_id),
                                    )
                                })
                            })
                        }
                        _ => false,
                    };
                    let name = match item {
                        AgendaRowItem::Event(event) => read_out::event(event),
                        AgendaRowItem::Task(reminder) => read_out::reminder(
                            reminder,
                            reminder.due.as_ref().and_then(|due| due.minute),
                            None,
                        ),
                    };
                    let name = format!("{}: {name}", day_name(*date));
                    let (time, color, title, location, done) = match item {
                        AgendaRowItem::Event(event) => (
                            if event.rendered.all_day {
                                tr("All day").into()
                            } else {
                                event.rendered.local_label.clone()
                            },
                            event_accent(event, palette),
                            event.title.clone(),
                            event.location.clone().unwrap_or_default(),
                            false,
                        ),
                        AgendaRowItem::Task(reminder) => (
                            match reminder.due.as_ref().and_then(|due| due.minute) {
                                Some(minute) => format!("{:02}:{:02}", minute / 60, minute % 60),
                                None => tr("Reminder").into(),
                            },
                            style::color(palette.colors.personal),
                            reminder.title.clone(),
                            reminder.notes.clone().unwrap_or_default(),
                            reminder.is_done(),
                        ),
                    };
                    div()
                        .id(("agenda-row", index))
                        .named(name)
                        .h(px(AGENDA_ROW_HEIGHT))
                        .w_full()
                        .flex()
                        .items_center()
                        .when(index % 2 == 1, |this| {
                            this.bg(style::color(palette.colors.sunken))
                        })
                        .when(event_key.is_some() && event_key == selected, |this| {
                            this.bg(style::color(palette.colors.accent_tint))
                        })
                        .when_some(event_key, |this, (id, start)| {
                            let workspace = workspace.clone();
                            this.cursor_pointer().on_press(move |_, window, cx| {
                                workspace
                                    .update(cx, |this, cx| {
                                        this.open_existing_editor(id, start, window, cx)
                                    })
                                    .ok();
                            })
                        })
                        .border_b_1()
                        .border_color(style::color(palette.colors.border_hairline))
                        .child(
                            div()
                                .w(px(AGENDA_DATE_WIDTH))
                                .h_full()
                                .flex_none()
                                .px_4()
                                .flex()
                                .items_center()
                                .child(if *first {
                                    div()
                                        .flex()
                                        .items_start()
                                        .gap_2()
                                        .child(style::text(
                                            date.day.to_string(),
                                            TextRole::AgendaDate,
                                            cx,
                                        ))
                                        .child(
                                            div()
                                                .pt_1()
                                                .flex()
                                                .flex_col()
                                                .child(style::text(
                                                    words::date(&date.to_naive(), "%A"),
                                                    TextRole::EventTitle,
                                                    cx,
                                                ))
                                                .child(style::text(
                                                    words::date(&date.to_naive(), "%b"),
                                                    TextRole::WeekdayLabel,
                                                    cx,
                                                )),
                                        )
                                } else {
                                    div()
                                }),
                        )
                        .child(
                            div()
                                .w(px(108.0))
                                .child(style::text(time, TextRole::EventTime, cx)),
                        )
                        .child(div().size(px(8.0)).rounded(px(4.0)).bg(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .when(done, |this| this.opacity(0.55).line_through())
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(style::text(title, TextRole::EventTitle, cx).truncate())
                                .when(conflict, |this| {
                                    this.child(
                                        div()
                                            .size(px(6.0))
                                            .flex_none()
                                            .rounded(px(3.0))
                                            .bg(style::color(palette.colors.danger)),
                                    )
                                }),
                        )
                        .child(div().w(px(180.0)).child(style::text(
                            location,
                            TextRole::EventNotes,
                            cx,
                        )))
                        // C2.6: join from the list.
                        .child(div().w(px(150.0)).pr_3().flex().justify_end().when_some(
                            meeting,
                            |this, meeting| {
                                let url = meeting.url.clone();
                                this.child(
                                    div()
                                        .id(("agenda-join", index))
                                        .h(px(26.0))
                                        .px_3()
                                        .flex()
                                        .items_center()
                                        .rounded(px(palette.radii.button))
                                        .bg(style::color(palette.colors.accent_fill))
                                        .cursor_pointer()
                                        .on_press(move |_, _, cx| {
                                            cx.stop_propagation();
                                            cx.open_url(&url);
                                        })
                                        .child(style::text(
                                            tr!("Join {service}", service = meeting.service),
                                            TextRole::CalendarButtonLabelFilled,
                                            cx,
                                        )),
                                )
                            },
                        ))
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.agenda_scroll)
        .w_full()
        .h_full();

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(78.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_5()
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .child(style::text("Agenda", TextRole::CalendarTitle, cx))
                    .child(self.agenda_segment(cx))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(self.step_button("agenda-prev", "‹", -1, cx))
                            .child(self.today_button(cx))
                            .child(self.step_button("agenda-next", "›", 1, cx)),
                    ),
            )
            .child(div().flex_1().min_h_0().child(list))
            .into_any_element()
    }

    fn agenda_segment(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .flex()
            .p(px(2.0))
            .rounded(px(palette.radii.control))
            .bg(style::color(palette.colors.sunken))
            .child(self.segment_button("agenda-events", "Events", !self.show_tasks, false, cx))
            .child(self.segment_button(
                "agenda-events-tasks",
                "Events + reminders",
                self.show_tasks,
                true,
                cx,
            ))
            .into_any_element()
    }

    fn segment_button(
        &self,
        id: &'static str,
        label: &'static str,
        selected: bool,
        show_tasks: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id(id)
            .chosen(selected)
            .h(px(28.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .when(selected, |this| this.bg(style::color(palette.colors.card)))
            .on_press(cx.listener(move |this, _, _, cx| {
                this.show_tasks = show_tasks;
                cx.notify();
            }))
            .child(style::text(label, TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    fn editor_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prose = if self.view == CalendarView::Timeline {
            TextRole::TimelineBody
        } else {
            TextRole::EventNotes
        };
        let editor = self.editor.as_ref()?;
        let palette = style::palette(cx);
        let calendar = self.load.as_ref().and_then(|load| {
            load.calendars
                .iter()
                .find(|calendar| calendar.id == editor.calendar_id)
        });
        let calendar_name = calendar
            .map(|calendar| calendar.name.clone())
            .unwrap_or_else(|| tr("Calendar").into());
        let guest_mail = calendar.map_or(GuestMail::Nobody, |calendar| calendar.guest_mail.clone());
        let count = self
            .editor_preview_draft(cx)
            .ok()
            .and_then(|draft| occurrence_count(&draft).ok())
            .unwrap_or(0);
        let saving = editor.saving;
        let title = editor.title.clone();
        let date = editor.date.clone();
        let start = editor.start.clone();
        let end = editor.end.clone();
        let zone = editor.zone.clone();
        let zone_value = zone.read(cx).value().trim().to_string();
        // C2.5: the same times in the calendar's zone and the second zone, as you type.
        let other_zones: Vec<String> = [
            Some(self.local_timezone.clone()),
            self.prefs.second_timezone.clone(),
        ]
        .into_iter()
        .flatten()
        .filter(|other| other.parse::<Tz>().is_ok() && *other != zone_value)
        .fold(Vec::new(), |mut zones, other| {
            if !zones.contains(&other) {
                zones.push(other);
            }
            zones
        });
        let elsewhere = self
            .editor_preview_draft(cx)
            .map(|draft| times_elsewhere(draft.start_utc, draft.end_utc, &other_zones))
            .unwrap_or_default();
        let location = editor.location.clone();
        let notes = editor.notes.clone();
        let repeat_end = editor.repeat_end.clone();
        let attendee = editor.attendee.clone();
        let frequency = editor.frequency;
        let all_day = editor.all_day;
        let scope = editor.scope;
        let recurring =
            editor.event_id.is_some() && (editor.recurring || frequency != RepeatFrequency::Never);
        let labels =
            snail_ui::calendar::week_days_from(chrono::Weekday::Sun).map(words::weekday_letter);
        let repeat_days = editor.repeat_days;
        let reminders = editor.reminders.clone();
        let attendees = editor.attendees.clone();
        let held_attendees = editor.held_attendees.clone();
        let error = editor.error.clone();
        let event_color = editor.color;
        let read_only = self.calendar_read_only(editor.calendar_id);
        let meeting = editor
            .meeting
            .clone()
            .or_else(|| snail_core::meeting::find(editor.location.read(cx).value().as_ref()))
            .or_else(|| snail_core::meeting::find(editor.notes.read(cx).value().as_ref()));
        // C2.9: what else is on at the same time. Never blocks saving.
        let overlaps = self
            .editor_preview_draft(cx)
            .ok()
            .filter(|draft| !draft.all_day)
            .map(|draft| {
                let events = if let Some(range) = self.editor_conflict_range(&draft) {
                    editor
                        .conflict_probe
                        .as_ref()
                        .filter(|(probe, _)| *probe == range)
                        .map_or(&[][..], |(_, events)| events.as_slice())
                } else {
                    self.occurrences()
                };
                overlapping(events, draft.start_utc, draft.end_utc, editor.event_id)
            })
            .unwrap_or_default();

        let control = |child: AnyElement| {
            div()
                .h(px(34.0))
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .px_2()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.card))
                .child(child)
        };
        let label = |value: &'static str, cx: &mut Context<Self>| {
            div()
                .w(px(92.0))
                .flex_none()
                .child(style::text(value, TextRole::WeekdayLabel, cx))
        };
        let row = |label_el: AnyElement, content: AnyElement| {
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_4()
                .child(label_el)
                .child(content)
        };

        let calendar_row = row(
            label("Calendar", cx).into_any_element(),
            div()
                .id("event-calendar-picker")
                .h(px(34.0))
                .flex_1()
                .px_3()
                .flex()
                .items_center()
                .gap_2()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .cursor_pointer()
                .on_press(cx.listener(|this, _, _, cx| {
                    let Some(editor) = &mut this.editor else {
                        return;
                    };
                    let Some(load) = &this.load else { return };
                    let writable: Vec<_> = load
                        .calendars
                        .iter()
                        .filter(|item| item.visible && !item.read_only)
                        .collect();
                    if let Some(index) = writable
                        .iter()
                        .position(|item| item.id == editor.calendar_id)
                    {
                        editor.calendar_id = writable[(index + 1) % writable.len()].id;
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .size(px(11.0))
                        .rounded(px(3.0))
                        .bg(calendar_color(self.swatch_of(editor.calendar_id), palette)),
                )
                .child(style::text(calendar_name, TextRole::ButtonLabel, cx))
                .child(div().flex_1())
                .child(style::text("▾", TextRole::EventTime, cx))
                .into_any_element(),
        );

        let when_row = row(
            label("When", cx).into_any_element(),
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    control(reach::field(&date).named("Date").into_any_element())
                        .w(px(150.0))
                        .flex_none(),
                )
                .when(!all_day, |this| {
                    this.child(
                        control(reach::field(&start).named("Starts at").into_any_element())
                            .w(px(72.0))
                            .flex_none(),
                    )
                    .child(style::text("→", prose, cx))
                    .child(
                        control(reach::field(&end).named("Ends at").into_any_element())
                            .w(px(72.0))
                            .flex_none(),
                    )
                })
                .child(div().flex_1())
                .child(style::text("All day", prose, cx))
                .child(self.editor_toggle(
                    "event-all-day",
                    all_day,
                    {
                        let prefs = self.prefs.clone();
                        move |editor| {
                            editor.all_day = !editor.all_day;
                            // A new event swaps to the other default alert (C2.4) unless the
                            // user already changed them.
                            if editor.event_id.is_none()
                                && editor.reminders == prefs.default_alerts(!editor.all_day)
                            {
                                editor.reminders = prefs.default_alerts(editor.all_day);
                            }
                        }
                    },
                    cx,
                ))
                .into_any_element(),
        );

        let zone_row = (!all_day).then(|| {
            row(
                label("Time zone", cx).into_any_element(),
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                control(reach::field(&zone).named("Time zone").into_any_element())
                                    .w(px(220.0))
                                    .flex_none(),
                            )
                            .children(other_zones.iter().cloned().enumerate().map(
                                |(index, other)| {
                                    let zone = zone.clone();
                                    div()
                                        .id(("editor-zone", index))
                                        .h(px(30.0))
                                        .px_3()
                                        .flex()
                                        .items_center()
                                        .rounded(px(15.0))
                                        .border_1()
                                        .border_color(style::color(palette.colors.border_soft))
                                        .cursor_pointer()
                                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                        .on_press(cx.listener({
                                            let other = other.clone();
                                            move |_this, _, window, cx| {
                                                zone.update(cx, |input, cx| {
                                                    input.set_value(other.clone(), window, cx)
                                                });
                                                cx.notify();
                                            }
                                        }))
                                        .child(style::text(
                                            zone_city(&other),
                                            TextRole::EventTime,
                                            cx,
                                        ))
                                },
                            )),
                    )
                    .children(
                        elsewhere
                            .into_iter()
                            .map(|line| style::text(line, prose, cx)),
                    )
                    .into_any_element(),
            )
        });

        let overlap_row = (!overlaps.is_empty()).then(|| {
            let note = match overlaps.as_slice() {
                [one] => tr!("Overlaps {one}", one = one),
                [one, two] => tr!("Overlaps {one} and {two}", one = one, two = two),
                [one, rest @ ..] => tr!(
                    "Overlaps {one} and {count} more",
                    one = one,
                    count = rest.len()
                ),
                [] => String::new(),
            };
            row(
                label("", cx).into_any_element(),
                div()
                    .flex_1()
                    .text_color(style::color(palette.colors.home))
                    .child(style::text(note, prose, cx))
                    .into_any_element(),
            )
        });

        // C2.8: the event's own colour, or its calendar's.
        let google_colors = self.load.as_ref().is_some_and(|load| {
            load.calendars
                .iter()
                .any(|item| item.id == editor.calendar_id && item.google_colors)
        });
        let color_choices = if google_colors { 11..=21 } else { 0..=4 };
        let color_row = row(
            label("Colour", cx).into_any_element(),
            div()
                .flex_1()
                .flex()
                .items_center()
                .gap_2()
                .children(
                    std::iter::once(None)
                        .chain(color_choices.map(Some))
                        .map(|choice| {
                            let selected = event_color == choice;
                            let swatch =
                                choice.unwrap_or_else(|| self.swatch_of(editor.calendar_id));
                            div()
                                .id(("event-color", choice.map_or(9, usize::from)))
                                .named(color_name(choice))
                                .chosen(selected)
                                .h(px(26.0))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(px(13.0))
                                .border_1()
                                .border_color(style::color(if selected {
                                    palette.colors.accent
                                } else {
                                    palette.colors.border_soft
                                }))
                                .cursor_pointer()
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        editor.color = choice;
                                        editor.color_changed = true;
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    div()
                                        .size(px(12.0))
                                        .rounded(px(6.0))
                                        .bg(swatch_color(swatch, palette)),
                                )
                                .when(choice.is_none(), |this| {
                                    this.child(style::text("Calendar", TextRole::EventTime, cx))
                                })
                        }),
                )
                .into_any_element(),
        );

        let repeats =
            row(
                label("Repeats", cx).into_any_element(),
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id("event-frequency")
                            .h(px(34.0))
                            .w_full()
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(px(palette.radii.button))
                            .border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .cursor_pointer()
                            .on_press(cx.listener(|this, _, _, cx| {
                                if let Some(editor) = &mut this.editor {
                                    editor.frequency = editor.frequency.next();
                                    cx.notify();
                                }
                            }))
                            .child(style::text(frequency.label(), TextRole::ButtonLabel, cx))
                            .child(div().flex_1())
                            .child(style::text("▾", TextRole::EventTime, cx)),
                    )
                    .when(frequency == RepeatFrequency::Weekly, |this| {
                        this.child(div().flex().gap_1().children(
                            labels.into_iter().enumerate().map(|(index, value)| {
                                let selected = repeat_days[index];
                                div()
                                    .id(("repeat-day", index))
                                    .w(px(34.0))
                                    .h(px(30.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(palette.radii.button))
                                    .border_1()
                                    .border_color(style::color(if selected {
                                        palette.colors.accent_fill
                                    } else {
                                        palette.colors.border_soft
                                    }))
                                    .when(selected, |this| {
                                        this.bg(style::color(palette.colors.accent_fill))
                                    })
                                    .cursor_pointer()
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        if let Some(editor) = &mut this.editor {
                                            editor.repeat_days[index] = !editor.repeat_days[index];
                                            cx.notify();
                                        }
                                    }))
                                    .child(style::text(
                                        value,
                                        if selected {
                                            TextRole::CalendarButtonLabelFilled
                                        } else {
                                            TextRole::EventTime
                                        },
                                        cx,
                                    ))
                            }),
                        ))
                    })
                    .when(frequency != RepeatFrequency::Never, |this| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(style::text("Ends", prose, cx))
                                .child(
                                    control(
                                        reach::field(&repeat_end)
                                            .named("Repeats until")
                                            .into_any_element(),
                                    )
                                    .w(px(130.0))
                                    .flex_none(),
                                )
                                .child(style::text(
                                    trn!(count, "{count} occurrence", "{count} occurrences"),
                                    TextRole::EventTime,
                                    cx,
                                )),
                        )
                    })
                    .into_any_element(),
            );

        let reminder_row = row(
            label("Remind me", cx).into_any_element(),
            div()
                .flex_1()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .children(
                    reminders
                        .iter()
                        .cloned()
                        .enumerate()
                        .map(|(index, reminder)| {
                            div()
                                .id(("remove-reminder", index))
                                .named(tr!(
                                    "Remove alert: {when}",
                                    when = reminder_label(&reminder)
                                ))
                                .h(px(30.0))
                                .px_3()
                                .flex()
                                .items_center()
                                .gap_2()
                                .rounded(px(15.0))
                                .bg(style::color(palette.colors.accent_tint))
                                .cursor_pointer()
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    if let Some(editor) = &mut this.editor
                                        && index < editor.reminders.len()
                                    {
                                        editor.reminders.remove(index);
                                        cx.notify();
                                    }
                                }))
                                .child(style::text(
                                    reminder_label(&reminder),
                                    TextRole::EventTime,
                                    cx,
                                ))
                                .child("×")
                        }),
                )
                .child(
                    div()
                        .id("add-reminder")
                        .named("Add an alert")
                        .size(px(30.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(15.0))
                        .border_1()
                        .border_dashed()
                        .border_color(style::color(palette.colors.border_strong))
                        .cursor_pointer()
                        .on_press(cx.listener(|this, _, _, cx| {
                            if let Some(editor) = &mut this.editor {
                                let presets = [
                                    ReminderKind::MinutesBefore(10),
                                    ReminderKind::MinutesBefore(30),
                                    ReminderKind::SameDayMinute(8 * 60),
                                ];
                                if let Some(next) = presets
                                    .into_iter()
                                    .find(|item| !editor.reminders.contains(item))
                                {
                                    editor.reminders.push(next);
                                }
                                cx.notify();
                            }
                        }))
                        .child("+"),
                )
                .into_any_element(),
        );

        let attendee_row = row(
            label("Attendees", cx).into_any_element(),
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_2()
                .when(!attendees.is_empty(), |this| {
                    this.children(attendees.iter().enumerate().map(|(index, item)| {
                        let mut attendee_row = div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(style::text(
                                item.display_name
                                    .clone()
                                    .unwrap_or_else(|| item.email.clone()),
                                prose,
                                cx,
                            ))
                            .child(style::text(
                                answer_label(&item.status),
                                TextRole::EventTime,
                                cx,
                            ))
                            .child(div().flex_1());
                        if item.is_self && guest_mail != GuestMail::Nobody {
                            for (choice, (status, text)) in [
                                ("accepted", "Accept"),
                                ("tentative", "Maybe"),
                                ("declined", "Decline"),
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                attendee_row = attendee_row.child(
                                    div()
                                        .id(("rsvp", index * 10 + choice))
                                        .h(px(26.0))
                                        .px_2()
                                        .flex()
                                        .items_center()
                                        .rounded(px(palette.radii.button))
                                        .border_1()
                                        .border_color(style::color(palette.colors.border_soft))
                                        .cursor_pointer()
                                        .on_press(cx.listener(move |this, _, _, cx| {
                                            if let Some(editor) = &mut this.editor
                                                && let Some(attendee) =
                                                    editor.attendees.get_mut(index)
                                            {
                                                attendee.status = status.into();
                                                cx.notify();
                                            }
                                        }))
                                        .child(style::text(text, TextRole::ButtonLabel, cx)),
                                );
                            }
                        }
                        attendee_row.child(
                            div()
                                .id(("remove-attendee", index))
                                .named("Remove guest")
                                .cursor_pointer()
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    if let Some(editor) = &mut this.editor
                                        && index < editor.attendees.len()
                                    {
                                        editor.attendees.remove(index);
                                        cx.notify();
                                    }
                                }))
                                .child("×"),
                        )
                    }))
                })
                .when(!held_attendees.is_empty(), |this| {
                    this.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(style::text(
                                tr!(
                                    "{people} from the original not invited yet",
                                    people = people_count(held_attendees.len())
                                ),
                                TextRole::EventTime,
                                cx,
                            ))
                            .child(
                                div()
                                    .id("invite-held")
                                    .h(px(26.0))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .border_1()
                                    .border_color(style::color(palette.colors.border_soft))
                                    .cursor_pointer()
                                    .on_press(cx.listener(|this, _, _, cx| {
                                        if let Some(editor) = &mut this.editor {
                                            let held = std::mem::take(&mut editor.held_attendees);
                                            editor.attendees.extend(held);
                                            cx.notify();
                                        }
                                    }))
                                    .child(style::text(
                                        "Invite them too",
                                        TextRole::ButtonLabel,
                                        cx,
                                    )),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(control(
                            reach::field(&attendee).named("Invite").into_any_element(),
                        ))
                        .child(
                            div()
                                .id("add-attendee")
                                .h(px(34.0))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded(px(palette.radii.button))
                                .border_1()
                                .border_color(style::color(palette.colors.border_soft))
                                .cursor_pointer()
                                .on_press(
                                    cx.listener(|this, _, window, cx| {
                                        this.add_attendee(window, cx)
                                    }),
                                )
                                .child(style::text("Add", TextRole::ButtonLabel, cx)),
                        ),
                )
                .when(attendees.iter().any(|guest| !guest.is_self), |this| {
                    let note = match &guest_mail {
                        GuestMail::Server => return this,
                        GuestMail::From(address) => tr!(
                            "Guests hear about this event by mail from {address}.",
                            address = address
                        ),
                        GuestMail::Nobody => {
                            tr("Guests hear nothing until you add a mail account.").into()
                        }
                    };
                    this.child(style::text(note, TextRole::EventTime, cx))
                })
                .into_any_element(),
        );

        let location_row = row(
            label("Where", cx).into_any_element(),
            control(reach::field(&location).into_any_element()).into_any_element(),
        );
        let notes_row = row(
            label("Notes", cx).into_any_element(),
            div()
                .h(px(72.0))
                .flex_1()
                .min_w_0()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.card))
                .child(
                    reach::text_area(&notes)
                        .size_full()
                        .font_family(style::family_name(snail_ui::text::spec(prose).family, cx))
                        .text_size(px(15.0))
                        .font_weight(FontWeight::NORMAL)
                        .line_height(px(25.5)),
                )
                .into_any_element(),
        );

        let scope_row = recurring.then(|| {
            row(
                label("Apply to", cx).into_any_element(),
                div()
                    .flex_1()
                    .flex()
                    .gap_1()
                    .children(
                        [
                            (EventEditScope::This, "This"),
                            (EventEditScope::ThisAndFuture, "This + future"),
                            (EventEditScope::All, "All"),
                        ]
                        .into_iter()
                        .map(|(value, text)| {
                            let selected = scope == value;
                            div()
                                .id(("event-scope", value as usize))
                                .chosen(selected)
                                .h(px(30.0))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded(px(palette.radii.button))
                                .cursor_pointer()
                                .when(selected, |this| {
                                    this.bg(style::color(palette.colors.accent_tint))
                                })
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        editor.scope = value;
                                        cx.notify();
                                    }
                                }))
                                .child(style::text(text, TextRole::ButtonLabel, cx))
                        }),
                    )
                    .into_any_element(),
            )
        });

        Some(
            reach::dialog(
                "event-dialog",
                if editor.event_id.is_some() {
                    "Edit event"
                } else {
                    "New event"
                },
            )
            .bg(hsla(0.0, 0.0, 0.0, 0.34))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(44.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("event-editor-sheet")
                    .w(px(576.0))
                    .max_h(relative(0.94))
                    .overflow_y_scroll()
                    .rounded(px(palette.radii.modal))
                    .shadow_2xl()
                    .bg(style::color(palette.colors.card))
                    .child(
                        div()
                            .px(px(26.0))
                            .pt(px(22.0))
                            .pb(px(18.0))
                            .border_b_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .child(style::text(
                                if editor.event_id.is_some() {
                                    "Edit event"
                                } else {
                                    "New event"
                                },
                                TextRole::WeekdayLabel,
                                cx,
                            ))
                            .child(
                                div()
                                    .mt_3()
                                    .pb_2()
                                    .border_b_2()
                                    .border_color(style::color(palette.colors.accent))
                                    .child(
                                        reach::field(&title)
                                            .font_family(style::family_name(Family::Ui, cx))
                                            .text_size(px(26.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .line_height(px(31.0)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .px(px(26.0))
                            .py_4()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(calendar_row)
                            .child(color_row)
                            .child(when_row)
                            .when_some(overlap_row, |this, row| this.child(row))
                            .when_some(zone_row, |this, row| this.child(row))
                            .child(repeats)
                            .child(reminder_row)
                            .child(attendee_row)
                            .child(location_row)
                            .child(notes_row)
                            .when_some(scope_row, |this, row| this.child(row))
                            .when_some(error, |this, error| {
                                this.child(
                                    div()
                                        .text_color(style::color(palette.colors.danger))
                                        .child(style::text(error, prose, cx)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .px(px(26.0))
                            .py_4()
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_t_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .bg(style::color(palette.colors.chrome))
                            .when(editor.event_id.is_some() && !read_only, |this| {
                                this.child(
                                    div()
                                        .id("event-delete")
                                        .cursor_pointer()
                                        .text_color(style::color(palette.colors.danger))
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.delete_editor(window, cx)
                                        }))
                                        .child(style::text("Delete", TextRole::ButtonLabel, cx)),
                                )
                            })
                            .when(editor.event_id.is_some(), |this| {
                                this.child(
                                    div()
                                        .id("event-follow-up")
                                        .ml_3()
                                        .cursor_pointer()
                                        .on_press(
                                            cx.listener(|this, _, _, cx| this.follow_up_event(cx)),
                                        )
                                        .child(style::text(
                                            "Add a follow-up",
                                            TextRole::ButtonLabel,
                                            cx,
                                        )),
                                )
                            })
                            .when_some(meeting, |this, meeting| {
                                let url = meeting.url.clone();
                                this.child(
                                    div()
                                        .id("event-join")
                                        .ml_3()
                                        .h(px(30.0))
                                        .px_3()
                                        .flex()
                                        .items_center()
                                        .rounded(px(palette.radii.button))
                                        .bg(style::color(palette.colors.accent_fill))
                                        .cursor_pointer()
                                        .on_press(move |_, _, cx| cx.open_url(&url))
                                        .child(style::text(
                                            tr!("Join {service}", service = meeting.service),
                                            TextRole::CalendarButtonLabelFilled,
                                            cx,
                                        )),
                                )
                            })
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("event-cancel")
                                    .h(px(34.0))
                                    .px_4()
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .border_1()
                                    .border_color(style::color(palette.colors.border_soft))
                                    .cursor_pointer()
                                    .on_press(cx.listener(|this, _, window, cx| {
                                        this.editor = None;
                                        window.focus(&this.focus, cx);
                                        cx.notify();
                                    }))
                                    .child(style::text(
                                        if read_only { "Close" } else { "Cancel" },
                                        TextRole::ButtonLabel,
                                        cx,
                                    )),
                            )
                            .when(!read_only, |this| {
                                this.child(
                                    div()
                                        .id("event-save")
                                        .h(px(34.0))
                                        .px_4()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .rounded(px(palette.radii.button))
                                        .bg(style::color(palette.colors.accent_fill))
                                        .cursor_pointer()
                                        .when(!saving, |this| {
                                            this.on_press(cx.listener(|this, _, window, cx| {
                                                this.save_editor(window, cx)
                                            }))
                                        })
                                        .child(style::text(
                                            if saving { "Saving…" } else { "Save event" },
                                            TextRole::CalendarButtonLabelFilled,
                                            cx,
                                        ))
                                        .child(style::text(
                                            display_binding(
                                                command(CommandId::SaveEvent).default_binding,
                                                if cfg!(target_os = "macos") {
                                                    ShortcutPlatform::Mac
                                                } else {
                                                    ShortcutPlatform::Other
                                                },
                                            ),
                                            TextRole::CalendarButtonLabelFilled,
                                            cx,
                                        )),
                                )
                            }),
                    ),
            )
            .into_any_element(),
        )
    }

    fn editor_toggle(
        &self,
        id: &'static str,
        on: bool,
        change: impl Fn(&mut EventEditor) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id(id)
            .named("All day")
            .aria_toggled(on.into())
            .w(px(32.0))
            .h(px(19.0))
            .p(px(2.0))
            .flex()
            .justify_end()
            .when(!on, |this| this.justify_start())
            .rounded(px(10.0))
            .bg(style::color(if on {
                palette.colors.accent
            } else {
                palette.colors.border_soft
            }))
            .cursor_pointer()
            .on_press_as(
                Role::Switch,
                cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &mut this.editor {
                        change(editor);
                        this.refresh_editor_conflicts(cx);
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .size(px(15.0))
                    .rounded(px(8.0))
                    .bg(style::color(palette.colors.card)),
            )
            .into_any_element()
    }

    /// A small marker on an event that overlaps another accepted event (C2.9).
    fn has_conflict(&self, event: &CalendarOccurrence) -> bool {
        !event.rendered.all_day
            && !event.declined
            && self.occurrences().iter().any(|other| {
                conflicts_with(
                    other,
                    event.occurrence_start_utc,
                    event.occurrence_end_utc,
                    Some(event.event_id),
                )
            })
    }

    fn conflict_dot(&self, cx: &App) -> impl IntoElement {
        div()
            .size(px(6.0))
            .flex_none()
            .rounded(px(3.0))
            .bg(style::color(style::palette(cx).colors.danger))
    }

    fn is_selected(&self, event: &CalendarOccurrence) -> bool {
        self.keys.selected == Some((event.event_id, event.occurrence_start_utc))
    }

    fn occurrences(&self) -> &[CalendarOccurrence] {
        self.load
            .as_ref()
            .map(|load| load.occurrences.as_slice())
            .unwrap_or(&[])
    }
}

impl Render for CalendarWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.schedule_minute_tick(window, cx);
        self.short_title = style::units(window.viewport_size().width) < SHORT_TITLE_BELOW;
        let palette = style::palette(cx);
        let main = match self.view {
            _ if self.reminders_open() => self.reminders_main(cx),
            CalendarView::Month => self.month_view(cx),
            CalendarView::Week => self.time_grid_view(7, GridPitch::Week, cx),
            CalendarView::ThreeDay => self.time_grid_view(3, GridPitch::ThreeDay, cx),
            CalendarView::Day => self.time_grid_view(1, GridPitch::Day, cx),
            CalendarView::Agenda => self.agenda_view(cx),
            CalendarView::Timeline => self.timeline_view(cx),
        };
        let editor = self.editor_sheet(cx);
        let sheet = self.manage_sheet(cx);
        let reminder_sheet = self.reminder_sheet(cx);
        let timeline_sheet = self.timeline_sheet(cx);
        let toast = self.reminder_toast(cx);
        let event_toast = self.event_toast(cx);
        let prompt = self.key_prompt(cx);
        let cheat_sheet = self.cheat_sheet(cx);
        div()
            .relative()
            .size_full()
            .flex()
            .bg(style::ground(palette, palette.colors.canvas))
            .key_context(if self.has_editor() {
                "Calendar Editor"
            } else {
                "Calendar"
            })
            .id("calendar")
            .role(Role::Group)
            .aria_label(tr("Calendar"))
            .track_focus(&self.focus)
            .child(self.sidebar(cx))
            .child(
                style::content_panel(palette)
                    .when(palette.panels, |panel| panel.flex().flex_col())
                    .child(main),
            )
            .when_some(editor, |this, editor| this.child(editor))
            .when_some(sheet, |this, sheet| this.child(sheet))
            .when_some(reminder_sheet, |this, sheet| this.child(sheet))
            .when_some(timeline_sheet, |this, sheet| this.child(sheet))
            .when_some(toast, |this, toast| this.child(toast))
            .when_some(event_toast, |this, toast| this.child(toast))
            .when_some(prompt, |this, prompt| this.child(prompt))
            .when_some(cheat_sheet, |this, sheet| this.child(sheet))
    }
}

fn local_now(timezone: &str) -> (CivilDate, u32) {
    let zone: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    let now = Utc::now().with_timezone(&zone);
    (
        CivilDate::new(now.year(), now.month(), now.day()).unwrap(),
        now.hour() * 60 + now.minute(),
    )
}

fn end_minute(event: &CalendarOccurrence) -> u16 {
    if event.rendered.local_end_date == event.rendered.local_date {
        event
            .rendered
            .local_end_minute
            .max(event.rendered.local_start_minute + 1)
    } else {
        24 * 60
    }
}

fn build_rrule(
    editor: &EventEditor,
    start_date: NaiveDate,
    cx: &App,
) -> Result<Option<String>, String> {
    if let Some(kept) = &editor.kept_rule
        && kept.frequency == editor.frequency
        && kept.days == editor.repeat_days
        && kept.end == editor.repeat_end.read(cx).value()
    {
        return Ok(kept.rule.clone());
    }
    if editor.frequency == RepeatFrequency::Never {
        return Ok(None);
    }
    let frequency = match editor.frequency {
        RepeatFrequency::Never => unreachable!(),
        RepeatFrequency::Daily => "DAILY",
        RepeatFrequency::Weekly => "WEEKLY",
        RepeatFrequency::Monthly => "MONTHLY",
        RepeatFrequency::Yearly => "YEARLY",
    };
    let mut parts = vec![format!("FREQ={frequency}")];
    if editor.frequency == RepeatFrequency::Weekly {
        let names = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];
        let selected: Vec<_> = names
            .into_iter()
            .zip(editor.repeat_days)
            .filter_map(|(name, selected)| selected.then_some(name))
            .collect();
        if selected.is_empty() {
            return Err(tr("Choose at least one repeat day.").into());
        }
        parts.push(format!("BYDAY={}", selected.join(",")));
    }
    let end = NaiveDate::parse_from_str(editor.repeat_end.read(cx).value().trim(), "%Y-%m-%d")
        .map_err(|_| tr("Use YYYY-MM-DD for the repeat end date.").to_string())?;
    if end < start_date {
        return Err(tr("The repeat end must be on or after the event date.").into());
    }
    parts.push(format!("UNTIL={}T235959Z", end.format("%Y%m%d")));
    Ok(Some(parts.join(";")))
}

fn parse_repeat(rule: Option<&str>, start_day: chrono::Weekday) -> (RepeatFrequency, [bool; 7]) {
    let mut days = [false; 7];
    days[start_day.num_days_from_sunday() as usize] = true;
    let Some(rule) = rule else {
        return (RepeatFrequency::Never, days);
    };
    let mut frequency = RepeatFrequency::Never;
    for part in rule.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.eq_ignore_ascii_case("FREQ") {
            frequency = match value.to_ascii_uppercase().as_str() {
                "DAILY" => RepeatFrequency::Daily,
                "WEEKLY" => RepeatFrequency::Weekly,
                "MONTHLY" => RepeatFrequency::Monthly,
                "YEARLY" => RepeatFrequency::Yearly,
                _ => RepeatFrequency::Never,
            };
        } else if key.eq_ignore_ascii_case("BYDAY") {
            days = [false; 7];
            for value in value.split(',') {
                if let Some(index) = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"]
                    .iter()
                    .position(|item| value.ends_with(item))
                {
                    days[index] = true;
                }
            }
        }
    }
    (frequency, days)
}

/// A guest's answer in words.
fn answer_label(status: &str) -> &'static str {
    match status {
        "accepted" => "Accepted",
        "tentative" => "Maybe",
        "declined" => "Declined",
        _ => "No answer yet",
    }
}

fn rrule_until(rule: Option<&str>) -> Option<String> {
    let value = rule?
        .split(';')
        .find_map(|part| {
            part.split_once('=')
                .filter(|(key, _)| key.eq_ignore_ascii_case("UNTIL"))
        })?
        .1;
    let value = value.trim_end_matches('Z');
    let prefix = value.get(..8)?;
    NaiveDate::parse_from_str(prefix, "%Y%m%d")
        .ok()
        .map(|date| date.format("%Y-%m-%d").to_string())
}

fn occurrence_count(draft: &EventDraft) -> anyhow::Result<usize> {
    let end = draft
        .rrule
        .as_deref()
        .and_then(|rule| rrule_until(Some(rule)))
        .and_then(|date| NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok())
        .and_then(|date| date.succ_opt())
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|date| date.and_utc().timestamp())
        .unwrap_or_else(|| draft.start_utc.saturating_add(366 * 24 * 60 * 60));
    let event = CalendarEvent {
        remote_id: "editor-preview".into(),
        start_utc: Some(draft.start_utc),
        end_utc: Some(draft.end_utc),
        all_day: draft.all_day,
        tz: Some(draft.timezone.clone()),
        rrule: draft.rrule.clone(),
        ..Default::default()
    };
    Ok(expand_event_between(&event, draft.start_utc, end)?.len())
}

fn reminder_label(reminder: &ReminderKind) -> String {
    match reminder {
        ReminderKind::MinutesBefore(minutes) => tr!("{minutes} min before", minutes = minutes),
        ReminderKind::SameDayMinute(minute) => {
            tr!(
                "at {time} same day",
                time = format_args!(
                    "{:02}:{:02}",
                    format_args!("{:02}", minute / 60),
                    format_args!("{:02}", minute % 60)
                )
            )
        }
        ReminderKind::Absolute(timestamp) => DateTime::<Utc>::from_timestamp(*timestamp, 0)
            .map(|date| tr!("at {time}", time = date.format("%Y-%m-%d %H:%MZ")))
            .unwrap_or_else(|| tr("at a fixed time").into()),
    }
}

fn date_key(date: CivilDate) -> u64 {
    ((date.year as i64 + 10_000) as u64) * 10_000 + date.month as u64 * 100 + date.day as u64
}

/// One of the theme's five calendar colours (C1.3).
fn calendar_color(swatch: u8, palette: &snail_ui::theme::Theme) -> Hsla {
    style::color(match swatch % 5 {
        0 => palette.colors.classes,
        1 => palette.colors.personal,
        2 => palette.colors.work,
        3 => palette.colors.birthdays,
        _ => palette.colors.home,
    })
}

fn calendar_tint(swatch: u8, palette: &snail_ui::theme::Theme) -> Hsla {
    style::color(match swatch % 5 {
        0 => palette.colors.classes_tint,
        1 => palette.colors.personal_tint,
        2 => palette.colors.work_tint,
        3 => palette.colors.birthdays_tint,
        _ => palette.colors.home_tint,
    })
}

/// Google Calendar's eleven event colours (the event palette, not calendar IDs).
fn provider_color(choice: u8) -> Option<Hsla> {
    const COLORS: [u32; 11] = [
        0x7986cb, 0x33b679, 0x8e24aa, 0xe67c73, 0xf6bf26, 0xf4511e, 0x039be5, 0x616161, 0x3f51b5,
        0x0b8043, 0xd50000,
    ];
    let index = choice.checked_sub(crate::calendar_model::GOOGLE_COLOR_BASE + 1)?;
    COLORS
        .get(usize::from(index))
        .map(|&rgb_value| rgb(rgb_value).into())
}

/// What a screen reader calls a colour choice. The theme's own five have no fixed colours.
fn color_name(choice: Option<u8>) -> SharedString {
    const GOOGLE: [&str; 11] = [
        "Lavender",
        "Sage",
        "Grape",
        "Flamingo",
        "Banana",
        "Tangerine",
        "Peacock",
        "Graphite",
        "Blueberry",
        "Basil",
        "Tomato",
    ];
    match choice {
        None => tr("The calendar’s colour").into(),
        Some(choice) => match usize::from(choice)
            .checked_sub(usize::from(crate::calendar_model::GOOGLE_COLOR_BASE) + 1)
            .and_then(|at| GOOGLE.get(at))
        {
            Some(name) => (*name).into(),
            None => tr!("Colour {number}", number = choice + 1).into(),
        },
    }
}

/// A day in full, for a control that shows only its number.
fn day_name(date: CivilDate) -> SharedString {
    words::date(&date.to_naive(), "%A %-d %B").into()
}

fn swatch_color(choice: u8, palette: &snail_ui::theme::Theme) -> Hsla {
    provider_color(choice).unwrap_or_else(|| calendar_color(choice, palette))
}

fn event_accent(event: &CalendarOccurrence, palette: &snail_ui::theme::Theme) -> Hsla {
    swatch_color(event.event_color.unwrap_or(event.swatch), palette)
}

fn event_tint(event: &CalendarOccurrence, palette: &snail_ui::theme::Theme) -> Hsla {
    let swatch = event.event_color.unwrap_or(event.swatch);
    provider_color(swatch)
        .map(|mut color| {
            color.a = 0.16;
            color
        })
        .unwrap_or_else(|| calendar_tint(swatch, palette))
}

/// The zone the calendar shows: the pinned one from settings, else the system's (C2.4).
fn zone_setting(prefs: &crate::settings::CalendarSettings) -> String {
    prefs
        .timezone
        .clone()
        .filter(|zone| zone.parse::<Tz>().is_ok())
        .unwrap_or_else(CalendarModel::local_timezone)
}

/// The second time zone beside the hour gutter (C2.5): its abbreviation on `date`, and for each
/// hour of `date` in `primary`, the wall time in `second` then. `None` when `second` is unset,
/// unknown, or the same zone.
fn second_zone_hours(
    primary: &str,
    second: Option<&str>,
    date: CivilDate,
) -> Option<(String, String, Vec<String>)> {
    let primary: Tz = primary.parse().ok()?;
    let second: Tz = second?.parse().ok()?;
    if primary == second {
        return None;
    }
    let day = date.to_naive();
    let instant = |hour: u32| {
        let wall = day.and_hms_opt(hour, 0, 0)?;
        primary
            .from_local_datetime(&wall)
            .earliest()
            // A spring-forward gap: the hour after it exists.
            .or_else(|| {
                primary
                    .from_local_datetime(&(wall + chrono::Duration::hours(1)))
                    .earliest()
            })
    };
    let noon = instant(12)?;
    let hours = (0..24)
        .map(|hour| {
            instant(hour)
                .map(|at| at.with_timezone(&second).format("%H:%M").to_string())
                .unwrap_or_default()
        })
        .collect();
    Some((
        noon.format("%Z").to_string(),
        noon.with_timezone(&second).format("%Z").to_string(),
        hours,
    ))
}

fn conflicts_with(other: &CalendarOccurrence, start: i64, end: i64, event_id: Option<i64>) -> bool {
    !other.rendered.all_day
        && other.accepted
        && Some(other.event_id) != event_id
        && other.occurrence_start_utc < end
        && other.occurrence_end_utc > start
}

/// Titles of accepted timed events that overlap, excluding the event being edited.
fn overlapping(
    occurrences: &[CalendarOccurrence],
    start: i64,
    end: i64,
    event_id: Option<i64>,
) -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    for other in occurrences {
        if conflicts_with(other, start, end, event_id) && !titles.contains(&other.title) {
            titles.push(other.title.clone());
        }
    }
    titles
}

fn people_count(count: usize) -> String {
    trn!(count, "{count} person", "{count} people")
}

/// The last part of a zone name, readable: `America/New_York` → `New York`.
fn zone_city(zone: &str) -> String {
    zone.rsplit('/').next().unwrap_or(zone).replace('_', " ")
}

/// An event's times in other zones, one line each (C2.5): "04:00 → 05:00 EST · New York", with
/// the weekday when the day differs from the event's own.
fn times_elsewhere(start_utc: i64, end_utc: i64, zones: &[String]) -> Vec<String> {
    let (Some(start), Some(end)) = (
        Utc.timestamp_opt(start_utc, 0).single(),
        Utc.timestamp_opt(end_utc, 0).single(),
    ) else {
        return Vec::new();
    };
    zones
        .iter()
        .filter_map(|zone| zone.parse::<Tz>().ok().map(|tz| (zone, tz)))
        .map(|(zone, tz)| {
            let (start, end) = (start.with_timezone(&tz), end.with_timezone(&tz));
            let end_format = if end.date_naive() == start.date_naive() {
                "%H:%M"
            } else {
                "%a %H:%M"
            };
            format!(
                "{} → {} {} · {}",
                words::date(&start, "%a %-d %b %H:%M"),
                words::date(&end, end_format),
                start.format("%Z"),
                zone_city(zone),
            )
        })
        .collect()
}

/// The hour gutter is wider with a second time zone in it (C2.5).
const GUTTER: f32 = 58.0;
const SECOND_GUTTER: f32 = 50.0;

fn weekday_name(day: chrono::Weekday) -> &'static str {
    match day {
        chrono::Weekday::Mon => "Monday",
        chrono::Weekday::Tue => "Tuesday",
        chrono::Weekday::Wed => "Wednesday",
        chrono::Weekday::Thu => "Thursday",
        chrono::Weekday::Fri => "Friday",
        chrono::Weekday::Sat => "Saturday",
        chrono::Weekday::Sun => "Sunday",
    }
}

#[cfg(test)]
mod tests {
    use super::{CivilDate, second_zone_hours, times_elsewhere, zone_city};

    #[test]
    fn the_editor_shows_times_in_other_zones() {
        // 2026-12-04 14:00 → 15:00 UTC.
        let start = 1_796_392_800;
        let lines = times_elsewhere(
            start,
            start + 3600,
            &["America/New_York".into(), "Asia/Tokyo".into()],
        );
        assert_eq!(
            lines,
            [
                "Fri 4 Dec 09:00 → 10:00 EST · New York",
                "Fri 4 Dec 23:00 → Sat 00:00 JST · Tokyo",
            ]
        );
        assert_eq!(zone_city("America/Argentina/Buenos_Aires"), "Buenos Aires");
    }

    #[test]
    fn a_second_zone_labels_each_hour() {
        let date = CivilDate {
            year: 2026,
            month: 12,
            day: 4,
        };
        let (primary, second, hours) =
            second_zone_hours("Europe/London", Some("America/New_York"), date).unwrap();
        assert_eq!((primary.as_str(), second.as_str()), ("GMT", "EST"));
        assert_eq!(hours[9], "04:00");
        assert_eq!(hours[0], "19:00");
        let (_, _, india) = second_zone_hours("Europe/London", Some("Asia/Kolkata"), date).unwrap();
        assert_eq!(india[9], "14:30");
        assert!(second_zone_hours("Europe/London", Some("Europe/London"), date).is_none());
        assert!(second_zone_hours("Europe/London", Some("Mars/Base"), date).is_none());
        assert!(second_zone_hours("Europe/London", None, date).is_none());
    }

    #[test]
    fn the_spring_gap_still_gets_a_label() {
        let date = CivilDate {
            year: 2026,
            month: 3,
            day: 29,
        };
        let (_, _, hours) = second_zone_hours("Europe/London", Some("UTC"), date).unwrap();
        assert_eq!(hours[0], "00:00");
        assert_eq!(hours[1], "01:00");
        assert_eq!(hours[2], "01:00");
        assert_eq!(hours[13], "12:00");
    }
}
