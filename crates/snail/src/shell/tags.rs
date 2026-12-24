//! Tags in the list, the reader and the tag picker (backlogv2 S7.3). Gmail labels are the same
//! thing here: marks on a message that leave it where it is.
use super::*;
use crate::reach;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};

/// The tag picker: what is on the chosen messages, and the highlighted row. The row after the last
/// tag makes a new one.
pub(super) struct TagPicker {
    messages: Vec<i64>,
    account: i64,
    tags: Vec<(Tag, bool)>,
    selected: usize,
    /// The name being typed for a new tag.
    name: Option<Entity<InputState>>,
    /// Gmail makes its labels under Manage folders.
    can_create: bool,
    _typed: Option<Subscription>,
}

/// A tag's name on its colour, tinted enough to read on both themes.
pub(super) fn chip(tag: &Tag, cx: &App) -> Div {
    let colour = tag.colour;
    div()
        .flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .max_w(px(140.0))
        .px(px(6.0))
        .rounded(px(style::palette(cx).radii.label))
        .bg(rgba((colour << 8) | 0x24))
        .child(dot(colour))
        .child(style::text(tag.name.clone(), TextRole::RowTimestamp, cx).truncate())
}

pub(super) fn dot(colour: u32) -> Div {
    div()
        .flex_none()
        .size(px(8.0))
        .rounded_full()
        .bg(rgb(colour))
}

impl Shell {
    pub(super) fn open_tag_picker(&mut self, cx: &mut Context<Self>) {
        let messages = self.selection.selected_ids();
        let Some(account) = self
            .selection
            .cursor()
            .or_else(|| messages.first().copied())
            .and_then(|id| self.mail.account_of(id))
        else {
            return;
        };
        match self.mail.tag_choices(account, &messages) {
            Ok((messages, tags, can_create)) => {
                self.action_menu = false;
                self.move_picker = None;
                self.tag_picker = Some(TagPicker {
                    messages,
                    account,
                    tags,
                    selected: 0,
                    name: None,
                    can_create,
                    _typed: None,
                });
            }
            Err(error) => {
                self.mail_action_notice(tr!("Couldn’t read the tags: {error}", error = error), cx)
            }
        }
        cx.notify();
    }

    /// Keys while the picker is open. Returns whether the picker used the command.
    pub(super) fn tag_picker_command(
        &mut self,
        id: CommandId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(picker) = &mut self.tag_picker else {
            return false;
        };
        let rows = picker.tags.len() + usize::from(picker.can_create);
        match id {
            CommandId::PreviousMessage => {
                picker.selected = (picker.selected + rows.max(1) - 1) % rows.max(1);
            }
            CommandId::NextMessage => picker.selected = (picker.selected + 1) % rows.max(1),
            CommandId::ConfirmSelection => {
                let selected = picker.selected;
                self.toggle_tag(selected, window, cx);
            }
            CommandId::Cancel | CommandId::TagMessages => {
                self.close_tag_picker(window, cx);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    fn close_tag_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tag_picker = None;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    fn toggle_tag(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.tag_picker else {
            return;
        };
        picker.selected = row;
        let Some((tag, on)) = picker.tags.get(row).cloned() else {
            self.name_new_tag(window, cx);
            return;
        };
        let (messages, account) = (picker.messages.clone(), picker.account);
        self.apply_tag(account, messages, tag, !on, cx);
    }

    fn name_new_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Name of the new tag")));
        let typed = cx.subscribe_in(
            &name,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_tag(window, cx);
                }
            },
        );
        name.update(cx, |name, cx| name.focus(window, cx));
        if let Some(picker) = &mut self.tag_picker {
            picker.name = Some(name);
            picker._typed = Some(typed);
        }
        cx.notify();
    }

