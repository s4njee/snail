//! Read a local .eml in a separate window. No account, cache entry, or import is involved.

use crate::crash::SpawnGuarded as _;
use crate::reach::Press as _;
use crate::style::px;
use anyhow::{Context as _, Result, ensure};
use gpui_kit::component::{Root, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::mime::{self, Body, ParsedMessage};
use snail_ui::text::TextRole;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::{io::Read, path::PathBuf, sync::Arc};

use crate::{
    html_view::{self, HtmlView, Images},
    style,
};

const MAX_MESSAGE_BYTES: u64 = 64 * 1024 * 1024;

pub fn open(path: PathBuf, mail: crate::mail_model::MailModel, cx: &mut App) {
    let job = cx.background_executor().spawn_guarded(async move {
        let mut message = load(path)?;
        message.show_smime(&mail);
        Ok::<_, anyhow::Error>(message)
    });
    cx.spawn(async move |cx| {
        let result = job.await;
        cx.update(|cx| match result {
            Ok(message) => open_window(Some(message), None, cx),
            Err(error) => show_error(words::error_text(&error), cx),
        })
    })
    .detach();
}

pub fn open_stored(mail: crate::mail_model::MailModel, id: i64, cx: &mut App) {
    open_stored_by(mail, move |_| Ok(id), cx);
}

pub fn open_indexed(mail: crate::mail_model::MailModel, token: String, cx: &mut App) {
    open_stored_by(
        mail,
        move |mail| {
            mail.indexed_message(&token)?
                .context("This system search result is no longer available in Snail.")
        },
        cx,
    );
}

fn open_stored_by(
    mail: crate::mail_model::MailModel,
    choose: impl FnOnce(&crate::mail_model::MailModel) -> Result<i64> + Send + 'static,
    cx: &mut App,
) {
    let load = mail.clone();
    let job = cx.background_executor().spawn_guarded(async move {
        let id = choose(&load)?;
        let raw = load
            .raw(id)
            .context("The original message is not available on this computer.")?;
        let mut message = parse(raw, None)?;
        message.sender_warning = load.sender_warning(id, &message.raw);
        message.show_smime(&load);
        let subject = message
            .parsed
            .subject
            .clone()
            .unwrap_or_else(|| tr("(No subject)").into());
        message.stored = Some((mail, id));
        message.title = subject;
        Ok::<_, anyhow::Error>(message)
    });
    cx.spawn(async move |cx| {
        let result = job.await;
        cx.update(|cx| match result {
            Ok(message) => open_window(Some(message), None, cx),
            Err(error) => show_error(words::error_text(&error), cx),
        })
    })
    .detach();
}

pub fn open_remote(
    task: Task<anyhow::Result<snail_services::remote_search::Opened>>,
    mail: crate::mail_model::MailModel,
    cx: &mut App,
) {
    let job = cx.background_executor().spawn_guarded(async move {
        let remote = task.await?;
        let mut message = parse(remote.bytes, None)?;
        if remote.received_gmail {
            message.sender_warning = snail_core::privacy::gmail_sender_warning(&message.raw);
        }
        message.show_smime(&mail);
        message.title = message
            .parsed
            .subject
            .clone()
            .unwrap_or_else(|| tr("(No subject)").into());
        message.server = Some(remote.provider);
        Ok::<_, anyhow::Error>(message)
    });
    cx.spawn(async move |cx| {
        let result = job.await;
        cx.update(|cx| match result {
            Ok(message) => open_window(Some(message), None, cx),
            Err(error) => show_error(words::error_text(&error), cx),
        })
    })
    .detach();
}

pub fn show_error(error: String, cx: &mut App) {
    open_window(None, Some(error), cx);
}

fn open_window(message: Option<Message>, error: Option<String>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(760.), px(640.)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(410.), px(330.))),
            window_decorations: Some(WindowDecorations::Client),
            app_id: Some(snail_core::paths::APP_ID.into()),
            ..TitleBar::window_options()
        },
        move |window, cx| {
            if let Some(message) = &message {
                window.set_window_title(&message.title);
            }
            let view = cx.new(|cx| Reader {
                message,
                error,
                laid_out: None,
                scroll: ScrollHandle::new(),
                link_status: cx.new(|_| html_view::LinkStatus::default()),
                archive_op: None,
                selected: String::new(),
            });
            cx.new(|cx| Root::new(view, window, cx))
        },
    )
    .ok();
}

