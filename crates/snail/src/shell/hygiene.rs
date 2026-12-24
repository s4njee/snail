use super::*;
use crate::{hygiene::mail_changed, mail_model::SmartMailbox, message_actions::button};
use snail_ui::{tr, words};

impl Shell {
    pub(super) fn hygiene_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(id) = self.selection.cursor() else {
            return Vec::new();
        };
        let Some(state) = self.mail.message_hygiene(id) else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        if let Some(sender) = state.sender.filter(|sender| sender.contains('@')) {
            let label = if state.blocked {
                "Unblock sender"
            } else {
                "Block sender"
            };
            let from = sender.clone();
            actions.push(
                button("mail-filter-like-this", "Filter messages like this…", cx)
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.action_menu = false;
                        this.new_filter(state.account, from.clone(), window, cx);
                    }))
                    .into_any_element(),
            );
            actions.push(
                button("mail-block-sender", label, cx)
                    .on_press(cx.listener(move |this, _, _, cx| {
                        let result = this
                            .mail
                            .block_sender(state.account, &sender, !state.blocked);
                        this.hygiene_result(result, cx);
                    }))
                    .into_any_element(),
            );
        }
        let label = if state.muted {
            "Unmute thread"
        } else {
            "Mute thread"
        };
        actions.push(
            button("mail-mute-thread", label, cx)
                .on_press(cx.listener(move |this, _, _, cx| {
                    let result = this.mail.mute_thread(id, !state.muted);
                    this.hygiene_result(result, cx);
                }))
                .into_any_element(),
        );
        if state.in_inbox && !state.blocked {
            let label = if state.snoozed_until.is_some() {
                "Change reminder…"
            } else {
                "Remind Me…"
            };
            actions.push(
                button("mail-remind-me", label, cx)
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.action_menu = false;
                        crate::hygiene::open_snooze(this.mail.clone(), id, cx);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        actions
    }

    fn new_filter(
        &mut self,
        account: i64,
        from: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filter = snail_core::filters::MailFilter {
            account,
            enabled: true,
            from,
            ..Default::default()
        };
        self.workspace = WorkspaceMode::Settings;
        self.settings_workspace.update(cx, |settings, cx| {
            settings.show_new_filter(filter, window, cx)
        });
        cx.notify();
    }

    pub(super) fn hygiene_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let id = self.selection.cursor();
        let snoozed = id
            .filter(|_| self.smart_mailbox == Some(SmartMailbox::Snoozed))
            .and_then(|id| {
                self.mail
                    .message_hygiene(id)
                    .and_then(|state| state.snoozed_until.map(|at| (id, at)))
            });
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .when_some(self.hygiene_error.clone(), |this, msg| {
                this.px_6()
                    .py_2()
                    .child(style::text(msg, TextRole::ReadingMeta, cx))
            })
            .when_some(snoozed, |this, (id, at)| {
                this.px_6()
                    .py_2()
                    .child(style::text(
                        tr!(
                            "Snoozed on this device until {at}",
                            at = crate::hygiene::format_time(at)
                        ),
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .child(
                        button("mail-cancel-snooze", "Return to Inbox", cx).on_press(cx.listener(
                            move |this, _, _, cx| {
                                let result = this.mail.cancel_snooze(id);
                                this.hygiene_result(result, cx);
                            },
                        )),
                    )
            })
            .when_some(
                id.filter(|_| self.smart_mailbox == Some(SmartMailbox::FollowUp)),
                |this, id| {
                    this.px_6()
                        .py_2()
                        .child(style::text(
                            "No reply found in synced mail.",
                            TextRole::ReadingMeta,
                            cx,
                        ))
                        .child(
                            button("mail-compose-followup", "Compose follow-up", cx).on_press(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(parsed) = this.mail.parsed(id) {
                                        let mut draft = this.mail.reply_draft(
                                            this.mail.account_of(id),
                                            &parsed,
                                            false,
                                            None,
                                        );
                                        draft.to = parsed.to;
                                        draft.cc = parsed.cc;
                                        crate::compose::open(this.mail.clone(), draft, cx);
                                    }
                                }),
                            ),
                        )
                        .child(
                            button("mail-dismiss-followup", "Dismiss suggestion", cx).on_press(
                                cx.listener(move |this, _, _, cx| {
                                    let result = this.mail.dismiss_followup(id);
                                    this.hygiene_result(result, cx);
                                }),
                            ),
                        )
                },
            )
            .into_any_element()
    }

    fn hygiene_result(&mut self, result: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.action_menu = false;
        match result {
            Ok(()) => {
                self.hygiene_error = None;
                mail_changed(cx);
            }
            Err(error) => self.hygiene_error = Some(words::error_text(&error)),
        }
        cx.notify();
    }
}