    fn create_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &self.tag_picker else {
            return;
        };
        let Some(name) = picker.name.as_ref().map(|name| name.read(cx).value()) else {
            return;
        };
        let (messages, account) = (picker.messages.clone(), picker.account);
        match self.mail.new_tag(account, &name) {
            Ok(tag) => {
                self.close_tag_picker(window, cx);
                self.apply_tag(account, messages, tag, true, cx);
            }
            Err(error) => self.mail_action_notice(words::error_text(&error), cx),
        }
    }

    pub(super) fn apply_tag(
        &mut self,
        account: i64,
        messages: Vec<i64>,
        tag: Tag,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let mail = self.mail.clone();
        let label = if on {
            tr!("Tagged {name}", name = tag.name)
        } else {
            tr!("Removed the tag {name}", name = tag.name)
        };
        let task = cx
            .background_executor()
            .spawn_guarded(async move { mail.set_tag(account, &messages, &tag, on) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(ops) if !ops.is_empty() => {
                        this.undo = Some(UndoBar {
                            ops,
                            label,
                            at: Instant::now(),
                        });
                    }
                    Ok(_) => {}
                    Err(error) => this.mail_action_notice(words::error_text(&error), cx),
                }
                if let Some(picker) = &mut this.tag_picker
                    && let Ok((_, tags, _)) =
                        this.mail.tag_choices(picker.account, &picker.messages)
                {
                    picker.tags = tags;
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The tags on the open message, under its sender. A click opens the picker.
    pub(super) fn reading_tags(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tags = self.row_tags.get(&self.reading_id?)?;
        let mut line = div().flex().flex_wrap().gap_2();
        for (index, tag) in tags.iter().enumerate() {
            line = line.child(
                div()
                    .id(("reading-tag", index))
                    .cursor_pointer()
                    .child(chip(tag, cx))
                    .on_press(cx.listener(|this, _, _, cx| this.open_tag_picker(cx))),
            );
        }
        Some(line.into_any_element())
    }

    pub(super) fn tag_picker_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.tag_picker.as_ref()?;
        let palette = style::palette(cx);
        let mut card = div()
            .id("tag-picker")
            .occlude()
            .w(px(280.0))
            .max_h(px(400.0))
            .overflow_y_scroll()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border))
            .bg(style::color(palette.colors.card))
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().px_3().py_1().child(style::text(
                match picker.messages.len() {
                    1 => tr("Tags").to_string(),
                    count => trn!(count, "Tags on {count} message", "Tags on {count} messages"),
                },
                TextRole::SectionLabel,
                cx,
            )));
        let row = |index: usize| {
            div()
                .id(("tag-choice", index))
                .px_3()
                .py_2()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .rounded(px(palette.radii.button))
                .when(index == picker.selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
        };
        for (index, (tag, on)) in picker.tags.iter().enumerate() {
            card =
                card.child(
                    row(index)
                        .child(dot(tag.colour))
                        .child(div().flex_1().min_w_0().child(
                            style::text(tag.name.clone(), TextRole::SidebarItem, cx).truncate(),
                        ))
                        .when(*on, |this| {
                            this.child(style::text("✓", TextRole::SidebarItem, cx))
                        })
                        .on_press(cx.listener(move |this, _, window, cx| {
                            this.toggle_tag(index, window, cx)
                        })),
                );
        }
        if let Some(name) = &picker.name {
            card = card.child(div().px_2().py_1().child(reach::field(name)));
        } else if picker.can_create {
            let index = picker.tags.len();
            card = card.child(
                row(index)
                    .child(style::text("New tag…", TextRole::SidebarItem, cx))
                    .on_press(
                        cx.listener(move |this, _, window, cx| this.toggle_tag(index, window, cx)),
                    ),
            );
        } else if picker.tags.is_empty() {
            card = card.child(div().px_3().py_2().child(style::text(
                "This account has no labels yet. Make one under Manage folders.",
                TextRole::ReadingMeta,
                cx,
            )));
        }
        Some(
            div()
                .absolute()
                .bottom(px(56.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(card.on_mouse_down_out(
                    cx.listener(|this, _, window, cx| this.close_tag_picker(window, cx)),
                ))
                .into_any_element(),
        )
    }
}
