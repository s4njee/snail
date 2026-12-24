//! The card above a message that carries an invitation, an answer to one or a cancellation
//! (backlogv2 S8.4).

use super::*;
use crate::calendar_model::InvitationView;
use crate::message_actions::button;
use crate::style::px;
use chrono::TimeZone as _;
use gpui_kit::prelude::*;
use snail_core::calendar::{CalendarEvent, EventEditScope};
use snail_core::ical::{Invitation, InvitationMethod};
use snail_ui::words::tr;
use snail_ui::{tr, words};

/// The calendar part of the open message, and what it means for the user's calendars.
#[derive(Clone)]
pub(super) struct OpenInvitation {
    pub invite: Arc<Invitation>,
    /// `None` until the calendars have been searched.
    view: Option<InvitationView>,
    /// An answer in this message is now in the calendar.
    noted: bool,
    busy: bool,
}

impl OpenInvitation {
    pub fn read(raw: &[u8]) -> Option<Self> {
        snail_core::mime::calendar_invite(raw).map(|invite| Self {
            invite: Arc::new(invite),
            view: None,
            noted: false,
            busy: false,
        })
    }
}

fn when(event: &CalendarEvent) -> String {
    let Some(start) = event.start_utc else {
        return tr("Time not supplied").into();
    };
    let zone: chrono_tz::Tz = CalendarModel::local_timezone()
        .parse()
        .unwrap_or(chrono_tz::UTC);
    let text = if event.all_day {
        chrono_tz::UTC
            .timestamp_opt(start, 0)
            .single()
            .map(|day| words::date(&day, "%a, %b %-d"))
    } else {
        zone.timestamp_opt(start, 0).single().map(|time| {
            let end = event
                .end_utc
                .and_then(|end| zone.timestamp_opt(end, 0).single())
                .map(|end| format!("–{}", end.format("%H:%M")))
                .unwrap_or_default();
            format!("{}{end}", words::date(&time, "%a, %b %-d · %H:%M"))
        })
    }
    .unwrap_or_else(|| tr("Time not supplied").into());
    if event.rrule.is_some() {
        format!("{text} · {}", tr("Repeats"))
    } else {
        text
    }
}

