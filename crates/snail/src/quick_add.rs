//! Quick add (backlog-calendar C3.3): a small field over any workspace that turns a line of
//! plain English into a reminder. `Ctrl/Cmd+Shift+T` opens it anywhere and `R` in Calendar.
//! `Shift+N` in Calendar opens it for an event instead (C2.3): "Lunch with Sam fri 12:30 for 1h
//! at Dishoom" goes on the default calendar.
//!
//! Each part the parser recognises is highlighted under the field as it is typed. `Tab` accepts
//! the project or label suggested for the `#` or `@` word under the cursor; `Backspace` right
//! after a highlighted part turns it back into plain text; `Enter` saves and keeps the field open
//! for the next one; `Esc` closes it.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::spoken;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::ops::Range;
use std::sync::Arc;

use anyhow::Result;
use chrono::{Local, NaiveDate};
use gpui_kit::component::input::{IndentInline, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::calendar::EventEditScope;
use snail_core::quickadd::{self, Mode, Part, QuickAdd};
use snail_core::reminders::Due;
use snail_core::store::{NewReminder, Project, ReminderKind, ReminderSnapshot, Store};
use snail_ui::text::TextRole;

use crate::calendar_model::{CalendarModel, EventDraft};
use crate::style;

/// What a quick add starts with: text, and where the reminder goes or what it links to.
#[derive(Clone, Debug, Default)]
pub struct QuickAddContext {
    pub prefill: String,
    /// The linked reminder already exists. Update it rather than adding a second copy.
    pub existing_reminder: Option<i64>,
    /// The initial subject/event title is literal, even if it reads like quick-add syntax.
    pub source_title: Option<String>,
    pub timezone: Option<String>,
    /// The list it was opened from (C3.2: otherwise the Inbox).
    pub project_id: Option<i64>,
    /// A due date to use when the text names none: today in the Today list, after the event for
    /// a follow-up (C3.10).
    pub due: Option<Due>,
    /// From Mail (C3.9): the message row and its Message-ID.
    pub message_id: Option<i64>,
    pub message_key: Option<String>,
    /// From an event (C3.10).
    pub event_id: Option<i64>,
    pub event_occurrence_start: Option<i64>,
    /// "✉ Invoice 2041" or "Follow-up to Standup", shown while the link is attached.
    pub link_label: Option<String>,
    /// Make an event rather than a reminder (C2.3).
    pub event: Option<EventQuickAdd>,
}

/// Where a quick-added event goes and what it starts with (C2.3).
#[derive(Clone, Debug)]
pub struct EventQuickAdd {
    pub calendar_id: i64,
    pub calendar_name: String,
    pub timezone: String,
    /// The day on show, for text that names no date.
    pub date: NaiveDate,
    pub default_minutes: u32,
    pub timed_alerts: Vec<ReminderKind>,
    pub all_day_alerts: Vec<ReminderKind>,
}

/// A reminder was saved; the shell reloads the calendar.
pub struct QuickAddSaved(pub Option<ReminderSnapshot>);

pub struct QuickAddPanel {
    focus: FocusHandle,
    store: Arc<Store>,
    /// For events (C2.3).
    calendar: CalendarModel,
    input: Entity<InputState>,
    context: QuickAddContext,
    /// Exactly which occurrences were made literal, tracked through edits around them.
    literal: Vec<Range<usize>>,
    previous_text: String,
    parsed: QuickAdd,
    projects: Vec<Project>,
    labels: Vec<String>,
    /// The suggestion `Tab` would accept, if any.
    suggestions: Vec<String>,
    saved: Option<String>,
    error: Option<String>,
    saving: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for QuickAddPanel {}
impl EventEmitter<QuickAddSaved> for QuickAddPanel {}

impl Focusable for QuickAddPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QuickAddPanel {
    pub fn new(
        store: Arc<Store>,
        calendar: CalendarModel,
        context: QuickAddContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = if context.event.is_some() {
            "Lunch with Sam fri 12:30 for 1h at Dishoom"
        } else {
            "Expense report tomorrow 4pm #Work p2 @admin"
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(context.prefill.clone())
        });
        let subscriptions = vec![cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.reparse(cx),
                InputEvent::PressEnter { .. } => this.save(window, cx),
                _ => {}
            },
        )];
        input.update(cx, |state, cx| {
            state.focus(window, cx);
            let end = state.value().len();
            state.set_selected_range(end..end, cx);
        });
        let (projects, labels) = lists(&store);
        let mut this = Self {
            focus: cx.focus_handle(),
            store,
            calendar,
            input,
            context,
            literal: Vec::new(),
            previous_text: String::new(),
            parsed: QuickAdd::default(),
            projects,
            labels,
            suggestions: Vec::new(),
            saved: None,
            error: None,
            saving: false,
            _subscriptions: subscriptions,
        };
        this.reparse(cx);
        this
    }

    pub fn input_focus(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    fn today(&self) -> NaiveDate {
        self.context
            .event
            .as_ref()
            .map(|target| target.timezone.as_str())
            .or(self.context.timezone.as_deref())
            .and_then(|zone| zone.parse::<chrono_tz::Tz>().ok())
            .map_or_else(
                || Local::now().date_naive(),
                |zone| chrono::Utc::now().with_timezone(&zone).date_naive(),
            )
    }

    /// The byte ranges of the parts kept as text, in the current text.
    fn literal_ranges(&self, text: &str) -> Vec<Range<usize>> {
        let mut ranges: Vec<Range<usize>> = Vec::new();
        if let Some(title) = self.context.source_title.as_deref()
            && text
                .strip_prefix(title)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            ranges.push(0..title.len());
        }
        ranges.extend(self.literal.iter().cloned());
        ranges
    }

    fn reparse(&mut self, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let state = self.input.read(cx);
            (state.value().to_string(), state.cursor())
        };
        track_literal_spans(&self.previous_text, &text, &mut self.literal);
        self.previous_text.clone_from(&text);
        let literal = self.literal_ranges(&text);
        let mode = if self.context.event.is_some() {
            Mode::Event
        } else {
            Mode::Reminder
        };
        self.parsed = quickadd::parse(&text, self.today(), mode, &literal);
        self.suggestions = match quickadd::tag_at(&text, cursor) {
            Some((part, range, typed))
                if !literal
                    .iter()
                    .any(|span| span.start < range.end && range.start < span.end) =>
            {
                let typed = typed.to_lowercase();
                let names: Vec<String> = match part {
                    Part::Project => self.projects.iter().map(|p| tag_name(&p.name)).collect(),
                    _ => self.labels.clone(),
                };
                names
                    .into_iter()
                    .filter(|name| {
                        let lower = name.to_lowercase();
                        lower.starts_with(&typed) && lower != typed
                    })
                    .take(5)
                    .collect()
            }
            _ => Vec::new(),
        };
        if !text.is_empty() {
            self.error = None;
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let plain = !keystroke.modifiers.control
            && !keystroke.modifiers.platform
            && !keystroke.modifiers.alt;
        match keystroke.key.as_str() {
            "backspace" if plain => {
                let (cursor, selected) = {
                    let state = self.input.read(cx);
                    (state.cursor(), !state.selected_range().is_empty())
                };
                if selected {
                    return;
                }
                if let Some(span) = self
                    .parsed
                    .spans
                    .iter()
                    .find(|span| span.range.start < cursor && cursor <= span.range.end)
                {
                    self.literal.push(span.range.clone());
                    self.reparse(cx);
                    cx.stop_propagation();
                }
            }
            _ => {}
        }
    }

    fn accept_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.suggestions.first().cloned() else {
            return;
        };
        let (text, cursor) = {
            let state = self.input.read(cx);
            (state.value().to_string(), state.cursor())
        };
        let Some((part, range, _)) = quickadd::tag_at(&text, cursor) else {
            return;
        };
        let sigil = if part == Part::Project { '#' } else { '@' };
        let replacement = format!("{sigil}{name} ");
        let after = text[range.end..].trim_start();
        let next = format!("{}{replacement}{after}", &text[..range.start]);
        let at = range.start + replacement.len();
        self.input.update(cx, |state, cx| {
            state.set_value(next, window, cx);
            state.set_selected_range(at..at, cx);
        });
        self.reparse(cx);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let parsed = self.parsed.clone();
        if parsed.title.trim().is_empty() {
            self.error = Some(if self.context.event.is_some() {
                tr("Type the event first.").into()
            } else {
                tr("Type what to remember first.").into()
            });
            cx.notify();
            return;
        }
        let context = self.context.clone();
        let today = self.today();
        let store = self.store.clone();
        let calendar = self.calendar.clone();
        self.saving = true;
        let task = cx.background_executor().spawn_guarded(async move {
            let now = Local::now().timestamp();
            match &context.event {
                Some(target) => {
                    save_event(&calendar, &parsed, target, today, now).map(|label| (label, None))
                }
                None => save(&store, &parsed, &context, now),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Ok((summary, before)) => {
                        this.saved = Some(summary);
                        this.error = None;
                        this.literal.clear();
                        // Links and defaults were for the first one only.
                        this.context = QuickAddContext {
                            project_id: this.context.project_id,
                            timezone: this.context.timezone.clone(),
                            event: this.context.event.clone(),
                            ..Default::default()
                        };
                        this.input
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        (this.projects, this.labels) = lists(&this.store);
                        this.reparse(cx);
                        cx.emit(QuickAddSaved(before));
                    }
                    Err(error) => this.error = Some(words::error_text(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let text = self.input.read(cx).value().to_string();
        let highlights: Vec<(Range<usize>, HighlightStyle)> = self
            .parsed
            .spans
            .iter()
            .map(|span| {
                let (ink, tint) = part_colors(span.part, palette);
                (
                    span.range.clone(),
                    HighlightStyle {
                        color: Some(ink),
                        background_color: Some(tint),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut chips: Vec<(Part, String)> = Vec::new();
        if let Some(target) = &self.context.event {
            chips = event_chips(&self.parsed, target, self.today());
        } else if let Some(date) = self.parsed.date {
            let due = Due {
                date,
                minute: self.parsed.minute,
                tz: None,
            };
            chips.push((Part::Date, due_label(&due, self.today())));
        } else if let Some(due) = &self.context.due {
            chips.push((Part::Date, due_label(due, self.today())));
        }
        // An event shows these in its own chips.
        if self.context.event.is_none()
            && let Some(repeat) = &self.parsed.repeat
        {
            chips.push((
                Part::Repeat,
                format!(
                    "↻ {}",
                    quickadd::describe_repeat(repeat).unwrap_or_else(|| repeat.rrule.clone())
                ),
            ));
        }
        // An event shows these in its own chips.
        if self.context.event.is_none()
            && let Some(minutes) = self.parsed.duration_minutes
        {
            chips.push((Part::Duration, format!("⏱ {}", duration_label(minutes))));
        }
        // An event shows these in its own chips.
        if self.context.event.is_none()
            && let Some(deadline) = self.parsed.deadline
        {
            chips.push((
                Part::Deadline,
                format!("⚑ {}", date_label(deadline, self.today())),
            ));
        }
        let project = match &self.parsed.project {
            _ if self.context.event.is_some() => None,
            Some(name) => {
                let known = project_named(&self.projects, name).is_some();
                Some(if known {
                    format!("# {}", name.replace('_', " "))
                } else {
                    tr!("# {name} (new)", name = name.replace('_', " "))
                })
            }
            None => self
                .context
                .project_id
                .and_then(|id| self.projects.iter().find(|project| project.id == id))
                .map(|project| format!("# {}", project.name)),
        };
        if self.context.event.is_none() {
            chips.push((Part::Project, project.unwrap_or_else(|| tr("Inbox").into())));
        }
        for label in &self.parsed.labels {
            chips.push((Part::Label, format!("@{label}")));
        }
        if let Some(priority) = self.parsed.priority {
            chips.push((Part::Priority, format!("p{priority}")));
        }
        if let Some(link) = &self.context.link_label {
            chips.push((Part::Location, link.clone()));
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .when(!text.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(px(13.0))
                        .text_color(style::color(palette.colors.secondary))
                        .child(StyledText::new(text.clone()).with_highlights(highlights)),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(style::color(palette.colors.ink))
                            .mr_1()
                            .child(if self.parsed.title.is_empty() {
                                tr("Untitled").to_string()
                            } else {
                                self.parsed.title.clone()
                            }),
                    )
                    .children(chips.into_iter().map(|(part, label)| {
                        let (ink, tint) = part_colors(part, palette);
                        div()
                            .px_2()
                            .rounded(px(palette.radii.button))
                            .bg(tint)
                            .text_color(ink)
                            .text_size(px(12.0))
                            .child(spoken(label))
                    })),
            )
            .into_any_element()
    }
}

/// Follow a single text edit (including a selection replacement) without transferring a
/// literal marker to another identical token. Overwriting the marked text makes it parseable again.
fn track_literal_spans(old: &str, new: &str, spans: &mut Vec<Range<usize>>) {
    if old == new || spans.is_empty() {
        return;
    }
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let suffix: usize = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let old_tail = old.len() - suffix;
    let new_tail = new.len() - suffix;
    spans.retain_mut(|span| {
        if span.end <= prefix {
            return true;
        }
        if span.start >= old_tail {
            span.start = new_tail + span.start - old_tail;
            span.end = new_tail + span.end - old_tail;
            return true;
        }
        false
    });
}

impl Render for QuickAddPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let palette = style::palette(cx);
        let title = if self.context.event.is_some() {
            "Add an event"
        } else {
            "Add a reminder"
        };
        let hint = if self.suggestions.is_empty() {
            "Enter adds · Esc closes · Backspace after a highlighted part keeps it as text"
        } else {
            "Tab completes · Enter adds · Esc closes"
        };
        reach::dialog("quick-add-dialog", title)
            .bg(rgba(0x11182742))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(90.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(DismissEvent)),
            )
            .child(
                div()
                    .id("quick-add")
                    .key_context("QuickAdd")
                    .track_focus(&self.focus)
                    // Tab in a line to type in arrives as this action, never as a key.
                    .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                        if !this.suggestions.is_empty() {
                            this.accept_suggestion(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .capture_key_down(
                        cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)),
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .w(px(600.0))
                    .max_w(relative(0.94))
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .rounded(px(palette.radii.modal))
                    .border_1()
                    .border_color(style::color(palette.colors.border_strong))
                    .bg(style::color(palette.colors.card))
                    .shadow_lg()
                    .child(style::text(title, TextRole::ListHeaderTitle, cx))
                    .child(
                        div()
                            .h(px(36.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(px(palette.radii.button))
                            .border_1()
                            .border_color(style::color(palette.colors.accent))
                            .child(
                                div()
                                    .flex_1()
                                    .child(reach::field(&self.input).named("Quick add")),
                            ),
                    )
                    .when(!self.suggestions.is_empty(), |this| {
                        this.child(div().flex().gap_1().children(
                            self.suggestions.iter().enumerate().map(|(index, name)| {
                                div()
                                    .px_2()
                                    .rounded(px(palette.radii.button))
                                    .border_1()
                                    .border_color(style::color(if index == 0 {
                                        palette.colors.accent
                                    } else {
                                        palette.colors.border_soft
                                    }))
                                    .text_size(px(12.0))
                                    .child(name.replace('_', " "))
                            }),
                        ))
                    })
                    .child(self.preview(cx))
                    .when_some(self.error.clone(), |this, error| {
                        this.child(
                            div()
                                .text_color(style::color(palette.colors.danger))
                                .child(style::text(error, TextRole::SettingsRowHelper, cx)),
                        )
                    })
                    .when_some(self.saved.clone(), |this, saved| {
                        this.child(
                            div()
                                .text_color(style::color(palette.colors.ok))
                                .child(style::text(saved, TextRole::SettingsRowHelper, cx)),
                        )
                    })
                    .child(style::text(hint, TextRole::SidebarCount, cx)),
            )
    }
}

/// The event quick add would make (C2.3): on the day typed, else the day on show; at the time
/// typed for the length typed (else the default length), else all day; repeating from the first
/// matching day.
pub fn event_draft(
    parsed: &QuickAdd,
    target: &EventQuickAdd,
    today: NaiveDate,
) -> Result<EventDraft> {
    use chrono::TimeZone as _;
    let all_day = parsed.minute.is_none();
    let zone: chrono_tz::Tz = if all_day {
        chrono_tz::UTC
    } else {
        target
            .timezone
            .parse()
            .map_err(|_| anyhow::anyhow!("“{}” is not a time zone", target.timezone))?
    };
    let mut date = parsed.date.unwrap_or(target.date);
    let rrule = parsed.repeat.as_ref().map(|repeat| repeat.rrule.clone());
    if parsed.date.is_none()
        && let Some(rule) = &rrule
        && let Some(first) = snail_core::reminders::first_due_date(rule, today.max(target.date))?
    {
        date = first;
    }
    let start = match parsed.minute {
        Some(minute) => date.and_hms_opt(u32::from(minute / 60), u32::from(minute % 60), 0),
        None => date.and_hms_opt(0, 0, 0),
    }
    .ok_or_else(|| anyhow::anyhow!("that time does not exist"))?;
    let start = zone
        .from_local_datetime(&start)
        .earliest()
        .ok_or_else(|| anyhow::anyhow!("that time does not exist in {}", target.timezone))?;
    let end = if all_day {
        let next = (date + chrono::Days::new(1))
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists");
        zone.from_local_datetime(&next)
            .earliest()
            .unwrap_or(start + chrono::Duration::days(1))
    } else {
        start
            + chrono::Duration::minutes(i64::from(
                parsed
                    .duration_minutes
                    .unwrap_or(target.default_minutes)
                    .max(5),
            ))
    };
    Ok(EventDraft {
        event_id: None,
        occurrence_start_utc: None,
        calendar_id: target.calendar_id,
        title: parsed.title.trim().to_string(),
        location: parsed.location.clone().unwrap_or_default(),
        notes: String::new(),
        start_utc: start.timestamp(),
        end_utc: end.timestamp(),
        all_day,
        timezone: target.timezone.clone(),
        rrule,
        reminders: if all_day {
            target.all_day_alerts.clone()
        } else {
            target.timed_alerts.clone()
        },
        attendees: Vec::new(),
        scope: EventEditScope::All,
    })
}

/// Save a quick-added event. Returns `Added "Lunch with Sam" to Personal · Fri 12:30`.
fn save_event(
    calendar: &CalendarModel,
    parsed: &QuickAdd,
    target: &EventQuickAdd,
    today: NaiveDate,
    now: i64,
) -> Result<String> {
    let draft = event_draft(parsed, target, today)?;
    calendar.save_event(&draft, now)?;
    let when = event_chips(parsed, target, today)
        .into_iter()
        .find(|(part, _)| *part == Part::Date)
        .map(|(_, label)| format!(" · {label}"))
        .unwrap_or_default();
    Ok(tr!(
        "Added “{title}” to {calendar}{when}",
        title = draft.title,
        calendar = target.calendar_name,
        when = when
    ))
}

/// The preview under the field for an event: when, how long, where, how often, and which
/// calendar.
fn event_chips(parsed: &QuickAdd, target: &EventQuickAdd, today: NaiveDate) -> Vec<(Part, String)> {
    let mut chips = Vec::new();
    let Ok(draft) = event_draft(parsed, target, today) else {
        return chips;
    };
    let zone = if draft.all_day {
        chrono_tz::UTC
    } else {
        target.timezone.parse().unwrap_or(chrono_tz::UTC)
    };
    let start =
        chrono::DateTime::from_timestamp(draft.start_utc, 0).map(|at| at.with_timezone(&zone));
    if let Some(start) = start {
        let day = date_label(start.date_naive(), today);
        chips.push((
            Part::Date,
            if draft.all_day {
                tr!("{day} · all day", day = day)
            } else {
                let end = chrono::DateTime::from_timestamp(draft.end_utc, 0)
                    .map(|at| at.with_timezone(&zone).format("%H:%M").to_string())
                    .unwrap_or_default();
                format!("{day} {} → {end}", start.format("%H:%M"))
            },
        ));
    }
    if let Some(repeat) = &parsed.repeat {
        chips.push((
            Part::Repeat,
            format!(
                "↻ {}",
                quickadd::describe_repeat(repeat).unwrap_or_else(|| repeat.rrule.clone())
            ),
        ));
    }
    if let Some(location) = &parsed.location {
        chips.push((Part::Location, tr!("at {place}", place = location)));
    }
    chips.push((Part::Project, target.calendar_name.clone()));
    chips
}

/// Save what quick add parsed. A `#project` that does not exist yet is made (C3.4). Returns a
/// line for the panel: `Added "Expense report" to Work · Tomorrow 16:00`.
pub fn save(
    store: &Store,
    parsed: &QuickAdd,
    context: &QuickAddContext,
    now: i64,
) -> Result<(String, Option<ReminderSnapshot>)> {
    let (project_id, project_name) = match &parsed.project {
        Some(name) => {
            let projects = store.projects(false)?;
            match project_named(&projects, name) {
                Some(project) => (Some(project.id), project.name.clone()),
                None => {
                    let name = name.replace('_', " ");
                    (Some(store.insert_project(&name, None, None, now)?), name)
                }
            }
        }
        None => match context.project_id {
            Some(id) => (
                Some(id),
                store
                    .projects(true)?
                    .into_iter()
                    .find(|project| project.id == id)
                    .map(|project| project.name)
                    .unwrap_or_else(|| tr("Inbox").into()),
            ),
            None => (None, tr("Inbox").into()),
        },
    };
    let mut due = parsed.due().or_else(|| context.due.clone());
    if let Some(due) = &mut due
        && due.minute.is_some()
        && due.tz.is_none()
    {
        due.tz.clone_from(&context.timezone);
    }
    let new = NewReminder {
        title: parsed.title.clone(),
        project_id,
        priority: parsed.priority,
        due: due.clone(),
        duration_minutes: parsed.duration_minutes,
        deadline: parsed.deadline,
        repeat: parsed.repeat.clone(),
        labels: parsed.labels.clone(),
        message_id: context.message_id,
        message_key: context.message_key.clone(),
        event_id: context.event_id,
        event_occurrence_start: context.event_occurrence_start,
        ..Default::default()
    };
    let before = if let Some(id) = context.existing_reminder {
        let snapshot = store.reminder_snapshot(&[id])?;
        let mut item = snapshot
            .reminders
            .iter()
            .find(|item| item.id == id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("That reminder has been removed."))?;
        item.title = new.title.clone();
        if parsed.project.is_some() {
            item.project_id = new.project_id;
            item.section_id = None;
        }
        if let Some(priority) = new.priority {
            item.priority = priority;
        }
        if due.is_some() {
            item.due = due.clone();
        }
        if new.duration_minutes.is_some() {
            item.duration_minutes = new.duration_minutes;
        }
        if new.deadline.is_some() {
            item.deadline = new.deadline;
        }
        if new.repeat.is_some() {
            item.repeat = new.repeat;
        }
        if !new.labels.is_empty() {
            item.labels = new.labels;
        }
        store.update_reminder(&item)?;
        Some(snapshot)
    } else {
        store.insert_reminder(&new, now)?;
        None
    };
    let when = due
        .map(|due| format!(" · {}", due_label(&due, Local::now().date_naive())))
        .unwrap_or_default();
    let line = if before.is_some() {
        tr!(
            "Updated “{title}” in {project}{when}",
            title = new.title,
            project = project_name,
            when = when
        )
    } else {
        tr!(
            "Added “{title}” to {project}{when}",
            title = new.title,
            project = project_name,
            when = when
        )
    };
    Ok((line, before))
}

fn lists(store: &Store) -> (Vec<Project>, Vec<String>) {
    let projects = store.projects(false).unwrap_or_default();
    let labels = store
        .reminder_labels()
        .unwrap_or_default()
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    (projects, labels)
}

/// A project's name as a `#tag`: spaces become underscores.
fn tag_name(name: &str) -> String {
    name.replace(' ', "_")
}

fn project_named<'a>(projects: &'a [Project], name: &str) -> Option<&'a Project> {
    let wanted = name.replace('_', " ");
    projects
        .iter()
        .find(|project| project.name.eq_ignore_ascii_case(&wanted))
}

fn part_colors(part: Part, palette: &snail_ui::theme::Theme) -> (Hsla, Hsla) {
    let colors = &palette.colors;
    let (ink, tint) = match part {
        Part::Date | Part::Time | Part::Repeat => (colors.accent_text, colors.accent_tint),
        Part::Duration => (colors.ink, colors.personal_tint),
        Part::Deadline | Part::Priority => (colors.danger, colors.birthdays_tint),
        Part::Project => (colors.ink, colors.work_tint),
        Part::Label => (colors.ink, colors.home_tint),
        Part::Location => (colors.ink, colors.classes_tint),
    };
    (style::color(ink), style::color(tint))
}

/// "Today", "Tomorrow", "Yesterday", "Mon" within the week ahead, else "7 Dec" (and the year
/// when it is not this one).
pub fn date_label(date: NaiveDate, today: NaiveDate) -> String {
    let days = (date - today).num_days();
    match days {
        0 => tr("Today").into(),
        1 => tr("Tomorrow").into(),
        -1 => tr("Yesterday").into(),
        2..=6 => words::date(&date, "%a"),
        _ if date.format("%Y").to_string() == today.format("%Y").to_string() => {
            words::date(&date, "%-d %b")
        }
        _ => words::date(&date, "%-d %b %Y"),
    }
}

pub fn due_label(due: &Due, today: NaiveDate) -> String {
    let date = date_label(due.date, today);
    match due.minute {
        Some(minute) => format!("{date} {:02}:{:02}", minute / 60, minute % 60),
        None => date,
    }
}

pub fn duration_label(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h{minutes:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EventQuickAdd, QuickAddContext, date_label, duration_label, event_draft, save,
        track_literal_spans,
    };
    use chrono::NaiveDate;
    use snail_core::quickadd::{Mode, parse};
    use snail_core::reminders::Due;
    use snail_core::store::{NewReminder, ReminderKind, ReminderList, Store};

    #[test]
    fn events_come_from_one_line() {
        // A Thursday: "fri" is tomorrow (on a Friday it would mean next week's).
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let target = EventQuickAdd {
            calendar_id: 7,
            calendar_name: "Personal".into(),
            timezone: "Europe/London".into(),
            date: today,
            default_minutes: 30,
            timed_alerts: vec![ReminderKind::MinutesBefore(10)],
            all_day_alerts: Vec::new(),
        };
        let parsed = parse(
            "Lunch with Sam fri 12:30 for 1h at Dishoom",
            today,
            Mode::Event,
            &[],
        );
        let draft = event_draft(&parsed, &target, today).unwrap();
        assert_eq!(draft.title, "Lunch with Sam");
        assert_eq!(draft.location, "Dishoom");
        assert!(!draft.all_day);
        // 2026-12-04 12:30 GMT, for an hour.
        assert_eq!(draft.start_utc, 1_796_387_400);
        assert_eq!(draft.end_utc - draft.start_utc, 3600);
        assert_eq!(draft.calendar_id, 7);
        assert_eq!(draft.reminders, [ReminderKind::MinutesBefore(10)]);

        // No time: all day on the day on show; no length: the default.
        let later = EventQuickAdd {
            date: NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
            ..target.clone()
        };
        let draft = event_draft(&parse("Dentist", today, Mode::Event, &[]), &later, today).unwrap();
        assert!(draft.all_day);
        assert_eq!(draft.end_utc - draft.start_utc, 86_400);
        let tokyo = EventQuickAdd {
            timezone: "Asia/Tokyo".into(),
            ..later.clone()
        };
        let draft = event_draft(&parse("Dentist", today, Mode::Event, &[]), &tokyo, today).unwrap();
        assert_eq!(
            chrono::DateTime::from_timestamp(draft.start_utc, 0)
                .unwrap()
                .date_naive(),
            later.date
        );
        assert_eq!(draft.timezone, "Asia/Tokyo");
        let draft = event_draft(
            &parse("Standup 9am", today, Mode::Event, &[]),
            &later,
            today,
        )
        .unwrap();
        assert_eq!(draft.end_utc - draft.start_utc, 1800);

        // Repeating with no date starts on the first matching day.
        let draft = event_draft(
            &parse("Gym every monday 7am", today, Mode::Event, &[]),
            &target,
            today,
        )
        .unwrap();
        assert!(draft.rrule.as_deref().unwrap().contains("BYDAY=MO"));
        // Monday 7 December 2026, 07:00 GMT.
        assert_eq!(draft.start_utc, 1_796_626_800);
    }

    #[test]
    fn saving_makes_missing_projects_and_keeps_links() {
        let root = std::env::temp_dir().join(format!(
            "snail-quick-add-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Store::open(&snail_core::paths::Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        })
        .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let parsed = parse(
            "Tile quote fri #Home_Reno @calls p1",
            today,
            Mode::Reminder,
            &[],
        );
        let line = save(
            &store,
            &parsed,
            &QuickAddContext {
                // A message row that has since gone: the Message-ID still finds it.
                message_key: Some("<a@b>".into()),
                ..Default::default()
            },
            1,
        )
        .unwrap();
        assert!(
            line.0.starts_with("Added “Tile quote” to Home Reno"),
            "{}",
            line.0
        );
        let projects = store.projects(false).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "Home Reno");
        let saved = store
            .reminders(&ReminderList::Project(projects[0].id), false)
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].priority, 1);
        assert_eq!(saved[0].labels, vec!["calls".to_string()]);
        assert_eq!(saved[0].message_key.as_deref(), Some("<a@b>"));
        assert_eq!(
            saved[0].due.as_ref().map(|due| due.date),
            Some(today + chrono::Days::new(7))
        );
        // The same project by tag again is found, not made twice; no project is the Inbox.
        let again = parse("Order tiles #home_reno", today, Mode::Reminder, &[]);
        save(&store, &again, &QuickAddContext::default(), 2).unwrap();
        assert_eq!(store.projects(false).unwrap().len(), 1);
        let inbox = parse("Loose end", today, Mode::Reminder, &[]);
        assert!(
            save(&store, &inbox, &QuickAddContext::default(), 3)
                .unwrap()
                .0
                .contains("to Inbox")
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn labels_read_naturally() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        assert_eq!(date_label(day(4), today), "Today");
        assert_eq!(date_label(day(5), today), "Tomorrow");
        assert_eq!(date_label(day(3), today), "Yesterday");
        assert_eq!(date_label(day(7), today), "Mon");
        assert_eq!(date_label(day(25), today), "25 Dec");
        assert_eq!(
            date_label(NaiveDate::from_ymd_opt(2027, 1, 3).unwrap(), today),
            "3 Jan 2027"
        );
        assert_eq!(duration_label(30), "30m");
        assert_eq!(duration_label(120), "2h");
        assert_eq!(duration_label(90), "1h30");
    }

    #[test]
    fn one_line_captures_all_the_expense_report_fields() {
        let store = Store::open_in_memory().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let parsed = parse(
            "Expense report tomorrow 4pm #Work p2 @admin for 30m",
            today,
            Mode::Reminder,
            &[],
        );
        assert_eq!(parsed.spans.len(), 6);
        let ctx = QuickAddContext {
            timezone: Some("America/Chicago".into()),
            ..Default::default()
        };
        save(&store, &parsed, &ctx, 1).unwrap();
        let project = store.project_named("Work").unwrap().unwrap();
        let rows = store
            .reminders(&ReminderList::Project(project), false)
            .unwrap();
        let row = &rows[0];
        assert_eq!(row.title, "Expense report");
        assert_eq!(
            row.due,
            Some(Due {
                date: today.succ_opt().unwrap(),
                minute: Some(16 * 60),
                tz: ctx.timezone
            })
        );
        assert_eq!(row.priority, 2);
        assert_eq!(row.labels, ["admin"]);
        assert_eq!(row.duration_minutes, Some(30));
    }

    #[test]
    fn date_edit_does_not_create_a_second_linked_reminder_or_parse_the_subject() {
        let store = Store::open_in_memory().unwrap();
        let subject = "Friday at noon p1";
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: subject.into(),
                    message_key: Some("<mail@example.com>".into()),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let parsed = parse(
            &format!("{subject} tomorrow 4pm"),
            today,
            Mode::Reminder,
            &[0..subject.len()],
        );
        let ctx = QuickAddContext {
            existing_reminder: Some(id),
            source_title: Some(subject.into()),
            ..Default::default()
        };
        let (_, undo) = save(&store, &parsed, &ctx, 2).unwrap();
        let rows = store.reminders(&ReminderList::Inbox, false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].title, subject);
        assert_eq!(rows[0].priority, 4);
        assert_eq!(rows[0].due.as_ref().unwrap().minute, Some(16 * 60));
        assert_eq!(rows[0].message_key.as_deref(), Some("<mail@example.com>"));
        store.restore_reminders(&undo.unwrap()).unwrap();
        assert!(store.reminder(id).unwrap().unwrap().due.is_none());
    }

    #[test]
    fn making_the_second_identical_token_literal_tracks_only_that_token() {
        let mut spans = vec![10..12];
        track_literal_spans("x p1 then p1", "😀 x p1 then p1", &mut spans);
        assert_eq!(spans, [15..17]);
        track_literal_spans("😀 x p1 then p1", "😀 x p1 then p2", &mut spans);
        assert!(spans.is_empty());
    }
}
