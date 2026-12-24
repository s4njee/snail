//! Settings → Calendar (backlog-calendar C2.4, C2.5): first day of the week, week numbers,
//! working hours, a new event's length and alerts, declined events, the time zone and a second
//! time zone.

use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use chrono::Timelike;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_ui::tr;
use snail_ui::words::tr;

use snail_ui::text::TextRole;

use super::{SettingsWorkspace, toggle};
use crate::settings::{self, CalendarSettings, WeekStart};
use crate::style;

/// The zone fields, made the first time the pane is shown.
pub(super) struct ZoneInputs {
    timezone: Entity<InputState>,
    second: Entity<InputState>,
    summary_time: Entity<InputState>,
    summary_error: Option<String>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

const LENGTHS: [u32; 6] = [15, 30, 45, 60, 90, 120];
const TIMED_ALERTS: [(Option<i64>, &str); 7] = [
    (None, "None"),
    (Some(0), "At start"),
    (Some(5), "5 min"),
    (Some(10), "10 min"),
    (Some(15), "15 min"),
    (Some(30), "30 min"),
    (Some(60), "1 hour"),
];
const ALL_DAY_ALERTS: [(Option<i64>, &str); 3] = [
    (None, "None"),
    (Some(9 * 60), "On the day at 09:00"),
    (Some(-7 * 60), "The day before at 17:00"),
];

fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

impl SettingsWorkspace {
    pub(super) fn ensure_zone_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_reminder_exchange(window, cx);
        if self.zone_inputs.is_some() {
            return;
        }
        let prefs = settings::calendar(cx);
        let timezone = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Follow the system, or e.g. Europe/London"))
                .default_value(prefs.timezone.clone().unwrap_or_default())
        });
        let second = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("None, or e.g. America/New_York"))
                .default_value(prefs.second_timezone.clone().unwrap_or_default())
        });
        let mut subscriptions = Vec::new();
        for (input, second_zone) in [(&timezone, false), (&second, true)] {
            subscriptions.push(cx.subscribe(
                input,
                move |this: &mut Self, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        let value = input.read(cx).value().trim().to_string();
                        this.set_zone(second_zone, value, cx);
                    }
                },
            ));
        }
        let summary_time = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("08:00")
                .default_value(clock(prefs.morning_summary_minute.min(1439)))
        });
        subscriptions.push(cx.subscribe(
            &summary_time,
            |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let text = input.read(cx).value().trim().to_string();
                    let minute = chrono::NaiveTime::parse_from_str(&text, "%H:%M")
                        .ok()
                        .map(|time| (time.hour() * 60 + time.minute()) as u16);
                    if let Some(input) = this.zone_inputs.as_mut() {
                        input.summary_error = minute
                            .is_none()
                            .then(|| tr("Use a 24-hour time such as 08:00.").into());
                    }
                    if let Some(minute) = minute {
                        this.change_calendar(cx, |prefs| prefs.morning_summary_minute = minute);
                    }
                    cx.notify();
                }
            },
        ));
        self.zone_inputs = Some(ZoneInputs {
            timezone,
            second,
            summary_time,
            summary_error: None,
            error: None,
            _subscriptions: subscriptions,
        });
    }

    fn set_zone(&mut self, second: bool, value: String, cx: &mut Context<Self>) {
        let zone = (!value.is_empty()).then_some(value.clone());
        if let Some(zone) = &zone
            && zone.parse::<chrono_tz::Tz>().is_err()
        {
            if let Some(inputs) = &mut self.zone_inputs {
                inputs.error = Some(tr!("“{zone}” is not a time zone Snail knows.", zone = zone));
            }
            cx.notify();
            return;
        }
        if let Some(inputs) = &mut self.zone_inputs {
            inputs.error = None;
        }
        self.change_calendar(cx, |prefs| {
            if second {
                prefs.second_timezone = zone;
            } else {
                prefs.timezone = zone;
            }
        });
    }

    fn change_calendar(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut CalendarSettings),
    ) {
        let mut prefs = settings::calendar(cx);
        change(&mut prefs);
        settings::set_calendar(prefs, cx);
        cx.notify();
    }

    pub(super) fn calendar_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let prefs = settings::calendar(cx);
        let card = |title: &'static str, helper: &'static str, cx: &mut Context<Self>| {
            div()
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text(title, TextRole::EventTitle, cx))
                        .when(!helper.is_empty(), |this| {
                            this.child(style::text(helper, TextRole::ReadingMeta, cx))
                        }),
                )
        };
        let pill = |id: SharedString, label: String, selected: bool, cx: &mut Context<Self>| {
            div()
                .id(id)
                .chosen(selected)
                .h(px(28.0))
                .px_3()
                .flex()
                .items_center()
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
                .child(style::text(label, TextRole::ButtonLabel, cx))
        };
        let toggle_row = |id: &'static str,
                          title: &'static str,
                          helper: &'static str,
                          on: bool,
                          cx: &mut Context<Self>| {
            div()
                .id(id)
                .aria_toggled(on.into())
                .p_4()
                .flex()
                .items_center()
                .gap_4()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .cursor_pointer()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text(title, TextRole::EventTitle, cx))
                        .child(style::text(helper, TextRole::ReadingMeta, cx)),
                )
                .child(toggle(on, palette))
        };

        let week_start = card("First day of the week", "", cx).child(
            div().flex().gap_2().children(WeekStart::ALL.map(|day| {
                pill(
                    format!("week-start-{}", day.label()).into(),
                    tr(day.label()).into(),
                    prefs.week_start == day,
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.week_start = day)
                }))
            })),
        );

        let stepper = |id: &'static str, delta: i32, start: bool, cx: &mut Context<Self>| {
            pill(
                id.into(),
                if delta < 0 { "−".into() } else { "+".into() },
                false,
                cx,
            )
            .on_press(cx.listener(move |this, _, _, cx| {
                this.change_calendar(cx, |prefs| {
                    let step = |value: u16| (i32::from(value) + delta).clamp(0, 24 * 60) as u16;
                    if start {
                        prefs.work_start =
                            step(prefs.work_start).min(prefs.work_end.saturating_sub(30));
                    } else {
                        prefs.work_end = step(prefs.work_end).max(prefs.work_start + 30);
                    }
                })
            }))
        };
        let hours = card(
            "Working hours",
            "Week, 3-day and Day shade the hours outside them.",
            cx,
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(stepper("work-start-down", -30, true, cx))
                .child(style::text(
                    clock(prefs.work_start),
                    TextRole::EventTitle,
                    cx,
                ))
                .child(stepper("work-start-up", 30, true, cx))
                .child(
                    div()
                        .px_3()
                        .child(style::text("to", TextRole::ReadingMeta, cx)),
                )
                .child(stepper("work-end-down", -30, false, cx))
                .child(style::text(clock(prefs.work_end), TextRole::EventTitle, cx))
                .child(stepper("work-end-up", 30, false, cx)),
        );
        let timeline_stepper =
            |id: &'static str, delta: i32, start: bool, cx: &mut Context<Self>| {
                pill(
                    id.into(),
                    if delta < 0 { "−".into() } else { "+".into() },
                    false,
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.change_calendar(cx, |prefs| {
                        let step = |value: u16| (i32::from(value) + delta).clamp(0, 1440) as u16;
                        if start {
                            prefs.timeline_start = step(prefs.timeline_start)
                                .min(prefs.timeline_end.saturating_sub(30));
                        } else {
                            prefs.timeline_end =
                                step(prefs.timeline_end).max(prefs.timeline_start + 30);
                        }
                    })
                }))
            };
        let timeline_hours = card(
            "Timeline waking hours",
            "Free time counts only within these hours. Events outside them still appear.",
            cx,
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(timeline_stepper("timeline-start-down", -30, true, cx))
                .child(style::text(
                    clock(prefs.timeline_start),
                    TextRole::EventTitle,
                    cx,
                ))
                .child(timeline_stepper("timeline-start-up", 30, true, cx))
                .child(style::text("to", TextRole::ReadingMeta, cx))
                .child(timeline_stepper("timeline-end-down", -30, false, cx))
                .child(style::text(
                    clock(prefs.timeline_end),
                    TextRole::EventTitle,
                    cx,
                ))
                .child(timeline_stepper("timeline-end-up", 30, false, cx)),
        );

        let length =
            card("New events last", "", cx).child(div().flex().flex_wrap().gap_2().children(
                LENGTHS.map(|minutes| {
                    pill(
                        format!("event-length-{minutes}").into(),
                        if minutes < 60 || minutes % 60 != 0 {
                            tr!("{minutes} min", minutes = minutes)
                        } else {
                            format!("{} h", minutes / 60)
                        },
                        prefs.default_minutes == minutes,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.change_calendar(cx, |prefs| prefs.default_minutes = minutes)
                    }))
                }),
            ));

        let alerts = card(
            "Default alerts",
            "What a new event starts with. Each event can change its own.",
            cx,
        )
        .child(style::text(
            "Timed events, before the start",
            TextRole::ReadingMeta,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(TIMED_ALERTS.map(|(value, label)| {
                    pill(
                        format!("alert-timed-{label}").into(),
                        tr(label).into(),
                        prefs.timed_alert == value,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.change_calendar(cx, |prefs| prefs.timed_alert = value)
                    }))
                })),
        )
        .child(style::text("All-day events", TextRole::ReadingMeta, cx))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(ALL_DAY_ALERTS.map(|(value, label)| {
                    pill(
                        format!("alert-all-day-{label}").into(),
                        tr(label).into(),
                        prefs.all_day_alert == value,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.change_calendar(cx, |prefs| prefs.all_day_alert = value)
                    }))
                })),
        );

        let day_glance = card(
            "Notifications and the day at a glance",
            "These options are off by default.",
            cx,
        )
        .child(toggle_row(
            "morning-summary", "Morning summary",
            "Get today’s event and reminder counts. Click the notification to open Timeline.",
            prefs.morning_summary, cx,
        ).on_toggle(cx.listener(|this, _, _, cx| {
            this.change_calendar(cx, |prefs| prefs.morning_summary = !prefs.morning_summary);
        })))
        .when(prefs.morning_summary, |this| {
            this.when_some(self.zone_inputs.as_ref(), |this, input| {
                this.child(
                    div().px_4().pb_2().flex().flex_col().gap_2()
                        .child(style::text("Summary time in your calendar time zone", TextRole::ReadingMeta, cx))
                        .child(div().w(px(105.0)).child(reach::field(&input.summary_time).named("Time of the daily summary")))
                        .when_some(input.summary_error.clone(), |this, error| {
                            this.child(style::text(error, TextRole::ReadingMeta, cx)
                                .text_color(style::color(palette.colors.danger)))
                        })
                )
            })
        })
        .child(toggle_row(
            "next-up", "Next up in the titlebar",
            "Show the next timed event in the coming 45 days and count down its last 15 minutes.",
            prefs.next_up, cx,
        ).on_toggle(cx.listener(|this, _, _, cx| {
            this.change_calendar(cx, |prefs| prefs.next_up = !prefs.next_up);
        })))
        .child(toggle_row(
            "calendar-reminders-in-badge", "Count today’s reminders in the app badge",
            "Open reminders due today join mail and Feeds on platforms with an app badge.",
            prefs.reminders_in_badge, cx,
        ).on_toggle(cx.listener(|this, _, _, cx| {
            this.change_calendar(cx, |prefs| prefs.reminders_in_badge = !prefs.reminders_in_badge);
        })));

        let zones = self.zone_inputs.as_ref().map(|inputs| {
            let field = |name: &'static str, input: &Entity<InputState>| {
                div()
                    .h(px(34.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .child(div().flex_1().child(reach::field(input).named(name)))
            };
            card(
                "Time zones",
                "Leave the first empty to follow the system. A second zone adds a column of \
                 its times beside Week, 3-day and Day. Press Enter to apply.",
                cx,
            )
            .child(style::text(
                tr!(
                    "Calendar time zone · now {zone}",
                    zone = crate::calendar_model::CalendarModel::local_timezone()
                ),
                TextRole::ReadingMeta,
                cx,
            ))
            .child(field("Calendar time zone", &inputs.timezone))
            .child(style::text("Second time zone", TextRole::ReadingMeta, cx))
            .child(field("Second time zone", &inputs.second))
            .when_some(inputs.error.clone(), |this, error| {
                this.child(
                    div()
                        .text_color(style::color(palette.colors.danger))
                        .child(style::text(error, TextRole::ReadingMeta, cx)),
                )
            })
        });

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_reminder_exchange(cx))
            .child(week_start)
            .child(
                toggle_row(
                    "calendar-week-numbers",
                    "Week numbers",
                    "ISO week numbers at the start of each row in Month.",
                    prefs.week_numbers,
                    cx,
                )
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.week_numbers = !prefs.week_numbers)
                })),
            )
            .child(hours)
            .child(timeline_hours)
            .child(day_glance)
            .child(toggle_row("timeline-anchors", "Show Timeline day anchors", "Label the start and end of your waking hours.", prefs.timeline_anchors, cx)
                .on_toggle(cx.listener(|this, _, _, cx| this.change_calendar(cx, |prefs| prefs.timeline_anchors = !prefs.timeline_anchors))))
            .child(toggle_row("today-opens-timeline", "Open Timeline from Today", "Use Timeline when you jump to today in the calendar.", prefs.today_opens_timeline, cx)
                .on_toggle(cx.listener(|this, _, _, cx| this.change_calendar(cx, |prefs| prefs.today_opens_timeline = !prefs.today_opens_timeline))))
            .child(toggle_row("timeline-plan-day", "Plan my day", "Offer a skippable review of overdue reminders and the Inbox when you click Today.", prefs.plan_my_day, cx)
                .on_toggle(cx.listener(|this, _, _, cx| this.change_calendar(cx, |prefs| prefs.plan_my_day = !prefs.plan_my_day))))
            .when(prefs.plan_my_day, |view| view.child(toggle_row("timeline-plan-notice", "Morning planning notification", "Offer the review at the start of your working day if you haven’t opened it already.", prefs.plan_day_notification, cx)
                .on_toggle(cx.listener(|this, _, _, cx| this.change_calendar(cx, |prefs| prefs.plan_day_notification = !prefs.plan_day_notification)))))
            .when(settings::mail_by_month(cx), |view| view.child(toggle_row("timeline-mail", "Mail to answer on Timeline",
                "Show today’s flagged mail and messages marked for reply in your day tray.", prefs.timeline_mail, cx)
                .on_toggle(cx.listener(|this, _, _, cx| this.change_calendar(cx, |prefs| prefs.timeline_mail = !prefs.timeline_mail)))))
            .child(length)
            .child(alerts)
            .child(
                toggle_row(
                    "calendar-declined",
                    "Show declined events",
                    "Events you said no to stay on the calendar, dimmed by their status.",
                    prefs.show_declined,
                    cx,
                )
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.show_declined = !prefs.show_declined)
                })),
            )
            .child(toggle_row("calendar-reminders-month", "Reminders in Month", "Show dated reminders in the month cells.",
                prefs.reminders_in_month, cx).on_toggle(cx.listener(|this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.reminders_in_month = !prefs.reminders_in_month);
                })))
            .child(toggle_row("calendar-reminders-week", "Reminders in Week and 3-day", "Show all-day chips and timed blocks.",
                prefs.reminders_in_week, cx).on_toggle(cx.listener(|this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.reminders_in_week = !prefs.reminders_in_week);
                })))
            .child(toggle_row("calendar-reminders-day", "Reminders in Day", "Show reminders in the grid and the Day rail.",
                prefs.reminders_in_day, cx).on_toggle(cx.listener(|this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.reminders_in_day = !prefs.reminders_in_day);
                })))
            .child(toggle_row("calendar-reminder-history", "Keep one year of completed reminders",
                "Older history entries are removed. Open reminders and their recurrence schedules stay unchanged.",
                prefs.prune_reminder_history, cx).on_toggle(cx.listener(|this, _, _, cx| {
                    this.change_calendar(cx, |prefs| prefs.prune_reminder_history = !prefs.prune_reminder_history);
                })))
            .when_some(zones, |this, zones| this.child(zones))
            .into_any_element()
    }
}
