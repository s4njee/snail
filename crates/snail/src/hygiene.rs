use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use chrono::{Local, TimeZone, Utc};
use gpui_kit::{
    component::{Root, TitleBar, input::InputState},
    prelude::*,
    *,
};
use snail_ui::text::TextRole;

use crate::{
    mail_model::{BlockedSender, MailModel},
    message_actions::button,
    style,
    sync_model::SyncHub,
};

pub fn mail_changed(cx: &mut App) {
    if let Some(hub) = SyncHub::global(cx) {
        hub.update(cx, |hub, cx| hub.local_mail_changed(cx));
    }
}

pub fn format_time(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|at| words::date(&at.with_timezone(&Local), "%a, %b %-d at %H:%M"))
        .unwrap_or_default()
}

fn options(width: f32, height: f32, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(width), px(height)),
            cx,
        ))),
        window_min_size: Some(size(px(430.), px(275.))),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some(snail_core::paths::APP_ID.into()),
        ..TitleBar::window_options()
    }
}

pub fn open_snooze(mail: MailModel, id: i64, cx: &mut App) {
    cx.open_window(options(510., 316., cx), move |window, cx| {
        window.set_window_title(tr("Remind Me"));
        let view = cx.new(|cx| {
            let at = mail
                .message_hygiene(id)
                .and_then(|state| state.snoozed_until)
                .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
                .map(|at| {
                    at.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("YYYY-MM-DD HH:MM")
                    .default_value(at)
            });
            Snooze {
                mail,
                id,
                input,
                error: None,
            }
        });
        cx.new(|cx| Root::new(view, window, cx))
    })
    .ok();
}

struct Snooze {
    mail: MailModel,
    id: i64,
    input: Entity<InputState>,
    error: Option<String>,
}

impl Snooze {
    fn save(&mut self, at: anyhow::Result<i64>, window: &mut Window, cx: &mut Context<Self>) {
        match at.and_then(|at| self.mail.snooze(self.id, at)) {
            Ok(()) => {
                mail_changed(cx);
                window.remove_window();
            }
            Err(error) => {
                self.error = Some(words::error_text(&error));
                cx.notify();
            }
        }
    }
}

impl Render for Snooze {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div().size_full().flex().flex_col().p_5().gap_3()
            .bg(style::color(palette.colors.canvas)).text_color(style::color(palette.colors.ink))
            .child(style::text("Remind Me",TextRole::ListHeaderTitle,cx))
            .child(style::text("This message comes back to the top of the Inbox unread. The snooze only applies in Snail on this device.",TextRole::ReadingMeta,cx))
            .child(div().flex().items_center().gap_2()
                .child(button("snooze-one-hour","In 1 hour",cx).on_press(cx.listener(|this, _, window, cx| {
                    this.save(Ok(Utc::now().timestamp()+3600),window,cx);
                })))
                .child(button("snooze-tomorrow","Tomorrow at 09:00",cx).on_press(cx.listener(|this, _, window, cx| {
                    let tomorrow = Local::now().date_naive().succ_opt()
                        .and_then(|date| date.and_hms_opt(9,0,0))
                        .and_then(|date| Local.from_local_datetime(&date).single())
                        .map(|date| date.timestamp())
                        .ok_or_else(|| anyhow::anyhow!("Choose a custom local time."));
                    this.save(tomorrow,window,cx);
                }))))
            .child(div().flex().items_center().gap_2()
                .child(div().flex_1().child(reach::field(&self.input).named("Come back at")))
                .child(button("snooze-custom","Use local time",cx).on_press(cx.listener(|this, _, window, cx| {
                    let at = crate::compose::schedule_epoch(&this.input.read(cx).value(), Local, Utc::now().timestamp())
                        .map_err(|error| anyhow::anyhow!("{error}"));
                    this.save(at,window,cx);
                }))))
            .when_some(self.error.clone(), |this,error| this.child(style::text(error,TextRole::ReadingMeta,cx)))
            .child(div().flex().justify_end().child(button("snooze-close","Cancel",cx)
                .on_press(|_,window,_| window.remove_window())))
    }
}

pub fn open_manager(mail: MailModel, cx: &mut App) {
    cx.open_window(options(650., 520., cx), move |window, cx| {
        window.set_window_title(tr("Inbox hygiene"));
        let view = cx.new(|_| Manager {
            rows: mail.blocked_senders().unwrap_or_default(),
            followup: mail.followup_enabled(),
            mail,
            info: None,
            pending: None,
            busy: None,
        });
        cx.new(|cx| Root::new(view, window, cx))
    })
    .ok();
}

struct Manager {
    mail: MailModel,
    rows: Vec<BlockedSender>,
    followup: bool,
    info: Option<String>,
    pending: Option<BlockedSender>,
    busy: Option<Arc<AtomicBool>>,
}