struct Message {
    raw: Arc<Vec<u8>>,
    title: String,
    stored: Option<(crate::mail_model::MailModel, i64)>,
    server: Option<snail_services::remote_search::Provider>,
    parsed: ParsedMessage,
    html: Option<snail_core::html::SanitizedDocument>,
    images: Images,
    sender_warning: Option<snail_core::privacy::SenderWarning>,
    smime: snail_services::smime::Status,
    linked_plain: bool,
}

impl Message {
    fn show_smime(&mut self, mail: &crate::mail_model::MailModel) {
        self.smime = mail.display_smime(&self.raw, &mut self.parsed);
        if self.smime != snail_services::smime::Status::None {
            self.html = self
                .parsed
                .plain
                .as_deref()
                .and_then(|text| snail_core::html::linked_plain_document(text, None));
            self.linked_plain = true;
            self.images = Images::default();
        }
    }
}

fn load(path: PathBuf) -> Result<Message> {
    let stat = std::fs::metadata(&path).context("Couldn’t open that message file")?;
    ensure!(stat.is_file(), "Only a local message file can be opened");
    ensure!(
        stat.len() <= MAX_MESSAGE_BYTES,
        "That message is larger than 64 MB"
    );
    let file = std::fs::File::open(&path).context("Couldn’t read that message file")?;
    let mut raw = Vec::new();
    file.take(MAX_MESSAGE_BYTES + 1).read_to_end(&mut raw)?;
    ensure!(
        raw.len() as u64 <= MAX_MESSAGE_BYTES,
        "That message is larger than 64 MB"
    );
    parse(
        raw,
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned()),
    )
}

fn parse(raw: Vec<u8>, title: Option<String>) -> Result<Message> {
    let parsed = mime::parse_raw(&raw).context("That file isn’t a readable email message")?;
    let linked_plain = matches!(parsed.body, Body::Text(_));
    let html = match &parsed.body {
        Body::Html(body) => Some(html_view::prepare_document(body)),
        Body::Text(text) => snail_core::html::linked_plain_document(text, None),
        _ => None,
    };
    let images = if html.is_some() {
        Images::from_message(&raw)
    } else {
        Images::default()
    };
    Ok(Message {
        raw: Arc::new(raw),
        title: title.unwrap_or_else(|| tr("Message").into()),
        stored: None,
        server: None,
        parsed,
        html,
        images,
        sender_warning: None,
        smime: snail_services::smime::Status::None,
        linked_plain,
    })
}

struct Reader {
    message: Option<Message>,
    error: Option<String>,
    laid_out: Option<HtmlView>,
    scroll: ScrollHandle,
    link_status: Entity<html_view::LinkStatus>,
    archive_op: Option<i64>,
    selected: String,
}

impl Reader {
    fn archive(&mut self, cx: &mut Context<Self>) {
        let Some((mail, id)) = self.message.as_ref().and_then(|m| m.stored.clone()) else {
            return;
        };
        if let Some(op) = self.archive_op.take() {
            mail.undo_triage(op);
            self.error = Some(tr("Archive undone").into());
        } else if let Some(op) = mail.triage(id, &snail_core::triage::TriageAction::Archive) {
            self.archive_op = Some(op);
            self.error = Some(tr("Message archived").into());
        } else {
            self.error = Some(tr("Couldn’t archive the message").into());
        }
        if let Some(hub) = crate::sync_model::SyncHub::global(cx) {
            hub.update(cx, |hub, cx| hub.local_mail_changed(cx));
        }
        cx.notify();
    }

