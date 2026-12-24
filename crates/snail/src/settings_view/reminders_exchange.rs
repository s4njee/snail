//! Settings → Calendar → Reminder sync and import.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::{
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context as _, Result, ensure};
use chrono::{NaiveDate, Utc};
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::reminder_sync::{
    ImportPlan, MAX_IMPORT_BYTES, ProviderKind, TaskList, todoist, vtodo,
};
use snail_core::store::{
    Project,
    exchange::{LinkedTaskList, TaskConflict},
};
use snail_services::{auth::AccountStore, task_sync};
use snail_ui::text::TextRole;

use super::{SettingsWorkspace, button, primary_button};
use crate::style;

#[derive(Default)]
struct Snapshot {
    links: Vec<LinkedTaskList>,
    conflicts: Vec<TaskConflict>,
    projects: Vec<Project>,
}
pub(super) struct ExchangePane {
    token: Entity<InputState>,
    snapshot: Snapshot,
    discovered: Option<(i64, Vec<TaskList>)>,
    selected: Option<(i64, TaskList)>,
    project: Option<i64>,
    import: Option<ImportPlan>,
    status: Option<String>,
    busy: bool,
    loading: bool,
    cancel: Option<Arc<AtomicBool>>,
}

impl Drop for ExchangePane {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn exchange_date(cx: &App) -> (NaiveDate, String) {
    let zone = crate::settings::calendar(cx)
        .timezone
        .unwrap_or_else(crate::calendar_model::CalendarModel::local_timezone);
    let timezone = zone.parse::<chrono_tz::Tz>().unwrap_or(chrono_tz::UTC);
    (Utc::now().with_timezone(&timezone).date_naive(), zone)
}

impl SettingsWorkspace {
    pub(super) fn ensure_reminder_exchange(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reminder_exchange.is_none() {
            let token = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr("Personal Todoist API token"))
                    .masked(true)
            });
            self.reminder_exchange = Some(ExchangePane {
                token,
                snapshot: Snapshot::default(),
                discovered: None,
                selected: None,
                project: None,
                import: None,
                status: None,
                busy: false,
                loading: false,
                cancel: None,
            });
        }
        self.load_reminder_exchange(cx);
    }

    fn exchange_accounts(&self, cx: &App) -> Arc<AccountStore> {
        self.sync.read(cx).reminder_accounts()
    }

    pub(super) fn load_reminder_exchange(&mut self, cx: &mut Context<Self>) {
        let Some(pane) = self.reminder_exchange.as_mut() else {
            return;
        };
        if pane.loading {
            return;
        }
        pane.loading = true;
        let accounts = self.exchange_accounts(cx);
        let task = cx.background_executor().spawn_guarded(async move {
            let store = accounts.store();
            Ok::<_, anyhow::Error>(Snapshot {
                links: store.task_lists_linked()?,
                conflicts: store.task_sync_conflicts()?,
                projects: store.projects(false)?,
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Some(pane) = this.reminder_exchange.as_mut() {
                    pane.loading = false;
                    match result {
                        Ok(snapshot) => pane.snapshot = snapshot,
                        Err(error) => pane.status = Some(words::error_text(&error)),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_exchange(
        &mut self,
        work: impl FnOnce(Arc<AccountStore>) -> Result<ExchangeResult> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.reminder_exchange.as_mut() else {
            return;
        };
        if pane.busy {
            return;
        }
        pane.status = None;
        pane.busy = true;
        let accounts = self.exchange_accounts(cx);
        let task = cx
            .background_executor()
            .spawn_guarded(async move { work(accounts) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(pane) = this.reminder_exchange.as_mut() else {
                    return;
                };
                pane.busy = false;
                pane.cancel = None;
                match result {
                    Ok(ExchangeResult::Lists(account, lists)) => {
                        pane.status = lists.is_empty().then(|| {
                            tr("No writable task lists were found on this account.").into()
                        });
                        pane.discovered = Some((account, lists));
                        pane.selected = None;
                        pane.project = None;
                    }
                    Ok(ExchangeResult::Plan(plan)) => pane.import = Some(plan),
                    Ok(ExchangeResult::Changed { note, account_id }) => {
                        pane.status = Some(note);
                        pane.selected = None;
                        pane.project = None;
                        if let Some(account_id) = account_id {
                            this.sync
                                .update(cx, |hub, cx| hub.sync_account_now(account_id, cx));
                        }
                        this.sync.update(cx, |hub, cx| hub.reminders_changed(cx));
                    }
                    Err(error) => pane.status = Some(words::error_text(&error)),
                }
                this.load_reminder_exchange(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn find_task_lists(&mut self, id: i64, cx: &mut Context<Self>) {
        self.start_exchange(
            move |accounts| {
                let row = accounts
                    .store()
                    .accounts()?
                    .into_iter()
                    .find(|row| row.id == id)
                    .context("That account was removed.")?;
                Ok(ExchangeResult::Lists(
                    id,
                    task_sync::client(&accounts, &row)?.lists()?,
                ))
            },
            cx,
        );
    }

    fn authorize_task_lists(&mut self, id: i64, address: String, cx: &mut Context<Self>) {
        let Some(pane) = self.reminder_exchange.as_mut() else {
            return;
        };
        if pane.busy {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        pane.cancel = Some(cancel.clone());
        self.start_exchange(
            move |accounts| {
                task_sync::grant_google_tasks(&accounts, &address, &cancel)?;
                let row = accounts
                    .store()
                    .accounts()?
                    .into_iter()
                    .find(|row| row.id == id)
                    .context("That account was removed.")?;
                Ok(ExchangeResult::Lists(
                    id,
                    task_sync::client(&accounts, &row)?.lists()?,
                ))
            },
            cx,
        );
    }

    fn inspect_reminder_file(&mut self, ics: bool, cx: &mut Context<Self>) {
        if self.reminder_exchange.as_ref().is_none_or(|pane| pane.busy) {
            return;
        }
        let filter = if ics {
            ("Reminders (.ics)", "ics")
        } else {
            ("Todoist project (.csv)", "csv")
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Choose a reminder import"))
            .add_filter(filter.0, &[filter.1])
            .pick_file()
        else {
            return;
        };
        let (today, zone) = exchange_date(cx);
        self.start_exchange(
            move |_| {
                let mut bytes = Vec::new();
                std::fs::File::open(&path)?
                    .take((MAX_IMPORT_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() <= MAX_IMPORT_BYTES,
                    "That file is larger than 16 MB."
                );
                let name = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or(tr("Imported reminders"));
                let plan = if ics {
                    vtodo::import(
                        std::str::from_utf8(&bytes)?.trim_start_matches('\u{feff}'),
                        name,
                    )?
                } else {
                    todoist::csv(&bytes, name, today, &zone)?
                };
                Ok(ExchangeResult::Plan(plan))
            },
            cx,
        );
    }

    fn inspect_todoist_api(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.reminder_exchange.as_ref() else {
            return;
        };
        if pane.busy {
            return;
        }
        let token = pane.token.read(cx).value().trim().to_string();
        pane.token
            .update(cx, |state, cx| state.set_value("", window, cx));
        let (today, zone) = exchange_date(cx);
        self.start_exchange(
            move |accounts| {
                ensure!(!token.is_empty(), "Paste a Todoist API token first.");
                let plan = accounts.with_todoist_import_token(&token, |token| {
                    todoist::fetch(token, today, &zone)
                })?;
                Ok(ExchangeResult::Plan(plan))
            },
            cx,
        );
    }

    pub(super) fn render_reminder_exchange(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(state) = &self.reminder_exchange else {
            return div().into_any_element();
        };
        let palette = style::palette(cx);
        let cards =
            self.accounts
                .iter()
                .filter(|row| matches!(row.kind.as_str(), "gmail" | "caldav"))
                .map(|row| {
                    let account = row.id;
                    let address = row.address.clone();
                    let label = row.display_name.clone().unwrap_or_else(|| address.clone());
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(style::text(label, TextRole::ButtonLabel, cx))
                        .when(row.kind == "gmail", |div| {
                            div.child(
                                button("Grant Google Tasks access", palette, cx)
                                    .id(("tasks-grant", account as u64))
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.authorize_task_lists(account, address.clone(), cx)
                                    })),
                            )
                        })
                        .child(
                            button("Find task lists", palette, cx)
                                .id(("tasks-discover", account as u64))
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    this.find_task_lists(account, cx)
                                })),
                        )
                })
                .collect::<Vec<_>>();
        let have_accounts = !cards.is_empty();
        let mut panel=div().p_4().gap_3().flex().flex_col()
            .rounded(px(palette.radii.card))
            .border_1().border_color(style::color(palette.colors.border_soft))
            .child(style::text("Reminder sync and import",TextRole::ListHeaderTitle,cx))
            .child(style::text("Reminder sync is off until you link a project to a task list. Unlinked projects and the Inbox stay local. iCloud Reminders is import-only.",TextRole::ReadingMeta,cx))
            .when(!have_accounts,|div|div.child(style::text("Add a Google or CalDAV account to find task lists.",TextRole::ReadingMeta,cx)))
            .children(cards);
        if let Some((account, lists)) = &state.discovered {
            let account = *account;
            panel =
                panel
                    .child(style::text(
                        "Choose a task list",
                        TextRole::ListHeaderTitle,
                        cx,
                    ))
                    .child(div().flex().flex_wrap().gap_2().children(
                        lists.iter().enumerate().map(|(i, list)| {
                            let list = list.clone();
                            button("Task list", palette, cx)
                                .id(("tasks-list", i))
                                .child(style::text(list.name.clone(), TextRole::ButtonLabel, cx))
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    if let Some(pane) = this.reminder_exchange.as_mut() {
                                        pane.selected = Some((account, list.clone()));
                                        pane.project = None;
                                    }
                                    cx.notify();
                                }))
                        }),
                    ));
        }
        if let Some((account, list)) = &state.selected {
            let account = *account;
            let kind = if self
                .accounts
                .iter()
                .any(|row| row.id == account && row.kind == "gmail")
            {
                ProviderKind::Google
            } else {
                ProviderKind::CalDav
            };
            let list = list.clone();
            let selected = state.project;
            panel=panel.child(style::text(tr!("Link {name}", name = list.name),TextRole::ListHeaderTitle,cx))
                .child(style::text(kind.local_fields(),TextRole::ReadingMeta,cx))
                .child(style::text("Choose a project. Linking an existing project sends its supported reminder fields to this task list.",TextRole::ReadingMeta,cx))
                .child(div().flex().flex_wrap().gap_2()
                    .child(button(if selected.is_none(){"✓ New project"}else{"New project"},palette,cx)
                        .on_press(cx.listener(|this,_,_,cx|{if let Some(p)=this.reminder_exchange.as_mut(){p.project=None;}cx.notify();})))
                    .children(state.snapshot.projects.iter().filter(|p|!state.snapshot.links.iter().any(|l|l.project_id==p.id))
                        .map(|project|{
                            let id=project.id;
                            div().id(("tasks-project",id as u64)).px_3().py_2().cursor_pointer()
                                .rounded(px(palette.radii.button)).border_1().border_color(style::color(palette.colors.border_soft))
                                .child(style::text(if selected==Some(id){format!("✓ {}",project.name)}else{project.name.clone()},TextRole::ButtonLabel,cx))
                                .on_press(cx.listener(move|this,_,_,cx|{if let Some(p)=this.reminder_exchange.as_mut(){p.project=Some(id);}cx.notify();}))
                        })))
                .child(div().flex().child(primary_button("Enable two-way sync",palette,cx)
                    .on_press(cx.listener(move|this,_,_,cx|{
                        let list=list.clone();
                        this.start_exchange(move|accounts|{
                            accounts.store().bind_task_list(account,selected,&list,Utc::now().timestamp())?;
                            Ok(ExchangeResult::Changed{note:tr("Task list linked. Sync will run in the background.").into(),account_id:Some(account)})
                        },cx);
                    }))));
        }
        for link in &state.snapshot.links {
            let (id, account, enabled) = (link.id, link.account_id, link.enabled);
            let kind = if self
                .accounts
                .iter()
                .any(|row| row.id == account && row.kind == "gmail")
            {
                ProviderKind::Google
            } else {
                ProviderKind::CalDav
            };
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .py_2()
                    .child(style::text(
                        link.name.clone(),
                        TextRole::ListHeaderTitle,
                        cx,
                    ))
                    .child(style::text(
                        if !enabled {
                            tr("Paused · reminders are still available here").into()
                        } else if let Some(error) = &link.error {
                            error.clone()
                        } else if link.last_sync.is_some() {
                            tr("Linked · synced").into()
                        } else {
                            tr("Linked · first sync pending").into()
                        },
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .child(style::text(kind.local_fields(), TextRole::ReadingMeta, cx))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .when(enabled, |row| {
                                row.child(
                                    button("Sync now", palette, cx)
                                        .id(("tasks-sync", id as u64))
                                        .on_press(cx.listener(move |this, _, _, cx| {
                                            this.sync.update(cx, |hub, cx| {
                                                hub.sync_account_now(account, cx)
                                            })
                                        })),
                                )
                            })
                            .child(
                                button(
                                    if enabled {
                                        "Pause reminder sync"
                                    } else {
                                        "Resume reminder sync"
                                    },
                                    palette,
                                    cx,
                                )
                                .id(("tasks-pause", id as u64))
                                .on_press(cx.listener(
                                    move |this, _, _, cx| {
                                        this.start_exchange(
                                            move |accounts| {
                                                accounts.store().enable_task_list(id, !enabled)?;
                                                Ok(ExchangeResult::Changed {
                                                    note: if enabled {
                                                        tr("Reminder sync paused.").into()
                                                    } else {
                                                        tr("Reminder sync resumed.").into()
                                                    },
                                                    account_id: (!enabled).then_some(account),
                                                })
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }
        for conflict in &state.snapshot.conflicts {
            let (list, id) = (conflict.list_id, conflict.reminder_id);
            let account = state
                .snapshot
                .links
                .iter()
                .find(|linked| linked.id == list)
                .map(|linked| linked.account_id);
            panel =
                panel.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(style::text(
                            tr!("Review “{title}”", title = conflict.title),
                            TextRole::ListHeaderTitle,
                            cx,
                        ))
                        .child(style::text(
                            conflict.message.clone(),
                            TextRole::ReadingMeta,
                            cx,
                        ))
                        .child(div().flex().flex_wrap().gap_2().children([true, false].map(
                            |local| {
                                let label = match (local, conflict.uncertain_create) {
                                    (true, true) => "Retry creating on Google",
                                    (false, true) => "Keep local in Inbox",
                                    (true, false) => "Use Snail version",
                                    (false, false) => "Use server version",
                                };
                                button(label, palette, cx)
                                    .id(SharedString::from(format!(
                                        "tasks-conflict-{list}-{id}-{local}"
                                    )))
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.start_exchange(
                                            move |accounts| {
                                                accounts
                                                    .store()
                                                    .resolve_task_sync(list, id, local)?;
                                                Ok(ExchangeResult::Changed {
                                                    note: tr("Choice saved for the next sync.")
                                                        .into(),
                                                    account_id: account,
                                                })
                                            },
                                            cx,
                                        );
                                    }))
                            },
                        ))),
                );
        }
        panel=panel.child(style::text("Import reminders once",TextRole::ListHeaderTitle,cx))
            .child(style::text("An import does not enable sync. Use a Todoist CSV export, a VTODO calendar file, or fetch your Todoist tasks with a personal token.",TextRole::ReadingMeta,cx))
            .child(div().flex().flex_wrap().gap_2()
                .child(button("Open Todoist CSV…",palette,cx).on_press(cx.listener(|this,_,_,cx|this.inspect_reminder_file(false,cx))))
                .child(button("Open VTODO .ics…",palette,cx).on_press(cx.listener(|this,_,_,cx|this.inspect_reminder_file(true,cx)))))
            .child(div().flex().items_center().gap_2()
                .child(div().flex_1().min_w(px(140.)).child(reach::field(&state.token)))
                .child(button("Fetch from Todoist",palette,cx).on_press(cx.listener(|this,_,window,cx|this.inspect_todoist_api(window,cx)))))
            .child(style::text("The Todoist token is stored in the keychain for the fetch and removed when it finishes.",TextRole::ReadingMeta,cx));
        if let Some(plan) = &state.import {
            let projects = plan.projects.iter().filter(|p| !p.inbox).count();
            let tasks: usize = plan.projects.iter().map(|p| p.tasks.len()).sum();
            panel=panel.child(style::text(tr!("{reminders} reminders · {projects} projects · {unparsed} unparsed schedules · {skipped} skipped records", reminders = tasks, projects = projects, unparsed = plan.unparsed_dates, skipped = plan.skipped),TextRole::ReadingMeta,cx))
                .child(div().flex().gap_2()
                    .child(primary_button("Import into Snail",palette,cx).on_press(cx.listener(|this,_,_,cx|{
                        let Some(pane)=this.reminder_exchange.as_mut() else{return;};
                        if pane.busy{return;}
                        let Some(plan)=pane.import.take() else{return;};
                        this.start_exchange(move|accounts|{
                            let result=accounts.store().import_reminders(&plan,Utc::now().timestamp())?;
                            Ok(ExchangeResult::Changed{
                                note:trn!(
                                    result.added,
                                    "Imported {count} reminder. {existed} already here. Dates or repeats kept in notes: {unparsed}.",
                                    "Imported {count} reminders. {existed} already here. Dates or repeats kept in notes: {unparsed}.",
                                    existed = result.existed,
                                    unparsed = result.unparsed_dates
                                ),
                                account_id:None})
                        },cx);
                    })))
                    .child(button("Cancel import",palette,cx).on_press(cx.listener(|this,_,_,cx|{if let Some(pane)=this.reminder_exchange.as_mut(){pane.import=None;}cx.notify();}))));
        }
        panel
            .when(state.busy, |div| {
                div.child(style::text("Working…", TextRole::ReadingMeta, cx))
            })
            .when_some(state.cancel.as_ref().cloned(), |div, cancel| {
                div.child(
                    button("Cancel Google sign-in", palette, cx)
                        .on_press(move |_, _, _| cancel.store(true, Ordering::Relaxed)),
                )
            })
            .when_some(state.status.clone(), |div, status| {
                div.child(style::text(status, TextRole::ReadingMeta, cx))
            })
            .into_any_element()
    }
}

enum ExchangeResult {
    Lists(i64, Vec<TaskList>),
    Plan(ImportPlan),
    Changed {
        note: String,
        account_id: Option<i64>,
    },
}
