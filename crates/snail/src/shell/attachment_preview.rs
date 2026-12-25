//! An image or PDF attachment shown under the message (backlogv2 S5.4).

use super::*;
use crate::preview::{self, Kind, Picture};
use crate::style::px;
use snail_ui::{tr, words};

pub(super) struct AttachmentPreview {
    index: usize,
    kind: Kind,
    name: String,
    page: usize,
    pages: usize,
    picture: Option<(Arc<RenderImage>, f32, f32)>,
    error: Option<String>,
    /// Numbers each drawing, so a slow page cannot replace the one asked for after it.
    request: u64,
}

impl Shell {
    pub(super) fn preview_kind(attachment: &snail_core::mime::Attachment) -> Option<Kind> {
        preview::kind(
            attachment.content_type.as_deref(),
            attachment.filename.as_deref().unwrap_or_default(),
        )
    }

    pub(super) fn close_preview(&mut self, cx: &mut Context<Self>) {
        if let Some((image, ..)) = self.preview.take().and_then(|preview| preview.picture) {
            cx.drop_image(image, None);
        }
        cx.notify();
    }

    /// Show the attachment, or put it away when it is the one showing.
    pub(super) fn toggle_preview(
        &mut self,
        index: usize,
        kind: Kind,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let open = self
            .preview
            .as_ref()
            .is_some_and(|preview| preview.index == index);
        self.close_preview(cx);
        if !open {
            self.preview = Some(AttachmentPreview {
                index,
                kind,
                name,
                page: 0,
                pages: 1,
                picture: None,
                error: None,
                request: 0,
            });
            self.draw_preview(0, cx);
        }
    }

    fn draw_preview(&mut self, page: usize, cx: &mut Context<Self>) {
        let Some(raw) = self.reading.as_ref().map(|reading| reading.raw.clone()) else {
            return;
        };
        self.preview_requests += 1;
        let request = self.preview_requests;
        let Some(preview) = &mut self.preview else {
            return;
        };
        preview.page = page;
        preview.request = request;
        preview.error = None;
        let (index, kind) = (preview.index, preview.kind);
        let task = cx.background_executor().spawn_guarded(async move {
            let bytes = snail_core::mime::attachment_bytes(raw.as_slice(), index)
                .ok_or_else(|| anyhow::anyhow!("The attachment is unavailable."))?;
            preview::render(kind, &bytes, page)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(preview) = this
                    .preview
                    .as_mut()
                    .filter(|preview| preview.request == request)
                else {
                    return;
                };
                let old = match result {
                    Ok(Picture {
                        width,
                        height,
                        pixels,
                        pages,
                    }) => {
                        let (width, height) = (width as f32, height as f32);
                        preview.pages = pages;
                        preview.picture.replace((
                            crate::html_view::render_image(width, height, pixels),
                            width,
                            height,
                        ))
                    }
                    Err(error) => {
                        preview.error = Some(words::error_text(&error));
                        preview.picture.take()
                    }
                };
                if let Some((image, ..)) = old {
                    cx.drop_image(image, None);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn attachment_preview(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let preview = self.preview.as_ref()?;
        let palette = style::palette(cx);
        let (index, name, page, pages) = (
            preview.index,
            preview.name.clone(),
            preview.page,
            preview.pages,
        );
        let button = crate::message_actions::button;
        let turn = |id: &'static str, label: &'static str, to: usize, cx: &mut Context<Self>| {
            button(id, label, cx).on_press(cx.listener(move |this, _, _, cx| {
                this.draw_preview(to, cx);
            }))
        };
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w(px(120.0))
                    .child(style::text(name.clone(), TextRole::ButtonLabel, cx).truncate()),
            )
            .when(pages > 1, |this| {
                this.child(style::text(
                    tr!("Page {page} of {pages}", page = page + 1, pages = pages),
                    TextRole::ReadingMeta,
                    cx,
                ))
                .when(page > 0, |this| {
                    this.child(turn("preview-back", "Previous page", page - 1, cx))
                })
                .when(page + 1 < pages, |this| {
                    this.child(turn("preview-next", "Next page", page + 1, cx))
                })
            })
            .child(button("preview-open", "Open", cx).on_press(
                cx.listener(move |this, _, _, cx| this.open_attachment(index, name.clone(), cx)),
            ))
            .child(
                button("preview-close", "Close", cx)
                    .on_press(cx.listener(|this, _, _, cx| this.close_preview(cx))),
            );
        let body = if let Some(error) = &preview.error {
            style::text(error.clone(), TextRole::ReadingMeta, cx).into_any_element()
        } else if let Some((image, width, height)) = &preview.picture {
            // A page is drawn at twice its size, for sharp text; a small image is not enlarged.
            let shown = match preview.kind {
                Kind::Pdf => width / 2.0,
                Kind::Image => *width,
            };
            div()
                .w_full()
                .max_w(px(shown.min(900.0)))
                .aspect_ratio(width / height)
                .relative()
                // Out of the flow, or its own pixel size would set the height.
                .child(
                    img(ImageSource::Render(image.clone()))
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        } else {
            style::text("Drawing the preview…", TextRole::ReadingMeta, cx).into_any_element()
        };
        Some(
            div()
                .p_3()
                .flex()
                .flex_col()
                .gap_3()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.chrome))
                .child(header)
                .child(body)
                .into_any_element(),
        )
    }
}
