//! Settings → Accounts → Import from Thunderbird (backlogv2 S6.1, S6.4).

use crate::crash::SpawnGuarded as _;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::path::PathBuf;

use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_services::thunderbird::{Account, Kind, Profile};
use snail_ui::text::TextRole;

use super::labelled_button;
use crate::settings_model::{SettingsModel, ThunderbirdFilters};
use crate::style;

/// What the pane asks the Settings window to do.
pub enum Wanted {
    /// Open the account form filled in from this account.
    SetUp(Account),
    /// Import a mail directory into folders on this computer, below `under`.
    Mail { folder: PathBuf, under: String },
}

pub struct ThunderbirdPane {
    model: SettingsModel,
    profile: Option<Profile>,
    /// Each profile account's id here, for those connected already.
    here: Vec<Option<i64>>,
    looking: bool,
    busy: bool,
    /// What the last import did, line by line.
    report: Vec<String>,
}

impl EventEmitter<Wanted> for ThunderbirdPane {}

impl ThunderbirdPane {
    pub fn new(model: SettingsModel, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            model,
            profile: None,
            here: Vec::new(),
            looking: false,
            busy: false,
            report: Vec::new(),
        };
        this.look(None, cx);
        this
    }

    /// Read the profile in `folder`, or the one Thunderbird opens.
    fn look(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        self.looking = true;
        self.report.clear();
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.thunderbird_profile(folder) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.looking = false;
                match result {
                    Ok(profile) => {
                        this.profile = profile;
                        this.refresh(cx);
                    }
                    Err(error) => this.report = vec![words::error_text(&error)],
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// See again which accounts are connected.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.here = self
            .profile
            .iter()
            .flat_map(|profile| &profile.accounts)
            .map(|account| self.model.account_with_address(&account.address))
            .collect();
        cx.notify();
    }

    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        let pick = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr("Choose a Thunderbird profile").into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = pick.await;
            this.update(cx, |this, cx| match picked {
                Ok(Ok(Some(paths))) => this.look(paths.into_iter().next(), cx),
                Ok(Ok(None)) => {}
                _ => {
                    this.report = vec![tr("Could not open a folder picker.").into()];
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn run(
        &mut self,
        work: impl FnOnce(&SettingsModel) -> anyhow::Result<Vec<String>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.report = vec![tr("Importing…").into()];
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { work(&model) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.report = result.unwrap_or_else(|error| vec![words::error_text(&error)]);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn row(&self, index: usize, account: &Account, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let here = self.here.get(index).copied().flatten();
        let mut buttons = div().flex().flex_wrap().flex_none().gap_2();
        let state = match (here, account.kind) {
            (Some(_), _) => "Already in Snail",
            (None, Kind::Imap) => "Ready to set up. You sign in again.",
            (None, Kind::Pop) => {
                "A POP account. Snail connects over IMAP, which most providers now offer."
            }
        };
        match here {
            None => {
                let account = account.clone();
                buttons = buttons.child(
                    labelled_button(format!("thunderbird-setup-{index}"), "Set up…", palette, cx)
                        .on_press(
                            cx.listener(move |_, _, _, cx| cx.emit(Wanted::SetUp(account.clone()))),
                        ),
                );
            }
            Some(id) => {
                let identities = account.identities.clone();
                buttons = buttons.child(
                    labelled_button(
                        format!("thunderbird-names-{index}"),
                        "Import names and signatures",
                        palette,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        let identities = identities.clone();
                        this.run(
                            move |model| {
                                Ok(vec![match model.import_identities(id, &identities)? {
                                    0 => tr("Every address already has its name and signature.")
                                        .into(),
                                    count => {
                                        trn!(
                                            count,
                                            "{count} address updated. See From addresses.",
                                            "{count} addresses updated. See From addresses."
                                        )
                                    }
                                }])
                            },
                            cx,
                        );
                    })),
                );
                if account.has_filters() {
                    let account = account.clone();
                    buttons = buttons.child(
                        labelled_button(
                            format!("thunderbird-filters-{index}"),
                            "Import filters",
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            let account = account.clone();
                            this.run(
                                move |model| Ok(filter_report(model.import_filters(id, &account)?)),
                                cx,
                            );
                        })),
                    );
                }
            }
        }
        if let Some(folder) = account.mail.clone() {
            let under = account.address.clone();
            buttons = buttons.child(
                labelled_button(
                    format!("thunderbird-mail-{index}"),
                    "Import its mail",
                    palette,
                    cx,
                )
                .on_press(cx.listener(move |_, _, _, cx| {
                    cx.emit(Wanted::Mail {
                        folder: folder.clone(),
                        under: under.clone(),
                    })
                })),
            );
        }
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w(px(220.0))
                    .child(style::text(
                        account.address.clone(),
                        TextRole::ButtonLabel,
                        cx,
                    ))
                    .child(style::text(state, TextRole::ReadingMeta, cx)),
            )
            .child(buttons)
            .into_any_element()
    }
}

