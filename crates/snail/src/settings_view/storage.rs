//! Settings → Storage (backlog E23.1, E23.8, E23.10–E23.12): how stored mail is compressed, what
//! the archive holds and where its bytes are, and the tools that keep it the user's: Recompress,
//! Verify and Repair, and Export.

use crate::crash::SpawnGuarded as _;
use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};

use snail_core::archive::pack::PackCodec;
use snail_core::store::{ArchiveStatus, VerifyReport, YearStorage};
use snail_services::sync::RepairReport;
use snail_ui::text::TextRole;

use super::{
    SettingsWorkspace, bytes_label, confirm_block, count_label, labelled_button, sizes_text,
};
use crate::settings::{self, StorageCodec, StorageSettings};
use crate::settings_model::ArchiveSnapshot;
use crate::style;

/// Verify and Repair, as the card shows them.
#[derive(Clone, Debug, Default)]
pub(super) enum ArchiveCheck {
    #[default]
    NotRun,
    Verifying,
    Verified(VerifyReport),
    Repairing,
    Repaired(RepairReport),
}

impl SettingsWorkspace {
    pub(super) fn load_archive(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let codec = settings::storage(cx).codec.pack_codec();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.archive_snapshot(codec) });
        cx.spawn(async move |this, cx| {
            let snapshot = task.await;
            this.update(cx, |this, cx| {
                match snapshot {
                    Ok(snapshot) => this.archive = Some(snapshot),
                    Err(error) => log::warn!("archive numbers: {error:#}"),
                }
                this.poll_recompress(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// While Recompress runs and the pane is open, re-read its progress every few seconds.
    fn poll_recompress(&mut self, cx: &mut Context<Self>) {
        let running = self.archive.as_ref().is_some_and(|archive| {
            archive.status.recompress_to.is_some() && !archive.status.recompress_paused
        });
        if !running || self.pane != super::Pane::Storage || self.archive_polling {
            return;
        }
        self.archive_polling = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            this.update(cx, |this, cx| {
                this.archive_polling = false;
                if this.pane == super::Pane::Storage {
                    this.load_archive(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn set_codec(&mut self, codec: StorageCodec, cx: &mut Context<Self>) {
        if !codec.is_valid() {
            return;
        }
        settings::set_storage(StorageSettings { codec }, cx);
        self.model.set_storage_codec(codec);
        self.recompress_confirm = false;
        self.load_archive(cx);
        cx.notify();
    }

    fn start_recompress(&mut self, cx: &mut Context<Self>) {
        self.recompress_confirm = false;
        let codec = settings::storage(cx).codec.pack_codec();
        self.run_storage_job(
            "Recompressing in the background, one month at a time.",
            move |model| model.start_recompress(codec),
            cx,
        );
    }

    fn pause_recompress(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.run_storage_job(
            if paused {
                "Recompress paused."
            } else {
                "Recompress resumed."
            },
            move |model| model.set_recompress_paused(paused),
            cx,
        );
    }

    fn run_storage_job(
        &mut self,
        label: &'static str,
        job: impl FnOnce(crate::settings_model::SettingsModel) -> anyhow::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { job(model) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.notice = Some(tr(label).into()),
                    Err(error) => this.error = Some(words::error_text(&error)),
                }
                this.load_archive(cx);
            })
            .ok();
        })
        .detach();
    }

    fn verify_archive(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.archive_check,
            ArchiveCheck::Verifying | ArchiveCheck::Repairing
        ) {
            return;
        }
        self.archive_check = ArchiveCheck::Verifying;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.verify_archive() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(report) => this.archive_check = ArchiveCheck::Verified(report),
                    Err(error) => {
                        this.archive_check = ArchiveCheck::NotRun;
                        this.error = Some(tr!(
                            "Verify failed: {error}",
                            error = words::error_text(&error)
                        ));
                    }
                }
                this.load_archive(cx);
            })
            .ok();
        })
        .detach();
    }

    fn repair_archive(&mut self, cx: &mut Context<Self>) {
        let ArchiveCheck::Verified(report) = &self.archive_check else {
            return;
        };
        let damaged = report.damaged.clone();
        self.archive_check = ArchiveCheck::Repairing;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.repair_archive(&damaged) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(report) => this.archive_check = ArchiveCheck::Repaired(report),
                    Err(error) => {
                        this.archive_check = ArchiveCheck::NotRun;
                        this.error = Some(tr!(
                            "Repair failed: {error}",
                            error = words::error_text(&error)
                        ));
                    }
                }
                this.load_archive(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Every account's mail as one mbox file where the user chooses (E23.11).
    fn export_mail(&mut self, cx: &mut Context<Self>) {
        if self.exporting {
            return;
        }
        let name = format!(
            "Snail mail {}.mbox",
            chrono::Local::now().format("%Y-%m-%d")
        );
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Export all mail as mbox"))
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        self.exporting = true;
        self.notice = None;
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded({
            let path = path.clone();
            async move { model.export_mbox(None, &path) }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.exporting = false;
                match result {
                    Ok(report) => {
                        this.notice = Some(trn!(
                            report.messages,
                            "Exported {count} message ({size}) to {path}.{missing}",
                            "Exported {count} messages ({size}) to {path}.{missing}",
                            count = count_label(report.messages),
                            size = bytes_label(report.bytes),
                            path = path.display(),
                            missing = if report.missing > 0 {
                                tr!(
                                    " {count} were not stored on this computer.",
                                    count = count_label(report.missing)
                                )
                            } else {
                                String::new()
                            }
                        ));
                    }
                    Err(error) => {
                        this.error = Some(tr!(
                            "Export failed: {error}",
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

    pub(super) fn storage_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.codec_card(cx))
            .child(self.archive_card(cx))
            .child(self.compression_card(cx))
            .child(self.tools_card(cx))
            .into_any_element()
    }

    fn codec_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let codec = settings::storage(cx).codec;
        let target = codec.pack_codec();
        let level = codec.loose_level();
        let pill = |id: &'static str, label: String, selected: bool, target: StorageCodec| {
            div()
                .id(id)
                .chosen(selected)
                .px_3()
                .h(px(28.0))
                .flex()
                .items_center()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .on_press(cx.listener(move |this, _, _, cx| this.set_codec(target, cx)))
                .child(style::text(label, TextRole::SidebarCount, cx))
        };
        let custom = codec.preset().is_none();
        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(pill(
                "codec-faster",
                tr("Faster (zstd 3)").into(),
                codec == StorageCodec::FASTER,
                StorageCodec::FASTER,
            ))
            .child(pill(
                "codec-balanced",
                tr("Balanced (zstd 9)").into(),
                codec == StorageCodec::BALANCED,
                StorageCodec::BALANCED,
            ))
            .child(pill(
                "codec-smaller",
                tr("Smaller (zstd 19)").into(),
                codec == StorageCodec::SMALLER,
                StorageCodec::SMALLER,
            ))
            .child(pill(
                "codec-smallest",
                match codec {
                    StorageCodec::Xz { .. } => tr!("Smallest ({label})", label = target.label()),
                    _ => tr("Smallest (xz 9)").into(),
                },
                matches!(codec, StorageCodec::Xz { .. }),
                StorageCodec::SMALLEST,
            ))
            .child(pill(
                "codec-custom",
                if custom {
                    tr!("Custom (zstd {level})", level = level)
                } else {
                    tr("Custom").into()
                },
                custom,
                StorageCodec::Zstd {
                    level: if custom { level } else { 12 },
                },
            ));
        if custom {
            row = row
                .child(
                    labelled_button("codec-lower".into(), "−", palette, cx).on_press(cx.listener(
                        move |this, _, _, cx| {
                            this.set_codec(StorageCodec::Zstd { level: level - 1 }, cx)
                        },
                    )),
                )
                .child(
                    labelled_button("codec-higher".into(), "+", palette, cx).on_press(cx.listener(
                        move |this, _, _, cx| {
                            this.set_codec(StorageCodec::Zstd { level: level + 1 }, cx)
                        },
                    )),
                );
        }
        if let StorageCodec::Xz { preset, extreme } = codec {
            row = row
                .child(
                    labelled_button("xz-lower".into(), "−", palette, cx).on_press(cx.listener(
                        move |this, _, _, cx| {
                            let preset = preset.saturating_sub(1);
                            this.set_codec(StorageCodec::Xz { preset, extreme }, cx)
                        },
                    )),
                )
                .child(
                    labelled_button("xz-higher".into(), "+", palette, cx).on_press(cx.listener(
                        move |this, _, _, cx| {
                            let preset = preset + 1;
                            this.set_codec(StorageCodec::Xz { preset, extreme }, cx)
                        },
                    )),
                )
                .child(pill(
                    "xz-extreme",
                    tr("Extreme").into(),
                    extreme,
                    StorageCodec::Xz {
                        preset,
                        extreme: !extreme,
                    },
                ));
        }
        let mut card = card(palette)
            .child(style::text("Compression", TextRole::EventTitle, cx))
            .child(style::text(
                "Applies to mail stored from now on: higher zstd levels are smaller and slower to \
                 write, and every zstd level opens equally fast. Months already packed keep their \
                 setting until you recompress them.",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(row);
        if codec.pack_codec().is_xz() {
            card = card.child(style::text(SMALLEST_WARNING, TextRole::ReadingMeta, cx));
        }

        let Some(archive) = &self.archive else {
            return card.into_any_element();
        };
        let status = &archive.status;
        if let Some(target) = status.recompress_to {
            let paused = status.recompress_paused;
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().flex_1().child(style::text(
                        recompress_progress_text(status, target),
                        TextRole::ReadingMeta,
                        cx,
                    )))
                    .child(
                        labelled_button(
                            "recompress-pause".into(),
                            if paused { "Resume" } else { "Pause" },
                            palette,
                            cx,
                        )
                        .on_press(
                            cx.listener(move |this, _, _, cx| this.pause_recompress(!paused, cx)),
                        ),
                    ),
            );
        } else if archive.other_level.0 > 0 {
            let (packs, bytes) = archive.other_level;
            if self.recompress_confirm {
                card = card.child(confirm_block(
                    tr!("Rewrite {packs} as {label}? About {size} of mail, {target}. It runs in the \
                         background one month at a time, pauses on battery, and every month stays \
                         readable throughout.", packs = packs_label(packs), label = target.label(), size = bytes_label(bytes), target = recompress_estimate(bytes, target)),
                    labelled_button("recompress-yes".into(), "Recompress archive", palette, cx)
                        .on_press(cx.listener(|this, _, _, cx| this.start_recompress(cx))),
                    labelled_button("recompress-no".into(), "Cancel", palette, cx).on_press(
                        cx.listener(|this, _, _, cx| {
                            this.recompress_confirm = false;
                            cx.notify();
                        }),
                    ),
                    palette,
                    cx,
                ));
            } else {
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().flex_1().child(style::text(
                            tr!(
                                "{packs} ({size}) were written with another setting.",
                                packs = packs_label(packs),
                                size = bytes_label(bytes)
                            ),
                            TextRole::ReadingMeta,
                            cx,
                        )))
                        .child(
                            labelled_button(
                                "recompress".into(),
                                "Recompress archive…",
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| {
                                this.recompress_confirm = true;
                                cx.notify();
                            })),
                        ),
                );
            }
        }
        card.into_any_element()
    }

    fn archive_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let mut card = card(palette).child(style::text(
            "Mail on this computer",
            TextRole::EventTitle,
            cx,
        ));
        let Some(archive) = &self.archive else {
            return card
                .child(style::text("Measuring…", TextRole::ReadingMeta, cx))
                .into_any_element();
        };
        card = card.child(style::text(
            packer_text(&archive.status),
            TextRole::ReadingMeta,
            cx,
        ));
        for (address, years) in &archive.accounts {
            card = card.child(div().pt_2().child(style::text(
                address.clone(),
                TextRole::SectionLabel,
                cx,
            )));
            if years.is_empty() {
                card = card.child(style::text(
                    "No mail stored yet.",
                    TextRole::ReadingMeta,
                    cx,
                ));
            }
            for year in years {
                card = card.child(
                    div()
                        .flex()
                        .gap_3()
                        .child(div().w(px(48.0)).child(style::text(
                            year.year.to_string(),
                            TextRole::SidebarCount,
                            cx,
                        )))
                        .child(style::text(year_text(year), TextRole::ReadingMeta, cx)),
                );
            }
        }
        let (articles, logical, physical) = archive.feeds;
        if articles > 0 {
            card = card
                .child(
                    div()
                        .pt_2()
                        .child(style::text("Feeds", TextRole::SectionLabel, cx)),
                )
                .child(style::text(
                    trn!(
                        articles,
                        "{count} article · {size}",
                        "{count} articles · {size}",
                        size = sizes_text(logical, physical)
                    ),
                    TextRole::ReadingMeta,
                    cx,
                ));
        }
        card = card.child(div().pt_2().child(style::text(
            database_text(archive),
            TextRole::ReadingMeta,
            cx,
        )));
        card.into_any_element()
    }

    fn tools_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let busy = matches!(
            self.archive_check,
            ArchiveCheck::Verifying | ArchiveCheck::Repairing
        );
        let mut card = card(palette)
            .child(style::text("Keep it yours", TextRole::EventTitle, cx))
            .child(style::text(
                "Verify reads every stored message back and checks it against its fingerprint. \
                 Export writes standard mbox, which Thunderbird and Apple Mail import.",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        labelled_button(
                            "archive-verify".into(),
                            if busy {
                                "Checking…"
                            } else {
                                "Verify archive"
                            },
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(|this, _, _, cx| this.verify_archive(cx))),
                    )
                    .child(
                        labelled_button(
                            "archive-export".into(),
                            if self.exporting {
                                "Exporting…"
                            } else {
                                "Export all mail…"
                            },
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(|this, _, _, cx| this.export_mail(cx))),
                    ),
            );
        match &self.archive_check {
            ArchiveCheck::NotRun => {}
            ArchiveCheck::Verifying => {
                card = card.child(style::text(
                    "Reading every stored message back…",
                    TextRole::ReadingMeta,
                    cx,
                ));
            }
            ArchiveCheck::Repairing => {
                card = card.child(style::text(
                    "Fetching damaged messages again…",
                    TextRole::ReadingMeta,
                    cx,
                ));
            }
            ArchiveCheck::Verified(report) => {
                card = card.child(style::text(verify_text(report), TextRole::ReadingMeta, cx));
                for message in report.damaged.iter().take(20) {
                    card = card.child(style::text(
                        crate::archive_cli::describe(message),
                        TextRole::SidebarCount,
                        cx,
                    ));
                }
                if !report.damaged.is_empty() {
                    card = card.child(
                        div().flex().child(
                            labelled_button(
                                "archive-repair".into(),
                                "Repair from the provider",
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| this.repair_archive(cx))),
                        ),
                    );
                }
            }
            ArchiveCheck::Repaired(report) => {
                card = card.child(style::text(repair_text(report), TextRole::ReadingMeta, cx));
                for message in report.unrepaired.iter().take(20) {
                    card = card.child(style::text(
                        crate::archive_cli::describe(message),
                        TextRole::SidebarCount,
                        cx,
                    ));
                }
            }
        }
        card.into_any_element()
    }
}

