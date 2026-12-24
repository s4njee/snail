//! Settings → From addresses (backlogv2 S7.2): every address each account can send from, with
//! its own name, reply-to and signature.

use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};

use snail_ui::text::{Family, TextRole};

use super::{SettingsWorkspace, labelled_button, primary_button};
use crate::settings;
use crate::settings_model::{SettingsAccount, SettingsIdentity};
use crate::style;

fn sends_mail(account: &SettingsAccount) -> bool {
    matches!(
        account.kind.as_str(),
        "gmail" | "icloud" | "imap" | "microsoft"
    )
}

impl SettingsWorkspace {
    fn identity(&self) -> Option<(&SettingsAccount, &SettingsIdentity)> {
        let id = self.selected_identity?;
        self.accounts.iter().find_map(|account| {
            account
                .identities
                .iter()
                .find(|identity| identity.id == id)
                .map(|identity| (account, identity))
        })
    }

    fn select_identity(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_identity = Some(id);
        let (name, reply_to, signature) = self
            .identity()
            .map(|(_, identity)| {
                (
                    identity.display_name.clone().unwrap_or_default(),
                    identity.reply_to.clone().unwrap_or_default(),
                    identity.signature.clone(),
                )
            })
            .unwrap_or_default();
        self.identity_name
            .update(cx, |state, cx| state.set_value(name, window, cx));
        self.identity_reply_to
            .update(cx, |state, cx| state.set_value(reply_to, window, cx));
        self.signature
            .update(cx, |state, cx| state.set_value(signature, window, cx));
        self.notice = None;
        self.error = None;
        cx.notify();
    }

    fn save_identity(&mut self, cx: &mut Context<Self>) {
        let Some((id, address)) = self
            .identity()
            .map(|(_, identity)| (identity.id, identity.address.clone()))
        else {
            return;
        };
        let name = self.identity_name.read(cx).value().to_string();
        let reply_to = self.identity_reply_to.read(cx).value().to_string();
        let signature = self.signature.read(cx).value().to_string();
        let saved = self
            .model
            .update_identity(id, &name, &reply_to)
            .and_then(|_| self.model.set_signature(id, &signature));
        if saved.is_ok() {
            settings::set_signature(&address, signature, cx);
        }
        self.identity_result(saved, tr!("{address} saved", address = address), cx);
    }

