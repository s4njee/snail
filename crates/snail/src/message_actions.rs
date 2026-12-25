use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use gpui_kit::component::{Root, TitleBar, input::InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::compose;
use snail_ui::{commands::CommandId, text::TextRole};

use crate::{mail_model::MailModel, style};

#[derive(Default)]
struct DragFiles(Vec<tempfile::TempDir>);
impl Global for DragFiles {}

fn temporary_file(name: &str, bytes: &[u8], cx: &mut App) -> Result<PathBuf> {
    let dir = tempfile::Builder::new().prefix("snail-export-").tempdir()?;
    let path = dir.path().join(crate::shell::safe_attachment_name(name));
    std::fs::write(&path, bytes)?;
    if cx.try_global::<DragFiles>().is_none() {
        cx.set_global(DragFiles::default());
    }
    cx.global_mut::<DragFiles>().0.push(dir);
    Ok(path)
}

pub fn subject_filename(subject: Option<&str>, ext: &str) -> String {
    let subject = subject.unwrap_or(tr("Message")).trim();
    let mut end = subject.len().min(180);
    while !subject.is_char_boundary(end) {
        end -= 1;
    }
    let subject = if end == 0 { "Message" } else { &subject[..end] };
    format!("{}.{ext}", crate::shell::safe_attachment_name(subject))
}

pub fn drag_messages(mail: &MailModel, ids: &[i64], cx: &mut App) -> Option<ExternalDragPayload> {
    let mut paths = Vec::new();
    let mut left = 96 * 1024 * 1024;
    for id in ids.iter().take(64) {
        let Some(raw) = mail.raw(*id) else { continue };
        if raw.len() > left {
            break;
        }
        let filename =
            subject_filename(mail.message(*id).and_then(|m| m.subject).as_deref(), "eml");
        if let Ok(path) = temporary_file(&filename, &raw, cx) {
            paths.push((path, false));
            left -= raw.len();
        }
    }
    (!paths.is_empty()).then(|| ExternalDragPayload::Files(FileDragPaths::new(paths)))
}

pub fn drag_attachment(
    raw: &[u8],
    index: usize,
    name: &str,
    cx: &mut App,
) -> Option<ExternalDragPayload> {
    let bytes = snail_core::mime::attachment_bytes(raw, index)?;
    let path = temporary_file(name, &bytes, cx).ok()?;
    Some(ExternalDragPayload::Files(FileDragPaths::new([(
        path, false,
    )])))
}

/// Whether an attachment is a calendar file, by its type or its name.
pub fn is_calendar(attachment: &snail_core::mime::Attachment) -> bool {
    let kind = attachment.content_type.as_deref().unwrap_or_default();
    let kind = kind.split(';').next().unwrap_or_default().trim();
    kind.eq_ignore_ascii_case("text/calendar")
        || kind.eq_ignore_ascii_case("application/ics")
        || attachment
            .filename
            .as_deref()
            .and_then(|name| Path::new(name).extension())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("ics"))
}

/// Write every attachment into `folder`, one name per attachment in message order. A name that is
/// taken, by a file already there or by another attachment, gets a number. Returns how many.
pub fn save_attachments(raw: &[u8], names: &[String], folder: &Path) -> Result<usize> {
    for (index, name) in names.iter().enumerate() {
        let bytes = snail_core::mime::attachment_bytes(raw, index)
            .with_context(|| tr!("{name} is unavailable", name = name))?;
        let path = free_path(folder, &crate::shell::safe_attachment_name(name));
        snail_core::atomic_file::atomic_write(&path, &bytes)
            .with_context(|| tr!("{name} could not be written", name = name))?;
    }
    Ok(names.len())
}

fn free_path(folder: &Path, name: &str) -> PathBuf {
    let path = folder.join(name);
    if !path.exists() {
        return path;
    }
    let stem = Path::new(name)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let extension = Path::new(name)
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    (2..)
        .map(|number| folder.join(format!("{stem} ({number}){extension}")))
        .find(|path| !path.exists())
        .expect("some number is free")
}

fn save_file(name: &str, bytes: Vec<u8>, cx: &mut App) {
    let dir = dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir);
    let prompt = cx.prompt_for_new_path(&dir, Some(name));
    cx.spawn(async move |cx| match prompt.await {
        Ok(Ok(Some(path))) => {
            let task = cx
                .background_executor()
                .spawn_guarded(async move { snail_core::atomic_file::atomic_write(&path, &bytes) });
            if let Err(error) = task.await {
                cx.update(|cx| {
                    crate::local_message::show_error(
                        tr!("Couldn’t save that file: {error}", error = error),
                        cx,
                    )
                });
            }
        }
        Ok(Err(error)) => {
            cx.update(|cx| {
                crate::local_message::show_error(
                    tr!("Couldn’t open the save dialog: {error}", error = error),
                    cx,
                )
            });
        }
        _ => {}
    })
    .detach();
}

