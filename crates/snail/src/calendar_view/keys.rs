//! The Calendar's keyboard (backlog-calendar C2.1): single-letter keys scoped to the Calendar
//! workspace, a selected event for `Enter`, `Delete` and `Ctrl/Cmd+D`, go to date (`G`), event
//! search (`/`, C2.2), duplicate, copy and paste (C2.7), delete with undo, and a `?` cheat sheet.
//!
//! Deleting waits: the event leaves the calendar at once, and only after the undo toast has gone
//! is it deleted for real (and on the server). Undo just puts it back, so nothing is sent twice.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::{Press as _, spoken};
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use chrono_tz::Tz;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::calendar::EventEditScope;
use snail_ui::calendar::{CalendarView, CivilDate, range_plan};
use snail_ui::commands::{CommandContext, CommandId, ShortcutPlatform, bindings_label, commands};
use snail_ui::text::TextRole;

use super::{CalendarRequest, CalendarWorkspace, calendar_color};
use crate::calendar_model::{
    CalendarLoad, CalendarOccurrence, EventDetails, EventDraft, EventSearchHit,
};
use crate::quick_add::{EventQuickAdd, QuickAddContext};
use crate::style;

const UNDO_FOR: Duration = Duration::from_secs(6);

#[derive(Default)]
pub(super) struct KeysState {
    /// The event `Enter`, `Delete` and `Ctrl/Cmd+D` act on: its id and occurrence start.
    pub(super) selected: Option<(i64, i64)>,
    prompt: Option<Prompt>,
    cheat_sheet: bool,
    pending_delete: Option<PendingDelete>,
    /// An event copied with `Ctrl/Cmd+C`, pasted on the day on show.
    clipboard: Option<(EventDraft, Option<u8>)>,
    generation: u64,
    /// After search opens an event in a time grid, scroll to it rather than to now.
    pub(super) scroll_to_minute: Option<u32>,
    pub(super) scroll_to_agenda_selection: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptKind {
    GoTo,
    Search,
}

struct Prompt {
    kind: PromptKind,
    input: Entity<InputState>,
    /// Search: the events found, nearest first.
    results: Vec<EventSearchHit>,
    selected: usize,
    searching: bool,
    search_generation: u64,
    /// Go to date: the day the text names.
    date: Option<CivilDate>,
    _subscriptions: Vec<Subscription>,
}

struct PendingDelete {
    event_id: i64,
    occurrence: i64,
    scope: EventEditScope,
    title: String,
    generation: u64,
}

impl PendingDelete {
    fn hides(&self, occurrence: &CalendarOccurrence) -> bool {
        occurrence.event_id == self.event_id
            && match self.scope {
                EventEditScope::All => true,
                EventEditScope::This => occurrence.occurrence_start_utc == self.occurrence,
                EventEditScope::ThisAndFuture => occurrence.occurrence_start_utc >= self.occurrence,
            }
    }
}

/// The day a go-to-date prompt names: "tomorrow", "fri", "25 dec", "2027-01-04", "next month".
pub(super) fn date_for(text: &str, today: CivilDate) -> Option<CivilDate> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(date) = snail_ui::palette::parse_natural_date(&text.to_lowercase(), today) {
        return Some(date);
    }
    let parsed = snail_core::quickadd::parse(
        text,
        today.to_naive(),
        snail_core::quickadd::Mode::Event,
        &[],
    );
    // Only a date, nothing else: "lunch fri" is not a date to go to.
    parsed
        .title
        .trim()
        .is_empty()
        .then_some(parsed.date)
        .flatten()
        .map(CivilDate::from_naive)
}

impl CalendarWorkspace {
    /// The go-to-date or search prompt, or the cheat sheet, is open.
    pub(super) fn key_overlay_open(&self) -> bool {
        self.keys.prompt.is_some() || self.keys.cheat_sheet
    }

    /// Close the prompt or cheat sheet (Esc).
    pub(super) fn close_key_overlay(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.key_overlay_open();
        self.keys.prompt = None;
        self.keys.cheat_sheet = false;
        if open {
            cx.notify();
        }
        open
    }

