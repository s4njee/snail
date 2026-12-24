//! C4 reminder scheduling, day lists, saved-filter and date sheets.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::collections::BTreeMap;

use chrono::{DateTime, Days};
use snail_core::reminders::Postpone;
use snail_core::store::ReminderCompletion;
use snail_ui::calendar::{CivilDate, month_grid};

use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum DateTarget {
    Item(i64),
    Overdue,
}

#[derive(Default)]
pub(super) struct ScheduleState {
    pub(super) history_query: String,
    pub(super) search: Option<Entity<InputState>>,
    pub(super) input_subscription: Option<Subscription>,
    done_today_open: bool,
    strip_start: Option<NaiveDate>,
    upcoming_scroll: ScrollHandle,
    move_menu: Option<DateTarget>,
    date_picker: Option<DatePicker>,
    filter: Option<FilterEditor>,
}

struct DatePicker {
    target: DateTarget,
    month: CivilDate,
    input: Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

struct FilterEditor {
    id: Option<i64>,
    name: Entity<InputState>,
    query: Entity<InputState>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ScheduleState {
    pub(super) fn sheet_open(&self) -> bool {
        self.move_menu.is_some() || self.date_picker.is_some() || self.filter.is_some()
    }

    pub(super) fn close_sheet(&mut self) {
        self.move_menu = None;
        self.date_picker = None;
        self.filter = None;
    }
}

impl CalendarWorkspace {
    pub(in crate::calendar_view) fn show_upcoming(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = self
            .reminder_today()
            .succ_opt()
            .unwrap_or_else(|| self.reminder_today());
        let end = start
            .checked_add_days(Days::new(28))
            .unwrap_or(NaiveDate::MAX);
        self.reminders.schedule.strip_start = Some(start);
        self.reminders.schedule.upcoming_scroll = ScrollHandle::new();
        self.show_reminders(ReminderList::Upcoming(start, end), window, cx);
    }

    pub(in crate::calendar_view) fn show_completed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reminders.schedule.history_query.clear();
        self.show_reminders(ReminderList::Completed, window, cx);
        self.schedule_search_field("", true, window, cx);
    }

    pub fn find_reminders(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_key_overlay(cx);
        self.show_reminders(ReminderList::Search(query.into()), window, cx);
        self.schedule_search_field(query, false, window, cx);
    }