pub fn run(action: CommandId, mail: MailModel, id: i64, window: &mut Window, cx: &mut App) {
    let Some(raw) = mail.raw(id) else {
        crate::local_message::show_error(
            tr("The original message is not available on this computer.").into(),
            cx,
        );
        return;
    };
    let subject = mail.message(id).and_then(|row| row.subject);
    let filename = subject_filename(subject.as_deref(), "eml");
    match action {
        CommandId::SaveEml => save_file(&filename, raw, cx),
        CommandId::ViewSource => open_source(raw, filename, cx),
        CommandId::PrintMail | CommandId::SaveMailPdf => {
            match crate::pdf_message::render(&raw, window, cx) {
                Ok(bytes) if action == CommandId::SaveMailPdf => {
                    save_file(&subject_filename(subject.as_deref(), "pdf"), bytes, cx)
                }
                Ok(bytes) => {
                    let name = subject_filename(subject.as_deref(), "pdf");
                    match temporary_file(&name, &bytes, cx) {
                        Ok(path) => crate::pdf_message::print(&path, cx),
                        Err(error) => crate::local_message::show_error(
                            tr!(
                                "Couldn’t prepare the print file: {error}",
                                error = words::error_text(&error)
                            ),
                            cx,
                        ),
                    }
                }
                Err(error) => crate::local_message::show_error(
                    tr!(
                        "Couldn’t render the message for print: {error}",
                        error = words::error_text(&error)
                    ),
                    cx,
                ),
            }
        }
        CommandId::ForwardAttached | CommandId::EditAsNew => {
            match snail_core::mime::parse_raw(&raw) {
                Ok(original) => {
                    let mut draft = if action == CommandId::ForwardAttached {
                        compose::forward_attached(&original, raw, filename)
                    } else {
                        compose::edit_as_new(&original, &raw)
                    };
                    draft.from_addr = mail.from_for_message(mail.account_of(id), &original);
                    crate::compose::open(mail, draft, cx);
                }
                Err(error) => crate::local_message::show_error(words::error_text(&error), cx),
            }
        }
        CommandId::RedirectMessage => {
            let accounts = mail
                .senders()
                .into_iter()
                .filter(|a| a.kind != "gmail")
                .collect::<Vec<_>>();
            if accounts.is_empty() {
                crate::local_message::show_error(tr("Redirect requires an SMTP account so only the Resent-To recipients receive the message. Gmail can forward it as an attachment instead.").into(), cx);
            } else {
                let preferred = mail.account_of(id);
                redirect_window(
                    mail,
                    accounts,
                    preferred,
                    raw,
                    subject.unwrap_or_else(|| tr("(No subject)").into()),
                    cx,
                );
            }
        }
        _ => {}
    }
}

fn options(width: f32, height: f32, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(405.), px(260.))),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some(snail_core::paths::APP_ID.into()),
        ..TitleBar::window_options()
    }
}

fn open_source(raw: Vec<u8>, filename: String, cx: &mut App) {
    let source = Arc::new(String::from_utf8_lossy(&raw).into_owned());
    let lines = Arc::new(source.lines().map(str::to_string).collect());
    cx.open_window(options(810., 600., cx), move |window, cx| {
        window.set_window_title(tr("Raw message source"));
        let view = cx.new(|_| Source {
            filename,
            source,
            lines,
        });
        cx.new(|cx| Root::new(view, window, cx))
    })
    .ok();
}

struct Source {
    filename: String,
    source: Arc<String>,
    lines: Arc<Vec<String>>,
}
impl Render for Source {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let source = self.source.clone();
        let lines = self.lines.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.card))
            .child(TitleBar::new().child(style::text(
                tr!("Raw source · {file}", file = self.filename),
                TextRole::ButtonLabel,
                cx,
            )))
            .child(
                div()
                    .p_3()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(button("source-copy", "Copy source text", cx).on_press(
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string((*source).clone()))
                        },
                    ))
                    .child(style::text(
                        "Save as .eml keeps the original bytes.",
                        TextRole::ReadingMeta,
                        cx,
                    )),
            )
            .child(
                div().flex_1().min_h_0().child(
                    uniform_list("source-lines", lines.len(), move |range, _, cx| {
                        range
                            .map(|i| {
                                div()
                                    .h(px(20.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().w(px(48.)).child(style::text(
                                        (i + 1).to_string(),
                                        TextRole::SidebarCount,
                                        cx,
                                    )))
                                    .child(
                                        div().min_w_0().flex_1().overflow_hidden().child(
                                            style::text(
                                                lines[i].clone(),
                                                TextRole::ReadingMeta,
                                                cx,
                                            )
                                            .font_family("IBM Plex Mono")
                                            .truncate(),
                                        ),
                                    )
                            })
                            .collect::<Vec<_>>()
                    })
                    .size_full(),
                ),
            )
    }
}