fn card(palette: &snail_ui::theme::Theme) -> Div {
    div()
        .p_4()
        .flex()
        .flex_col()
        .gap_2()
        .rounded(px(palette.radii.card))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
}

fn packs_label(packs: u64) -> String {
    trn!(
        packs,
        "{count} monthly pack",
        "{count} monthly packs",
        count = count_label(packs)
    )
}

/// What Smallest costs (E24.3), from the E24 spike on 50 MB of real mail in 1 MiB frames: xz 9
/// packs 4% smaller than zstd 19 and 12% smaller than zstd 9, but a frame takes about 6 ms to
/// open rather than 0.5 ms, and whole months read back about ten times slower.
const SMALLEST_WARNING: &str = "Smallest packs old months with xz, about 12% smaller than Balanced \
     and 4% smaller than Smaller on real mail. Opening an archived message takes about 6 ms instead \
     of under 1, and search, export and verify read archived months about ten times slower. Mail \
     from the last few months is not packed and stays zstd.";

/// A rough duration for Recompress: the target's single-thread speed, plus reading the old packs
/// back.
fn recompress_estimate(bytes: u64, target: PackCodec) -> String {
    let megabytes_per_second = match target {
        PackCodec::Zstd { level } => match level {
            ..=3 => 150.0,
            4..=9 => 40.0,
            10..=15 => 12.0,
            _ => 3.0,
        },
        PackCodec::Xz { extreme: true, .. } => 2.5,
        PackCodec::Xz { preset, .. } => match preset {
            0..=3 => 15.0,
            4..=6 => 6.0,
            _ => 3.0,
        },
    };
    let seconds = bytes as f64 / 1_000_000.0 / megabytes_per_second;
    if seconds < 90.0 {
        tr("about a minute").into()
    } else if seconds < 90.0 * 60.0 {
        tr!(
            "about {count} minutes",
            count = (seconds / 60.0).round() as u64
        )
    } else {
        tr!(
            "about {count} hours",
            count = words::decimal(seconds / 3600.0, 0)
        )
    }
}

