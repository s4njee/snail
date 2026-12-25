//! Reminders in the Calendar workspace (backlog-calendar C3): the Inbox, Today, projects and
//! labels in the sidebar; a list in the main pane with sub-reminders, sections, priorities,
//! labels and links; an editor; and a six-second undo for every change (C3.11).
//!
//! Keys in the list: `↑`/`↓` (or `k`/`j`) move, `Enter` edits, `Space` completes, `Delete`
//! deletes, `Tab`/`Shift+Tab` indent and outdent, `Ctrl/Cmd+Shift+↑/↓` reorder, `Ctrl/Cmd+Z`
//! undoes, `Esc` leaves the list.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::{Press as _, spoken};
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::quickadd::{self, Mode};
use snail_core::reminders::{Due, PRIORITY_NONE};
use snail_core::store::{
    Completion, Project, Reminder, ReminderList, ReminderSnapshot, Section, Store,
};
use snail_ui::text::TextRole;

use super::read_out;
use super::{CalendarRequest, CalendarWorkspace, calendar_color};

mod organization;
mod schedule;
use organization::{DragItem, OrgDrag, OrgDragPreview, ProjectEditor};
use schedule::ScheduleState;

use crate::quick_add::{QuickAddContext, date_label, due_label, duration_label};
use crate::style;

const UNDO_FOR: Duration = Duration::from_secs(6);
const ROW_HEIGHT: f32 = 46.0;

pub(super) struct RemindersState {
    /// The list in the main pane; `None` shows the calendar.
    pub(super) list: Option<ReminderList>,
    pane: Option<Arc<Pane>>,
    /// Scrolling and row heights of the open list: one item for each of `Pane::rows`, then one
    /// for what follows them (`list_tail`).
    rows: ListState,
    /// The list that `rows` was last filled for.
    rows_list: Option<ReminderList>,
    generation: u64,
    selected: Option<i64>,
    selected_section: Option<i64>,
    project_editor: Option<ProjectEditor>,
    show_archived: bool,
    filter_open: bool,
    filter_priority: Option<u8>,
    filter_label: Option<String>,
    schedule: ScheduleState,

    editor: Option<ReminderEditor>,
    undo: Option<Undo>,
    /// Completing a parent with open sub-reminders asks first (C3.5).
    confirm: Option<(i64, String, usize)>,
    new_project: Option<Entity<InputState>>,
    new_section: Option<Entity<InputState>>,
    subscriptions: Vec<Subscription>,
    pub(super) focus: FocusHandle,
}

impl RemindersState {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            list: None,
            pane: None,
            rows: ListState::new(0, ListAlignment::Top, px(ROW_HEIGHT * 4.0)),
            rows_list: None,
            generation: 0,
            selected: None,
            selected_section: None,
            project_editor: None,
            show_archived: false,
            filter_open: false,
            filter_priority: None,
            filter_label: None,
            schedule: ScheduleState::default(),

            editor: None,
            undo: None,
            confirm: None,
            new_project: None,
            new_section: None,
            subscriptions: Vec::new(),
            focus: cx.focus_handle(),
        }
    }

    /// Point `rows` at a freshly loaded list. The same list keeps its scroll position, so
    /// completing a reminder halfway down does not jump to the top.
    fn fill_rows(&mut self, count: usize, list: Option<ReminderList>) {
        let top = (self.rows_list == list).then(|| self.rows.logical_scroll_top());
        self.rows
            .reset_with_uniform_height(count + 1, px(ROW_HEIGHT));
        if let Some(top) = top {
            self.rows.scroll_to(top);
        }
        self.rows_list = list;
    }
}

/// What the sidebar and the open list show.
struct Pane {
    items: Vec<Reminder>,
    rows: Vec<Row>,
    projects: Vec<Project>,
    sections: Vec<Section>,
    labels: Vec<(String, i64)>,
    saved_filters: Vec<snail_core::store::SavedReminderFilter>,
    history: Vec<snail_core::store::ReminderCompletion>,
    events: Vec<super::CalendarOccurrence>,
    inbox: i64,
    today: i64,
    progress: HashMap<i64, (u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Header {
        label: String,
        section: Option<i64>,
    },
    /// An index into `Pane::items`.
    Item {
        index: usize,
        depth: u8,
    },
}

struct Undo {
    label: String,
    restore: Box<dyn FnOnce(&Store) -> Result<()> + Send>,
    at: Instant,
}

struct ReminderEditor {
    original: Reminder,
    title: Entity<InputState>,
    due: Entity<InputState>,
    start: Entity<InputState>,
    zone: Entity<InputState>,
    repeat: Entity<InputState>,
    deadline: Entity<InputState>,
    duration: Entity<InputState>,
    labels: Entity<InputState>,
    alerts: Entity<InputState>,
    mute_default_alert: bool,
    notes: Entity<TextareaState>,
    priority: u8,
    project_id: Option<i64>,
    section_id: Option<i64>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

fn load_pane(
    store: &Store,
    list: Option<&ReminderList>,
    today: NaiveDate,
    since: i64,
    priority: Option<u8>,
    label: Option<&str>,
    model: &super::CalendarModel,
    timezone: &str,
    show_declined: bool,
    history_query: &str,
) -> Result<Pane> {
    let (inbox, _) = store.reminder_counts(today)?;
    let today_count = store
        .reminders_in_view(&ReminderList::Today(today), false, today, timezone)?
        .len() as i64;
    let projects = store.projects(true)?;
    let labels = store.reminder_labels()?;
    let progress = store.reminder_progress()?;
    let saved_filters = store.saved_reminder_filters()?;
    let history = match list {
        Some(ReminderList::Completed) => store.reminder_history(history_query)?,
        Some(ReminderList::Today(_)) => store.reminder_history_since("", since)?,
        _ => Vec::new(),
    };
    let events = if let Some((start, end)) = match list {
        Some(ReminderList::Today(day)) => day.succ_opt().map(|end| (*day, end)),
        Some(ReminderList::Upcoming(start, end)) => Some((*start, *end)),
        _ => None,
    } {
        let (start, end) = (
            snail_ui::calendar::CivilDate::from_naive(start),
            snail_ui::calendar::CivilDate::from_naive(end),
        );
        model
            .load(
                snail_ui::calendar::RangePlan {
                    visible_start: start,
                    visible_end: end,
                    load_start: start,
                    load_end: end,
                },
                timezone,
                show_declined,
            )?
            .occurrences
    } else {
        Vec::new()
    };
    let (items, sections) = match list {
        Some(list) => {
            let items: Vec<Reminder> = store
                .reminders_in_view(
                    list,
                    !matches!(list, ReminderList::Today(_) | ReminderList::Upcoming(..)),
                    today,
                    timezone,
                )?
                .into_iter()
                // Done ones stay in view, struck through, for the rest of the day they were done.
                .filter(|reminder| reminder.completed_at.is_none_or(|at| at >= since))
                .filter(|item| matches_filter(item, priority, label))
                .collect();
            let sections = match list {
                ReminderList::Project(id) => store.sections(*id)?,
                _ => Vec::new(),
            };
            (items, sections)
        }
        None => (Vec::new(), Vec::new()),
    };
    let rows = list
        .map(|list| build_rows_in_zone(list, &items, &sections, today, timezone))
        .unwrap_or_default();
    Ok(Pane {
        items,
        rows,
        projects,
        sections,
        labels,
        saved_filters,
        history,
        events,
        inbox,
        today: today_count,
        progress,
    })
}

fn matches_filter(item: &Reminder, priority: Option<u8>, label: Option<&str>) -> bool {
    priority.is_none_or(|priority| item.priority == priority)
        && label.is_none_or(|label| {
            item.labels
                .iter()
                .any(|other| other.eq_ignore_ascii_case(label))
        })
}

/// Lay a list out: Today in Overdue and Today groups by time then priority; a project by
/// section; sub-reminders under their parent unless it is collapsed; the day's done ones last.
#[cfg(test)]
fn build_rows(
    list: &ReminderList,
    items: &[Reminder],
    sections: &[Section],
    today: NaiveDate,
) -> Vec<Row> {
    build_rows_in_zone(list, items, sections, today, "Etc/UTC")
}

fn build_rows_in_zone(
    list: &ReminderList,
    items: &[Reminder],
    sections: &[Section],
    today: NaiveDate,
    timezone: &str,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let open: Vec<usize> = (0..items.len()).filter(|i| !items[*i].is_done()).collect();
    let done: Vec<usize> = (0..items.len()).filter(|i| items[*i].is_done()).collect();
    let present: std::collections::HashSet<_> = open.iter().map(|index| items[*index].id).collect();
    let top = |index: usize| {
        items[index]
            .parent_id
            .is_none_or(|parent| !present.contains(&parent))
    };
    let push_with_children = |rows: &mut Vec<Row>, group: &[usize], order: &[usize]| {
        for &index in group {
            if !top(index) {
                continue;
            }
            rows.push(Row::Item { index, depth: 0 });
            if !items[index].collapsed {
                rows.extend(
                    order
                        .iter()
                        .copied()
                        .filter(|child| items[*child].parent_id == Some(items[index].id))
                        .map(|index| Row::Item { index, depth: 1 }),
                );
            }
        }
    };
    match list {
        ReminderList::Completed => {}
        ReminderList::Today(_)
        | ReminderList::Between(..)
        | ReminderList::Label(_)
        | ReminderList::Upcoming(..)
        | ReminderList::SavedFilter(_)
        | ReminderList::Search(_) => {
            let mut sorted = open.clone();
            sorted.sort_by_key(|index| {
                let reminder = &items[*index];
                let due = reminder.due.as_ref().map(|due| due.in_zone(timezone));
                let due = due.as_ref();
                (
                    due.map(|due| due.date),
                    due.and_then(|due| due.minute).is_none(),
                    due.and_then(|due| due.minute),
                    reminder.priority,
                    reminder.sort_order,
                )
            });
            // Scheduled views show each reminder where it is due, even if its parent
            // is due on a different day or collapsed in the project.
            if matches!(list, ReminderList::Today(_)) {
                let (overdue, due_today): (Vec<_>, Vec<_>) =
                    sorted.iter().copied().partition(|index| {
                        items[*index]
                            .due
                            .as_ref()
                            .is_some_and(|d| d.in_zone(timezone).date < today)
                    });
                for (label, group) in [("Overdue", overdue), ("Today", due_today)] {
                    if !group.is_empty() {
                        rows.push(Row::Header {
                            label: tr(label).into(),
                            section: None,
                        });
                        rows.extend(group.into_iter().map(|index| Row::Item { index, depth: 0 }));
                    }
                }
            } else if matches!(list, ReminderList::Upcoming(..)) {
                rows.extend(
                    sorted
                        .into_iter()
                        .map(|index| Row::Item { index, depth: 0 }),
                );
            } else {
                push_with_children(&mut rows, &sorted, &sorted);
            }
        }
        ReminderList::Inbox | ReminderList::Project(_) | ReminderList::All => {
            let push_group = |rows: &mut Vec<Row>, section: Option<i64>| {
                let mut group = Vec::new();
                for index in open.iter().filter(|index| top(**index)) {
                    if items[*index].section_id != section
                        && !(section.is_none()
                            && items[*index]
                                .section_id
                                .is_some_and(|id| !sections.iter().any(|s| s.id == id)))
                    {
                        continue;
                    }
                    group.push(*index);
                }
                push_with_children(rows, &group, &open);
            };
            push_group(&mut rows, None);
            for section in sections {
                rows.push(Row::Header {
                    label: section.name.clone(),
                    section: Some(section.id),
                });
                push_group(&mut rows, Some(section.id));
            }
        }
    }
    if !done.is_empty() {
        rows.push(Row::Header {
            label: tr("Done today").into(),
            section: None,
        });
        rows.extend(done.into_iter().map(|index| Row::Item { index, depth: 0 }));
    }
    rows
}

fn list_title(list: &ReminderList, pane: Option<&Pane>) -> String {
    match list {
        ReminderList::Inbox => tr("Inbox").into(),
        ReminderList::Today(_) => tr("Today").into(),
        ReminderList::Upcoming(..) => tr("Upcoming").into(),
        ReminderList::Completed => tr("Completed").into(),
        ReminderList::Search(_) => tr("Find reminders").into(),
        ReminderList::SavedFilter(id) => pane
            .and_then(|pane| pane.saved_filters.iter().find(|filter| filter.id == *id))
            .map_or_else(|| tr("Filter").into(), |filter| filter.name.clone()),
        ReminderList::Project(id) => pane
            .and_then(|pane| pane.projects.iter().find(|project| project.id == *id))
            .map(|project| project.name.clone())
            .unwrap_or_else(|| tr("Project").into()),
        ReminderList::Label(label) => format!("@{label}"),
        ReminderList::Between(..) | ReminderList::All => tr("Reminders").into(),
    }
}

/// `http(s)` links in notes, which open in the browser (C3.8).
fn links(notes: &str) -> Vec<String> {
    notes
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '('))
        .filter(|word| word.starts_with("https://") || word.starts_with("http://"))
        .map(|word| {
            word.trim_end_matches(['.', ',', ')', ';', ':', '!', '?'])
                .to_string()
        })
        .filter(|link| link.len() > "https://".len())
        .collect()
}

