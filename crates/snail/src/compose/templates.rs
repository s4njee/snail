//! Templates in the compose window (backlogv2 S7.8): start from one, or keep this message as one.

use super::*;
use crate::mail_model::Template;
use snail_ui::{tr, words};

impl Compose {
    pub(super) fn toggle_templates(&mut self, cx: &mut Context<Self>) {
        self.templates = match self.templates {
            Some(_) => None,
            None => Some(self.mail.templates()),
        };
        self.template_note = None;
        cx.notify();
    }

    /// Put the template at the caret. The subject is filled only when there is none, so a reply
    /// keeps its own.
    fn use_template(&mut self, template: &Template, window: &mut Window, cx: &mut Context<Self>) {
        if self.preparing_pgp || self.send_at.is_some() {
            return;
        }
        self.templates = None;
        if self.subject.read(cx).value().trim().is_empty() {
            let subject = template.subject.clone();
            self.subject
                .update(cx, |state, cx| state.set_value(subject, window, cx));
        }
        let body = self.body.read(cx).value();
        // Formatting needs the HTML view, but words already typed as plain text would lose their
        // line breaks there. Keep them, and take only the template's words.
        self.rich |= template.rich && body.trim().is_empty();
        let text = compose::template_text(&template.body, template.rich, self.rich);
        self.body.update(cx, |state, cx| {
            state.focus(window, cx);
            state.insert(text, window, cx);
        });
        self.mark_dirty(cx);
    }

    fn keep_template(&mut self, cx: &mut Context<Self>) {
        let subject = self.subject.read(cx).value().to_string();
        let body = self.body.read(cx).value().to_string();
        let body = if self.rich {
            body
        } else {
            let signature = signature_for(&self.mail, self.draft.from_addr.as_deref(), cx);
            compose::template_body(&body, signature.as_deref())
        };
        self.template_note = Some(match self.mail.save_template(&subject, &body, self.rich) {
            Ok(false) => tr!("Saved as “{subject}”.", subject = subject.trim()),
            Ok(true) => tr!("Replaced “{subject}”.", subject = subject.trim()),
            Err(error) => words::error_text(&error),
        });
        self.templates = Some(self.mail.templates());
        cx.notify();
    }

    pub(super) fn templates_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let templates = self.templates.clone()?;
        let palette = style::palette(cx);
        let empty = templates.is_empty();
        Some(
            div()
                .id("compose-templates")
                .flex_none()
                .max_h(px(200.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .px_5()
                .py_2()
                .gap_1()
                .bg(style::color(palette.colors.card))
                .border_t_1()
                .border_color(style::color(palette.colors.border_soft))
                .when(empty, |this| {
                    this.child(style::text(
                        "No templates yet. Write a message, give it a subject and save it here.",
                        TextRole::ReadingMeta,
                        cx,
                    ))
                })
                .children(templates.into_iter().map(|template| {
                    let id = template.id;
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id(("compose-template", id as u64))
                                .flex_1()
                                .min_w_0()
                                .px_2()
                                .py_1()
                                .rounded(px(palette.radii.control))
                                .cursor_pointer()
                                .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
                                .child(
                                    style::text(template.name.clone(), TextRole::ButtonLabel, cx)
                                        .truncate(),
                                )
                                .on_press(cx.listener(move |this, _, window, cx| {
                                    this.use_template(&template, window, cx)
                                })),
                        )
                        .child(
                            crate::message_actions::button(
                                ("compose-template-delete", id as u64),
                                "Delete",
                                cx,
                            )
                            .on_press(cx.listener(
                                move |this, _, _, cx| {
                                    this.template_note =
                                        this.mail.delete_template(id).err().map(|error| {
                                            tr!(
                                                "It was not deleted. {error}",
                                                error = words::error_text(&error)
                                            )
                                        });
                                    this.templates = Some(this.mail.templates());
                                    cx.notify();
                                },
                            )),
                        )
                }))
                .children(
                    self.template_note
                        .clone()
                        .map(|note| style::text(note, TextRole::ReadingMeta, cx)),
                )
                .child(
                    crate::message_actions::button(
                        "compose-template-save",
                        "Save this message as a template",
                        cx,
                    )
                    .on_press(cx.listener(|this, _, _, cx| this.keep_template(cx))),
                )
                .into_any_element(),
        )
    }
}
