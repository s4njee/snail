//! The archiver icon and the Compression window (backlog E26.2–E26.4, E26.7): what background
//! compression is doing, a live console-style log of it, and the controls for it.
//!
//! Both read [`snail_core::activity`]: the icon polls the status four times a second and
//! re-renders only when its state changes; the window copies new log lines on the same beat.
//! Neither ever waits on compression, and compression never waits on them. Subjects are looked
//! up by hash for the lines on show, kept in this window's memory, and never written anywhere.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_core::activity::{
    self, Activity, CompressionEvent, CpuUse, EventKind, Job, LOG_CAPACITY, Outcome, PauseReason,
    Status,
};
use snail_core::store::{ObjectLabel, Store};
use snail_ui::commands::CommandId;
use snail_ui::text::TextRole;

use crate::commands::RunCommand;
use crate::icons::{Icon, icon};
use crate::settings::{self, CompressionSettings};
use crate::settings_view::{bytes_label, count_label};
use crate::style;

const POLL: Duration = Duration::from_millis(250);
const TOTALS_EVERY: Duration = Duration::from_secs(30);
const ROW_HEIGHT: f32 = 18.0;

/// The icon's look: what it says at a glance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconState {
    Idle,
    Working,
    Paused,
    Problem,
}

pub fn icon_state(status: &Status) -> IconState {
    if status.problem.is_some() {
        IconState::Problem
    } else {
        match status.activity {
            Activity::Idle => IconState::Idle,
            Activity::Working { .. } => IconState::Working,
            Activity::Paused(_) => IconState::Paused,
        }
    }
}

/// One line of plain words for the icon's tooltip and the window's header.
pub fn status_text(status: &Status) -> String {
    let session = status.session;
    let ratio = (session.stored > 0).then(|| session.original as f64 / session.stored as f64);
    let mut text = match &status.activity {
        Activity::Paused(PauseReason::User) => tr("Paused by you").to_string(),
        Activity::Paused(PauseReason::LowDisk) => tr("Paused: low disk space").to_string(),
        Activity::Working { job, done, total } => {
            let mut text = format!("{} · {}", tr(job.describe()), count_label(*done));
            match total {
                Some(total) => text.push_str(&tr!(" of {total}", total = count_label(*total))),
                None => text.push_str(tr(" so far")),
            }
            if let Some(ratio) = ratio {
                text.push_str(&tr!(
                    " · {ratio}× this session",
                    ratio = words::decimal(ratio, 1)
                ));
            }
            text
        }
        Activity::Idle => match ratio {
            Some(ratio) => tr!(
                "Idle · {count} objects this session, {ratio}×",
                count = count_label(session.objects),
                ratio = words::decimal(ratio, 1)
            ),
            None => tr("Idle").to_string(),
        },
    };
    if status.on_battery && !matches!(status.activity, Activity::Paused(_)) {
        text.push_str(tr(" · Low on battery"));
    }
    if let Some(problem) = &status.problem {
        text.push_str(" · ");
        text.push_str(problem);
    }
    text
}

/// The archiver icon in the sync footer (E26.2). Clicking it opens the Compression window.
pub struct ArchiverIcon {
    state: IconState,
    _poll: Task<()>,
}

impl ArchiverIcon {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let state = icon_state(&activity::status());
                let alive = this.update(cx, |icon, cx| {
                    if icon.state != state {
                        icon.state = state;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        Self {
            state: icon_state(&activity::status()),
            _poll: poll,
        }
    }
}

impl Render for ArchiverIcon {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let tint = match self.state {
            IconState::Working => palette.colors.accent,
            _ => palette.colors.muted,
        };
        let badge = match self.state {
            IconState::Idle => None,
            IconState::Working => Some(
                div()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(style::color(palette.colors.accent))
                    .into_any_element(),
            ),
            IconState::Problem => Some(
                div()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(style::color(palette.colors.danger))
                    .into_any_element(),
            ),
            // Two bars on a ring of the sidebar's ground, readable at this size where an 8 px
            // glyph is not.
            IconState::Paused => {
                let bar = || {
                    div()
                        .w(px(2.0))
                        .h(px(6.0))
                        .rounded(px(1.0))
                        .bg(style::color(palette.colors.ink))
                };
                Some(
                    div()
                        .size(px(10.0))
                        .rounded_full()
                        .bg(style::color(palette.colors.chrome))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(1.5))
                        .child(bar())
                        .child(bar())
                        .into_any_element(),
                )
            }
        };
        div()
            .id("archiver-icon")
            .named("Compression")
            .relative()
            .size(px(26.0))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
            .tooltip(|window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tr!(
                    "Compression: {status}",
                    status = status_text(&activity::status())
                ))
                .build(window, cx)
            })
            .on_press(|_, window, cx| {
                window
                    .dispatch_action(Box::new(RunCommand(CommandId::ShowCompressionActivity)), cx);
            })
            .child(icon(Icon::Archiver).text_color(style::color(tint)))
            .when_some(badge, |this, badge| {
                this.child(div().absolute().top(px(2.0)).right(px(2.0)).child(badge))
            })
    }
}