fn priority_color(priority: u8, palette: &snail_ui::theme::Theme) -> Hsla {
    style::color(match priority {
        1 => palette.colors.danger,
        2 => palette.colors.home,
        3 => palette.colors.accent,
        _ => palette.colors.border_strong,
    })
}

fn project_swatch(project: &Project) -> u8 {
    project
        .color
        .as_deref()
        .and_then(|color| color.parse().ok())
        .unwrap_or((project.id % 5) as u8)
}

impl CalendarWorkspace {
    pub(super) fn reminder_project_swatch(&self, id: i64) -> Option<u8> {
        self.reminders
            .pane
            .as_ref()?
            .projects
            .iter()
            .find(|project| project.id == id)
            .map(project_swatch)
    }

    fn reminder_today(&self) -> NaiveDate {
        self.today.to_naive()
    }

    /// Local midnight today, as UTC seconds.
    fn reminder_since(&self) -> i64 {
        let zone: Tz = self.local_timezone.parse().unwrap_or(chrono_tz::UTC);
        self.reminder_today()
            .and_hms_opt(0, 0, 0)
            .and_then(|midnight| zone.from_local_datetime(&midnight).earliest())
            .map_or(0, |midnight| midnight.timestamp())
    }

    fn store(&self) -> Arc<Store> {
        self.model.store().clone()
    }

