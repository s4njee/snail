//! Settings → Accounts → Mail on this computer (backlogv2 S6.2): import mail files into folders
//! that no server has, and empty their Trash.

use crate::crash::SpawnGuarded as _;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_services::mail_import::{self, Report, Source};
use snail_ui::text::TextRole;

use super::{confirm_block, labelled_button};
use crate::settings_model::SettingsModel;
use crate::style;

/// Local mail changed, so the sidebar is out of date.
pub struct Changed;

pub struct LocalMailPane {
    model: SettingsModel,
    /// Set while an import runs.
    running: Option<Arc<AtomicBool>>,
    emptying: bool,
    report: Vec<String>,
}

impl EventEmitter<Changed> for LocalMailPane {}

fn messages(count: usize) -> String {
    trn!(count, "{count} message", "{count} messages")
}

fn summary(done: Report) -> Vec<String> {
    let mut first = match done.known {
        0 => tr!("{messages} added.", messages = messages(done.added)),
        known => tr!(
            "{messages} added, {count} imported before.",
            messages = messages(done.added),
            count = known
        ),
    };
    if done.cancelled {
        first.push_str(tr(" Stopped. Import again to go on where it left off."));
    } else if done.added > 0 {
        first.push_str(tr(" They are in Mail, under On this computer."));
    }
    let failed = done
        .failed
        .into_iter()
        .map(|error| tr!("Could not read all of {error}", error = error));
    std::iter::once(first).chain(failed).collect()
}

impl LocalMailPane {
    pub fn new(model: SettingsModel) -> Self {
        Self {
            model,
            running: None,
            emptying: false,
            report: Vec::new(),
        }
    }

    fn pick(&mut self, folder: bool, cx: &mut Context<Self>) {
        let pick = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: !folder,
            prompt: Some(tr("Import mail").into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = pick.await;
            this.update(cx, |this, cx| match picked {
                Ok(Ok(Some(paths))) => {
                    this.import(move || mail_import::from_paths(&paths), cx);
                }
                Ok(Ok(None)) => {}
                _ => {
                    this.report = vec![tr("Could not open a file picker.").into()];
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Import one of Thunderbird's mail directories into folders below `under`.
    pub fn import_thunderbird(&mut self, mail: PathBuf, under: String, cx: &mut Context<Self>) {
        self.import(move || mail_import::from_thunderbird(&mail, &under), cx);
    }

    fn import(
        &mut self,
        find: impl FnOnce() -> anyhow::Result<Vec<Source>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.running = Some(cancel.clone());
        self.report = vec![tr("Looking for mail…").into()];
        let progress = Arc::new(std::sync::Mutex::new((String::new(), 0)));
        let model = self.model.clone();
        let task = {
            let (cancel, progress) = (cancel.clone(), progress.clone());
            cx.background_executor().spawn_guarded(async move {
                let sources = find()?;
                anyhow::ensure!(!sources.is_empty(), "There is no mail in that folder.");
                model.import_mail(&sources, &cancel, &mut |folder, count| {
                    *progress.lock().unwrap() = (folder.to_owned(), count);
                })
            })
        };
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let alive = this.update(cx, |this, cx| {
                    let (folder, count) = progress.lock().unwrap().clone();
                    if this.running.is_some() && !folder.is_empty() {
                        this.report = vec![tr!(
                            "{folder}: {count} so far",
                            folder = folder,
                            count = messages(count)
                        )];
                        cx.notify();
                    }
                    this.running.is_some()
                });
                if !alive.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.running = None;
                this.report = match result {
                    Ok(done) => summary(done),
                    Err(error) => vec![words::error_text(&error)],
                };
                cx.emit(Changed);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

impl Render for LocalMailPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let trash = self.model.local_trash_count();
        let buttons = div().flex().flex_wrap().gap_2();
        let buttons = if let Some(cancel) = self.running.clone() {
            buttons.child(
                labelled_button("local-mail-stop".into(), "Stop", palette, cx)
                    .on_press(move |_, _, _| cancel.store(true, Ordering::Relaxed)),
            )
        } else {
            buttons
                .child(
                    labelled_button("local-mail-files".into(), "Import mail files…", palette, cx)
                        .on_press(cx.listener(|this, _, _, cx| this.pick(false, cx))),
                )
                .child(
                    labelled_button("local-mail-folder".into(), "Import a folder…", palette, cx)
                        .on_press(cx.listener(|this, _, _, cx| this.pick(true, cx))),
                )
                .when(trash > 0, |row| {
                    row.child(
                        labelled_button("local-mail-empty".into(), "Empty Trash…", palette, cx)
                            .on_press(cx.listener(|this, _, _, cx| {
                                this.emptying = true;
                                cx.notify();
                            })),
                    )
                })
        };
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Mail on this computer", TextRole::EventTitle, cx))
            .child(style::text(
                "Folders that no mail server has. Import mbox files, .eml messages or a folder of Thunderbird mail, or move messages here from any account. Snail keeps the only copy, so include it in your backups.",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(buttons)
            .when(self.emptying && trash > 0, |card| {
                card.child(confirm_block(
                    tr!("Delete {trash} from this computer’s Trash for good? This can’t be undone.", trash = messages(trash)),
                    labelled_button("local-mail-empty-yes".into(), "Delete for good", palette, cx)
                        .on_press(cx.listener(|this, _, _, cx| {
                            this.emptying = false;
                            this.report = vec![match this.model.empty_local_trash() {
                                Ok(count) => tr!("{count} deleted.", count = messages(count)),
                                Err(error) => words::error_text(&error),
                            }];
                            cx.emit(Changed);
                            cx.notify();
                        })),
                    labelled_button("local-mail-empty-no".into(), "Cancel", palette, cx).on_press(
                        cx.listener(|this, _, _, cx| {
                            this.emptying = false;
                            cx.notify();
                        }),
                    ),
                    palette,
                    cx,
                ))
            })
            .children(
                self.report
                    .iter()
                    .map(|line| style::text(line.clone(), TextRole::ReadingMeta, cx)),
            )
    }
}