impl Drop for Manager {
    fn drop(&mut self) {
        if let Some(cancel) = &self.busy {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Manager {
    fn update_rows(&mut self, result: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.info = result.err().map(|error| words::error_text(&error));
        match self.mail.blocked_senders() {
            Ok(rows) => self.rows = rows,
            Err(error) => self.info = Some(words::error_text(&error)),
        }
        self.followup = self.mail.followup_enabled();
        mail_changed(cx);
        cx.notify();
    }

    fn submit_filter(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let (Some(sender), Some(hub)) = (self.pending.take(), SyncHub::global(cx)) else {
            return;
        };
        let accounts = hub.read(cx).reminder_accounts();
        let mail = self.mail.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.busy = Some(cancel.clone());
        self.info = Some(tr!(
            "Choose {address} in the Google sign-in window.",
            address = sender.account_name
        ));
        let task = cx.background_executor().spawn_guarded(async move {
            mail.edit_gmail_block_filter(&accounts, &sender, &cancel)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = None;
                this.update_rows(result, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

impl Render for Manager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let enabled = self.followup;
        let busy = self.busy.is_some();
        let rows = self.rows.clone();
        div().size_full().flex().flex_col().gap_3().p_5()
            .bg(style::color(palette.colors.canvas)).text_color(style::color(palette.colors.ink))
            .child(style::text("Inbox hygiene",TextRole::ListHeaderTitle,cx))
            .child(div().flex().flex_wrap().items_center().gap_2()
                .child(button("followup-preference",if enabled { "Turn off Follow Up" } else { "Turn on Follow Up" },cx)
                    .on_press(cx.listener(move |this,_,_,cx| {
                        let result=this.mail.set_followup_enabled(!enabled);
                        this.update_rows(result,cx);
                    })))
                .child(style::text(if enabled { "Follow Up is on" } else { "Follow Up is off" },TextRole::ReadingMeta,cx)))
            .child(style::text("When enabled, Follow Up suggests sent messages with no reply found in synced mail after three days. Nothing is sent automatically.",TextRole::ReadingMeta,cx))
            .child(style::text("Blocked senders",TextRole::ListHeaderTitle,cx))
            .child(style::text("Snail moves matching messages into Blocked Mail only on this device. An optional Gmail filter sends future matches to Gmail Trash on all devices.",TextRole::ReadingMeta,cx))
            .child(div().id("managed-blocked-senders").min_h_0().flex_1().overflow_y_scroll()
                .when(rows.is_empty(), |this| this.child(style::text("No blocked senders. Use More → Block sender on a message to add one.",TextRole::ReadingMeta,cx)))
                .children(rows.into_iter().enumerate().map(|(i,row)| {
                    let rule = row.clone();
                    let filter_exists = row.gmail_filter.is_some();
                    div().py_2().border_b_1().border_color(style::color(palette.colors.border_soft))
                        .child(style::text(row.address.clone(),TextRole::SidebarItem,cx))
                        .child(style::text(format!("{} · {}{}",row.account_name,
                            if row.local_enabled { tr("Blocked in Snail") } else { tr("Not blocked in Snail") },
                            if filter_exists { tr(" · Gmail filter on") } else { "" }),TextRole::ReadingMeta,cx))
                        .when(!busy, |this| this.child(div().flex().flex_wrap().gap_2().pt_1()
                            .child(button(("local-block",i),if row.local_enabled { "Unblock in Snail" } else { "Block in Snail" },cx).on_press(cx.listener(move |this,_,_,cx| {
                                let result=this.mail.block_sender(rule.account,&rule.address,!rule.local_enabled);
                                this.pending=None;
                                this.update_rows(result,cx);
                            })))
                            .when(row.gmail, |this| this.child(button(("gmail-filter",i),
                                if filter_exists { "Remove Gmail filter…" } else { "Create Gmail filter…" },cx)
                                .on_press(cx.listener(move |this,_,_,cx| {
                                    this.pending=Some(row.clone());
                                    cx.notify();
                                })))) ))
                })))
            .when_some(self.pending.as_ref(), |this,row| this.child(div().flex().flex_col().gap_2()
                .child(style::text(if row.gmail_filter.is_some() {
                    tr!("Remove the filter Snail created for {address}? It won’t restore messages already in Trash.", address = row.address)
                } else {
                    tr!("Send future Gmail messages matching {address} to Trash on all devices? Google will ask for permission to manage filters.", address = row.address)
                },TextRole::ReadingMeta,cx))
                .child(div().flex().gap_2()
                    .child(button("confirm-gmail-filter",if row.gmail_filter.is_some() { "Remove filter" } else { "Create filter" },cx)
                        .on_press(cx.listener(|this,_,_,cx| this.submit_filter(cx))))
                    .child(button("cancel-gmail-filter","Cancel",cx).on_press(cx.listener(|this,_,_,cx| {
                        this.pending=None;
                        cx.notify();
                    }))))))
            .when_some(self.info.clone(), |this,msg| this.child(style::text(msg,TextRole::ReadingMeta,cx)))
            .child(div().flex().justify_end().gap_2()
                .when(busy, |this| this.child(button("cancel-filter-login","Cancel Google sign-in",cx)
                    .on_press(cx.listener(|this,_,_,_| if let Some(cancel)=&this.busy { cancel.store(true,Ordering::Relaxed); }))))
                .child(button("close-mail-hygiene","Done",cx).on_press(|_,window,_| window.remove_window())))
    }
}