    fn schedule_search_field(
        &mut self,
        prefill: &str,
        history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(if history {
                    tr("Search completed titles and notes")
                } else {
                    tr("Search reminder titles and notes")
                })
                .default_value(prefill.to_owned())
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Self, input, event, window, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    if history {
                        this.reminders.schedule.history_query = text;
                    } else {
                        this.reminders.list = Some(ReminderList::Search(text));
                    }
                    this.load_reminders(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } if !history => {
                    if let Some(item) = this
                        .reminders
                        .pane
                        .as_ref()
                        .and_then(|pane| pane.items.first())
                    {
                        this.open_reminder_editor(item.id, window, cx);
                    }
                }
                _ => {}
            },
        );
        input.update(cx, |input, cx| input.focus(window, cx));
        self.reminders.schedule.search = Some(input);
        self.reminders.schedule.input_subscription = Some(sub);
        cx.notify();
    }

    pub(super) fn open_postpone(&mut self, target: DateTarget, cx: &mut Context<Self>) {
        self.reminders.schedule.close_sheet();
        self.reminders.schedule.move_menu = Some(target);
        cx.notify();
    }

    pub(super) fn schedule_on(
        &mut self,
        target: DateTarget,
        day: NaiveDate,
        cx: &mut Context<Self>,
    ) {
        self.reminders.schedule.close_sheet();
        let today = self.reminder_today();
        let timezone = self.local_timezone.clone();
        let store = self.store();
        let task = cx.background_executor().spawn_guarded(async move {
            match target {
                DateTarget::Item(id) => store.postpone_reminders(&[id], day, &timezone),
                DateTarget::Overdue => store.reschedule_overdue(today, day, &timezone),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(before) if !before.reminders.is_empty() => {
                        let label = tr!("Rescheduled to {when}", when = date_label(day, today));
                        this.offer_undo(label, before, cx);
                    }
                    Ok(_) => this.notice = Some(tr("Nothing overdue to reschedule.").into()),
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_reminder_date(
        &mut self,
        target: DateTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr("Tomorrow, Fri, or YYYY-MM-DD")));
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Self, input, event, window, cx| {
                if !matches!(event, InputEvent::PressEnter { .. }) {
                    return;
                }
                let text = input.read(cx).value().to_string();
                if let Some(on) = crate::calendar_view::keys::date_for(&text, this.today) {
                    window.focus(&this.reminders.focus, cx);
                    this.schedule_on(target, on.to_naive(), cx);
                } else if let Some(picker) = &mut this.reminders.schedule.date_picker {
                    picker.error = Some(tr("Enter a date, or select one on the calendar.").into());
                    cx.notify();
                }
            },
        );
        input.update(cx, |input, cx| input.focus(window, cx));
        self.reminders.schedule.move_menu = None;
        self.reminders.schedule.date_picker = Some(DatePicker {
            target,
            month: self.today.first_of_month(),
            input,
            error: None,
            _subscription: sub,
        });
        cx.notify();
    }

    fn toggle_done_today(&mut self, cx: &mut Context<Self>) {
        self.reminders.schedule.done_today_open = !self.reminders.schedule.done_today_open;
        cx.notify();
    }

    pub(super) fn done_today_body(
        &self,
        history: &[ReminderCompletion],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.reminders.schedule.done_today_open;
        let count = history.len();
        let palette = style::palette(cx);
        div()
            .flex()
            .flex_col()
            .when(count > 0, |this| {
                this.child(
                    div()
                        .id("done-today")
                        .mx_5()
                        .mt_3()
                        .py_2()
                        .cursor_pointer()
                        .border_b_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .on_press(cx.listener(|this, _, _, cx| this.toggle_done_today(cx)))
                        .child(style::text(
                            format!(
                                "{} {}",
                                if open { "▾" } else { "▸" },
                                tr!("Done today ({count})", count = count)
                            ),
                            TextRole::WeekdayLabel,
                            cx,
                        )),
                )
                .when(open, |this| {
                    this.children(history.iter().map(|entry| self.history_row(entry, cx)))
                })
            })
            .into_any_element()
    }

    pub(super) fn today_events(
        &self,
        events: &[crate::calendar_model::CalendarOccurrence],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let today = self.today;
        div()
            .mx_5()
            .mt_4()
            .pb_3()
            .border_t_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(
                div()
                    .pt_3()
                    .child(style::text("Today's events", TextRole::WeekdayLabel, cx)),
            )
            .child(
                div()
                    .id("today-events-strip")
                    .w_full()
                    .overflow_x_scroll()
                    .flex()
                    .gap_2()
                    .py_2()
                    .children(
                        events
                            .iter()
                            .filter(|event| occurs_on(event, today))
                            .map(|event| self.agenda_event(event, today, true, cx)),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn upcoming_strip(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let week = self.reminders.schedule.strip_start.unwrap_or(start);
        let previous = week
            .checked_sub_days(Days::new(7))
            .filter(|date| *date >= start);
        let next = week
            .checked_add_days(Days::new(7))
            .filter(|date| *date < end);
        div()
            .flex()
            .gap_2()
            .items_center()
            .px_5()
            .py_2()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(self.header_button(
                "upcoming-strip-prev",
                "‹",
                cx.listener(move |this, _, _, cx| {
                    if let Some(date) = previous {
                        this.reminders.schedule.strip_start = Some(date);
                        this.jump_upcoming(start, date, cx);
                    }
                }),
                cx,
            ))
            .children(
                (0..7)
                    .filter_map(|offset| week.checked_add_days(Days::new(offset)))
                    .take_while(|date| *date < end)
                    .enumerate()
                    .map(|(index, date)| {
                        div()
                            .id(("upcoming-strip-day", index))
                            .flex_1()
                            .min_w_0()
                            .px_1()
                            .py_1()
                            .flex()
                            .justify_center()
                            .cursor_pointer()
                            .rounded(px(palette.radii.button))
                            .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
                            .on_press(cx.listener(move |this, _, _, cx| {
                                this.jump_upcoming(start, date, cx)
                            }))
                            .child(style::text(
                                words::date(&date, "%a %-d"),
                                TextRole::EventTime,
                                cx,
                            ))
                    }),
            )
            .child(self.header_button(
                "upcoming-strip-next",
                "›",
                cx.listener(move |this, _, _, cx| {
                    if let Some(date) = next {
                        this.reminders.schedule.strip_start = Some(date);
                        this.jump_upcoming(start, date, cx);
                    }
                }),
                cx,
            ))
            .into_any_element()
    }

    fn jump_upcoming(&mut self, start: NaiveDate, target: NaiveDate, cx: &mut Context<Self>) {
        let index = (target - start).num_days().max(0) as usize;
        self.reminders
            .schedule
            .upcoming_scroll
            .scroll_to_top_of_item(index);
        cx.notify();
    }

    pub(super) fn upcoming_body(
        &self,
        pane: &Pane,
        start: NaiveDate,
        end: NaiveDate,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut groups: BTreeMap<NaiveDate, Vec<&Reminder>> = BTreeMap::new();
        for row in &pane.rows {
            let Row::Item { index, .. } = row else {
                continue;
            };
            let reminder = &pane.items[*index];
            if let Some(due) = &reminder.due {
                let due = due.in_zone(&self.local_timezone);
                groups.entry(due.date).or_default().push(reminder);
            }
        }
        let palette = style::palette(cx);
        let list = ReminderList::Upcoming(start, end);
        div()
            .id("upcoming-days")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .track_scroll(&self.reminders.schedule.upcoming_scroll)
            .children(
                (0..(end - start).num_days().clamp(0, 42))
                    .filter_map(|offset| {
                        start
                            .checked_add_days(Days::new(offset as u64))
                            .map(|date| (offset, date))
                    })
                    .map(|(offset, date)| {
                        let day = CivilDate::from_naive(date);
                        let entries = groups.get(&date).map(Vec::as_slice).unwrap_or_default();
                        let events: Vec<_> = pane
                            .events
                            .iter()
                            .filter(|event| occurs_on(event, day))
                            .collect();
                        div()
                            .id(("upcoming-day", offset as usize))
                            .flex()
                            .flex_col()
                            .flex_none()
                            .border_b_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .drag_over::<OrgDrag>(move |style, _, _, _| {
                                style.bg(style::color(palette.colors.accent_tint))
                            })
                            .on_drop(cx.listener(move |this, payload: &OrgDrag, _, cx| {
                                if let DragItem::Reminder(id) = payload.0 {
                                    this.schedule_on(DateTarget::Item(id), date, cx);
                                }
                            }))
                            .child(div().px_5().pt_4().pb_1().child(style::text(
                                words::date(&date, "%A, %B %-d"),
                                TextRole::WeekdayLabel,
                                cx,
                            )))
                            .children(
                                entries
                                    .iter()
                                    .map(|item| self.reminder_row(pane, item, 0, &list, cx)),
                            )
                            .children(
                                events
                                    .iter()
                                    .map(|event| self.agenda_event(event, day, false, cx)),
                            )
                            .when(entries.is_empty() && events.is_empty(), |this| {
                                this.child(div().px_5().pb_3().child(style::text(
                                    "Nothing scheduled",
                                    TextRole::SidebarCount,
                                    cx,
                                )))
                            })
                    }),
            )
            .into_any_element()
    }

    fn agenda_event(
        &self,
        event: &crate::calendar_model::CalendarOccurrence,
        day: CivilDate,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let id = event.event_id;
        let start = event.occurrence_start_utc;
        div()
            .id(SharedString::from(format!(
                "agenda-reminder-event-{id}-{start}-{:?}",
                day
            )))
            .px(if compact { px(10.) } else { px(20.) })
            .py_2()
            .flex()
            .items_center()
            .gap_2()
            .opacity(0.67)
            .cursor_pointer()
            .rounded(px(palette.radii.label))
            .when(compact, |this| this.flex_none())
            .bg(style::color(palette.colors.sunken))
            .on_press(
                cx.listener(move |this, _, window, cx| this.open_event(id, start, window, cx)),
            )
            .child(style::text(
                if event.rendered.all_day {
                    tr("All day").into()
                } else {
                    event.rendered.local_label.clone()
                },
                TextRole::EventTime,
                cx,
            ))
            .child(style::text(event.title.clone(), TextRole::EventNotes, cx).truncate())
            .into_any_element()
    }

    pub(super) fn completed_body(
        &self,
        history: &[ReminderCompletion],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zone: Tz = self.local_timezone.parse().unwrap_or(chrono_tz::UTC);
        let mut previous = None;
        let mut list = div().flex().flex_col();
        if history.is_empty() {
            list = list.child(div().px_5().py_3().child(style::text(
                "No matching completions.",
                TextRole::EventNotes,
                cx,
            )));
        }
        for entry in history {
            let date = DateTime::from_timestamp(entry.completed_at, 0)
                .map(|at| at.with_timezone(&zone).date_naive());
            if previous != date {
                previous = date;
                if let Some(date) = date {
                    list = list.child(div().px_5().pt_4().pb_1().child(style::text(
                        words::date(&date, "%A, %B %-d, %Y"),
                        TextRole::WeekdayLabel,
                        cx,
                    )));
                }
            }
            list = list.child(self.history_row(entry, cx));
        }
        list.into_any_element()
    }

    fn history_row(&self, entry: &ReminderCompletion, cx: &mut Context<Self>) -> AnyElement {
        let id = entry.id;
        let palette = style::palette(cx);
        div()
            .id(("completed-reminder", id as u64))
            .px_5()
            .py_2()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .child(
                div()
                    .flex_1()
                    .opacity(0.7)
                    .line_through()
                    .child(style::text(entry.title.clone(), TextRole::EventTitle, cx)),
            )
            .when_some(
                entry
                    .due
                    .as_ref()
                    .map(|due| due.in_zone(&self.local_timezone)),
                |this, due| {
                    this.child(style::text(
                        due_label(&due, self.reminder_today()),
                        TextRole::EventTime,
                        cx,
                    ))
                },
            )
            .child(
                div()
                    .id(("uncomplete-reminder", id as u64))
                    .px_2()
                    .cursor_pointer()
                    .on_press(cx.listener(move |this, _, _, cx| this.reopen_completion(id, cx)))
                    .child(style::text("Uncomplete", TextRole::ButtonLabel, cx)),
            )
            .into_any_element()
    }

    fn reopen_completion(&mut self, id: i64, cx: &mut Context<Self>) {
        let store = self.store();
        let task = cx.background_executor().spawn_guarded(async move {
            store.reopen_reminder_completion(id, Utc::now().timestamp())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((before, created)) => this.offer_restore(
                        tr("Reopened reminder").into(),
                        move |store| store.undo_reopened_completion(&before, created),
                        cx,
                    ),
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn saved_filter_sidebar(
        &self,
        pane: Option<&Pane>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .flex()
            .flex_col()
            .pt_2()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(style::text("Saved filters", TextRole::WeekdayLabel, cx))
                    .child(
                        div()
                            .id("new-reminder-filter")
                            .named("New filter")
                            .px_2()
                            .cursor_pointer()
                            .on_press(cx.listener(|this, _, window, cx| {
                                this.open_filter_editor(None, window, cx)
                            }))
                            .child("+"),
                    ),
            )
            .children(
                pane.into_iter()
                    .flat_map(|pane| pane.saved_filters.iter())
                    .map(|filter| {
                        let id = filter.id;
                        let current = self.reminders.list == Some(ReminderList::SavedFilter(id));
                        div()
                            .id(("saved-reminder-filter", id as u64))
                            .px_2()
                            .py_1()
                            .rounded(px(palette.radii.button))
                            .when(current, |this| {
                                this.bg(style::color(palette.colors.accent_tint))
                            })
                            .cursor_pointer()
                            .child(
                                style::text(filter.name.clone(), TextRole::SidebarItem, cx)
                                    .truncate(),
                            )
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.show_reminders(ReminderList::SavedFilter(id), window, cx)
                            }))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn open_filter_editor(
        &mut self,
        id: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = id.and_then(|id| {
            self.reminders
                .pane
                .as_ref()
                .and_then(|pane| pane.saved_filters.iter().find(|filter| filter.id == id))
        });
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("e.g. Focus today"))
                .default_value(existing.map_or_else(String::new, |filter| filter.name.clone()))
        });
        let query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("today & p1"))
                .default_value(existing.map_or_else(String::new, |filter| filter.query.clone()))
        });
        let subs = [&name, &query]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this: &mut Self, _, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_filter(window, cx);
                    }
                })
            })
            .collect();
        name.update(cx, |name, cx| name.focus(window, cx));
        self.reminders.schedule.filter = Some(FilterEditor {
            id,
            name,
            query,
            error: None,
            _subscriptions: subs,
        });
        cx.notify();
    }

    fn save_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(filter) = &self.reminders.schedule.filter else {
            return;
        };
        let (id, name, query) = (
            filter.id,
            filter.name.read(cx).value().to_string(),
            filter.query.read(cx).value().to_string(),
        );
        let store = self.store();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { store.save_reminder_filter(id, &name, &query) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(id) => {
                    this.reminders.schedule.close_sheet();
                    this.show_reminders(ReminderList::SavedFilter(id), window, cx);
                }
                Err(error) => {
                    if let Some(filter) = &mut this.reminders.schedule.filter {
                        filter.error = Some(words::error_text(&error));
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn delete_filter(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { store.delete_reminder_filter(id) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.reminders.schedule.close_sheet();
                    this.show_reminders(ReminderList::Inbox, window, cx);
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

    pub(super) fn schedule_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let schedule = &self.reminders.schedule;
        let palette = style::palette(cx);
        let card = |title: &'static str, cx: &mut Context<Self>| {
            div()
                .w(px(420.))
                .max_w(relative(0.94))
                .p_4()
                .gap_3()
                .flex()
                .flex_col()
                .rounded(px(palette.radii.modal))
                .bg(style::color(palette.colors.card))
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(style::text(title, TextRole::ListHeaderTitle, cx))
        };
        let panel = if let Some(target) = schedule.move_menu {
            let mut menu = card(
                match target {
                    DateTarget::Item(_) => "Postpone reminder",
                    DateTarget::Overdue => "Reschedule overdue",
                },
                cx,
            );
            let mut options = vec![
                (
                    "reminder-tomorrow",
                    "Tomorrow",
                    Postpone::Tomorrow.date(self.today.to_naive()),
                ),
                (
                    "reminder-weekend",
                    "This weekend",
                    Postpone::Weekend.date(self.today.to_naive()),
                ),
                (
                    "reminder-next-week",
                    "Next week",
                    Postpone::NextWeek.date(self.today.to_naive()),
                ),
            ];
            if matches!(target, DateTarget::Overdue) {
                options.insert(
                    0,
                    (
                        "reminder-reschedule-today",
                        "Today",
                        Some(self.today.to_naive()),
                    ),
                );
            }
            for (id, title, on) in options {
                if let Some(on) = on {
                    menu = menu.child(self.header_button(
                        id,
                        title,
                        cx.listener(move |this, _, _, cx| this.schedule_on(target, on, cx)),
                        cx,
                    ));
                }
            }
            menu.child(self.header_button(
                "reminder-pick-date",
                "Pick a date…",
                cx.listener(move |this, _, window, cx| this.pick_reminder_date(target, window, cx)),
                cx,
            ))
        } else if let Some(picker) = &schedule.date_picker {
            let month = picker.month;
            let target = picker.target;
            card("Pick a date", cx)
                .child(reach::field(&picker.input).named("Date"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(self.header_button(
                            "reminder-picker-prev",
                            "‹",
                            cx.listener(|this, _, _, cx| {
                                if let Some(picker) = &mut this.reminders.schedule.date_picker {
                                    picker.month = picker.month.add_months(-1);
                                    cx.notify();
                                }
                            }),
                            cx,
                        ))
                        .child(style::text(
                            words::date(&month.to_naive(), "%B %Y"),
                            TextRole::EventTitle,
                            cx,
                        ))
                        .child(self.header_button(
                            "reminder-picker-next",
                            "›",
                            cx.listener(|this, _, _, cx| {
                                if let Some(picker) = &mut this.reminders.schedule.date_picker {
                                    picker.month = picker.month.add_months(1);
                                    cx.notify();
                                }
                            }),
                            cx,
                        )),
                )
                .child(
                    div().grid().grid_cols(7).children(
                        month_grid(month)
                            .into_iter()
                            .enumerate()
                            .map(|(index, cell)| {
                                div()
                                    .id(("reminder-pick-day", index))
                                    .h(px(28.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(palette.radii.button))
                                    .cursor_pointer()
                                    .hover(|style| {
                                        style.bg(style::color(palette.colors.accent_tint))
                                    })
                                    .when(cell.date.month != month.month, |this| this.opacity(0.55))
                                    .on_press(cx.listener(move |this, _, window, cx| {
                                        window.focus(&this.reminders.focus, cx);
                                        this.schedule_on(target, cell.date.to_naive(), cx);
                                    }))
                                    .child(style::text(
                                        cell.date.day.to_string(),
                                        TextRole::EventTime,
                                        cx,
                                    ))
                            }),
                    ),
                )
                .when_some(picker.error.clone(), |this, error| {
                    this.child(style::text(error, TextRole::EventNotes, cx))
                })
        } else if let Some(filter) = &schedule.filter {
            card("Saved reminder filter", cx)
                .child(reach::field(&filter.name).named("Name of the filter"))
                .child(reach::field(&filter.query).named("What it finds"))
                .child(style::text(
                    "today & p1 · overdue | no date · #Work & @deep · due before: next week",
                    TextRole::EventNotes,
                    cx,
                ))
                .when_some(filter.error.clone(), |this, error| {
                    this.child(style::text(error, TextRole::EventNotes, cx))
                })
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .justify_end()
                        .when_some(filter.id, |this, id| {
                            this.child(self.header_button(
                                "delete-reminder-filter",
                                "Delete",
                                cx.listener(move |this, _, window, cx| {
                                    this.delete_filter(id, window, cx)
                                }),
                                cx,
                            ))
                        })
                        .child(self.header_button(
                            "save-reminder-filter",
                            "Save filter",
                            cx.listener(|this, _, window, cx| this.save_filter(window, cx)),
                            cx,
                        )),
                )
        } else {
            return None;
        };
        Some(
            reach::dialog("schedule-dialog", "Reminder options")
                .bg(hsla(0., 0., 0., 0.34))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(85.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.reminders.schedule.close_sheet();
                        window.focus(&this.reminders.focus, cx);
                        cx.notify();
                    }),
                )
                .child(panel)
                .into_any_element(),
        )
    }
}

fn occurs_on(event: &crate::calendar_model::CalendarOccurrence, day: CivilDate) -> bool {
    let span = &event.rendered;
    span.local_date <= day
        && (span.local_end_date > day
            || (span.local_end_date == day
                && (span.local_date == day || span.local_end_minute > 0)))
}