    /// Run one of the Calendar's commands. `false` lets the key go on to what is under it: an
    /// open editor or sheet, the reminders list's own keys, or nothing selected.
    pub fn run(&mut self, id: CommandId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.editor.is_some()
            || self.reminder_editor_open()
            || self.sheet.is_some()
            || self.keys.prompt.is_some()
        {
            return false;
        }
        if self.keys.cheat_sheet {
            self.keys.cheat_sheet = false;
            cx.notify();
            if id == CommandId::CalendarShortcuts {
                return true;
            }
        }
        let in_reminders = self.reminders_open();
        match id {
            CommandId::CalendarNewEvent => {
                let (date, minute) = self.new_event_slot();
                self.close_reminders(cx);
                self.open_new_editor(date, minute, window, cx);
            }
            CommandId::CalendarQuickAddEvent => self.quick_add_event(cx),
            CommandId::CalendarToday => {
                self.close_reminders(cx);
                self.go_today(cx);
            }
            CommandId::CalendarPrevious | CommandId::CalendarNext => {
                if in_reminders {
                    return false;
                }
                self.step(if id == CommandId::CalendarNext { 1 } else { -1 }, cx);
            }
            CommandId::CalendarMonthView => self.set_view(CalendarView::Month, cx),
            CommandId::CalendarWeekView => self.set_view(CalendarView::Week, cx),
            CommandId::CalendarThreeDayView => self.set_view(CalendarView::ThreeDay, cx),
            CommandId::CalendarDayView => self.set_view(CalendarView::Day, cx),
            CommandId::CalendarAgendaView => self.set_view(CalendarView::Agenda, cx),
            CommandId::CalendarTimelineView => self.set_view(CalendarView::Timeline, cx),
            CommandId::CalendarPreviousEvent | CommandId::CalendarNextEvent => {
                if in_reminders {
                    return false;
                }
                return self.select_event(id == CommandId::CalendarNextEvent, cx);
            }
            CommandId::CalendarGoToDate => self.open_prompt(PromptKind::GoTo, window, cx),
            CommandId::CalendarSearch if in_reminders => self.find_reminders("", window, cx),
            CommandId::CalendarSearch => self.open_prompt(PromptKind::Search, window, cx),
            CommandId::CalendarOpenEvent => {
                let Some((event_id, occurrence)) = self.keys.selected.filter(|_| !in_reminders)
                else {
                    return false;
                };
                self.open_existing_editor(event_id, occurrence, window, cx);
            }
            CommandId::CalendarDeleteEvent => {
                if in_reminders {
                    return false;
                }
                return self.delete_selected(cx);
            }
            CommandId::CalendarDuplicateEvent => {
                if in_reminders {
                    return false;
                }
                return self.duplicate_selected(window, cx);
            }
            CommandId::CalendarCopyEvent => {
                if in_reminders {
                    return false;
                }
                return self.copy_selected(cx);
            }
            CommandId::CalendarPasteEvent => {
                if in_reminders {
                    return false;
                }
                return self.paste_event(window, cx);
            }
            CommandId::CalendarUndo => {
                if (in_reminders || self.keys.pending_delete.is_none())
                    && self.try_undo_reminder(cx)
                {
                    return true;
                }
                if self.keys.pending_delete.is_none() {
                    return false;
                }
                self.undo_delete(cx);
            }
            CommandId::CalendarShortcuts => self.keys.cheat_sheet = true,
            _ => return false,
        }
        cx.notify();
        true
    }