/// What the header totals say: stored objects and packs, as Settings measures them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Totals {
    logical: u64,
    physical: u64,
}

/// The Compression window (E26.3). Emits [`DismissEvent`] to close.
pub struct CompressionPanel {
    focus: FocusHandle,
    store: Arc<Store>,
    accounts: HashMap<i64, String>,
    lines: Vec<CompressionEvent>,
    last_seq: u64,
    /// Message labels by object hash: `None` while looking up or when it is not a message.
    labels: HashMap<String, Option<ObjectLabel>>,
    status: Status,
    totals: Option<Totals>,
    totals_at: Option<std::time::Instant>,
    job_filter: Option<Job>,
    errors_only: bool,
    scroll: UniformListScrollHandle,
    follow: bool,
    copied: bool,
    _poll: Task<()>,
}

impl EventEmitter<DismissEvent> for CompressionPanel {}

impl Focusable for CompressionPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CompressionPanel {
    pub fn new(store: Arc<Store>, cx: &mut Context<Self>) -> Self {
        let accounts = store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|account| (account.id, account.address))
            .collect();
        let poll = cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |panel, cx| panel.poll(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(POLL).await;
            }
        });
        Self {
            focus: cx.focus_handle(),
            store,
            accounts,
            lines: Vec::new(),
            last_seq: 0,
            labels: HashMap::new(),
            status: activity::status(),
            totals: None,
            totals_at: None,
            job_filter: None,
            errors_only: false,
            scroll: UniformListScrollHandle::new(),
            follow: true,
            copied: false,
            _poll: poll,
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let status = activity::status();
        if status != self.status {
            self.status = status;
            changed = true;
        }
        let new = activity::events_after(self.last_seq);
        if let Some(last) = new.last() {
            // Still at the bottom means still following; scrolled up means reading.
            self.follow = self.scroll.is_scrolled_to_end().unwrap_or(true) || self.follow_forced();
            self.last_seq = last.seq;
            self.lines.extend(new);
            if self.lines.len() > LOG_CAPACITY {
                let excess = self.lines.len() - LOG_CAPACITY;
                self.lines.drain(..excess);
            }
            self.look_up_labels(cx);
            if self.follow {
                self.scroll_to_end();
            }
            changed = true;
        }
        if self.totals_at.is_none_or(|at| at.elapsed() >= TOTALS_EVERY) {
            self.totals_at = Some(std::time::Instant::now());
            self.measure(cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// The first lines arrive before the list has a size to be at the end of.
    fn follow_forced(&self) -> bool {
        self.follow && self.lines.is_empty()
    }

    fn measure(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let loose = store.object_storage()?;
            let packed = store
                .archive_status(chrono::Utc::now().timestamp())
                .unwrap_or_default();
            anyhow::Ok(Totals {
                logical: loose.logical + packed.packed_logical,
                physical: loose.physical + packed.packed_physical,
            })
        });
        cx.spawn(async move |this, cx| {
            let totals = task.await;
            this.update(cx, |panel, cx| match totals {
                Ok(totals) => {
                    panel.totals = Some(totals);
                    cx.notify();
                }
                Err(error) => log::warn!("compression totals: {error:#}"),
            })
            .ok();
        })
        .detach();
    }

    fn hide_subjects(&self, cx: &App) -> bool {
        settings::compression(cx).hide_subjects
    }

    /// Ask the store which message each new object is, unless subjects are hidden.
    fn look_up_labels(&mut self, cx: &mut Context<Self>) {
        if self.hide_subjects(cx) {
            return;
        }
        if self.labels.len() > 4 * LOG_CAPACITY {
            self.labels.clear();
        }
        let wanted: Vec<String> = self
            .lines
            .iter()
            .filter_map(|line| match &line.kind {
                EventKind::Object { hash, .. } if !self.labels.contains_key(hash) => {
                    Some(hash.clone())
                }
                _ => None,
            })
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        if wanted.is_empty() {
            return;
        }
        for hash in &wanted {
            self.labels.insert(hash.clone(), None);
        }
        let store = self.store.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { store.object_labels(&wanted) });
        cx.spawn(async move |this, cx| {
            let found = task.await;
            this.update(cx, |panel, cx| {
                if let Ok(found) = found {
                    for (hash, label) in found {
                        panel.labels.insert(hash, Some(label));
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn visible(&self) -> Vec<&CompressionEvent> {
        self.lines
            .iter()
            .filter(|line| self.job_filter.is_none_or(|job| line.job == job))
            .filter(|line| !self.errors_only || line.is_error())
            .collect()
    }

    fn formatted(&self, cx: &App) -> Vec<(String, bool)> {
        let hide = self.hide_subjects(cx);
        self.visible()
            .into_iter()
            .map(|line| {
                let label = match &line.kind {
                    EventKind::Object { hash, .. } if !hide => {
                        self.labels.get(hash).and_then(Option::as_ref)
                    }
                    _ => None,
                };
                let account = match &line.kind {
                    EventKind::Month { account_id, .. } => {
                        self.accounts.get(account_id).map(String::as_str)
                    }
                    _ => None,
                };
                (format_line(line, label, account, hide), line.is_error())
            })
            .collect()
    }

    fn scroll_to_end(&self) {
        let count = self.visible().len();
        if count > 0 {
            self.scroll
                .scroll_to_item(count - 1, ScrollStrategy::Bottom);
        }
    }

    fn update_settings(
        &mut self,
        change: impl FnOnce(&mut CompressionSettings),
        cx: &mut Context<Self>,
    ) {
        let mut value = settings::compression(cx);
        change(&mut value);
        settings::set_compression(value, cx);
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self
            .formatted(cx)
            .into_iter()
            .map(|(line, _)| line)
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = true;
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let count = self.visible().len();
        if count == 0 {
            return;
        }
        let top = {
            let state = self.scroll.0.borrow();
            match state.deferred_scroll_to_item {
                Some(deferred) => deferred.item_index,
                None => {
                    (-style::units(state.base_handle.offset().y) / ROW_HEIGHT).max(0.0) as usize
                }
            }
        };
        let page = 20;
        let target = match event.keystroke.key.as_str() {
            "up" => top.saturating_sub(1),
            "down" => (top + 1).min(count - 1),
            "pageup" => top.saturating_sub(page),
            "pagedown" => (top + page).min(count - 1),
            "home" => 0,
            "end" => {
                self.follow = true;
                self.scroll_to_end();
                cx.notify();
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.follow = false;
        self.scroll.scroll_to_item(target, ScrollStrategy::Top);
        cx.notify();
        cx.stop_propagation();
    }

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let session = self.status.session;
        let mut lines = div().flex().flex_col().gap_1().child(style::text(
            status_text(&self.status),
            TextRole::ReadingMeta,
            cx,
        ));
        if let Some(totals) = self.totals {
            lines = lines.child(style::text(
                tr!(
                    "Stored now: {size}",
                    size = totals_text(totals.logical, totals.physical)
                ),
                TextRole::ReadingMeta,
                cx,
            ));
        }
        if session.objects > 0 {
            lines = lines.child(style::text(
                tr!(
                    "This session: {count} objects, {size}",
                    count = count_label(session.objects),
                    size = totals_text(session.original, session.stored)
                ),
                TextRole::ReadingMeta,
                cx,
            ));
        }
        div()
            .flex()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(style::text("Compression", TextRole::ReadingSubject, cx))
                    .child(lines),
            )
            .child(
                button("compression-close", "Close", palette, cx).on_press(cx.listener(
                    |_, _, _, cx| {
                        cx.emit(DismissEvent);
                    },
                )),
            )
            .into_any_element()
    }

    fn controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let value = settings::compression(cx);
        let mut cpu_row =
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .w(px(92.0))
                        .child(style::text("CPU use", TextRole::SectionLabel, cx)),
                );
        for level in CpuUse::ALL {
            cpu_row = cpu_row.child(
                pill(
                    SharedString::from(format!("cpu-{}", level.label())),
                    level.label(),
                    value.cpu == level,
                    palette,
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.update_settings(|value| value.cpu = level, cx)
                })),
            );
        }
        let paused = value.paused;
        let low_on_battery = value.low_on_battery;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(cpu_row)
            .child(div().pl(px(96.0)).child(style::text(
                cpu_text(value.cpu),
                TextRole::ReadingMeta,
                cx,
            )))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pl(px(96.0))
                    .child(
                        pill(
                            "low-on-battery".into(),
                            "Low on battery",
                            low_on_battery,
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.update_settings(|value| value.low_on_battery = !low_on_battery, cx)
                        })),
                    )
                    .child(
                        button(
                            "compression-pause",
                            if paused {
                                "Resume all compression"
                            } else {
                                "Pause all compression"
                            },
                            palette,
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.update_settings(|value| value.paused = !paused, cx)
                        })),
                    ),
            )
            .into_any_element()
    }

    fn log_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let hide = self.hide_subjects(cx);
        let mut row = div().flex().flex_wrap().items_center().gap_1().child(
            pill(
                "job-all".into(),
                "All",
                self.job_filter.is_none(),
                palette,
                cx,
            )
            .on_press(cx.listener(|this, _, _, cx| {
                this.job_filter = None;
                this.follow = true;
                this.scroll_to_end();
                cx.notify();
            })),
        );
        for job in Job::ALL {
            row = row.child(
                pill(
                    SharedString::from(format!("job-{}", job.label())),
                    job.label(),
                    self.job_filter == Some(job),
                    palette,
                    cx,
                )
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.job_filter = Some(job);
                    this.follow = true;
                    this.scroll_to_end();
                    cx.notify();
                })),
            );
        }
        row.child(div().flex_1())
            .child(
                pill(
                    "errors-only".into(),
                    "Errors only",
                    self.errors_only,
                    palette,
                    cx,
                )
                .on_press(cx.listener(|this, _, _, cx| {
                    this.errors_only = !this.errors_only;
                    this.follow = true;
                    this.scroll_to_end();
                    cx.notify();
                })),
            )
            .child(
                pill("hide-subjects".into(), "Hide subjects", hide, palette, cx).on_press(
                    cx.listener(move |this, _, _, cx| {
                        this.update_settings(|value| value.hide_subjects = !hide, cx);
                        if hide {
                            this.look_up_labels(cx);
                        }
                    }),
                ),
            )
            .child(
                button(
                    "compression-copy",
                    if self.copied { "Copied" } else { "Copy" },
                    palette,
                    cx,
                )
                .on_press(cx.listener(|this, _, _, cx| this.copy(cx))),
            )
            .into_any_element()
    }

    fn log(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let rows = Arc::new(self.formatted(cx));
        let danger = style::color(palette.colors.danger);
        let count = rows.len();
        let list = if count == 0 {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(style::text(
                    if self.lines.is_empty() {
                        "Nothing compressed yet this session. Lines appear here as mail is stored \
                         and older mail is compressed."
                    } else {
                        "No lines match the filter."
                    },
                    TextRole::ReadingMeta,
                    cx,
                ))
                .into_any_element()
        } else {
            uniform_list(
                "compression-log",
                count,
                move |range: Range<usize>, _window, cx| {
                    range
                        .map(|index| {
                            let (line, error) = &rows[index];
                            div()
                                .h(px(ROW_HEIGHT))
                                .px_2()
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .child(
                                    style::text(line.clone(), TextRole::SidebarCount, cx)
                                        .when(*error, |this| this.text_color(danger)),
                                )
                        })
                        .collect::<Vec<_>>()
                },
            )
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element()
        };
        div()
            .relative()
            .h(px(380.0))
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .bg(style::color(palette.colors.sunken))
            .py_1()
            .child(list)
            .when(!self.follow && count > 0, |this| {
                this.child(div().absolute().bottom(px(8.0)).right(px(12.0)).child(
                    button("jump-latest", "Jump to latest", palette, cx).on_press(cx.listener(
                        |this, _, _, cx| {
                            this.follow = true;
                            this.scroll_to_end();
                            cx.notify();
                        },
                    )),
                ))
            })
            .into_any_element()
    }
}