fn recompress_progress_text(status: &ArchiveStatus, target: PackCodec) -> String {
    let left = packs_label(status.packs_to_recompress);
    let target = target.label();
    if status.packs_to_recompress == 0 {
        tr!("Recompress to {target} is finishing.", target = target)
    } else if status.recompress_paused {
        tr!(
            "Recompress to {target} is paused: {left} to go.",
            target = target,
            left = left
        )
    } else {
        tr!(
            "Recompressing to {target}: {left} to go.",
            target = target,
            left = left
        )
    }
}

/// What the packer has done and is waiting to do.
fn packer_text(status: &ArchiveStatus) -> String {
    let mut text = if status.packs == 0 {
        tr("Mail is packed by month once a month has been over for 60 days; nothing is packed yet.")
            .to_string()
    } else {
        tr!(
            "{count} messages in {packs}: {size}.",
            count = count_label(status.packed_messages),
            packs = packs_label(status.packs),
            size = sizes_text(status.packed_logical, status.packed_physical)
        )
    };
    if status.months_waiting > 0 {
        text.push_str(&trn!(
            status.months_waiting,
            " {count} month is waiting to be packed in the background.",
            " {count} months are waiting to be packed in the background.",
            count = count_label(status.months_waiting)
        ));
    }
    if status.deleted_in_packs > 0 {
        text.push_str(&trn!(
            status.deleted_in_packs,
            " {count} deleted message is still in a pack until it is compacted.",
            " {count} deleted messages are still in packs until they are compacted.",
            count = count_label(status.deleted_in_packs)
        ));
    }
    text
}