    fn select_event(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        let Some(load) = &self.load else { return false };
        let plan = range_plan(self.view, self.focused);
        let visible: Vec<_> = load
            .occurrences
            .iter()
            .filter(|event| {
                event.rendered.local_date < plan.visible_end
                    && (event.rendered.local_end_date > plan.visible_start
                        || (event.rendered.local_end_date == plan.visible_start
                            && (event.rendered.local_date == plan.visible_start
                                || event.rendered.local_end_minute > 0)))
            })
            .collect();
        let current = visible.iter().position(|event| self.is_selected(event));
        let index = match (current, forward) {
            (Some(index), true) => (index + 1).min(visible.len() - 1),
            (Some(index), false) => index.saturating_sub(1),
            (None, true) => visible
                .iter()
                .position(|e| e.rendered.local_date >= self.focused)
                .unwrap_or(0),
            (None, false) => visible
                .iter()
                .rposition(|e| e.rendered.local_date <= self.focused)
                .unwrap_or_else(|| visible.len().saturating_sub(1)),
        };
        let Some(event) = visible.get(index) else {
            return false;
        };
        self.keys.selected = Some((event.event_id, event.occurrence_start_utc));
        if self.view == CalendarView::Agenda {
            self.keys.scroll_to_agenda_selection = true;
        } else if !event.rendered.all_day && self.view != CalendarView::Timeline {
            self.keys.scroll_to_minute = Some(u32::from(event.rendered.local_start_minute));
            self.initial_scroll_pending = true;
        }
        cx.notify();
        true
    }

    /// Where `N` puts a new event: the next half hour today, else the start of working hours
    /// on the day on show.
    fn new_event_slot(&self) -> (CivilDate, u16) {
        if self.focused == self.today {
            let next = (self.now_minute / 30 + 1) * 30;
            (self.today, next.min(23 * 60 + 30) as u16)
        } else {
            (self.focused, self.prefs.work_start.min(23 * 60))
        }
    }

    /// The first calendar new events go to: a shown one that can be written, else any.
    fn default_calendar(&self) -> Option<(i64, String)> {
        let load = self.load.as_ref()?;
        load.calendars
            .iter()
            .find(|calendar| calendar.visible && !calendar.read_only)
            .or_else(|| load.calendars.iter().find(|calendar| !calendar.read_only))
            .map(|calendar| (calendar.id, calendar.name.clone()))
    }

    /// Quick add for events (C2.3), on the default calendar and the day on show.
    fn quick_add_event(&mut self, cx: &mut Context<Self>) {
        let target = self.default_calendar().or_else(|| {
            if let Err(error) = self
                .model
                .ensure_standalone_calendar(Utc::now().timestamp())
            {
                log::warn!("could not prepare a local calendar: {error:#}");
                return None;
            }
            self.model
                .calendars()
                .into_iter()
                .find(|calendar| !calendar.read_only)
                .map(|calendar| (calendar.id, calendar.name))
        });
        let Some((calendar_id, calendar_name)) = target else {
            self.notice = Some(tr("Could not find a writable calendar.").into());
            return;
        };
        cx.emit(CalendarRequest::QuickAdd(QuickAddContext {
            event: Some(EventQuickAdd {
                calendar_id,
                calendar_name,
                timezone: self.local_timezone.clone(),
                date: self.focused.to_naive(),
                default_minutes: self.prefs.default_minutes,
                timed_alerts: self.prefs.default_alerts(false),
                all_day_alerts: self.prefs.default_alerts(true),
            }),
            ..Default::default()
        }));
    }

    // ---- Delete with undo. ----

    fn delete_selected(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((event_id, occurrence)) = self.keys.selected else {
            return false;
        };
        let Some(load) = self.load.clone() else {
            return false;
        };
        let Some(event) = load
            .occurrences
            .iter()
            .find(|event| event.event_id == event_id && event.occurrence_start_utc == occurrence)
        else {
            self.keys.selected = None;
            return false;
        };
        if load
            .calendars
            .iter()
            .find(|calendar| calendar.id == event.calendar_id)
            .is_some_and(|calendar| calendar.read_only)
        {
            self.notice = Some(tr!(
                "“{title}” is on a read-only calendar.",
                title = event.title
            ));
            cx.notify();
            return true;
        }
        // One occurrence of a repeating event; the editor deletes more.
        let recurring = self
            .model
            .event_details(event_id, occurrence)
            .ok()
            .flatten()
            .is_some_and(|details| details.is_recurring);
        self.queue_event_delete(
            event_id,
            occurrence,
            if recurring {
                EventEditScope::This
            } else {
                EventEditScope::All
            },
            event.title.clone(),
            cx,
        );
        true
    }