impl Render for CompressionPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        reach::dialog("compression-dialog", "Old attachments")
            .bg(rgba(0x11182742))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(70.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(DismissEvent)),
            )
            .child(
                div()
                    .id("compression-window")
                    .key_context("Compression")
                    .track_focus(&self.focus)
                    .on_key_down(
                        cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)),
                    )
                    // Clicks inside stay inside.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .w(px(900.0))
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
                    .child(self.header(cx))
                    .child(self.controls(cx))
                    .child(self.log_controls(cx))
                    .child(self.log(cx)),
            )
    }
}

fn pill(
    id: SharedString,
    label: &'static str,
    selected: bool,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(id)
        .chosen(selected)
        .px_2()
        .h(px(26.0))
        .flex()
        .items_center()
        .rounded(px(palette.radii.button))
        .cursor_pointer()
        .when(selected, |this| {
            this.bg(style::color(palette.colors.accent_tint))
        })
        .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
        .child(style::text(label, TextRole::SidebarCount, cx))
}

fn button(
    id: &'static str,
    label: &'static str,
    palette: &snail_ui::theme::Theme,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(28.0))
        .px_3()
        .flex()
        .flex_none()
        .items_center()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .bg(style::color(palette.colors.card))
        .cursor_pointer()
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

/// What each CPU level means, in one sentence (E26.5).
pub fn cpu_text(level: CpuUse) -> &'static str {
    match level {
        CpuUse::Low => {
            "One worker at background priority, held to about a quarter of one core. New mail is \
             compressed lightly until the backlog is clear."
        }
        CpuUse::Balanced => {
            "One worker at background priority: it uses a core only when nothing else wants it."
        }
        CpuUse::Fast => "Half the cores, at background priority.",
        CpuUse::Maximum => "Every core, at background priority. For overnight runs.",
    }
}

