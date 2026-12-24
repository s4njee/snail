//! The day as a single, compressed planning line, with a tray for work not yet placed.

use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn};
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::store::{Reminder, TimelineTray};
use snail_ui::calendar::{CivilDate, Interval, timeline as layout};
use snail_ui::text::TextRole;

use super::read_out;
use super::{
    CalendarOccurrence, CalendarWorkspace, calendar_color, calendar_tint, event_accent, event_tint,
};
use crate::style;

mod actions;

const TOP: f32 = 34.0;
const GUTTER: f32 = 83.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ItemKey {
    Event(i64, i64),
    Reminder(i64),
}

#[derive(Clone, Copy)]
struct Drag {
    item: ItemKey,
    resize: bool,
    start: i32,
    end: i32,
}

struct EventMotion {
    id: i64,
    occurrence: i64,
    start_utc: i64,
    end_utc: i64,
    title: String,
    resize: bool,
}

pub(super) struct TimelineState {
    focus: FocusHandle,
    scroll: ScrollHandle,
    selected: Option<ItemKey>,
    collapsed: [bool; 4],
    tray: TimelineTray,
    day: Option<CivilDate>,
    add_at: Option<i32>,
    block: Option<i64>,
    motion: Option<EventMotion>,
    planner: Option<actions::Planner>,
}

impl TimelineState {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            selected: None,
            collapsed: [false; 4],
            tray: TimelineTray::default(),
            day: None,
            add_at: None,
            block: None,
            motion: None,
            planner: None,
        }
    }

    pub(super) fn reset_selection(&mut self) {
        self.selected = None;
        self.scroll = ScrollHandle::new();
        self.add_at = None;
        self.block = None;
        self.motion = None;
        self.planner = None;
    }

    pub(super) fn find_in_tray(&self, id: i64) -> Option<&Reminder> {
        self.groups()
            .into_iter()
            .flatten()
            .find(|item| item.id == id)
    }

    fn groups(&self) -> [&[Reminder]; 3] {
        [&self.tray.unscheduled, &self.tray.overdue, &self.tray.inbox]
    }

    pub(super) fn set_tray(&mut self, day: CivilDate, tray: TimelineTray) {
        self.day = Some(day);
        self.tray = tray;
    }
}

impl CalendarWorkspace {
    fn timeline_layout(&self) -> layout::Timeline<ItemKey> {
        let mut intervals: Vec<_> = self
            .occurrences()
            .iter()
            .filter_map(|event| {
                let minutes = event_minutes(event, self.focused)?;
                Some(Interval {
                    id: ItemKey::Event(event.event_id, event.occurrence_start_utc),
                    start: i64::from(minutes.start),
                    end: i64::from(minutes.end),
                })
            })
            .collect();
        if let Some(load) = &self.load {
            intervals.extend(load.reminders.iter().filter_map(|item| {
                let due = item.due.as_ref()?.in_zone(&self.local_timezone);
                if due.date != self.focused.to_naive() {
                    return None;
                }
                let start = i32::from(due.minute?);
                Some(Interval {
                    id: ItemKey::Reminder(item.id),
                    start: i64::from(start),
                    end: i64::from(start + reminder_minutes(item)),
                })
            }));
        }
        layout::Timeline::with_now(
            &intervals,
            i32::from(self.prefs.timeline_start)..i32::from(self.prefs.timeline_end),
            (self.focused == self.today).then_some(self.now_minute as i32),
        )
    }

    fn timeline_item(&self, id: i64) -> Option<&Reminder> {
        self.load
            .as_ref()
            .and_then(|load| load.reminders.iter().find(|item| item.id == id))
            .or_else(|| self.timeline.find_in_tray(id))
    }

