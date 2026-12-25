//! Settings → Filters (backlogv2 S7.1): each account's mail filters in the order they are tried,
//! an editor, and a run over a folder with Undo.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::filters::{FilterPlace, MailFilter};
use snail_ui::text::TextRole;

use super::{clickable_toggle, confirm_block, labelled_button, primary_button};
use crate::mail_model::{AccountRow, MailboxRow, Tag};
use crate::settings_model::{FiltersSent, ServerFilters, SettingsModel};
use crate::style;
use crate::sync_model::SyncHub;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Confirm {
    Delete(i64),
    Gmail(i64),
    /// Put an account's filters on its server.
    Send(i64),
    /// The same, switching off the script with this name that runs there now.
    Replace(i64, String),
}

pub struct FiltersPane {
    model: SettingsModel,
    sync: Entity<SyncHub>,
    accounts: Vec<AccountRow>,
    folders: Vec<MailboxRow>,
    tags: Vec<Tag>,
    filters: Vec<MailFilter>,
    editing: Option<MailFilter>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    subject: Entity<InputState>,
    list: Entity<InputState>,
    /// The account choosing a folder to run its filters on.
    choosing_folder: Option<i64>,
    running: bool,
    undo: Vec<i64>,
    confirm: Option<Confirm>,
    google: Option<Arc<AtomicBool>>,
    on_server: HashMap<i64, ServerFilters>,
    /// The account whose server is being changed.
    sending: Option<i64>,
    server_note: HashMap<i64, String>,
    note: Option<String>,
}

