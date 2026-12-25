use super::*;
use crate::mail_model::ContactAccess;
use crate::style::px;
use snail_ui::tr;
use snail_ui::words::tr;

pub(super) struct PersonScope {
    pub(super) name: String,
    pub(super) addresses: Vec<String>,
}

impl Shell {
    pub(super) fn sender_header(
        &self,
        reading: &Reading,
        avatar_identity: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let sender = reading.sender_contact.as_ref();
        let display = sender
            .and_then(|contact| contact.name())
            .unwrap_or(&reading.from);
        let avatar = if let Some(photo) = &reading.sender_photo {
            img(photo.clone())
                .flex_none()
                .size(px(32.))
                .rounded_full()
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        } else {
            avatar(avatar_identity, display, 32.0, cx)
        };
        let meta = if sender.and_then(|sender| sender.saved.as_ref()).is_some()
            && let Some(sender) = sender
        {
            format!("{} · {}", sender.address, reading.meta)
        } else {
            reading.meta.clone()
        };
        let identity = div().flex().items_center().gap_3().child(avatar).child(
            div()
                .flex()
                .min_w_0()
                .flex_col()
                .child(style::text(display.to_owned(), TextRole::ReadingSenderName, cx).truncate())
                .child(style::text(meta, TextRole::ReadingMeta, cx).truncate()),
        );
        if sender.is_none() {
            return identity.into_any_element();
        }
        div()
            .id("sender-contact")
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .max_w_full()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(|this, _, _, cx| this.toggle_sender_card(cx)))
            .child(identity)
            .child(style::text(
                if self.sender_card_open { "▴" } else { "▾" },
                TextRole::ReadingMeta,
                cx,
            ))
            .into_any_element()
    }

    pub(super) fn sender_contact_card(
        &self,
        reading: &Reading,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(contact) = reading.sender_contact.as_ref() else {
            return div().into_any_element();
        };
        let palette = style::palette(cx);
        let address = contact.address.clone();
        let copy_address = address.clone();
        let name = contact.name().map(str::to_owned);
        let mut addresses = vec![address.clone()];
        let mut phones = Vec::new();
        if let Some(saved) = &contact.saved {
            addresses.extend(
                saved
                    .emails
                    .iter()
                    .filter(|other| !other.eq_ignore_ascii_case(&address))
                    .cloned(),
            );
            phones.extend(saved.phones.clone());
        }
        let note = contact.saved.as_ref().and_then(|saved| saved.note.clone());
        let compose_from = contact
            .account
            .as_ref()
            .filter(|row| matches!(row.kind.as_str(), "gmail" | "icloud" | "imap" | "microsoft"))
            .map(|row| row.address.clone());
        let provider = contact
            .account
            .as_ref()
            .map(|account| account.kind.as_str());
        let add_label = match (provider, contact.access) {
            (Some("gmail"), Some(ContactAccess::Create)) => Some("Add to Google Contacts"),
            (Some("icloud"), _) => Some("Add to iCloud Contacts"),
            (Some("gmail") | None, _) => None,
            _ => Some("Add to contacts"),
        };
        let search_name = name.clone().unwrap_or_else(|| address.clone());
        let search_addresses = addresses.clone();
        let compose_mail = self.mail.clone();
        let already_saved = contact.saved.is_some();
        let text_row = |value: String| style::text(value, TextRole::ReadingMeta, cx).truncate();
        div()
            .px_3()
            .py_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .bg(style::color(palette.colors.chrome))
            .max_w(px(680.))
            .child(style::text(
                if already_saved {
                    "Saved contact"
                } else {
                    "Sender details"
                },
                TextRole::ButtonLabel,
                cx,
            ))
            .child(
                div()
                    .id("sender-contact-details")
                    .max_h(px(126.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(addresses.into_iter().map(text_row))
                    .children(phones.into_iter().map(|phone| {
                        style::text(
                            tr!("Phone · {number}", number = phone),
                            TextRole::ReadingMeta,
                            cx,
                        )
                        .truncate()
                    }))
                    .when_some(note, |this, note| {
                        this.child(style::text(note, TextRole::ReadingMeta, cx))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        crate::message_actions::button("contact-copy", "Copy address", cx)
                            .on_press(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    copy_address.clone(),
                                ));
                                this.sender_card_status = Some(tr("Address copied.").into());
                                cx.notify();
                            })),
                    )
                    .child(
                        crate::message_actions::button("contact-compose", "New message", cx)
                            .on_press(move |_, _, cx| {
                                crate::compose::open(
                                    compose_mail.clone(),
                                    snail_core::compose::Draft {
                                        from_addr: compose_from.clone(),
                                        to: vec![snail_core::mime::Recipient {
                                            address: address.clone(),
                                            name: name.clone(),
                                        }],
                                        ..Default::default()
                                    },
                                    cx,
                                )
                            }),
                    )
                    .child(
                        crate::message_actions::button(
                            "contact-history",
                            "Mail with this person",
                            cx,
                        )
                        .on_press(cx.listener(
                            move |this, _, window, cx| {
                                this.open_person_mail(
                                    search_name.clone(),
                                    search_addresses.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )),
                    )
                    .when_some(
                        add_label.filter(|_| !already_saved && !self.sender_card_busy),
                        |this, label| {
                            this.child(
                                crate::message_actions::button("contact-add", label, cx).on_press(
                                    cx.listener(|this, _, _, cx| this.add_sender_to_contacts(cx)),
                                ),
                            )
                        },
                    )
                    .when(
                        !already_saved
                            && provider == Some("gmail")
                            && contact.access != Some(ContactAccess::Create),
                        |this| {
                            this.child(
                                crate::message_actions::button(
                                    "contact-permission",
                                    "Set up Google Contacts",
                                    cx,
                                )
                                .on_press(cx.listener(
                                    |this, _, _, cx| {
                                        this.workspace = WorkspaceMode::Settings;
                                        this.settings_workspace
                                            .update(cx, |settings, cx| settings.show_accounts(cx));
                                        cx.notify();
                                    },
                                )),
                            )
                        },
                    ),
            )
            .when_some(self.sender_card_status.as_ref(), |this, status| {
                this.child(style::text(status.clone(), TextRole::ReadingMeta, cx))
            })
            .into_any_element()
    }

    fn toggle_sender_card(&mut self, cx: &mut Context<Self>) {
        self.sender_card_open = !self.sender_card_open;
        cx.notify();
        if !self.sender_card_open || self.sender_card_busy {
            return;
        }
        let Some(id) = self.reading_id else { return };
        let Some(contact) = self
            .reading
            .as_ref()
            .and_then(|r| r.sender_contact.as_ref())
        else {
            return;
        };
        let address = contact.address.clone();
        let name = contact.header_name.clone();
        let mail = self.mail.clone();
        let generation = self.generation;
        let task = cx
            .background_executor()
            .spawn_guarded(async move { mail.sender_contact(id, &address, name) });
        cx.spawn(async move |this, cx| {
            let contact = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation || this.sender_card_busy {
                    return;
                }
                if let (Some(reading), Some(mut contact)) = (&mut this.reading, contact) {
                    reading.sender_photo = contact
                        .photo
                        .take()
                        .map(|(w, h, bytes)| crate::html_view::render_image(w, h, bytes));
                    reading.sender_contact = Some(contact);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn add_sender_to_contacts(&mut self, cx: &mut Context<Self>) {
        if self.sender_card_busy {
            return;
        }
        let Some(sender) = self
            .reading
            .as_ref()
            .and_then(|r| r.sender_contact.as_ref())
        else {
            return;
        };
        let Some(account) = sender.account.clone() else {
            return;
        };
        let address = sender.address.clone();
        let name = sender.header_name.clone();
        let generation = self.generation;
        self.sender_card_busy = true;
        self.sender_card_status = Some(tr("Adding contact…").into());
        let mail = self.mail.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            mail.add_sender_contact(&account, &address, name.as_deref())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.sender_card_busy = false;
                this.sender_card_status = Some(match result {
                    Ok(saved) => {
                        if let Some(sender) = this
                            .reading
                            .as_mut()
                            .and_then(|r| r.sender_contact.as_mut())
                        {
                            sender.saved = Some(saved);
                        }
                        tr("Added to contacts.").into()
                    }
                    Err(error) => tr!("Could not add contact. {error}", error = error),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn open_person_mail(
        &mut self,
        name: String,
        addresses: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sender_card_open = false;
        self.workspace = WorkspaceMode::Mail;
        self.time_scope = None;
        self.month_picker = None;
        self.month_detail = None;
        self.event_narrow = None;
        self.smart_mailbox = None;
        self.quick = Default::default();
        self.search_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.search_query.clear();
        self.person_narrow = Some(PersonScope { name, addresses });
        self.selection = Selection::new();
        self.reading = None;
        self.reading_id = None;
        self.run_search(cx);
        cx.notify();
    }
}
