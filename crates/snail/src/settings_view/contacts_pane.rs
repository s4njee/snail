//! Settings → Contacts (backlogv2 S8.2, S6.3): the address book on this computer, which can be
//! edited and imported into, beside the contacts synced from accounts, which cannot.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::contacts::{Contact, email_key};
use snail_ui::text::TextRole;

use super::{confirm_block, labelled_button, primary_button};
use crate::mail_model::BookContact;
use crate::settings_model::SettingsModel;
use crate::style;

const SHOWN: u32 = 200;

pub struct ContactsPane {
    model: SettingsModel,
    search: Entity<InputState>,
    name: Entity<InputState>,
    emails: Entity<InputState>,
    phones: Entity<InputState>,
    note_field: Entity<TextareaState>,
    people: Vec<BookContact>,
    total: usize,
    /// The contact being edited; one without an id is new.
    editing: Option<Contact>,
    deleting: Option<String>,
    importing: bool,
    loads: u64,
    note: Option<String>,
    _search_changed: Subscription,
}

/// Values separated by commas or semicolons, as typed.
fn values(text: &str) -> Vec<String> {
    text.split([',', ';', '\n'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

impl ContactsPane {
    pub fn new(model: SettingsModel, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut input = |placeholder: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(placeholder)))
        };
        let search = input("Find by name, address or number");
        let name = input("Name");
        let emails = input("One or more, separated by commas");
        let phones = input("One or more, separated by commas");
        let note_field = cx.new(|cx| TextareaState::new(window, cx).placeholder(tr("Note")));
        let search_changed = cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reload(cx);
            }
        });
        Self {
            model,
            search,
            name,
            emails,
            phones,
            note_field,
            people: Vec::new(),
            total: 0,
            editing: None,
            deleting: None,
            importing: false,
            loads: 0,
            note: None,
            _search_changed: search_changed,
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.loads += 1;
        let load = self.loads;
        let model = self.model.clone();
        let query = self.search.read(cx).value().to_string();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.address_book(&query, SHOWN) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // An older search must not replace a newer one.
                if this.loads != load {
                    return;
                }
                match result {
                    Ok((people, total)) => {
                        this.people = people;
                        this.total = total;
                    }
                    Err(error) => {
                        this.note = Some(tr!(
                            "Could not load contacts. {error}",
                            error = words::error_text(&error)
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn edit(&mut self, contact: Contact, window: &mut Window, cx: &mut Context<Self>) {
        for (input, text) in [
            (&self.name, contact.name.clone().unwrap_or_default()),
            (&self.emails, contact.emails.join(", ")),
            (&self.phones, contact.phones.join(", ")),
        ] {
            input.update(cx, |state, cx| state.set_value(text, window, cx));
        }
        let note = contact.note.clone().unwrap_or_default();
        self.note_field
            .update(cx, |state, cx| state.set_value(note, window, cx));
        self.name.update(cx, |state, cx| state.focus(window, cx));
        self.editing = Some(contact);
        self.deleting = None;
        self.note = None;
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else {
            return;
        };
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let emails = values(&text(&self.emails));
        if let Some(bad) = emails.iter().find(|email| email_key(email).is_none()) {
            self.note = Some(tr!("“{bad}” is not an email address.", bad = bad));
            cx.notify();
            return;
        }
        let contact = Contact {
            remote_id: editing.remote_id.clone(),
            name: Some(text(&self.name)),
            emails,
            phones: values(&text(&self.phones)),
            note: Some(self.note_field.read(cx).value().to_string()),
            photo: None,
        };
        match self.model.save_contact(contact) {
            Ok(()) => {
                self.editing = None;
                self.note = Some(tr("Contact saved").into());
                self.reload(cx);
            }
            Err(error) => self.note = Some(words::error_text(&error)),
        }
        cx.notify();
    }

    fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        self.deleting = None;
        self.note = Some(match self.model.delete_contact(id) {
            Ok(()) => tr("Contact deleted").into(),
            Err(error) => tr!(
                "Could not delete the contact. {error}",
                error = words::error_text(&error)
            ),
        });
        self.reload(cx);
        cx.notify();
    }

    fn import(&mut self, cx: &mut Context<Self>) {
        if self.importing {
            return;
        }
        let pick = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr("Import contacts").into()),
        });
        self.importing = true;
        self.note = None;
        let model = self.model.clone();
        cx.spawn(async move |this, cx| {
            let result = match pick.await {
                Ok(Ok(Some(paths))) => cx
                    .background_executor()
                    .spawn_guarded(async move { model.import_contacts(&paths) })
                    .await
                    .map(Some),
                Ok(Ok(None)) => Ok(None),
                _ => Err(anyhow::anyhow!("Could not open a file picker.")),
            };
            this.update(cx, |this, cx| {
                this.importing = false;
                this.note = match result {
                    Ok(Some(done)) => Some(tr!(
                        "{added} added, {updated} updated, {unchanged} already here",
                        added = done.added,
                        updated = done.updated,
                        unchanged = done.unchanged
                    )),
                    Ok(None) => None,
                    Err(error) => Some(words::error_text(&error)),
                };
                this.reload(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn editor(&self, contact: &Contact, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let field = |label: &'static str, input: AnyElement, cx: &App| {
            div()
                .flex()
                .items_start()
                .gap_3()
                .child(div().w(px(130.0)).pt_1().flex_none().child(style::text(
                    label,
                    TextRole::ButtonLabel,
                    cx,
                )))
                .child(div().w(px(380.0)).child(input))
        };
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text(
                if contact.remote_id.is_empty() {
                    "New contact"
                } else {
                    "Edit contact"
                },
                TextRole::EventTitle,
                cx,
            ))
            .child(field(
                "Name",
                reach::field(&self.name).named("Name").into_any_element(),
                cx,
            ))
            .child(field(
                "Email addresses",
                reach::field(&self.emails)
                    .named("Email addresses")
                    .into_any_element(),
                cx,
            ))
            .child(field(
                "Phone numbers",
                reach::field(&self.phones)
                    .named("Phone numbers")
                    .into_any_element(),
                cx,
            ))
            .child(field(
                "Note",
                reach::text_area(&self.note_field)
                    .h(px(90.0))
                    .into_any_element(),
                cx,
            ))
            .when_some(self.note.clone(), |this, note| {
                this.child(style::text(note, TextRole::ReadingMeta, cx))
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        primary_button("Save contact", palette, cx)
                            .on_press(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .child(
                        labelled_button("contact-cancel".into(), "Cancel", palette, cx).on_press(
                            cx.listener(|this, _, _, cx| {
                                this.editing = None;
                                this.note = None;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn row(&self, person: &BookContact, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let contact = &person.contact;
        let id = contact.remote_id.clone();
        let title = contact
            .name
            .clone()
            .or_else(|| contact.emails.first().cloned())
            .or_else(|| contact.phones.first().cloned())
            .unwrap_or_default();
        let details: Vec<String> = contact
            .emails
            .iter()
            .chain(&contact.phones)
            .filter(|value| **value != title)
            .cloned()
            .collect();
        let mut buttons = div().flex().flex_none().items_center().gap_2();
        match &person.account {
            Some(account) => {
                buttons = buttons.child(style::text(account.clone(), TextRole::ReadingMeta, cx));
            }
            None => {
                let (edited, asked) = (contact.clone(), id.clone());
                buttons = buttons
                    .child(
                        labelled_button(format!("contact-edit-{id}"), "Edit", palette, cx)
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.edit(edited.clone(), window, cx)
                            })),
                    )
                    .child(
                        labelled_button(format!("contact-delete-{id}"), "Delete…", palette, cx)
                            .on_press(cx.listener(move |this, _, _, cx| {
                                this.deleting = Some(asked.clone());
                                cx.notify();
                            })),
                    );
            }
        }
        let deleting = person.account.is_none() && self.deleting.as_deref() == Some(&id);
        div()
            .py_3()
            .flex()
            .flex_col()
            .gap_2()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(style::text(title.clone(), TextRole::EventTitle, cx).truncate())
                            .when(!details.is_empty(), |this| {
                                this.child(style::text(
                                    details.join(" · "),
                                    TextRole::ReadingMeta,
                                    cx,
                                ))
                            })
                            .when_some(contact.note.clone(), |this, note| {
                                this.child(
                                    style::text(note, TextRole::ReadingMeta, cx).line_clamp(2),
                                )
                            }),
                    )
                    .child(buttons),
            )
            .when(deleting, |this| {
                this.child(confirm_block(
                    tr!(
                        "Delete {title} from the address book on this computer?",
                        title = title
                    ),
                    labelled_button(format!("contact-yes-{id}"), "Delete contact", palette, cx)
                        .on_press(cx.listener(move |this, _, _, cx| this.delete(&id, cx))),
                    labelled_button("contact-no".into(), "Cancel", palette, cx).on_press(
                        cx.listener(|this, _, _, cx| {
                            this.deleting = None;
                            cx.notify();
                        }),
                    ),
                    palette,
                    cx,
                ))
            })
            .into_any_element()
    }
}

impl Render for ContactsPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let searching = !self.search.read(cx).value().trim().is_empty();
        let summary = match (self.total, self.people.len()) {
            (0, _) if searching => tr("Nobody matches.").to_string(),
            (0, _) => tr("No contacts yet. Add one, import a file from another program, or connect an account that has contacts.").to_string(),
            (total, shown) if shown < total => tr!("The first {shown} of {total} contacts", shown = shown, total = total),
            (total, _) => trn!(total, "{count} contact", "{count} contacts"),
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(300.0)).child(reach::field(&self.search)))
                    .child(
                        labelled_button("contact-new".into(), "New contact", palette, cx).on_press(
                            cx.listener(|this, _, window, cx| {
                                this.edit(Contact::default(), window, cx)
                            }),
                        ),
                    )
                    .child(
                        labelled_button(
                            "contact-import".into(),
                            if self.importing {
                                "Importing…"
                            } else {
                                "Import a file…"
                            },
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(|this, _, _, cx| this.import(cx))),
                    ),
            )
            .when_some(
                self.note.clone().filter(|_| self.editing.is_none()),
                |this, note| {
                    this.child(
                        div()
                            .px_4()
                            .py_2()
                            .rounded(px(palette.radii.card))
                            .bg(style::color(palette.colors.sunken))
                            .child(style::text(note, TextRole::ReadingMeta, cx)),
                    )
                },
            )
            .when_some(self.editing.clone(), |this, contact| {
                this.child(self.editor(&contact, cx))
            })
            .child(style::text(summary, TextRole::ReadingMeta, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .children(self.people.iter().map(|person| self.row(person, cx))),
            )
    }
}
