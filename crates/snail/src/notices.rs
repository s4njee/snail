//! What the app has to say about itself, across the top of every workspace until dismissed: a
//! repaired database, a crash, damage found while running (backlogv2 S3.1, S3.2).

use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::paths::Paths;
use snail_core::store::{Store, StoreRepair, damage_seen};
use snail_ui::text::TextRole;

use crate::message_actions::button;
use crate::reach::Press as _;
use crate::settings_model::SettingsModel;
use crate::style;

/// How often a running app looks at whether SQLite reported damage.
const DAMAGE_POLL: Duration = Duration::from_secs(20);
/// The full read of the store waits until launch work is done.
const CHECK_AFTER: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Rebuilt { from_backup: bool },
    Crashed,
    Damaged,
}

impl Notice {
    fn text(&self) -> &'static str {
        match self {
            Self::Rebuilt { from_backup: false } => {
                "Snail’s database was damaged, so it was rebuilt from everything that could still be read. Your accounts are fetching anything that is missing. The damaged file is kept in the backups folder."
            }
            Self::Rebuilt { from_backup: true } => {
                "Snail’s database could not be read, so it was restored from the copy made before the last upgrade. Your accounts are fetching newer mail. Check your drafts and reminders. Messages that were waiting to be sent then are not sent again."
            }
            Self::Crashed => {
                "Snail closed unexpectedly last time. Copy diagnostics puts what happened on the clipboard, for a bug report. Nothing is sent anywhere."
            }
            Self::Damaged => {
                "Snail’s database is damaged. Quit and open Snail again, and it will repair it, which can take a few minutes, and fetch anything that is missing."
            }
        }
    }
}

pub struct Notices {
    shown: Vec<Notice>,
    settings: SettingsModel,
    _watch: Task<()>,
}

struct Shared(Entity<Notices>);
impl Global for Shared {}

impl Notices {
    pub fn install(
        paths: Paths,
        settings: SettingsModel,
        repair: Option<StoreRepair>,
        crashed: bool,
        cx: &mut App,
    ) {
        let mut shown = Vec::new();
        if let Some(StoreRepair::Rebuilt { from_backup, .. }) = repair {
            shown.push(Notice::Rebuilt { from_backup });
        }
        if crashed {
            shown.push(Notice::Crashed);
        }
        let entity = cx.new(|cx: &mut Context<Self>| {
            cx.background_executor()
                .spawn({
                    let wait = cx.background_executor().timer(CHECK_AFTER);
                    async move {
                        wait.await;
                        match Store::check_if_due(&paths, chrono::Utc::now().timestamp()) {
                            Ok(_) => {}
                            Err(error) => log::warn!("could not check the store: {error:#}"),
                        }
                    }
                })
                .detach();
            Self {
                shown,
                settings,
                _watch: cx.spawn(async move |this, cx| {
                    while !damage_seen() {
                        cx.background_executor().timer(DAMAGE_POLL).await;
                    }
                    this.update(cx, |this, cx| {
                        this.shown.push(Notice::Damaged);
                        cx.notify();
                    })
                    .ok();
                }),
            }
        });
        cx.set_global(Shared(entity));
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<Shared>().map(|shared| shared.0.clone())
    }
}

impl Render for Notices {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let rows = self
            .shown
            .iter()
            .enumerate()
            .map(|(index, notice)| {
                div()
                    .id(("app-notice", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .bg(style::color(palette.colors.sunken))
                    .child(div().flex_1().min_w_0().child(style::text(
                        notice.text(),
                        TextRole::SettingsRowTitle,
                        cx,
                    )))
                    .child(
                        button(("app-notice-copy", index), "Copy diagnostics", cx).on_press(
                            cx.listener(|this, _, _, cx| {
                                let text = this.settings.diagnostics();
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }),
                        ),
                    )
                    .child(
                        button(("app-notice-dismiss", index), "Dismiss", cx).on_press(cx.listener(
                            move |this, _, _, cx| {
                                this.shown.remove(index);
                                cx.notify();
                            },
                        )),
                    )
            })
            .collect::<Vec<_>>();
        div().flex().flex_col().flex_none().children(rows)
    }
}