impl Drop for FiltersPane {
    fn drop(&mut self) {
        if let Some(cancel) = &self.google {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// A folder mail can be filed into or filtered in.
fn usable(folder: &MailboxRow) -> bool {
    snail_core::store::notification_mailbox_kind(&folder.kind)
}

impl FiltersPane {
    pub fn new(
        model: SettingsModel,
        sync: Entity<SyncHub>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |placeholder: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(placeholder)))
        };
        Self {
            from: input("Name or address"),
            to: input("Name or address, in To or Cc"),
            subject: input("Words in the subject"),
            list: input("List name or List-ID"),
            model,
            sync,
            accounts: Vec::new(),
            folders: Vec::new(),
            tags: Vec::new(),
            filters: Vec::new(),
            editing: None,
            choosing_folder: None,
            running: false,
            undo: Vec::new(),
            confirm: None,
            google: None,
            on_server: HashMap::new(),
            sending: None,
            server_note: HashMap::new(),
            note: None,
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.accounts = self.model.mail_accounts();
        self.folders = self.model.folders().unwrap_or_default();
        self.load_tags();
        match self.model.filters() {
            Ok(filters) => self.filters = filters,
            Err(error) => {
                self.note = Some(tr!(
                    "Could not load filters. {error}",
                    error = words::error_text(&error)
                ))
            }
        }
        self.confirm = None;
        self.load_server_state();
        // Filters already on a server follow every change made here.
        if let Some(account) = self
            .accounts
            .iter()
            .map(|account| account.id)
            .find(|id| self.on_server.get(id) == Some(&ServerFilters::Changed))
        {
            self.send(account, false, cx);
        }
        cx.notify();
    }

    fn load_server_state(&mut self) {
        self.on_server = self
            .accounts
            .iter()
            .map(|account| (account.id, self.model.server_filters(account.id)))
            .collect();
    }

    fn send(&mut self, account: i64, replace: bool, cx: &mut Context<Self>) {
        if self.sending.is_some() {
            return;
        }
        self.sending = Some(account);
        self.server_note.remove(&account);
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.send_filters(account, replace) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.sending = None;
                this.load_server_state();
                match result {
                    Ok(FiltersSent::Done { .. }) => {
                        // A change made while this one was on its way.
                        if this.on_server.get(&account) == Some(&ServerFilters::Changed) {
                            this.send(account, false, cx);
                        }
                    }
                    Ok(FiltersSent::InTheWay(name)) => {
                        this.confirm = Some(Confirm::Replace(account, name));
                    }
                    Err(error) => {
                        this.server_note.insert(
                            account,
                            tr!(
                                "The filters on the server were not changed. {error}",
                                error = words::error_text(&error)
                            ),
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

    fn take_off_server(&mut self, account: i64, cx: &mut Context<Self>) {
        if self.sending.is_some() {
            return;
        }
        self.sending = Some(account);
        self.server_note.remove(&account);
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.take_filters_off_server(account) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.sending = None;
                this.load_server_state();
                this.server_note.insert(
                    account,
                    match result {
                        Ok(()) => tr("The filters are off the server and run only here.").into(),
                        Err(error) => tr!(
                            "The filters are still on the server. {error}",
                            error = words::error_text(&error)
                        ),
                    },
                );
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The line under an account that offers its mail server (S7.10).
    fn server_row(&self, account: i64, any: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = style::palette(cx);
        let state = *self.on_server.get(&account)?;
        if state == ServerFilters::Unavailable || (state == ServerFilters::Off && !any) {
            return None;
        }
        let on = state != ServerFilters::Off;
        let text = if self.sending == Some(account) {
            tr("Talking to the mail server…").to_string()
        } else {
            match state {
                ServerFilters::Off => {
                    tr("These filters run while Snail is open. Your mail server may be able to run them all the time.").into()
                }
                ServerFilters::Changed => tr("The mail server still has an older version of these filters.").into(),
                ServerFilters::Current { included: 0, left_out } if left_out > 0 => {
                    tr("The mail server can’t do the first filter, so all of them run only while Snail is open.").into()
                }
                ServerFilters::Current { included, left_out } if left_out > 0 => tr!("The first {included} also run on the mail server. It can’t do the next one, so the rest run only while Snail is open.", included = included),
                _ => tr("These filters also run on the mail server, when Snail is closed too.").into(),
            }
        };
        let question = match &self.confirm {
            Some(Confirm::Send(asked)) if *asked == account => Some(
                tr("Put these filters on the mail server? It works on servers with ManageSieve. Later changes to the filters are sent by themselves.").to_string(),
            ),
            Some(Confirm::Replace(asked, name)) if *asked == account => {
                Some(if name == snail_core::sieve::SCRIPT_NAME {
                    tr("The server already has filters from Snail that this computer did not send, perhaps from another computer. Replace them with the ones here?").to_string()
                } else {
                    tr!("The server is running another set of rules, “{name}”, and it can only run one. Switch that off and run Snail’s filters instead? It stays on the server, and comes back on if you take Snail’s off.", name = name)
                })
            }
            _ => None,
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().flex_1().min_w_0().child(style::text(
                            text,
                            TextRole::ReadingMeta,
                            cx,
                        )))
                        .when(self.sending.is_none() && !on, |this| {
                            this.child(
                                labelled_button(
                                    format!("filter-server-{account}"),
                                    "Also run on the server…",
                                    palette,
                                    cx,
                                )
                                .on_press(cx.listener(
                                    move |this, _, _, cx| {
                                        this.confirm = Some(Confirm::Send(account));
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .when(
                            self.sending.is_none() && state == ServerFilters::Changed,
                            |this| {
                                this.child(
                                    labelled_button(
                                        format!("filter-server-again-{account}"),
                                        "Try again",
                                        palette,
                                        cx,
                                    )
                                    .on_press(cx.listener(
                                        move |this, _, _, cx| this.send(account, false, cx),
                                    )),
                                )
                            },
                        )
                        .when(self.sending.is_none() && on, |this| {
                            this.child(
                                labelled_button(
                                    format!("filter-server-off-{account}"),
                                    "Take off the server",
                                    palette,
                                    cx,
                                )
                                .on_press(cx.listener(
                                    move |this, _, _, cx| this.take_off_server(account, cx),
                                )),
                            )
                        }),
                )
                .children(
                    self.server_note
                        .get(&account)
                        .map(|note| style::text(note.clone(), TextRole::ReadingMeta, cx)),
                )
                .when_some(question, |this, question| {
                    let replace = matches!(self.confirm, Some(Confirm::Replace(..)));
                    this.child(confirm_block(
                        question,
                        labelled_button(
                            format!("filter-server-yes-{account}"),
                            "Go ahead",
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.confirm = None;
                            this.send(account, replace, cx);
                        })),
                        labelled_button(
                            format!("filter-server-no-{account}"),
                            "Cancel",
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(|this, _, _, cx| {
                            this.confirm = None;
                            cx.notify();
                        })),
                        palette,
                        cx,
                    ))
                })
                .into_any_element(),
        )
    }

    fn load_tags(&mut self) {
        self.tags = self
            .accounts
            .iter()
            .flat_map(|account| self.model.tags(account.id))
            .collect();
    }

    fn choose_tag(&mut self, tag: &Tag, cx: &mut Context<Self>) {
        match self.model.tag_id(tag) {
            Ok(id) => {
                self.load_tags();
                self.change(
                    |filter| filter.tag = (filter.tag != Some(id)).then_some(id),
                    cx,
                );
            }
            Err(error) => {
                self.note = Some(words::error_text(&error));
                cx.notify();
            }
        }
    }

    pub fn edit(&mut self, filter: MailFilter, window: &mut Window, cx: &mut Context<Self>) {
        for (input, text) in [
            (&self.from, &filter.from),
            (&self.to, &filter.to),
            (&self.subject, &filter.subject),
            (&self.list, &filter.list),
        ] {
            input.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        }
        self.editing = Some(filter);
        self.note = None;
        self.confirm = None;
        cx.notify();
    }

    fn change(&mut self, change: impl FnOnce(&mut MailFilter), cx: &mut Context<Self>) {
        if let Some(filter) = &mut self.editing {
            change(filter);
            self.note = None;
            cx.notify();
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(mut filter) = self.editing.clone() else {
            return;
        };
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        filter.from = text(&self.from);
        filter.to = text(&self.to);
        filter.subject = text(&self.subject);
        filter.list = text(&self.list);
        let new = filter.id == 0;
        match self.model.save_filter(&filter) {
            Ok(_) => {
                self.editing = None;
                self.reload(cx);
                self.note = Some(if new {
                    tr("Filter added. It applies to new mail. Use Run on a folder for mail you already have.").into()
                } else {
                    tr("Filter saved").into()
                });
            }
            Err(error) => self.note = Some(words::error_text(&error)),
        }
        cx.notify();
    }

    fn apply(&mut self, result: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.note = None;
        self.reload(cx);
        if let Err(error) = result {
            self.note = Some(words::error_text(&error));
        }
    }

    fn run(&mut self, folder: MailboxRow, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        self.running = true;
        self.choosing_folder = None;
        self.undo.clear();
        self.note = Some(tr!(
            "Running filters on {name}…",
            name = words::mailbox(&folder.name)
        ));
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model
                .filter_folder(folder.id)
                .map(|done| (folder.name, done))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.running = false;
                match result {
                    Ok((name, (count, operations))) => {
                        this.undo = operations;
                        this.note = Some(if count == 0 {
                            tr!("Nothing to change in {name}", name = name)
                        } else {
                            trn!(
                                count,
                                "Filtered {count} message in {name}",
                                "Filtered {count} messages in {name}",
                                name = name
                            )
                        });
                    }
                    Err(error) => {
                        this.note = Some(tr!(
                            "Could not run the filters. {error}",
                            error = words::error_text(&error)
                        ))
                    }
                }
                this.mail_changed(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let operations = std::mem::take(&mut self.undo);
        if operations.is_empty() || self.running {
            return;
        }
        self.running = true;
        self.note = Some(tr("Undoing…").into());
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.undo_filters(&operations) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.running = false;
                this.note = Some(match result {
                    Ok(()) => tr("The messages are back as they were").into(),
                    Err(error) => tr!(
                        "Could not undo everything. {error}",
                        error = words::error_text(&error)
                    ),
                });
                this.mail_changed(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn mail_changed(&mut self, cx: &mut Context<Self>) {
        self.sync.update(cx, |hub, cx| hub.local_mail_changed(cx));
        cx.notify();
    }

    fn change_gmail(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.google.is_some() {
            return;
        }
        let address = self
            .filters
            .iter()
            .find(|filter| filter.id == id)
            .and_then(|filter| self.accounts.iter().find(|row| row.id == filter.account))
            .map(|account| account.address.clone())
            .unwrap_or_default();
        let cancel = Arc::new(AtomicBool::new(false));
        self.google = Some(cancel.clone());
        self.confirm = None;
        self.note = Some(tr!(
            "Choose {address} in the Google sign-in window.",
            address = address
        ));
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.edit_gmail_rule(id, &cancel) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.google = None;
                this.apply(result, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// What the filter does, in words.
    fn actions(&self, filter: &MailFilter) -> String {
        let mut parts = Vec::new();
        match filter.place {
            FilterPlace::Stay => {}
            FilterPlace::Folder(id) => parts.push(tr!(
                "Move to {what}",
                what = self
                    .folders
                    .iter()
                    .find(|folder| folder.id == id)
                    .map_or_else(
                        || tr("a folder").into(),
                        |folder| words::mailbox(&folder.name)
                    )
            )),
            FilterPlace::Archive => parts.push(tr("Archive").into()),
            FilterPlace::Trash => parts.push(tr("Move to Trash").into()),
            FilterPlace::MissingFolder => {
                parts.push(tr("Off: its folder is gone. Edit it to choose another").into())
            }
        }
        for (on, text) in [
            (filter.mark_read, "Mark as read"),
            (filter.flag, "Flag"),
            (filter.quiet, "No notification"),
        ] {
            if on {
                parts.push(tr(text).into());
            }
        }
        if let Some(tag) = filter
            .tag
            .and_then(|id| self.tags.iter().find(|tag| tag.id == id))
        {
            parts.push(tr!("Tag {name}", name = tag.name));
        }
        if filter.gmail_filter.is_some() {
            parts.push(tr("Also a Gmail filter").into());
        }
        parts.join(" · ")
    }

    pub(super) fn chip(
        id: impl Into<ElementId>,
        label: String,
        selected: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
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
            .child(style::text(label, TextRole::ButtonLabel, cx))
    }

    fn editor(&self, filter: &MailFilter, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let field = |label: &'static str, input: &Entity<InputState>, cx: &App| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().w(px(150.0)).flex_none().child(style::text(
                    label,
                    TextRole::ButtonLabel,
                    cx,
                )))
                .child(div().w(px(340.0)).child(reach::field(input).named(label)))
        };
        let switch = |id: &'static str,
                      label: &'static str,
                      on: bool,
                      change: fn(&mut MailFilter),
                      cx: &mut Context<Self>| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(clickable_toggle(
                    id,
                    on,
                    label,
                    cx.listener(move |this, _, _, cx| this.change(change, cx)),
                    palette,
                ))
                .child(style::text(label, TextRole::ButtonLabel, cx))
        };
        let mut places = div().flex().flex_wrap().gap_2();
        for (index, (label, place)) in [
            ("Leave it where it is", FilterPlace::Stay),
            ("Archive", FilterPlace::Archive),
            ("Trash", FilterPlace::Trash),
        ]
        .into_iter()
        .enumerate()
        {
            places =
                places.child(
                    Self::chip(
                        ("filter-place", index),
                        tr(label).into(),
                        filter.place == place,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.change(|filter| filter.place = place, cx)
                    })),
                );
        }
        for folder in self.folders.iter().filter(|folder| {
            folder.account_id == filter.account
                && usable(folder)
                && !matches!(folder.kind.as_str(), "inbox" | "archive")
        }) {
            let place = FilterPlace::Folder(folder.id);
            places =
                places.child(
                    Self::chip(
                        ("filter-folder", folder.id as usize),
                        words::mailbox(&folder.name),
                        filter.place == place,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.change(|filter| filter.place = place, cx)
                    })),
                );
        }
        let mut tags = div().flex().flex_wrap().items_center().gap_2();
        for (index, tag) in self
            .tags
            .iter()
            .filter(|tag| tag.account_id == filter.account)
            .cloned()
            .enumerate()
        {
            tags = tags.child(
                Self::chip(
                    ("filter-tag", index),
                    tag.name.clone(),
                    tag.id != 0 && filter.tag == Some(tag.id),
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| this.choose_tag(&tag, cx))),
            );
        }
        let has_tags = self.tags.iter().any(|tag| tag.account_id == filter.account);
        let mut accounts = div().flex().flex_wrap().gap_2();
        if filter.id == 0 && self.accounts.len() > 1 {
            for account in &self.accounts {
                let id = account.id;
                accounts = accounts.child(
                    Self::chip(
                        ("filter-account", id as usize),
                        account.address.clone(),
                        filter.account == id,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.change(
                            |filter| {
                                if filter.account != id {
                                    filter.account = id;
                                    filter.tag = None;
                                    // Folders belong to one account.
                                    if !matches!(
                                        filter.place,
                                        FilterPlace::Archive | FilterPlace::Trash
                                    ) {
                                        filter.place = FilterPlace::Stay;
                                    }
                                }
                            },
                            cx,
                        )
                    })),
                );
            }
        }
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_strong))
            .child(style::text(
                if filter.id == 0 {
                    "New filter"
                } else {
                    "Edit filter"
                },
                TextRole::EventTitle,
                cx,
            ))
            .child(accounts)
            .child(style::text(
                "When a message matches everything filled in here:",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(field("From contains", &self.from, cx))
            .child(field("To contains", &self.to, cx))
            .child(field("Subject contains", &self.subject, cx))
            .child(field("Mailing list contains", &self.list, cx))
            .child(switch(
                "filter-attachment",
                "Has an attachment",
                filter.has_attachment,
                |filter| filter.has_attachment = !filter.has_attachment,
                cx,
            ))
            .child(style::text("Do this:", TextRole::ReadingMeta, cx))
            .child(places)
            .when(has_tags, |this| {
                this.child(style::text("Add a tag:", TextRole::ReadingMeta, cx))
                    .child(tags)
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_4()
                    .child(switch(
                        "filter-read",
                        "Mark as read",
                        filter.mark_read,
                        |filter| filter.mark_read = !filter.mark_read,
                        cx,
                    ))
                    .child(switch(
                        "filter-flag",
                        "Flag",
                        filter.flag,
                        |filter| filter.flag = !filter.flag,
                        cx,
                    ))
                    .child(switch(
                        "filter-quiet",
                        "Don’t notify",
                        filter.quiet,
                        |filter| filter.quiet = !filter.quiet,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .when_some(self.note.clone(), |this, note| {
                                this.child(style::text(note, TextRole::ReadingMeta, cx))
                            }),
                    )
                    .child(
                        labelled_button("filter-cancel".into(), "Cancel", palette, cx).on_press(
                            cx.listener(|this, _, _, cx| {
                                this.editing = None;
                                this.note = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        primary_button("Save filter", palette, cx)
                            .on_press(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
            .into_any_element()
    }

    fn row(
        &self,
        filter: &MailFilter,
        first: bool,
        gmail: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let id = filter.id;
        let enabled = filter.enabled;
        let in_gmail = filter.gmail_filter.is_some();
        let edited = filter.clone();
        let mut buttons = div().flex().flex_wrap().gap_2();
        if !in_gmail {
            buttons = buttons.child(
                labelled_button(format!("filter-edit-{id}"), "Edit", palette, cx).on_press(
                    cx.listener(move |this, _, window, cx| this.edit(edited.clone(), window, cx)),
                ),
            );
        }
        if !first {
            buttons = buttons.child(
                labelled_button(format!("filter-up-{id}"), "Move up", palette, cx).on_press(
                    cx.listener(move |this, _, _, cx| {
                        let result = this.model.raise_filter(id);
                        this.apply(result, cx);
                    }),
                ),
            );
        }
        if gmail && self.google.is_none() {
            buttons = buttons.child(
                labelled_button(
                    format!("filter-gmail-{id}"),
                    if in_gmail {
                        "Remove from Gmail…"
                    } else {
                        "Also create in Gmail…"
                    },
                    palette,
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.confirm = Some(Confirm::Gmail(id));
                    cx.notify();
                })),
            );
        }
        if !in_gmail {
            buttons = buttons.child(
                labelled_button(format!("filter-delete-{id}"), "Delete…", palette, cx).on_press(
                    cx.listener(move |this, _, _, cx| {
                        this.confirm = Some(Confirm::Delete(id));
                        cx.notify();
                    }),
                ),
            );
        }
        let question = match &self.confirm {
            Some(Confirm::Delete(asked)) if *asked == id => {
                Some("Delete this filter? Mail it already handled stays as it is.")
            }
            Some(Confirm::Gmail(asked)) if *asked == id => Some(if in_gmail {
                "Remove this filter from Gmail? It keeps working in Snail."
            } else {
                "Create this filter in Gmail too, so it works on every device and when Snail is closed? Gmail matches whole words, where Snail matches any part of the text. Google will ask for permission to manage filters."
            }),
            _ => None,
        };
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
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
                            .child(style::text(
                                {
                                    let text = filter.conditions();
                                    let mut chars = text.chars();
                                    chars.next().map_or_else(String::new, |first| {
                                        first.to_uppercase().chain(chars).collect()
                                    })
                                },
                                TextRole::EventTitle,
                                cx,
                            ))
                            .child(style::text(self.actions(filter), TextRole::ReadingMeta, cx)),
                    )
                    .child(clickable_toggle(
                        ("filter-enabled", id as usize),
                        enabled,
                        "Filter is on",
                        cx.listener(move |this, _, _, cx| {
                            let result = this.model.set_filter_enabled(id, !enabled);
                            this.apply(result, cx);
                        }),
                        palette,
                    )),
            )
            .child(buttons)
            .when_some(question, |this, question| {
                this.child(confirm_block(
                    question,
                    labelled_button(format!("filter-yes-{id}"), "Go ahead", palette, cx).on_press(
                        cx.listener(move |this, _, _, cx| match this.confirm.take() {
                            Some(Confirm::Delete(id)) => {
                                let result = this.model.delete_filter(id);
                                this.apply(result, cx);
                            }
                            Some(Confirm::Gmail(id)) => this.change_gmail(id, cx),
                            _ => {}
                        }),
                    ),
                    labelled_button(format!("filter-no-{id}"), "Cancel", palette, cx).on_press(
                        cx.listener(|this, _, _, cx| {
                            this.confirm = None;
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

impl Render for FiltersPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let mut content = div().flex().flex_col().gap_5();
        if self.accounts.is_empty() {
            content = content.child(style::text(
                "Add a mail account first.",
                TextRole::ReadingMeta,
                cx,
            ));
        }
        // While a filter is being edited, the note sits by its Save button.
        if let Some(note) = self.note.clone().filter(|_| self.editing.is_none()) {
            content = content.child(
                div()
                    .px_4()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded(px(palette.radii.card))
                    .bg(style::color(palette.colors.sunken))
                    .child(div().flex_1().min_w_0().child(style::text(
                        note,
                        TextRole::ReadingMeta,
                        cx,
                    )))
                    .when(!self.undo.is_empty() && !self.running, |this| {
                        this.child(
                            labelled_button("filter-undo".into(), "Undo", palette, cx)
                                .on_press(cx.listener(|this, _, _, cx| this.undo(cx))),
                        )
                    })
                    .when_some(self.google.clone(), |this, cancel| {
                        this.child(
                            labelled_button(
                                "filter-google-cancel".into(),
                                "Cancel sign-in",
                                palette,
                                cx,
                            )
                            .on_press(move |_, _, _| cancel.store(true, Ordering::Relaxed)),
                        )
                    }),
            );
        }
        if let Some(filter) = self.editing.clone() {
            content = content.child(self.editor(&filter, cx));
        }
        for account in self.accounts.clone() {
            let id = account.id;
            let filters: Vec<MailFilter> = self
                .filters
                .iter()
                .filter(|filter| filter.account == id)
                .cloned()
                .collect();
            let mut section = div().flex().flex_col().gap_3().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(style::text(
                        account.address.clone(),
                        TextRole::EventTitle,
                        cx,
                    )))
                    .when(!filters.is_empty() && !self.running, |this| {
                        this.child(
                            labelled_button(
                                format!("filter-run-{id}"),
                                "Run on a folder…",
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(
                                move |this, _, _, cx| {
                                    this.choosing_folder =
                                        (this.choosing_folder != Some(id)).then_some(id);
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .child(
                        labelled_button(format!("filter-new-{id}"), "New filter", palette, cx)
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.edit(
                                    MailFilter {
                                        account: id,
                                        enabled: true,
                                        ..Default::default()
                                    },
                                    window,
                                    cx,
                                )
                            })),
                    ),
            );
            if self.choosing_folder == Some(id) {
                let mut chips = div().flex().flex_wrap().gap_2();
                for folder in self
                    .folders
                    .iter()
                    .filter(|folder| folder.account_id == id && usable(folder))
                    .cloned()
                {
                    chips = chips.child(
                        Self::chip(
                            ("filter-run-folder", folder.id as usize),
                            words::mailbox(&folder.name),
                            false,
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| this.run(folder.clone(), cx))),
                    );
                }
                section = section
                    .child(style::text(
                        "Run every filter that is on over the mail in:",
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .child(chips);
            }
            section = section.children(self.server_row(id, !filters.is_empty(), cx));
            if filters.is_empty() {
                section = section.child(style::text("No filters yet.", TextRole::ReadingMeta, cx));
            }
            for (index, filter) in filters.iter().enumerate() {
                section = section.child(self.row(filter, index == 0, account.kind == "gmail", cx));
            }
            content = content.child(section);
        }
        content
    }
}
