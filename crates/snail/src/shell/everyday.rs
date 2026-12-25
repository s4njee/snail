use super::*;
use crate::mail_model::{MailSort, SearchQuery, SmartMailbox};
use crate::style::px;
use gpui_kit::prelude::*;
use snail_ui::words::tr;
use snail_ui::{tr, words};

#[derive(Clone, Copy, Default)]
pub(super) struct Quick {
    unread: bool,
    flagged: bool,
    attachment: bool,
    sort: MailSort,
}

#[derive(Clone)]
pub(super) struct MailDrag {
    pub row: i64,
    pub title: String,
}
#[derive(Clone)]
pub(super) struct AttachmentDrag {
    pub raw: Option<Arc<Vec<u8>>>,
    pub index: usize,
    pub name: String,
}

impl AttachmentDrag {
    /// The attachment written out as a file of its own, for another app.
    pub fn file(&self, cx: &mut App) -> Option<ExternalDragPayload> {
        crate::message_actions::drag_attachment(self.raw.as_ref()?, self.index, &self.name, cx)
    }
}

pub(super) struct DragLabel(pub String);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div()
            .max_w(px(245.))
            .px_3()
            .py_2()
            .bg(style::color(palette.colors.card))
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text(self.0.clone(), TextRole::SidebarItem, cx).truncate())
    }
}

impl Shell {
    pub(super) fn has_quick_scope(&self) -> bool {
        self.smart_mailbox.is_some()
            || self.quick.unread
            || self.quick.flagged
            || self.quick.attachment
            || self.quick.sort != MailSort::Grouped
            || self
                .mailboxes
                .get(self.selected_mailbox)
                .is_some_and(|row| matches!(row.kind.as_str(), "label" | "tag"))
    }

    /// The current search as words that find the same mail later: what was typed, plus the
    /// filters pressed above the list. `None` when there is nothing to keep, or when it is a
    /// month or a person, which are not typed searches.
    pub(super) fn search_to_keep(&self) -> Option<String> {
        if self.time_scope.is_some()
            || self.person_narrow.is_some()
            || self.search_query.trim().is_empty()
        {
            return None;
        }
        let parsed = snail_ui::search::parse(&self.search_query, current_epoch());
        let mut query = self
            .search_query
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if parsed.fallback {
            return Some(query);
        }
        let flagged = self.quick.flagged || self.smart_mailbox == Some(SmartMailbox::Flagged);
        for (pressed, already, word) in [
            (self.quick.unread, parsed.unread.is_some(), "is:unread"),
            (flagged, parsed.starred.is_some(), "is:starred"),
            (
                self.quick.attachment,
                parsed.has_attachment,
                "has:attachment",
            ),
        ] {
            if pressed && !already {
                query.push(' ');
                query.push_str(word);
            }
        }
        Some(query)
    }

    /// The saved search now showing.
    pub(super) fn open_saved_search(&self) -> Option<i64> {
        let query = self
            .search_to_keep()
            .filter(|_| self.smart_mailbox.is_none())?;
        self.saved_searches
            .iter()
            .find(|saved| saved.query == query)
            .map(|saved| saved.id)
    }

    fn keep_search(&mut self, query: String, cx: &mut Context<Self>) {
        let name = snail_ui::search::parse(&query, current_epoch()).describe();
        match self.mail.save_search(&name, &query) {
            Ok(()) => self.saved_searches = self.mail.saved_searches(),
            Err(error) => self.mail_action_notice(words::error_text(&error), cx),
        }
        cx.notify();
    }

    fn remove_saved_search(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Err(error) = self.mail.delete_saved_search(id) {
            self.mail_action_notice(
                tr!(
                    "The search was not removed. {error}",
                    error = words::error_text(&error)
                ),
                cx,
            );
        }
        self.saved_searches = self.mail.saved_searches();
        cx.notify();
    }