fn filter_report(done: ThunderbirdFilters) -> Vec<String> {
    let mut lines = vec![match done.known {
        0 => trn!(
            done.added,
            "{count} filter added. See Filters.",
            "{count} filters added. See Filters."
        ),
        known => trn!(
            done.added,
            "{count} filter added, {known} already here. See Filters.",
            "{count} filters added, {known} already here. See Filters.",
            known = known
        ),
    }];
    lines.extend(
        done.skipped
            .into_iter()
            .map(|(name, why)| tr!("“{name}” was left out: {why}.", name = name, why = why)),
    );
    lines
}

impl Render for ThunderbirdPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let mut content = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text(
                "Import from Thunderbird",
                TextRole::EventTitle,
                cx,
            ));
        content = match &self.profile {
            None => content.child(style::text(
                if self.looking {
                    "Looking for Thunderbird on this computer…"
                } else {
                    "Snail found no Thunderbird profile here. You can choose its folder yourself; in Thunderbird, Help, Troubleshooting Information shows where it is."
                },
                TextRole::ReadingMeta,
                cx,
            )),
            Some(profile) => {
                let folder = profile.folder.clone();
                let local = profile.local_folders.clone();
                content
                    .child(style::text(
                        tr!("Read from {folder}. Nothing there is changed, and passwords are not read.", folder = folder.display()),
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .children(
                        profile
                            .accounts
                            .iter()
                            .enumerate()
                            .map(|(index, account)| self.row(index, account, cx)),
                    )
                    .when_some(local, |card, local| {
                        card.child(
                            labelled_button(
                                "thunderbird-local".into(),
                                "Import Local Folders",
                                palette,
                                cx,
                            )
                            .self_start()
                            .on_press(cx.listener(move |_, _, _, cx| {
                                cx.emit(Wanted::Mail {
                                    folder: local.clone(),
                                    under: String::new(),
                                })
                            })),
                        )
                    })
                    .child(
                        labelled_button(
                            "thunderbird-contacts".into(),
                            "Import address books",
                            palette,
                            cx,
                        )
                        .self_start()
                        .on_press(cx.listener(move |this, _, _, cx| {
                            let folder = folder.clone();
                            this.run(
                                move |model| {
                                    let done = model.import_thunderbird_contacts(&folder)?;
                                    Ok(vec![tr!("Address books: {added} added, {updated} updated, {unchanged} already here. See Contacts.", added = done.added, updated = done.updated, unchanged = done.unchanged)])
                                },
                                cx,
                            );
                        })),
                    )
            }
        };
        content
            .children(
                self.report
                    .iter()
                    .map(|line| style::text(line.clone(), TextRole::ReadingMeta, cx)),
            )
            .child(
                labelled_button(
                    "thunderbird-folder".into(),
                    "Choose another profile…",
                    palette,
                    cx,
                )
                .self_start()
                .on_press(cx.listener(|this, _, _, cx| this.choose_folder(cx))),
            )
    }
}