impl Shell {
    /// Look the invitation up in the calendars, and note a guest's answer at once.
    pub(super) fn schedule_invitation(&mut self, cx: &mut Context<Self>) {
        let Some((id, reading)) = self.reading_id.zip(self.reading.as_ref()) else {
            return;
        };
        let Some(open) = &reading.invite else {
            return;
        };
        let invite = open.invite.clone();
        let sender = reading.sender_addr.clone();
        let model = self.calendar_model.clone();
        let mail = self.mail.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let now = chrono::Utc::now().timestamp();
            let account = mail.account_of(id);
            let view = model.view_invitation(&invite, account, sender.as_deref())?;
            let noted = match (&sender, view.trusted) {
                (Some(sender), true) if invite.method == InvitationMethod::Reply => {
                    model.take_reply(&invite, sender, now)?
                }
                _ => false,
            };
            anyhow::Ok((view, noted))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let open = match &mut this.reading {
                    Some(reading) if this.reading_id == Some(id) => reading.invite.as_mut(),
                    _ => None,
                };
                let Some(open) = open else { return };
                match result {
                    Ok((view, noted)) => {
                        open.view = Some(view);
                        open.noted = noted;
                    }
                    Err(error) => log::warn!("could not look up an invitation: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Run a change of the calendar that a button of the card asked for.
    fn change_invitation(
        &mut self,
        change: impl FnOnce(CalendarModel, Option<i64>) -> anyhow::Result<String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let id = self.reading_id;
        let Some(open) = self
            .reading
            .as_mut()
            .and_then(|reading| reading.invite.as_mut())
            .filter(|open| !open.busy)
        else {
            return;
        };
        open.busy = true;
        let model = self.calendar_model.clone();
        let mail = self.mail.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let account = id.and_then(|id| mail.account_of(id));
            change(model, account)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.reading_id == id
                    && let Some(open) = this
                        .reading
                        .as_mut()
                        .and_then(|reading| reading.invite.as_mut())
                {
                    open.busy = false;
                }
                match result {
                    Ok(done) => {
                        this.mail_action_notice(done, cx);
                        this.sync.update(cx, |hub, cx| hub.sync_now(cx));
                        this.calendar.update(cx, |calendar, cx| calendar.reload(cx));
                        if this.reading_id == id {
                            this.schedule_invitation(cx);
                        }
                    }
                    Err(error) => {
                        this.mail_action_notice(
                            tr!(
                                "That did not work. {error}",
                                error = words::error_text(&error)
                            ),
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn answer_invitation(&mut self, status: &'static str, cx: &mut Context<Self>) {
        let Some(open) = self
            .reading
            .as_ref()
            .and_then(|reading| reading.invite.clone())
        else {
            return;
        };
        let Some(me) = open.view.and_then(|view| view.me) else {
            return;
        };
        self.change_invitation(
            move |model, account| {
                let now = chrono::Utc::now().timestamp();
                let answered = model.answer(&open.invite, &me, account, status, now)?;
                Ok(match answered.calendar {
                    Some(calendar) if status != "declined" => {
                        tr!(
                            "Your answer is on its way. The event is in {calendar}.",
                            calendar = calendar
                        )
                    }
                    _ => tr("Your answer is on its way.").into(),
                })
            },
            cx,
        );
    }

    fn remove_cancelled(&mut self, event: (i64, i64), one: bool, cx: &mut Context<Self>) {
        self.change_invitation(
            move |model, _| {
                let scope = if one {
                    EventEditScope::This
                } else {
                    EventEditScope::All
                };
                model.delete_event(event.0, event.1, scope, chrono::Utc::now().timestamp())?;
                Ok(tr("Removed from your calendar").into())
            },
            cx,
        );
    }

    pub(super) fn invitation_card(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let open = self.reading.as_ref()?.invite.as_ref()?;
        let invite = &open.invite;
        let view = open.view.clone().unwrap_or_default();
        let ready = open.view.is_some();
        let event = &invite.event;
        let mut notes: Vec<String> = Vec::new();
        let mut buttons: Vec<AnyElement> = Vec::new();
        let add = |cx: &mut Context<Self>| {
            let text = invite.clone();
            button("invitation-add", "Add to calendar", cx)
                .on_press(cx.listener(move |this, _, _, cx| {
                    let Some(raw) = text.event.raw_ical.clone() else {
                        return;
                    };
                    this.workspace = WorkspaceMode::Calendar;
                    this.calendar.update(cx, |calendar, cx| {
                        calendar.open_import_bytes("invite.ics".into(), raw.into_bytes(), cx)
                    });
                    cx.notify();
                }))
                .into_any_element()
        };
        match invite.method {
            InvitationMethod::Request if ready && view.me.is_some() => {
                match view.answer.as_deref() {
                    Some("accepted") => notes.push(tr("You accepted.").into()),
                    Some("tentative") => notes.push(tr("You answered maybe.").into()),
                    Some("declined") => notes.push(tr("You declined.").into()),
                    _ => {}
                }
                for (index, (status, label)) in [
                    ("accepted", "Accept"),
                    ("tentative", "Maybe"),
                    ("declined", "Decline"),
                ]
                .into_iter()
                .enumerate()
                {
                    let chosen = view.answer.as_deref() == Some(status);
                    buttons.push(
                        button(("mail-rsvp", index), label, cx)
                            .bg(style::color(if chosen {
                                palette.colors.sunken
                            } else {
                                palette.colors.card
                            }))
                            .when(chosen, |this| {
                                this.border_color(style::color(palette.colors.accent))
                            })
                            .aria_selected(chosen)
                            .on_press(
                                cx.listener(move |this, _, _, cx| {
                                    this.answer_invitation(status, cx)
                                }),
                            )
                            .into_any_element(),
                    );
                }
            }
            InvitationMethod::Request if ready && view.event.is_none() => {
                notes.push(tr("You are not on its guest list.").into());
                buttons.push(add(cx));
            }
            InvitationMethod::Request => {}
            InvitationMethod::Publish => buttons.push(add(cx)),
            InvitationMethod::Reply => {
                if let Some(guest) = event.attendees.first() {
                    let name = guest
                        .display_name
                        .clone()
                        .unwrap_or_else(|| guest.email.clone());
                    notes.push(match guest.status.as_str() {
                        "accepted" => tr!("{name} accepted.", name = name),
                        "tentative" => tr!("{name} answered maybe.", name = name),
                        "declined" => tr!("{name} declined.", name = name),
                        _ => tr!("{name} has not decided.", name = name),
                    });
                    if open.noted {
                        notes.push(tr("Your calendar shows this answer.").into());
                    } else if ready && !view.trusted {
                        notes.push(tr!(
                            "This was not sent from {address}, so your calendar was not changed.",
                            address = guest.email
                        ));
                    }
                }
            }
            InvitationMethod::Cancel => {
                notes.push(if invite.occurrence.is_some() {
                    tr("This date was cancelled.").into()
                } else {
                    tr("This event was cancelled.").into()
                });
                if ready && !view.trusted {
                    notes.push(tr("This was not sent from the organizer’s address.").into());
                }
                match view.event {
                    Some(found) if view.removable => {
                        let one = invite.occurrence.is_some();
                        buttons.push(
                            button("invitation-remove", "Remove from calendar", cx)
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    this.remove_cancelled(found, one, cx)
                                }))
                                .into_any_element(),
                        );
                    }
                    _ if ready && view.event.is_none() => {
                        notes.push(tr("It is not in your calendar.").into());
                    }
                    _ => {}
                }
            }
        }
        let title = event
            .summary
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| tr("Calendar invitation").into());
        Some(
            div()
                .mx_6()
                .mt_4()
                .p_4()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.accent_tint))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.0))
                        .flex()
                        .flex_col()
                        .child(style::text(title, TextRole::EventTitle, cx))
                        .child(style::text(when(event), TextRole::EventTime, cx))
                        .children(
                            event
                                .location
                                .clone()
                                .map(|place| style::text(place, TextRole::EventTime, cx)),
                        )
                        .children(
                            (!notes.is_empty())
                                .then(|| style::text(notes.join(" "), TextRole::ReadingMeta, cx)),
                        ),
                )
                .children(buttons)
                .into_any_element(),
        )
    }
}
