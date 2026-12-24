use crate::crash::SpawnGuarded as _;
use crate::mail_model::{AccountRow, MailboxRow};
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::{
    component::{Root, TitleBar, input::InputState},
    prelude::*,
    *,
};
use snail_services::mailboxes::{Edit, display_imap_name};
use snail_ui::text::TextRole;
use snail_ui::words::tr;
use snail_ui::{tr, words};

use crate::{mail_model::MailModel, message_actions::button, style, sync_model::SyncHub};

pub fn open(mail: MailModel, cx: &mut App) {
    let mut accounts = mail.senders();
    accounts.extend(mail.local_mail_account());
    let bounds = Bounds::centered(None, size(px(740.), px(620.)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(450.), px(360.))),
            window_decorations: Some(WindowDecorations::Client),
            app_id: Some(snail_core::paths::APP_ID.into()),
            ..TitleBar::window_options()
        },
        move |window, cx| {
            window.set_window_title(tr("Folders and labels"));
            let view = cx.new(|cx| {
                let name = cx
                    .new(|cx| InputState::new(window, cx).placeholder(tr("Folder or label name")));
                Manager {
                    rows: mail.server_mailboxes(),
                    mail,
                    accounts,
                    name,
                    account: 0,
                    folder: None,
                    pending: None,
                    busy: false,
                    info: None,
                }
            });
            cx.new(|cx| Root::new(view, window, cx))
        },
    )
    .ok();
}

/// Whether a folder can be renamed and deleted here.
fn editable(row: &MailboxRow, local: bool) -> bool {
    matches!(row.kind.as_str(), "label" | "other") || local && row.kind == "archive"
}

fn account_name(account: &AccountRow) -> String {
    match &account.display_name {
        Some(name) if account.kind == "local" => name.clone(),
        _ => account.address.clone(),
    }
}

struct Manager {
    mail: MailModel,
    accounts: Vec<AccountRow>,
    rows: Vec<MailboxRow>,
    account: usize,
    folder: Option<i64>,
    pending: Option<MailboxRow>,
    busy: bool,
    name: Entity<InputState>,
    info: Option<(bool, String)>,
}

impl Manager {
    fn select(&mut self, folder: MailboxRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.folder = Some(folder.id);
        self.pending = None;
        let name = if self.accounts[self.account].kind == "gmail" || folder.kind == "label" {
            folder.name
        } else {
            display_imap_name(&folder.name)
        };
        self.name
            .update(cx, |state, cx| state.set_value(name, window, cx));
        cx.notify();
    }

    fn selected(&self) -> Option<MailboxRow> {
        self.rows
            .iter()
            .find(|row| {
                Some(row.id) == self.folder && row.account_id == self.accounts[self.account].id
            })
            .cloned()
    }

