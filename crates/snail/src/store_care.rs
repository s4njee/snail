//! Opening the store at launch and watching over it afterwards (backlogv2 S3.1).

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::App;
use serde::{Deserialize, Serialize};
use snail_core::paths::Paths;
use snail_core::settings::SettingsStore;
use snail_core::store::{Recovery, Store};

/// How long after launch the store is checked, once the first sync has had its turn.
const SETTLE: Duration = Duration::from_secs(3 * 60);
const CHECK_EVERY: i64 = 7 * 86_400;
const SECTION: &str = "store-check";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Checked {
    /// When the store was last read through and found sound.
    #[serde(default)]
    at: i64,
    /// Set while Snail runs. Still set at launch, it means the last run was cut short.
    #[serde(default)]
    running: bool,
}

impl Checked {
    fn due(self, now: i64) -> bool {
        self.running || now - self.at >= CHECK_EVERY || self.at > now
    }
}

/// Open the store, repairing it if it is damaged. `None` after telling the user why it cannot be.
/// A command-line run only ever opens: a repair waits for someone who can read about it.
pub fn open(paths: &Paths, command_line: bool) -> Option<Arc<Store>> {
    let opened = if command_line {
        Store::open(paths).map(|store| (store, None))
    } else {
        Store::open_or_recover(paths)
    };
    match opened {
        Ok((store, recovery)) => {
            if let Some(recovery) = recovery {
                log::warn!("the store was repaired: {recovery:?}");
                tell(
                    "Snail repaired its mail database",
                    &repaired(&recovery),
                    rfd::MessageLevel::Warning,
                );
            }
            Some(Arc::new(store))
        }
        Err(error) => {
            log::error!("could not open the store: {error:#}");
            eprintln!("Could not open Snail’s mail database: {error:#}");
            if !command_line {
                tell(
                    "Snail could not open its mail database",
                    &format!(
                        "{error:#}.\n\nNothing was deleted. The database is at {}, and copies made \
                         before updates are in {}.",
                        paths.store_db().display(),
                        snail_core::store::backup_directory(paths).display()
                    ),
                    rfd::MessageLevel::Error,
                );
            }
            None
        }
    }
}

fn tell(title: &str, text: &str, level: rfd::MessageLevel) {
    rfd::MessageDialog::new()
        .set_level(level)
        .set_title(title)
        .set_description(text)
        .show();
}

fn repaired(recovery: &Recovery) -> String {
    let result = if recovery.from_backup {
        "The database could not be read at all, so Snail went back to the copy it made before its \
         last update. Drafts, reminders and unsent mail from after that are gone."
    } else if recovery.incomplete.is_empty() {
        "Everything in it was carried over, including drafts, unsent mail and reminders."
    } else {
        "Everything that could still be read was carried over. Some drafts, reminders or messages \
         may be missing."
    };
    format!(
        "The database was damaged. {result}\n\nMail and calendars will sync again from your \
         accounts. The damaged file was kept at {}.",
        recovery.damaged.display()
    )
}

/// Note that Snail is running, and read the store through once a week, or after a run that was cut
/// short. Damage found here is repaired at the next launch, before anything uses the store.
pub fn watch(store: Arc<Store>, paths: Paths, cx: &mut App) {
    let settings = SettingsStore::new(&paths);
    let last = settings.load::<Checked>(SECTION);
    let due = last.due(chrono::Utc::now().timestamp());
    save(
        &settings,
        Checked {
            running: true,
            ..last
        },
    );
    let at_quit = settings.clone();
    cx.on_app_quit(move |_| {
        let last = at_quit.load::<Checked>(SECTION);
        save(
            &at_quit,
            Checked {
                running: false,
                ..last
            },
        );
        std::future::ready(())
    })
    .detach();
    if !due {
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(SETTLE).await;
        let checked = cx
            .background_executor()
            .spawn(async move {
                // Held so that the store outlives its check.
                let _store = store;
                Store::check_for_damage(&paths)
            })
            .await;
        match checked {
            Ok(true) => save(
                &settings,
                Checked {
                    at: chrono::Utc::now().timestamp(),
                    running: true,
                },
            ),
            Ok(false) => {
                log::error!("the store is damaged; it is repaired at the next launch");
                cx.update(|cx| {
                    crate::local_message::show_error(
                        "Snail’s mail database is damaged. Quit Snail and open it again to repair \
                         it. Drafts, unsent mail and reminders are carried over wherever they can \
                         be read."
                            .into(),
                        cx,
                    )
                });
            }
            Err(error) => log::warn!("could not check the store: {error:#}"),
        }
    })
    .detach();
}

fn save(settings: &SettingsStore, value: Checked) {
    if let Err(error) = settings.save(SECTION, &value) {
        log::warn!("could not note the store check: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_due_weekly_and_after_a_run_cut_short() {
        let now = 100 * 86_400;
        let sound = |at, running| Checked { at, running };
        assert!(Checked::default().due(now));
        assert!(!sound(now - 86_400, false).due(now));
        assert!(sound(now - 86_400, true).due(now));
        assert!(sound(now - CHECK_EVERY, false).due(now));
        assert!(sound(now + 86_400, false).due(now), "the clock went back");
    }

    #[test]
    fn a_repair_says_what_may_be_missing() {
        let mut recovery = Recovery {
            damaged: "damaged.sqlite".into(),
            rows: 10,
            incomplete: Vec::new(),
            from_backup: false,
        };
        assert!(repaired(&recovery).contains("Everything in it was carried over"));
        recovery.incomplete.push("message".into());
        assert!(repaired(&recovery).contains("may be missing"));
        recovery.from_backup = true;
        assert!(repaired(&recovery).contains("are gone"));
        assert!(repaired(&recovery).contains("damaged.sqlite"));
    }
}
