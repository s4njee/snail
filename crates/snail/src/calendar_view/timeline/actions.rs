use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::collections::BTreeSet;

use chrono::{Days, Utc};
use snail_core::calendar::EventEditScope;
use snail_core::reminders::Due;
use snail_ui::calendar::CalendarView;

use super::*;
use crate::quick_add::QuickAddContext;

pub(super) struct Planner {
    selected: BTreeSet<i64>,
    pub(super) placing: bool,
}

impl CalendarWorkspace {
    pub fn open_notified_day_plan(
        &mut self,
        day: chrono::NaiveDate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_view(CalendarView::Timeline, cx);
        self.go_to_date(self.today, cx);
        if day == self.today.to_naive() {
            self.open_day_plan(window, cx);
        }
    }

    pub(in crate::calendar_view) fn reload_timeline_tray(
        &mut self,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.view != CalendarView::Timeline {
            return;
        }
        let store = self.model.store().clone();
        let focused = self.focused;
        let today = self.today.to_naive();
        let zone = self.local_timezone.clone();
        let show_mail =
            focused == self.today && self.prefs.timeline_mail && crate::settings::mail_by_month(cx);
        let task = cx.background_executor().spawn_guarded(async move {
            let mut tray = store.timeline_tray(focused.to_naive(), today, &zone)?;
            if show_mail {
                tray.mail = store.timeline_mail(today, &zone)?;
            }
            Ok::<_, anyhow::Error>(tray)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation
                    || this.view != CalendarView::Timeline
                    || this.focused != focused
                {
                    return;
                }
                match result {
                    Ok(tray) => this.timeline.set_tray(focused, tray),
                    Err(error) => log::warn!("could not load day tray: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn select_timeline(
        &mut self,
        key: ItemKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.timeline.selected = Some(key);
        self.keys.selected = match key {
            ItemKey::Event(id, at) => Some((id, at)),
            _ => None,
        };
        window.focus(&self.timeline.focus, cx);
        cx.notify();
    }

    pub(super) fn open_timeline_item(
        &mut self,
        key: ItemKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match key {
            ItemKey::Reminder(id) => self.open_reminder_editor(id, window, cx),
            ItemKey::Event(id, at) => self.open_existing_editor(id, at, window, cx),
        }
    }

    pub(super) fn timeline_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_editor() || self.sheet.is_some() {
            return;
        }
        let key = &event.keystroke;
        if key.modifiers.alt
            || key.modifiers.control
            || key.modifiers.platform
            || key.modifiers.shift
        {
            return;
        }
        let selection = self.timeline.selected;
        match (key.key.as_str(), selection) {
            ("s", Some(ItemKey::Reminder(id))) => {
                let Some(item) = self.timeline.find_in_tray(id) else {
                    return;
                };
                let layout = self.timeline_layout();
                let not_before = if self.focused == self.today {
                    self.now_minute as i32
                } else {
                    layout.wake.start
                };
                if let Some(at) = layout.first_fit(not_before, reminder_minutes(item)) {
                    self.place_timeline_items(
                        vec![id],
                        Some(at),
                        None,
                        "Placed in the next free gap",
                        cx,
                    );
                    let mut scroll = self.timeline.scroll.offset();
                    scroll.y = px(-(layout.y_at(at) - 35.).max(0.));
                    self.timeline.scroll.set_offset(scroll);
                } else {
                    self.notice = Some(
                        tr("No remaining gap fits. Drag it to a time, or plan another day.").into(),
                    );
                    cx.notify();
                }
            }
            ("enter", Some(key)) => self.open_timeline_item(key, window, cx),
            ("space", Some(ItemKey::Reminder(id))) => self.toggle_reminder(id, cx),
            ("up" | "down", _) => {
                let nodes = self.timeline_layout();
                let order: Vec<_> = nodes
                    .nodes
                    .iter()
                    .map(|node| node.id)
                    .chain(
                        self.timeline
                            .groups()
                            .iter()
                            .enumerate()
                            .filter(|(idx, _)| !self.timeline.collapsed[*idx])
                            .flat_map(|(_, items)| {
                                items.iter().map(|item| ItemKey::Reminder(item.id))
                            }),
                    )
                    .collect();
                if order.is_empty() {
                    return;
                }
                let backwards = key.key == "up";
                let index = selection.and_then(|key| order.iter().position(|next| *next == key));
                let index = match (index, backwards) {
                    (Some(index), true) => index.saturating_sub(1),
                    (Some(index), false) => (index + 1).min(order.len() - 1),
                    (None, true) => order.len() - 1,
                    (None, false) => 0,
                };
                self.select_timeline(order[index], window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn place_timeline_items(
        &mut self,
        ids: Vec<i64>,
        minute: Option<i32>,
        duration: Option<u32>,
        title: &'static str,
        cx: &mut Context<Self>,
    ) {
        let store = self.model.store().clone();
        let day = self.focused.to_naive();
        let zone = self.local_timezone.clone();
        let minute = minute.map(|at| at.clamp(0, layout::DAY - layout::SNAP) as u16);
        let task = cx.background_executor().spawn_guarded(async move {
            store.place_timeline_reminders(&ids, day, minute, &zone, duration)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(snapshot) => this.offer_undo(tr(title).into(), snapshot, cx),
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn drop_timeline_item(
        &mut self,
        drag: Drag,
        target: i32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = if drag.resize {
            drag.start
        } else {
            target.clamp(0, layout::DAY - layout::SNAP)
        };
        let length = (drag.end - drag.start).max(1);
        let end = if drag.resize {
            target
                .clamp(start + 1, layout::DAY)
                .max((start + layout::SNAP).min(layout::DAY))
        } else {
            start + length
        };
        if drag.resize && end == drag.end {
            return;
        }
        self.select_timeline(drag.item, window, cx);
        match drag.item {
            ItemKey::Reminder(id) => {
                let duration = drag.resize.then_some((end - start) as u32);
                let notice = if drag.resize {
                    "Changed reminder duration"
                } else {
                    "Placed on the timeline"
                };
                self.place_timeline_items(vec![id], Some(start), duration, notice, cx);
            }
            ItemKey::Event(id, at) => self.move_timeline_event(id, at, start, end, drag.resize, cx),
        }
    }

    fn move_timeline_event(
        &mut self,
        id: i64,
        at: i64,
        start: i32,
        end: i32,
        resize: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self
            .occurrences()
            .iter()
            .find(|event| event.event_id == id && event.occurrence_start_utc == at)
        else {
            return;
        };
        if self.calendar_read_only(source.calendar_id) {
            return;
        }
        let day = self.focused.to_naive();
        let zone = self.local_timezone.clone();
        let original_length = source.occurrence_end_utc - at;
        let to_utc = |minute: i32| {
            let date = day.checked_add_days(Days::new((minute / layout::DAY) as u64))?;
            Due::at(date, (minute % layout::DAY) as u16).instant(&zone)
        };
        let new_start = if resize { Some(at) } else { to_utc(start) };
        let new_end = if resize {
            to_utc(end)
        } else {
            new_start.map(|s| s + original_length.max(60))
        };
        let (Some(start_utc), Some(end_utc)) = (new_start, new_end) else {
            return;
        };
        if start_utc >= end_utc {
            return;
        }
        let motion = EventMotion {
            id,
            occurrence: at,
            start_utc,
            end_utc,
            title: source.title.clone(),
            resize,
        };
        if source.recurring {
            self.timeline.motion = Some(motion);
            cx.notify();
        } else {
            self.save_timeline_motion(motion, EventEditScope::This, cx);
        }
    }

    fn save_timeline_motion(
        &mut self,
        motion: EventMotion,
        scope: EventEditScope,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        let day = self.focused;
        let new_start = motion.start_utc;
        let task = cx.background_executor().spawn_guarded(async move {
            model.move_timeline_occurrence(
                motion.id,
                motion.occurrence,
                motion.start_utc,
                motion.end_utc,
                scope,
                Utc::now().timestamp(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(ids) => {
                    if this.focused == day
                        && let Some(id) = ids.last()
                    {
                        this.timeline.selected = Some(ItemKey::Event(*id, new_start));
                        this.keys.selected = Some((*id, new_start));
                    }
                    cx.emit(super::super::CalendarRequest::Sync);
                    this.request_load(cx);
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

    pub(super) fn add_timeline_reminder(&mut self, minute: Option<i32>, cx: &mut Context<Self>) {
        self.timeline.add_at = None;
        let day = self.focused.to_naive();
        let due = minute.map_or_else(
            || Due::on(day),
            |minute| Due {
                date: day,
                minute: Some(minute.min(layout::DAY - 1) as u16),
                tz: Some(self.local_timezone.clone()),
            },
        );
        cx.emit(super::super::CalendarRequest::QuickAdd(QuickAddContext {
            timezone: Some(self.local_timezone.clone()),
            due: Some(due),
            ..Default::default()
        }));
        cx.notify();
    }

    pub(crate) fn open_day_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.prefs.plan_my_day || self.timeline.planner.is_some() {
            return;
        }
        let store = self.model.store().clone();
        let today = self.today;
        let zone = self.local_timezone.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            if !store.claim_day_plan_open(today.to_naive())? {
                return Ok(None);
            }
            store
                .timeline_tray(today.to_naive(), today.to_naive(), &zone)
                .map(Some)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(Some(tray)) if today == this.today => {
                    this.set_view(CalendarView::Timeline, cx);
                    this.go_to_date(today, cx);
                    this.timeline.set_tray(today, tray);
                    this.timeline.planner = Some(Planner {
                        selected: BTreeSet::new(),
                        placing: false,
                    });
                    window.focus(&this.timeline.focus, cx);
                    cx.notify();
                }
                Ok(None) => {
                    this.notice = Some(tr("You’ve already opened today’s plan.").into());
                    cx.notify();
                }
                Ok(_) => {}
                Err(error) => {
                    this.notice = Some(words::error_text(&error));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn add_day_plan_choices(&mut self, cx: &mut Context<Self>) {
        if let Some(planner) = self.timeline.planner.as_mut() {
            let ids: Vec<_> = planner.selected.iter().copied().collect();
            planner.placing = true;
            if !ids.is_empty() {
                self.place_timeline_items(ids, None, None, "Added to today’s tray", cx);
            }
            cx.notify();
        }
    }

    pub(in crate::calendar_view) fn timeline_modal_open(&self) -> bool {
        self.timeline.add_at.is_some()
            || self.timeline.block.is_some()
            || self.timeline.motion.is_some()
            || self.timeline.planner.as_ref().is_some_and(|p| !p.placing)
    }

    pub(in crate::calendar_view) fn close_timeline_sheet(&mut self, cx: &mut Context<Self>) {
        self.timeline.add_at = None;
        self.timeline.block = None;
        self.timeline.motion = None;
        if self.timeline.planner.as_ref().is_some_and(|p| !p.placing) {
            self.timeline.planner = None;
        }
        cx.notify();
    }

    fn save_time_block(&mut self, id: i64, calendar: Option<i64>, cx: &mut Context<Self>) {
        self.timeline.block = None;
        let model = self.model.clone();
        let zone = self.local_timezone.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let now = Utc::now().timestamp();
            let calendar = match calendar {
                Some(id) => id,
                None => model
                    .ensure_standalone_calendar(now)?
                    .ok_or_else(|| anyhow::anyhow!("Choose a writable calendar."))?,
            };
            model.store().block_reminder_time(
                id,
                calendar,
                &zone,
                layout::DEFAULT_DURATION as u32,
                now,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.notice = Some(match result {
                    Ok(_) => tr("Time blocked on your calendar").into(),
                    Err(error) => words::error_text(&error),
                });
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(in crate::calendar_view) fn timeline_sheet(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = style::palette(cx);
        let card = |heading: &'static str, cx: &mut Context<Self>| {
            div()
                .w(px(440.0))
                .max_w(relative(0.90))
                .p_4()
                .rounded(px(palette.radii.card))
                .bg(style::color(palette.colors.card))
                .shadow_lg()
                .flex()
                .flex_col()
                .gap_3()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(style::text(heading, TextRole::ListHeaderTitle, cx))
        };
        let mut panel = if let Some(motion) = &self.timeline.motion {
            card(
                if motion.resize {
                    "Resize recurring event"
                } else {
                    "Move recurring event"
                },
                cx,
            )
            .child(style::text(
                motion.title.clone(),
                TextRole::TimelineBody,
                cx,
            ))
            .children(
                [
                    (EventEditScope::This, "This event"),
                    (EventEditScope::ThisAndFuture, "This and future events"),
                    (EventEditScope::All, "All events"),
                ]
                .into_iter()
                .map(|(scope, label)| {
                    self.timeline_button(
                        ("motion-event-scope", scope as usize),
                        label,
                        move |this, _, _, cx| {
                            if let Some(motion) = this.timeline.motion.take() {
                                this.save_timeline_motion(motion, scope, cx);
                            }
                            cx.notify();
                        },
                        cx,
                    )
                }),
            )
        } else if let Some(at) = self.timeline.add_at {
            card("Add to free time", cx)
                .child(style::text(clock(at), TextRole::ReadingMeta, cx))
                .child(self.timeline_button(
                    "new-gap-reminder",
                    "Add reminder",
                    move |this, _, _, cx| this.add_timeline_reminder(Some(at), cx),
                    cx,
                ))
                .child(self.timeline_button(
                    "new-gap-event",
                    "Add event",
                    move |this, _, window, cx| {
                        this.timeline.add_at = None;
                        this.open_new_editor(this.focused, at as u16, window, cx);
                    },
                    cx,
                ))
        } else if let Some(id) = self.timeline.block {
            let calendars: Vec<_> = self
                .load
                .as_ref()
                .into_iter()
                .flat_map(|load| load.calendars.iter())
                .filter(|calendar| !calendar.read_only)
                .collect();
            card("Block time on a calendar",cx)
                .child(style::text("Choose a calendar to create a busy event. Only your reminder’s title and time are copied.",TextRole::TimelineBody,cx))
                .when(calendars.is_empty(),|this|this.child(self.timeline_button("block-personal-calendar","Create busy event on Personal",move|this,_,_,cx|this.save_time_block(id,None,cx),cx)))
                .children(calendars.into_iter().map(|calendar|{
                    let calendar_id=calendar.id;
                    self.timeline_button(("block-on-calendar",calendar_id as u64),tr!("Create busy event on {calendar} · {account}", calendar = calendar.name, account = calendar.group),
                        move|this,_,_,cx|this.save_time_block(id,Some(calendar_id),cx),cx)
                }))
        } else if let Some(planner) = self.timeline.planner.as_ref().filter(|p| !p.placing) {
            let mut card = card("Plan my day", cx).child(style::text(
                "Choose what to bring into today’s tray. Then place it in the time you have.",
                TextRole::TimelineBody,
                cx,
            ));
            for (title, items) in [
                ("Overdue", &self.timeline.tray.overdue),
                ("Inbox", &self.timeline.tray.inbox),
            ] {
                card = card
                    .child(style::text(title, TextRole::WeekdayLabel, cx))
                    .child(
                        div()
                            .id(SharedString::from(format!("review-tray-{title}")))
                            .max_h(px(155.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .when(items.is_empty(), |this| {
                                this.child(style::text("Nothing here", TextRole::SidebarCount, cx))
                            })
                            .children(items.iter().map(|item| {
                                let id = item.id;
                                let checked = planner.selected.contains(&id);
                                self.timeline_button(
                                    ("day-plan-item", id as u64),
                                    format!("{}  {}", if checked { "☑" } else { "□" }, item.title),
                                    move |this, _, _, cx| {
                                        if let Some(plan) = this.timeline.planner.as_mut()
                                            && !plan.selected.remove(&id)
                                        {
                                            plan.selected.insert(id);
                                        }
                                        cx.notify();
                                    },
                                    cx,
                                )
                            })),
                    );
            }
            card.child(self.timeline_button(
                "review-day-choices",
                "Continue to placement",
                |this, _, _, cx| this.add_day_plan_choices(cx),
                cx,
            ))
        } else {
            return None;
        };
        let cancel = if self.timeline.planner.as_ref().is_some_and(|p| !p.placing) {
            "Skip for today"
        } else {
            "Cancel"
        };
        panel = panel.child(self.timeline_button(
            "cancel-timeline-sheet",
            cancel,
            |this, _, _, cx| this.close_timeline_sheet(cx),
            cx,
        ));
        Some(
            reach::dialog("timeline-dialog", "Timeline")
                .bg(hsla(0., 0., 0., 0.34))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(85.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_timeline_sheet(cx)),
                )
                .child(panel)
                .into_any_element(),
        )
    }
}

impl CalendarWorkspace {
    pub(super) fn timeline_project_swatch(&self, id: i64) -> u8 {
        self.reminder_project_swatch(id)
            .unwrap_or(id.rem_euclid(5) as u8)
    }
}