    fn submit(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(hub) = SyncHub::global(cx) else {
            return;
        };
        let accounts = hub.read(cx).reminder_accounts();
        let account = self.accounts[self.account].clone();
        let id = account.id;
        let local = account.kind == "local";
        let mail = self.mail.clone();
        self.pending = None;
        self.busy = true;
        self.info = None;
        let task = cx
            .background_executor()
            .spawn_guarded(async move { mail.change_server_mailbox(accounts, &account, edit) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.rows = this.mail.server_mailboxes();
                match result {
                    Ok(()) => {
                        this.folder = None;
                        this.name
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        let saved = if local {
                            "Saved."
                        } else {
                            "Saved on the mail server."
                        };
                        this.info = Some((true, saved.into()));
                        hub.update(cx, |hub, cx| {
                            if !local {
                                hub.sync_account_now(id, cx);
                            }
                            hub.local_mail_changed(cx);
                        });
                    }
                    Err(error) => this.info = Some((false, words::error_text(&error))),
                }
                cx.notify();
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
        let header = TitleBar::new().child(style::text(
            "Manage folders and labels",
            TextRole::ButtonLabel,
            cx,
        ));
        let Some(account) = self.accounts.get(self.account) else {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .child(header)
                .child(div().p_5().child(style::text(
                    "Connect a mail account to manage its folders.",
                    TextRole::ReadingMeta,
                    cx,
                )))
                .into_any_element();
        };
        let gmail = account.kind == "gmail";
        let local = account.kind == "local";
        let account_id = account.id;
        let selected = self.selected().filter(|row| editable(row, local));
        let heading = if gmail {
            "Gmail labels"
        } else if local {
            "Folders on this computer"
        } else {
            "IMAP folders"
        };
        let rows = self
            .rows
            .iter()
            .filter(|row| row.account_id == account_id && row.kind != "tag")
            .map(|row| {
                let entry = row.clone();
                let title = if gmail || row.kind == "label" {
                    row.name.clone()
                } else {
                    display_imap_name(&row.name)
                };
                let builtin = !editable(row, local);
                div()
                    .id(("server-folder", row.id as u64))
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .when(Some(row.id) == self.folder, |row| {
                        row.bg(style::color(palette.colors.accent_tint_deep))
                    })
                    .child(
                        div()
                            .flex_1()
                            .child(style::text(title, TextRole::SidebarItem, cx)),
                    )
                    .when(builtin, |row| {
                        row.child(style::text("Built-in", TextRole::SidebarCount, cx))
                    })
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.select(entry.clone(), window, cx)
                    }))
            });
        div().size_full().flex().flex_col().bg(style::color(palette.colors.card)).child(header)
            .child(div().p_5().min_h_0().flex_1().flex().flex_col().gap_3()
                .child(style::text(heading, TextRole::ReadingSubject, cx))
                .child(div().flex().flex_wrap().gap_2().children(self.accounts.iter().enumerate().map(|(index, account)| {
                    button(("mailbox-account", account.id as u64), account_name(account), cx)
                        .when(index == self.account, |row| row.bg(style::color(palette.colors.accent_tint_deep)))
                        .on_press(cx.listener(move |this, _, window, cx| {
                            if this.busy { return; }
                            this.account = index;
                            this.folder = None;
                            this.pending = None;
                            this.info = None;
                            this.name.update(cx, |state, cx| state.set_value("", window, cx));
                            cx.notify();
                        }))
                })))
                .child(div().id("server-folders").flex_1().min_h_0().overflow_y_scroll()
                    .border_1().border_color(style::color(palette.colors.border_soft)).rounded(px(palette.radii.card)).children(rows))
                .child(style::text(if gmail {
                    "Use the full path, such as Projects/2026, to nest or move a label."
                } else {
                    "Enter the complete folder path. To move a folder, change its parent path in this field."
                }, TextRole::ReadingMeta, cx))
                .child(reach::field(&self.name))
                .child(div().flex().flex_wrap().gap_2()
                    .child(button("server-folder-create", "Create", cx).on_press(cx.listener(|this, _, window, cx| {
                        let name = this.name.read(cx).value().trim().to_string();
                        this.submit(Edit::Create { name }, window, cx);
                    })))
                    .when_some(selected.clone(), |row, folder| row.child(
                        button("server-folder-rename", "Rename / Move", cx).on_press(cx.listener(move |this, _, window, cx| {
                            let name = this.name.read(cx).value().trim().to_string();
                            this.submit(Edit::Rename { folder: folder.clone(), name }, window, cx);
                        }))))
                    .when_some(selected, |row, folder| row.child(
                        button("server-folder-delete", "Delete…", cx).on_press(cx.listener(move |this, _, _, cx| {
                            if !this.busy { this.pending = Some(folder.clone()); cx.notify(); }
                        })))))
                .when_some(self.pending.clone(), |this, folder| {
                    let note = if gmail { tr!("Remove the label ‘{name}’? Its messages stay in Gmail.", name = folder.name) }
                        else if local { tr!("Delete ‘{name}’? Its messages go to the Trash on this computer.", name = folder.name) }
                        else { tr!("Delete ‘{name}’ on the server? The folder’s messages may be permanently deleted.", name = display_imap_name(&folder.name)) };
                    this.child(div().p_2().flex().flex_col().gap_2().bg(style::color(palette.colors.sunken))
                        .child(style::text(note, TextRole::ReadingMeta, cx))
                        .child(div().flex().gap_2()
                            .child(button("server-folder-confirm-delete", if local { "Delete folder" } else { "Delete on server" }, cx)
                                .on_press(cx.listener(move |this, _, window, cx| this.submit(Edit::Delete { folder: folder.clone() }, window, cx))))
                            .child(button("server-folder-cancel-delete", "Cancel", cx)
                                .on_press(cx.listener(|this, _, _, cx| { this.pending = None; cx.notify(); })))))
                })
                .when(self.busy, |this| this.child(style::text("Working…", TextRole::ReadingMeta, cx)))
                .when_some(self.info.clone(), |this, (ok, text)| this.child(style::text(text, TextRole::ReadingMeta, cx)
                    .when(!ok, |text| text.text_color(style::color(palette.colors.danger))))))
            .into_any_element()
    }
}