    fn reply_or_forward(&self, forward: bool, cx: &mut App) {
        let Some(message) = &self.message else { return };
        let Some((mail, id)) = &message.stored else {
            return;
        };
        let account = mail.account_of(*id);
        let draft = if forward {
            let mut draft = snail_core::compose::forward(&message.parsed);
            draft.from_addr = mail.from_for_message(account, &message.parsed);
            draft
        } else {
            mail.reply_draft(account, &message.parsed, false, Some(&self.selected))
        };
        crate::compose::open(mail.clone(), draft, cx);
    }

    fn save_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(message) = &self.message else {
            return;
        };
        let filename = message
            .parsed
            .attachments
            .get(index)
            .and_then(|item| item.filename.as_deref())
            .unwrap_or(tr("Attachment"));
        let Some(destination) = rfd::FileDialog::new()
            .set_file_name(crate::shell::safe_attachment_name(filename))
            .save_file()
        else {
            return;
        };
        let raw = message.raw.clone();
        let work = cx.background_executor().spawn_guarded(async move {
            let data = mime::attachment_bytes(&raw, index).context("Missing attachment data")?;
            std::fs::write(destination, data)?;
            Ok::<_, anyhow::Error>(())
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                this.update(cx, |this, cx| {
                    this.error = Some(tr!(
                        "Couldn’t save the attachment: {error}",
                        error = words::error_text(&error)
                    ));
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }
}

impl Render for Reader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let body = if let Some(message) = &self.message {
            let width =
                style::message_units(px((crate::shell::content_width(window) - 48.).max(240.)));
            if let Some(doc) = &message.html
                && self
                    .laid_out
                    .as_ref()
                    .is_none_or(|view| (view.width() - width).abs() > 1. || view.theme_changed(cx))
            {
                self.laid_out =
                    html_view::layout_document(doc, width, window, &message.images, None, true, cx)
                        .ok();
            }
            let content = if let Some(view) = &self.laid_out {
                html_view::paint_mail(
                    view,
                    &message.images,
                    style::message_units(-self.scroll.offset().y).max(0.),
                    style::message_units(window.viewport_size().height),
                    &self.link_status,
                    message.linked_plain.then_some(palette),
                )
            } else {
                let text = match &message.parsed.body {
                    Body::Text(text) => text.clone(),
                    _ => message
                        .parsed
                        .plain
                        .clone()
                        .or_else(|| message.html.as_ref().map(|doc| doc.plain_text.clone()))
                        .unwrap_or_default(),
                };
                crate::reach::article(crate::reach::paragraphs(&text))
                    .child(
                        gpui_kit::component::text::TextView::html(
                            "local-message-body",
                            snail_core::html::literal_plain_html(&text),
                        )
                        .selectable(true)
                        .scrollable(false)
                        .text_size(style::message_px(15.0)),
                    )
                    .into_any_element()
            };
            let from = match (&message.parsed.from_name, &message.parsed.from_addr) {
                (Some(name), Some(address)) => format!("{name} <{address}>"),
                (None, Some(address)) => address.clone(),
                _ => tr("(Unknown sender)").into(),
            };
            let date = message
                .parsed
                .date
                .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                .map(|ts| words::date(&ts.with_timezone(&chrono::Local), "%a, %d %b %Y · %H:%M"));
            let to = message
                .parsed
                .to
                .iter()
                .map(|p| p.address.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            div()
                .id("local-message-scroll")
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.selected = gpui_kit::base::TextSelection::selected_text(window, cx);
                    }),
                )
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(
                    div()
                        .p_5()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(style::text(
                            message
                                .parsed
                                .subject
                                .as_deref()
                                .unwrap_or(tr("(No subject)"))
                                .to_string(),
                            TextRole::ReadingSubject,
                            cx,
                        ))
                        .child(style::text(
                            tr!("From  {sender}", sender = from),
                            TextRole::ReadingMeta,
                            cx,
                        ))
                        .when(!to.is_empty(), |view| {
                            view.child(style::text(tr!("To  {people}", people = to), TextRole::ReadingMeta, cx))
                        })
                        .when_some(date, |view, date| {
                            view.child(style::text(date, TextRole::ReadingMeta, cx))
                        })
                        .when(message.stored.is_none(), |view| {
                            view.child(style::text(
                                message.server.map(|provider| tr!("Opened from {account} · not saved · remote images are blocked", account = provider.label()))
                                    .unwrap_or_else(|| tr("Local message file · remote images are blocked").into()),
                                TextRole::ReadingMeta,
                                cx,
                            ))
                        })
                        .when(message.stored.is_some(), |view| {
                            let action = |id, label| {
                                div()
                                    .id(id)
                                    .px_2()
                                    .py_1()
                                    .cursor_pointer()
                                    .rounded(px(palette.radii.button))
                                    .border_1()
                                    .border_color(style::color(palette.colors.border_soft))
                                    .child(style::text(label, TextRole::ButtonLabel, cx))
                            };
                            view.child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(action("reader-reply", "Reply").on_press(cx.listener(|this, _, _, cx| {
                                            this.reply_or_forward(false, cx)
                                        })))
                                    .child(action("reader-forward", "Forward").on_press(
                                        cx.listener(|this, _, _, cx| {
                                            this.reply_or_forward(true, cx)
                                        }),
                                    ))
                                    .child(
                                        action(
                                            "reader-archive",
                                            if self.archive_op.is_some() {
                                                "Undo Archive"
                                            } else {
                                                "Archive"
                                            },
                                        )
                                        .on_press(cx.listener(|this, _, _, cx| this.archive(cx))),
                                    ),
                            )
                        })
                        .when_some(self.error.clone(), |view, error| {
                            view.child(style::text(error, TextRole::ReadingMeta, cx))
                        })
                        .child(html_view::privacy_notes(
                            message.html.as_ref(),
                            message.sender_warning.as_ref(),
                            cx,
                        ))
                        .when_some(message.smime.label(), |view, label| {
                            view.child(style::text(label, TextRole::ReadingMeta, cx))
                        })
                        .child(content)
                        .children(message.parsed.attachments.iter().enumerate().map(
                            |(index, attachment)| {
                                div()
                                    .id(("eml-attachment", index))
                                    .px_2()
                                    .py_1()
                                    .cursor_pointer()
                                    .hover(|row| row.bg(style::color(palette.colors.sunken)))
                                    .child(style::text(
                                        tr!("Save {file}", file = attachment.filename.as_deref().unwrap_or("attachment")),
                                        TextRole::ButtonLabel,
                                        cx,
                                    ))
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.save_attachment(index, cx)
                                    }))
                            },
                        )),
                )
                .into_any_element()
        } else {
            div()
                .p_6()
                .child(style::text(
                    self.error
                        .as_deref()
                        .unwrap_or(tr("Couldn’t open the message"))
                        .to_string(),
                    TextRole::ReadingMeta,
                    cx,
                ))
                .into_any_element()
        };
        let name = self
            .message
            .as_ref()
            .map(|message| message.title.clone())
            .unwrap_or_else(|| tr("Open in Snail").into());
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(style::color(palette.colors.card))
            .child(TitleBar::new().child(style::text(name, TextRole::ButtonLabel, cx)))
            .child(body)
            .child(self.link_status.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::load;
    #[test]
    fn eml_parser_reads_file_without_a_store_and_sanitizes_remote_content() {
        let path = std::env::temp_dir().join(format!(
            "snail-local-message-{:032x}.eml",
            rand::random::<u128>()
        ));
        std::fs::write(&path,b"From: From <from@example.test>\r\nTo: to@example.test\r\nSubject: Local fixture\r\nContent-Type: text/html\r\n\r\n<p>Local body</p><script>evil()</script>").unwrap();
        let message = load(path.clone()).unwrap();
        assert_eq!(message.parsed.subject.as_deref(), Some("Local fixture"));
        assert!(message.html.unwrap().plain_text.contains("Local body"));
        std::fs::remove_file(path).unwrap();
    }
}