    pub(super) fn queue_event_delete(
        &mut self,
        event_id: i64,
        occurrence: i64,
        scope: EventEditScope,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.commit_pending_delete(cx);
        self.keys.generation += 1;
        let generation = self.keys.generation;
        let pending = PendingDelete {
            event_id,
            occurrence,
            scope,
            title,
            generation,
        };
        if let Some(load) = &mut self.load {
            Arc::make_mut(load)
                .occurrences
                .retain(|event| !pending.hides(event));
        }
        self.keys.pending_delete = Some(pending);
        self.keys.selected = None;
        let timer = cx.background_executor().timer(UNDO_FOR);
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this
                    .keys
                    .pending_delete
                    .as_ref()
                    .is_some_and(|pending| pending.generation == generation)
                {
                    this.commit_pending_delete(cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Delete for real what is waiting to be deleted.
    fn commit_pending_delete(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.keys.pending_delete.take() else {
            return;
        };
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.delete_event(
                pending.event_id,
                pending.occurrence,
                pending.scope,
                Utc::now().timestamp(),
            )
        });
        let title = pending.title;
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.notice = Some(tr!(
                        "Could not delete “{title}”: {error}",
                        title = title,
                        error = words::error_text(&error)
                    ));
                }
                cx.emit(super::CalendarRequest::Sync);
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn undo_delete(&mut self, cx: &mut Context<Self>) {
        if self.keys.pending_delete.take().is_some() {
            self.request_load(cx);
            cx.notify();
        }
    }

    /// A fresh load still has the event waiting to be deleted; keep it out of sight.
    pub(super) fn hide_pending_delete(&self, load: &mut CalendarLoad) {
        if let Some(pending) = &self.keys.pending_delete {
            load.occurrences.retain(|event| !pending.hides(event));
        }
    }

    // ---- Duplicate, copy and paste (C2.7). ----

    fn selected_details(&mut self, cx: &mut Context<Self>) -> Option<EventDetails> {
        let (event_id, occurrence) = self.keys.selected?;
        match self.model.event_details(event_id, occurrence) {
            Ok(details) => details,
            Err(error) => {
                self.notice = Some(words::error_text(&error));
                cx.notify();
                None
            }
        }
    }

    fn duplicate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(details) = self.selected_details(cx) else {
            return false;
        };
        self.open_copy(details.draft, details.color, None, window, cx);
        true
    }

    fn copy_selected(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(details) = self.selected_details(cx) else {
            return false;
        };
        self.notice = Some(tr!(
            "Copied “{title}”. Pick a day and press {keys} to paste.",
            title = details.draft.title,
            keys = bindings_label(
                snail_ui::commands::command(CommandId::CalendarPasteEvent),
                crate::settings::shortcut_preset(cx),
                shortcut_platform()
            )
        ));
        self.keys.clipboard = Some((details.draft, details.color));
        cx.notify();
        true
    }

    fn paste_event(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((draft, color)) = self.keys.clipboard.clone() else {
            return false;
        };
        // One event on the day on show, not the series it may have come from.
        self.open_copy(draft, color, Some(self.focused), window, cx);
        true
    }

    /// Open the editor on a new event copied from `draft`, moved to `date` if given. Alerts
    /// come along; attendees wait in the editor until asked for, so nobody is invited twice.
    fn open_copy(
        &mut self,
        mut draft: EventDraft,
        color: Option<u8>,
        date: Option<CivilDate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let writable = self.load.as_ref().is_some_and(|load| {
            load.calendars
                .iter()
                .any(|calendar| calendar.id == draft.calendar_id && !calendar.read_only)
        });
        if !writable {
            let Some((calendar_id, _)) = self.default_calendar() else {
                self.notice = Some(tr("Make a calendar first: + next to Calendars.").into());
                return;
            };
            draft.calendar_id = calendar_id;
        }
        if let Some(date) = date {
            let zone = if draft.all_day {
                "UTC"
            } else {
                &draft.timezone
            };
            let (start, end) = move_to_date(draft.start_utc, draft.end_utc, zone, date);
            for alert in &mut draft.reminders {
                if let snail_core::store::ReminderKind::Absolute(at) = alert {
                    *at = at.saturating_add(start.saturating_sub(draft.start_utc));
                }
            }
            draft.start_utc = start;
            draft.end_utc = end;
        }
        draft.rrule = None;
        draft.event_id = None;
        draft.occurrence_start_utc = None;
        draft.scope = EventEditScope::All;
        let held: Vec<_> = std::mem::take(&mut draft.attendees)
            .into_iter()
            .filter(|attendee| !attendee.is_self)
            .map(|mut attendee| {
                attendee.id = 0;
                attendee.event_id = 0;
                attendee.status = "needs-action".into();
                attendee
            })
            .collect();
        self.install_editor(
            EventDetails {
                draft,
                is_recurring: false,
                color,
                conference: None,
            },
            window,
            cx,
        );
        if let Some(editor) = &mut self.editor {
            editor.held_attendees = held;
        }
    }