    /// Load the sidebar counts and the open list.
    pub(super) fn load_reminders(&mut self, cx: &mut Context<Self>) {
        self.reminders.generation += 1;
        let generation = self.reminders.generation;
        let store = self.store();
        let priority = self.reminders.filter_priority;
        let label = self.reminders.filter_label.clone();
        let list = self.reminders.list.clone();
        let loaded_list = list.clone();
        let today = self.reminder_today();
        let since = self.reminder_since();
        let model = self.model.clone();
        let timezone = self.local_timezone.clone();
        let show_declined = self.prefs.show_declined;
        let history_query = self.reminders.schedule.history_query.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            load_pane(
                &store,
                list.as_ref(),
                today,
                since,
                priority,
                label.as_deref(),
                &model,
                &timezone,
                show_declined,
                &history_query,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.reminders.generation != generation {
                    return;
                }
                match result {
                    Ok(pane) => {
                        let pane = Arc::new(pane);
                        if this
                            .reminders
                            .selected
                            .is_some_and(|id| !pane.items.iter().any(|item| item.id == id))
                        {
                            this.reminders.selected = None;
                        }
                        this.reminders.fill_rows(pane.rows.len(), loaded_list);
                        this.reminders.pane = Some(pane);
                    }
                    Err(error) => log::warn!("reminders load failed: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn reminders_open(&self) -> bool {
        self.reminders.list.is_some()
    }

    pub(super) fn show_reminders(
        &mut self,
        list: ReminderList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reminders.list.as_ref() != Some(&list) {
            self.reminders.selected = None;
            self.reminders.selected_section = None;
            self.reminders.filter_open = false;
            self.reminders.filter_priority = None;
            self.reminders.filter_label = None;
        }
        self.reminders.schedule.search = None;
        self.reminders.schedule.input_subscription = None;
        self.reminders.list = Some(list);
        window.focus(&self.reminders.focus, cx);
        self.load_reminders(cx);
        cx.notify();
    }

    pub(super) fn close_reminders(&mut self, cx: &mut Context<Self>) {
        if self.reminders.list.take().is_some() {
            self.reminders.selected = None;
            self.reminders.selected_section = None;
            self.reminders.filter_open = false;
            self.reminders.filter_priority = None;
            self.reminders.filter_label = None;
            self.reminders.schedule.search = None;
            self.reminders.schedule.input_subscription = None;
            cx.notify();
        }
    }

    pub(super) fn reminder_editor_open(&self) -> bool {
        self.reminders.editor.is_some()
            || self.reminders.confirm.is_some()
            || self.reminders.project_editor.is_some()
            || self.reminders.schedule.sheet_open()
    }

    pub(super) fn cancel_reminder_editor(&mut self, cx: &mut Context<Self>) {
        self.reminders.project_editor = None;
        self.reminders.schedule.close_sheet();
        self.reminders.editor = None;
        self.reminders.confirm = None;
        cx.notify();
    }

    fn request_quick_add(&mut self, cx: &mut Context<Self>) {
        cx.emit(CalendarRequest::QuickAdd(self.quick_add_context()));
    }

    /// Quick add opened from Calendar files into the list on show (C3.2).
    pub fn quick_add_context(&self) -> QuickAddContext {
        let today = self.reminder_today();
        match &self.reminders.list {
            Some(ReminderList::Project(id)) => QuickAddContext {
                project_id: Some(*id),
                ..Default::default()
            },
            Some(ReminderList::Today(_)) => QuickAddContext {
                due: Some(Due::on(today)),
                ..Default::default()
            },
            Some(ReminderList::Label(label)) => QuickAddContext {
                prefill: format!(" @{label}"),
                ..Default::default()
            },
            _ => QuickAddContext::default(),
        }
    }

    // ---- Changes, each with undo (C3.11). ----

    /// Snapshot `ids` (and their sub-reminders), run `work`, then offer undo with `label`.
    fn reminder_change(
        &mut self,
        label: String,
        ids: Vec<i64>,
        work: impl FnOnce(&Store) -> Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let store = self.store();
        let task = cx.background_executor().spawn_guarded(async move {
            let snapshot = store.reminder_snapshot(&ids)?;
            work(&store)?;
            Ok::<_, anyhow::Error>(snapshot)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(snapshot) => this.offer_undo(label, snapshot, cx),
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn offer_undo(
        &mut self,
        label: String,
        snapshot: ReminderSnapshot,
        cx: &mut Context<Self>,
    ) {
        self.offer_restore(label, move |store| store.restore_reminders(&snapshot), cx);
    }

    fn offer_restore(
        &mut self,
        label: String,
        restore: impl FnOnce(&Store) -> Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let at = Instant::now();
        self.reminders.undo = Some(Undo {
            label,
            restore: Box::new(restore),
            at,
        });
        let timer = cx.background_executor().timer(UNDO_FOR);
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this
                    .reminders
                    .undo
                    .as_ref()
                    .is_some_and(|undo| undo.at == at)
                {
                    this.reminders.undo = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn offer_linked_reminder_undo(&mut self, before: ReminderSnapshot, cx: &mut Context<Self>) {
        self.offer_undo(tr("Updated reminder").into(), before, cx);
    }

    pub fn try_undo_reminder(&mut self, cx: &mut Context<Self>) -> bool {
        if self.reminders.undo.is_none() {
            return false;
        }
        self.undo_reminders(cx);
        true
    }

    fn undo_reminders(&mut self, cx: &mut Context<Self>) {
        let Some(undo) = self.reminders.undo.take() else {
            return;
        };
        let store = self.store();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { (undo.restore)(&store) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.notice = Some(tr!(
                        "Could not undo: {error}",
                        error = words::error_text(&error)
                    ));
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn find_reminder(&self, id: i64) -> Option<&Reminder> {
        if let Some(item) = self.timeline.find_in_tray(id) {
            return Some(item);
        }
        if let Some(pane) = &self.reminders.pane
            && let Some(found) = pane.items.iter().find(|item| item.id == id)
        {
            return Some(found);
        }
        self.load
            .as_ref()
            .and_then(|load| load.reminders.iter().find(|item| item.id == id))
    }

    /// Complete or reopen. A parent with open sub-reminders asks first (C3.5).
    pub(super) fn toggle_reminder(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(reminder) = self.find_reminder(id).cloned() else {
            return;
        };
        if reminder.is_done() {
            self.reminder_change(
                tr!("Reopened “{title}”", title = reminder.title),
                vec![id],
                move |store| store.uncomplete_reminder(id),
                cx,
            );
            return;
        }
        let open_children = self
            .reminders
            .pane
            .as_ref()
            .and_then(|pane| pane.progress.get(&id))
            .map_or(0, |(done, total)| (total - done) as usize);
        if self.reminders.confirm.is_some() {
            return;
        }
        if open_children > 0 {
            self.reminders.confirm = Some((id, reminder.title.clone(), open_children));
            cx.notify();
            return;
        }
        self.complete_now(reminder, false, cx);
    }

    fn complete_now(&mut self, reminder: Reminder, with_children: bool, cx: &mut Context<Self>) {
        let id = reminder.id;
        let now = Utc::now().timestamp();
        let today = self.reminder_today();
        let title = reminder.title.clone();
        let store = self.store();
        let task = cx.background_executor().spawn_guarded(async move {
            store.complete_reminder_group(id, with_children, now, today)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((snapshot, outcome)) => {
                        let label = match outcome {
                            Completion::Done => tr!("Completed “{title}”", title = title),
                            Completion::Moved(due) => tr!(
                                "Completed “{title}” · next {when}",
                                title = title,
                                when = due_label(&due, this.reminder_today())
                            ),
                        };
                        this.offer_undo(label, snapshot, cx);
                    }
                    Err(error) => this.notice = Some(words::error_text(&error)),
                }
                this.request_load(cx);
            })
            .ok();
        })
        .detach();
    }

    fn delete_reminder(&mut self, id: i64, cx: &mut Context<Self>) {
        let title = self
            .find_reminder(id)
            .map(|reminder| reminder.title.clone())
            .unwrap_or_default();
        self.select_neighbour(id);
        self.reminders.editor = None;
        self.reminder_change(
            tr!("Deleted “{title}”", title = title),
            vec![id],
            move |store| store.delete_reminders(&[id]),
            cx,
        );
    }

    /// Before a row goes away, select the next one so the keyboard keeps its place.
    fn select_neighbour(&mut self, id: i64) {
        let ids = self.visible_ids();
        let Some(index) = ids.iter().position(|other| *other == id) else {
            return;
        };
        self.reminders.selected = ids
            .get(index + 1)
            .or(index.checked_sub(1).and_then(|i| ids.get(i)))
            .copied();
    }

    fn visible_ids(&self) -> Vec<i64> {
        let Some(pane) = &self.reminders.pane else {
            return Vec::new();
        };
        pane.rows
            .iter()
            .filter_map(|row| match row {
                Row::Item { index, .. } => Some(pane.items[*index].id),
                Row::Header { .. } => None,
            })
            .collect()
    }

    fn move_selection(&mut self, step: i32, cx: &mut Context<Self>) {
        let ids = self.visible_ids();
        if ids.is_empty() {
            return;
        }
        let next = match self
            .reminders
            .selected
            .and_then(|id| ids.iter().position(|other| *other == id))
        {
            Some(index) => (index as i64 + i64::from(step)).clamp(0, ids.len() as i64 - 1) as usize,
            None if step < 0 => ids.len() - 1,
            None => 0,
        };
        self.reminders.selected = Some(ids[next]);
        self.reminders.selected_section = None;
        self.reveal_selected();
        cx.notify();
    }

    /// Scroll the open list so that the selected reminder is on screen.
    fn reveal_selected(&self) {
        let Some(pane) = &self.reminders.pane else {
            return;
        };
        let row = pane.rows.iter().position(|row| {
            matches!(row, Row::Item { index, .. }
                if Some(pane.items[*index].id) == self.reminders.selected)
        });
        if let Some(row) = row {
            self.reminders.rows.scroll_to_reveal_item(row);
        }
    }

    /// `Tab`: under the nearest reminder above at the top level. `Shift+Tab`: back to the top.
    fn indent_selected(&mut self, outdent: bool, cx: &mut Context<Self>) {
        let (Some(id), Some(pane)) = (self.reminders.selected, self.reminders.pane.clone()) else {
            return;
        };
        let Some(position) = pane
            .rows
            .iter()
            .position(|row| matches!(row, Row::Item { index, .. } if pane.items[*index].id == id))
        else {
            return;
        };
        if outdent {
            if self
                .find_reminder(id)
                .is_some_and(|r| r.parent_id.is_some())
            {
                self.reminder_change(
                    tr("Outdented").into(),
                    vec![id],
                    move |store| store.set_reminder_parent(id, None),
                    cx,
                );
            }
            return;
        }
        let parent = pane.rows[..position]
            .iter()
            .rev()
            .find_map(|row| match row {
                Row::Item { index, depth: 0 } if !pane.items[*index].is_done() => {
                    Some(pane.items[*index].id)
                }
                Row::Header { .. } => Some(-1),
                _ => None,
            });
        if let Some(parent) = parent.filter(|parent| *parent > 0) {
            if self
                .find_reminder(id)
                .is_some_and(|r| r.parent_id == Some(parent))
            {
                return;
            }
            self.reminder_change(
                tr("Indented").into(),
                vec![id],
                move |store| store.set_reminder_parent(id, Some(parent)),
                cx,
            );
        }
    }

    /// `Ctrl/Cmd+Shift+↑/↓`: swap with the neighbour at the same level (C3.4).
    fn reorder_selected(&mut self, direction: i32, cx: &mut Context<Self>) {
        let (Some(id), Some(pane)) = (self.reminders.selected, self.reminders.pane.clone()) else {
            return;
        };
        let Some(me) = pane.items.iter().find(|item| item.id == id) else {
            return;
        };
        let order: Vec<i64> = pane
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Item { index, .. } => Some(&pane.items[*index]),
                Row::Header { .. } => None,
            })
            .filter(|item| {
                item.parent_id == me.parent_id
                    && item.section_id == me.section_id
                    && item.is_done() == me.is_done()
            })
            .map(|item| item.id)
            .collect();
        let Some(index) = order.iter().position(|other| *other == id) else {
            return;
        };
        let Some(other) = (index as i64 + i64::from(direction))
            .try_into()
            .ok()
            .and_then(|at: usize| order.get(at).copied())
        else {
            return;
        };
        self.reminder_change(
            tr("Moved").into(),
            vec![id, other],
            move |store| store.move_reminder(id, &order, direction).map(|_| ()),
            cx,
        );
    }

    fn toggle_collapsed(&mut self, id: i64, cx: &mut Context<Self>) {
        let collapsed = !self.find_reminder(id).is_some_and(|r| r.collapsed);
        let store = self.store();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { store.set_reminder_collapsed(id, collapsed) });
        cx.spawn(async move |this, cx| {
            let _ = task.await;
            this.update(cx, |this, cx| this.load_reminders(cx)).ok();
        })
        .detach();
    }

    fn open_reminder_message(&mut self, reminder: &Reminder, cx: &mut Context<Self>) {
        let store = self.store();
        let reminder = reminder.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { store.reminder_message(&reminder) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(Some(id)) => cx.emit(CalendarRequest::OpenMessage(id)),
                Ok(None) => {
                    this.notice = Some(tr("That message is no longer on this computer.").into());
                    cx.notify();
                }
                Err(error) => {
                    this.notice = Some(words::error_text(&error));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_reminder_event(
        &mut self,
        reminder: &Reminder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = reminder.event_id else { return };
        let store = self.store();
        let origin = reminder.event_occurrence_start;
        let task = cx.background_executor().spawn_guarded(async move {
            let event = store.event_by_id(id)?;
            Ok::<_, anyhow::Error>(event.and_then(|row| origin.or(row.event.start_utc)))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(Some(start)) => {
                    this.reminders.editor = None;
                    this.open_event(id, start, window, cx);
                }
                _ => {
                    this.notice = Some(tr("That event is no longer available.").into());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn on_reminder_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reminders.project_editor.is_some()
            || self.reminders.editor.is_some()
            || self.reminders.schedule.sheet_open()
            || self
                .reminders
                .schedule
                .search
                .as_ref()
                .is_some_and(|input| input.focus_handle(cx).is_focused(window))
            || self.reminders.new_section.is_some()
            || self.reminders.new_project.is_some()
        {
            return;
        }
        let keystroke = &event.keystroke;
        let command = keystroke.modifiers.control || keystroke.modifiers.platform;
        let shift = keystroke.modifiers.shift;
        let selected = self.reminders.selected;
        if let Some((id, _, _)) = self.reminders.confirm.as_ref() {
            let id = *id;
            match keystroke.key.as_str() {
                "enter" if !command => {
                    self.reminders.confirm = None;
                    if let Some(reminder) = self.find_reminder(id).cloned() {
                        self.complete_now(reminder, true, cx);
                    }
                    cx.stop_propagation();
                }
                "escape" => {
                    self.cancel_reminder_editor(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }
        let handled = match (keystroke.key.as_str(), command, shift) {
            ("t" | "w", false, true) if !keystroke.modifiers.alt => {
                if let Some(id) = selected {
                    let option = if keystroke.key == "t" {
                        snail_core::reminders::Postpone::Tomorrow
                    } else {
                        snail_core::reminders::Postpone::NextWeek
                    };
                    if let Some(date) = option.date(self.reminder_today()) {
                        self.schedule_on(schedule::DateTarget::Item(id), date, cx);
                    }
                }
                selected.is_some()
            }
            ("q" | "r", false, false) if !keystroke.modifiers.alt => {
                self.request_quick_add(cx);
                true
            }
            ("up", true, true) => {
                self.order_focused(-1, cx);
                true
            }
            ("down", true, true) => {
                self.order_focused(1, cx);
                true
            }
            ("up" | "k", false, false) => {
                self.move_selection(-1, cx);
                true
            }
            ("down" | "j", false, false) => {
                self.move_selection(1, cx);
                true
            }
            ("z", true, false) => {
                self.undo_reminders(cx);
                true
            }
            ("enter", false, false) => {
                if let Some(id) = selected {
                    self.open_reminder_editor(id, window, cx);
                }
                selected.is_some()
            }
            ("space", false, false) => {
                if let Some(id) = selected {
                    self.toggle_reminder(id, cx);
                }
                selected.is_some()
            }
            ("delete" | "backspace", false, false) => {
                if let Some(id) = selected {
                    self.delete_reminder(id, cx);
                }
                selected.is_some()
            }
            // Tab goes on to the next control, as it does everywhere.
            ("]" | "[", true, false) => {
                self.indent_selected(keystroke.key == "[", cx);
                true
            }
            ("escape", false, false) => {
                if self.reminders.selected.take().is_none() {
                    self.close_reminders(cx);
                }
                cx.notify();
                true
            }
            _ => false,
        };
        if handled {
            cx.stop_propagation();
        }
    }

    // ---- Projects and sections (C3.4). ----

    fn begin_new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Project name")));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let name = input.read(cx).value().trim().to_string();
                    this.reminders.new_project = None;
                    if name.is_empty() {
                        cx.notify();
                        return;
                    }
                    let store = this.store();
                    let count = this
                        .reminders
                        .pane
                        .as_ref()
                        .map_or(0, |pane| pane.projects.len());
                    let color = (count % 5).to_string();
                    let task = cx.background_executor().spawn_guarded(async move {
                        store.insert_project(&name, Some(&color), None, Utc::now().timestamp())
                    });
                    cx.spawn_in(window, async move |this, cx| {
                        let result = task.await;
                        this.update_in(cx, |this, window, cx| match result {
                            Ok(id) => this.show_reminders(ReminderList::Project(id), window, cx),
                            Err(error) => {
                                this.notice = Some(words::error_text(&error));
                                cx.notify();
                            }
                        })
                        .ok();
                    })
                    .detach();
                }
                InputEvent::Blur => {
                    if input.read(cx).value().trim().is_empty() {
                        this.reminders.new_project = None;
                        cx.notify();
                    }
                }
                _ => {}
            },
        );
        self.reminders.subscriptions.push(sub);
        input.update(cx, |state, cx| state.focus(window, cx));
        self.reminders.new_project = Some(input);
        cx.notify();
    }

    fn begin_new_section(&mut self, project: i64, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Section name")));
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Self, input, event: &InputEvent, window, cx| {
                if !matches!(event, InputEvent::PressEnter { .. }) {
                    return;
                }
                let name = input.read(cx).value().trim().to_string();
                this.reminders.new_section = None;
                window.focus(&this.reminders.focus, cx);
                if name.is_empty() {
                    cx.notify();
                    return;
                }
                let store = this.store();
                let task = cx
                    .background_executor()
                    .spawn_guarded(async move { store.insert_section(project, &name) });
                cx.spawn(async move |this, cx| {
                    if let Err(error) = task.await {
                        log::warn!("could not add a section: {error:#}");
                    }
                    this.update(cx, |this, cx| this.load_reminders(cx)).ok();
                })
                .detach();
            },
        );
        self.reminders.subscriptions.push(sub);
        input.update(cx, |state, cx| state.focus(window, cx));
        self.reminders.new_section = Some(input);
        cx.notify();
    }

    fn project_action(&mut self, id: i64, action: ProjectAction, cx: &mut Context<Self>) {
        if action == ProjectAction::Archive {
            self.reminders.list = Some(ReminderList::Inbox);
        }
        let label = match action {
            ProjectAction::Archive => "Archived project",
            ProjectAction::Restore => "Restored project",
            _ => "Moved project",
        };
        self.organization_change(
            label,
            None,
            move |store| match action {
                ProjectAction::Archive => store.set_project_archived(id, true),
                ProjectAction::Restore => store.set_project_archived(id, false),
                ProjectAction::Up => store.move_project(id, -1).map(|_| ()),
                ProjectAction::Down => store.move_project(id, 1).map(|_| ()),
            },
            cx,
        );
    }

    // ---- The editor. ----

    pub fn open_reminder_from_search(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_key_overlay(cx);
        self.show_reminders(ReminderList::All, window, cx);
        self.reminders.selected = Some(id);
        self.open_reminder_editor(id, window, cx);
    }

    pub(super) fn open_reminder_editor(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(reminder) = self
            .find_reminder(id)
            .cloned()
            .or_else(|| self.store().reminder(id).ok().flatten())
        else {
            return;
        };
        let field = |placeholder: &'static str,
                     value: String,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr(placeholder))
                    .default_value(value)
            })
        };
        let date_text = |date: Option<&Due>| {
            date.map(|due| match due.minute {
                Some(minute) => format!(
                    "{} {:02}:{:02}",
                    due.date.format("%Y-%m-%d"),
                    minute / 60,
                    minute % 60
                ),
                None => due.date.format("%Y-%m-%d").to_string(),
            })
            .unwrap_or_default()
        };
        let repeat_text = reminder
            .repeat
            .as_ref()
            .map(|repeat| quickadd::describe_repeat(repeat).unwrap_or_else(|| repeat.rrule.clone()))
            .unwrap_or_default();
        let title = field("Title", reminder.title.clone(), window, cx);
        let due = field(
            "tomorrow 9am, fri, 2026-12-25",
            date_text(reminder.due.as_ref()),
            window,
            cx,
        );
        let start = field(
            "Optional date or date and time",
            date_text(reminder.start.as_ref()),
            window,
            cx,
        );
        let timezone = reminder
            .due
            .as_ref()
            .and_then(|due| due.tz.clone())
            .unwrap_or_default();
        let zone = field("Calendar time zone if empty", timezone, window, cx);
        let repeat = field("every weekday, every! 3 days", repeat_text, window, cx);
        let deadline = field(
            "fri, 2026-12-31",
            reminder
                .deadline
                .map(|date| date.format("%Y-%m-%d").to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        let duration = field(
            "30m, 1h30",
            reminder
                .duration_minutes
                .map(duration_label)
                .unwrap_or_default(),
            window,
            cx,
        );
        let labels = field("admin, phone", reminder.labels.join(", "), window, cx);
        let alerts_text = reminder
            .alerts
            .iter()
            .map(|minutes| {
                format!(
                    "{}m {}",
                    minutes.unsigned_abs(),
                    if *minutes < 0 { "after" } else { "before" }
                )
            })
            .chain(reminder.absolute_alerts.iter().filter_map(|instant| {
                chrono::DateTime::from_timestamp(*instant, 0).map(|at| at.to_rfc3339())
            }))
            .collect::<Vec<_>>()
            .join(", ");
        let alerts = field("10m before, tomorrow 9am", alerts_text, window, cx);
        let notes = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr("Notes"))
                .default_value(reminder.notes.clone().unwrap_or_default())
        });
        let mut subscriptions = Vec::new();
        for input in [
            &title, &due, &start, &zone, &repeat, &deadline, &duration, &labels, &alerts,
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this: &mut Self, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_reminder_editor(window, cx);
                    }
                },
            ));
        }
        subscriptions.push(cx.observe(&notes, |_, _, cx| cx.notify()));
        title.update(cx, |state, cx| state.focus(window, cx));
        self.reminders.editor = Some(ReminderEditor {
            priority: reminder.priority,
            mute_default_alert: reminder.mute_default_alert,
            project_id: reminder.project_id,
            section_id: reminder.section_id,
            original: reminder,
            title,
            due,
            start,
            zone,
            repeat,
            deadline,
            duration,
            labels,
            alerts,
            notes,
            error: None,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    /// Read the editor's fields into a reminder, or say which one is wrong.
    fn editor_reminder(&self, editor: &ReminderEditor, cx: &App) -> Result<Reminder> {
        let today = self.reminder_today();
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let mut reminder = editor.original.clone();
        reminder.title = text(&editor.title);
        if reminder.title.is_empty() {
            bail!("A reminder needs a title.");
        }
        let notes = editor.notes.read(cx).value().to_string();
        reminder.notes = (!notes.trim().is_empty()).then_some(notes);
        reminder.priority = editor.priority;
        reminder.project_id = editor.project_id;
        reminder.section_id = editor.section_id;
        if (reminder.project_id, reminder.section_id)
            != (editor.original.project_id, editor.original.section_id)
        {
            // Moving just a child via its editor makes it a top-level item in the destination.
            reminder.parent_id = None;
        }

        let due_text = text(&editor.due);
        reminder.due = if due_text.is_empty() {
            None
        } else {
            let parsed = quickadd::parse(&due_text, today, Mode::Reminder, &[]);
            let Some(date) = parsed.date else {
                bail!("Could not read the due date “{due_text}”.");
            };
            let tz = if parsed.minute.is_some() {
                let zone = text(&editor.zone);
                let zone = if zone.is_empty() {
                    self.local_timezone.as_str()
                } else {
                    &zone
                };
                let zone: Tz = zone
                    .parse()
                    .map_err(|_| anyhow::anyhow!("“{zone}” is not a time zone."))?;
                Some(zone.name().to_string())
            } else {
                None
            };
            Some(Due {
                date,
                minute: parsed.minute,
                tz,
            })
        };

        let start_text = text(&editor.start);
        reminder.start = if start_text.is_empty() {
            None
        } else {
            let parsed = quickadd::parse(&start_text, today, Mode::Reminder, &[]);
            let Some(date) = parsed.date.filter(|_| parsed.title.is_empty()) else {
                bail!("Could not read the start date “{start_text}”.");
            };
            // Existing start times may use a different zone than due times.
            let tz = if parsed.minute.is_some() {
                editor
                    .original
                    .start
                    .as_ref()
                    .filter(|old| old.minute.is_some())
                    .and_then(|old| old.tz.clone())
                    .or_else(|| reminder.due.as_ref().and_then(|due| due.tz.clone()))
                    .or_else(|| Some(self.local_timezone.clone()))
            } else {
                None
            };
            Some(Due {
                date,
                minute: parsed.minute,
                tz,
            })
        };

        let repeat_text = text(&editor.repeat);
        let unchanged = editor.original.repeat.as_ref().is_some_and(|repeat| {
            quickadd::describe_repeat(repeat).unwrap_or_else(|| repeat.rrule.clone()) == repeat_text
        });
        if !unchanged {
            reminder.repeat = if repeat_text.is_empty() {
                None
            } else {
                let parsed =
                    quickadd::parse(&format!("x {repeat_text}"), today, Mode::Reminder, &[]);
                match parsed.repeat {
                    Some(repeat) if parsed.title == "x" => {
                        if reminder.due.is_none() {
                            reminder.due = parsed.date.map(Due::on);
                        }
                        Some(repeat)
                    }
                    _ => bail!("Could not read the repeat “{repeat_text}”."),
                }
            };
        }

        let deadline_text = text(&editor.deadline);
        reminder.deadline = if deadline_text.is_empty() {
            None
        } else {
            match quickadd::parse(&deadline_text, today, Mode::Reminder, &[]).date {
                Some(date) => Some(date),
                None => bail!("Could not read the deadline “{deadline_text}”."),
            }
        };

        let duration_text = text(&editor.duration);
        reminder.duration_minutes = if duration_text.is_empty() {
            None
        } else {
            match quickadd::parse(&format!("for {duration_text}"), today, Mode::Reminder, &[])
                .duration_minutes
            {
                Some(minutes) => Some(minutes),
                None => bail!("Could not read the duration “{duration_text}”."),
            }
        };

        let (relative, absolute) = snail_core::reminders::parse_alerts(
            &text(&editor.alerts),
            today,
            &self.local_timezone,
        )?;
        reminder.alerts = relative;
        reminder.absolute_alerts = absolute;
        reminder.mute_default_alert = editor.mute_default_alert;

        reminder.labels = text(&editor.labels)
            .split([',', ' '])
            .map(|label| label.trim().trim_start_matches('@').to_string())
            .filter(|label| !label.is_empty())
            .collect();
        reminder.labels.sort_by_key(|label| label.to_lowercase());
        reminder.labels.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        Ok(reminder)
    }

    pub(super) fn save_reminder_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reminders.project_editor.is_some() {
            self.save_project_editor(window, cx);
            return;
        }
        let Some(editor) = &self.reminders.editor else {
            return;
        };
        let reminder = match self.editor_reminder(editor, cx) {
            Ok(reminder) => reminder,
            Err(error) => {
                if let Some(editor) = &mut self.reminders.editor {
                    editor.error = Some(words::error_text(&error));
                }
                cx.notify();
                return;
            }
        };
        let original = editor.original.clone();
        self.reminders.editor = None;
        window.focus(&self.reminders.focus, cx);
        let label = if original.due != reminder.due {
            match &reminder.due {
                Some(due) => tr!(
                    "Rescheduled to {when}",
                    when = due_label(due, self.reminder_today())
                ),
                None => tr("Removed the due date").into(),
            }
        } else if original.project_id != reminder.project_id {
            let name = reminder
                .project_id
                .and_then(|id| {
                    self.reminders.pane.as_ref().and_then(|pane| {
                        pane.projects
                            .iter()
                            .find(|project| project.id == id)
                            .map(|project| project.name.clone())
                    })
                })
                .unwrap_or_else(|| tr("Inbox").into());
            tr!("Moved to {name}", name = name)
        } else {
            tr!("Saved “{title}”", title = reminder.title)
        };
        let id = reminder.id;
        self.reminder_change(
            label,
            vec![id],
            move |store| store.update_reminder(&reminder),
            cx,
        );
    }

    // ---- Drawing. ----

    /// Known once the reminders have been opened; until then a reminder is read without it.
    pub(super) fn project_name(&self, item: &Reminder) -> Option<&str> {
        let id = item.project_id?;
        let projects = &self.reminders.pane.as_ref()?.projects;
        let project = projects.iter().find(|project| project.id == id)?;
        Some(&project.name)
    }

    pub(super) fn reminders_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let pane = self.reminders.pane.clone();
        let current = self.reminders.list.clone();
        let today = self.reminder_today();
        let item = |id: ElementId,
                    dot: Option<Hsla>,
                    label: String,
                    count: Option<i64>,
                    selected: bool,
                    cx: &mut Context<Self>| {
            div()
                .id(id)
                .chosen(selected)
                .h(px(26.0))
                .px_2()
                .flex()
                .items_center()
                .gap_2()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                .when_some(dot, |this, color| {
                    this.child(div().size(px(8.0)).rounded(px(4.0)).bg(color))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(style::text(
                            label,
                            if selected {
                                TextRole::SidebarItemSelected
                            } else {
                                TextRole::SidebarItem
                            },
                            cx,
                        )),
                )
                .when_some(count.filter(|count| *count > 0), |this, count| {
                    this.child(style::text(count.to_string(), TextRole::SidebarCount, cx))
                })
        };
        let (inbox, today_count) = pane
            .as_ref()
            .map_or((0, 0), |pane| (pane.inbox, pane.today));
        let mut column = div()
            .flex()
            .flex_col()
            .gap(px(1.0))
            .child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(style::text("Reminders", TextRole::WeekdayLabel, cx))
                    .child(
                        div()
                            .id("reminder-quick-add")
                            .named("Add a reminder")
                            .size(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(palette.radii.button))
                            .cursor_pointer()
                            .hover(|this| this.bg(style::color(palette.colors.sunken)))
                            .on_press(cx.listener(|this, _, _, cx| this.request_quick_add(cx)))
                            .child("+"),
                    ),
            )
            .child(
                item(
                    "reminders-inbox".into(),
                    None,
                    tr("Inbox").into(),
                    Some(inbox),
                    current == Some(ReminderList::Inbox),
                    cx,
                )
                .drag_over::<OrgDrag>(move |this, _, _, _| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .on_drop(cx.listener(|this, payload: &OrgDrag, _, cx| {
                    if let DragItem::Reminder(id) = payload.0 {
                        this.drop_reminder(id, Some((None, None)), None, cx);
                    }
                }))
                .on_press(cx.listener(|this, _, window, cx| {
                    this.show_reminders(ReminderList::Inbox, window, cx)
                })),
            )
            .child(
                item(
                    "reminders-today".into(),
                    None,
                    tr("Today").into(),
                    Some(today_count),
                    matches!(current, Some(ReminderList::Today(_))),
                    cx,
                )
                .on_press(cx.listener(move |this, _, window, cx| {
                    this.show_reminders(ReminderList::Today(today), window, cx)
                })),
            );
        column = column
            .child(
                item(
                    "reminders-upcoming".into(),
                    None,
                    tr("Upcoming").into(),
                    None,
                    matches!(current, Some(ReminderList::Upcoming(..))),
                    cx,
                )
                .on_press(cx.listener(|this, _, window, cx| this.show_upcoming(window, cx))),
            )
            .child(
                item(
                    "reminders-completed".into(),
                    None,
                    tr("Completed").into(),
                    None,
                    current == Some(ReminderList::Completed),
                    cx,
                )
                .on_press(cx.listener(|this, _, window, cx| this.show_completed(window, cx))),
            )
            .child(
                item(
                    "reminders-find".into(),
                    None,
                    tr("Find reminders…").into(),
                    None,
                    matches!(current, Some(ReminderList::Search(_))),
                    cx,
                )
                .on_press(cx.listener(|this, _, window, cx| this.find_reminders("", window, cx))),
            );
        if let Some(pane) = &pane {
            for project in pane.projects.iter().filter(|project| !project.archived) {
                let id = project.id;
                column = column.child(
                    item(
                        ("reminders-project", id as u64).into(),
                        Some(calendar_color(project_swatch(project), palette)),
                        project.name.clone(),
                        Some(project.open),
                        current == Some(ReminderList::Project(id)),
                        cx,
                    )
                    .when(project.parent_id.is_some(), |this| this.ml_4())
                    .on_drag(
                        OrgDrag(DragItem::Project(id), project.name.clone()),
                        |drag, _, _, cx| cx.new(|_| OrgDragPreview(drag.clone())),
                    )
                    .drag_over::<OrgDrag>(move |this, _, _, _| {
                        this.bg(style::color(palette.colors.accent_tint))
                    })
                    .on_drop(
                        cx.listener(move |this, payload: &OrgDrag, _, cx| match payload.0 {
                            DragItem::Project(other) if other != id => {
                                this.organization_change(
                                    "Moved project",
                                    None,
                                    move |store| store.place_project_before(other, id),
                                    cx,
                                );
                            }
                            DragItem::Reminder(reminder) => {
                                this.drop_reminder(reminder, Some((Some(id), None)), None, cx)
                            }
                            _ => {}
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, window, cx| {
                            this.begin_project_editor(id, window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.show_reminders(ReminderList::Project(id), window, cx)
                    })),
                );
            }
        }
        column = match self.reminders.new_project.clone() {
            Some(input) => column.child(
                div()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .border_1()
                    .border_color(style::color(palette.colors.accent))
                    .child(div().flex_1().child(reach::field(&input))),
            ),
            None => column.child(
                div()
                    .id("reminders-new-project")
                    .h(px(24.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .on_press(cx.listener(|this, _, window, cx| this.begin_new_project(window, cx)))
                    .child(style::text("+ New project", TextRole::SidebarCount, cx)),
            ),
        };
        if let Some(pane) = &pane
            && pane.projects.iter().any(|project| project.archived)
        {
            column = column.child(self.header_button(
                "archived-projects",
                "Archived projects",
                cx.listener(|this, _, _, cx| {
                    this.reminders.show_archived = !this.reminders.show_archived;
                    cx.notify();
                }),
                cx,
            ));
            if self.reminders.show_archived {
                for project in pane.projects.iter().filter(|project| project.archived) {
                    let id = project.id;
                    column = column.child(
                        item(
                            ("archived-project", id as u64).into(),
                            None,
                            tr!("Restore {name}", name = project.name),
                            None,
                            false,
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.project_action(id, ProjectAction::Restore, cx)
                        })),
                    );
                }
            }
        }
        if let Some(pane) = &pane
            && !pane.labels.is_empty()
        {
            column = column.child(div().pt_2().px_1().child(style::text(
                "Labels",
                TextRole::SidebarCount,
                cx,
            )));
            for (label, count) in &pane.labels {
                let name = label.clone();
                column = column.child(
                    item(
                        SharedString::from(format!("reminders-label-{label}")).into(),
                        None,
                        format!("@{label}"),
                        Some(*count),
                        current == Some(ReminderList::Label(label.clone())),
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.show_reminders(ReminderList::Label(name.clone()), window, cx)
                    })),
                );
            }
        }
        column = column.child(self.saved_filter_sidebar(pane.as_deref(), cx));
        column.into_any_element()
    }

    pub(super) fn reminders_main(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let list = self.reminders.list.clone().unwrap_or(ReminderList::Inbox);
        let pane = self.reminders.pane.clone();
        let title = list_title(&list, pane.as_deref());
        let project = match &list {
            ReminderList::Project(id) => Some(*id),
            _ => None,
        };
        let open = pane.as_ref().map_or(0, |pane| {
            pane.items.iter().filter(|item| !item.is_done()).count()
        });
        let header = div()
            .h(px(64.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px_5()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_3()
                    .child(style::text(title, TextRole::CalendarTitle, cx))
                    .child(style::text(
                        trn!(open, "{count} open", "{count} open"),
                        TextRole::CalendarYear,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .when_some(project, |this, project| {
                        this.child(self.header_button(
                            "reminders-section",
                            "+ Section",
                            cx.listener(move |this, _, window, cx| {
                                this.begin_new_section(project, window, cx)
                            }),
                            cx,
                        ))
                        .child(self.header_button(
                            "reminders-project-edit",
                            "Edit",
                            cx.listener(move |this, _, window, cx| {
                                this.begin_project_editor(project, window, cx)
                            }),
                            cx,
                        ))
                        .child(self.header_button(
                            "reminders-project-up",
                            "↑",
                            cx.listener(move |this, _, _, cx| {
                                this.project_action(project, ProjectAction::Up, cx)
                            }),
                            cx,
                        ))
                        .child(self.header_button(
                            "reminders-project-down",
                            "↓",
                            cx.listener(move |this, _, _, cx| {
                                this.project_action(project, ProjectAction::Down, cx)
                            }),
                            cx,
                        ))
                        .child(self.header_button(
                            "reminders-project-archive",
                            "Archive",
                            cx.listener(move |this, _, _, cx| {
                                this.project_action(project, ProjectAction::Archive, cx)
                            }),
                            cx,
                        ))
                    })
                    .child(self.header_button(
                        "reminders-filter",
                        if self.reminders.filter_priority.is_some()
                            || self.reminders.filter_label.is_some()
                        {
                            "Filter •"
                        } else {
                            "Filter"
                        },
                        cx.listener(|this, _, _, cx| {
                            this.reminders.filter_open = !this.reminders.filter_open;
                            cx.notify();
                        }),
                        cx,
                    ))
                    .when(matches!(list, ReminderList::Today(_)), |this| {
                        this.child(self.header_button(
                            "reschedule-overdue",
                            "Reschedule",
                            cx.listener(|this, _, _, cx| {
                                this.open_postpone(schedule::DateTarget::Overdue, cx)
                            }),
                            cx,
                        ))
                    })
                    .when_some(
                        match list {
                            ReminderList::SavedFilter(id) => Some(id),
                            _ => None,
                        },
                        |this, id| {
                            this.child(self.header_button(
                                "edit-saved-filter",
                                "Edit filter",
                                cx.listener(move |this, _, window, cx| {
                                    this.open_filter_editor(Some(id), window, cx)
                                }),
                                cx,
                            ))
                        },
                    )
                    .child(self.header_button(
                        "reminders-calendar",
                        "Calendar",
                        cx.listener(|this, _, _, cx| this.close_reminders(cx)),
                        cx,
                    ))
                    .child(
                        div()
                            .id("reminders-add")
                            .h(px(30.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(px(palette.radii.button))
                            .bg(style::color(palette.colors.accent_fill))
                            .cursor_pointer()
                            .on_press(cx.listener(|this, _, _, cx| this.request_quick_add(cx)))
                            .child(style::text(
                                "+ Add",
                                TextRole::CalendarButtonLabelFilled,
                                cx,
                            )),
                    ),
            );

        // Upcoming and a list with reminders in it scroll inside the body.
        let scrolls_itself = match &list {
            ReminderList::Upcoming(..) => true,
            ReminderList::Completed => false,
            _ => pane.as_ref().is_some_and(|pane| !pane.rows.is_empty()),
        };
        let mut body = div()
            .id("reminder-list")
            .flex_1()
            .min_h_0()
            .map(|this| {
                if scrolls_itself {
                    this.overflow_hidden()
                } else {
                    this.overflow_y_scroll()
                }
            })
            .flex()
            .flex_col()
            .py_2();
        if let Some(input) = self.reminders.new_section.clone() {
            body = body.child(
                div().px_5().py_2().child(
                    div()
                        .h(px(30.0))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(palette.colors.accent))
                        .child(div().flex_1().child(reach::field(&input))),
                ),
            );
        }
        if let Some(pane) = &pane {
            match &list {
                ReminderList::Upcoming(start, end) => {
                    body = body.child(self.upcoming_body(pane, *start, *end, cx));
                }
                ReminderList::Completed => {
                    body = body.child(self.completed_body(&pane.history, cx));
                }
                _ => {
                    if pane.rows.is_empty() {
                        body = body.child(div().px_5().py_6().child(style::text(
                            match &list {
                                ReminderList::Today(_) => "Nothing due today.",
                                ReminderList::Inbox => {
                                    "The Inbox is empty. Add a reminder from anywhere."
                                }
                                ReminderList::Search(query) if query.is_empty() => {
                                    "Type a reminder title or notes."
                                }
                                ReminderList::Search(_) => "No reminders match.",
                                _ => "Nothing here yet.",
                            },
                            TextRole::EventNotes,
                            cx,
                        )));
                        body = body.children(self.list_tail(pane, &list, cx));
                    } else {
                        let (pane, list) = (pane.clone(), list.clone());
                        // Only the rows on screen are built: a project can hold thousands.
                        body = body.child(
                            gpui_kit::list(
                                self.reminders.rows.clone(),
                                cx.processor(move |this, index: usize, _window, cx| {
                                    let row = match pane.rows.get(index) {
                                        Some(Row::Header { label, section }) => {
                                            Some(this.section_header(
                                                label.clone(),
                                                *section,
                                                project,
                                                cx,
                                            ))
                                        }
                                        Some(Row::Item { index, depth }) => {
                                            Some(this.reminder_row(
                                                &pane,
                                                &pane.items[*index],
                                                *depth,
                                                &list,
                                                cx,
                                            ))
                                        }
                                        None => this.list_tail(&pane, &list, cx),
                                    };
                                    div().w_full().children(row).into_any_element()
                                }),
                            )
                            .flex_1()
                            .min_h_0(),
                        );
                    }
                }
            }
        } else {
            body = body.child(div().px_5().py_6().child(style::text(
                "Loading…",
                TextRole::EventNotes,
                cx,
            )));
        }
        div()
            .id("reminders-pane")
            .role(Role::Group)
            .aria_label(tr("Reminders"))
            .key_context("Reminders")
            .track_focus(&self.reminders.focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_reminder_key(event, window, cx)
            }))
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .when_some(self.reminders.schedule.search.as_ref(), |this, search| {
                this.child(div().px_5().py_2().child(reach::field(search)))
            })
            .when_some(
                match list {
                    ReminderList::Upcoming(start, end) => Some((start, end)),
                    _ => None,
                },
                |this, (start, end)| this.child(self.upcoming_strip(start, end, cx)),
            )
            .when(self.reminders.filter_open, |this| {
                this.child(self.reminder_filters(pane.as_deref(), cx))
            })
            .child(body)
            .into_any_element()
    }

    fn header_button(
        &self,
        id: &'static str,
        label: &'static str,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id(id)
            .h(px(30.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .named(match label {
                "‹" => "Earlier",
                "›" => "Later",
                label => label,
            })
            .on_press(on_click)
            .child(style::text(label, TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    fn section_header(
        &self,
        label: String,
        section: Option<i64>,
        project: Option<i64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let Some(id) = section else {
            return div()
                .px_5()
                .pt_4()
                .pb_1()
                .border_b_1()
                .border_color(style::color(palette.colors.border_hairline))
                .child(style::text(label, TextRole::WeekdayLabel, cx))
                .into_any_element();
        };
        div()
            .id(("section-header", id as u64))
            .px_5()
            .pt_3()
            .pb_1()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .when(self.reminders.selected_section == Some(id), |this| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .on_drag(
                OrgDrag(DragItem::Section(id), label.clone()),
                |drag, _, _, cx| cx.new(|_| OrgDragPreview(drag.clone())),
            )
            .drag_over::<OrgDrag>(move |this, _, _, _| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .on_drop(
                cx.listener(move |this, payload: &OrgDrag, _, cx| match payload.0 {
                    DragItem::Section(other) if id != other => this.organization_change(
                        "Moved section",
                        None,
                        move |store| store.move_section(other, Some(id), 0),
                        cx,
                    ),
                    DragItem::Reminder(reminder) => {
                        this.drop_reminder(reminder, Some((project, Some(id))), None, cx)
                    }
                    _ => {}
                }),
            )
            .on_press(cx.listener(move |this, _, window, cx| {
                this.reminders.selected_section = Some(id);
                this.reminders.selected = None;
                window.focus(&this.reminders.focus, cx);
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .child(style::text(label, TextRole::WeekdayLabel, cx)),
            )
            .children(
                [(-1, "↑"), (1, "↓")]
                    .into_iter()
                    .map(|(direction, symbol)| {
                        div()
                            .id((
                                "section-reorder",
                                (id * 2 + i64::from(direction > 0)) as u64,
                            ))
                            .px_2()
                            .cursor_pointer()
                            .child(style::text(symbol, TextRole::SidebarCount, cx))
                            .on_press(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.organization_change(
                                    "Moved section",
                                    None,
                                    move |store| store.move_section(id, None, direction),
                                    cx,
                                );
                            }))
                    }),
            )
            .child(
                div()
                    .id(("section-delete", id as u64))
                    .px_1()
                    .cursor_pointer()
                    .child(style::text("Remove section", TextRole::SidebarCount, cx))
                    .on_press(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.reminders.selected_section = None;
                        this.organization_change(
                            "Removed section",
                            Some(id),
                            move |store| store.delete_section(id),
                            cx,
                        );
                    })),
            )
            .into_any_element()
    }

    fn reminder_filters(&self, pane: Option<&Pane>, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let priorities = std::iter::once(None).chain((1..=4).map(Some));
        let labels = std::iter::once(None).chain(
            pane.into_iter()
                .flat_map(|pane| pane.labels.iter().map(|(label, _)| Some(label.clone()))),
        );
        div()
            .px_5()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .border_b_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(priorities.enumerate().map(|(index, priority)| {
                        let selected = self.reminders.filter_priority == priority;
                        div()
                            .id(("filter-reminder-priority", index))
                            .chosen(selected)
                            .px_2()
                            .py_1()
                            .cursor_pointer()
                            .rounded(px(palette.radii.label))
                            .bg(style::color(if selected {
                                palette.colors.accent_tint
                            } else {
                                palette.colors.sunken
                            }))
                            .on_press(cx.listener(move |this, _, _, cx| {
                                this.reminders.filter_priority = priority;
                                this.load_reminders(cx);
                            }))
                            .child(style::text(
                                match priority {
                                    None => tr("Any priority").into(),
                                    Some(4) => tr("No priority").into(),
                                    Some(p) => format!("p{p}"),
                                },
                                TextRole::SidebarItem,
                                cx,
                            ))
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(labels.enumerate().map(|(index, label)| {
                        let selected = self.reminders.filter_label == label;
                        let text = label
                            .as_ref()
                            .map_or_else(|| tr("Any label").into(), |label| format!("@{label}"));
                        div()
                            .id(("filter-reminder-label", index))
                            .chosen(selected)
                            .px_2()
                            .py_1()
                            .cursor_pointer()
                            .rounded(px(palette.radii.label))
                            .bg(style::color(if selected {
                                palette.colors.accent_tint
                            } else {
                                palette.colors.sunken
                            }))
                            .on_press(cx.listener(move |this, _, _, cx| {
                                this.reminders.filter_label.clone_from(&label);
                                this.load_reminders(cx);
                            }))
                            .child(style::text(text, TextRole::SidebarItem, cx))
                    })),
            )
            .into_any_element()
    }

    /// What follows the reminders and scrolls with them: Today's finished reminders and events.
    fn list_tail(
        &self,
        pane: &Pane,
        list: &ReminderList,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        matches!(list, ReminderList::Today(_)).then(|| {
            div()
                .flex()
                .flex_col()
                .child(self.done_today_body(&pane.history, cx))
                .child(self.today_events(&pane.events, cx))
                .into_any_element()
        })
    }

    fn reminder_row(
        &self,
        pane: &Pane,
        reminder: &Reminder,
        depth: u8,
        list: &ReminderList,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let today = self.reminder_today();
        let id = reminder.id;
        let done = reminder.is_done();
        let selected = self.reminders.selected == Some(id);
        let progress = pane
            .progress
            .get(&id)
            .copied()
            .filter(|(_, total)| *total > 0);

        let mut meta: Vec<(String, Option<Hsla>)> = Vec::new();
        if let Some(due) = reminder
            .due
            .as_ref()
            .map(|due| due.in_zone(&self.local_timezone))
        {
            let overdue = due.date < today && !done;
            meta.push((
                due_label(&due, today),
                overdue.then(|| style::color(palette.colors.danger)),
            ));
        }
        if let Some(repeat) = &reminder.repeat {
            meta.push((
                format!(
                    "↻ {}",
                    quickadd::describe_repeat(repeat).unwrap_or_else(|| tr("repeats").into())
                ),
                None,
            ));
        }
        if let Some(minutes) = reminder.duration_minutes {
            meta.push((format!("⏱ {}", duration_label(minutes)), None));
        }
        if let Some(deadline) = reminder.deadline {
            let near = (deadline - today).num_days() <= 2 && !done;
            meta.push((
                format!("⚑ {}", date_label(deadline, today)),
                near.then(|| style::color(palette.colors.danger)),
            ));
        }
        if !matches!(list, ReminderList::Project(_) | ReminderList::Inbox)
            && let Some(project) = reminder
                .project_id
                .and_then(|pid| pane.projects.iter().find(|project| project.id == pid))
        {
            meta.push((
                format!("# {}", project.name),
                Some(calendar_color(project_swatch(project), palette)),
            ));
        }
        for label in &reminder.labels {
            meta.push((format!("@{label}"), None));
        }
        if let Some((done_children, total)) = progress {
            meta.push((format!("{done_children}/{total}"), None));
        }
        if reminder
            .notes
            .as_deref()
            .is_some_and(|notes| !links(notes).is_empty())
        {
            meta.push(("🔗".into(), None));
        }

        let ring = priority_color(reminder.priority, palette);
        let message = reminder.message_id.is_some() || reminder.message_key.is_some();
        let row_reminder = reminder.clone();
        let mut row_name = read_out::reminder(reminder, None, self.project_name(reminder));
        for (text, _) in &meta {
            row_name.push_str(", ");
            row_name.push_str(text);
        }
        let linked_event = reminder.event_id.map(|_| reminder.clone());
        div()
            .id(("reminder-row", id as u64))
            .named(row_name)
            .min_h(px(ROW_HEIGHT))
            .pl(px(20.0 + f32::from(depth) * 28.0))
            .pr_5()
            .py_1()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .when(selected, |this| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .cursor_pointer()
            .on_drag(
                OrgDrag(DragItem::Reminder(id), reminder.title.clone()),
                |drag, _, _, cx| cx.new(|_| OrgDragPreview(drag.clone())),
            )
            .when(
                matches!(list, ReminderList::Inbox | ReminderList::Project(_)),
                |this| {
                    this.drag_over::<OrgDrag>(move |this, _, _, _| {
                        this.bg(style::color(palette.colors.accent_tint))
                    })
                    .on_drop(cx.listener(
                        move |this, payload: &OrgDrag, _, cx| {
                            if let DragItem::Reminder(other) = payload.0 {
                                this.drop_reminder(other, None, Some(id), cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                },
            )
            .on_press(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.reminders.selected = Some(id);
                this.reminders.selected_section = None;
                window.focus(&this.reminders.focus, cx);
                if event.click_count() >= 2 {
                    this.open_reminder_editor(id, window, cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .id(("reminder-collapse", id as u64))
                    .w(px(12.0))
                    .text_color(style::color(palette.colors.muted))
                    .when(
                        progress.is_some()
                            && !matches!(list, ReminderList::Today(_) | ReminderList::Upcoming(..)),
                        |this| {
                            this.cursor_pointer()
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_collapsed(id, cx)
                                }))
                                .child(if reminder.collapsed { "▸" } else { "▾" })
                        },
                    ),
            )
            .child(
                div()
                    .id(("reminder-check", id as u64))
                    .named(if done {
                        tr!("Mark {title} as not done", title = reminder.title)
                    } else {
                        tr!("Mark {title} as done", title = reminder.title)
                    })
                    .size(px(18.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(9.0))
                    .border_2()
                    .border_color(ring)
                    .when(done, |this| this.bg(ring))
                    .when(reminder.priority < PRIORITY_NONE && !done, |this| {
                        this.bg(ring.opacity(0.12))
                    })
                    .cursor_pointer()
                    .hover(|this| this.bg(ring.opacity(0.25)))
                    .on_press(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_reminder(id, cx)
                    }))
                    .when(done, |this| {
                        this.text_color(style::color(palette.colors.on_accent))
                            .text_size(px(11.0))
                            .child("✓")
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .when(done, |this| this.opacity(0.55).line_through())
                            .child(style::text(
                                reminder.title.clone(),
                                TextRole::EventTitle,
                                cx,
                            )),
                    )
                    .when(!meta.is_empty(), |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .children(meta.into_iter().map(|(text, color)| {
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(
                                            color.unwrap_or_else(|| {
                                                style::color(palette.colors.muted)
                                            }),
                                        )
                                        .child(spoken(text))
                                })),
                        )
                    }),
            )
            .when_some(linked_event, |this, reminder| {
                this.child(
                    div()
                        .id(("reminder-origin-event", id as u64))
                        .px_2()
                        .cursor_pointer()
                        .rounded(px(palette.radii.button))
                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                        .on_press(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_reminder_event(&reminder, window, cx);
                        }))
                        .child(style::text("Event", TextRole::SidebarItem, cx)),
                )
            })
            .when(message, |this| {
                this.child(
                    div()
                        .id(("reminder-message", id as u64))
                        .named("Open message")
                        .px_2()
                        .rounded(px(palette.radii.button))
                        .cursor_pointer()
                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                        .on_press(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_reminder_message(&row_reminder, cx)
                        }))
                        .child("✉"),
                )
            })
            .when(!done, |this| {
                this.child(
                    div()
                        .id(("reminder-postpone", id as u64))
                        .named(tr!("Postpone {title}", title = reminder.title))
                        .px_2()
                        .cursor_pointer()
                        .child(style::text("Postpone", TextRole::SidebarCount, cx))
                        .on_press(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_postpone(schedule::DateTarget::Item(id), cx);
                        })),
                )
            })
            .into_any_element()
    }

    pub(super) fn reminder_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(sheet) = self.schedule_sheet(cx) {
            return Some(sheet);
        }
        if self.reminders.project_editor.is_some() {
            return self.project_sheet(cx);
        }
        if let Some((id, title, open)) = self.reminders.confirm.clone() {
            return Some(self.confirm_sheet(id, title, open, cx));
        }
        let editor = self.reminders.editor.as_ref()?;
        let palette = style::palette(cx);
        let projects = self
            .reminders
            .pane
            .as_ref()
            .map(|pane| pane.projects.clone())
            .unwrap_or_default();
        let sections = self
            .reminders
            .pane
            .as_ref()
            .filter(|_| editor.project_id.is_some())
            .map(|pane| pane.sections.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|section| Some(section.project_id) == editor.project_id)
            .collect::<Vec<_>>();
        let field = |label: &'static str, input: &Entity<InputState>, cx: &mut Context<Self>| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .w(px(76.0))
                        .child(style::text(label, TextRole::SettingsRowHelper, cx)),
                )
                .child(
                    div()
                        .flex_1()
                        .h(px(32.0))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .child(div().flex_1().child(reach::field(input).named(label))),
                )
        };
        let chip = |id: ElementId, label: String, selected: bool, cx: &mut Context<Self>| {
            div()
                .id(id)
                .chosen(selected)
                .px_2()
                .py(px(3.0))
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(if selected {
                    palette.colors.accent
                } else {
                    palette.colors.border_soft
                }))
                .when(selected, |this| {
                    this.bg(style::color(palette.colors.accent_tint))
                })
                .cursor_pointer()
                .child(style::text(label, TextRole::ButtonLabel, cx))
        };
        let notes_text = editor.notes.read(cx).value().to_string();
        let note_links = links(&notes_text);
        let original = editor.original.clone();
        let message = original.message_id.is_some() || original.message_key.is_some();
        let id = original.id;

        let mut priority_row =
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(76.0)).child(style::text(
                    "Priority",
                    TextRole::SettingsRowHelper,
                    cx,
                )));
        for level in 1..=4u8 {
            priority_row = priority_row.child(
                chip(
                    ("reminder-priority", level as usize).into(),
                    if level == 4 {
                        tr("None").into()
                    } else {
                        format!("p{level}")
                    },
                    editor.priority == level,
                    cx,
                )
                .child(
                    div()
                        .size(px(8.0))
                        .rounded(px(4.0))
                        .bg(priority_color(level, palette)),
                )
                .flex()
                .items_center()
                .gap_1()
                .on_press(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &mut this.reminders.editor {
                        editor.priority = level;
                    }
                    cx.notify();
                })),
            );
        }
        let mut project_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                div()
                    .w(px(76.0))
                    .child(style::text("Project", TextRole::SettingsRowHelper, cx)),
            )
            .child(
                chip(
                    "reminder-project-inbox".into(),
                    tr("Inbox").into(),
                    editor.project_id.is_none(),
                    cx,
                )
                .on_press(cx.listener(|this, _, _, cx| {
                    if let Some(editor) = &mut this.reminders.editor {
                        editor.project_id = None;
                        editor.section_id = None;
                    }
                    cx.notify();
                })),
            );
        for project in projects.into_iter().filter(|project| !project.archived) {
            let pid = project.id;
            project_row = project_row.child(
                chip(
                    ("reminder-project", pid as u64).into(),
                    project.name.clone(),
                    editor.project_id == Some(pid),
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &mut this.reminders.editor {
                        if editor.project_id != Some(pid) {
                            editor.section_id = None;
                        }
                        editor.project_id = Some(pid);
                    }
                    cx.notify();
                })),
            );
        }
        let section_row = (!sections.is_empty()).then(|| {
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(div().w(px(76.0)).child(style::text(
                    "Section",
                    TextRole::SettingsRowHelper,
                    cx,
                )))
                .child(
                    chip(
                        "reminder-section-none".into(),
                        tr("None").into(),
                        editor.section_id.is_none(),
                        cx,
                    )
                    .on_press(cx.listener(|this, _, _, cx| {
                        if let Some(editor) = &mut this.reminders.editor {
                            editor.section_id = None;
                        }
                        cx.notify();
                    })),
                );
            for section in &sections {
                let sid = section.id;
                row = row.child(
                    chip(
                        ("reminder-section", sid as u64).into(),
                        section.name.clone(),
                        editor.section_id == Some(sid),
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        if let Some(editor) = &mut this.reminders.editor {
                            editor.section_id = Some(sid);
                        }
                        cx.notify();
                    })),
                );
            }
            row
        });

        Some(
            reach::dialog("reminder-dialog", "Reminder")
                .bg(hsla(0.0, 0.0, 0.0, 0.34))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(60.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.cancel_reminder_editor(cx)),
                )
                .child(
                    div()
                        .id("reminder-editor")
                        .key_context("Editor")
                        .max_h(relative(0.88))
                        .w(px(560.0))
                        .max_w(relative(0.94))
                        .rounded(px(palette.radii.modal))
                        .shadow_2xl()
                        .bg(style::color(palette.colors.card))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .p(px(22.0))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().flex_none().child(style::text(
                            "Reminder",
                            TextRole::ListHeaderTitle,
                            cx,
                        )))
                        .child(
                            div()
                                .id("reminder-editor-fields")
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_3()
                                        .child(field("Title", &editor.title, cx))
                                        .child(field("Due", &editor.due, cx))
                                        .child(field("Starts", &editor.start, cx))
                                        .child(field("Time zone", &editor.zone, cx))
                                        .child(field("Repeat", &editor.repeat, cx))
                                        .child(field("Deadline", &editor.deadline, cx))
                                        .child(field("Duration", &editor.duration, cx))
                                        .child(priority_row)
                                        .child(project_row)
                                        .when_some(section_row, |this, row| this.child(row))
                                        .child(field("Labels", &editor.labels, cx))
                                        .child(field("Alerts", &editor.alerts, cx))
                                        .child(
                                            div()
                                                .flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    chip(
                                                        "reminder-default-alert".into(),
                                                        tr("Alert at due time").into(),
                                                        !editor.mute_default_alert,
                                                        cx,
                                                    )
                                                    .on_press(cx.listener(|this, _, _, cx| {
                                                        if let Some(editor) =
                                                            &mut this.reminders.editor
                                                        {
                                                            editor.mute_default_alert =
                                                                !editor.mute_default_alert;
                                                            cx.notify();
                                                        }
                                                    })),
                                                )
                                                .child(style::text(
                                                    "Date-only relative alerts count from 9am.",
                                                    TextRole::SidebarCount,
                                                    cx,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .h(px(110.0))
                                                .p_2()
                                                .rounded(px(palette.radii.button))
                                                .border_1()
                                                .border_color(style::color(
                                                    palette.colors.border_soft,
                                                ))
                                                .child(
                                                    reach::text_area(&editor.notes)
                                                        .size_full()
                                                        .text_size(px(14.0)),
                                                ),
                                        )
                                        .when(!note_links.is_empty(), |this| {
                                            this.child(div().flex().flex_wrap().gap_1().children(
                                                note_links.into_iter().enumerate().map(
                                                    |(index, link)| {
                                                        let open = link.clone();
                                                        chip(
                                                            ("reminder-link", index).into(),
                                                            link,
                                                            false,
                                                            cx,
                                                        )
                                                        .on_press(move |_, _, cx| {
                                                            cx.open_url(&open)
                                                        })
                                                    },
                                                ),
                                            ))
                                        })
                                        .when_some(editor.error.clone(), |this, error| {
                                            this.child(
                                                div()
                                                    .text_color(style::color(palette.colors.danger))
                                                    .child(style::text(
                                                        error,
                                                        TextRole::SettingsRowHelper,
                                                        cx,
                                                    )),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    chip("reminder-delete".into(), tr("Delete").into(), false, cx)
                                        .text_color(style::color(palette.colors.danger))
                                        .on_press(cx.listener(move |this, _, _, cx| {
                                            this.delete_reminder(id, cx)
                                        })),
                                )
                                .when(message, |this| {
                                    let reminder = original.clone();
                                    this.child(
                                        chip(
                                            "reminder-open-message".into(),
                                            tr("✉ Open message").into(),
                                            false,
                                            cx,
                                        )
                                        .on_press(
                                            cx.listener(move |this, _, _, cx| {
                                                this.reminders.editor = None;
                                                this.open_reminder_message(&reminder, cx)
                                            }),
                                        ),
                                    )
                                })
                                .when(original.event_id.is_some(), |this| {
                                    let reminder = original.clone();
                                    this.child(
                                        chip(
                                            "reminder-open-event".into(),
                                            tr("Open event").into(),
                                            false,
                                            cx,
                                        )
                                        .on_press(
                                            cx.listener(move |this, _, window, cx| {
                                                this.open_reminder_event(&reminder, window, cx)
                                            }),
                                        ),
                                    )
                                })
                                .child(div().flex_1())
                                .child(
                                    chip("reminder-cancel".into(), tr("Cancel").into(), false, cx)
                                        .on_press(cx.listener(|this, _, _, cx| {
                                            this.cancel_reminder_editor(cx)
                                        })),
                                )
                                .child(
                                    div()
                                        .id("reminder-save")
                                        .h(px(30.0))
                                        .px_3()
                                        .flex()
                                        .items_center()
                                        .rounded(px(palette.radii.button))
                                        .bg(style::color(palette.colors.accent_fill))
                                        .cursor_pointer()
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.save_reminder_editor(window, cx)
                                        }))
                                        .child(style::text(
                                            "Save",
                                            TextRole::CalendarButtonLabelFilled,
                                            cx,
                                        )),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn confirm_sheet(
        &self,
        id: i64,
        title: String,
        open: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        reach::dialog("complete-dialog", "Complete the reminder")
            .bg(hsla(0.0, 0.0, 0.0, 0.34))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(120.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.cancel_reminder_editor(cx)),
            )
            .child(
                div()
                    .w(px(420.0))
                    .rounded(px(palette.radii.modal))
                    .shadow_2xl()
                    .bg(style::color(palette.colors.card))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .p(px(22.0))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(style::text(
                        trn!(
                            open,
                            "Complete “{title}” and its {count} open sub-reminder?",
                            "Complete “{title}” and its {count} open sub-reminders?",
                            title = title
                        ),
                        TextRole::ListHeaderTitle,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(self.header_button(
                                "reminder-confirm-cancel",
                                "Cancel",
                                cx.listener(|this, _, _, cx| this.cancel_reminder_editor(cx)),
                                cx,
                            ))
                            .child(self.header_button(
                                "reminder-parent-only",
                                "Only parent",
                                cx.listener(move |this, _, _, cx| {
                                    this.reminders.confirm = None;
                                    if let Some(reminder) = this.find_reminder(id).cloned() {
                                        this.complete_now(reminder, false, cx);
                                    }
                                    cx.notify();
                                }),
                                cx,
                            ))
                            .child(
                                div()
                                    .id("reminder-confirm")
                                    .h(px(30.0))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .bg(style::color(palette.colors.accent_fill))
                                    .cursor_pointer()
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.reminders.confirm = None;
                                        if let Some(reminder) = this.find_reminder(id).cloned() {
                                            this.complete_now(reminder, true, cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(style::text(
                                        "Complete all",
                                        TextRole::CalendarButtonLabelFilled,
                                        cx,
                                    )),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub fn reminder_undo(&self) -> Option<(Instant, String)> {
        self.reminders
            .undo
            .as_ref()
            .map(|undo| (undo.at, undo.label.clone()))
    }

    pub(super) fn reminder_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let undo = self.reminders.undo.as_ref()?;
        let palette = style::palette(cx);
        Some(
            div()
                .absolute()
                .bottom(px(16.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_4()
                        .py_2()
                        .rounded(px(palette.radii.card))
                        .bg(style::color(palette.colors.ink))
                        .text_color(style::color(palette.colors.canvas))
                        .text_size(px(12.0))
                        .child(undo.label.clone())
                        .child(
                            div()
                                .id("reminder-undo")
                                .text_color(style::color(palette.colors.accent))
                                .cursor_pointer()
                                .on_press(cx.listener(|this, _, _, cx| this.undo_reminders(cx)))
                                .child(spoken("Undo")),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectAction {
    Archive,
    Restore,
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use super::{Row, build_rows, links, matches_filter};
    use chrono::NaiveDate;
    use snail_core::reminders::Due;
    use snail_core::store::{Reminder, ReminderList, Section};

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
    }

    fn reminder(id: i64, order: i64) -> Reminder {
        Reminder {
            id,
            title: format!("r{id}"),
            notes: None,
            project_id: None,
            section_id: None,
            parent_id: None,
            sort_order: order,
            priority: 4,
            due: None,
            start: None,
            duration_minutes: None,
            deadline: None,
            repeat: None,
            alerts: Vec::new(),
            absolute_alerts: Vec::new(),
            mute_default_alert: false,
            recurrence: Default::default(),
            collapsed: false,
            completed_at: None,
            created_at: 0,
            message_id: None,
            message_key: None,
            event_id: None,
            event_occurrence_start: None,
            labels: Vec::new(),
        }
    }

    #[test]
    fn priorities_and_labels_filter_together() {
        let mut item = reminder(1, 1);
        item.priority = 2;
        item.labels = vec!["Admin".into(), "Calls".into()];
        assert!(matches_filter(&item, Some(2), Some("admin")));
        assert!(!matches_filter(&item, Some(4), Some("admin")));
        assert!(!matches_filter(&item, Some(2), Some("personal")));
        assert!(matches_filter(&item, None, Some("Calls")));
    }

    fn ids(rows: &[Row], items: &[Reminder]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Header { label, .. } => format!("[{label}]"),
                Row::Item { index, depth } => {
                    format!("{}{}", "  ".repeat(*depth as usize), items[*index].id)
                }
            })
            .collect()
    }

    #[test]
    fn sub_reminders_sit_under_their_parent_and_sections_group() {
        let mut items = vec![
            reminder(1, 1),
            reminder(2, 2),
            reminder(3, 3),
            reminder(4, 4),
        ];
        items[1].parent_id = Some(1);
        items[2].section_id = Some(9);
        items[3].completed_at = Some(5);
        let sections = vec![Section {
            id: 9,
            project_id: 7,
            name: "Later".into(),
            sort_order: 1,
        }];
        let rows = build_rows(&ReminderList::Project(7), &items, &sections, date(4));
        assert_eq!(
            ids(&rows, &items),
            vec!["1", "  2", "[Later]", "3", "[Done today]", "4"]
        );
        // Collapsed parents hide their children.
        items[0].collapsed = true;
        let rows = build_rows(&ReminderList::Project(7), &items, &sections, date(4));
        assert_eq!(
            ids(&rows, &items),
            vec!["1", "[Later]", "3", "[Done today]", "4"]
        );
    }

    #[test]
    fn today_puts_overdue_first_then_by_time_and_priority() {
        let mut items = vec![
            reminder(1, 1),
            reminder(2, 2),
            reminder(3, 3),
            reminder(4, 4),
        ];
        items[0].due = Some(Due::on(date(4)));
        items[1].due = Some(Due::at(date(4), 9 * 60));
        items[2].due = Some(Due::on(date(2)));
        items[2].parent_id = Some(1);
        items[0].collapsed = true;
        items[3].due = Some(Due::on(date(4)));
        items[3].priority = 1;
        let rows = build_rows(&ReminderList::Today(date(4)), &items, &[], date(4));
        assert_eq!(
            ids(&rows, &items),
            vec!["[Overdue]", "3", "[Today]", "2", "4", "1"]
        );
    }

    #[test]
    fn upcoming_keyboard_order_follows_each_reminders_schedule() {
        let mut items = vec![reminder(1, 1), reminder(2, 2), reminder(3, 3)];
        items[0].due = Some(Due::on(date(12)));
        items[0].collapsed = true;
        items[1].parent_id = Some(1);
        items[1].due = Some(Due::at(date(6), 900));
        items[2].due = Some(Due::at(date(6), 600));
        let rows = build_rows(
            &ReminderList::Upcoming(date(5), date(20)),
            &items,
            &[],
            date(4),
        );
        assert_eq!(ids(&rows, &items), vec!["3", "2", "1"]);
    }

    #[test]
    fn notes_links_are_found() {
        assert_eq!(
            links("See https://example.com/a, and (http://b.org).\nNot ftp://x"),
            vec![
                "https://example.com/a".to_string(),
                "http://b.org".to_string()
            ]
        );
    }
}