fn year_text(year: &YearStorage) -> String {
    let disk = year.loose_disk + year.packed_disk;
    let mut text = tr!(
        "{count} messages · {size}",
        count = count_label(year.messages),
        size = sizes_text(year.logical, disk)
    );
    match (year.loose_messages, year.packed_messages) {
        (0, _) => text.push_str(tr(" · packed")),
        (_, 0) => text.push_str(tr(" · loose")),
        (loose, packed) => text.push_str(&tr!(
            " · {packed} packed, {loose} loose",
            packed = count_label(packed),
            loose = count_label(loose)
        )),
    }
    text
}

fn database_text(archive: &ArchiveSnapshot) -> String {
    match archive.database_parts {
        Some((messages, search)) => tr!(
            "Database: {size} (message list and text {messages}, search index {index}).",
            size = bytes_label(archive.database_bytes),
            messages = bytes_label(messages),
            index = bytes_label(search)
        ),
        None => tr!(
            "Database: {size}.",
            size = bytes_label(archive.database_bytes)
        ),
    }
}

fn verify_text(report: &VerifyReport) -> String {
    let checked = tr!(
        "{packed} packed and {loose} loose messages checked",
        packed = count_label(report.packed_messages),
        loose = count_label(report.loose_objects)
    );
    match report.damaged.len() {
        0 => tr!("{checked}: all intact.", checked = checked),
        1 => tr!("{checked}: 1 is damaged.", checked = checked),
        damaged => tr!(
            "{checked}: {count} are damaged.",
            checked = checked,
            count = count_label(damaged as u64)
        ),
    }
}