    // ---- Go to date and search (C2.2). ----

    fn open_prompt(&mut self, kind: PromptKind, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(match kind {
                PromptKind::GoTo => "tomorrow, fri, 25 dec, 2027-01-04, next month",
                PromptKind::Search => tr("Title, place, notes or someone invited"),
            })
        });
        let subscriptions = vec![cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.prompt_changed(cx),
                InputEvent::PressEnter { .. } => this.confirm_prompt(window, cx),
                _ => {}
            },
        )];
        input.update(cx, |state, cx| state.focus(window, cx));
        self.keys.prompt = Some(Prompt {
            kind,
            input,
            results: Vec::new(),
            selected: 0,
            searching: false,
            search_generation: 0,
            date: None,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn prompt_changed(&mut self, cx: &mut Context<Self>) {
        let today = self.today;
        let model = self.model.clone();
        let Some(prompt) = &mut self.keys.prompt else {
            return;
        };
        let text = prompt.input.read(cx).value().to_string();
        match prompt.kind {
            PromptKind::GoTo => prompt.date = date_for(&text, today),
            PromptKind::Search => {
                prompt.results.clear();
                prompt.selected = 0;
                prompt.search_generation += 1;
                prompt.searching = !text.trim().is_empty();
                if prompt.searching {
                    let generation = prompt.search_generation;
                    let input = prompt.input.clone();
                    let executor = cx.background_executor().clone();
                    let timer = executor.timer(Duration::from_millis(100));
                    cx.spawn(async move |this, cx| {
                        timer.await;
                        let active = this
                            .update(cx, |this, _| {
                                this.keys.prompt.as_ref().is_some_and(|prompt| {
                                    prompt.input == input && prompt.search_generation == generation
                                })
                            })
                            .unwrap_or(false);
                        if !active {
                            return;
                        }
                        let results =
                            executor
                                .spawn(async move {
                                    model.search_events(&text, Utc::now().timestamp(), 12)
                                })
                                .await
                                .unwrap_or_else(|error| {
                                    log::warn!("event search failed: {error:#}");
                                    Vec::new()
                                });
                        this.update(cx, |this, cx| {
                            if let Some(prompt) = &mut this.keys.prompt
                                && prompt.input == input
                                && prompt.search_generation == generation
                            {
                                prompt.results = results;
                                prompt.searching = false;
                                cx.notify();
                            }
                        })
                        .ok();
                    })
                    .detach();
                }
            }
        }
        cx.notify();
    }

    fn step_prompt(&mut self, direction: i32, cx: &mut Context<Self>) {
        if let Some(prompt) = &mut self.keys.prompt
            && !prompt.results.is_empty()
        {
            let last = prompt.results.len() - 1;
            prompt.selected = if direction < 0 {
                prompt.selected.saturating_sub(1)
            } else {
                (prompt.selected + 1).min(last)
            };
            cx.notify();
        }
    }

    fn confirm_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = &self.keys.prompt else {
            return;
        };
        match prompt.kind {
            PromptKind::GoTo => {
                let Some(date) = prompt.date else {
                    return;
                };
                self.keys.prompt = None;
                self.go_to_date(date, cx);
            }
            PromptKind::Search => {
                let Some(hit) = prompt.results.get(prompt.selected).cloned() else {
                    return;
                };
                self.keys.prompt = None;
                window.focus(&self.focus, cx);
                self.show_found_event(&hit, window, cx);
                return;
            }
        }
        window.focus(&self.focus, cx);
    }

    /// Open a found event at its date.
    fn show_found_event(
        &mut self,
        hit: &EventSearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(at) = hit.date(&self.local_timezone) else {
            return;
        };
        if !hit.all_day {
            use chrono::Timelike as _;
            self.keys.scroll_to_minute = Some(at.hour() * 60 + at.minute());
        }
        self.go_to_date(CivilDate::from_naive(at.date()), cx);
        self.open_existing_editor(hit.event_id, hit.start_utc, window, cx);
    }

    /// Development hook (`SNAIL_OPEN_CALENDAR`): `keys`, `goto:<text>`, `search:<text>`,
    /// `quick-event:<text>`.
    pub(super) fn dev_key(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (kind, text) = value.split_once(':').unwrap_or((value, ""));
        match kind {
            "keys" => self.keys.cheat_sheet = true,
            "goto" | "search" => {
                self.open_prompt(
                    if kind == "goto" {
                        PromptKind::GoTo
                    } else {
                        PromptKind::Search
                    },
                    window,
                    cx,
                );
                if let Some(prompt) = &self.keys.prompt {
                    let input = prompt.input.clone();
                    input.update(cx, |state, cx| {
                        state.set_value(text.to_string(), window, cx)
                    });
                }
                self.prompt_changed(cx);
            }
            "quick-event" => {
                // The calendars may not have loaded yet; fall back to the first writable one.
                let target = self.default_calendar().or_else(|| {
                    self.model
                        .calendars()
                        .into_iter()
                        .find(|calendar| !calendar.read_only)
                        .map(|calendar| (calendar.id, calendar.name))
                });
                let Some((calendar_id, calendar_name)) = target else {
                    return true;
                };
                cx.emit(CalendarRequest::QuickAdd(QuickAddContext {
                    prefill: text.to_string(),
                    event: Some(EventQuickAdd {
                        calendar_id,
                        calendar_name,
                        timezone: self.local_timezone.clone(),
                        date: self.focused.to_naive(),
                        default_minutes: self.prefs.default_minutes,
                        timed_alerts: self.prefs.default_alerts(false),
                        all_day_alerts: self.prefs.default_alerts(true),
                    }),
                    ..Default::default()
                }));
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    // ---- Drawing. ----

    pub(super) fn key_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.keys.prompt.as_ref()?;
        let palette = style::palette(cx);
        let title = match prompt.kind {
            PromptKind::GoTo => "Go to date",
            PromptKind::Search => "Search events",
        };
        let text = prompt.input.read(cx).value().to_string();
        let body: AnyElement = match prompt.kind {
            PromptKind::GoTo => style::text(
                match prompt.date {
                    Some(date) => {
                        tr!(
                            "{day} · Enter to go",
                            day = words::date(&date.to_naive(), "%A %-d %B %Y")
                        )
                    }
                    None if text.trim().is_empty() => tr("Type a day.").into(),
                    None => tr("That is not a day Snail can find.").into(),
                },
                TextRole::ReadingMeta,
                cx,
            )
            .into_any_element(),
            PromptKind::Search => {
                if prompt.results.is_empty() {
                    style::text(
                        if prompt.searching {
                            "Searching…"
                        } else if text.trim().is_empty() {
                            "Past and future events, nearest first."
                        } else {
                            "No events match."
                        },
                        TextRole::ReadingMeta,
                        cx,
                    )
                    .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .children(prompt.results.iter().enumerate().map(|(index, hit)| {
                            let selected = index == prompt.selected;
                            let when = hit.when(&self.local_timezone);
                            let detail = [
                                Some(when),
                                (!hit.location.is_empty()).then(|| hit.location.clone()),
                                Some(hit.calendar.clone()),
                                hit.recurring.then(|| tr("repeats").to_string()),
                            ]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · ");
                            let found = hit.clone();
                            div()
                                .id(("event-search-hit", index))
                                .chosen(selected)
                                .px_3()
                                .py_2()
                                .flex()
                                .items_center()
                                .gap_3()
                                .rounded(px(palette.radii.button))
                                .cursor_pointer()
                                .when(selected, |this| {
                                    this.bg(style::color(palette.colors.accent_tint))
                                })
                                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                .on_press(cx.listener(move |this, _, window, cx| {
                                    this.keys.prompt = None;
                                    window.focus(&this.focus, cx);
                                    this.show_found_event(&found, window, cx);
                                }))
                                .child(
                                    div()
                                        .size(px(8.0))
                                        .flex_none()
                                        .rounded(px(4.0))
                                        .bg(calendar_color(hit.swatch, palette)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            style::text(
                                                hit.title.clone(),
                                                TextRole::EventTitle,
                                                cx,
                                            )
                                            .truncate(),
                                        )
                                        .child(
                                            style::text(detail, TextRole::ReadingMeta, cx)
                                                .truncate(),
                                        ),
                                )
                        }))
                        .into_any_element()
                }
            }
        };
        let hint = match prompt.kind {
            PromptKind::GoTo => "Enter goes there · Esc closes",
            PromptKind::Search => "↑ ↓ choose · Enter shows it · Esc closes",
        };
        Some(
            reach::dialog("calendar-prompt-dialog", title)
                .bg(rgba(0x11182742))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(90.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.close_key_overlay(cx);
                        window.focus(&this.focus, cx);
                    }),
                )
                .child(
                    div()
                        .id("calendar-prompt")
                        .key_context("CalendarPrompt")
                        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                            match event.keystroke.key.as_str() {
                                "up" => {
                                    this.step_prompt(-1, cx);
                                    cx.stop_propagation();
                                }
                                "down" => {
                                    this.step_prompt(1, cx);
                                    cx.stop_propagation();
                                }
                                "enter" if !event.keystroke.modifiers.modified() => {
                                    this.confirm_prompt(window, cx);
                                    cx.stop_propagation();
                                }
                                _ => {}
                            }
                        }))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .w(px(560.0))
                        .max_w(relative(0.94))
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .rounded(px(palette.radii.modal))
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong))
                        .bg(style::color(palette.colors.card))
                        .shadow_lg()
                        .child(style::text(title, TextRole::ListHeaderTitle, cx))
                        .child(
                            div()
                                .h(px(36.0))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded(px(palette.radii.button))
                                .border_1()
                                .border_color(style::color(palette.colors.accent))
                                .child(div().flex_1().child(reach::field(&prompt.input).named(
                                    match prompt.kind {
                                        PromptKind::GoTo => "Go to a date",
                                        PromptKind::Search => "Search the calendar",
                                    },
                                ))),
                        )
                        .child(body)
                        .child(style::text(hint, TextRole::SidebarCount, cx)),
                )
                .into_any_element(),
        )
    }

    /// `?`: every Calendar key, from the command catalogue.
    pub(super) fn cheat_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.keys.cheat_sheet {
            return None;
        }
        let palette = style::palette(cx);
        let platform = shortcut_platform();
        let rows: Vec<_> = commands()
            .iter()
            .filter(|command| {
                command.context == CommandContext::Calendar
                    || matches!(
                        command.id,
                        CommandId::QuickAddReminder
                            | CommandId::SaveEvent
                            | CommandId::ShowCalendar
                    )
            })
            .map(|command| {
                (
                    command.title,
                    crate::commands::binding_label(command, platform, cx),
                )
            })
            .collect();
        let half = rows.len().div_ceil(2);
        let column = |rows: &[(&'static str, String)], cx: &mut Context<Self>| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .children(rows.iter().map(|(title, keys)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .child(style::text(*title, TextRole::EventNotes, cx)),
                        )
                        .child(
                            div()
                                .px_2()
                                .rounded(px(palette.radii.label))
                                .bg(style::color(palette.colors.sunken))
                                .child(style::text(keys.clone(), TextRole::EventTime, cx)),
                        )
                }))
        };
        Some(
            reach::dialog("cheat-sheet-dialog", "Keyboard shortcuts")
                .bg(rgba(0x11182742))
                .flex()
                .justify_center()
                .items_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_key_overlay(cx);
                    }),
                )
                .child(
                    div()
                        .id("calendar-cheat-sheet")
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .w(px(760.0))
                        .max_w(relative(0.94))
                        .p_5()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .rounded(px(palette.radii.modal))
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong))
                        .bg(style::color(palette.colors.card))
                        .shadow_lg()
                        .child(style::text(
                            "Calendar keyboard shortcuts",
                            TextRole::ListHeaderTitle,
                            cx,
                        ))
                        .child(
                            div()
                                .flex()
                                .gap_6()
                                .child(column(&rows[..half], cx))
                                .child(column(&rows[half..], cx)),
                        )
                        .child(style::text(
                            "Letters work when no text field has the cursor. Settings → Keyboard lists every key.",
                            TextRole::SidebarCount,
                            cx,
                        )),
                )
                .into_any_element(),
        )
    }

    /// "Deleted “Standup” · Undo" while a delete waits.
    pub(super) fn event_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.keys.pending_delete.as_ref()?;
        let palette = style::palette(cx);
        let label = if pending.scope == EventEditScope::This {
            tr!("Deleted this “{title}”", title = pending.title)
        } else {
            tr!("Deleted “{title}”", title = pending.title)
        };
        Some(
            div()
                .absolute()
                .bottom(px(16.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_4()
                        .py_2()
                        .rounded(px(palette.radii.card))
                        .bg(style::color(palette.colors.ink))
                        .text_color(style::color(palette.colors.canvas))
                        .text_size(px(12.0))
                        .child(spoken(label))
                        .child(
                            div()
                                .id("event-undo")
                                .text_color(style::color(palette.colors.accent))
                                .cursor_pointer()
                                .on_press(cx.listener(|this, _, _, cx| this.undo_delete(cx)))
                                .child(spoken("Undo")),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// The same wall-clock time on another day, in the event's own zone; the length is kept.
fn move_to_date(start_utc: i64, end_utc: i64, timezone: &str, date: CivilDate) -> (i64, i64) {
    let zone: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    let Some(start) = Utc.timestamp_opt(start_utc, 0).single() else {
        return (start_utc, end_utc);
    };
    let time = start.with_timezone(&zone).time();
    let Some(moved) = zone
        .from_local_datetime(&date.to_naive().and_time(time))
        .earliest()
    else {
        return (start_utc, end_utc);
    };
    let moved = moved.timestamp();
    (moved, moved + (end_utc - start_utc))
}

fn shortcut_platform() -> ShortcutPlatform {
    if cfg!(target_os = "macos") {
        ShortcutPlatform::Mac
    } else {
        ShortcutPlatform::Other
    }
}

#[cfg(test)]
mod tests {
    use super::{date_for, move_to_date};
    use snail_ui::calendar::CivilDate;

    fn day(year: i32, month: u32, day: u32) -> CivilDate {
        CivilDate { year, month, day }
    }

    #[test]
    fn go_to_date_reads_what_people_type() {
        let today = day(2026, 12, 4); // a Friday
        assert_eq!(date_for("tomorrow", today), Some(day(2026, 12, 5)));
        assert_eq!(date_for("2027-01-04", today), Some(day(2027, 1, 4)));
        assert_eq!(date_for("25 dec", today), Some(day(2026, 12, 25)));
        assert_eq!(date_for("mon", today), Some(day(2026, 12, 7)));
        assert_eq!(date_for("", today), None);
        assert_eq!(date_for("lunch with sam", today), None);
    }

    #[test]
    fn pasting_keeps_the_time_of_day_and_the_length() {
        // 2026-12-04 09:30 → 10:15 in London.
        let start = 1_796_376_600;
        let (moved, end) = move_to_date(start, start + 45 * 60, "Europe/London", day(2026, 12, 9));
        assert_eq!(moved, start + 5 * 86_400);
        assert_eq!(end - moved, 45 * 60);
        // Across the clocks changing, 09:30 stays 09:30.
        let (summer, _) = move_to_date(start, start + 60, "Europe/London", day(2027, 4, 5));
        assert_eq!((summer - start) % 86_400, 86_400 - 3600);
    }
}