    fn identity_result(
        &mut self,
        result: anyhow::Result<()>,
        done: String,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                self.reload();
                self.notice = Some(done);
                self.error = None;
            }
            Err(error) => {
                self.notice = None;
                self.error = Some(words::error_text(&error));
            }
        }
        cx.notify();
    }

    fn add_address(&mut self, account: i64, window: &mut Window, cx: &mut Context<Self>) {
        let address = self.new_address.read(cx).value().trim().to_string();
        match self.model.add_identity(account, &address) {
            Ok(id) => {
                self.new_address
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.reload();
                self.select_identity(id, window, cx);
                self.notice = Some(tr!("{address} added", address = address));
            }
            Err(error) => {
                self.notice = None;
                self.error = Some(words::error_text(&error));
            }
        }
        cx.notify();
    }

    fn remove_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((own, id, address)) = self.identity().and_then(|(account, identity)| {
            let own = account
                .identities
                .iter()
                .find(|row| row.address.eq_ignore_ascii_case(&account.address))?;
            Some((own.id, identity.id, identity.address.clone()))
        }) else {
            return;
        };
        let removed = self.model.delete_identity(id);
        let done = removed.is_ok();
        self.identity_result(removed, tr!("{address} removed", address = address), cx);
        if done {
            self.select_identity(own, window, cx);
            self.notice = Some(tr!("{address} removed", address = address));
        }
    }

    fn read_gmail_addresses(&mut self, account: i64, cx: &mut Context<Self>) {
        if self.reading_addresses.is_some() {
            return;
        }
        self.reading_addresses = Some(account);
        self.error = None;
        self.notice = Some(tr("Reading addresses from Gmail…").into());
        let task = self
            .sync
            .update(cx, |hub, cx| hub.read_send_as(account, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.reading_addresses = None;
                match result {
                    Ok((added, unknown)) => {
                        this.reload();
                        this.notice = Some(read_summary(&added, &unknown));
                    }
                    Err(error) => {
                        this.notice = None;
                        this.error = Some(tr!(
                            "Could not read addresses from Gmail. {error}",
                            error = error
                        ));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn addresses_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut content = div().flex().flex_col().gap_5();
        let accounts: Vec<&SettingsAccount> = self
            .accounts
            .iter()
            .filter(|account| sends_mail(account))
            .collect();
        if accounts.is_empty() {
            return content
                .child(style::text(
                    "Add a mail account first.",
                    TextRole::ReadingMeta,
                    cx,
                ))
                .into_any_element();
        }
        let several = accounts.len() > 1;
        for account in &accounts {
            let account_id = account.id;
            let mut chips = div().flex().flex_wrap().items_center().gap_2();
            for identity in &account.identities {
                let selected = self.selected_identity == Some(identity.id);
                let id = identity.id;
                let label = if identity.is_default && account.identities.len() > 1 {
                    tr!("{address} · default", address = identity.address)
                } else {
                    identity.address.clone()
                };
                chips = chips.child(
                    div()
                        .id(("from-address", id as usize))
                        .chosen(selected)
                        .h(px(32.0))
                        .px_3()
                        .flex()
                        .items_center()
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .cursor_pointer()
                        .when(selected, |this| {
                            this.bg(style::color(palette.colors.accent_tint))
                        })
                        .on_press(cx.listener(move |this, _, window, cx| {
                            this.select_identity(id, window, cx)
                        }))
                        .child(style::text(label, TextRole::ButtonLabel, cx)),
                );
            }
            content = content.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(style::text(
                                account.address.clone(),
                                TextRole::EventTitle,
                                cx,
                            ))
                            .when(account.kind == "gmail", |this| {
                                this.child(
                                    labelled_button(
                                        format!("gmail-addresses-{account_id}"),
                                        "Read from Gmail",
                                        palette,
                                        cx,
                                    )
                                    .on_press(cx.listener(
                                        move |this, _, _, cx| {
                                            this.read_gmail_addresses(account_id, cx)
                                        },
                                    )),
                                )
                            }),
                    )
                    .child(chips),
            );
        }
        let mut add = div().flex().flex_wrap().items_center().gap_2().child(
            div()
                .w(px(260.0))
                .child(reach::field(&self.new_address).named("New From address")),
        );
        for account in &accounts {
            let id = account.id;
            let button = if several {
                tr!("Add to {address}", address = account.address)
            } else {
                tr("Add address").into()
            };
            add = add.child(
                div()
                    .id(("add-address", id as usize))
                    .h(px(30.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .bg(style::color(palette.colors.card))
                    .cursor_pointer()
                    .child(style::text(button, TextRole::ButtonLabel, cx))
                    .on_press(
                        cx.listener(move |this, _, window, cx| this.add_address(id, window, cx)),
                    ),
            );
        }
        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(add)
                .child(style::text(
                    "Your mail provider must already let the account send from an address you add. Gmail replaces one it doesn’t know with your main address.",
                    TextRole::ReadingMeta,
                    cx,
                )),
        );
        let Some((account, identity)) = self.identity() else {
            return content.into_any_element();
        };
        let own = identity.address.eq_ignore_ascii_case(&account.address);
        let id = identity.id;
        let address = identity.address.clone();
        let field = |label: &'static str, input: AnyElement, cx: &App| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().w(px(90.0)).flex_none().child(style::text(
                    label,
                    TextRole::EventTitle,
                    cx,
                )))
                .child(div().w(px(340.0)).child(input))
        };
        content
            .child(
                div()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .rounded(px(palette.radii.card))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .child(style::text(address.clone(), TextRole::EventTitle, cx))
                    .child(field(
                        "Name",
                        reach::field(&self.identity_name)
                            .named("Name")
                            .into_any_element(),
                        cx,
                    ))
                    .child(field(
                        "Reply to",
                        reach::field(&self.identity_reply_to)
                            .named("Replies go to")
                            .into_any_element(),
                        cx,
                    ))
                    .child(style::text("Signature", TextRole::EventTitle, cx))
                    .child(
                        div()
                            .h(px(150.0))
                            .rounded(px(palette.radii.card))
                            .border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .child(
                                reach::text_area(&self.signature)
                                    .named("Signature")
                                    .size_full()
                                    .font_family(style::family_name(Family::Serif, cx))
                                    .text_size(px(15.0))
                                    .line_height(px(25.5)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .when(!own, |this| {
                                this.child(
                                    labelled_button("remove-address".into(), "Remove", palette, cx)
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.remove_address(window, cx)
                                        })),
                                )
                            })
                            .when(!identity.is_default, |this| {
                                this.child(
                                    labelled_button(
                                        "default-address".into(),
                                        "Use for new mail",
                                        palette,
                                        cx,
                                    )
                                    .on_press(cx.listener(
                                        move |this, _, _, cx| {
                                            let result = this.model.set_default_identity(id);
                                            this.identity_result(
                                                result,
                                                tr!(
                                                    "New mail comes from {address}",
                                                    address = address
                                                ),
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            })
                            .child(
                                primary_button("Save", palette, cx)
                                    .on_press(cx.listener(|this, _, _, cx| this.save_identity(cx))),
                            ),
                    ),
            )
            .into_any_element()
    }
}

fn read_summary(added: &[String], unknown: &[String]) -> String {
    let mut text = match added {
        [] => tr("No new addresses in Gmail.").to_owned(),
        [one] => tr!("Added {address}.", address = one),
        many => trn!(
            many.len(),
            "Added {count} address.",
            "Added {count} addresses."
        ),
    };
    if !unknown.is_empty() {
        text.push_str(&tr!(
            " Gmail isn’t set up to send from {addresses}.",
            addresses = unknown.join(", ")
        ));
    }
    text
}