fn redirect_window(
    mail: MailModel,
    accounts: Vec<crate::mail_model::AccountRow>,
    preferred: Option<i64>,
    original: Vec<u8>,
    subject: String,
    cx: &mut App,
) {
    let selected = accounts
        .iter()
        .position(|a| Some(a.id) == preferred)
        .unwrap_or(0);
    cx.open_window(options(570., 390., cx), move |window, cx| {
        window.set_window_title(tr("Redirect message"));
        let view = cx.new(|cx| Redirect {
            mail,
            accounts,
            selected,
            original,
            subject,
            error: None,
            to: cx.new(|cx| InputState::new(window, cx).placeholder(tr("name@example.com"))),
        });
        cx.new(|cx| Root::new(view, window, cx))
    })
    .ok();
}

struct Redirect {
    mail: MailModel,
    accounts: Vec<crate::mail_model::AccountRow>,
    selected: usize,
    original: Vec<u8>,
    subject: String,
    to: Entity<InputState>,
    error: Option<String>,
}
impl Redirect {
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let address = self.to.read(cx).value();
        let recipients = address
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        let account = &self.accounts[self.selected];
        let queued =
            compose::redirect(&self.original, &account.address, &recipients).and_then(|raw| {
                self.mail
                    .enqueue_send_for(&raw, account.id)
                    .context("Couldn’t queue the redirect.")
            });
        match queued {
            Ok(_) => {
                if let Some(hub) = crate::sync_model::SyncHub::global(cx) {
                    hub.update(cx, |hub, cx| hub.sync_account_now(account.id, cx));
                }
                window.remove_window();
            }
            Err(error) => {
                self.error = Some(words::error_text(&error));
                cx.notify();
            }
        }
    }
}

impl Render for Redirect {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div().size_full().flex().flex_col().bg(style::color(palette.colors.card))
            .child(TitleBar::new().child(style::text("Redirect message", TextRole::ButtonLabel, cx)))
            .child(div().p_5().flex().flex_col().gap_3()
                .child(style::text(self.subject.clone(), TextRole::ReadingSubject, cx))
                .child(style::text("Send the original message unchanged to new recipients. The original sender remains visible.", TextRole::ReadingMeta, cx))
                .child(div().flex().flex_wrap().gap_2().children(self.accounts.iter().enumerate().map(|(index, sender)| {
                    button(("redirect-sender", sender.id as u64), sender.address.clone(), cx)
                        .when(index == self.selected, |item| item.bg(style::color(palette.colors.accent_tint_deep)))
                        .on_press(cx.listener(move |this, _, _, cx| { this.selected = index; cx.notify(); }))
                })))
                .child(reach::field(&self.to).named("Send to"))
                .when_some(self.error.clone(), |this, error| this.child(style::text(error, TextRole::ReadingMeta, cx)))
                .child(button("send-redirect", "Send redirect", cx).on_press(cx.listener(|this, _, window, cx| this.send(window, cx)))))
    }
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl crate::style::Words,
    cx: &App,
) -> Stateful<Div> {
    let palette = style::palette(cx);
    div()
        .id(id)
        .self_start()
        .px_2()
        .py_1()
        .cursor_pointer()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

#[cfg(test)]
mod tests {
    use super::{is_calendar, save_attachments};

    #[test]
    fn saving_every_attachment_overwrites_nothing() {
        let raw = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=X\r\n\r\n\
            --X\r\nContent-Type: text/plain\r\n\r\nHello\r\n\
            --X\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=a.txt\r\n\r\none\r\n\
            --X\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=a.txt\r\n\r\ntwo\r\n\
            --X--\r\n";
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("a.txt"), "mine").unwrap();
        let names = ["a.txt".to_string(), "../a.txt".to_string()];
        assert_eq!(save_attachments(raw, &names, folder.path()).unwrap(), 2);
        let read = |name: &str| std::fs::read_to_string(folder.path().join(name)).unwrap();
        assert_eq!(read("a.txt"), "mine");
        assert_eq!(read("a (2).txt").trim(), "one");
        assert_eq!(read("a (3).txt").trim(), "two");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 3);
    }

    #[test]
    fn calendar_files_are_known_by_type_or_name() {
        let attachment = |kind: Option<&str>, name: Option<&str>| snail_core::mime::Attachment {
            filename: name.map(Into::into),
            content_type: kind.map(Into::into),
            content_id: None,
            size: 1,
        };
        assert!(is_calendar(&attachment(
            Some("text/calendar; method=REQUEST"),
            None
        )));
        assert!(is_calendar(&attachment(
            Some("application/octet-stream"),
            Some("Team.ICS")
        )));
        assert!(!is_calendar(&attachment(Some("text/plain"), Some("a.txt"))));
        assert!(!is_calendar(&attachment(None, None)));
    }
}