    fn run_saved_search(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.person_narrow = None;
        self.smart_mailbox = None;
        self.time_scope = None;
        self.month_detail = None;
        self.event_narrow = None;
        self.quick = Quick::default();
        // A label or tag scopes every search made in it, which a saved search should not inherit.
        if self
            .mailboxes
            .get(self.selected_mailbox)
            .is_some_and(|row| matches!(row.kind.as_str(), "label" | "tag"))
        {
            self.selected_mailbox = self
                .mailboxes
                .iter()
                .position(|row| row.kind == "inbox")
                .unwrap_or(0);
            self.reload(cx);
        }
        self.selection = Selection::new();
        self.reading = None;
        self.reading_id = None;
        self.dismiss_search_suggestions(cx);
        self.search_input
            .update(cx, |state, cx| state.set_value(&query, window, cx));
        self.search_query = query;
        self.list_scroll
            .scroll_to_item_strict(0, ScrollStrategy::Top);
        self.run_search(cx);
    }

    /// Going from a saved search to a mailbox leaves its words behind, as going from one mailbox
    /// to another would. Words the user typed themselves stay in the box.
    pub(super) fn leave_saved_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_saved_search().is_some() {
            self.search_input
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.search_query.clear();
            self.search = None;
        }
    }

    /// The searches kept in the sidebar (backlogv2 S7.7).
    pub(super) fn saved_search_rows(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.saved_searches.is_empty() {
            return None;
        }
        let open = self.open_saved_search();
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pb_2()
                .child(div().px_2().child(style::text(
                    "Saved searches",
                    TextRole::SectionLabel,
                    cx,
                )))
                .children(self.saved_searches.iter().map(|saved| {
                    let query = saved.query.clone();
                    div()
                        .id(("saved-search", saved.id as u64))
                        .px_2()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(px(palette.radii.button))
                        .cursor_pointer()
                        .hover(|row| row.bg(style::color(palette.colors.accent_tint)))
                        .when(open == Some(saved.id), |row| {
                            row.bg(style::color(palette.colors.accent_tint_deep))
                        })
                        .child(icon(Icon::Search).text_color(style::color(palette.colors.muted)))
                        .child(div().flex_1().min_w_0().child(
                            style::text(saved.name.clone(), TextRole::SidebarItem, cx).truncate(),
                        ))
                        .on_press(cx.listener(move |this, _, window, cx| {
                            this.run_saved_search(query.clone(), window, cx);
                        }))
                }))
                .into_any_element(),
        )
    }

    pub(super) fn current_mail_label(&self) -> String {
        match self.smart_mailbox {
            Some(SmartMailbox::Inboxes) => tr("All Inboxes").into(),
            Some(SmartMailbox::Flagged) => tr("Flagged").into(),
            Some(SmartMailbox::Blocked) => tr("Blocked Mail").into(),
            Some(SmartMailbox::Snoozed) => tr("Snoozed").into(),
            Some(SmartMailbox::FollowUp) => tr("Follow Up").into(),
            None => self
                .mailboxes
                .get(self.selected_mailbox)
                .map(|row| row.name.clone())
                .unwrap_or_else(|| tr("Mail").into()),
        }
    }

    pub(super) fn apply_quick_scope(&self, query: &mut SearchQuery, timed: bool) {
        query.smart = self.smart_mailbox;
        if self.smart_mailbox.is_some() {
            query.mailbox_id = None;
        } else if self.has_quick_scope() || timed && query.mailbox.is_none() {
            query.mailbox_id = self.mailboxes.get(self.selected_mailbox).map(|row| row.id);
        }
        query.quick_unread = self.quick.unread;
        query.flagged_only = self.quick.flagged;
        query.has_attachment |= self.quick.attachment;
        query.sort = if self.quick.sort == MailSort::Grouped && self.has_quick_scope() {
            MailSort::Date
        } else {
            self.quick.sort
        };
    }

    pub(super) fn smart_rows(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inbox_unread = self
            .mailboxes
            .iter()
            .filter(|row| row.kind == "inbox")
            .map(|row| row.unread)
            .sum::<i64>();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pb_2()
            .children(
                [
                    (
                        SmartMailbox::Inboxes,
                        "All Inboxes",
                        "all-inboxes",
                        Icon::Inbox,
                    ),
                    (
                        SmartMailbox::Flagged,
                        "Flagged",
                        "flagged-mail",
                        Icon::Archive,
                    ),
                    (
                        SmartMailbox::Snoozed,
                        "Snoozed",
                        "snoozed-mail",
                        Icon::Clock,
                    ),
                    (
                        SmartMailbox::Blocked,
                        "Blocked Mail",
                        "blocked-mail",
                        Icon::Shield,
                    ),
                    (
                        SmartMailbox::FollowUp,
                        "Follow Up",
                        "followup-mail",
                        Icon::Bell,
                    ),
                ]
                .into_iter()
                .filter(|(scope, ..)| *scope != SmartMailbox::FollowUp || self.followup_enabled)
                .map(|(scope, label, id, glyph)| {
                    let selected = self.smart_mailbox == Some(scope);
                    div()
                        .id(id)
                        .chosen(selected)
                        .px_2()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(px(palette.radii.button))
                        .cursor_pointer()
                        .hover(|row| row.bg(style::color(palette.colors.accent_tint)))
                        .when(selected, |row| {
                            row.bg(style::color(palette.colors.accent_tint_deep))
                        })
                        .child(icon(glyph).text_color(style::color(palette.colors.muted)))
                        .child(
                            div()
                                .flex_1()
                                .child(style::text(label, TextRole::SidebarItem, cx)),
                        )
                        .when(scope == SmartMailbox::Inboxes && inbox_unread > 0, |row| {
                            row.child(style::text(
                                inbox_unread.to_string(),
                                TextRole::SidebarCount,
                                cx,
                            ))
                        })
                        .on_press(cx.listener(move |this, _, window, cx| {
                            this.leave_saved_search(window, cx);
                            this.person_narrow = None;
                            this.smart_mailbox = Some(scope);
                            this.selection = Selection::new();
                            this.reading = None;
                            this.reading_id = None;
                            this.list_scroll
                                .scroll_to_item_strict(0, ScrollStrategy::Top);
                            this.run_search(cx);
                        }))
                }),
            )
            .into_any_element()
    }

    pub(super) fn quick_mail_controls(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let accent = style::color(palette.colors.accent_tint_deep);
        let filters = [
            ("Unread", "quick-unread", self.quick.unread),
            ("Flagged", "quick-flagged", self.quick.flagged),
            ("Has attachment", "quick-attachment", self.quick.attachment),
        ];
        let sort = match self.quick.sort {
            MailSort::Grouped | MailSort::Date => "Sort: Date",
            MailSort::Sender => "Sort: Sender",
            MailSort::Size => "Sort: Size",
        };
        let chip = |id, label, active| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .cursor_pointer()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .hover(move |chip| chip.bg(accent))
                .when(active, |chip| chip.bg(accent))
                .child(style::text(label, TextRole::SidebarCount, cx))
        };
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(
                filters
                    .into_iter()
                    .enumerate()
                    .map(|(index, (label, id, active))| {
                        chip(id, label, active).on_press(cx.listener(move |this, _, _, cx| {
                            match index {
                                0 => this.quick.unread = !this.quick.unread,
                                1 => this.quick.flagged = !this.quick.flagged,
                                _ => this.quick.attachment = !this.quick.attachment,
                            }
                            this.run_search(cx);
                        }))
                    }),
            )
            .child(
                chip("quick-sort", sort, false).on_press(cx.listener(|this, _, _, cx| {
                    this.quick.sort = match this.quick.sort {
                        MailSort::Grouped | MailSort::Date => MailSort::Sender,
                        MailSort::Sender => MailSort::Size,
                        MailSort::Size => MailSort::Grouped,
                    };
                    this.run_search(cx);
                })),
            )
            .child(
                chip("mark-all-read", "Mark all read", false).on_press(cx.listener(
                    |this, _, _, cx| {
                        this.mark_all_mail_read(cx);
                    },
                )),
            )
            .when_some(self.search_to_keep(), |row, query| {
                row.child(match self.open_saved_search() {
                    Some(id) => chip("remove-saved-search", "Remove from sidebar", true).on_press(
                        cx.listener(move |this, _, _, cx| {
                            this.remove_saved_search(id, cx);
                        }),
                    ),
                    None => chip("save-search", "Save search", false).on_press(
                        cx.listener(move |this, _, _, cx| this.keep_search(query.clone(), cx)),
                    ),
                })
            })
            .into_any_element()
    }

    /// A sender asked for a read receipt. Nothing is sent unless the button is pressed.
    pub(super) fn receipt_banner(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let to = self.reading.as_ref()?.receipt.clone()?;
        let id = self.reading_id?;
        let button = crate::message_actions::button;
        Some(
            div()
                .mx_6()
                .mt_4()
                .p_3()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .rounded(px(palette.radii.card))
                .bg(style::color(palette.colors.sunken))
                .child(div().flex_1().min_w(px(220.)).child(style::text(
                    tr!(
                        "The sender asked for a read receipt. It would go to {to}.",
                        to = to
                    ),
                    TextRole::ReadingMeta,
                    cx,
                )))
                .children(
                    [
                        ("receipt-send", "Send receipt", true),
                        ("receipt-no", "Don’t send", false),
                    ]
                    .map(|(name, label, send)| {
                        let to = to.clone();
                        button(name, label, cx).on_press(cx.listener(move |this, _, _, cx| {
                            this.answer_receipt(id, &to, send, cx);
                        }))
                    }),
                )
                .into_any_element(),
        )
    }

    fn answer_receipt(&mut self, id: i64, to: &str, send: bool, cx: &mut Context<Self>) {
        match self.mail.answer_receipt(id, to, send) {
            Ok(()) => {
                if self.reading_id == Some(id)
                    && let Some(reading) = &mut self.reading
                {
                    reading.receipt = None;
                }
                if send {
                    self.mail_action_notice(tr("Sending a read receipt").into(), cx);
                    self.sync.update(cx, |hub, cx| hub.sync_now(cx));
                }
            }
            Err(error) => self.mail_action_notice(
                tr!(
                    "The receipt was not sent. {error}",
                    error = words::error_text(&error)
                ),
                cx,
            ),
        }
        cx.notify();
    }

    pub(super) fn reader_actions(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_junk = self
            .selection
            .cursor()
            .and_then(|message| self.mail.mailbox_of(message))
            .is_some_and(|id| {
                self.mailboxes
                    .iter()
                    .any(|row| row.id == id && row.kind == "junk")
            });
        let flagged = self
            .selection
            .cursor()
            .is_some_and(|id| self.mail.is_flagged(id));
        let actions = [
            (
                CommandId::OpenMessageWindow,
                "Open in new window",
                "open-message-window",
            ),
            (CommandId::ViewSource, "View source", "view-message-source"),
            (CommandId::SaveEml, "Save .eml", "save-message-eml"),
            (CommandId::PrintMail, "Print", "print-message"),
            (CommandId::SaveMailPdf, "Save PDF", "save-message-pdf"),
            (
                CommandId::ForwardAttached,
                "Forward as attachment",
                "forward-attached",
            ),
            (CommandId::EditAsNew, "Edit as new", "edit-message-as-new"),
            (CommandId::RedirectMessage, "Redirect", "redirect-message"),
            (CommandId::TagMessages, "Tag…", "tag-message"),
            (
                CommandId::ToggleFlagged,
                if flagged { "Remove flag" } else { "Flag" },
                "flag-message",
            ),
            (
                if is_junk {
                    CommandId::NotJunk
                } else {
                    CommandId::Junk
                },
                if is_junk { "Not Junk" } else { "Move to Junk" },
                "junk-message",
            ),
        ];
        div()
            .px_6()
            .py_2()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .flex()
            .flex_wrap()
            .gap_2()
            .children(actions.map(|(id, label, key)| {
                crate::message_actions::button(key, label, cx).on_press(cx.listener(
                    move |this, _, window, cx| {
                        this.action_menu = false;
                        this.execute_command(id, window, cx);
                    },
                ))
            }))
            .children(self.hygiene_actions(cx))
            .into_any_element()
    }

    /// Messages that will not leave by themselves, each with what can be done about it
    /// (backlogv2 S3.4).
    pub(super) fn stuck_send_rows(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.stuck_sends.is_empty() {
            return None;
        }
        let rows = self.stuck_sends.iter().map(|send| {
            let id = send.id;
            let subject = match send.subject.trim() {
                "" => tr("(No subject)").to_owned(),
                subject => subject.to_owned(),
            };
            let (heading, reason) = if send.maybe_sent {
                (
                    "May have been sent",
                    tr!("The connection was lost before the server answered. Ask the recipient, or look in Sent, before sending it again. ({reason})", reason = send.reason),
                )
            } else {
                ("Not sent", send.reason.clone())
            };
            let act = |label: &'static str, run: fn(&MailModel, i64) -> bool| {
                crate::message_actions::button((label, id as u64), label, cx).on_press(cx.listener(
                    move |this, _, _, cx| {
                        if run(&this.mail, id) {
                            this.sync.update(cx, |hub, cx| {
                                hub.local_mail_changed(cx);
                                hub.sync_now(cx);
                            });
                        }
                        cx.notify();
                    },
                ))
            };
            div()
                .py_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(style::text(heading, TextRole::SectionLabel, cx))
                .child(style::text(subject, TextRole::SidebarItem, cx).truncate())
                .child(
                    div()
                        .id(("stuck-send-reason", id as u64))
                        .child(style::text(reason, TextRole::ReadingMeta, cx).line_clamp(5)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .when(send.maybe_sent, |this| {
                            this.child(act("It arrived", MailModel::confirm_sent))
                        })
                        .child(act("Send again", MailModel::send_again))
                        .child(act("Move to Drafts", MailModel::cancel_scheduled_send)),
                )
        });
        Some(
            div()
                .id("stuck-sends")
                .flex_none()
                .max_h(px(260.))
                .overflow_y_scroll()
                .px_2()
                .pt_2()
                .border_t_1()
                .border_color(style::color(palette.colors.border_soft))
                .children(rows)
                .into_any_element(),
        )
    }

    /// Go to the nearest unread message below or above the current one, coming round from the
    /// other end of the list. False when nothing else is unread.
    pub(super) fn step_to_unread(
        &mut self,
        forward: bool,
        ids: &[i64],
        cx: &mut Context<Self>,
    ) -> bool {
        let unread: Vec<bool> = match &self.search {
            Some(search) => search.hits.iter().map(|hit| hit.unread).collect(),
            None => self.rows.iter().map(|row| row.unread).collect(),
        };
        let at = self
            .selection
            .cursor()
            .and_then(|id| ids.iter().position(|other| *other == id));
        let Some(found) = nearest_unread(&unread, at, forward) else {
            return false;
        };
        self.selection.select(ids[found]);
        self.reveal_cursor();
        self.load_reading(cx);
        true
    }

    /// Scroll the list just far enough to show the message the keyboard moved to.
    pub(super) fn reveal_cursor(&self) {
        let Some(id) = self.selection.cursor() else {
            return;
        };
        match &self.search {
            Some(search) => {
                let Some(at) = search.hits.iter().position(|hit| hit.id == id) else {
                    return;
                };
                // Each mailbox's results start with a header row.
                let headers = if search.grouped {
                    1 + search.hits[..=at]
                        .windows(2)
                        .filter(|pair| pair[0].mailbox_name != pair[1].mailbox_name)
                        .count()
                } else {
                    0
                };
                self.search_scroll
                    .scroll_to_item(at + headers, ScrollStrategy::Nearest);
            }
            None => {
                if let Some(at) = self.rows.iter().position(|row| row.id == id) {
                    self.list_scroll.scroll_to_item(at, ScrollStrategy::Nearest);
                }
            }
        }
    }

    pub(super) fn mark_all_mail_read(&mut self, cx: &mut Context<Self>) {
        if self.search.as_ref().is_some_and(|search| search.running) {
            return;
        }
        let criteria = match self.search.as_ref() {
            Some(search) => search.criteria.clone(),
            None => {
                let Some(box_) = self.mailboxes.get(self.selected_mailbox) else {
                    return;
                };
                SearchQuery {
                    mailbox_id: Some(box_.id),
                    ..Default::default()
                }
            }
        };
        // A dwell timer from the old reading snapshot must not queue a second read after the
        // batch, otherwise Undo would only reverse one of two writes to the same message.
        self.mark_read = None;
        let mail = self.mail.clone();
        let mark = cx
            .background_executor()
            .spawn_guarded(async move { mail.mark_matching_read(&criteria) });
        cx.spawn(async move |this, cx| {
            let result = mark.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(ops) if !ops.is_empty() => {
                        let label = tr!("Marked {ops} as read", ops = ops.len());
                        this.undo = Some(UndoBar {
                            ops,
                            label,
                            at: Instant::now(),
                        });
                        this.reading_id = None;
                        this.reload(cx);
                    }
                    Ok(_) => {}
                    Err(error) => this.mail_action_notice(
                        tr!("Couldn’t mark messages as read: {error}", error = error),
                        cx,
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn toggle_mail_flag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selection.cursor() else {
            return;
        };
        let flag = !self.mail.is_flagged(id);
        self.triage_selection(
            snail_core::triage::TriageAction::MarkFlagged(flag),
            if flag { "Flagged" } else { "Flag removed" },
            window,
            cx,
        );
    }

    pub(super) fn dragged_messages(&self, origin: i64) -> Vec<i64> {
        if self.selection.is_selected(origin) {
            self.selection.selected_ids()
        } else {
            vec![origin]
        }
    }

    pub(super) fn drop_mail_on_folder(
        &mut self,
        origin: i64,
        target: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The key that copies in the system's file manager.
        let held = window.modifiers();
        let copy = if cfg!(target_os = "macos") {
            held.alt
        } else {
            held.control
        };
        self.file_mail(origin, target, copy, cx);
    }

    /// Move or copy the dragged or selected messages to a folder of any account.
    pub(super) fn file_mail(
        &mut self,
        origin: i64,
        target: i64,
        copy: bool,
        cx: &mut Context<Self>,
    ) {
        let folder = if target == super::SAVED_MAIL {
            match self.mail.saved_mail_folder() {
                Ok(folder) => Some(folder),
                Err(error) => return self.mail_action_notice(words::error_text(&error), cx),
            }
        } else {
            self.mailboxes.iter().find(|row| row.id == target).cloned()
        };
        let Some(folder) = folder else {
            return;
        };
        let accounts = self.sync.clone();
        let destination = folder.account_id;
        let ids = self.dragged_messages(origin);
        // Dropping on a tag tags; the messages stay in their folder.
        if folder.kind == "tag" {
            if let Some(tag) = self.mail.tag(folder.account_id, folder.id) {
                self.apply_tag(folder.account_id, ids, tag, true, cx);
            }
            return;
        }
        let source = self
            .search
            .as_ref()
            .and_then(|search| search.criteria.mailbox_id)
            .or_else(|| {
                (self.search.is_none() && self.smart_mailbox.is_none())
                    .then(|| self.mailboxes.get(self.selected_mailbox).map(|row| row.id))
                    .flatten()
            });
        let mail = self.mail.clone();
        let move_name = words::mailbox(&snail_services::mailboxes::display_imap_name(&folder.name));
        let local = self.mail.is_local_account(destination);
        let elsewhere = self.mail.account_of(origin) != Some(destination);
        // A server gets its copy on the next sync, and a moved original waits for that.
        let uploads = !local && (elsewhere || copy && folder.kind != "label");
        let task = cx
            .background_executor()
            .spawn_guarded(async move { mail.move_to_folder(&ids, folder, source, copy) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(ops) if !ops.is_empty() => {
                    this.undo = Some(UndoBar {
                        ops,
                        label: match (copy, uploads) {
                            (false, false) => tr!("Moved to {folder}", folder = move_name),
                            (true, false) => tr!("Copied to {folder}", folder = move_name),
                            (false, true) => tr!("Moving to {folder}…", folder = move_name),
                            (true, true) => tr!("Copying to {folder}…", folder = move_name),
                        },
                        at: Instant::now(),
                    });
                    if uploads {
                        accounts.update(cx, |hub, cx| hub.sync_account_now(destination, cx));
                    }
                    this.reload(cx);
                }
                Ok(_) => {
                    this.mail_action_notice(tr("Those messages are there already.").into(), cx)
                }
                Err(error) => {
                    this.reload(cx);
                    this.mail_action_notice(words::error_text(&error), cx)
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn mail_action_notice(&mut self, label: String, cx: &mut Context<Self>) {
        self.undo = Some(UndoBar {
            ops: Vec::new(),
            label,
            at: Instant::now(),
        });
        cx.notify();
    }

    pub(super) fn drag_message_file(&self, row: i64, cx: &mut App) -> Option<ExternalDragPayload> {
        let mail = self.mail.clone();
        let ids = self.dragged_messages(row);
        crate::message_actions::drag_messages(&mail, &ids, cx)
    }

    pub(super) fn show_message_window(&self, id: i64, cx: &mut App) {
        if let Some((draft, hash, private)) = self.mail.draft_to_resume(id) {
            crate::compose::resume(self.mail.clone(), draft, id, hash, private, cx);
        } else {
            crate::local_message::open_stored(self.mail.clone(), id, cx);
        }
    }

    pub(super) fn extra_message_action(
        &mut self,
        action: CommandId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.action_menu = false;
        let Some(id) = self.selection.cursor() else {
            return;
        };
        crate::message_actions::run(action, self.mail.clone(), id, window, cx);
        cx.notify();
    }

    pub(super) fn show_folder_manager(&self, cx: &mut App) {
        crate::mailboxes::open(self.mail.clone(), cx);
    }

    pub(super) fn change_junk(&mut self, junk: bool, window: &mut Window, cx: &mut Context<Self>) {
        let action = if junk {
            snail_core::triage::TriageAction::Junk
        } else {
            snail_core::triage::TriageAction::NotJunk
        };
        self.triage_selection(
            action,
            if junk {
                "Moved to Junk"
            } else {
                "Moved out of Junk"
            },
            window,
            cx,
        );
    }
}

/// The next unread row after `at`, wrapping round, never `at` itself.
fn nearest_unread(unread: &[bool], at: Option<usize>, forward: bool) -> Option<usize> {
    let count = unread.len();
    let mut order: Vec<usize> = match at {
        Some(at) => (at + 1..count).chain(0..at).collect(),
        None => (0..count).collect(),
    };
    if !forward {
        order.reverse();
    }
    order.into_iter().find(|row| unread[*row])
}

#[cfg(test)]
mod tests {
    use super::nearest_unread;

    #[test]
    fn the_nearest_unread_message_comes_round_the_end_and_skips_the_current_one() {
        let unread = [true, false, true, false, false];
        assert_eq!(nearest_unread(&unread, Some(0), true), Some(2));
        assert_eq!(nearest_unread(&unread, Some(3), true), Some(0));
        assert_eq!(nearest_unread(&unread, Some(1), false), Some(0));
        assert_eq!(nearest_unread(&unread, Some(0), false), Some(2));
        assert_eq!(nearest_unread(&unread, None, true), Some(0));
        assert_eq!(nearest_unread(&[false, true], Some(1), true), None);
        assert_eq!(nearest_unread(&[], None, true), None);
    }
}