fn repair_text(report: &RepairReport) -> String {
    let mut text = tr!(
        "Repaired {count} from the provider",
        count = count_label(report.repaired)
    );
    if report.repacked > 0 {
        text.push_str(&tr!(
            " and rewrote {files}",
            files = packs_label(report.repacked)
        ));
    }
    text.push('.');
    if !report.unrepaired.is_empty() {
        text.push_str(&tr!(
            " {count} could not be repaired: they are gone from the provider, changed there, or \
             came from an account Repair cannot fetch from.",
            count = count_label(report.unrepaired.len() as u64)
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{packer_text, recompress_estimate, recompress_progress_text, year_text};
    use snail_core::archive::pack::PackCodec;
    use snail_core::store::{ArchiveStatus, YearStorage};

    #[test]
    fn storage_numbers_read_plainly() {
        let zstd = |level| PackCodec::Zstd { level };
        assert_eq!(recompress_estimate(10_000_000, zstd(9)), "about a minute");
        assert_eq!(
            recompress_estimate(3_000_000_000, zstd(19)),
            "about 17 minutes"
        );
        assert_eq!(
            recompress_estimate(100_000_000_000, zstd(19)),
            "about 9 hours"
        );
        let xz = PackCodec::Xz {
            preset: 9,
            extreme: true,
        };
        assert_eq!(recompress_estimate(3_000_000_000, xz), "about 20 minutes");
        let recompressing = ArchiveStatus {
            packs_to_recompress: 3,
            ..Default::default()
        };
        assert_eq!(
            recompress_progress_text(&recompressing, xz),
            "Recompressing to xz 9e: 3 monthly packs to go."
        );
        let status = ArchiveStatus {
            packs: 12,
            packed_messages: 4_000,
            packed_logical: 400_000_000,
            packed_physical: 80_000_000,
            months_waiting: 1,
            ..Default::default()
        };
        let text = packer_text(&status);
        assert!(
            text.starts_with("4,000 messages in 12 monthly packs"),
            "{text}"
        );
        assert!(text.contains("1 month is waiting"), "{text}");
        let year = YearStorage {
            year: 2019,
            messages: 10,
            logical: 1_000_000,
            loose_messages: 0,
            loose_disk: 0,
            packed_messages: 10,
            packed_disk: 200_000,
        };
        assert!(
            year_text(&year).ends_with("· packed"),
            "{}",
            year_text(&year)
        );
    }
}