/// "84.2 MB → 19.1 MB on disk (4.4×), 65.1 MB saved".
fn totals_text(original: u64, stored: u64) -> String {
    if stored == 0 {
        return tr!("{size} stored", size = bytes_label(original));
    }
    tr!(
        "{before} → {after} on disk ({ratio}×), {saved} saved",
        before = bytes_label(original),
        after = bytes_label(stored),
        ratio = words::decimal(original as f64 / stored as f64, 1),
        saved = bytes_label(original.saturating_sub(stored))
    )
}

/// "3 ms", "2.1 s", "<1 ms".
fn duration_text(micros: u64) -> String {
    match micros {
        0..1_000 => tr("<1 ms").into(),
        1_000..1_000_000 => tr!("{count} ms", count = micros / 1_000),
        _ => format!("{:.1} s", micros as f64 / 1_000_000.0),
    }
}

/// "me@…" for an address: enough to tell accounts apart in a screenshot-sized line.
fn short_address(address: &str) -> String {
    match address.split_once('@') {
        Some((local, _)) => format!("{local}@…"),
        None => address.to_string(),
    }
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// One console line (E26.3). `label` is the message an object is, when known and not hidden;
/// `account` the address of a month's account.
pub fn format_line(
    event: &CompressionEvent,
    label: Option<&ObjectLabel>,
    account: Option<&str>,
    hide_subjects: bool,
) -> String {
    let time = chrono::DateTime::from_timestamp(event.at, 0)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "--:--:--".into());
    let ratio = |original: u64, stored: u64| {
        if stored == 0 {
            "  -  ".to_string()
        } else {
            format!("{:.1}×", original as f64 / stored as f64)
        }
    };
    match &event.kind {
        EventKind::Object {
            hash,
            original,
            stored,
            codec,
            micros,
            outcome,
        } => {
            if *outcome == Outcome::Damaged {
                return format!(
                    "{time}  {error} {hash}  does not match its fingerprint; left as is",
                    time = time,
                    error = format_args!("{:<10}", "error"),
                    hash = activity::short_hash(hash)
                );
            }
            let what = match label {
                Some(label) if !hide_subjects => {
                    let month = label
                        .date
                        .and_then(|date| chrono::DateTime::from_timestamp(date, 0))
                        .map(|date| date.format("%Y-%m").to_string())
                        .unwrap_or_else(|| "       ".into());
                    format!(
                        "{:<14} {month} “{}”",
                        truncate(&short_address(&label.address), 14),
                        truncate(label.subject.as_deref().unwrap_or(tr("(no subject)")), 30)
                    )
                }
                _ => activity::short_hash(hash),
            };
            let codec = if *outcome == Outcome::Raw {
                tr("stored raw").to_string()
            } else {
                codec.clone()
            };
            format!(
                "{time}  {:<10} {:<56} {:>9} → {:<9} {:>6}  {:<10} {}",
                event.job.label(),
                what,
                bytes_label(*original),
                bytes_label(*stored),
                ratio(*original, *stored),
                codec,
                duration_text(*micros)
            )
        }
        EventKind::Month {
            month,
            messages,
            original,
            stored,
            codec,
            micros,
            ..
        } => {
            let who = match account {
                Some(address) if !hide_subjects => truncate(&short_address(address), 14),
                _ => tr("account").to_string(),
            };
            format!(
                "{time}  {:<10} {:<56} {:>9} → {:<9} {:>6}  {:<10} {}",
                event.job.label(),
                format!(
                    "{who:<14} {month} {}",
                    trn!(
                        *messages,
                        "{count} message",
                        "{count} messages",
                        count = count_label(*messages)
                    )
                ),
                bytes_label(*original),
                bytes_label(*stored),
                ratio(*original, *stored),
                codec,
                duration_text(*micros)
            )
        }
        EventKind::Note { text, error } => format!(
            "{time}  {:<10} {text}",
            if *error { "error" } else { "note" }
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{IconState, format_line, icon_state, status_text};
    use snail_core::activity::{
        Activity, CompressionEvent, EventKind, Job, Outcome, PauseReason, SessionTotals, Status,
    };
    use snail_core::store::ObjectLabel;

    fn object(outcome: Outcome) -> CompressionEvent {
        CompressionEvent {
            seq: 1,
            at: 0,
            job: Job::New,
            kind: EventKind::Object {
                hash: "7f3a".repeat(16),
                original: 86_200,
                stored: 19_600,
                codec: "zstd 9".into(),
                micros: 3_400,
                outcome,
            },
        }
    }

    #[test]
    fn log_lines_read_like_a_console_and_hide_subjects_when_asked() {
        let label = ObjectLabel {
            address: "me@example.com".into(),
            date: Some(1_614_556_800),
            subject: Some("Your March statement".into()),
        };
        let line = format_line(&object(Outcome::Compressed), Some(&label), None, false);
        assert!(line.contains("new"), "{line}");
        assert!(line.contains("me@…"), "{line}");
        assert!(line.contains("2021-03 “Your March statement”"), "{line}");
        assert!(line.contains("84.2 KB → 19.1 KB"), "{line}");
        assert!(line.contains("4.4×"), "{line}");
        assert!(line.contains("zstd 9"), "{line}");
        assert!(line.ends_with("3 ms"), "{line}");

        let hidden = format_line(&object(Outcome::Compressed), Some(&label), None, true);
        assert!(!hidden.contains("March statement"), "{hidden}");
        assert!(!hidden.contains("me@"), "{hidden}");
        assert!(hidden.contains("7f3a…3a"), "{hidden}");

        let raw = format_line(&object(Outcome::Raw), None, None, false);
        assert!(raw.contains("stored raw"), "{raw}");
        let damaged = format_line(&object(Outcome::Damaged), None, None, false);
        assert!(
            damaged.contains("error") && damaged.contains("left as is"),
            "{damaged}"
        );

        let month = CompressionEvent {
            seq: 2,
            at: 0,
            job: Job::Pack,
            kind: EventKind::Month {
                account_id: 1,
                month: "2019-07".into(),
                messages: 1_204,
                original: 88_000_000,
                stored: 12_000_000,
                codec: "xz 9".into(),
                micros: 2_100_000,
            },
        };
        let line = format_line(&month, None, Some("me@example.com"), false);
        assert!(line.contains("pack"), "{line}");
        assert!(line.contains("2019-07 1,204 messages"), "{line}");
        assert!(line.contains("xz 9") && line.ends_with("2.1 s"), "{line}");
    }

    #[test]
    fn the_icon_and_its_tooltip_say_what_is_happening() {
        let mut status = Status::default();
        assert_eq!(icon_state(&status), IconState::Idle);
        assert_eq!(status_text(&status), "Idle");
        status.activity = Activity::Working {
            job: Job::Migrate,
            done: 1_204,
            total: Some(5_402),
        };
        status.session = SessionTotals {
            objects: 1_204,
            original: 4_200,
            stored: 1_000,
        };
        assert_eq!(icon_state(&status), IconState::Working);
        assert_eq!(
            status_text(&status),
            "Compressing older stored objects · 1,204 of 5,402 · 4.2× this session"
        );
        status.activity = Activity::Paused(PauseReason::LowDisk);
        assert_eq!(icon_state(&status), IconState::Paused);
        assert_eq!(status_text(&status), "Paused: low disk space");
        status.problem = Some("Stored object 9c01…44 does not match its fingerprint.".into());
        assert_eq!(icon_state(&status), IconState::Problem);
    }
}