    pub(super) fn timeline_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let date = self.focused;
        let line = Arc::new(self.timeline_layout());
        let all_day: Vec<_> = self
            .occurrences()
            .iter()
            .filter(|event| {
                event.rendered.all_day
                    && event.rendered.local_date <= date
                    && event.rendered.local_end_date > date
            })
            .collect();
        let event_count = all_day.len()
            + line
                .nodes
                .iter()
                .filter(|node| matches!(node.id, ItemKey::Event(..)))
                .count();
        let reminder_count = line.nodes.len() + all_day.len() - event_count;
        let free = duration_text(line.free_minutes());
        let mut surface = div()
            .relative()
            .min_w_0()
            .w_full()
            .h(px(TOP + line.height() + 42.0))
            .child(
                div()
                    .absolute()
                    .left(px(GUTTER - 10.0))
                    .top(px(TOP))
                    .h(px(line.height()))
                    .w(px(1.0))
                    .bg(style::color(palette.colors.border_strong)),
            );
        if self.prefs.timeline_anchors {
            for (minute, title) in [
                (line.wake.start, "Start of day"),
                (line.wake.end, "End of day"),
            ] {
                surface = surface.child(
                    div()
                        .absolute()
                        .top(px(TOP + line.y_at(minute) - 21.0))
                        .left(px(10.0))
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().w(px(GUTTER - 17.0)).child(style::text(
                            clock(minute),
                            TextRole::EventTime,
                            cx,
                        )))
                        .child(style::text(
                            format!("○  {}", tr(title)),
                            TextRole::WeekdayLabel,
                            cx,
                        )),
                );
            }
        }
        for gap in line.gaps.iter().filter(|gap| gap.end - gap.start >= 15) {
            let start = gap.start;
            let top = TOP + line.y_at(start);
            let height = line.y_at(gap.end) - line.y_at(start);
            surface = surface.child(
                div()
                    .absolute()
                    .top(px(top))
                    .left(px(GUTTER))
                    .right(px(16.0))
                    .h(px(height))
                    .flex()
                    .items_center()
                    .gap_3()
                    .pl_3()
                    .child(style::text(
                        tr!("{time} free", time = duration_text(gap.end - gap.start)),
                        TextRole::TimelineBody,
                        cx,
                    ))
                    .child(self.timeline_button(
                        ("timeline-add-gap", start as usize),
                        "+",
                        move |this, _, _, cx| {
                            this.timeline.add_at = Some(start);
                            cx.notify();
                        },
                        cx,
                    )),
            );
        }
        for node in &line.nodes {
            if let Some(element) = self.timeline_node(node, cx) {
                surface = surface.child(element);
            }
        }
        let now = self.now_minute as i32;
        if date == self.today {
            surface = surface.child(
                div()
                    .absolute()
                    .top(px(TOP + line.y_at(now) - 7.0))
                    .left(px(8.0))
                    .right(px(15.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(GUTTER - 15.0))
                            .bg(style::color(palette.colors.canvas))
                            .child(style::text(
                                tr!("Now {time}", time = clock(now)),
                                TextRole::EventTime,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .h(px(1.0))
                            .flex_1()
                            .bg(style::color(palette.colors.accent)),
                    ),
            );
        }
        let drop_layout = line.clone();
        div()
            .id("timeline-planner")
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.timeline.focus)
            .capture_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    this.timeline_key(ev, window, cx)
                }),
            )
            .child(self.header(56.0, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_5()
                    .pb_2()
                    .child(style::text(
                        tr!(
                            "{events} · {reminders} · {time} free",
                            events = trn!(event_count, "{count} event", "{count} events"),
                            reminders =
                                trn!(reminder_count, "{count} reminder", "{count} reminders"),
                            time = free
                        ),
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .child(div().flex_1())
                    .when(
                        self.timeline
                            .planner
                            .as_ref()
                            .is_some_and(|plan| plan.placing),
                        |row| {
                            row.child(self.timeline_button(
                                "start-planned-day",
                                "Start day",
                                |this, _, _, cx| {
                                    this.timeline.planner = None;
                                    cx.notify();
                                },
                                cx,
                            ))
                        },
                    )
                    .when(
                        self.prefs.plan_my_day
                            && date == self.today
                            && self.timeline.planner.is_none(),
                        |row| {
                            row.child(self.timeline_button(
                                "timeline-plan-day",
                                "Plan my day",
                                |this, _, window, cx| this.open_day_plan(window, cx),
                                cx,
                            ))
                        },
                    ),
            )
            .when(!all_day.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .px_5()
                        .pb_3()
                        .child(style::text("All day", TextRole::EventTime, cx))
                        .children(
                            all_day
                                .iter()
                                .map(|event| self.event_chip(event, TextRole::TimelineBody, cx)),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .border_t_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .child(
                        div()
                            .id("timeline-scroll")
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.timeline.scroll)
                            .drag_over::<Drag>(move |div, _, _, _| {
                                div.bg(style::color(palette.colors.accent_tint))
                            })
                            .on_drop(cx.listener(move |this, drag: &Drag, window, cx| {
                                let scroll = &this.timeline.scroll;
                                let y = style::units(
                                    window.mouse_position().y
                                        - scroll.bounds().top()
                                        - scroll.offset().y,
                                ) - TOP;
                                let target = drop_layout.minute_at(y);
                                this.drop_timeline_item(*drag, target, window, cx);
                            }))
                            .child(surface),
                    )
                    .child(self.timeline_tray(cx)),
            )
            .into_any_element()
    }

    fn timeline_node(
        &self,
        node: &layout::Node<ItemKey>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = style::palette(cx);
        let (title, name, accent, tint, icon, done, writable) = match node.id {
            ItemKey::Event(id, at) => {
                let event = self
                    .occurrences()
                    .iter()
                    .find(|event| event.event_id == id && event.occurrence_start_utc == at)?;
                (
                    event.title.clone(),
                    read_out::event(event),
                    event_accent(event, palette),
                    event_tint(event, palette),
                    "●",
                    false,
                    !self.calendar_read_only(event.calendar_id),
                )
            }
            ItemKey::Reminder(id) => {
                let item = self.timeline_item(id)?;
                let swatch = item
                    .project_id
                    .map_or(1, |id| self.timeline_project_swatch(id));
                (
                    item.title.clone(),
                    read_out::reminder(
                        item,
                        u16::try_from(node.minutes.start).ok(),
                        self.project_name(item),
                    ),
                    calendar_color(swatch, palette),
                    calendar_tint(swatch, palette),
                    if item.is_done() { "✓" } else { "□" },
                    item.is_done(),
                    !item.is_done(),
                )
            }
        };
        let key = node.id;
        let index = match key {
            ItemKey::Reminder(id) => format!("r{id}"),
            ItemKey::Event(id, at) => format!("e{id}-{at}"),
        };
        let now = self.now_minute as i32;
        let current = self.focused == self.today && node.minutes.contains(&now) && !done;
        let past_due = matches!(key, ItemKey::Reminder(_))
            && self.focused == self.today
            && now >= node.minutes.end
            && !done;
        let progress = ((now - node.minutes.start) as f32
            / (node.minutes.end - node.minutes.start) as f32)
            .clamp(0., 1.);
        let drag = Drag {
            item: key,
            resize: false,
            start: node.minutes.start,
            end: node.minutes.end,
        };
        let resize = Drag {
            resize: true,
            ..drag
        };
        let selection = self.timeline.selected == Some(key);
        let block = if self.timeline.day == Some(self.focused) {
            match key {
                ItemKey::Reminder(id) => self.timeline_item(id).and_then(|item| {
                    self.timeline.tray.blocks.iter().find(|link| {
                        link.reminder_id == id && link.occurrence == item.recurrence.index
                    })
                }),
                ItemKey::Event(id, _) => self
                    .timeline
                    .tray
                    .blocks
                    .iter()
                    .find(|link| link.event_id == id),
            }
            .cloned()
        } else {
            None
        };
        Some(
            div()
                .absolute()
                .top(px(TOP + node.top))
                .left(px(GUTTER))
                .right(px(14.0))
                .h(px(node.height))
                .when(node.left == 0., |this| {
                    this.child(
                        div()
                            .absolute()
                            .left(px(-14.0))
                            .top(px(11.0))
                            .size(px(8.0))
                            .rounded(px(4.0))
                            .bg(accent),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("timeline-node-{index}")))
                        .absolute()
                        .left(relative(node.left))
                        .w(relative(node.width))
                        .h_full()
                        .pr_1()
                        .child(
                            div()
                                .id("timeline-card")
                                .named(name)
                                .chosen(selection)
                                .relative()
                                .size_full()
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .rounded(px(palette.radii.card))
                                .border_1()
                                .border_color(if selection {
                                    style::color(palette.colors.accent)
                                } else {
                                    accent.opacity(0.45)
                                })
                                .bg(tint)
                                .on_press(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        this.select_timeline(key, window, cx);
                                        if event.click_count() > 1 || event.is_keyboard() {
                                            this.open_timeline_item(key, window, cx);
                                        }
                                    },
                                ))
                                .when(writable, |this| {
                                    this.cursor_move().on_drag(drag, |drag, _, _, cx| {
                                        cx.new(|_| DragPreview(*drag))
                                    })
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .px_2()
                                        .pt_1()
                                        .min_w_0()
                                        .child(div().text_color(accent).child(icon))
                                        .child(style::text(
                                            clock(node.minutes.start),
                                            TextRole::EventTime,
                                            cx,
                                        ))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .when(done, |d| d.line_through().opacity(0.65))
                                                .child(
                                                    style::text(title, TextRole::EventTitle, cx)
                                                        .truncate(),
                                                ),
                                        )
                                        .child(style::text(
                                            crate::quick_add::duration_label(
                                                (node.minutes.end - node.minutes.start) as u32,
                                            ),
                                            TextRole::EventTime,
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap_2()
                                        .px_2()
                                        .min_w_0()
                                        .when(current, |this| {
                                            this.child(style::text(
                                                tr!(
                                                    "{time} left",
                                                    time = duration_text(node.minutes.end - now)
                                                ),
                                                TextRole::EventTime,
                                                cx,
                                            ))
                                        })
                                        .when(past_due, |this| {
                                            this.child(style::text(
                                                "Did you do this?",
                                                TextRole::SidebarCount,
                                                cx,
                                            ))
                                        })
                                        .when_some(
                                            match key {
                                                ItemKey::Reminder(id) if !done => Some(id),
                                                _ => None,
                                            },
                                            |this, id| {
                                                this.child(self.timeline_button(
                                                    ("finish-line-reminder", id as u64),
                                                    "Done",
                                                    move |this, _, _, cx| {
                                                        this.toggle_reminder(id, cx)
                                                    },
                                                    cx,
                                                ))
                                                .when(block.is_none(), |this| {
                                                    this.child(self.timeline_button(
                                                        ("block-line-reminder", id as u64),
                                                        "Block time…",
                                                        move |this, _, _, cx| {
                                                            this.timeline.block = Some(id);
                                                            cx.notify();
                                                        },
                                                        cx,
                                                    ))
                                                })
                                            },
                                        )
                                        .when_some(block, |this, link| {
                                            this.child(self.timeline_button(
                                                SharedString::from(format!(
                                                    "timeline-block-link-{index}"
                                                )),
                                                if matches!(key, ItemKey::Event(..)) {
                                                    "Linked reminder"
                                                } else {
                                                    "Open busy event"
                                                },
                                                move |this, _, window, cx| match key {
                                                    ItemKey::Event(..) => {
                                                        this.open_reminder_editor(
                                                            link.reminder_id,
                                                            window,
                                                            cx,
                                                        )
                                                    }
                                                    ItemKey::Reminder(_) => this.open_event(
                                                        link.event_id,
                                                        link.start_utc,
                                                        window,
                                                        cx,
                                                    ),
                                                },
                                                cx,
                                            ))
                                        })
                                        .when_some(
                                            match key {
                                                ItemKey::Event(id, at) => self
                                                    .occurrences()
                                                    .iter()
                                                    .find(|event| {
                                                        event.event_id == id
                                                            && event.occurrence_start_utc == at
                                                    })
                                                    .and_then(|e| e.meeting.as_ref())
                                                    .cloned(),
                                                _ => None,
                                            },
                                            |this, meeting| {
                                                let url = meeting.url;
                                                this.child(self.timeline_button(
                                                    SharedString::from(format!("join-{index}")),
                                                    tr!(
                                                        "Join {service}",
                                                        service = meeting.service
                                                    ),
                                                    move |_, _, _, cx| cx.open_url(&url),
                                                    cx,
                                                ))
                                            },
                                        ),
                                )
                                .when(current, |this| {
                                    this.child(
                                        div()
                                            .absolute()
                                            .bottom(px(5.0))
                                            .left_0()
                                            .h(px(2.0))
                                            .w(relative(progress))
                                            .bg(accent),
                                    )
                                })
                                .when(writable, |this| {
                                    this.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "timeline-resize-{index}"
                                            )))
                                            .absolute()
                                            .bottom_0()
                                            .left_0()
                                            .right_0()
                                            .h(px(6.0))
                                            .cursor_row_resize()
                                            .on_drag(resize, |drag, _, _, cx| {
                                                cx.new(|_| DragPreview(*drag))
                                            }),
                                    )
                                }),
                        ),
                )
                .into_any_element(),
        )
    }

    fn timeline_tray(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let groups = self.timeline.groups();
        div()
            .id("timeline-tray")
            .w(px(256.0))
            .min_w(px(188.0))
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(style::color(palette.colors.border_soft))
            .bg(style::color(palette.colors.card))
            .drag_over::<Drag>(move |div, _, _, _| div.bg(style::color(palette.colors.accent_tint)))
            .on_drop(cx.listener(|this, drag: &Drag, _, cx| {
                if let ItemKey::Reminder(id) = drag.item {
                    this.place_timeline_items(vec![id], None, None, "Moved to the day tray", cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_4()
                    .py_3()
                    .child(style::text("Day tray", TextRole::ListHeaderTitle, cx))
                    .child(div().flex_1())
                    .child(self.timeline_button(
                        "add-to-day-tray",
                        "+",
                        |this, _, _, cx| this.add_timeline_reminder(None, cx),
                        cx,
                    )),
            )
            .child(
                div()
                    .id("timeline-tray-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .pb_3()
                    .children(
                        ["Unscheduled", "Overdue", "Inbox"]
                            .into_iter()
                            .enumerate()
                            .map(|(ix, name)| {
                                let items = if self.timeline.day == Some(self.focused) {
                                    groups[ix]
                                } else {
                                    &[]
                                };
                                let collapsed = self.timeline.collapsed[ix];
                                div()
                                    .flex()
                                    .flex_col()
                                    .mb_3()
                                    .gap_1()
                                    .child(self.timeline_button(
                                        ("timeline-tray-group", ix),
                                        format!(
                                            "{} {}  {}",
                                            if collapsed { "▸" } else { "▾" },
                                            tr(name),
                                            items.len()
                                        ),
                                        move |this, _, _, cx| {
                                            this.timeline.collapsed[ix] =
                                                !this.timeline.collapsed[ix];
                                            cx.notify();
                                        },
                                        cx,
                                    ))
                                    .when(!collapsed, |this| {
                                        this.when(items.is_empty(), |this| {
                                            this.child(style::text(
                                                "Nothing here",
                                                TextRole::SidebarCount,
                                                cx,
                                            ))
                                        })
                                        .children(
                                            items
                                                .iter()
                                                .map(|item| self.timeline_tray_item(item, cx)),
                                        )
                                    })
                            }),
                    )
                    .when(
                        self.focused == self.today
                            && self.prefs.timeline_mail
                            && crate::settings::mail_by_month(cx),
                        |this| this.child(self.timeline_reply_mail(cx)),
                    ),
            )
            .child(div().px_4().py_2().child(style::text(
                "Drag onto the line, or select and press S.",
                TextRole::SidebarCount,
                cx,
            )))
            .into_any_element()
    }

    fn timeline_reply_mail(&self, cx: &mut Context<Self>) -> AnyElement {
        let collapsed = self.timeline.collapsed[3];
        let messages = if self.timeline.day == Some(self.focused) {
            self.timeline.tray.mail.as_slice()
        } else {
            &[]
        };
        let zone = self.local_timezone.clone();
        let day = self.focused.to_naive();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.timeline_button(
                "timeline-mail-toggle",
                format!(
                    "{} {}  {}",
                    if collapsed { "▸" } else { "▾" },
                    tr("Mail to answer"),
                    messages.len()
                ),
                |this, _, _, cx| {
                    this.timeline.collapsed[3] = !this.timeline.collapsed[3];
                    cx.notify();
                },
                cx,
            ))
            .when(!collapsed, |this| {
                this.when(messages.is_empty(), |this| {
                    this.child(style::text("Nothing here", TextRole::SidebarCount, cx))
                })
                .children(messages.iter().map(|message| {
                    let id = message.id;
                    let title = tr!(
                        "Reply to {who}",
                        who = message.sender.as_deref().unwrap_or(&message.subject)
                    );
                    let key = message.message_key.clone();
                    let zone = zone.clone();
                    let subject = message.subject.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .child(
                            self.timeline_button(
                                ("timeline-mail-open", id as u64),
                                message.subject.clone(),
                                move |_, _, _, cx| cx.emit(super::CalendarRequest::OpenMessage(id)),
                                cx,
                            )
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden(),
                        )
                        .child(
                            self.timeline_button(
                                ("timeline-mail-plan", id as u64),
                                "Plan reply…",
                                move |_, _, _, cx| {
                                    cx.emit(super::CalendarRequest::QuickAdd(
                                        crate::quick_add::QuickAddContext {
                                            prefill: format!("{title} "),
                                            source_title: Some(title.clone()),
                                            timezone: Some(zone.clone()),
                                            due: Some(snail_core::reminders::Due::on(day)),
                                            message_id: Some(id),
                                            message_key: key.clone(),
                                            link_label: Some(format!("✉ {subject}")),
                                            ..Default::default()
                                        },
                                    ));
                                },
                                cx,
                            )
                            .flex_none(),
                        )
                }))
            })
            .into_any_element()
    }

    fn timeline_tray_item(&self, item: &Reminder, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let key = ItemKey::Reminder(item.id);
        let drag = Drag {
            item: key,
            resize: false,
            start: 0,
            end: reminder_minutes(item),
        };
        div()
            .id(("timeline-tray-item", item.id as u64))
            .named(read_out::reminder(item, None, self.project_name(item)))
            .px_2()
            .py_2()
            .flex()
            .gap_2()
            .items_center()
            .rounded(px(palette.radii.label))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .when(self.timeline.selected == Some(key), |this| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .cursor_move()
            .on_drag(drag, |drag, _, _, cx| cx.new(|_| DragPreview(*drag)))
            .on_press(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.select_timeline(key, window, cx);
                if event.click_count() > 1 || event.is_keyboard() {
                    this.open_timeline_item(key, window, cx);
                }
            }))
            .child(div().flex_1().min_w_0().child(
                style::text(format!("□ {}", item.title), TextRole::TimelineBody, cx).truncate(),
            ))
            .child(style::text(
                crate::quick_add::duration_label(reminder_minutes(item) as u32),
                TextRole::EventTime,
                cx,
            ))
            .into_any_element()
    }

    fn timeline_button(
        &self,
        id: impl Into<ElementId>,
        label: impl crate::style::Words,
        click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        div()
            .id(id)
            .px_2()
            .min_h(px(18.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .rounded(px(palette.radii.label))
            .hover(|div| div.bg(style::color(palette.colors.accent_tint)))
            .on_press(cx.listener(move |this, event, window, cx| {
                cx.stop_propagation();
                click(this, event, window, cx);
            }))
            .child(style::text(label, TextRole::SidebarItem, cx))
    }
}

struct DragPreview(Drag);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div()
            .px_3()
            .py_2()
            .bg(style::color(palette.colors.card))
            .rounded(px(palette.radii.label))
            .child(style::text(
                if self.0.resize {
                    "Resize block"
                } else {
                    "Place on timeline"
                },
                TextRole::ButtonLabel,
                cx,
            ))
    }
}

fn reminder_minutes(item: &Reminder) -> i32 {
    item.duration_minutes
        .unwrap_or(layout::DEFAULT_DURATION as u32)
        .clamp(1, 1440) as i32
}

fn clock(minute: i32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn duration_text(minutes: i32) -> String {
    match (minutes.max(0) / 60, minutes.max(0) % 60) {
        (0, mins) => tr!("{mins} min", mins = mins),
        (hours, 0) => format!("{hours} h"),
        (hours, mins) => format!("{hours} h {mins:02}"),
    }
}

fn event_minutes(event: &CalendarOccurrence, day: CivilDate) -> Option<std::ops::Range<i32>> {
    let time = &event.rendered;
    if time.all_day || time.local_date > day || time.local_end_date < day {
        return None;
    }
    let start = if time.local_date == day {
        i32::from(time.local_start_minute)
    } else {
        0
    };
    let end = if time.local_end_date == day {
        i32::from(time.local_end_minute)
    } else {
        layout::DAY
    };
    if start < end {
        Some(start..end)
    } else if time.local_date == day && event.occurrence_end_utc > event.occurrence_start_utc {
        let elapsed = ((event.occurrence_end_utc - event.occurrence_start_utc) / 60)
            .clamp(1, i64::from(layout::DAY)) as i32;
        Some(start..(start + elapsed).min(layout::DAY))
    } else {
        None
    }
}
