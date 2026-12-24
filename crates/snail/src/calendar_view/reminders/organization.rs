//! Project/section management and drag-and-drop in the reminders pane.

use super::*;
use crate::reach;
use crate::style::px;
use snail_ui::words;
use snail_ui::words::tr;

#[derive(Clone, Copy)]
pub(super) enum DragItem {
    Project(i64),
    Section(i64),
    Reminder(i64),
}

#[derive(Clone)]
pub(super) struct OrgDrag(pub(super) DragItem, pub(super) String);

pub(super) struct OrgDragPreview(pub(super) OrgDrag);

impl Render for OrgDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div()
            .px_3()
            .py_2()
            .rounded(px(palette.radii.button))
            .bg(style::color(palette.colors.card))
            .border_1()
            .border_color(style::color(palette.colors.accent))
            .shadow_lg()
            .child(style::text(self.0.1.clone(), TextRole::ButtonLabel, cx))
    }
}

pub(super) struct ProjectEditor {
    pub(super) id: i64,
    name: Entity<InputState>,
    parent: Option<i64>,
    color: u8,
    pending: bool,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl CalendarWorkspace {
    pub(super) fn organization_change(
        &mut self,
        label: &'static str,
        removed_section: Option<i64>,
        change: impl FnOnce(&Store) -> Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let store = self.store();
        let task = cx.background_executor().spawn_guarded(async move {
            let before = store.organization_snapshot(removed_section)?;
            change(&store)?;
            Ok::<_, anyhow::Error>(before)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(before) => this.offer_restore(
                        tr(label).into(),
                        move |store| store.restore_organization(&before),
                        cx,
                    ),
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn order_focused(&mut self, direction: i32, cx: &mut Context<Self>) {
        if self.reminders.selected.is_some() {
            self.reorder_selected(direction, cx);
        } else if let Some(section) = self.reminders.selected_section {
            self.organization_change(
                "Moved section",
                None,
                move |store| store.move_section(section, None, direction),
                cx,
            );
        } else if let Some(ReminderList::Project(id)) = self.reminders.list {
            self.project_action(
                id,
                if direction < 0 {
                    ProjectAction::Up
                } else {
                    ProjectAction::Down
                },
                cx,
            );
        }
    }

    pub(super) fn drop_reminder(
        &mut self,
        id: i64,
        destination: Option<(Option<i64>, Option<i64>)>,
        before: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        if before == Some(id) {
            return;
        }
        let store = self.store();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { store.place_reminder(id, destination, before) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(before) => this.offer_undo(tr("Moved reminder").into(), before, cx),
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn begin_project_editor(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self
            .reminders
            .pane
            .as_ref()
            .and_then(|pane| pane.projects.iter().find(|p| p.id == id))
            .cloned()
        else {
            return;
        };
        let name = cx.new(|cx| InputState::new(window, cx).default_value(project.name.clone()));
        let sub = cx.subscribe_in(
            &name,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_project_editor(window, cx);
                }
            },
        );
        name.update(cx, |state, cx| state.focus(window, cx));
        self.reminders.project_editor = Some(ProjectEditor {
            id,
            name,
            parent: project.parent_id,
            color: project_swatch(&project),
            pending: false,
            error: None,
            _subscriptions: vec![sub],
        });
        cx.notify();
    }

    pub(super) fn save_project_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.reminders.project_editor else {
            return;
        };
        if editor.pending {
            return;
        }
        let name = editor.name.read(cx).value().trim().to_string();
        let (id, parent, color) = (editor.id, editor.parent, editor.color.to_string());
        editor.pending = true;
        editor.error = None;
        let store = self.store();
        let task = cx.background_executor().spawn_guarded(async move {
            let before = store.organization_snapshot(None)?;
            store.update_project(id, &name, Some(&color), parent)?;
            Ok::<_, anyhow::Error>(before)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(before) => {
                    this.reminders.project_editor = None;
                    this.offer_restore(
                        tr("Updated project").into(),
                        move |store| store.restore_organization(&before),
                        cx,
                    );
                    window.focus(&this.reminders.focus, cx);
                    this.request_load(cx);
                }
                Err(error) => {
                    if let Some(editor) = &mut this.reminders.project_editor {
                        editor.pending = false;
                        editor.error = Some(words::error_text(&error));
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn project_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.reminders.project_editor.as_ref()?;
        let palette = style::palette(cx);
        let options = self.reminders.pane.as_ref().into_iter().flat_map(|pane| {
            let has_children = pane.projects.iter().any(|p| p.parent_id == Some(editor.id));
            pane.projects.iter().filter(move |project| {
                !has_children
                    && !project.archived
                    && project.parent_id.is_none()
                    && project.id != editor.id
            })
        });
        let parents = std::iter::once((None, tr("Top level").to_string()))
            .chain(options.map(|p| (Some(p.id), p.name.clone())));
        let color_names = ["Blue", "Green", "Red", "Purple", "Orange"];
        Some(
            reach::dialog("project-dialog", "Project")
                .bg(hsla(0., 0., 0., 0.34))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(85.))
                .child(
                    div()
                        .id("reminder-project-editor")
                        .key_context("Editor")
                        .w(px(520.))
                        .max_w(relative(0.94))
                        .p_5()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .rounded(px(palette.radii.modal))
                        .bg(style::color(palette.colors.card))
                        .shadow_lg()
                        .child(style::text("Edit project", TextRole::ListHeaderTitle, cx))
                        .child(reach::field(&editor.name).named("Name"))
                        .child(style::text("Colour", TextRole::EventTime, cx))
                        .child(div().flex().flex_wrap().gap_2().children(
                            color_names.into_iter().enumerate().map(|(index, name)| {
                                let choice = index as u8;
                                div()
                                    .id(("project-edit-color", index))
                                    .px_2()
                                    .py_1()
                                    .rounded(px(palette.radii.label))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .cursor_pointer()
                                    .bg(style::color(if editor.color == choice {
                                        palette.colors.accent_tint
                                    } else {
                                        palette.colors.sunken
                                    }))
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        if let Some(editor) = &mut this.reminders.project_editor {
                                            editor.color = choice;
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        div()
                                            .size(px(9.))
                                            .rounded_full()
                                            .bg(calendar_color(choice, palette)),
                                    )
                                    .child(style::text(name, TextRole::SidebarItem, cx))
                            }),
                        ))
                        .child(style::text("Parent project", TextRole::EventTime, cx))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .children(parents.enumerate().map(|(index, (choice, label))| {
                                    div()
                                        .id(("project-edit-parent", index))
                                        .px_2()
                                        .py_1()
                                        .rounded(px(palette.radii.label))
                                        .cursor_pointer()
                                        .bg(style::color(if editor.parent == choice {
                                            palette.colors.accent_tint
                                        } else {
                                            palette.colors.sunken
                                        }))
                                        .on_press(cx.listener(move |this, _, _, cx| {
                                            if let Some(editor) = &mut this.reminders.project_editor
                                            {
                                                editor.parent = choice;
                                                cx.notify();
                                            }
                                        }))
                                        .child(style::text(label, TextRole::SidebarItem, cx))
                                })),
                        )
                        .when_some(editor.error.clone(), |this, error| {
                            this.child(style::text(error, TextRole::EventNotes, cx))
                        })
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(self.header_button(
                                    "project-editor-cancel",
                                    "Cancel",
                                    cx.listener(|this, _, window, cx| {
                                        this.cancel_reminder_editor(cx);
                                        window.focus(&this.reminders.focus, cx);
                                    }),
                                    cx,
                                ))
                                .child(self.header_button(
                                    "project-editor-save",
                                    "Save",
                                    cx.listener(|this, _, window, cx| {
                                        this.save_project_editor(window, cx)
                                    }),
                                    cx,
                                )),
                        ),
                )
                .into_any_element(),
        )
    }
}
