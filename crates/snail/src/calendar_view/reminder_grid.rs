//! Reminder layers shared by Month and the time grids (C4.9).
use super::*;
use crate::style::px;

pub(super) type ReminderDays<'a> =
    HashMap<CivilDate, Vec<(&'a Reminder, snail_core::reminders::Due)>>;

pub(super) fn reminder_end_minute(item: &Reminder, minute: u16) -> u16 {
    (u32::from(minute) + item.duration_minutes.unwrap_or(15).clamp(5, 1440)).min(1440) as u16
}

impl CalendarWorkspace {
    pub(super) fn grid_reminders(&self, shown: bool) -> ReminderDays<'_> {
        let mut days: ReminderDays<'_> = HashMap::new();
        if shown && let Some(load) = &self.load {
            for item in &load.reminders {
                if item.is_done() {
                    continue;
                }
                if let Some(due) = &item.due {
                    let due = due.in_zone(&self.local_timezone);
                    days.entry(CivilDate::from_naive(due.date))
                        .or_default()
                        .push((item, due));
                }
            }
            for items in days.values_mut() {
                items.sort_by_key(|(item, due)| (due.minute, item.priority, item.sort_order));
            }
        }
        days
    }

    pub(super) fn show_day_reminders(
        &mut self,
        date: CivilDate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(end) = date.to_naive().succ_opt() {
            self.show_reminders(
                snail_core::store::ReminderList::Between(date.to_naive(), end),
                window,
                cx,
            );
        }
    }

    pub(super) fn reminder_chip(
        &self,
        item: &Reminder,
        minute: Option<u16>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let id = item.id;
        div()
            .id(("grid-reminder-chip", id as u64))
            .named(read_out::reminder(item, minute, self.project_name(item)))
            .mt_1()
            .h(px(20.))
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(palette.radii.label))
            .border_1()
            .border_color(style::color(palette.colors.personal))
            .bg(style::color(palette.colors.personal_tint))
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_press(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.open_reminder_editor(id, window, cx);
            }))
            .when_some(minute, |this, minute| {
                this.child(style::text(
                    format!("{:02}:{:02}", minute / 60, minute % 60),
                    TextRole::EventTime,
                    cx,
                ))
            })
            .child(style::text(format!("□ {}", item.title), TextRole::EventNotes, cx).truncate())
            .into_any_element()
    }

    pub(super) fn timed_reminder(
        &self,
        item: &Reminder,
        minute: u16,
        left: f32,
        width: f32,
        top: f32,
        height: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let id = item.id;
        div()
            .id(("grid-timed-reminder", id as u64))
            .named(read_out::reminder(
                item,
                item.due.as_ref().and_then(|due| due.minute),
                self.project_name(item),
            ))
            .absolute()
            .top(px(top))
            .left(relative(left))
            .w(relative(width))
            .h(px(height.max(16.0)))
            .overflow_hidden()
            .px_1()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(palette.radii.label))
            .border_1()
            .border_color(style::color(palette.colors.personal))
            .bg(style::color(palette.colors.personal_tint))
            .cursor_pointer()
            .on_press(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.open_reminder_editor(id, window, cx);
            }))
            .child(style::text(
                format!("{:02}:{:02}", minute / 60, minute % 60),
                TextRole::EventTime,
                cx,
            ))
            .child(style::text(format!("□ {}", item.title), TextRole::EventNotes, cx).truncate())
            .into_any_element()
    }
}
