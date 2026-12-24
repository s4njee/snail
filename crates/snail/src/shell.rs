//! The shell: titlebar, the unified sidebar, and the mail three-pane frame over the real store
//! (plan.md E1.8/E5). First cut: the store is read on the main thread at construction and on
//! mailbox changes (cheap local queries); the background-executor move and the paint budget are
//! E5.12's job.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::{Press as _, spoken};
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
mod attachment_preview;
mod everyday;
mod hygiene;
mod newsletter;
mod search_panel;
mod sender_card;
mod tags;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Escape as InputEscape, InputEvent, InputState, TextareaState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::pgp::VerificationState;
use snail_ui::calendar::CalendarView;
use snail_ui::commands::{CommandId, EnableGuard, ShortcutPlatform, command, display_binding};
use snail_ui::empty::EmptyState;
use snail_ui::palette::{NamedTarget, PaletteCandidate, PaletteTarget};
use snail_ui::selection::Selection;
use snail_ui::text::{Family, TextRole};

use crate::calendar_model::{CalendarModel, RsvpDelivery};
use crate::calendar_view::{CalendarRequest, CalendarWorkspace, ShowMailFor};
use crate::commands::RunCommand;
use crate::dev_overlay::DevOverlay;
use crate::feeds_model::FeedsModel;
use crate::feeds_view::{FeedsEvent, FeedsWorkspace};
use crate::icons::{Icon, icon};
use crate::mail_model::Tag;
use crate::mail_model::{
    CountScope, MailModel, MailReadingSource, MailboxRow, MessageRow, MonthDetail, SearchHit,
    SenderContact, YearStats,
};
use crate::onboarding::{Onboarding, UseWithoutAccount};
use crate::settings;
use crate::settings_model::SettingsModel;
use crate::settings_view::{SettingsEvent, SettingsWorkspace};
use crate::style::{self, ThemePref};
use crate::sync_model::{
    AccountSyncSummary, FeedItemNotification, OpenCalendarAt, OpenMessage, ReminderNotice,
    SyncChanged, SyncHub, SyncStatus,
};
use newsletter::NewsletterBanner;
use snail_core::months::{Coverage, YearMonth};

/// A full mailbox's lightweight row metadata. 200k rows is the explicit E5.12 fixture ceiling;
/// `uniform_list` still constructs only the visible elements.
const LIST_LIMIT: u32 = 250_000;

struct Reading {
    subject: String,
    from: String,
    sender_addr: Option<String>,
    sender_warning: Option<snail_core::privacy::SenderWarning>,
    sender_contact: Option<SenderContact>,
    sender_photo: Option<Arc<RenderImage>>,
    meta: String,
    crypto: VerificationState,
    smime: snail_services::smime::Status,
    invite: Option<snail_core::calendar::CalendarEvent>,
    receipt: Option<String>,
    unread: bool,
    raw: Arc<Vec<u8>>,
    attachments: Vec<snail_core::mime::Attachment>,
    thread: Vec<MessageRow>,
    mailbox: Option<String>,
    body: BodyKind,
}

enum BodyKind {
    Plain {
        visible: String,
        quoted: Option<String>,
        expanded: bool,
    },
    Html {
        document: snail_core::html::SanitizedDocument,
        view: crate::html_view::HtmlView,
        images: crate::html_view::Images,
        quotes_collapsed: bool,
        has_quotes: bool,
        linked_plain: bool,
    },
}

/// A remote image fetched on the background executor, waiting to be turned into a gpui image.
struct RemoteImage {
    generation: u64,
    token: String,
    width: f32,
    height: f32,
    bgra: Vec<u8>,
}

/// A message's `@font-face` face, fetched with its images and renamed to a private family
/// (`snail_core::webfont`), waiting to be registered with the text system.
struct RemoteFont {
    generation: u64,
    tokens: Vec<String>,
    family: String,
    alias: String,
    bytes: Vec<u8>,
}

/// One piece of remote content to fetch for the open message.
enum RemoteJob {
    Image { token: String, url: String },
    Font(snail_core::webfont::FontRequest),
}

/// What a fetch worker hands back; `None` when the download or decode failed.
enum RemoteOutcome {
    Image(Option<RemoteImage>),
    Font(Option<RemoteFont>),
}

/// How many remote fetches run at once. Mail usually spreads its images over a few hosts; this
/// keeps a slow one from holding up the rest without opening dozens of connections.
const REMOTE_WORKERS: usize = 6;

/// The fastest the reading pane re-lays out as images arrive. Each image is shown on the next
/// relayout after it lands, but a message with forty images does not lay out forty times.
const REMOTE_RELAYOUT_INTERVAL: Duration = Duration::from_millis(100);

/// How long the "couldn't be loaded" notice stays after the last fetch finishes.
const REMOTE_FAILURE_NOTICE: Duration = Duration::from_secs(4);

/// Progress of the open message's remote images, for the status overlay.
struct RemoteProgress {
    generation: u64,
    /// Images only: fonts load alongside them but are not counted in the overlay.
    total: usize,
    done: usize,
    failed: usize,
    /// Set when the reader moves to another message, so the workers stop taking new work.
    cancel: Arc<std::sync::atomic::AtomicBool>,
    finished: bool,
}

/// Download and decode one piece of remote content. Blocking; runs on a fetch worker.
fn run_remote_job(mail: &MailModel, job: RemoteJob, generation: u64) -> RemoteOutcome {
    match job {
        RemoteJob::Image { token, url } => RemoteOutcome::Image(
            mail.fetch_remote_image(&url)
                .and_then(|bytes| crate::html_view::decode_to_bgra(&bytes))
                .map(|(width, height, bgra)| RemoteImage {
                    generation,
                    token,
                    width,
                    height,
                    bgra,
                }),
        ),
        RemoteJob::Font(font) => {
            // The first source that decodes wins, as `src` lists its choices in order.
            let bytes = font.sources.iter().find_map(|(_, url)| {
                let fetched = mail.fetch_remote_image(url)?;
                snail_core::webfont::prepare(&fetched, &font.alias)
            });
            if bytes.is_none() {
                log::info!("remote: font for {:?} did not load", font.family);
            }
            RemoteOutcome::Font(bytes.map(|bytes| {
                RemoteFont {
                    generation,
                    tokens: font
                        .sources
                        .iter()
                        .map(|(token, _)| token.clone())
                        .collect(),
                    family: font.family,
                    alias: font.alias,
                    bytes,
                }
            }))
        }
    }
}

/// A transient undo affordance after a triage action (E8.5), covering a whole batch (E8.7).
struct UndoBar {
    ops: Vec<i64>,
    label: String,
    at: Instant,
}

/// The "move to mailbox" picker (E8.4): the candidate mailboxes and the highlighted one.
struct MovePicker {
    mailboxes: Vec<(i64, String)>,
    selected: usize,
    copy: bool,
}

/// The picker's entry for mail on this computer while there are no folders for it yet.
const SAVED_MAIL: i64 = 0;

/// Search state (E9.3): the results and whether the background query is still running.
struct SearchResults {
    hits: Vec<SearchHit>,
    criteria: crate::mail_model::SearchQuery,
    running: bool,
    /// The parsed query, for the header line (e.g. `unread · from:alice`).
    describe: String,
    /// Group the hits under mailbox headers. Off for a month scope inside one mailbox, where
    /// every hit is from the same place (E21.3).
    grouped: bool,
    /// The row limit the query ran with, so a full page reads as "N+".
    limit: u32,
    /// A month scope with no text query: these are the month's messages, not search results.
    browsing: bool,
    /// Local coverage of the scope (E21.4), once known.
    coverage: Option<Coverage>,
    remote: search_panel::RemoteSearch,
    remote_eligible: bool,
}

/// The month — or one day of it — the list is narrowed to (backlog E21.3, experimental). It is a
/// view state, not a saved search: it ANDs with the open mailbox and any text query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimeScope {
    month: YearMonth,
    day: Option<u32>,
}

impl TimeScope {
    fn month(month: YearMonth) -> Self {
        Self { month, day: None }
    }

    /// `[start, end)` in local time, as UTC epochs.
    fn range(self, tz: chrono_tz::Tz) -> (i64, i64) {
        match self
            .day
            .and_then(|day| chrono::NaiveDate::from_ymd_opt(self.month.year, self.month.month, day))
        {
            Some(date) => snail_core::months::day_range(date, tz),
            None => snail_core::months::month_range(self.month, tz),
        }
    }

    /// "March 2021", or "Mar 14, 2021" for one day.
    fn label(self) -> String {
        match self.day {
            Some(day) => words::date(&self.month.date(day), "%b %-d, %Y"),
            None => words::date(&self.month.date(1), "%B %Y"),
        }
    }
}

/// Mail around one calendar event (E21.6): its attendees, three days either side.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EventNarrow {
    title: String,
    start: i64,
    attendees: Vec<String>,
}

/// How far either side of an event "mail around it" reaches (E21.6).
const EVENT_NARROW_SECS: i64 = 3 * 86_400;

/// The open month picker: the year on show and its counts once they have loaded.
struct MonthPicker {
    year: i32,
    stats: Option<YearStats>,
}

/// One row of the grouped search list (E9.4): a mailbox header or a hit. Both render at the same
/// height so a single `uniform_list` can hold them.
enum SearchListRow {
    Header { name: String, count: usize },
    Hit(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspaceMode {
    Mail,
    Calendar,
    /// backlog-rss (experimental): RSS and Atom feeds.
    Feeds,
    Settings,
}

pub struct Shell {
    focus: FocusHandle,
    list_focus: FocusHandle,
    reading_focus: FocusHandle,
    _activation: Subscription,
    _focus_lost: Subscription,
    overlay: DevOverlay,
    _appearance: Subscription,
    _search_sub: Subscription,
    mail: MailModel,
    calendar_model: CalendarModel,
    calendar: Entity<CalendarWorkspace>,
    feeds: Entity<FeedsWorkspace>,
    _feeds_sub: Subscription,
    settings_workspace: Entity<SettingsWorkspace>,
    _settings_sub: Subscription,
    workspace: WorkspaceMode,
    mailboxes: Vec<MailboxRow>,
    mailbox_accounts: std::collections::HashMap<i64, String>,
    selected_mailbox: usize,
    smart_mailbox: Option<crate::mail_model::SmartMailbox>,
    quick: everyday::Quick,
    saved_searches: Vec<crate::mail_model::SavedSearch>,
    action_menu: bool,
    rows: Arc<Vec<MessageRow>>,
    row_ids: Arc<Vec<i64>>,
    list_scroll: UniformListScrollHandle,
    search_scroll: UniformListScrollHandle,
    list_collapsed: bool,
    list_loading: bool,
    list_generation: u64,
    selection: Selection,
    reading: Option<Reading>,
    pending_reading: Option<(u64, MailReadingSource)>,
    reading_loading: bool,
    sender_card_open: bool,
    sender_card_busy: bool,
    sender_card_status: Option<String>,
    /// Remote images are blocked by default (E6.2); F4 or `SNAIL_REMOTE_IMAGES=1` unblocks.
    remote_enabled: bool,
    pending_remote: Vec<RemoteImage>,
    pending_fonts: Vec<RemoteFont>,
    remote_progress: Option<RemoteProgress>,
    /// When fetched images were last laid out, and whether a later relayout is already booked.
    remote_last_layout: Option<Instant>,
    remote_layout_scheduled: bool,
    generation: u64,
    reading_scroll: ScrollHandle,
    link_status: Entity<crate::html_view::LinkStatus>,
    /// The inline reply box (E7.5).
    inline_reply: Entity<TextareaState>,
    inline_open: bool,
    /// The transient undo affordance after a triage action (E8.5).
    undo: Option<UndoBar>,
    /// "Group messages by thread" (E8.3).
    group_threads: bool,
    /// The open "move to mailbox" picker, if any (E8.4).
    move_picker: Option<MovePicker>,
    tag_picker: Option<tags::TagPicker>,
    /// Tags of the rows in the list or the search results.
    row_tags: Arc<std::collections::HashMap<i64, Vec<Tag>>>,
    /// E21 (experimental): the month the list is narrowed to, and the picker for choosing one.
    time_scope: Option<TimeScope>,
    month_picker: Option<MonthPicker>,
    picker_generation: u64,
    /// Picker counts per (year, mailbox), so stepping years shows cached numbers at once
    /// (E21.9). Cleared whenever the mailboxes reload, which is when counts can change.
    year_stats_cache: HashMap<(i32, Option<i64>), YearStats>,
    /// The month rail's data (E21.5), for `time_scope`'s month.
    month_detail: Option<MonthDetail>,
    detail_generation: u64,
    event_narrow: Option<EventNarrow>,
    person_narrow: Option<sender_card::PersonScope>,
    /// The search box and its state (E9.3/E9.6). `search` is `Some` exactly when the box is
    /// non-empty, and the list then shows results regardless of the selected mailbox (E9.6).
    search_input: Entity<InputState>,
    search_query: String,
    search_suggestions: Option<(String, Vec<snail_ui::search::Suggestion>)>,
    suggestion_generation: u64,
    search: Option<SearchResults>,
    search_generation: u64,
    remote_search_generation: u64,
    palette_input: Entity<InputState>,
    palette_query: String,
    palette_results: Vec<PaletteCandidate>,
    palette_selected: usize,
    palette_generation: u64,
    palette_open: bool,
    _palette_sub: Subscription,
    app_menu_open: bool,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    app_menu_scroll: ScrollHandle,
    /// The message whose reading is loaded, so render can reload it when the cursor moves without a
    /// handler (a search result arriving on the background executor sets the cursor).
    reading_id: Option<i64>,
    reading_selection: String,
    reading_reply_marked: bool,
    /// What *Save all* did, shown beside the attachment count.
    attachments_status: Option<String>,
    preview: Option<attachment_preview::AttachmentPreview>,
    preview_requests: u64,
    /// Set when the user clicks "Load images" for the current message (E6.2), independent of the
    /// global switch and the per-sender allowance.
    forced_message: Option<i64>,
    /// The width HTML is laid out at: the reading pane's content width as last measured, via
    /// `snail_ui::layout::document_width`. `None` until the pane has been laid out once.
    html_width: Option<f32>,
    /// The pending debounced relayout. Replacing it drops, and so cancels, the previous one, which
    /// is what keeps a window-edge drag from re-running layout on every frame.
    html_relayout: Option<Task<()>>,
    /// Set when the debounce fires; the relayout itself runs in render, where the window's text
    /// system is available (the same pattern as `pending_remote`).
    html_relayout_due: bool,
    /// Accounts and background sync (E4, E16). The shell re-reads the list when it reports.
    sync: Entity<SyncHub>,
    _sync_sub: Subscription,
    _open_sub: Subscription,
    _notification_triage_sub: Subscription,
    _open_calendar_sub: Subscription,
    _reminder_notice_sub: Subscription,
    _day_plan_notice_sub: Subscription,
    _timeline_notice_sub: Subscription,
    _glance_sub: Option<Subscription>,
    _external_sub: Subscription,
    _badge_prefs_sub: Subscription,
    _show_mail_sub: Subscription,
    _feed_note_sub: Subscription,
    /// Newsletters in Mail (backlog-rss R9): the model, and the open message's banner.
    newsletters: FeedsModel,
    newsletter: Option<NewsletterBanner>,
    /// Inbox unread, and unread feed articles: the app badge adds the second when
    /// Settings → Feeds says so (backlog-rss R7.2).
    mail_unread: i64,
    feeds_unread: i64,
    sync_details_open: bool,
    /// The archiver icon in the sync footer, and the Compression window when open (E26).
    archiver: Entity<crate::compression_view::ArchiverIcon>,
    compression: Option<(
        Entity<crate::compression_view::CompressionPanel>,
        Subscription,
    )>,
    /// Quick add over any workspace (backlog-calendar C3.3).
    quick_add: Option<(Entity<crate::quick_add::QuickAddPanel>, Vec<Subscription>)>,
    _calendar_request_sub: Subscription,
    _calendar_undo_sub: Subscription,
    /// The connect-an-account flow, alive only while it is on screen (E14.3).
    onboarding: Option<Entity<Onboarding>>,
    _onboarding_sub: Option<Subscription>,
    /// Marks the open message read after a short dwell (the handoff's ~1s); replacing it cancels.
    mark_read: Option<Task<()>>,
    send_failed: i64,
    stuck_sends: Vec<crate::mail_model::StuckSend>,
    send_pending: i64,
    scheduled_open: bool,
    followup_enabled: bool,
    hygiene_error: Option<String>,
    mail_scroll_bench: bool,
    mail_scroll_bench_started: Option<Instant>,
    mail_scroll_bench_reported: bool,
    mail_draws: crate::frame_stats::FrameWindow,
}

/// How long a message must stay open before it counts as read.
const READ_DWELL: Duration = Duration::from_millis(1000);

/// How long the reading pane's width must hold still before HTML is laid out again. Long enough
/// to span the frames of a window-edge drag, short enough to feel like a response to letting go.
const HTML_RELAYOUT_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);

/// Below this content width Mail switches to its single-pane layout.
const COMPACT_BELOW: f32 = 900.0;

/// The width the shell actually lays out in. With client-side decorations (Linux) the window's
/// bounds include the invisible shadow inset on each untiled side, so comparing the raw bounds
/// against `COMPACT_BELOW` left the full layout on in a window 40px too narrow for it.
pub(crate) fn content_width(window: &Window) -> f32 {
    let mut width = style::units(window.bounds().size.width);
    if let (Some(inset), Decorations::Client { tiling }) =
        (window.client_inset(), window.window_decorations())
    {
        let inset = style::units(inset);
        if !tiling.left {
            width -= inset;
        }
        if !tiling.right {
            width -= inset;
        }
    }
    width
}

impl Shell {
    pub fn new(
        mail: MailModel,
        calendar_model: CalendarModel,
        feeds_model: FeedsModel,
        settings_model: SettingsModel,
        sync: Entity<SyncHub>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let list_focus = cx.focus_handle();
        let reading_focus = cx.focus_handle();
        window.focus(&focus, cx);
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.sync
                .update(cx, |hub, cx| hub.set_foreground(active, cx));
            if window.is_window_active() && window.focused(cx).is_none() {
                window.focus(&this.focus, cx);
            }
        });
        let focus_lost = cx.on_focus_lost(window, |this, window, cx| {
            // A dialog or input with focus wins. Restore the shell only when the focus tree is
            // genuinely empty, such as after closing a transient view or reactivating the window.
            if window.is_window_active() && window.focused(cx).is_none() {
                window.focus(&this.focus, cx);
            }
        });
        let appearance = cx.observe_window_appearance(window, |_this, _window, cx| {
            if settings::pref(cx) == ThemePref::System {
                style::apply(ThemePref::System, cx);
                cx.notify();
            }
        });
        let inline_reply =
            cx.new(|cx| TextareaState::new(window, cx).placeholder(tr("Write a reply…")));
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Search mail"))
                .clean_on_escape()
        });
        let search_sub = cx.subscribe(&search_input, |this, _state, event, cx| match event {
            InputEvent::Change => this.on_search_changed(cx),
            InputEvent::PressEnter { .. } => this.dismiss_search_suggestions(cx),
            _ => {}
        });
        let palette_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr("Type a command, reminder, event or date…"))
        });
        let palette_sub = cx.subscribe(&palette_input, |this, state, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.palette_query = state.read(cx).value().to_string();
                this.rebuild_palette(cx);
                this.palette_selected = 0;
                cx.notify();
            }
        });
        let open_sub = cx.subscribe_in(
            &sync,
            window,
            |this, _hub, open: &OpenMessage, window, cx| {
                this.open_message(open.0, window, cx);
            },
        );
        let notification_triage_sub = cx.subscribe(
            &sync,
            |this, _, acted: &crate::sync_model::NotificationTriage, cx| {
                let label = match acted.action {
                    crate::mail_model::AlertAction::Archive => "Archived",
                    _ => "Marked read",
                };
                if acted.action == crate::mail_model::AlertAction::MarkRead
                    && this.reading_id == Some(acted.message)
                {
                    this.mark_read = None;
                    if let Some(reading) = &mut this.reading {
                        reading.unread = false;
                    }
                }
                this.undo = Some(UndoBar {
                    ops: vec![acted.operation],
                    label: tr(label).into(),
                    at: Instant::now(),
                });
                cx.notify();
            },
        );
        let open_calendar_sub = cx.subscribe_in(
            &sync,
            window,
            |this, _hub, open: &OpenCalendarAt, window, cx| {
                this.workspace = WorkspaceMode::Calendar;
                this.calendar.update(cx, |calendar, cx| {
                    calendar.open_event(open.event_id, open.occurrence_start, window, cx)
                });
                cx.notify();
            },
        );
        let reminder_notice_sub = cx.subscribe_in(
            &sync,
            window,
            |this, _, notice: &ReminderNotice, window, cx| {
                if notice.open {
                    this.workspace = WorkspaceMode::Calendar;
                }
                this.calendar.update(cx, |calendar, cx| {
                    if let Some(before) = notice.undo.clone() {
                        calendar.offer_linked_reminder_undo(before, cx);
                    }
                    if notice.open {
                        calendar.open_reminder_from_search(notice.id, window, cx);
                    } else {
                        calendar.reload(cx);
                    }
                });
                cx.notify();
            },
        );
        let day_plan_notice_sub = cx.subscribe_in(
            &sync,
            window,
            |this, _, notice: &crate::sync_model::OpenDayPlan, window, cx| {
                this.workspace = WorkspaceMode::Calendar;
                this.calendar.update(cx, |calendar, cx| {
                    calendar.open_notified_day_plan(notice.0, window, cx);
                });
                cx.notify();
            },
        );
        let timeline_notice_sub = cx.subscribe(
            &sync,
            |this, _, notice: &crate::sync_model::OpenTimelineDay, cx| {
                this.workspace = WorkspaceMode::Calendar;
                this.calendar.update(cx, |calendar, cx| {
                    calendar.set_view(CalendarView::Timeline, cx);
                    calendar.go_to_date(snail_ui::calendar::CivilDate::from_naive(notice.0), cx);
                });
                cx.notify();
            },
        );
        let external_sub = cx.subscribe_in(
            &sync,
            window,
            |this, _, target: &crate::sync_model::OpenExternal, window, cx| {
                this.open_external(target, window, cx);
            },
        );
        let glance_sub = crate::reminder_model::ReminderHub::global(cx).map(|hub| {
            cx.observe(&hub, |this, _, cx| {
                this.update_badge(cx);
                cx.notify();
            })
        });
        let badge_prefs_sub = cx.observe_global::<settings::CalendarPrefs>(|this, cx| {
            this.update_badge(cx);
            cx.notify();
        });
        let sync_sub = cx.subscribe_in(&sync, window, |this, _hub, _: &SyncChanged, window, cx| {
            this.sync_refresh(window, cx);
            cx.notify();
        });
        let calendar = cx.new(|cx| {
            let mut calendar = CalendarWorkspace::new(calendar_model.clone(), cx);
            calendar.set_sync_hub(sync.clone());
            calendar
        });
        // Someone using Calendar without an account starts there, not on the connect screen.
        let start_in_calendar = calendar_model.standalone_in_use();
        // E21.7: "Mail" in the calendar opens Mail scoped to that month or day.
        let show_mail_sub = cx.subscribe(&calendar, |this, _calendar, show: &ShowMailFor, cx| {
            let Some(month) = YearMonth::new(show.year, show.month) else {
                return;
            };
            this.workspace = WorkspaceMode::Mail;
            this.set_time_scope(
                Some(TimeScope {
                    month,
                    day: show.day,
                }),
                cx,
            );
        });
        // C3: quick add and "open the message" from the calendar's reminders.
        let calendar_request_sub = cx.subscribe_in(
            &calendar,
            window,
            |this, _calendar, request: &CalendarRequest, window, cx| match request {
                CalendarRequest::QuickAdd(context) => {
                    this.open_quick_add(context.clone(), window, cx)
                }
                CalendarRequest::OpenMessage(id) => {
                    this.workspace = WorkspaceMode::Mail;
                    this.open_message(*id, window, cx);
                }
            },
        );
        let undo_version = std::cell::Cell::new(None);
        let calendar_undo_sub = cx.observe(&calendar, move |_, calendar, cx| {
            let version = calendar.read(cx).reminder_undo().map(|(at, _)| at);
            if undo_version.replace(version) != version {
                crate::reminder_model::ReminderHub::refresh(cx);
                cx.notify();
            }
        });
        let feeds = cx.new(|cx| FeedsWorkspace::new(feeds_model.clone(), window, cx));
        let newsletters = feeds_model.clone();
        // "Email this article" (backlog-rss R4.3) opens Compose, which the shell owns.
        let feeds_sub = cx.subscribe_in(
            &feeds,
            window,
            |this, _feeds, event: &FeedsEvent, window, cx| match event {
                FeedsEvent::EmailArticle { subject, body } => {
                    let draft = snail_core::compose::Draft {
                        subject: subject.clone(),
                        body_text: body.clone(),
                        ..Default::default()
                    };
                    crate::compose::open(this.mail.clone(), draft, cx);
                }
                FeedsEvent::UnreadChanged(unread) => {
                    this.feeds_unread = *unread;
                    this.update_badge(cx);
                }
                // Feeds archived a newsletter's issues or put them back (R9.2).
                FeedsEvent::MailMoved => {
                    this.reload(cx);
                    this.load_newsletter(cx);
                }
                FeedsEvent::OpenMessage(id) => {
                    this.workspace = WorkspaceMode::Mail;
                    this.open_message(*id, window, cx);
                    cx.notify();
                }
            },
        );
        feeds.update(cx, |feeds, cx| feeds.load_sources(cx));
        // A new-article notification (R7.1): "Open" shows it in Feeds, "Mark as read" doesn't
        // need the window.
        let feed_note_sub = cx.subscribe_in(
            &sync,
            window,
            |this, _hub, note: &FeedItemNotification, window, cx| {
                if note.mark_read {
                    if let Some(id) = note.id {
                        this.feeds
                            .update(cx, |feeds, cx| feeds.mark_read_from_notification(id, cx));
                    }
                    return;
                }
                this.workspace = WorkspaceMode::Feeds;
                if let Some(id) = note.id {
                    this.feeds
                        .update(cx, |feeds, cx| feeds.open_item(id, window, cx));
                }
                cx.activate(true);
                cx.notify();
            },
        );
        let settings_workspace = cx.new(|cx| {
            SettingsWorkspace::new(settings_model, sync.clone(), feeds_model, window, cx)
        });
        let settings_sub = cx.subscribe_in(
            &settings_workspace,
            window,
            |this, _settings, event: &SettingsEvent, window, cx| match event {
                SettingsEvent::AddGoogle => {
                    this.workspace = WorkspaceMode::Mail;
                    this.sync.update(cx, |hub, cx| hub.begin_reconnect(cx));
                    cx.notify();
                }
                SettingsEvent::OpenPgpManager => crate::pgp_keys::open(this.mail.clone(), cx),
                SettingsEvent::AddCalDav => {
                    this.workspace = WorkspaceMode::Calendar;
                    this.calendar
                        .update(cx, |calendar, cx| calendar.open_connect_caldav(window, cx));
                    cx.notify();
                }
                SettingsEvent::ExportCalendars => {
                    // The result shows under the calendar list.
                    this.workspace = WorkspaceMode::Calendar;
                    this.calendar
                        .update(cx, |calendar, cx| calendar.export_everything(cx));
                    cx.notify();
                }
                SettingsEvent::FeedsChanged => {
                    this.update_badge(cx);
                    this.feeds
                        .update(cx, |feeds, cx| feeds.settings_changed(cx));
                    if !settings::feeds_enabled(cx) && this.workspace == WorkspaceMode::Feeds {
                        this.workspace = WorkspaceMode::Mail;
                    }
                    cx.notify();
                }
            },
        );
        let general = settings::general(cx);
        let mail_scroll_bench = std::env::args().any(|arg| arg == "--bench-mail-scroll");
        let mut overlay = DevOverlay::new();
        if mail_scroll_bench {
            overlay.visible = true;
        }
        let saved_searches = mail.saved_searches();
        let mut shell = Self {
            focus,
            list_focus,
            reading_focus,
            _activation: activation,
            _focus_lost: focus_lost,
            overlay,
            _appearance: appearance,
            _search_sub: search_sub,
            mail,
            calendar_model,
            calendar,
            feeds,
            _feeds_sub: feeds_sub,
            settings_workspace,
            _settings_sub: settings_sub,
            workspace: if start_in_calendar {
                WorkspaceMode::Calendar
            } else {
                WorkspaceMode::Mail
            },
            mailboxes: Vec::new(),
            mailbox_accounts: Default::default(),
            selected_mailbox: 0,
            smart_mailbox: None,
            saved_searches,
            quick: Default::default(),
            action_menu: false,
            rows: Arc::new(Vec::new()),
            row_ids: Arc::new(Vec::new()),
            list_scroll: UniformListScrollHandle::new(),
            search_scroll: UniformListScrollHandle::new(),
            list_collapsed: false,
            list_loading: true,
            list_generation: 0,
            selection: Selection::new(),
            reading: None,
            pending_reading: None,
            reading_loading: false,
            sender_card_open: false,
            sender_card_busy: false,
            sender_card_status: None,
            remote_enabled: general.load_remote_images
                || std::env::var_os("SNAIL_REMOTE_IMAGES").is_some(),
            pending_remote: Vec::new(),
            pending_fonts: Vec::new(),
            remote_progress: None,
            remote_last_layout: None,
            remote_layout_scheduled: false,
            generation: 0,
            reading_scroll: ScrollHandle::new(),
            link_status: cx.new(|_| crate::html_view::LinkStatus::default()),
            inline_reply,
            inline_open: false,
            undo: None,
            group_threads: general.group_by_thread && !mail_scroll_bench,
            move_picker: None,
            tag_picker: None,
            row_tags: Default::default(),
            time_scope: None,
            month_picker: None,
            picker_generation: 0,
            year_stats_cache: HashMap::new(),
            month_detail: None,
            detail_generation: 0,
            event_narrow: None,
            person_narrow: None,
            search_input,
            search_query: String::new(),
            search_suggestions: None,
            suggestion_generation: 0,
            search: None,
            search_generation: 0,
            remote_search_generation: 0,
            palette_input,
            palette_query: String::new(),
            palette_results: Vec::new(),
            palette_selected: 0,
            palette_generation: 0,
            palette_open: false,
            _palette_sub: palette_sub,
            app_menu_open: false,
            app_menu_scroll: ScrollHandle::new(),
            reading_id: None,
            reading_selection: String::new(),
            reading_reply_marked: false,
            attachments_status: None,
            preview: None,
            preview_requests: 0,
            forced_message: None,
            html_width: None,
            html_relayout: None,
            html_relayout_due: false,
            sync,
            _sync_sub: sync_sub,
            _open_sub: open_sub,
            _notification_triage_sub: notification_triage_sub,
            _open_calendar_sub: open_calendar_sub,
            _reminder_notice_sub: reminder_notice_sub,
            _day_plan_notice_sub: day_plan_notice_sub,
            _timeline_notice_sub: timeline_notice_sub,
            _glance_sub: glance_sub,
            _external_sub: external_sub,
            _badge_prefs_sub: badge_prefs_sub,
            _show_mail_sub: show_mail_sub,
            _feed_note_sub: feed_note_sub,
            newsletters,
            newsletter: None,
            mail_unread: 0,
            feeds_unread: 0,
            sync_details_open: false,
            archiver: cx.new(crate::compression_view::ArchiverIcon::new),
            compression: None,
            quick_add: None,
            _calendar_request_sub: calendar_request_sub,
            _calendar_undo_sub: calendar_undo_sub,
            onboarding: None,
            _onboarding_sub: None,
            mark_read: None,
            send_failed: 0,
            stuck_sends: Vec::new(),
            send_pending: 0,
            scheduled_open: false,
            followup_enabled: false,
            hygiene_error: None,
            mail_scroll_bench,
            mail_scroll_bench_started: None,
            mail_scroll_bench_reported: false,
            mail_draws: crate::frame_stats::FrameWindow::default(),
        };
        shell.reload(cx);
        shell.rebuild_palette(cx);
        if settings::feeds_enabled(cx) {
            shell.feeds.update(cx, |feeds, cx| feeds.sync_mail(cx));
        }
        // Development: open Feeds at launch (`SNAIL_OPEN_FEEDS=1`, `=article` or `=add`).
        if settings::feeds_enabled(cx)
            && let Ok(value) = std::env::var("SNAIL_OPEN_FEEDS")
        {
            shell.workspace = WorkspaceMode::Feeds;
            shell
                .feeds
                .update(cx, |feeds, cx| feeds.dev_open(&value, window, cx));
            // `=settings` shows Settings → Feeds; `=goto` the palette's feed list.
            match value.as_str() {
                "settings" => {
                    shell.workspace = WorkspaceMode::Settings;
                    shell
                        .settings_workspace
                        .update(cx, |settings, cx| settings.dev_show_feeds(cx));
                }
                // `=message:<id>` opens that message in Mail, as "Open in Mail" does.
                message if message.starts_with("message:") => {
                    if let Ok(id) = message["message:".len()..].parse() {
                        shell.workspace = WorkspaceMode::Mail;
                        shell.open_message(id, window, cx);
                    }
                }
                // `=accounts` shows Settings → Accounts (offline history, backlog E20.2).
                "accounts" => {
                    shell.workspace = WorkspaceMode::Settings;
                }
                "advanced" => {
                    shell.workspace = WorkspaceMode::Settings;
                    shell
                        .settings_workspace
                        .update(cx, |settings, cx| settings.dev_show_advanced(cx));
                }
                "calendar-settings" => {
                    shell.workspace = WorkspaceMode::Settings;
                    shell
                        .settings_workspace
                        .update(cx, |settings, cx| settings.dev_show_calendar(window, cx));
                }
                "appearance" => {
                    shell.workspace = WorkspaceMode::Settings;
                    shell
                        .settings_workspace
                        .update(cx, |settings, _| settings.dev_show_appearance());
                }
                "storage" => {
                    shell.workspace = WorkspaceMode::Settings;
                    shell
                        .settings_workspace
                        .update(cx, |settings, cx| settings.dev_show_storage(cx));
                }
                "goto" => {
                    shell.execute_command(CommandId::FeedsGoToFeed, window, cx);
                }
                _ => {}
            }
        }
        // Development: quick add at launch with some text (`SNAIL_QUICK_ADD="..."`, C3.3).
        if let Ok(text) = std::env::var("SNAIL_QUICK_ADD")
            && !text.is_empty()
        {
            shell.open_quick_add(
                crate::quick_add::QuickAddContext {
                    prefill: text,
                    ..Default::default()
                },
                window,
                cx,
            );
        }
        // Development: open the Compression window at launch (`SNAIL_OPEN_COMPRESSION=1`, E26).
        if std::env::var("SNAIL_OPEN_COMPRESSION").is_ok_and(|value| !value.is_empty()) {
            shell.open_compression(window, cx);
        }
        // Development: open Calendar at launch (`SNAIL_OPEN_CALENDAR=1`), optionally with a
        // sheet: `=new`, `=subscribe`, `=caldav` or `=menu`.
        if let Ok(value) = std::env::var("SNAIL_OPEN_CALENDAR")
            && !value.is_empty()
        {
            shell.workspace = WorkspaceMode::Calendar;
            shell
                .calendar
                .update(cx, |calendar, cx| calendar.dev_open(&value, window, cx));
        }
        // Development: open a month scope at launch (`SNAIL_OPEN_MONTH=2023-11`, or
        // `2023-11-16` for one day), so the month view can be checked without input.
        if settings::mail_by_month(cx)
            && let Ok(value) = std::env::var("SNAIL_OPEN_MONTH")
        {
            let parts: Vec<u32> = value
                .split('-')
                .filter_map(|part| part.parse().ok())
                .collect();
            if let [year, month, rest @ ..] = parts.as_slice()
                && let Some(month) = YearMonth::new(*year as i32, *month)
            {
                shell.set_time_scope(
                    Some(TimeScope {
                        month,
                        day: rest.first().copied(),
                    }),
                    cx,
                );
            }
        }
        // Harvest contacts once on the background executor so autocomplete has data (E7.3).
        {
            let mail = shell.mail.clone();
            cx.background_executor()
                .spawn_guarded(async move {
                    mail.harvest_contacts();
                })
                .detach();
        }
        // Previews stored with CSS in them are re-derived once; show the fixed ones straight away.
        {
            let mail = shell.mail.clone();
            let repair = cx
                .background_executor()
                .spawn_guarded(async move { mail.repair_previews() });
            cx.spawn(async move |this, cx| {
                let repaired = repair.await;
                if repaired > 0 {
                    log::info!("repaired {repaired} message preview(s)");
                    this.update(cx, |this, cx| {
                        this.reload(cx);
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
        shell
    }

    /// Read the complete mailbox metadata on the background executor. A generation guard prevents
    /// a slow previous mailbox from replacing a newer selection (E5.12 / §2).
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.list_generation = self.list_generation.wrapping_add(1);
        let generation = self.list_generation;
        self.list_loading = true;
        let mail = self.mail.clone();
        let selected = self.selected_mailbox;
        let selected_id = self.mailboxes.get(selected).map(|row| row.id);
        let group_threads = self.group_threads;
        let task = cx.background_executor().spawn_guarded(async move {
            Some(mail.list_snapshot(selected, selected_id, group_threads, LIST_LIMIT))
        });
        cx.spawn(async move |this, cx| {
            let snapshot = task.await;
            this.update(cx, |this, cx| {
                if this.list_generation != generation {
                    return;
                }
                this.list_loading = false;
                // Reading the list hit a bug of Snail's own. Keep showing the one there was.
                let Some(snapshot) = snapshot else {
                    cx.notify();
                    return;
                };
                if snapshot.rolled_back > 0 {
                    this.undo = Some(UndoBar {
                        ops: Vec::new(),
                        label: trn!(
                            snapshot.rolled_back,
                            "{count} change couldn’t be applied and was rolled back",
                            "{count} changes couldn’t be applied and were rolled back"
                        ),
                        at: Instant::now(),
                    });
                }
                let open = this.reading_id;
                this.mailboxes = snapshot.mailboxes;
                this.mailbox_accounts = snapshot.account_names;
                this.selected_mailbox = snapshot.selected_mailbox;
                this.send_failed = snapshot.send_failed;
                this.stuck_sends = snapshot.stuck_sends;
                this.send_pending = snapshot.send_pending;
                this.followup_enabled = snapshot.followup_enabled;
                if this.smart_mailbox == Some(crate::mail_model::SmartMailbox::FollowUp)
                    && !this.followup_enabled
                {
                    this.smart_mailbox = None;
                    this.search = None;
                }
                this.mail_unread = this
                    .mailboxes
                    .iter()
                    .filter(|mailbox| mailbox.kind == "inbox")
                    .map(|mailbox| mailbox.unread)
                    .sum();
                this.update_badge(cx);
                if this.search.is_none() {
                    this.row_tags = Arc::new(snapshot.tags);
                }
                this.rows = Arc::new(snapshot.rows);
                this.row_ids = Arc::new(this.rows.iter().map(|row| row.id).collect());
                log::info!(
                    "shell: {} mailboxes; {} messages in mailbox #{}",
                    this.mailboxes.len(),
                    this.rows.len(),
                    this.selected_mailbox
                );
                // The month rail counts the open mailbox: refresh it with the mailboxes, which
                // also keeps it current as mail syncs in (E21.5).
                this.year_stats_cache.clear();
                if this.time_scope.is_some() {
                    this.load_month_detail(cx);
                }
                if this.search.is_some() {
                    this.run_search(cx);
                    cx.notify();
                    return;
                }
                this.selection.reconcile(&this.row_ids);
                if this.selection.cursor().is_none()
                    && let Some(first) = this.row_ids.first()
                {
                    this.selection.select_in(&this.row_ids, *first);
                }
                if this.selection.cursor() != open || this.reading.is_none() {
                    this.load_reading(cx);
                }
                this.rebuild_palette(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Sync changed the store: refresh metadata in the background and keep the open reading pane
    /// unless reconciliation moves its stable id.
    /// Optional categories join the same native badge as inbox unread.
    fn update_badge(&self, cx: &App) {
        let feeds = settings::feeds(cx);
        let feed_count = (feeds.show && feeds.in_badge).then_some(self.feeds_unread);
        crate::background::show_badge(self.mail_unread, feed_count, cx);
    }

    /// "Use Calendar on this computer" from the connect screen (backlog-calendar C1.2).
    fn use_without_account(&mut self, cx: &mut Context<Self>) {
        self.workspace = WorkspaceMode::Calendar;
        let model = self.calendar_model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.ensure_standalone_calendar(chrono::Utc::now().timestamp())
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                log::warn!("could not make a local calendar: {error:#}");
            }
            this.update(cx, |this, cx| {
                this.calendar.update(cx, |calendar, cx| calendar.reload(cx));
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn sync_refresh(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.reload(cx);
        // New mail may be a newsletter's next issue (backlog-rss R9).
        if settings::feeds_enabled(cx) {
            self.feeds.update(cx, |feeds, cx| feeds.sync_mail(cx));
        }
    }

    fn select_mailbox(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_saved_search(window, cx);
        self.person_narrow = None;
        self.selected_mailbox = index;
        self.smart_mailbox = None;
        self.selection = Selection::new();
        self.list_scroll
            .scroll_to_item_strict(0, ScrollStrategy::Top);
        self.reload(cx);
        // A month scope follows the user into the next mailbox (E21.3).
        if self.time_scope.is_some() {
            self.month_picker = None;
            self.event_narrow = None;
            self.load_month_detail(cx);
        }
        if self.time_scope.is_some() || self.search.is_some() || self.has_quick_scope() {
            self.run_search(cx);
        }
    }

    /// Select a message that may not be a row of the list — a collapsed row of the thread view
    /// (E8.2) — and open it.
    fn select_message(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.action_menu = false;
        self.selection.select(id);
        let _ = window;
        self.load_reading(cx);
        cx.notify();
    }

    fn return_to_list(&mut self, cx: &mut Context<Self>) {
        self.selection = Selection::new();
        self.reading = None;
        self.reading_id = None;
        self.pending_reading = None;
        self.reading_loading = false;
        self.mark_read = None;
        self.list_collapsed = false;
        cx.notify();
    }

    fn tick_mail_scroll_benchmark(&mut self) {
        if !self.mail_scroll_bench || self.mail_scroll_bench_reported || self.rows.len() < 200_000 {
            return;
        }
        let started = *self
            .mail_scroll_bench_started
            .get_or_insert_with(Instant::now);
        let elapsed = started.elapsed();
        let item = ((elapsed.as_secs_f64() * 4_000.0)
            / f64::from(snail_ui::text::message_row_height())) as usize;
        self.list_scroll.scroll_to_item_strict(
            item.min(self.rows.len().saturating_sub(1)),
            ScrollStrategy::Top,
        );
        if elapsed >= Duration::from_secs(6) {
            self.mail_scroll_bench_reported = true;
            log::info!(
                "E5.12 mail-scroll: rows={} speed=4000px/s draw_p50={:.3}ms draw_p99={:.3}ms",
                self.rows.len(),
                self.mail_draws.percentile_ms(50.0).unwrap_or(f64::NAN),
                self.mail_draws.percentile_ms(99.0).unwrap_or(f64::NAN),
            );
        }
    }

    fn rebuild_palette(&mut self, cx: &mut Context<Self>) {
        let mailboxes = self
            .mailboxes
            .iter()
            .map(|mailbox| NamedTarget {
                id: mailbox.id,
                title: words::mailbox(&mailbox.name),
            })
            .collect::<Vec<_>>();
        let calendars = self
            .calendar_model
            .calendars()
            .into_iter()
            .map(|calendar| NamedTarget {
                id: calendar.id,
                title: calendar.name,
            })
            .collect::<Vec<_>>();
        let today = snail_ui::calendar::CivilDate::from_naive(chrono::Local::now().date_naive());
        let (feeds, feed_folders) = if settings::feeds_enabled(cx) {
            self.feeds.read(cx).palette_targets()
        } else {
            (Vec::new(), Vec::new())
        };
        self.palette_results = snail_ui::palette::candidates_with_feeds(
            &self.palette_query,
            &mailboxes,
            &calendars,
            settings::feeds_enabled(cx).then_some(snail_ui::palette::FeedTargets {
                feeds: &feeds,
                folders: &feed_folders,
            }),
            today,
        );
        if !settings::feeds_enabled(cx) {
            self.palette_results
                .retain(|candidate| match candidate.target {
                    PaletteTarget::Command(id) => command(id).enable != EnableGuard::FeedsEnabled,
                    _ => true,
                });
        }
        if settings::mail_by_month(cx) {
            // E21.8: "mar 2021" goes straight to that month's mail.
            if let Some(month) = snail_ui::palette::month_candidate(&self.palette_query, today) {
                self.palette_results.insert(0, month);
            }
        } else {
            // Experimental commands stay out of sight until switched on.
            self.palette_results
                .retain(|candidate| match candidate.target {
                    PaletteTarget::Command(id) => command(id).enable != EnableGuard::Experimental,
                    _ => true,
                });
        }
        // Event lookup includes recurrence expansion. Keep it off the UI thread and avoid
        // showing hits from an earlier query if the user is still typing.
        self.palette_generation += 1;
        let query = self.palette_query.trim().to_string();
        let lower = query.to_lowercase();
        let search_only = lower.starts_with("go to reminder ");
        let reminder_query = if search_only {
            query["go to reminder ".len()..].trim().to_string()
        } else {
            query.clone()
        };
        if search_only {
            self.palette_results = vec![snail_ui::palette::reminder_search_candidate(
                &reminder_query,
            )];
        }
        if self.palette_open && query.chars().count() >= 2 {
            let generation = self.palette_generation;
            let model = self.calendar_model.clone();
            let executor = cx.background_executor().clone();
            let timer = executor.timer(std::time::Duration::from_millis(100));
            cx.spawn(async move |this, cx| {
                timer.await;
                let active = this
                    .update(cx, |this, _| {
                        this.palette_open && this.palette_generation == generation
                    })
                    .unwrap_or(false);
                if !active {
                    return;
                }
                let query_for_reminders = reminder_query.clone();
                let (events, reminders) = executor
                    .spawn(async move {
                        let events = if search_only {
                            Vec::new()
                        } else {
                            model
                                .search_event_titles(&query, chrono::Utc::now().timestamp(), 5)
                                .unwrap_or_else(|error| {
                                    log::warn!("event search failed: {error:#}");
                                    Vec::new()
                                })
                        };
                        let reminders = model
                            .search_reminders(&query_for_reminders, 5)
                            .unwrap_or_else(|error| {
                                log::warn!("reminder search failed: {error:#}");
                                Vec::new()
                            });
                        (events, reminders)
                    })
                    .await;
                this.update(cx, |this, cx| {
                    if !this.palette_open || this.palette_generation != generation {
                        return;
                    }
                    let at = this
                        .palette_results
                        .iter()
                        .position(|candidate| candidate.detail == "Search")
                        .unwrap_or(this.palette_results.len());
                    let zone = crate::settings::calendar(cx)
                        .timezone
                        .unwrap_or_else(crate::calendar_model::CalendarModel::local_timezone);
                    let mut found: Vec<_> = events
                        .into_iter()
                        .map(|hit| {
                            snail_ui::palette::event_candidate(
                                format!("{} · {}", hit.title, hit.when(&zone)),
                                hit.event_id,
                                hit.start_utc,
                            )
                        })
                        .collect();
                    found.extend(reminders.into_iter().map(|hit| {
                        let mut title = hit.title;
                        if let Some(due) = hit.due {
                            let due = due.in_zone(&zone);
                            title.push_str(&format!(" · {}", words::date(&due.date, "%b %-d")));
                        }
                        snail_ui::palette::reminder_candidate(title, hit.id)
                    }));
                    if !search_only && !reminder_query.is_empty() {
                        found.push(snail_ui::palette::reminder_search_candidate(
                            &reminder_query,
                        ));
                    }
                    if this.palette_selected > at {
                        this.palette_selected += found.len();
                    }
                    this.palette_results.splice(at..at, found);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        if self.palette_selected >= self.palette_results.len() {
            self.palette_selected = self.palette_results.len().saturating_sub(1);
        }
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.app_menu_open = false;
        self.palette_query.clear();
        self.palette_selected = 0;
        self.rebuild_palette(cx);
        let input = self.palette_input.clone();
        input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn step_palette(&mut self, direction: i32, cx: &mut Context<Self>) {
        if self.palette_results.is_empty() {
            return;
        }
        let last = self.palette_results.len() - 1;
        self.palette_selected = if direction < 0 {
            self.palette_selected.saturating_sub(1)
        } else {
            (self.palette_selected + 1).min(last)
        };
        cx.notify();
    }

    fn activate_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(candidate) = self.palette_results.get(self.palette_selected).cloned() else {
            return;
        };
        self.palette_open = false;
        match candidate.target {
            PaletteTarget::Command(CommandId::OpenPalette) => {
                window.focus(&self.focus, cx);
            }
            PaletteTarget::Command(id) => {
                window.focus(&self.focus, cx);
                self.execute_command(id, window, cx);
            }
            PaletteTarget::Mailbox(id) => {
                self.workspace = WorkspaceMode::Mail;
                if let Some(index) = self.mailboxes.iter().position(|mailbox| mailbox.id == id) {
                    self.select_mailbox(index, window, cx);
                }
                window.focus(&self.list_focus, cx);
            }
            PaletteTarget::Calendar(id) => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar
                    .update(cx, |calendar, cx| calendar.show_calendar(id, cx));
                window.focus(&self.focus, cx);
            }
            PaletteTarget::Event(event_id, occurrence) => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar.update(cx, |calendar, cx| {
                    calendar.open_event(event_id, occurrence, window, cx)
                });
            }
            PaletteTarget::Reminder(id) => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar.update(cx, |calendar, cx| {
                    calendar.open_reminder_from_search(id, window, cx)
                });
            }
            PaletteTarget::SearchReminders(query) => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar.update(cx, |calendar, cx| {
                    calendar.find_reminders(&query, window, cx)
                });
            }
            PaletteTarget::Date(date) => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar
                    .update(cx, |calendar, cx| calendar.go_to_date(date, cx));
                window.focus(&self.focus, cx);
            }
            PaletteTarget::Month(year, month) => {
                self.workspace = WorkspaceMode::Mail;
                if let Some(month) = YearMonth::new(year, month) {
                    self.set_time_scope(Some(TimeScope::month(month)), cx);
                }
                window.focus(&self.list_focus, cx);
            }
            PaletteTarget::Feed(id) | PaletteTarget::FeedFolder(id) => {
                self.workspace = WorkspaceMode::Feeds;
                let source = match candidate.target {
                    PaletteTarget::Feed(_) => crate::feeds_view::Source::Feed(id),
                    _ => crate::feeds_view::Source::Folder(id),
                };
                self.feeds
                    .update(cx, |feeds, cx| feeds.show_source(source, window, cx));
            }
            PaletteTarget::SearchFeeds(text) => {
                self.workspace = WorkspaceMode::Feeds;
                self.feeds
                    .update(cx, |feeds, cx| feeds.search_for(&text, window, cx));
            }
            PaletteTarget::SearchMail(text) => {
                self.workspace = WorkspaceMode::Mail;
                let input = self.search_input.clone();
                input.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
                self.search_query = text;
                self.run_search(cx);
                window.focus(&self.list_focus, cx);
            }
        }
        cx.notify();
    }

    fn command_enabled(&self, id: CommandId, cx: &App) -> bool {
        if id == CommandId::AddToReminders {
            return self.workspace == WorkspaceMode::Mail
                && (self.reading_id.is_some() || self.selection.cursor().is_some());
        }
        match command(id).enable {
            EnableGuard::Always => true,
            EnableGuard::HasMessages => self
                .search
                .as_ref()
                .map_or(!self.rows.is_empty(), |search| !search.hits.is_empty()),
            EnableGuard::HasSelection => self.selection.cursor().is_some(),
            EnableGuard::HasReading => self.reading.is_some(),
            EnableGuard::ComposeOpen => false,
            EnableGuard::EventEditorOpen => self.calendar.read(cx).has_editor(),
            EnableGuard::Experimental => settings::mail_by_month(cx),
            EnableGuard::FeedsEnabled => settings::feeds_enabled(cx),
        }
    }

    fn execute_command(
        &mut self,
        id: CommandId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // Whatever runs closes the menu, and Escape does only that.
        if std::mem::take(&mut self.app_menu_open) {
            cx.notify();
            if id == CommandId::Cancel {
                return true;
            }
        }
        if self.compression.is_some()
            && matches!(id, CommandId::Cancel | CommandId::ShowCompressionActivity)
        {
            self.close_compression(window, cx);
            return true;
        }
        if self.quick_add.is_some() {
            if matches!(id, CommandId::Cancel | CommandId::QuickAddReminder) {
                self.close_quick_add(window, cx);
                return true;
            }
            // Typing in quick add; nothing else runs underneath it.
            return false;
        }
        if self.palette_open {
            match id {
                CommandId::PalettePrevious => self.step_palette(-1, cx),
                CommandId::PaletteNext => self.step_palette(1, cx),
                CommandId::PaletteConfirm => self.activate_palette(window, cx),
                CommandId::Cancel => self.close_palette(window, cx),
                CommandId::OpenPalette => self.close_palette(window, cx),
                _ => return false,
            }
            return true;
        }
        if self.move_picker.is_some() {
            match id {
                CommandId::PreviousMessage => self.move_picker_step(-1),
                CommandId::NextMessage => self.move_picker_step(1),
                CommandId::ConfirmSelection => self.commit_move(window, cx),
                CommandId::Cancel => self.move_picker = None,
                _ => return false,
            }
            cx.notify();
            return true;
        }
        if self.tag_picker.is_some() {
            return self.tag_picker_command(id, window, cx);
        }
        if !self.command_enabled(id, cx) {
            return false;
        }
        // In Feeds, Escape closes its sheets first and Cmd-F searches articles, not mail.
        if self.workspace == WorkspaceMode::Feeds
            && matches!(id, CommandId::Cancel | CommandId::FocusSearch)
            && self.feeds.update(cx, |feeds, cx| feeds.run(id, window, cx))
        {
            return true;
        }

        let ids: Vec<i64> = match &self.search {
            Some(search) => search.hits.iter().map(|hit| hit.id).collect(),
            None => self.rows.iter().map(|row| row.id).collect(),
        };
        match id {
            CommandId::PreviousMessage => {
                self.selection.move_by(-1, &ids);
                self.reveal_cursor();
                self.load_reading(cx);
            }
            CommandId::NextMessage => {
                self.selection.move_by(1, &ids);
                self.reveal_cursor();
                self.load_reading(cx);
            }
            CommandId::PreviousUnread | CommandId::NextUnread => {
                if !self.step_to_unread(id == CommandId::NextUnread, &ids, cx) {
                    return false;
                }
            }
            CommandId::GetNewMail => self.sync.update(cx, |hub, cx| hub.sync_now(cx)),
            CommandId::ConfirmSelection => return false,
            CommandId::Compose => crate::compose::open(self.mail.clone(), Default::default(), cx),
            CommandId::Reply => self.compose_reply(false, false, window, cx),
            CommandId::ReplyAll => self.compose_reply(true, false, window, cx),
            CommandId::SelectAllMail => self.selection.select_all(&ids),
            CommandId::MarkAllMailRead => self.mark_all_mail_read(cx),
            CommandId::ToggleFlagged => self.toggle_mail_flag(window, cx),
            CommandId::OpenMessageWindow => {
                if let Some(id) = self.selection.cursor() {
                    self.show_message_window(id, cx);
                }
            }
            CommandId::ViewSource
            | CommandId::SaveEml
            | CommandId::PrintMail
            | CommandId::SaveMailPdf
            | CommandId::ForwardAttached
            | CommandId::EditAsNew
            | CommandId::RedirectMessage => self.extra_message_action(id, window, cx),
            CommandId::Junk => self.change_junk(true, window, cx),
            CommandId::NotJunk => self.change_junk(false, window, cx),
            CommandId::ManageMailboxes => self.show_folder_manager(cx),
            CommandId::Forward => self.compose_forward(cx),
            CommandId::Trash => self.triage_selection(
                snail_core::triage::TriageAction::Trash,
                "Trashed",
                window,
                cx,
            ),
            CommandId::Archive => self.triage_selection(
                snail_core::triage::TriageAction::Archive,
                "Archived",
                window,
                cx,
            ),
            CommandId::ArchiveConversation => self.archive_thread(window, cx),
            CommandId::ToggleRead => self.toggle_read(window, cx),
            CommandId::MoveToMailbox => self.open_move_picker(false, cx),
            CommandId::CopyToMailbox => self.open_move_picker(true, cx),
            CommandId::TagMessages => self.open_tag_picker(cx),
            CommandId::ToggleThreadGrouping => {
                self.group_threads = !self.group_threads;
                self.reload(cx);
            }
            CommandId::ToggleRemoteImages => {
                self.remote_enabled = !self.remote_enabled;
                self.load_reading(cx);
            }
            CommandId::ToggleBodyPreference => {
                settings::toggle_body_preference(cx);
                self.load_reading(cx);
            }
            CommandId::FocusSearch => {
                self.workspace = WorkspaceMode::Mail;
                self.focus_search(window, cx);
            }
            CommandId::OpenPalette => self.open_palette(window, cx),
            CommandId::SaveEvent => self
                .calendar
                .update(cx, |calendar, cx| calendar.save_open_editor(window, cx)),
            CommandId::Cancel => {
                if self.calendar.read(cx).has_editor() {
                    self.calendar
                        .update(cx, |calendar, cx| calendar.cancel_open_editor(cx));
                    // Back to the calendar, so its keys work again (C2.1).
                    let focus = self.calendar.read(cx).focus_handle();
                    window.focus(&focus, cx);
                } else if self.sender_card_open {
                    self.sender_card_open = false;
                    cx.notify();
                } else if self.month_picker.is_some() {
                    self.month_picker = None;
                    cx.notify();
                } else if !self.search_query.trim().is_empty() {
                    self.clear_search(window, cx);
                } else if self.time_scope.is_some() {
                    // E21.8: Esc clears the month once the text query is gone.
                    self.set_time_scope(None, cx);
                } else if self.search.is_some() {
                    self.clear_search(window, cx);
                } else {
                    return false;
                }
            }
            CommandId::GoToMonth => {
                self.workspace = WorkspaceMode::Mail;
                if self.month_picker.is_none() {
                    self.toggle_month_picker(cx);
                }
            }
            // E21.8: `[` / `]` step the month only while one is in scope.
            CommandId::PreviousMonth | CommandId::NextMonth => {
                if self.time_scope.is_none() {
                    return false;
                }
                self.step_time_scope(if id == CommandId::NextMonth { 1 } else { -1 }, cx);
            }
            CommandId::CycleAppearance => {
                let next = settings::pref(cx).next();
                settings::set(next, cx);
            }
            CommandId::TextLarger => settings::step_message_size(1, cx),
            CommandId::TextSmaller => settings::step_message_size(-1, cx),
            CommandId::TextActualSize => settings::step_message_size(0, cx),
            CommandId::ToggleDiagnostics => self.overlay.toggle(),
            CommandId::ShowCompressionActivity => self.open_compression(window, cx),
            CommandId::QuickAddReminder | CommandId::CalendarQuickAdd => {
                let context = if id == CommandId::CalendarQuickAdd {
                    self.calendar.read(cx).quick_add_context()
                } else {
                    Default::default()
                };
                self.open_quick_add(context, window, cx)
            }
            CommandId::GoToReminder => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar
                    .update(cx, |calendar, cx| calendar.find_reminders("", window, cx));
            }
            CommandId::AddToReminders => self.add_message_to_reminders(window, cx),
            // C2.1: the Calendar's own keys; from the palette elsewhere, go to Calendar first.
            CommandId::CalendarNewEvent
            | CommandId::CalendarQuickAddEvent
            | CommandId::CalendarToday
            | CommandId::CalendarPrevious
            | CommandId::CalendarNext
            | CommandId::CalendarMonthView
            | CommandId::CalendarWeekView
            | CommandId::CalendarThreeDayView
            | CommandId::CalendarDayView
            | CommandId::CalendarAgendaView
            | CommandId::CalendarTimelineView
            | CommandId::CalendarPreviousEvent
            | CommandId::CalendarNextEvent
            | CommandId::CalendarGoToDate
            | CommandId::CalendarSearch
            | CommandId::CalendarOpenEvent
            | CommandId::CalendarDeleteEvent
            | CommandId::CalendarDuplicateEvent
            | CommandId::CalendarCopyEvent
            | CommandId::CalendarPasteEvent
            | CommandId::CalendarUndo
            | CommandId::CalendarShortcuts => {
                self.workspace = WorkspaceMode::Calendar;
                let handled = self
                    .calendar
                    .update(cx, |calendar, cx| calendar.run(id, window, cx));
                cx.notify();
                return handled;
            }
            CommandId::ShowMail => self.workspace = WorkspaceMode::Mail,
            CommandId::ShowCalendar => self.workspace = WorkspaceMode::Calendar,
            CommandId::ShowFeeds => {
                if !settings::feeds_enabled(cx) {
                    return false;
                }
                self.workspace = WorkspaceMode::Feeds;
                self.feeds
                    .update(cx, |feeds, cx| feeds.activate(window, cx));
            }
            CommandId::FeedsGoToFeed => {
                if !settings::feeds_enabled(cx) {
                    return false;
                }
                // The palette, showing every feed: "feed" matches them all by kind.
                self.open_palette(window, cx);
                self.palette_query = "feed ".into();
                let input = self.palette_input.clone();
                input.update(cx, |state, cx| state.set_value("feed ", window, cx));
                self.rebuild_palette(cx);
                return true;
            }
            CommandId::FeedsPreviousArticle
            | CommandId::FeedsNextArticle
            | CommandId::FeedsNextUnread
            | CommandId::FeedsToggleRead
            | CommandId::FeedsToggleStar
            | CommandId::FeedsOpenInBrowser
            | CommandId::FeedsFullArticle
            | CommandId::FeedsPreviousUnread
            | CommandId::FeedsScrollOrNextUnread
            | CommandId::FeedsRefresh
            | CommandId::FeedsMarkAllRead
            | CommandId::FeedsMarkAboveRead
            | CommandId::FeedsMarkBelowRead
            | CommandId::FeedsAddFeed => {
                if !settings::feeds_enabled(cx) {
                    return false;
                }
                // From the palette in another workspace: go to Feeds first.
                if self.workspace != WorkspaceMode::Feeds {
                    self.workspace = WorkspaceMode::Feeds;
                    self.feeds
                        .update(cx, |feeds, cx| feeds.activate(window, cx));
                }
                return self.feeds.update(cx, |feeds, cx| feeds.run(id, window, cx));
            }
            CommandId::ShowSettings => self.workspace = WorkspaceMode::Settings,
            CommandId::Quit => cx.quit(),
            CommandId::Send
            | CommandId::PalettePrevious
            | CommandId::PaletteNext
            | CommandId::PaletteConfirm => return false,
        }
        cx.notify();
        true
    }

    fn load_reading(&mut self, cx: &mut Context<Self>) {
        self.sender_card_open = false;
        self.sender_card_busy = false;
        self.sender_card_status = None;
        self.attachments_status = None;
        self.close_preview(cx);
        self.link_status.update(cx, |status, cx| status.clear(cx));
        self.reading_selection.clear();
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.pending_remote.clear();
        self.pending_fonts.clear();
        if let Some(progress) = self.remote_progress.take() {
            progress
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.pending_reading = None;
        self.reading_reply_marked = false;
        self.reading_scroll.set_offset(point(px(0.0), px(0.0)));
        let Some(id) = self.selection.cursor() else {
            self.reading = None;
            self.reading_id = None;
            self.reading_loading = false;
            self.mark_read = None;
            cx.notify();
            return;
        };
        self.reading_id = Some(id);
        self.reading = None;
        self.reading_loading = true;
        self.load_newsletter(cx);
        let mail = self.mail.clone();
        let timeline = settings::mail_by_month(cx).then(|| self.calendar_model.clone());
        let preference = settings::body_preference(cx);
        let task = cx.background_executor().spawn_guarded(async move {
            (
                mail.reading_source(id, preference),
                timeline.is_some_and(|model| model.timeline_reply_mark(id)),
            )
        });
        cx.spawn(async move |this, cx| {
            let (source, reply_marked) = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation || this.reading_id != Some(id) {
                    return;
                }
                this.reading_loading = false;
                this.reading_reply_marked = reply_marked;
                this.pending_reading = source.map(|source| (generation, source));
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn apply_pending_reading(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((generation, source)) = self.pending_reading.take() else {
            return;
        };
        if generation != self.generation || self.reading_id != Some(source.row.id) {
            return;
        }
        self.reading = self.build_reading(source, window, cx);
        self.schedule_mark_read(cx);
        self.schedule_pgp_analysis(cx);
        self.schedule_remote_images(cx);
    }

    fn schedule_remote_images(&mut self, cx: &mut Context<Self>) {
        // If a message has remote images and the user has unblocked them, fetch on the background
        // executor; the result lands in `pending_remote` and is applied on the next render (E6.8).
        let sender_allowed = self
            .reading
            .as_ref()
            .and_then(|reading| reading.sender_addr.as_deref())
            .is_some_and(|sender| settings::always_load_images_from(sender, cx));
        if !self.remote_enabled && !sender_allowed && self.forced_message != self.selection.cursor()
        {
            return;
        }
        // Already fetching for this message: a second pass would queue the same URLs again.
        if self
            .remote_progress
            .as_ref()
            .is_some_and(|progress| progress.generation == self.generation && !progress.finished)
        {
            return;
        }
        // Web fonts are remote content too, so they load under exactly the same rule.
        let (urls, fonts) = match &self.reading {
            Some(Reading {
                body: BodyKind::Html {
                    document, images, ..
                },
                ..
            }) => {
                let fonts = snail_core::webfont::font_requests(document);
                let font_tokens: std::collections::HashSet<&str> = fonts
                    .iter()
                    .flat_map(|font| font.sources.iter().map(|(token, _)| token.as_str()))
                    .collect();
                let urls = document
                    .remote_resources
                    .iter()
                    .filter(|resource| !font_tokens.contains(resource.token.as_str()))
                    .map(|resource| (resource.token.clone(), resource.url.clone()))
                    .filter(|(token, _)| !images.contains(token))
                    .collect::<Vec<_>>();
                let fonts = fonts
                    .into_iter()
                    .filter(|font| !images.contains(&font.sources[0].0))
                    .collect::<Vec<_>>();
                (urls, fonts)
            }
            _ => (Vec::new(), Vec::new()),
        };
        if !urls.is_empty() || !fonts.is_empty() {
            log::info!(
                "html: fetching {} remote image(s) and {} font(s)",
                urls.len(),
                fonts.len()
            );
            self.fetch_remote(urls, fonts, cx);
        }
    }

    /// PGP parsing, certificate policy and decryption are always off the UI thread. The task
    /// returns display-only memory; it never writes decrypted bytes through `MailModel`'s store.
    fn schedule_pgp_analysis(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.reading_id else { return };
        if self
            .reading
            .as_ref()
            .is_some_and(|reading| reading.smime != snail_services::smime::Status::None)
        {
            return;
        }
        let Some(raw) = self.reading.as_ref().map(|reading| reading.raw.clone()) else {
            return;
        };
        let mail = self.mail.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let result = mail.analyze_pgp(raw.as_slice());
            let display_plain = result.plaintext.as_deref().and_then(|plaintext| {
                snail_core::mime::parse_raw(plaintext)
                    .ok()
                    .and_then(|parsed| parsed.plain)
                    .or_else(|| String::from_utf8(plaintext.to_vec()).ok())
            });
            Some((result.state, display_plain))
        });
        cx.spawn(async move |this, cx| {
            let Some((state, display_plain)) = task.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.reading_id != Some(id) {
                    return;
                }
                if let Some(reading) = &mut this.reading {
                    reading.crypto = state;
                    if let Some(plain) = display_plain {
                        reading.body = plain_body(plain);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Show one message, wherever it is filed: a clicked notification (E16.8). Leaves any search,
    /// switches to the message's mailbox, selects it, and brings the window forward.
    fn open_message(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.time_scope = None;
        self.month_picker = None;
        self.month_detail = None;
        self.event_narrow = None;
        if self.search.is_some() {
            self.clear_search(window, cx);
        }
        if let Some(mailbox) = self.mail.mailbox_of(id) {
            if let Some(index) = self.mailboxes.iter().position(|row| row.id == mailbox) {
                self.selected_mailbox = index;
                self.selection = Selection::new();
                self.reload(cx);
            }
        }
        self.select_message(id, window, cx);
        window.activate_window();
    }

    /// Mark the open message read once it has been open for [`READ_DWELL`] — through the triage
    /// queue, so it reaches Gmail like any other change, but without an undo bar.
    fn schedule_mark_read(&mut self, cx: &mut Context<Self>) {
        self.mark_read = None;
        let Some(id) = self.reading_id else {
            return;
        };
        if !self.reading.as_ref().is_some_and(|reading| reading.unread) {
            return;
        }
        self.mark_read = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(READ_DWELL).await;
            this.update(cx, |this, cx| {
                if this.reading_id != Some(id) {
                    return;
                }
                if let Some(reading) = &mut this.reading {
                    reading.unread = false;
                }
                if let Some(row) = Arc::make_mut(&mut this.rows)
                    .iter_mut()
                    .find(|row| row.id == id)
                {
                    row.unread = false;
                }
                if let Some(mailbox) = this.mailboxes.get_mut(this.selected_mailbox) {
                    mailbox.unread = mailbox.unread.saturating_sub(1);
                }
                this.mail
                    .triage(id, &snail_core::triage::TriageAction::MarkRead(true));
                // Read here, so its notification is no longer news.
                if let Some(token) = this.mail.mail_alert_token(id) {
                    crate::notify::dismiss_mail_alert(&crate::notify::mail_alert_tag(&token), cx);
                } else {
                    cx.dismiss_system_notification(&crate::notify::message_tag(id));
                }
                this.mark_read = None;
                // Refresh counts and the row's dot without touching the open message.
                this.reload(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Fetch the open message's remote images and fonts on a small pool of background workers.
    /// Each result is handed to the UI as soon as it is decoded, so images appear one by one in
    /// document order instead of all at once when the slowest has arrived.
    fn fetch_remote(
        &mut self,
        urls: Vec<(String, String)>,
        fonts: Vec<snail_core::webfont::FontRequest>,
        cx: &mut Context<Self>,
    ) {
        use futures::StreamExt as _;
        use std::sync::atomic::{AtomicBool, Ordering};

        let generation = self.generation;
        let total = urls.len();
        // Fonts first: text reflows once when they land, better before the images than after.
        let jobs: std::collections::VecDeque<RemoteJob> = fonts
            .into_iter()
            .map(RemoteJob::Font)
            .chain(
                urls.into_iter()
                    .map(|(token, url)| RemoteJob::Image { token, url }),
            )
            .collect();
        let workers = REMOTE_WORKERS.min(jobs.len());
        let queue = Arc::new(std::sync::Mutex::new(jobs));
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = futures::channel::mpsc::unbounded::<RemoteOutcome>();
        for _ in 0..workers {
            let queue = queue.clone();
            let cancel = cancel.clone();
            let sender = sender.clone();
            let mail = self.mail.clone();
            cx.background_executor()
                .spawn_guarded(async move {
                    while !cancel.load(Ordering::Relaxed) {
                        let job = queue
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .pop_front();
                        let Some(job) = job else { break };
                        if sender
                            .unbounded_send(run_remote_job(&mail, job, generation))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
        }
        drop(sender);
        self.remote_progress = Some(RemoteProgress {
            generation,
            total,
            done: 0,
            failed: 0,
            cancel,
            finished: false,
        });
        cx.spawn(async move |this, cx| {
            while let Some(outcome) = receiver.next().await {
                let current = this
                    .update(cx, |this, cx| {
                        let Some(progress) = this
                            .remote_progress
                            .as_mut()
                            .filter(|progress| progress.generation == generation)
                        else {
                            return false;
                        };
                        match outcome {
                            RemoteOutcome::Image(Some(image)) => {
                                progress.done += 1;
                                this.pending_remote.push(image);
                            }
                            RemoteOutcome::Image(None) => {
                                progress.done += 1;
                                progress.failed += 1;
                            }
                            RemoteOutcome::Font(Some(font)) => this.pending_fonts.push(font),
                            RemoteOutcome::Font(None) => {}
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    // Another message is open; dropping the receiver stops the workers.
                    return;
                }
            }
            let failed = this
                .update(cx, |this, cx| {
                    let progress = this
                        .remote_progress
                        .as_mut()
                        .filter(|progress| progress.generation == generation)?;
                    progress.finished = true;
                    log::info!(
                        "remote: {} of {} image(s) loaded",
                        progress.done - progress.failed,
                        progress.total
                    );
                    let failed = progress.failed;
                    if failed == 0 {
                        this.remote_progress = None;
                    }
                    cx.notify();
                    Some(failed)
                })
                .ok()
                .flatten();
            if failed.is_some_and(|failed| failed > 0) {
                cx.background_executor().timer(REMOTE_FAILURE_NOTICE).await;
                this.update(cx, |this, cx| {
                    if this
                        .remote_progress
                        .as_ref()
                        .is_some_and(|progress| progress.generation == generation)
                    {
                        this.remote_progress = None;
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// The width to lay HTML out at now: the measured pane width, or the default before the pane
    /// has been measured. Every `layout_document` call uses this, so they cannot disagree.
    fn html_layout_width(&self) -> f32 {
        self.html_width
            .unwrap_or(snail_ui::layout::DEFAULT_DOCUMENT_WIDTH)
    }

    /// Record the reading pane's content width, measured during prepaint, and schedule a relayout
    /// if the open HTML message was laid out at a different width.
    ///
    /// The first measurement relays out on the next frame, so the first HTML message after launch
    /// is not shown at the default width for the length of the debounce. Every later change —
    /// a window resize, the list collapsing — waits for the width to hold still.
    fn note_html_pane_width(&mut self, content_width: f32, cx: &mut Context<Self>) {
        use snail_ui::layout::{document_width, width_changed};
        let width = document_width(content_width);
        let previous = self.html_width.replace(width);
        if previous.is_some_and(|previous| !width_changed(previous, width)) {
            // Unchanged since the last frame: leave any pending relayout to fire. Re-arming it
            // here would let a steady stream of frames postpone it forever.
            return;
        }
        let stale = matches!(
            &self.reading,
            Some(Reading { body: BodyKind::Html { view, .. }, .. })
                if width_changed(view.width(), width)
        );
        if !stale {
            // Resized back to the width already laid out: nothing to do.
            self.html_relayout = None;
            return;
        }
        let delay = if previous.is_some() {
            HTML_RELAYOUT_DEBOUNCE
        } else {
            std::time::Duration::ZERO
        };
        self.html_relayout = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                this.html_relayout_due = true;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Lay the open HTML message out again at the current pane width, if it is not already. Runs in
    /// render, once the debounce has fired.
    fn apply_pending_relayout(&mut self, window: &mut Window, cx: &mut App) {
        if !std::mem::take(&mut self.html_relayout_due) {
            return;
        }
        self.html_relayout = None;
        let width = self.html_layout_width();
        let Some(Reading {
            body:
                BodyKind::Html {
                    document,
                    view,
                    images,
                    quotes_collapsed,
                    ..
                },
            ..
        }) = &mut self.reading
        else {
            return;
        };
        if !snail_ui::layout::width_changed(view.width(), width) {
            return;
        }
        let selection = view.selection();
        match crate::html_view::layout_document(
            document,
            width,
            window,
            images,
            Some(selection),
            !*quotes_collapsed,
            cx,
        ) {
            Ok(updated) => *view = updated,
            Err(error) => log::warn!("could not re-lay out the message at {width}px: {error:?}"),
        }
    }

    /// Turn fetched remote images into gpui images and re-lay out the reading pane. Runs in render,
    /// where the window is available for text metrics.
    fn apply_pending_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_remote.is_empty() && self.pending_fonts.is_empty() {
            return;
        }
        // Images that land within one interval of the last relayout wait for the next one.
        if let Some(elapsed) = self.remote_last_layout.map(|last| last.elapsed())
            && elapsed < REMOTE_RELAYOUT_INTERVAL
        {
            if !self.remote_layout_scheduled {
                self.remote_layout_scheduled = true;
                let wait = REMOTE_RELAYOUT_INTERVAL - elapsed;
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    this.update(cx, |this, cx| {
                        this.remote_layout_scheduled = false;
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            return;
        }
        self.remote_last_layout = Some(Instant::now());
        let pending = std::mem::take(&mut self.pending_remote);
        let fonts = std::mem::take(&mut self.pending_fonts);
        let width = self.html_layout_width();
        let generation = self.generation;
        let mut applied = 0;
        if let Some(Reading {
            body:
                BodyKind::Html {
                    document,
                    view,
                    images,
                    quotes_collapsed,
                    ..
                },
            ..
        }) = &mut self.reading
        {
            for font in fonts {
                if font.generation != generation {
                    continue;
                }
                if crate::html_view::register_web_font(font.bytes, cx) {
                    images.insert_font(&font.tokens, &font.family, &font.alias);
                    applied += 1;
                }
            }
            for remote in pending {
                if remote.generation != generation {
                    continue;
                }
                let render =
                    crate::html_view::render_image(remote.width, remote.height, remote.bgra);
                images.insert_remote(&remote.token, remote.width, remote.height, render);
                applied += 1;
            }
            let selection = view.selection();
            if let Ok(updated) = crate::html_view::layout_document(
                document,
                width,
                window,
                images,
                Some(selection),
                !*quotes_collapsed,
                cx,
            ) {
                *view = updated;
            }
        }
        if applied > 0 {
            log::info!("remote: applied {applied} image(s) and font(s)");
        }
    }

    fn build_reading(
        &self,
        source: MailReadingSource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Reading> {
        let MailReadingSource {
            row,
            raw,
            parsed,
            thread,
            sender_warning,
            mut sender_contact,
            smime,
            receipt,
        } = source;
        let invite = snail_core::mime::calendar_invite(&raw);
        let attachments = parsed.attachments.clone();
        let fallback_plain = parsed.plain.clone();
        let body = match parsed.body {
            snail_core::mime::Body::Html(html) => {
                let images = crate::html_view::Images::from_message(&raw);
                let document = crate::html_view::prepare_document(&html);
                let has_quotes = crate::html_view::has_quoted_content(&document);
                match crate::html_view::layout_document(
                    &document,
                    self.html_layout_width(),
                    window,
                    &images,
                    None,
                    !has_quotes,
                    cx,
                ) {
                    Ok(view) => BodyKind::Html {
                        document,
                        view,
                        images,
                        quotes_collapsed: has_quotes,
                        has_quotes,
                        linked_plain: false,
                    },
                    Err(error) => {
                        log::warn!("html layout fallback: {error:?}");
                        plain_body(
                            fallback_plain
                                .filter(|text| !text.trim().is_empty())
                                .unwrap_or_else(|| document.plain_text.clone()),
                        )
                    }
                }
            }
            _ => linked_plain_body(
                parsed
                    .plain
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| tr("(This message has no readable text part.)").to_string()),
                self.html_layout_width(),
                window,
                cx,
            ),
        };
        let sender_addr = row.from_addr.clone();
        let sender_photo = sender_contact
            .as_mut()
            .and_then(|contact| contact.photo.take())
            .map(|(w, h, rgba)| crate::html_view::render_image(w, h, rgba));
        let mailbox = self
            .mailboxes
            .get(self.selected_mailbox)
            .map(|mailbox| words::mailbox(&mailbox.name));
        Some(Reading {
            subject: row.subject.unwrap_or_else(|| tr("(no subject)").into()),
            from: row
                .from_name
                .or(row.from_addr)
                .unwrap_or_else(|| tr("(unknown sender)").into()),
            sender_addr,
            sender_warning,
            sender_contact,
            sender_photo,
            meta: row
                .date
                .map(|date| tr!("to me · {date}", date = reading_timestamp(date)))
                .unwrap_or_else(|| tr("to me").into()),
            crypto: VerificationState::NotSigned,
            smime,
            invite,
            receipt,
            unread: row.unread,
            raw: Arc::new(raw),
            attachments,
            thread,
            mailbox,
            body,
        })
    }

    fn expand_quotes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.html_layout_width();
        let Some(reading) = &mut self.reading else {
            return;
        };
        match &mut reading.body {
            BodyKind::Plain { expanded, .. } => *expanded = true,
            BodyKind::Html {
                document,
                view,
                images,
                quotes_collapsed,
                ..
            } => {
                let selection = view.selection();
                match crate::html_view::layout_document(
                    document,
                    width,
                    window,
                    images,
                    Some(selection),
                    true,
                    cx,
                ) {
                    Ok(updated) => {
                        *view = updated;
                        *quotes_collapsed = false;
                    }
                    Err(error) => log::warn!("could not expand quoted text: {error:?}"),
                }
            }
        }
        cx.notify();
    }

    fn allow_sender_images(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(sender) = self
            .reading
            .as_ref()
            .and_then(|reading| reading.sender_addr.clone())
        else {
            return;
        };
        settings::allow_images_from(&sender, cx);
        self.load_reading(cx);
        cx.notify();
    }

    fn open_current_in_browser(&self, cx: &mut App) {
        let Some(Reading {
            body: BodyKind::Html { document, .. },
            ..
        }) = &self.reading
        else {
            return;
        };
        match crate::html_view::browser_file(document) {
            Ok(path) => cx.open_with_system(&path),
            Err(error) => log::warn!("could not write browser message: {error}"),
        }
    }

    /// Decode only the requested MIME part, persist it in a scoped temporary directory, then ask
    /// the OS to open it with the user's default application (E5.7).
    fn open_attachment(&mut self, index: usize, filename: String, cx: &mut Context<Self>) {
        let Some(reading) = &self.reading else {
            return;
        };
        let raw = reading.raw.clone();
        if reading
            .attachments
            .get(index)
            .is_some_and(crate::message_actions::is_calendar)
        {
            self.workspace = WorkspaceMode::Calendar;
            self.calendar.update(cx, |calendar, cx| {
                calendar.open_import_attachment(filename, raw, index, cx)
            });
            cx.notify();
            return;
        }
        let safe = safe_attachment_name(&filename);
        let task = cx.background_executor().spawn_guarded(async move {
            let bytes = snail_core::mime::attachment_bytes(raw.as_slice(), index)
                .ok_or_else(|| anyhow::anyhow!("attachment {index} is unavailable"))?;
            let directory = std::env::temp_dir().join("snail-attachments");
            std::fs::create_dir_all(&directory)?;
            let path = directory.join(format!("{:016x}-{safe}", rand::random::<u64>()));
            snail_core::atomic_file::atomic_write(&path, &bytes)?;
            anyhow::Ok(path)
        });
        cx.spawn(async move |this, cx| match task.await {
            Ok(path) => {
                this.update(cx, |_this, cx| cx.open_with_system(&path)).ok();
            }
            Err(error) => log::warn!("could not open attachment: {error:#}"),
        })
        .detach();
    }

    /// Choose a native destination before decoding and atomically writing the selected part.
    fn save_attachment(&mut self, index: usize, filename: String, cx: &mut Context<Self>) {
        let mut dialog = rfd::FileDialog::new().set_file_name(safe_attachment_name(&filename));
        if let Some(downloads) = dirs::download_dir() {
            dialog = dialog.set_directory(downloads);
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        let Some(raw) = self.reading.as_ref().map(|reading| reading.raw.clone()) else {
            return;
        };
        cx.background_executor()
            .spawn_guarded(async move {
                let Some(bytes) = snail_core::mime::attachment_bytes(raw.as_slice(), index) else {
                    log::warn!("attachment {index} is unavailable");
                    return;
                };
                if let Err(error) = snail_core::atomic_file::atomic_write(&path, &bytes) {
                    log::warn!("could not save attachment: {error}");
                }
            })
            .detach();
    }

    /// Save every attachment into one folder (S5.4), leaving files already there alone.
    fn save_all_attachments(&mut self, cx: &mut Context<Self>) {
        let Some(reading) = &self.reading else {
            return;
        };
        let raw = reading.raw.clone();
        let names: Vec<String> = reading
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| attachment_name(index, attachment))
            .collect();
        let mut dialog = rfd::FileDialog::new().set_title(tr("Save all attachments"));
        if let Some(downloads) = dirs::download_dir() {
            dialog = dialog.set_directory(downloads);
        }
        let Some(folder) = dialog.pick_folder() else {
            return;
        };
        let generation = self.generation;
        let task = cx.background_executor().spawn_guarded(async move {
            crate::message_actions::save_attachments(&raw, &names, &folder)
        });
        cx.spawn(async move |this, cx| {
            let status = match task.await {
                Ok(count) => trn!(count, "Saved {count} file", "Saved {count} files"),
                Err(error) => {
                    log::warn!("could not save all attachments: {error:#}");
                    tr!("Couldn't save them all: {error}", error = error)
                }
            };
            this.update(cx, |this, cx| {
                // Another message may be open by now.
                if this.generation == generation {
                    this.attachments_status = Some(status);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// A calendar or feed that was opened from outside Snail (C1.4, R2.6).
    fn open_external(
        &mut self,
        target: &crate::sync_model::OpenExternal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::sync_model::OpenExternal;
        match target {
            OpenExternal::Calendar(path) => {
                self.workspace = WorkspaceMode::Calendar;
                let path = path.clone();
                self.calendar
                    .update(cx, |calendar, cx| calendar.open_import_file(path, cx));
            }
            OpenExternal::CalendarLink(link) => {
                self.workspace = WorkspaceMode::Calendar;
                self.calendar.update(cx, |calendar, cx| {
                    calendar.open_subscribe_link(link, window, cx)
                });
            }
            OpenExternal::Feed(_) | OpenExternal::FeedList(_) if !settings::feeds_enabled(cx) => {
                crate::local_message::show_error(
                    "Feeds is turned off. Turn on Show Feeds in Settings → Feeds, then open this \
                     again."
                        .into(),
                    cx,
                );
            }
            OpenExternal::Feed(url) => {
                self.workspace = WorkspaceMode::Feeds;
                self.feeds.update(cx, |feeds, cx| {
                    feeds.activate(window, cx);
                    feeds.open_add_address(url, window, cx);
                });
            }
            OpenExternal::FeedList(path) => {
                let path = path.clone();
                // Only the name: Linux's fallback dialog is narrow and does not wrap.
                let detail = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let answer = window.prompt(
                    PromptLevel::Info,
                    "Import these subscriptions?",
                    Some(&detail),
                    &[
                        PromptButton::ok(tr("Import")),
                        PromptButton::cancel(tr("Cancel")),
                    ],
                    cx,
                );
                cx.spawn_in(window, async move |this, cx| {
                    if answer.await.ok() != Some(0) {
                        return;
                    }
                    this.update_in(cx, |this, window, cx| {
                        this.workspace = WorkspaceMode::Feeds;
                        this.feeds.update(cx, |feeds, cx| {
                            feeds.import_opml_file(path, window, cx);
                        });
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
        }
        cx.notify();
    }

    fn palette_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.palette_open {
            return None;
        }
        let palette = style::palette(cx);
        let mut results = div()
            .flex()
            .flex_col()
            .max_h(px(430.0))
            .overflow_y_scrollbar();
        for (index, candidate) in self.palette_results.iter().cloned().enumerate() {
            let selected = index == self.palette_selected;
            let enabled = match candidate.target {
                PaletteTarget::Command(id) => self.command_enabled(id, cx),
                _ => true,
            };
            let detail = match candidate.target {
                PaletteTarget::Command(id) => format!(
                    "{}  ·  {}",
                    tr(candidate.detail),
                    crate::commands::binding_label(
                        command(id),
                        if cfg!(target_os = "macos") {
                            ShortcutPlatform::Mac
                        } else {
                            ShortcutPlatform::Other
                        },
                        cx,
                    )
                ),
                _ => tr(candidate.detail).to_string(),
            };
            results = results.child(
                div()
                    .id(("palette-result", index))
                    .chosen(selected)
                    .h(px(44.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .opacity(if enabled { 1.0 } else { 0.45 })
                    .when(selected, |this| {
                        this.bg(style::color(palette.colors.accent_tint))
                    })
                    .when(enabled, |this| {
                        this.cursor_pointer()
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.palette_selected = index;
                                this.activate_palette(window, cx);
                            }))
                    })
                    .child(style::text(candidate.title, TextRole::EventTitle, cx))
                    .child(div().flex_1())
                    .child(style::text(detail, TextRole::ReadingMeta, cx)),
            );
        }
        if self.palette_results.is_empty() {
            results = results.child(
                div()
                    .h(px(70.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(style::text("No matches", TextRole::ReadingMeta, cx)),
            );
        }
        Some(
            reach::dialog("palette-dialog", "Commands")
                .bg(rgba(0x11182742))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(90.0))
                .child(
                    div()
                        .id("command-palette")
                        .key_context("Search")
                        .w(px(620.0))
                        .max_w(px(620.0))
                        .p_2()
                        .rounded(px(palette.radii.modal))
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong))
                        .bg(style::color(palette.colors.card))
                        .shadow_lg()
                        .child(div().px_2().pb_2().child(reach::field(&self.palette_input)))
                        .child(results),
                )
                .into_any_element(),
        )
    }

    #[cfg(target_os = "macos")]
    fn fallback_menu_button(&self, _cx: &mut Context<Self>) -> AnyElement {
        div().into_any_element()
    }

    #[cfg(not(target_os = "macos"))]
    fn fallback_menu_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .id("fallback-menu-button")
            .h(px(30.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(|this, _, _, cx| {
                this.app_menu_open = !this.app_menu_open;
                if this.app_menu_open {
                    this.app_menu_scroll.set_offset(point(px(0.0), px(0.0)));
                }
                cx.notify();
            }))
            .child(style::text("Menu", TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    #[cfg(target_os = "macos")]
    fn fallback_menu_overlay(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    fn fallback_menu_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.app_menu_open {
            return None;
        }
        let palette = style::palette(cx);
        // The scrollbar wrapper only carries size and flex styles over from the element it
        // wraps, never `absolute`/insets, so the position has to live on separate elements
        // around the scrolled list. Putting it on the scrolled element itself drops the menu
        // into the root's flex flow, below the bottom of the window.
        //
        // The column runs from under the titlebar to just above the window's bottom edge. The
        // card fills it, capped at the items' natural height, and the list fills the card and
        // scrolls. The card needs that definite height: a content-sized card around a scroll
        // area collapses to its padding.
        const ITEM_H: f32 = 34.0;
        // p_2 on both sides plus the 1px border.
        const CARD_CHROME: f32 = 2.0 * 8.0 + 2.0;
        let items: Vec<_> = snail_ui::commands::commands()
            .iter()
            .filter(|command| command.menu.is_some())
            .collect();
        let natural_h = items.len() as f32 * ITEM_H + CARD_CHROME;
        let mut list = div()
            .id("fallback-menu-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.app_menu_scroll);
        for (menu_index, item) in items.into_iter().enumerate() {
            let id = item.id;
            let enabled = self.command_enabled(id, cx);
            list = list.child(
                div()
                    .id(("fallback-menu-item", menu_index))
                    .h(px(ITEM_H))
                    .flex_none()
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(palette.radii.button))
                    .opacity(if enabled { 1.0 } else { 0.45 })
                    .when(enabled, |this| {
                        this.cursor_pointer()
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.app_menu_open = false;
                                this.execute_command(id, window, cx);
                            }))
                    })
                    .child(style::text(item.title, TextRole::ButtonLabel, cx))
                    .child(div().flex_1())
                    .child(style::text(
                        snail_ui::commands::bindings(item, settings::shortcut_preset(cx))
                            .first()
                            .map(|key| display_binding(key, ShortcutPlatform::Other))
                            .unwrap_or_default(),
                        TextRole::EventTime,
                        cx,
                    )),
            );
        }
        Some(
            div()
                .absolute()
                .top(px(44.0))
                .bottom(px(12.0))
                .right(px(12.0))
                .w(px(300.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("fallback-menu")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .max_h(px(natural_h))
                        .p_2()
                        .rounded(px(palette.radii.card))
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong))
                        .bg(style::color(palette.colors.card))
                        .shadow_lg()
                        .relative()
                        .child(list)
                        .vertical_scrollbar(&self.app_menu_scroll),
                )
                .into_any_element(),
        )
    }

    fn titlebar(
        &self,
        palette: &snail_ui::theme::Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let calendar_view = self.calendar.read(cx).view();
        let compact = self.workspace == WorkspaceMode::Mail
            && (content_width(window) < COMPACT_BELOW || self.list_collapsed);
        let has_selection = self.selection.cursor().is_some();
        let next = settings::calendar(cx)
            .next_up
            .then(|| {
                crate::reminder_model::ReminderHub::global(cx)
                    .and_then(|hub| hub.read(cx).glance().next.clone())
            })
            .flatten();
        // Mail has a full toolbar and inline search. Keep the event title readable rather
        // than squeezing it down to a couple of letters.
        let next_inline = content_width(window)
            >= match self.workspace {
                WorkspaceMode::Mail => 1350.0,
                WorkspaceMode::Calendar => 1140.0,
                _ => 900.0,
            };
        let toolbar = div()
            .h(px(palette.metrics.titlebar_h))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .bg(style::color(palette.colors.chrome))
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .window_control_area(WindowControlArea::Drag)
            .when(!compact, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_3()
                        .when(cfg!(target_os = "macos"), |this| this.pl(px(78.0)))
                        .child(self.workspace_button(
                            "workspace-mail",
                            "Mail",
                            WorkspaceMode::Mail,
                            cx,
                        ))
                        .child(self.workspace_button(
                            "workspace-calendar",
                            "Calendar",
                            WorkspaceMode::Calendar,
                            cx,
                        ))
                        .when(settings::feeds_enabled(cx), |this| {
                            this.child(self.workspace_button(
                                "workspace-feeds",
                                "Feeds",
                                WorkspaceMode::Feeds,
                                cx,
                            ))
                        })
                        .child(self.workspace_button(
                            "workspace-settings",
                            "Settings",
                            WorkspaceMode::Settings,
                            cx,
                        ))
                        .child(
                            div()
                                .id("command-palette-button")
                                .h(px(30.0))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded(px(palette.radii.button))
                                .cursor_pointer()
                                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                .on_press(cx.listener(|this, _, window, cx| {
                                    if this.palette_open {
                                        this.close_palette(window, cx);
                                    } else {
                                        this.open_palette(window, cx);
                                    }
                                }))
                                .child(style::text(
                                    tr!(
                                        "Search…  {keys}",
                                        keys = crate::commands::binding_label(
                                            command(CommandId::OpenPalette),
                                            if cfg!(target_os = "macos") {
                                                ShortcutPlatform::Mac
                                            } else {
                                                ShortcutPlatform::Other
                                            },
                                            cx,
                                        )
                                    ),
                                    TextRole::ButtonLabel,
                                    cx,
                                )),
                        ),
                )
            })
            .when(compact, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .when(cfg!(target_os = "macos"), |this| this.pl(px(78.0)))
                        .when(self.reading.is_some(), |this| {
                            this.child(
                                div()
                                    .id("return-to-list")
                                    .named("Back to the list")
                                    .flex_none()
                                    .size(px(30.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(palette.radii.button))
                                    .cursor_pointer()
                                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                    .on_press(cx.listener(|this, _, _, cx| this.return_to_list(cx)))
                                    .child(
                                        icon(Icon::Back)
                                            .text_color(style::color(palette.colors.secondary)),
                                    ),
                            )
                        })
                        .child(
                            style::text(
                                self.reading
                                    .as_ref()
                                    .map(|reading| reading.subject.clone())
                                    .unwrap_or_else(|| tr("Mail").into()),
                                TextRole::ListHeaderTitle,
                                cx,
                            )
                            .min_w_0()
                            .truncate(),
                        ),
                )
            })
            .when(self.workspace == WorkspaceMode::Calendar, |this| {
                this.child(
                    div()
                        .flex()
                        .min_w_0()
                        .overflow_hidden()
                        .items_center()
                        .gap_1()
                        .children(CalendarView::ALL.map(|view| {
                            let selected = view == calendar_view;
                            let calendar = self.calendar.clone();
                            div()
                                .id(("calendar-view", view as usize))
                                .chosen(selected)
                                .flex_none()
                                .h(px(30.0))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded(px(palette.radii.button))
                                .cursor_pointer()
                                .when(selected, |this| {
                                    this.bg(style::color(palette.colors.card))
                                        .text_color(style::color(palette.colors.accent))
                                })
                                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                .on_press(move |_, _, cx| {
                                    calendar.update(cx, |calendar, cx| calendar.set_view(view, cx));
                                })
                                .child(style::text(view.label(), TextRole::ButtonLabel, cx))
                        })),
                )
            })
            .when(self.workspace == WorkspaceMode::Mail, |this| {
                this.child(
                    div()
                        .flex()
                        .min_w_0()
                        .overflow_hidden()
                        .items_center()
                        .gap_1()
                        // New message leads the sidebar; the titlebar keeps the message actions.
                        .when(!compact, |this| {
                            this.child(
                                div()
                                    .id("toggle-message-list")
                                    .named("Message list")
                                    .flex_none()
                                    .size(px(30.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(palette.radii.button))
                                    .cursor_pointer()
                                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                    .on_press(cx.listener(|this, _, _, cx| {
                                        this.list_collapsed = !this.list_collapsed;
                                        cx.notify();
                                    }))
                                    .child(
                                        icon(Icon::List)
                                            .text_color(style::color(palette.colors.secondary)),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id("archive-toolbar")
                                .named("Archive")
                                .flex_none()
                                .size(px(30.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(palette.radii.button))
                                .opacity(if has_selection { 1.0 } else { 0.35 })
                                .when(has_selection, |this| {
                                    this.cursor_pointer()
                                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.execute_command(CommandId::Archive, window, cx);
                                        }))
                                })
                                .child(
                                    icon(Icon::Archive)
                                        .text_color(style::color(palette.colors.secondary)),
                                ),
                        )
                        .child(
                            div()
                                .id("trash-toolbar")
                                .named("Move to Trash")
                                .flex_none()
                                .size(px(30.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(palette.radii.button))
                                .opacity(if has_selection { 1.0 } else { 0.35 })
                                .when(has_selection, |this| {
                                    this.cursor_pointer()
                                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.execute_command(CommandId::Trash, window, cx);
                                        }))
                                })
                                .child(
                                    icon(Icon::Trash)
                                        .text_color(style::color(palette.colors.secondary)),
                                ),
                        )
                        .child(
                            // C3.9: Add to Reminders, linked to the message.
                            div()
                                .id("remind-toolbar")
                                .named("Add to Reminders")
                                .flex_none()
                                .size(px(30.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(palette.radii.button))
                                .opacity(if has_selection { 1.0 } else { 0.35 })
                                .when(has_selection, |this| {
                                    this.cursor_pointer()
                                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(
                                                "Add to Reminders (Shift+R)",
                                            )
                                            .build(window, cx)
                                        })
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.execute_command(
                                                CommandId::AddToReminders,
                                                window,
                                                cx,
                                            );
                                        }))
                                })
                                .child(
                                    icon(Icon::Clock)
                                        .text_color(style::color(palette.colors.secondary)),
                                ),
                        )
                        .when(has_selection && settings::mail_by_month(cx), |this| {
                            let marked = self.reading_id == self.selection.cursor()
                                && self.reading_reply_marked;
                            this.child(
                                div()
                                    .id("timeline-reply-marker")
                                    .px_2()
                                    .h(px(30.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .cursor_pointer()
                                    .when(marked, |this| {
                                        this.bg(style::color(palette.colors.accent_tint))
                                    })
                                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                    .on_press(cx.listener(|this, _, _, cx| {
                                        this.toggle_timeline_reply_marker(cx)
                                    }))
                                    .child(style::text(
                                        if marked {
                                            "Clear reply marker"
                                        } else {
                                            "Mark for reply"
                                        },
                                        TextRole::SidebarCount,
                                        cx,
                                    )),
                            )
                        })
                        .child(
                            div()
                                .id("reply-toolbar")
                                .named("Reply")
                                .flex_none()
                                .size(px(30.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(palette.radii.button))
                                .opacity(if has_selection { 1.0 } else { 0.35 })
                                .when(has_selection, |this| {
                                    this.cursor_pointer()
                                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                        .on_press(cx.listener(|this, _, window, cx| {
                                            this.execute_command(CommandId::Reply, window, cx);
                                        }))
                                })
                                .child(
                                    icon(Icon::Reply)
                                        .text_color(style::color(palette.colors.secondary)),
                                ),
                        )
                        .when(!compact, |this| {
                            this.child(
                                div()
                                    .w(px(220.0))
                                    .min_w(px(72.0))
                                    .flex_shrink(1.0)
                                    .key_context("Search")
                                    .child(reach::field(&self.search_input)),
                            )
                        }),
                )
            })
            .when(next_inline, |this| {
                this.when_some(next.as_ref(), |this, next| {
                    this.child(self.next_up(next, cx))
                })
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .child(self.fallback_menu_button(cx))
                    .child(Self::window_controls(palette, cx)),
            )
            .into_any_element();
        div()
            .flex()
            .flex_none()
            .flex_col()
            .child(toolbar)
            .when(!next_inline, |this| {
                this.when_some(next.as_ref(), |this, next| {
                    this.child(
                        div()
                            .px_4()
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .when(cfg!(target_os = "macos"), |this| this.pl(px(94.0)))
                            .bg(style::color(palette.colors.chrome))
                            .border_b_1()
                            .border_color(style::color(palette.colors.border_hairline))
                            .child(self.next_up(next, cx)),
                    )
                })
            })
            .into_any_element()
    }

    fn next_up(&self, next: &crate::calendar_model::NextUp, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let (event, start) = (next.event_id, next.starts_at);
        let clock = next.countdown.map_or_else(
            || next.when.clone(),
            |minutes| tr!("in {count}m", count = minutes),
        );
        div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .id("titlebar-next-up")
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(palette.radii.button))
                    .px_2()
                    .h(px(24.0))
                    .cursor_pointer()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.workspace = WorkspaceMode::Calendar;
                        this.calendar.update(cx, |calendar, cx| {
                            calendar.open_event(event, start, window, cx)
                        });
                        cx.notify();
                    }))
                    .child(div().flex_none().child(style::text(
                        "Next up",
                        TextRole::ReadingMeta,
                        cx,
                    )))
                    .child(
                        style::text(next.title.clone(), TextRole::ButtonLabel, cx)
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        div().flex_none().child(
                            style::text(clock, TextRole::EventTime, cx)
                                .when(next.countdown.is_some(), |this| {
                                    this.text_color(style::color(palette.colors.accent))
                                }),
                        ),
                    ),
            )
            .when_some(next.join.as_ref(), |this, link| {
                let url = link.url.clone();
                this.child(
                    div()
                        .id("titlebar-next-join")
                        .flex_none()
                        .px_2()
                        .h(px(24.0))
                        .flex()
                        .items_center()
                        .rounded(px(palette.radii.button))
                        .bg(style::color(palette.colors.accent_tint))
                        .cursor_pointer()
                        .on_press(move |_, _, cx| cx.open_url(&url))
                        .child(
                            style::text("Join", TextRole::ButtonLabel, cx)
                                .text_color(style::color(palette.colors.accent)),
                        ),
                )
            })
            .into_any_element()
    }

    fn workspace_button(
        &self,
        id: &'static str,
        label: &'static str,
        mode: WorkspaceMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        let selected = self.workspace == mode;
        div()
            .id(id)
            .chosen(selected)
            .h(px(30.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .when(selected, |this| {
                this.bg(style::color(palette.colors.card))
                    .text_color(style::color(palette.colors.accent))
            })
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(move |this, _, window, cx| {
                this.workspace = mode;
                if mode == WorkspaceMode::Feeds {
                    this.feeds
                        .update(cx, |feeds, cx| feeds.activate(window, cx));
                }
                if mode == WorkspaceMode::Mail {
                    let general = settings::general(cx);
                    this.remote_enabled = general.load_remote_images
                        || std::env::var_os("SNAIL_REMOTE_IMAGES").is_some();
                    this.group_threads = general.group_by_thread;
                }
                cx.notify();
            }))
            .child(style::text(label, TextRole::ButtonLabel, cx))
            .into_any_element()
    }

    fn window_controls(palette: &snail_ui::theme::Theme, cx: &App) -> AnyElement {
        #[cfg(target_os = "macos")]
        {
            let _ = (palette, cx);
            div().into_any_element()
        }
        #[cfg(not(target_os = "macos"))]
        {
            let height = palette.metrics.titlebar_h;
            let button = move |glyph: &'static str, area: WindowControlArea| {
                div()
                    .window_control_area(area)
                    .w(px(34.0))
                    .h(px(height))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(style::color(palette.colors.secondary))
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .child(glyph)
            };
            let _ = cx;
            div()
                .flex()
                .child(
                    button("–", WindowControlArea::Min)
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.minimize_window()),
                )
                .child(
                    button("□", WindowControlArea::Max)
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.zoom_window()),
                )
                .child(
                    button("×", WindowControlArea::Close)
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.remove_window()),
                )
                .into_any_element()
        }
    }

    fn sidebar(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> AnyElement {
        let scheduled = if self.send_pending > 0 {
            self.mail.scheduled_sends()
        } else {
            Vec::new()
        };
        let mailboxes: Vec<_> = self.mailboxes.iter().cloned().enumerate().collect();
        let many_accounts = mailboxes
            .first()
            .zip(mailboxes.last())
            .is_some_and(|((_, first), (_, last))| first.account_id != last.account_id);
        let mut previous_account = None;
        let open_search = self.open_saved_search();
        div()
            .flex_none()
            .w(px(palette.metrics.sidebar_w))
            .h_full()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_3()
            .bg(style::color(palette.colors.chrome))
            .border_r_1()
            .border_color(style::sidebar_edge(palette))
            // The titlebar switches to Calendar; the sidebar is mail's alone.
            .child(self.compose_button(palette, cx))
            .child(
                div()
                    .id("pgp-key-manager")
                    .px_2()
                    .pb_2()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .on_press(cx.listener(|this, _, _window, cx| {
                        crate::pgp_keys::open(this.mail.clone(), cx);
                    }))
                    .child(style::text(
                        "Mailboxes · PGP keys…",
                        TextRole::SectionLabel,
                        cx,
                    )),
            )
            .child(
                crate::message_actions::button("manage-server-folders", "Manage folders", cx)
                    .on_press(cx.listener(|this, _, _, cx| this.show_folder_manager(cx))),
            )
            .child(
                crate::message_actions::button("manage-inbox-hygiene", "Inbox hygiene", cx)
                    .on_press(cx.listener(|this, _, _, cx| {
                        crate::hygiene::open_manager(this.mail.clone(), cx)
                    })),
            )
            .child(
                crate::message_actions::button("manage-smime", "S/MIME certificates", cx).on_press(
                    cx.listener(|this, _, _, cx| crate::smime_keys::open(this.mail.clone(), cx)),
                ),
            )
            .child(self.smart_rows(palette, cx))
            .child(
                div()
                    .id("mailbox-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(self.saved_search_rows(palette, cx))
                            .children(mailboxes.into_iter().map(|(index, mailbox)| {
                                let selected = self.smart_mailbox.is_none()
                                    && open_search.is_none()
                                    && index == self.selected_mailbox;
                                let heading = (many_accounts
                                    && previous_account != Some(mailbox.account_id))
                                .then(|| self.mailbox_accounts.get(&mailbox.account_id).cloned())
                                .flatten();
                                previous_account = Some(mailbox.account_id);
                                div()
                                    .flex()
                                    .flex_col()
                                    .when_some(heading, |column, heading| {
                                        column.child(
                                            div().px_2().pt_2().child(
                                                style::text(heading, TextRole::SectionLabel, cx)
                                                    .truncate(),
                                            ),
                                        )
                                    })
                                    .child(Self::sidebar_item(
                                        palette, cx, index, mailbox, selected,
                                    ))
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pr_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.sync_footer(palette, cx)),
                    )
                    .child(self.archiver.clone()),
            )
            .when(self.sync_details_open, |this| {
                this.child(self.sync_details(palette, cx))
            })
            .children(self.stuck_send_rows(palette, cx))
            .when(self.send_failed + self.send_pending > 0, |this| {
                let stopped = self.stuck_sends.iter().filter(|send| !send.maybe_sent);
                let (failed, pending) = (
                    // Those that stopped for good are listed one by one above.
                    self.send_failed.saturating_sub(stopped.count() as i64),
                    self.send_pending.saturating_sub(scheduled.len() as i64),
                );
                this.child(
                    div()
                        .px_2()
                        .pt_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .border_t_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .when(!scheduled.is_empty(), |this| {
                            this.child(
                                div()
                                    .id("scheduled-sends")
                                    .cursor_pointer()
                                    .on_press(cx.listener(|this, _, _, cx| {
                                        this.scheduled_open = !this.scheduled_open;
                                        cx.notify();
                                    }))
                                    .child(style::text(
                                        tr!("{count} scheduled", count = scheduled.len()),
                                        TextRole::SidebarCount,
                                        cx,
                                    )),
                            )
                            .when(self.scheduled_open, |this| {
                                this.child(
                                    div()
                                        .id("scheduled-outbox-items")
                                        .max_h(px(200.))
                                        .overflow_y_scroll()
                                        .children(scheduled.into_iter().map(|item| {
                                            let at = chrono::DateTime::from_timestamp(item.at, 0)
                                                .map(|at| {
                                                    words::date(
                                                        &at.with_timezone(&chrono::Local),
                                                        "%b %e · %H:%M",
                                                    )
                                                })
                                                .unwrap_or_default();
                                            div()
                                                .py_1()
                                                .child(style::text(
                                                    if item.subject.is_empty() {
                                                        tr("(No subject)").to_owned()
                                                    } else {
                                                        item.subject
                                                    },
                                                    TextRole::SidebarCount,
                                                    cx,
                                                ))
                                                .child(style::text(at, TextRole::ReadingMeta, cx))
                                                .child(
                                                    div()
                                                        .id(("cancel-scheduled", item.id as u64))
                                                        .cursor_pointer()
                                                        .on_press(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if this
                                                                    .mail
                                                                    .cancel_scheduled_send(item.id)
                                                                {
                                                                    this.sync.update(
                                                                        cx,
                                                                        |hub, cx| {
                                                                            hub.local_mail_changed(
                                                                                cx,
                                                                            )
                                                                        },
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child(style::text(
                                                            "Move back to Drafts",
                                                            TextRole::ReadingMeta,
                                                            cx,
                                                        )),
                                                )
                                        })),
                                )
                            })
                        })
                        .when(pending > 0, |this| {
                            this.child(style::text(
                                tr!("{count} pending", count = pending),
                                TextRole::SidebarCount,
                                cx,
                            ))
                        })
                        .when(failed > 0, |this| {
                            this.child(
                                div()
                                    .id("retry-failed-sends")
                                    .on_press(cx.listener(|this, _, _window, cx| {
                                        this.mail.retry_failed_sends();
                                        cx.notify();
                                    }))
                                    .child(style::text(
                                        tr!("{count} failed · retry", count = failed),
                                        TextRole::SidebarCount,
                                        cx,
                                    )),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    /// Compact aggregate state; clicking it expands the per-account breakdown (E16.6).
    /// The Compression window (E26.3), over everything, focused so Esc and the arrows reach it.
    fn open_compression(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.sync.read(cx).store();
        let panel = cx.new(|cx| crate::compression_view::CompressionPanel::new(store, cx));
        let subscription =
            cx.subscribe_in(&panel, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_compression(window, cx)
            });
        window.focus(&panel.focus_handle(cx), cx);
        self.compression = Some((panel, subscription));
        cx.notify();
    }

    /// Quick add over whatever is showing (C3.3).
    fn open_quick_add(
        &mut self,
        mut context: crate::quick_add::QuickAddContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if context.timezone.is_none() {
            context.timezone = Some(self.calendar.read(cx).display_timezone().to_owned());
        }
        let store = self.sync.read(cx).store();
        let calendar_model = self.calendar_model.clone();
        let panel = cx.new(|cx| {
            crate::quick_add::QuickAddPanel::new(store, calendar_model, context, window, cx)
        });
        let subscriptions = vec![
            cx.subscribe_in(&panel, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_quick_add(window, cx)
            }),
            cx.subscribe(
                &panel,
                |this, _, saved: &crate::quick_add::QuickAddSaved, cx| {
                    this.calendar.update(cx, |calendar, cx| {
                        if let Some(before) = saved.0.clone() {
                            calendar.offer_linked_reminder_undo(before, cx);
                        }
                        calendar.reload(cx);
                    });
                },
            ),
        ];
        window.focus(&panel.read(cx).input_focus(cx), cx);
        self.quick_add = Some((panel, subscriptions));
        cx.notify();
    }

    fn close_quick_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick_add.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn toggle_timeline_reply_marker(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selection.cursor() else {
            return;
        };
        let model = self.calendar_model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.toggle_timeline_reply_mark(id) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(marked) => {
                    if this.reading_id == Some(id) {
                        this.reading_reply_marked = marked;
                    }
                    this.calendar.update(cx, |calendar, cx| calendar.reload(cx));
                    cx.notify();
                }
                Err(error) => log::warn!("could not change the reply marker: {error:#}"),
            })
            .ok();
        })
        .detach();
    }

    /// Add to Reminders (C3.9): quick add opens titled from the selected message's subject and
    /// linked to it, so the reminder can find the message again even after it is archived.
    fn add_message_to_reminders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace != WorkspaceMode::Mail {
            return;
        }
        let Some(id) = self.reading_id.or_else(|| self.selection.cursor()) else {
            return;
        };
        let model = self.calendar_model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.capture_message_reminder(id, chrono::Utc::now().timestamp())
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok((reminder_id, title, key)) => {
                    this.calendar.update(cx, |calendar, cx| calendar.reload(cx));
                    let label: String = title.chars().take(40).collect();
                    this.open_quick_add(
                        crate::quick_add::QuickAddContext {
                            prefill: format!("{title} "),
                            existing_reminder: Some(reminder_id),
                            source_title: Some(title),
                            message_id: Some(id),
                            message_key: key,
                            link_label: Some(tr!("✉ {label} · saved to Inbox", label = label)),
                            ..Default::default()
                        },
                        window,
                        cx,
                    );
                }
                Err(error) => log::warn!("could not make a reminder from mail: {error:#}"),
            })
            .ok();
        })
        .detach();
    }

    fn close_compression(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compression.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn sync_footer(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> AnyElement {
        let hub = self.sync.read(cx);
        let status = hub.status().clone();
        let overview = hub.overview();
        let (state_line, action) = match &status {
            SyncStatus::Starting => (tr("Waiting to sync").into(), false),
            SyncStatus::Syncing {
                first: true,
                done,
                total,
            } if *total > 0 => (
                tr!(
                    "Bringing in mail · {done} of {total}",
                    done = done,
                    total = total
                ),
                false,
            ),
            SyncStatus::Syncing { first: true, .. } => (tr("Bringing in mail…").into(), false),
            SyncStatus::Syncing { .. } => (tr("Checking for mail…").into(), false),
            SyncStatus::UpToDate { .. } => (tr("Up to date").into(), false),
            SyncStatus::Offline(_) => (tr("Offline · will retry").into(), false),
            SyncStatus::Retrying(_) => (tr("Provider busy · retrying shortly").into(), false),
            SyncStatus::Attention(_) => (tr("Sync needs attention").into(), false),
            SyncStatus::NeedsSignIn { .. } => (tr("Reconnect account ›").into(), true),
            SyncStatus::NoClient => (tr("Set up Gmail ›").into(), true),
        };
        let mut meta = trn!(
            overview.accounts,
            "{count} account synced",
            "{count} accounts synced"
        );
        if let Some(last_sync) = overview.last_sync {
            meta.push_str(" · ");
            meta.push_str(&relative_sync_time(last_sync));
        }
        if overview.pending > 0 {
            meta.push_str(&trn!(
                overview.pending,
                " · {count} change pending",
                " · {count} changes pending"
            ));
        }
        if overview.dead > 0 {
            meta.push_str(&tr!(" · {count} failed", count = overview.dead));
        }
        let tooltip = match &status {
            SyncStatus::Offline(error) => Some(error.clone()),
            SyncStatus::Retrying(error) | SyncStatus::Attention(error) => Some(error.clone()),
            SyncStatus::NeedsSignIn { address, message } => Some(format!("{address}: {message}")),
            _ => None,
        };
        div()
            .id("sync-status")
            .px_2()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .rounded(px(palette.radii.button))
            .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
            .when(action, |this| {
                this.cursor_pointer()
                    .on_press(cx.listener(|this, _, _, cx| {
                        this.workspace = WorkspaceMode::Settings;
                        this.settings_workspace
                            .update(cx, |settings, cx| settings.show_accounts(cx));
                        cx.notify();
                    }))
            })
            .when(!action, |this| {
                this.cursor_pointer()
                    .on_press(cx.listener(|this, _, _, cx| {
                        this.sync_details_open = !this.sync_details_open;
                        cx.notify();
                    }))
            })
            .when_some(tooltip, |this, tooltip| {
                this.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)
                })
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(7.0))
                            .rounded_full()
                            .bg(sync_dot_color(&status)),
                    )
                    .child(style::text(state_line, TextRole::SidebarItem, cx).truncate()),
            )
            .child(style::text(meta, TextRole::SidebarCount, cx).truncate())
            .into_any_element()
    }

    fn sync_details(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> AnyElement {
        let accounts = self.sync.read(cx).account_summaries();
        div()
            .id("sync-details")
            .mx_2()
            .mb_2()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .children(
                accounts
                    .into_iter()
                    .map(|account| self.sync_account_detail(account, palette, cx)),
            )
            .child(
                div()
                    .id("sync-now")
                    .named("Check for mail now")
                    .cursor_pointer()
                    .on_press(cx.listener(|this, _, _, cx| {
                        this.sync.update(cx, |hub, cx| hub.sync_now(cx));
                    }))
                    .child(style::text("Sync now", TextRole::SidebarItemSelected, cx)),
            )
            .into_any_element()
    }

    fn sync_account_detail(
        &self,
        account: AccountSyncSummary,
        _palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut meta = sync_status_label(&account.status).to_string();
        if let Some(last_sync) = account.last_sync {
            meta.push_str(" · ");
            meta.push_str(&relative_sync_time(last_sync));
        }
        if account.pending > 0 {
            meta.push_str(&tr!(" · {count} pending", count = account.pending));
        }
        if account.dead > 0 {
            meta.push_str(&tr!(" · {count} failed permanently", count = account.dead));
        }
        div()
            .id(("sync-account", account.id as usize))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(6.0))
                            .rounded_full()
                            .bg(sync_dot_color(&account.status)),
                    )
                    .child(style::text(account.address, TextRole::SidebarItem, cx).truncate()),
            )
            .child(style::text(meta, TextRole::SidebarCount, cx).truncate())
            .when_some(account.last_error, |this, error| {
                let error = words::kept_error_text(&error);
                this.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(error.clone()).build(window, cx)
                })
            })
            .into_any_element()
    }

    fn sidebar_item(
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
        index: usize,
        mailbox: MailboxRow,
        selected: bool,
    ) -> AnyElement {
        let target = mailbox.id;
        let drag_color = style::color(palette.colors.accent_tint);
        let glyph = match mailbox.kind.as_str() {
            "inbox" => Icon::Inbox,
            "sent" => Icon::Send,
            "drafts" => Icon::Document,
            "archive" => Icon::Archive,
            "trash" => Icon::Trash,
            _ => Icon::List,
        };
        let role = if selected {
            TextRole::SidebarItemSelected
        } else {
            TextRole::SidebarItem
        };
        let icon_color = if selected {
            palette.colors.accent
        } else {
            palette.colors.muted
        };
        let count_color = if selected {
            palette.colors.accent
        } else {
            palette.colors.soft
        };
        div()
            .id(("mailbox-drop", target as u64))
            .chosen(selected)
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(px(palette.radii.button))
            .when(selected, |this| {
                this.bg(style::color(palette.colors.accent_tint_deep))
            })
            .on_press(cx.listener(move |this, _event, window, cx| {
                this.select_mailbox(index, window, cx);
                cx.notify();
            }))
            .drag_over::<everyday::MailDrag>(move |style, _, _, _| style.bg(drag_color))
            .on_drop(
                cx.listener(move |this, drag: &everyday::MailDrag, window, cx| {
                    this.drop_mail_on_folder(drag.row, target, window, cx);
                }),
            )
            .child(match mailbox.colour.filter(|_| mailbox.kind == "tag") {
                Some(colour) => div()
                    .w(px(16.0))
                    .flex()
                    .justify_center()
                    .child(tags::dot(colour))
                    .into_any_element(),
                None => icon(glyph)
                    .text_color(style::color(icon_color))
                    .into_any_element(),
            })
            .child(
                div().flex_1().min_w_0().child(
                    style::text(
                        if matches!(mailbox.kind.as_str(), "label" | "tag") {
                            mailbox.name
                        } else {
                            words::mailbox(&snail_services::mailboxes::display_imap_name(
                                &mailbox.name,
                            ))
                        },
                        role,
                        cx,
                    )
                    .truncate(),
                ),
            )
            .when(mailbox.unread > 0, |this| {
                this.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(style::color(count_color))
                        .child(mailbox.unread.to_string()),
                )
            })
            .into_any_element()
    }

    /// A month with no local mail (E21.4). If it is older than local coverage, say so — never a
    /// bare "0 messages" — and offer to look on the server.
    fn scope_empty_state(
        &self,
        _palette: &snail_ui::theme::Theme,
        search: &SearchResults,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = self
            .time_scope
            .map(TimeScope::label)
            .unwrap_or_else(|| tr("this month").into());
        let (title, body) = match search.coverage {
            Some(Coverage::NotDownloaded) => (
                tr!("Mail from {label} isn't downloaded", label = label),
                "Snail keeps the last 30 days of mail on this computer. Older mail is still on the server.",
            ),
            Some(Coverage::Partial) => (
                tr!("No local mail from {label}", label = label),
                "This month is only partly downloaded: the rest of it is still on the server.",
            ),
            _ => (
                tr!("No mail from {label}", label = label),
                "Nothing in this mailbox is dated in this month.",
            ),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(style::text(title, TextRole::SettingsRowTitle, cx))
            .child(style::text(body, TextRole::SettingsRowHelper, cx))
            .into_any_element()
    }

    /// The month chip under the list title (E21.3): `Any time ▾`, or `‹ March 2021 › ✕`.
    fn time_scope_bar(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let scoped = self.time_scope.is_some();
        let small_button = |id: &'static str, glyph: Icon| {
            div()
                .id(id)
                .size(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                .child(icon(glyph).text_color(style::color(palette.colors.secondary)))
        };
        let chip = div()
            .id("time-scope-chip")
            .h(px(26.0))
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(if scoped {
                palette.colors.accent
            } else {
                palette.colors.border_soft
            }))
            .when(scoped, |this| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(|this, _, _, cx| this.toggle_month_picker(cx)))
            .child(icon(Icon::Calendar).text_color(style::color(if scoped {
                palette.colors.accent_text
            } else {
                palette.colors.secondary
            })))
            .child(style::text(
                self.time_scope
                    .map(TimeScope::label)
                    .unwrap_or_else(|| tr("Any time").into()),
                TextRole::ButtonLabel,
                cx,
            ))
            .child(icon(Icon::ChevronDown).text_color(style::color(palette.colors.soft)));
        div()
            .flex()
            .items_center()
            .gap_1()
            .when(scoped, |this| {
                this.child(
                    small_button("time-scope-previous", Icon::Back)
                        .named("Earlier")
                        .on_press(cx.listener(|this, _, _, cx| this.step_time_scope(-1, cx))),
                )
            })
            .child(chip)
            .when_some(self.event_narrow.clone(), |this, narrow| {
                this.child(
                    div()
                        .id("event-narrow-chip")
                        .h(px(26.0))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded(px(palette.radii.button))
                        .bg(style::color(palette.colors.accent_tint))
                        .cursor_pointer()
                        .on_press(cx.listener(|this, _, _, cx| this.set_event_narrow(None, cx)))
                        .child(style::text(
                            tr!("Around: {title}", title = narrow.title),
                            TextRole::ButtonLabel,
                            cx,
                        ))
                        .child(
                            icon(Icon::Close).text_color(style::color(palette.colors.secondary)),
                        ),
                )
            })
            .when(scoped, |this| {
                this.child(
                    small_button("time-scope-next", Icon::ChevronRight)
                        .named("Later")
                        .on_press(cx.listener(|this, _, _, cx| this.step_time_scope(1, cx))),
                )
                .child(div().flex_1())
                .child(
                    small_button("time-scope-clear", Icon::Close)
                        .named("Any time")
                        .on_press(cx.listener(|this, _, _, cx| this.set_time_scope(None, cx))),
                )
            })
            .into_any_element()
    }

    /// The month picker (E21.3): a year stepper over a 4 × 3 grid of months, each shaded by how
    /// much mail it holds. Months before local coverage say so rather than showing zero (E21.4).
    fn month_picker_overlay(&self, compact: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.month_picker.as_ref()?;
        let palette = style::palette(cx);
        let year = picker.year;
        let stats = picker.stats.as_ref();
        let (first_year, last_year) = stats
            .and_then(|stats| stats.years)
            .map(|(oldest, newest)| {
                let this_year =
                    snail_core::months::month_of(current_epoch(), crate::mail_model::local_zone())
                        .year;
                (oldest.min(year), newest.max(this_year))
            })
            .unwrap_or((year, year));
        let peak = stats
            .map(|stats| stats.counts.iter().copied().max().unwrap_or(0))
            .unwrap_or(0)
            .max(1);
        let selected = self.time_scope.filter(|scope| scope.day.is_none());

        let stepper = |id: &'static str, glyph: Icon, target: i32, enabled: bool| {
            div()
                .id(id)
                .size(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(palette.radii.button))
                .opacity(if enabled { 1.0 } else { 0.35 })
                .when(enabled, |this| {
                    this.cursor_pointer()
                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                        .on_press(
                            cx.listener(move |this, _, _, cx| this.load_picker_year(target, cx)),
                        )
                })
                .child(icon(glyph).text_color(style::color(palette.colors.secondary)))
        };

        let mut grid = div().flex().flex_wrap().gap_1();
        for month in 1..=12u32 {
            let ym = YearMonth { year, month };
            let count = stats.map(|stats| stats.counts[month as usize - 1]);
            let coverage = stats
                .map(|stats| stats.coverage[month as usize - 1])
                .unwrap_or(Coverage::Complete);
            let is_selected = selected.is_some_and(|scope| scope.month == ym);
            // Not downloaded *and* nothing local: a month with local mail shows its count, marked
            // partial, since what is there is real but may not be all of it.
            let missing = coverage == Coverage::NotDownloaded && count.unwrap_or(0) == 0;
            // Heatmap: the busiest month is the deepest tint.
            let mut heat = style::color(palette.colors.accent);
            heat.a = match count {
                Some(count) if count > 0 && !missing => 0.08 + 0.34 * (count as f32 / peak as f32),
                _ => 0.0,
            };
            let detail = match (count, coverage) {
                (None, _) => "…".to_string(),
                (Some(0), Coverage::NotDownloaded) => "remote".to_string(),
                (Some(count), Coverage::Complete) => count.to_string(),
                (Some(count), _) => tr!("{count} · part", count = count),
            };
            grid = grid.child(
                div()
                    .id(("month-cell", month as usize))
                    .w(px(64.0))
                    .h(px(46.0))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .px_2()
                    .gap(px(2.0))
                    .rounded(px(palette.radii.control))
                    .bg(heat)
                    .border_1()
                    .when(missing, |this| this.border_dashed())
                    .border_color(style::color(if is_selected {
                        palette.colors.accent
                    } else if missing {
                        palette.colors.border_strong
                    } else {
                        palette.colors.border_hairline
                    }))
                    .cursor_pointer()
                    .hover(|this| this.border_color(style::color(palette.colors.accent)))
                    .on_press(cx.listener(move |this, _, _, cx| {
                        this.set_time_scope(Some(TimeScope::month(ym)), cx)
                    }))
                    .child(style::text(
                        words::date(&ym.date(1), "%b"),
                        if missing {
                            TextRole::SidebarItem
                        } else {
                            TextRole::SidebarItemSelected
                        },
                        cx,
                    ))
                    .child(style::text(detail, TextRole::SidebarCount, cx)),
            );
        }

        let card = div()
            .id("month-picker")
            .absolute()
            .top(px(palette.metrics.titlebar_h + 84.0))
            .left(px(if compact {
                12.0
            } else {
                palette.metrics.sidebar_w + 12.0
            }))
            .w(px(298.0))
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_strong))
            .bg(style::color(palette.colors.card))
            .shadow_lg()
            // Clicks inside the card must not reach the click-away layer behind it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(stepper(
                        "picker-year-back",
                        Icon::Back,
                        year - 1,
                        year > first_year,
                    ))
                    .child(style::text(year.to_string(), TextRole::ListHeaderTitle, cx))
                    .child(stepper(
                        "picker-year-next",
                        Icon::ChevronRight,
                        year + 1,
                        year < last_year,
                    )),
            )
            .child(grid)
            .child(
                div()
                    .id("picker-any-time")
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .on_press(cx.listener(|this, _, _, cx| this.set_time_scope(None, cx)))
                    .child(style::text("Any time", TextRole::ButtonLabel, cx)),
            );
        Some(
            div()
                .absolute()
                .inset_0()
                // Click away to close.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.month_picker = None;
                        cx.notify();
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }

    fn list(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let selection = self.selection.clone();

        // Header: the mailbox, or the active query and its result count (E9.3).
        let (title, meta) = match &self.search {
            Some(search) => (
                if search.describe.is_empty() {
                    tr("Search").to_string()
                } else {
                    search.describe.clone()
                },
                if search.running {
                    tr("searching…").to_string()
                } else {
                    let more = if search.hits.len() as u32 >= search.limit {
                        "+"
                    } else {
                        ""
                    };
                    // "50+" means there are more, so it counts as many.
                    let hits = search.hits.len();
                    let count = format!("{hits}{more}");
                    let found = if search.browsing {
                        trn!(hits, "{count} message", "{count} messages", count = count)
                    } else {
                        trn!(hits, "{count} result", "{count} results", count = count)
                    };
                    match search.coverage {
                        // An empty month before local mail is not "0 messages" (E21.4).
                        Some(Coverage::NotDownloaded) if search.hits.is_empty() => {
                            tr("not downloaded").to_string()
                        }
                        Some(Coverage::Partial | Coverage::NotDownloaded) => {
                            tr!("{found} · partly downloaded", found = found)
                        }
                        _ => found,
                    }
                },
            ),
            None => {
                let title = self
                    .mailboxes
                    .get(self.selected_mailbox)
                    .map(|mailbox| words::mailbox(&mailbox.name))
                    .unwrap_or_else(|| tr("Mail").into());
                let unread = self
                    .mailboxes
                    .get(self.selected_mailbox)
                    .map(|mailbox| mailbox.unread)
                    .unwrap_or(0);
                (title, tr!("{count} unread", count = unread))
            }
        };

        let header = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(style::text(title, TextRole::ListHeaderTitle, cx))
                    .child(style::text(meta, TextRole::ListHeaderMeta, cx)),
            )
            .child(self.quick_mail_controls(palette, cx))
            .when_some(
                self.search_suggestions
                    .as_ref()
                    .filter(|(query, hits)| query == &self.search_query && !hits.is_empty()),
                |this, (_, hits)| this.child(self.suggestions_panel(hits, cx)),
            )
            .when(self.person_narrow.is_some(), |this| {
                this.child(
                    crate::message_actions::button("clear-person-mail", "Clear contact filter", cx)
                        .on_press(cx.listener(|this, _, window, cx| this.clear_search(window, cx))),
                )
            })
            .when(settings::mail_by_month(cx), |this| {
                this.child(self.time_scope_bar(palette, cx))
            });

        let body = if let Some(search) = self
            .search
            .as_ref()
            .filter(|search| search.browsing && !search.running && search.hits.is_empty())
        {
            self.scope_empty_state(palette, search, cx)
        } else if let Some(search) = &self.search {
            Self::search_results(
                &self.search_scroll,
                search,
                self.row_tags.clone(),
                selection,
                weak,
                cx,
            )
        } else if self.rows.is_empty() {
            let state = if self.list_loading || self.sync.read(cx).is_first_sync() {
                EmptyState::FirstSync
            } else {
                EmptyState::EmptyMailbox
            };
            div()
                .flex_1()
                .child(Self::empty_state(palette, cx, state))
                .into_any_element()
        } else {
            let rows = self.rows.clone();
            let row_ids = self.row_ids.clone();
            let tags = self.row_tags.clone();
            let count = self.rows.len();
            div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list("message-list", count, move |range, _window, cx| {
                        let palette = style::palette(cx);
                        range
                            .map(|index| {
                                Self::row(
                                    palette,
                                    &rows[index],
                                    tags.get(&rows[index].id).map_or(&[], Vec::as_slice),
                                    selection.is_selected(rows[index].id),
                                    weak.clone(),
                                    row_ids.clone(),
                                    cx,
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                    .track_scroll(&self.list_scroll)
                    .size_full(),
                )
                .into_any_element()
        };

        let list_focus = self.list_focus.clone();
        div()
            .flex_none()
            .w(px(palette.metrics.list_w))
            .h_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.list_ground))
            .border_r_1()
            .border_color(style::color(palette.colors.border_soft))
            .id("message-list")
            .role(Role::ListBox)
            .aria_label(tr("Messages"))
            .key_context("List")
            .track_focus(&self.list_focus)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&list_focus, cx);
            })
            .child(header)
            .child(body)
            .when_some(self.search.as_ref(), |view, search| {
                view.when(search.remote_eligible && !search.running, |view| {
                    view.child(self.server_search_panel(palette, search, cx))
                })
            })
            .into_any_element()
    }

    /// The grouped search results: a mailbox header, then its hits, all in one `uniform_list`
    /// because headers and hits share a height (E9.4).
    fn search_results(
        scroll: &UniformListScrollHandle,
        search: &SearchResults,
        tags: Arc<std::collections::HashMap<i64, Vec<Tag>>>,
        selection: Selection,
        weak: WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        if search.hits.is_empty() {
            let message = if search.running {
                "Searching…"
            } else {
                "No results"
            };
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(style::text(
                    message.to_string(),
                    TextRole::ListHeaderMeta,
                    cx,
                ))
                .into_any_element();
        }

        let mut list_rows: Vec<SearchListRow> = Vec::new();
        let mut index = 0;
        while index < search.hits.len() {
            let name = search.hits[index]
                .mailbox_name
                .as_deref()
                .map_or_else(|| tr("Other").into(), words::mailbox);
            let start = index;
            while index < search.hits.len()
                && search.hits[index].mailbox_name == search.hits[start].mailbox_name
            {
                index += 1;
            }
            if search.grouped {
                list_rows.push(SearchListRow::Header {
                    name,
                    count: index - start,
                });
            }
            for hit in start..index {
                list_rows.push(SearchListRow::Hit(hit));
            }
        }
        let hits = Arc::new(search.hits.clone());
        let list_rows = Arc::new(list_rows);
        let count = list_rows.len();
        let ids = Arc::new(search.hits.iter().map(|hit| hit.id).collect::<Vec<i64>>());

        div()
            .flex_1()
            .min_h_0()
            .child(
                uniform_list("search-results", count, move |range, _window, cx| {
                    let palette = style::palette(cx);
                    range
                        .map(|index| match &list_rows[index] {
                            SearchListRow::Header { name, count } => {
                                Self::search_header(palette, name, *count, cx)
                            }
                            SearchListRow::Hit(hit) => {
                                let row = Self::hit_row(&hits[*hit]);
                                Self::row(
                                    palette,
                                    &row,
                                    tags.get(&row.id).map_or(&[], Vec::as_slice),
                                    selection.is_selected(row.id),
                                    weak.clone(),
                                    ids.clone(),
                                    cx,
                                )
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(scroll)
                .size_full(),
            )
            .into_any_element()
    }

    /// A group header, drawn at exactly a result row's height so one `uniform_list` holds both (9.4).
    fn search_header(
        palette: &snail_ui::theme::Theme,
        name: &str,
        count: usize,
        cx: &App,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .h(px(snail_ui::text::message_row_height()))
            .overflow_hidden()
            .bg(style::color(palette.colors.sunken))
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .child(style::text(name.to_string(), TextRole::SectionLabel, cx))
            .child(style::text(count.to_string(), TextRole::SectionLabel, cx))
            .into_any_element()
    }

    /// A search hit as a list row, so it reuses the message row exactly (E9.4).
    fn hit_row(hit: &SearchHit) -> MessageRow {
        MessageRow {
            id: hit.id,
            subject: hit.subject.clone(),
            from_name: hit.from_name.clone(),
            from_addr: hit.from_addr.clone(),
            date: hit.date,
            preview: hit.preview.clone(),
            unread: hit.unread,
            body_hash: None,
        }
    }

    fn row(
        palette: &snail_ui::theme::Theme,
        row: &MessageRow,
        tags: &[Tag],
        selected: bool,
        weak: WeakEntity<Self>,
        ids: Arc<Vec<i64>>,
        cx: &App,
    ) -> AnyElement {
        let id = row.id;
        // Each field is one flowing paragraph; GPUI wraps and clamps it at the row's real width.
        let single_line = snail_ui::preview::single_line;
        let sender = single_line(
            row.from_name
                .as_deref()
                .or(row.from_addr.as_deref())
                .unwrap_or(tr("(unknown)")),
        );
        let subject = single_line(row.subject.as_deref().unwrap_or(tr("(no subject)")));
        let preview = single_line(row.preview.as_deref().unwrap_or_default());
        let unread = row.unread;
        let timestamp = row.date.map(row_timestamp).unwrap_or_default();

        let click = weak.clone();
        let drag_origin = weak.clone();
        let export_origin = weak;
        let payload = everyday::MailDrag {
            row: id,
            title: subject.clone(),
        };
        let base = div()
            .id(("mail-message-row", id as u64))
            .in_list(
                format!(
                    "{}{sender}, {subject}, {timestamp}",
                    if unread { tr("Unread, ") } else { "" }
                ),
                selected,
            )
            .relative()
            .w_full()
            // Tall enough for its own text (derived from the text roles), so clipping it below can
            // only ever trim what the clamps have already cut.
            .h(px(snail_ui::text::message_row_height()))
            // Nothing a row draws may reach the next one.
            .overflow_hidden()
            .flex()
            .gap_2()
            .px_4()
            .py(px(snail_ui::text::MESSAGE_ROW_PADDING_Y))
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .when(selected, |this| {
                this.bg(style::color(palette.colors.accent_tint))
            })
            .when(!selected, |this| this.hover(|s| s.bg(rgba(0x00000008))))
            .on_click(move |event, _window, cx| {
                click
                    .update(cx, |this, cx| {
                        if event.click_count() == 2 {
                            this.show_message_window(id, cx);
                            return;
                        }
                        let modifiers = event.modifiers();
                        if modifiers.platform || modifiers.control {
                            if this.selection.cursor().is_some() {
                                this.selection.toggle(id);
                            } else {
                                this.selection.select_in(&ids, id);
                            }
                        } else if modifiers.shift {
                            this.selection.extend_to(&ids, id);
                        } else {
                            this.selection.select_in(&ids, id);
                        }
                        this.action_menu = false;
                        this.load_reading(cx);
                        cx.notify();
                    })
                    .ok();
            })
            .on_drag(payload, move |payload, _, _, cx| {
                let selected = drag_origin
                    .read_with(cx, |shell, _| shell.dragged_messages(payload.row).len())
                    .unwrap_or(1);
                cx.new(|_| {
                    everyday::DragLabel(if selected > 1 {
                        trn!(selected, "{count} message", "{count} messages")
                    } else {
                        payload.title.clone()
                    })
                })
            })
            .external_drag_payload(move |payload: &everyday::MailDrag, _, cx| {
                export_origin
                    .update(cx, |this, cx| this.drag_message_file(payload.row, cx))
                    .ok()
                    .flatten()
            });
        // Xcalibur marks a selection with its neutral fill alone, as xxplorer does.
        base.when(selected && !palette.panels, |this| {
            this.child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .w(px(3.0))
                    .h_full()
                    .bg(style::color(palette.colors.accent)),
            )
        })
        .child(
            div()
                .flex_none()
                .mt(px(4.0))
                .w(px(7.0))
                .h(px(7.0))
                .rounded_full()
                .when(unread, |this| this.bg(style::color(palette.colors.accent))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(snail_ui::text::MESSAGE_ROW_GAP))
                // The sender, with the time pushed to the top-right corner, baseline-aligned
                // (mail handoff, list row line 1). The sender truncates; the time never does.
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap_2()
                        .child(
                            div().flex_1().min_w_0().child(
                                style::text(
                                    sender,
                                    if unread {
                                        TextRole::RowSenderUnread
                                    } else {
                                        TextRole::RowSenderRead
                                    },
                                    cx,
                                )
                                .truncate(),
                            ),
                        )
                        .child(div().flex_none().child(style::text(
                            timestamp,
                            TextRole::RowTimestamp,
                            cx,
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div().flex_1().min_w_0().child(
                                style::text(
                                    subject,
                                    if unread {
                                        TextRole::RowSubjectUnread
                                    } else {
                                        TextRole::RowSubjectRead
                                    },
                                    cx,
                                )
                                .truncate(),
                            ),
                        )
                        // One name fits beside a subject; the others are their colours.
                        .children(
                            tags.first()
                                .map(|tag| tags::chip(tag, cx).max_w(px(90.0)).flex_none()),
                        )
                        .children(tags.iter().skip(1).take(3).map(|tag| tags::dot(tag.colour))),
                )
                // Two lines with an ellipsis, measured on the shaped text — including a long URL,
                // which wraps at character boundaries rather than overflowing (E5.3).
                .child(
                    style::text(preview, TextRole::RowPreview, cx)
                        .line_clamp(2)
                        .text_ellipsis(),
                ),
        )
        .into_any_element()
    }

    /// Apply a triage action to the whole selection (E8.4/E8.7) and arm the undo bar (E8.5).
    fn triage_selection(
        &mut self,
        action: snail_core::triage::TriageAction,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = self.selection.selected_ids();
        let is_trash = action == snail_core::triage::TriageAction::Trash;
        let ops: Vec<i64> = ids
            .iter()
            .filter_map(|id| {
                if is_trash && self.mail.discard_draft(*id) {
                    return None;
                }
                self.mail.triage(*id, &action)
            })
            .collect();
        if !ops.is_empty() {
            self.undo = Some(UndoBar {
                ops,
                label: tr(label).to_string(),
                at: Instant::now(),
            });
        }
        let _ = window;
        self.reload(cx);
        cx.notify();
    }

    /// Toggle read/unread on the selection (E8.4).
    fn toggle_read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selection.cursor() else {
            return;
        };
        let unread = self
            .reading
            .as_ref()
            .filter(|_| self.reading_id == Some(id))
            .is_some_and(|reading| reading.unread);
        self.triage_selection(
            snail_core::triage::TriageAction::MarkRead(unread),
            if unread {
                "Marked read"
            } else {
                "Marked unread"
            },
            window,
            cx,
        );
    }

    /// Conversation-level archive: every message in the cursor's thread (E8.8).
    fn archive_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message_id) = self.selection.cursor() else {
            return;
        };
        let ids: Vec<i64> = self
            .reading
            .as_ref()
            .filter(|_| self.reading_id == Some(message_id))
            .into_iter()
            .flat_map(|reading| reading.thread.iter())
            .map(|row| row.id)
            .collect();
        let ops: Vec<i64> = ids
            .iter()
            .filter_map(|id| {
                self.mail
                    .triage(*id, &snail_core::triage::TriageAction::Archive)
            })
            .collect();
        if !ops.is_empty() {
            self.undo = Some(UndoBar {
                ops,
                label: tr("Conversation archived").into(),
                at: Instant::now(),
            });
        }
        let _ = window;
        self.reload(cx);
        cx.notify();
    }

    /// How many search results to ask for (E9.3): enough to feel complete, bounded for speed.
    const SEARCH_LIMIT: u32 = 300;
    /// Rows for a month scope (E21.3): a busy month in a busy mailbox, still cheap to list.
    const SCOPE_LIMIT: u32 = 25_000;

    /// ⌘F puts the caret in the search box (E9.6).
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.search_input.clone();
        input.update(cx, |state, cx| state.focus(window, cx));
    }

    fn on_search_changed(&mut self, cx: &mut Context<Self>) {
        self.person_narrow = None;
        self.search_query = self.search_input.read(cx).value().to_string();
        self.run_search(cx);
        self.request_search_suggestions(cx);
    }

    /// Clear the box and restore the mailbox list (E9.6). `set_value` does not emit `Change`, so the
    /// rerun is explicit.
    /// What month counts are restricted to: the open mailbox (E21.2).
    fn count_scope(&self) -> CountScope {
        let mailbox = self.mailboxes.get(self.selected_mailbox);
        CountScope {
            account_id: mailbox.map(|mailbox| mailbox.account_id),
            mailbox_id: mailbox.map(|mailbox| mailbox.id),
        }
    }

    /// Narrow the list to a month or day, or (`None`) back to the whole mailbox (E21.3).
    fn set_time_scope(&mut self, scope: Option<TimeScope>, cx: &mut Context<Self>) {
        self.person_narrow = None;
        let month_changed =
            self.time_scope.map(|scope| scope.month) != scope.map(|scope| scope.month);
        self.time_scope = scope;
        self.month_picker = None;
        self.event_narrow = None;
        if scope.is_none() {
            self.month_detail = None;
        } else if month_changed || self.month_detail.is_none() {
            self.load_month_detail(cx);
        }
        self.selection = Selection::new();
        self.reading = None;
        self.reading_id = None;
        self.run_search(cx);
        cx.notify();
    }

    /// `‹` / `›` and `[` / `]`: the previous or next month (or day, when one day is chosen).
    fn step_time_scope(&mut self, delta: i32, cx: &mut Context<Self>) {
        let Some(scope) = self.time_scope else {
            return;
        };
        let next = match scope.day {
            None => TimeScope::month(scope.month.add(delta)),
            Some(day) => {
                let date =
                    chrono::NaiveDate::from_ymd_opt(scope.month.year, scope.month.month, day)
                        .and_then(|date| {
                            date.checked_add_signed(chrono::Duration::days(delta as i64))
                        });
                match date {
                    Some(date) => TimeScope {
                        month: YearMonth {
                            year: chrono::Datelike::year(&date),
                            month: chrono::Datelike::month(&date),
                        },
                        day: Some(chrono::Datelike::day(&date)),
                    },
                    None => scope,
                }
            }
        };
        self.set_time_scope(Some(next), cx);
    }

    /// Open the month picker (or close it), on the scope's year, else the open message's, else
    /// this year (E21 product decisions).
    fn toggle_month_picker(&mut self, cx: &mut Context<Self>) {
        if self.month_picker.take().is_some() {
            cx.notify();
            return;
        }
        let tz = crate::mail_model::local_zone();
        let year = self
            .time_scope
            .map(|scope| scope.month.year)
            .or_else(|| {
                let id = self.selection.cursor()?;
                let date = self.mail.message(id)?.date?;
                Some(snail_core::months::month_of(date, tz).year)
            })
            .unwrap_or_else(|| snail_core::months::month_of(current_epoch(), tz).year);
        self.load_picker_year(year, cx);
    }

    /// Load the month rail (E21.5) for the scope's month, off the UI thread.
    fn load_month_detail(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.time_scope else {
            return;
        };
        self.detail_generation += 1;
        let generation = self.detail_generation;
        let mail = self.mail.clone();
        let count_scope = self.count_scope();
        let task = cx.background_executor().spawn_guarded(async move {
            Some(mail.month_detail(scope.month, count_scope, crate::mail_model::local_zone()))
        });
        cx.spawn(async move |this, cx| {
            let detail = task.await;
            this.update(cx, |this, cx| {
                if this.detail_generation == generation {
                    this.month_detail = detail;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Narrow to mail around an event (E21.6), or (`None`) back to the month.
    fn set_event_narrow(&mut self, narrow: Option<EventNarrow>, cx: &mut Context<Self>) {
        self.event_narrow = narrow;
        self.selection = Selection::new();
        self.reading = None;
        self.reading_id = None;
        self.run_search(cx);
        cx.notify();
    }

    /// Choose a day in the mini-month (E21.5); choosing it again returns to the whole month.
    fn toggle_scope_day(&mut self, day: u32, cx: &mut Context<Self>) {
        let Some(scope) = self.time_scope else {
            return;
        };
        let next = if scope.day == Some(day) {
            TimeScope::month(scope.month)
        } else {
            TimeScope {
                month: scope.month,
                day: Some(day),
            }
        };
        self.set_time_scope(Some(next), cx);
    }

    /// The left rail while a month is in scope (E21.5): the month at a glance, its events and
    /// its people. Otherwise, the mailbox sidebar.
    /// New message, at the head of the mail sidebar: a quiet full-width control in the
    /// sidebar's own type, as the suite leads its sidebars with the primary action, with the
    /// accent kept to its icon and the shortcut shown beside it.
    fn compose_button(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> Div {
        let shortcut = crate::commands::binding_label(
            command(CommandId::Compose),
            if cfg!(target_os = "macos") {
                ShortcutPlatform::Mac
            } else {
                ShortcutPlatform::Other
            },
            cx,
        );
        div().flex_none().mb_3().child(
            div()
                .id("compose-sidebar")
                .h(px(32.0))
                .px_2()
                .flex()
                .items_center()
                .gap_2()
                .rounded(px(palette.radii.control))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.card))
                .cursor_pointer()
                .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
                .on_press(cx.listener(|this, _, _, cx| {
                    crate::compose::open(this.mail.clone(), Default::default(), cx)
                }))
                // An svg is painted with its own text colour, not the parent's.
                .child(icon(Icon::Plus).text_color(style::color(palette.colors.accent)))
                .child(style::text(
                    "New message",
                    TextRole::SidebarItemSelected,
                    cx,
                ))
                .child(div().flex_1())
                .child(style::text(shortcut, TextRole::Kbd, cx)),
        )
    }

    fn left_rail(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> AnyElement {
        match self.time_scope {
            Some(scope) if settings::mail_by_month(cx) => self.month_rail(palette, scope, cx),
            _ => self.sidebar(palette, cx),
        }
    }

    fn month_rail(
        &self,
        palette: &snail_ui::theme::Theme,
        scope: TimeScope,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let compose = self.compose_button(palette, cx);
        let detail = self
            .month_detail
            .as_ref()
            .filter(|detail| detail.month == scope.month);
        let mailbox = self
            .mailboxes
            .get(self.selected_mailbox)
            .map(|mailbox| words::mailbox(&mailbox.name))
            .unwrap_or_else(|| tr("Mail").into());

        // Mini-month: a Sunday-first grid of the month's days, shaded by mail.
        let first = chrono::NaiveDate::from_ymd_opt(scope.month.year, scope.month.month, 1)
            .expect("valid month");
        let lead = chrono::Datelike::weekday(&first).num_days_from_sunday() as usize;
        let days = scope.month.days() as usize;
        let peak = detail
            .map(|detail| detail.days.iter().copied().max().unwrap_or(0))
            .unwrap_or(0)
            .max(1);
        let mut grid = div().flex().flex_wrap();
        for day in snail_ui::calendar::week_days_from(chrono::Weekday::Sun) {
            let letter = words::weekday_letter(day);
            grid = grid.child(
                div()
                    .w(px(28.0))
                    .h(px(20.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(style::text(letter, TextRole::WeekdayLabel, cx)),
            );
        }
        for _ in 0..lead {
            grid = grid.child(div().w(px(28.0)).h(px(28.0)));
        }
        for day in 1..=days {
            let count = detail.and_then(|detail| detail.days.get(day - 1).copied());
            let selected = scope.day == Some(day as u32);
            let mut heat = style::color(palette.colors.accent);
            heat.a = match count {
                Some(count) if count > 0 => 0.10 + 0.45 * (count as f32 / peak as f32),
                _ => 0.0,
            };
            grid = grid.child(
                div()
                    .id(("rail-day", day))
                    .w(px(28.0))
                    .h(px(28.0))
                    .p(px(2.0))
                    .child(
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(palette.radii.control))
                            .bg(heat)
                            .border_1()
                            .border_color(style::color(if selected {
                                palette.colors.accent
                            } else {
                                [0, 0, 0, 0]
                            }))
                            .cursor_pointer()
                            .hover(|this| this.border_color(style::color(palette.colors.accent)))
                            .child(style::text(
                                day.to_string(),
                                if count.unwrap_or(0) > 0 {
                                    TextRole::SidebarItemSelected
                                } else {
                                    TextRole::SidebarItem
                                },
                                cx,
                            )),
                    )
                    .on_press(
                        cx.listener(move |this, _, _, cx| this.toggle_scope_day(day as u32, cx)),
                    ),
            );
        }

        let section = |label: &'static str| {
            div()
                .pt_4()
                .pb_1()
                .child(style::text(label, TextRole::SectionLabel, cx))
        };

        let tz = crate::mail_model::local_zone();
        let mut events = div().flex().flex_col();
        match detail.map(|detail| &detail.events) {
            Some(list) if !list.is_empty() => {
                for (index, event) in list.iter().take(12).enumerate() {
                    let narrow = EventNarrow {
                        title: event.title.clone(),
                        start: event.start,
                        attendees: event.attendees.clone(),
                    };
                    let active = self.event_narrow.as_ref() == Some(&narrow);
                    let date = words::date(&snail_core::months::date_of(event.start, tz), "%b %-d");
                    events = events.child(
                        div()
                            .id(("rail-event", index))
                            .px_2()
                            .py_1()
                            .flex()
                            .gap_2()
                            .rounded(px(palette.radii.button))
                            .when(active, |this| {
                                this.bg(style::color(palette.colors.accent_tint))
                            })
                            .cursor_pointer()
                            .hover(|this| this.bg(style::color(palette.colors.sunken)))
                            .on_press(cx.listener(move |this, _, _, cx| {
                                let next = if active { None } else { Some(narrow.clone()) };
                                this.set_event_narrow(next, cx)
                            }))
                            .child(div().w(px(46.0)).child(style::text(
                                date,
                                TextRole::EventTime,
                                cx,
                            )))
                            .child(
                                div().flex_1().min_w_0().child(
                                    style::text(event.title.clone(), TextRole::SidebarItem, cx)
                                        .truncate(),
                                ),
                            ),
                    );
                }
            }
            Some(_) => {
                events = events.child(div().px_2().child(style::text(
                    "No events this month",
                    TextRole::ListHeaderMeta,
                    cx,
                )));
            }
            None => {}
        }

        let mut people = div().flex().flex_col();
        if let Some(detail) = detail {
            for (index, person) in detail.people.iter().enumerate() {
                let query = format!("from:{}", person.address);
                people = people.child(
                    div()
                        .id(("rail-person", index))
                        .px_2()
                        .py_1()
                        .flex()
                        .gap_2()
                        .rounded(px(palette.radii.button))
                        .cursor_pointer()
                        .hover(|this| this.bg(style::color(palette.colors.sunken)))
                        .on_press(cx.listener(move |this, _, window, cx| {
                            // `from:` ANDs with the month, so this is "their mail, this month".
                            let input = this.search_input.clone();
                            let text = query.clone();
                            input.update(cx, |state, cx| state.set_value(text, window, cx));
                            this.search_query = query.clone();
                            this.run_search(cx);
                        }))
                        .child(
                            div().flex_1().min_w_0().child(
                                style::text(
                                    person
                                        .name
                                        .clone()
                                        .unwrap_or_else(|| person.address.clone()),
                                    TextRole::SidebarItem,
                                    cx,
                                )
                                .truncate(),
                            ),
                        )
                        .child(style::text(
                            person.count.to_string(),
                            TextRole::SidebarCount,
                            cx,
                        )),
                );
            }
            if detail.people.is_empty() {
                people = people.child(div().px_2().child(style::text(
                    "No mail this month",
                    TextRole::ListHeaderMeta,
                    cx,
                )));
            }
        }

        div()
            .id("month-rail")
            .flex_none()
            .w(px(palette.metrics.sidebar_w))
            .h_full()
            .flex()
            .flex_col()
            .px_3()
            .py_3()
            .overflow_y_scroll()
            .bg(style::color(palette.colors.chrome))
            .child(compose)
            .border_r_1()
            .border_color(style::sidebar_edge(palette))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(style::text(
                                words::date(&scope.month.date(1), "%B %Y"),
                                TextRole::ListHeaderTitle,
                                cx,
                            ))
                            .child(style::text(mailbox, TextRole::ListHeaderMeta, cx)),
                    )
                    .child(
                        div()
                            .id("month-rail-close")
                            .named("Close")
                            .size(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(palette.radii.button))
                            .cursor_pointer()
                            .hover(|this| this.bg(style::color(palette.colors.sunken)))
                            .on_press(cx.listener(|this, _, _, cx| this.set_time_scope(None, cx)))
                            .child(
                                icon(Icon::Close)
                                    .text_color(style::color(palette.colors.secondary)),
                            ),
                    ),
            )
            .child(div().pt_3().child(grid))
            .child(section("EVENTS"))
            .child(events)
            .child(section("TOP PEOPLE"))
            .child(people)
            .into_any_element()
    }

    /// Show `year` in the picker and count its months on the background executor.
    fn load_picker_year(&mut self, year: i32, cx: &mut Context<Self>) {
        self.picker_generation += 1;
        let generation = self.picker_generation;
        let scope = self.count_scope();
        let key = (year, scope.mailbox_id);
        if let Some(stats) = self.year_stats_cache.get(&key) {
            self.month_picker = Some(MonthPicker {
                year,
                stats: Some(stats.clone()),
            });
            cx.notify();
            return;
        }
        self.month_picker = Some(MonthPicker { year, stats: None });
        cx.notify();
        let mail = self.mail.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            Some(mail.year_stats(year, scope, crate::mail_model::local_zone()))
        });
        cx.spawn(async move |this, cx| {
            let Some(stats) = task.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.year_stats_cache.insert(key, stats.clone());
                if this.picker_generation != generation {
                    return;
                }
                if let Some(picker) = this.month_picker.as_mut() {
                    picker.stats = Some(stats);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.person_narrow = None;
        self.dismiss_search_suggestions(cx);
        let input = self.search_input.clone();
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.search_query.clear();
        self.run_search(cx);
    }

    /// Run the query on the background executor, guarded by a generation so a slow earlier query
    /// cannot overwrite a newer one (E9.3).
    fn run_search(&mut self, cx: &mut Context<Self>) {
        self.search_generation += 1;
        let generation = self.search_generation;
        let scope = self.time_scope;
        if self.search_query.trim().is_empty()
            && scope.is_none()
            && self.person_narrow.is_none()
            && !self.has_quick_scope()
        {
            self.remote_search_generation = self.remote_search_generation.wrapping_add(1);
            if self.search.take().is_some() {
                self.selection = Selection::new();
                self.reading = None;
                self.reading_id = None;
            }
            cx.notify();
            return;
        }
        let parsed = snail_ui::search::parse(&self.search_query, current_epoch());
        let mut criteria = MailModel::search_criteria(&parsed);
        let mut describe = parsed.describe();
        let mut range = None;
        if let Some(scope) = scope {
            // E21.3: the month narrows whatever else the query asks, inside the open mailbox
            // unless the query names one with `in:`.
            let (mut start, mut end) = scope.range(crate::mail_model::local_zone());
            if let Some(narrow) = &self.event_narrow {
                // E21.6: the event's people, three days either side of it.
                start = narrow.start - EVENT_NARROW_SECS;
                end = narrow.start + EVENT_NARROW_SECS;
                criteria.participants = narrow.attendees.clone();
            }
            range = Some((start, end));
            criteria.after = Some(criteria.after.map_or(start, |after| after.max(start)));
            criteria.before = Some(criteria.before.map_or(end, |before| before.min(end)));
            if criteria.mailbox.is_none() {
                criteria.mailbox_id = self
                    .mailboxes
                    .get(self.selected_mailbox)
                    .map(|mailbox| mailbox.id);
            }
            if describe.is_empty() {
                describe = match &self.event_narrow {
                    Some(narrow) => tr!("Around {title}", title = narrow.title),
                    None => self
                        .mailboxes
                        .get(self.selected_mailbox)
                        .map(|mailbox| words::mailbox(&mailbox.name))
                        .unwrap_or_else(|| tr("Mail").into()),
                };
            }
        }
        self.apply_quick_scope(&mut criteria, scope.is_some());
        if let Some(person) = &self.person_narrow {
            criteria.participants = person.addresses.clone();
            criteria.mailbox_id = None;
            criteria.smart = None;
            criteria.sort = crate::mail_model::MailSort::Date;
            describe = tr!("Mail with {name}", name = person.name);
        }
        let is_browsing_all = self.person_narrow.is_none()
            && self.search_query.trim().is_empty()
            && self.has_quick_scope();
        if describe.is_empty()
            || self.person_narrow.is_none()
                && self.smart_mailbox.is_some()
                && self.search_query.trim().is_empty()
        {
            describe = self.current_mail_label();
        }
        // A month is browsed, not searched: it can hold far more than a page of hits.
        let limit = if is_browsing_all {
            LIST_LIMIT
        } else if scope.is_some() {
            Self::SCOPE_LIMIT
        } else {
            Self::SEARCH_LIMIT
        };
        let remote = match self.search.as_mut() {
            Some(active) if active.criteria == criteria => std::mem::take(&mut active.remote),
            _ => {
                self.remote_search_generation = self.remote_search_generation.wrapping_add(1);
                search_panel::RemoteSearch::default()
            }
        };
        self.search = Some(SearchResults {
            hits: Vec::new(),
            criteria: criteria.clone(),
            running: true,
            describe,
            grouped: criteria.mailbox_id.is_none()
                && criteria.sort == crate::mail_model::MailSort::Grouped,
            limit,
            browsing: scope.is_some() && parsed.describe().is_empty(),
            coverage: None,
            remote,
            remote_eligible: !parsed.is_empty() || scope.is_some() || self.person_narrow.is_some(),
        });
        let mail = self.mail.clone();
        let account_id = self.count_scope().account_id;
        let task = cx.background_executor().spawn_guarded(async move {
            let coverage = range.map(|(start, end)| mail.coverage_for(start, end, account_id));
            let hits = mail.search(&criteria, limit);
            let ids: Vec<i64> = hits.iter().map(|hit| hit.id).collect();
            let tags = mail.row_tags(&ids, criteria.mailbox_id);
            (hits, coverage, tags)
        });
        cx.spawn(async move |this, cx| {
            let (hits, coverage, tags) = task.await;
            this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                let Some(mut search) = this.search.take() else {
                    return;
                };
                this.row_tags = Arc::new(tags);
                search.hits = hits;
                search.running = false;
                search.coverage = coverage;
                this.search = Some(search);
                let ids: Vec<i64> = this
                    .search
                    .as_ref()
                    .map(|search| search.hits.iter().map(|hit| hit.id).collect())
                    .unwrap_or_default();
                this.selection.reconcile(&ids);
                if this.selection.cursor().is_none() && !ids.is_empty() {
                    this.selection.select(ids[0]);
                }
                // Render reloads the reading for whatever the cursor now is.
                this.reading_id = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open the move picker over the mailboxes other than the one being read (E8.4).
    fn open_move_picker(&mut self, copy: bool, cx: &mut Context<Self>) {
        let open = self.mailboxes.get(self.selected_mailbox);
        let current = open.map(|mailbox| mailbox.id);
        let here = open.map(|mailbox| mailbox.account_id);
        // This account's folders first, by name alone; the others say whose they are.
        let mut choices: Vec<_> = self.mailboxes.iter().collect();
        choices.sort_by_key(|mailbox| Some(mailbox.account_id) != here);
        let mut mailboxes: Vec<(i64, String)> = choices
            .into_iter()
            .filter(|mailbox| {
                Some(mailbox.id) != current && !matches!(mailbox.kind.as_str(), "tag" | "drafts")
            })
            .map(|mailbox| {
                let name = if mailbox.kind == "label" {
                    mailbox.name.clone()
                } else {
                    words::mailbox(&snail_services::mailboxes::display_imap_name(&mailbox.name))
                };
                match self.mailbox_accounts.get(&mailbox.account_id) {
                    Some(account) if Some(mailbox.account_id) != here => {
                        (mailbox.id, format!("{name} · {account}"))
                    }
                    _ => (mailbox.id, name),
                }
            })
            .collect();
        if !self.mail.has_local_mail() {
            mailboxes.push((SAVED_MAIL, tr("Saved · On this computer").into()));
        }
        self.move_picker = Some(MovePicker {
            mailboxes,
            selected: 0,
            copy,
        });
        cx.notify();
    }

    fn move_picker_step(&mut self, delta: isize) {
        if let Some(picker) = self.move_picker.as_mut() {
            let count = picker.mailboxes.len() as isize;
            if count > 0 {
                picker.selected = (picker.selected as isize + delta).rem_euclid(count) as usize;
            }
        }
    }

    /// Move the whole selection to the chosen mailbox, with one undo (E8.4/E8.7).
    fn commit_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.move_picker.take() else {
            return;
        };
        let Some((target, _)) = picker.mailboxes.get(picker.selected) else {
            return;
        };
        let Some(origin) = self.selection.cursor() else {
            return;
        };
        let _ = window;
        self.file_mail(origin, *target, picker.copy, cx);
    }

    /// Highlight a clicked picker row and commit it (E8.4).
    fn select_move_target(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = self.move_picker.as_mut() {
            if let Some(index) = picker
                .mailboxes
                .iter()
                .position(|(mailbox, _)| *mailbox == id)
            {
                picker.selected = index;
            }
        }
        self.commit_move(window, cx);
    }

    fn undo_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bar) = self.undo.take() else {
            return;
        };
        let mail = self.mail.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { mail.undo_ops(&bar.ops) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.mail_action_notice(
                        tr!("Couldn’t undo that change: {error}", error = error),
                        cx,
                    );
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
        let _ = window;
        cx.notify();
    }

    fn compose_reply(
        &mut self,
        all: bool,
        mouse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.selection.cursor() else {
            return;
        };
        let Some(parsed) = self.mail.parsed(id) else {
            return;
        };
        let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
        let selected = if mouse && selected.is_empty() {
            &self.reading_selection
        } else {
            &selected
        };
        let draft = self
            .mail
            .reply_draft(self.mail.account_of(id), &parsed, all, Some(selected));
        crate::compose::open(self.mail.clone(), draft, cx);
    }

    fn compose_forward(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selection.cursor() else {
            return;
        };
        let Some(parsed) = self.mail.parsed(id) else {
            return;
        };
        let mut draft = snail_core::compose::forward(&parsed);
        draft.from_addr = self
            .mail
            .from_for_message(self.mail.account_of(id), &parsed);
        crate::compose::open(self.mail.clone(), draft, cx);
    }

    /// The conversation strip above an open message when its thread has siblings (E8.2): the
    /// thread subject, its mailbox, the participant list and the count, then the *other* messages
    /// collapsed to name, snippet and date. The open message stays expanded below; a collapsed row
    /// opens that message in place. Roles come from `snail-ui::text`, so no size or hex is here.
    fn thread_strip(
        &self,
        palette: &snail_ui::theme::Theme,
        thread: &[MessageRow],
        mailbox: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cursor = self.selection.cursor();
        let mut seen = std::collections::HashSet::new();
        let mut participants: Vec<String> = Vec::new();
        for message in thread {
            let name = message
                .from_name
                .clone()
                .or_else(|| message.from_addr.clone())
                .unwrap_or_default();
            if !name.is_empty() && seen.insert(name.clone()) {
                participants.push(name);
            }
        }
        let subject = thread
            .iter()
            .rev()
            .find_map(|message| message.subject.clone())
            .unwrap_or_else(|| tr("(no subject)").into());

        let mut strip = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_6()
            .py_4()
            .bg(style::color(palette.colors.sunken))
            .border_b_1()
            .border_color(style::color(palette.colors.border_hairline))
            .child(style::text(subject, TextRole::ThreadSubject, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .when_some(mailbox, |this, mailbox| {
                        this.child(
                            div()
                                .px_2()
                                .py(px(1.0))
                                .rounded(px(palette.radii.chip))
                                .bg(style::color(palette.colors.accent_tint_deep))
                                .child(style::text(mailbox, TextRole::MailboxPill, cx)),
                        )
                    })
                    .child(style::text(
                        trn!(thread.len(), "{count} message", "{count} messages"),
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .child(style::text(
                        participants.join(", "),
                        TextRole::ReadingMeta,
                        cx,
                    )),
            );

        for message in thread {
            if Some(message.id) == cursor {
                continue;
            }
            let id = message.id;
            let sender = snail_ui::preview::single_line(
                message
                    .from_name
                    .as_deref()
                    .or(message.from_addr.as_deref())
                    .unwrap_or(tr("(unknown)")),
            );
            let snippet =
                snail_ui::preview::single_line(message.preview.as_deref().unwrap_or_default());
            let avatar_identity = message.from_addr.as_deref().unwrap_or(&sender).to_string();
            strip = strip.child(
                div()
                    .id(("conversation-message", id as u64))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded(px(palette.radii.button))
                    .hover(|this| this.bg(style::color(palette.colors.card)))
                    .on_press(cx.listener(move |this, _event, window, cx| {
                        this.select_message(id, window, cx);
                    }))
                    .child(avatar(&avatar_identity, &sender, 28.0, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(style::text(sender, TextRole::CollapsedSender, cx))
                            .child(style::text(snippet, TextRole::CollapsedSnippet, cx)),
                    )
                    .child(style::text(
                        short_date(message.date),
                        TextRole::CollapsedDate,
                        cx,
                    )),
            );
        }
        strip.into_any_element()
    }

    fn rsvp_from_mail(&mut self, status: &'static str, cx: &mut Context<Self>) {
        let Some(invite) = self
            .reading
            .as_ref()
            .and_then(|reading| reading.invite.clone())
        else {
            return;
        };
        let model = self.calendar_model.clone();
        let mail = self.mail.clone();
        let subject = invite
            .summary
            .clone()
            .unwrap_or_else(|| tr("Calendar invitation").into());
        let task = cx.background_executor().spawn_guarded(async move {
            let delivery = model.rsvp_invite(&invite, status, chrono::Utc::now().timestamp())?;
            if let RsvpDelivery::Imip {
                recipient,
                calendar_reply,
            } = delivery
            {
                let from = mail
                    .first_account_address()
                    .ok_or_else(|| anyhow::anyhow!("no sending account for RSVP"))?;
                let answer = match status {
                    "accepted" => "Accepted",
                    "tentative" => "Tentatively accepted",
                    "declined" => "Declined",
                    _ => "Responded",
                };
                let draft = snail_core::compose::Draft {
                    from_addr: Some(from),
                    to: vec![snail_core::mime::Recipient {
                        name: None,
                        address: recipient,
                    }],
                    subject: format!("Re: {subject}"),
                    body_text: format!("{answer}: {subject}"),
                    attachments: vec![snail_core::compose::Attachment {
                        filename: "invite.ics".into(),
                        content_type: "text/calendar; method=REPLY; charset=utf-8".into(),
                        bytes: calendar_reply.into_bytes(),
                    }],
                    ..Default::default()
                };
                let raw = snail_core::compose::build_raw(&draft)?;
                mail.enqueue_send(&raw)
                    .ok_or_else(|| anyhow::anyhow!("could not queue iMIP response"))?;
            }
            anyhow::Ok(())
        });
        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                this.update(cx, |this, cx| {
                    this.sync.update(cx, |hub, cx| hub.sync_now(cx));
                })
                .ok();
            }
            Err(error) => log::warn!("could not respond to calendar invitation: {error:#}"),
        })
        .detach();
    }

    fn attachment_chip(
        &self,
        palette: &snail_ui::theme::Theme,
        index: usize,
        attachment: &snail_core::mime::Attachment,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filename = attachment_name(index, attachment);
        let open_name = filename.clone();
        let preview = Self::preview_kind(attachment);
        let drag = everyday::AttachmentDrag {
            raw: self.reading.as_ref().map(|reading| reading.raw.clone()),
            index,
            name: filename.clone(),
        };
        let save_name = filename.clone();
        let kind = attachment
            .content_type
            .as_deref()
            .and_then(|value| value.split('/').next())
            .unwrap_or("file");
        let attachment_icon = match kind {
            "image" => Icon::Image,
            "audio" => Icon::Audio,
            "video" => Icon::Video,
            "application"
                if attachment.content_type.as_deref().is_some_and(|mime| {
                    mime.contains("zip")
                        || mime.contains("tar")
                        || mime.contains("gzip")
                        || mime.contains("compressed")
                }) =>
            {
                Icon::Package
            }
            _ => Icon::Document,
        };
        div()
            .id(("attachment", index))
            .min_w(px(180.0))
            .max_w(px(300.0))
            .px(px(13.0))
            .py(px(9.0))
            .flex()
            .items_center()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .bg(style::color(palette.colors.card))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .on_press(cx.listener(move |this, _, _window, cx| match preview {
                Some(kind) => this.toggle_preview(index, kind, open_name.clone(), cx),
                None => this.open_attachment(index, open_name.clone(), cx),
            }))
            .on_drag(drag, |item, _, _, cx| {
                cx.new(|_| everyday::DragLabel(item.name.clone()))
            })
            .external_drag_payload(|item: &everyday::AttachmentDrag, _, cx| item.file(cx))
            .child(icon(attachment_icon).text_color(style::color(palette.colors.accent)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(filename),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(style::color(palette.colors.muted))
                            .child(spoken(format!(
                                "{} · {}",
                                kind,
                                human_bytes(attachment.size)
                            ))),
                    ),
            )
            .child(
                div()
                    .id(("save-attachment", index))
                    .named("Save attachment")
                    .p_1()
                    .rounded(px(palette.radii.button))
                    .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
                    .on_press(cx.listener(move |this, _, _window, cx| {
                        cx.stop_propagation();
                        this.save_attachment(index, save_name.clone(), cx);
                    }))
                    .child(icon(Icon::Download).text_color(style::color(palette.colors.secondary))),
            )
            .into_any_element()
    }

    fn reading_pane(&self, palette: &snail_ui::theme::Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(reading) = &self.reading else {
            return Self::empty_state(palette, cx, EmptyState::EmptyMailbox);
        };
        let is_html = matches!(
            &reading.body,
            BodyKind::Html {
                linked_plain: false,
                ..
            }
        );
        let privacy_document = match &reading.body {
            BodyKind::Html { document, .. }
                if document.blocked_trackers > 0 || document.removed_link_parameters > 0 =>
            {
                Some(document)
            }
            _ => None,
        };
        let unloaded_remote = matches!(
            &reading.body,
            BodyKind::Html { document, images, .. }
                if document.remote_resources.iter().any(|resource| !images.contains(&resource.token))
        );
        let sender_allowed = reading
            .sender_addr
            .as_deref()
            .is_some_and(|sender| settings::always_load_images_from(sender, cx));
        let has_blocked_remote = unloaded_remote
            && !self.remote_enabled
            && !sender_allowed
            && self.forced_message != self.selection.cursor();
        let quotes_collapsed = match &reading.body {
            BodyKind::Plain {
                quoted, expanded, ..
            } => quoted.is_some() && !expanded,
            BodyKind::Html {
                quotes_collapsed,
                has_quotes,
                ..
            } => *has_quotes && *quotes_collapsed,
        };
        let preference_label = match settings::body_preference(cx) {
            snail_core::mime::BodyPreference::Html => "Prefer plain text",
            snail_core::mime::BodyPreference::Plain => "Prefer HTML",
        };
        let crypto_label = match &reading.crypto {
            VerificationState::NotSigned => None,
            VerificationState::Valid { signer, .. } => {
                Some(tr!("✓ Verified · {signer}", signer = signer))
            }
            VerificationState::Unverified { detail } => {
                Some(tr!("? Unverified · {detail}", detail = detail))
            }
            VerificationState::Failed { detail } => {
                Some(tr!("! Signature failed · {detail}", detail = detail))
            }
            VerificationState::PolicyRejected { reason, .. } => Some(tr!(
                "! Signature rejected · {reason}",
                reason = format_args!("{:?}", reason)
            )),
            VerificationState::Encrypted { detail, .. } => Some(format!("🔒 {detail}")),
            VerificationState::DecryptionFailed { detail } => Some(format!("! {detail}")),
        };
        let crypto_retry = matches!(
            &reading.crypto,
            VerificationState::Encrypted {
                decrypted: false,
                ..
            } | VerificationState::DecryptionFailed { .. }
        );
        let action = |label: &str| {
            div()
                .id(SharedString::from(label.to_string()))
                .px_2()
                .py_1()
                .rounded(px(palette.radii.button))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .text_size(px(11.0))
                .text_color(style::color(palette.colors.secondary))
                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                .child(spoken(words::tr_known(label).into_owned()))
        };
        // The conversation, if this message has siblings (E8.2). Computed before the body so the
        // strip is the first child and the open message is the expanded one below it.
        let thread = &reading.thread;
        let strip = (thread.len() > 1)
            .then(|| self.thread_strip(palette, thread, reading.mailbox.clone(), cx));
        let reading_focus = self.reading_focus.clone();
        let avatar_identity = reading.sender_addr.as_deref().unwrap_or(&reading.from);
        let remote_status = self.remote_status(palette);
        div()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.reading_selection =
                        gpui_kit::base::TextSelection::selected_text(window, cx);
                }),
            )
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.canvas))
            .id("reading-pane")
            .role(Role::Document)
            .aria_label(tr("Message"))
            .key_context("Reading")
            .track_focus(&self.reading_focus)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&reading_focus, cx);
            })
            .when_some(strip, |this, strip| this.child(strip))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px_6()
                    .py_5()
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_hairline))
                    .child(style::text(
                        reading.subject.clone(),
                        TextRole::ReadingSubject,
                        cx,
                    ))
                    .child(self.sender_header(reading, avatar_identity, cx))
                    .children(self.reading_tags(cx))
                    .when(self.sender_card_open, |this| {
                        this.child(self.sender_contact_card(reading, cx))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .when_some(crypto_label, |this, label| this.child(action(&label)))
                            .when(crypto_retry, |this| {
                                this.child(action("Retry PGP").on_press(cx.listener(
                                    |this, _, _window, cx| {
                                        this.schedule_pgp_analysis(cx);
                                    },
                                )))
                            })
                            .child(action(preference_label).on_press(cx.listener(
                                |this, _, window, cx| {
                                    settings::toggle_body_preference(cx);
                                    let _ = window;
                                    this.load_reading(cx);
                                    cx.notify();
                                },
                            )))
                            .child(action("Reply").on_press(cx.listener(|this, _, window, cx| {
                                this.compose_reply(false, true, window, cx);
                            })))
                            .child(action("Forward").on_press(cx.listener(
                                |this, _, _window, cx| {
                                    this.compose_forward(cx);
                                },
                            )))
                            .child(
                                crate::message_actions::button("message-actions-more", "More", cx)
                                    .on_press(cx.listener(|this, _, _, cx| {
                                        this.action_menu = !this.action_menu;
                                        cx.notify();
                                    })),
                            )
                            .when(is_html, |this| {
                                this.child(action("Open in browser").on_press(cx.listener(
                                    |this, _, _window, cx| {
                                        this.open_current_in_browser(cx);
                                    },
                                )))
                            })
                            .when(has_blocked_remote, |this| {
                                this.child(action("Load images").on_press(cx.listener(
                                    |this, _, window, cx| {
                                        this.forced_message = this.selection.cursor();
                                        let _ = window;
                                        this.load_reading(cx);
                                        cx.notify();
                                    },
                                )))
                                .child(
                                    action("Always load images from this sender").on_press(
                                        cx.listener(|this, _, window, cx| {
                                            this.allow_sender_images(window, cx);
                                        }),
                                    ),
                                )
                            }),
                    ),
            )
            .when(self.action_menu, |this| {
                this.child(self.reader_actions(palette, cx))
            })
            .child(self.hygiene_strip(cx))
            .when_some(reading.smime.label(), |this, label| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .px_6()
                        .py_2()
                        .child(style::text(label, TextRole::ReadingMeta, cx))
                        .when(
                            reading.smime == snail_services::smime::Status::Encrypted,
                            |this| {
                                this.child(
                                    crate::message_actions::button(
                                        "smime-open-certificates",
                                        "S/MIME certificates",
                                        cx,
                                    )
                                    .on_press(cx.listener(
                                        |this, _, _, cx| {
                                            crate::smime_keys::open(this.mail.clone(), cx)
                                        },
                                    )),
                                )
                                .child(
                                    crate::message_actions::button(
                                        "smime-try-again",
                                        "Retry decryption",
                                        cx,
                                    )
                                    .on_press(cx.listener(|this, _, _, cx| this.load_reading(cx))),
                                )
                            },
                        ),
                )
            })
            .when(
                privacy_document.is_some() || reading.sender_warning.is_some(),
                |this| {
                    this.child(div().px_6().py_2().child(crate::html_view::privacy_notes(
                        privacy_document,
                        reading.sender_warning.as_ref(),
                        cx,
                    )))
                },
            )
            .when_some(self.newsletter_banner(palette, cx), |this, banner| {
                this.child(banner)
            })
            .children(self.receipt_banner(palette, cx))
            .when_some(reading.invite.clone(), |this, invite| {
                let starts = invite
                    .start_utc
                    .and_then(|value| chrono::DateTime::from_timestamp(value, 0))
                    .map(|value| words::date(&value, "%a, %b %-d · %H:%M UTC"))
                    .unwrap_or_else(|| tr("Time not supplied").into());
                this.child(
                    div()
                        .mx_6()
                        .mt_4()
                        .p_4()
                        .flex()
                        .items_center()
                        .gap_3()
                        .rounded(px(palette.radii.card))
                        .border_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .bg(style::color(palette.colors.accent_tint))
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(style::text(
                                    invite
                                        .summary
                                        .unwrap_or_else(|| tr("Calendar invitation").into()),
                                    TextRole::EventTitle,
                                    cx,
                                ))
                                .child(style::text(starts, TextRole::EventTime, cx)),
                        )
                        .children(
                            [
                                ("accepted", "Accept"),
                                ("tentative", "Maybe"),
                                ("declined", "Decline"),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(index, (status, label))| {
                                div()
                                    .id(("mail-rsvp", index))
                                    .h(px(30.0))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded(px(palette.radii.button))
                                    .border_1()
                                    .border_color(style::color(palette.colors.border_soft))
                                    .bg(style::color(palette.colors.card))
                                    .cursor_pointer()
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.rsvp_from_mail(status, cx)
                                    }))
                                    .child(style::text(label, TextRole::ButtonLabel, cx))
                            }),
                        ),
                )
            })
            .child(
                div()
                    .id("reading-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.reading_scroll)
                    .px_6()
                    .py_5()
                    // Measures the content box — the width inside the padding — as it is laid
                    // out this frame, so HTML uses the pane's real width. Zero height, so it takes
                    // no space; full width in this block container, so it spans exactly that box.
                    .child({
                        let shell = cx.entity().downgrade();
                        canvas(
                            move |bounds, _window, cx| {
                                shell
                                    .update(cx, |this, cx| {
                                        this.note_html_pane_width(
                                            style::message_units(bounds.size.width),
                                            cx,
                                        )
                                    })
                                    .ok();
                            },
                            |_, _, _, _| {},
                        )
                        .w_full()
                        .h(px(0.0))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(match &reading.body {
                                BodyKind::Html {
                                    view,
                                    images,
                                    linked_plain,
                                    ..
                                } => {
                                    let visible_top =
                                        style::message_units(-self.reading_scroll.offset().y);
                                    let visible_height = style::message_units(
                                        self.reading_scroll.bounds().size.height,
                                    );
                                    crate::html_view::paint_mail(
                                        view,
                                        images,
                                        visible_top,
                                        visible_height,
                                        &self.link_status,
                                        linked_plain.then_some(palette),
                                    )
                                    .into_any_element()
                                }
                                BodyKind::Plain {
                                    visible,
                                    quoted,
                                    expanded,
                                } => {
                                    let text = if *expanded {
                                        quoted
                                            .as_ref()
                                            .map(|quoted| format!("{visible}\n{quoted}"))
                                            .unwrap_or_else(|| visible.clone())
                                    } else {
                                        visible.clone()
                                    };
                                    crate::reach::article(crate::reach::paragraphs(&text))
                                        .child(
                                            gpui_kit::component::text::TextView::html(
                                                "plain-message-body",
                                                snail_core::html::literal_plain_html(&text),
                                            )
                                            .selectable(true)
                                            .scrollable(false)
                                            .font_family(style::family_name(Family::Serif, cx))
                                            .text_size(style::message_px(15.0))
                                            .line_height(style::message_px(25.5)),
                                        )
                                        .into_any_element()
                                }
                            })
                            .when(quotes_collapsed, |this| {
                                this.child(action("•••  Show quoted text").on_press(cx.listener(
                                    |this, _, window, cx| {
                                        this.expand_quotes(window, cx);
                                    },
                                )))
                            })
                            .when(!reading.attachments.is_empty(), |this| {
                                this.child(
                                    div()
                                        .mt_3()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_3()
                                                .child(style::text(
                                                    trn!(
                                                        reading.attachments.len(),
                                                        "{count} attachment",
                                                        "{count} attachments"
                                                    ),
                                                    TextRole::ReadingMeta,
                                                    cx,
                                                ))
                                                .when(reading.attachments.len() > 1, |this| {
                                                    this.child(
                                                        crate::message_actions::button(
                                                            "save-all-attachments",
                                                            "Save all…",
                                                            cx,
                                                        )
                                                        .on_press(cx.listener(|this, _, _, cx| {
                                                            this.save_all_attachments(cx)
                                                        })),
                                                    )
                                                })
                                                .when_some(
                                                    self.attachments_status.clone(),
                                                    |this, status| {
                                                        this.child(style::text(
                                                            status,
                                                            TextRole::ReadingMeta,
                                                            cx,
                                                        ))
                                                    },
                                                ),
                                        )
                                        .child(div().flex().flex_wrap().gap_2().children(
                                            reading.attachments.iter().enumerate().map(
                                                |(index, attachment)| {
                                                    self.attachment_chip(
                                                        palette, index, attachment, cx,
                                                    )
                                                },
                                            ),
                                        ))
                                        .children(self.attachment_preview(cx)),
                                )
                            }),
                    ),
            )
            .child({
                // Inline reply (E7.5): collapsed placeholder, expands in place, promotable.
                let base = div()
                    .flex_none()
                    .px_6()
                    .py_3()
                    .border_t_1()
                    .border_color(style::color(palette.colors.border_hairline));
                if self.inline_open {
                    base.child(
                        div()
                            .rounded(px(palette.radii.card))
                            .border_1()
                            .border_color(style::color(palette.colors.border))
                            .bg(style::color(palette.colors.card))
                            .p_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        reach::text_area(&self.inline_reply)
                                            .with(|input| input.h(px(110.0))),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .justify_end()
                                            .gap_2()
                                            .child(action("Pop out").on_press(cx.listener(
                                                |this, _, window, cx| {
                                                    this.inline_pop_out(window, cx)
                                                },
                                            )))
                                            .child(action("Send").on_press(cx.listener(
                                                |this, _, window, cx| this.inline_send(window, cx),
                                            ))),
                                    ),
                            ),
                    )
                    .into_any_element()
                } else {
                    base.child(
                        div()
                            .id("inline-reply-open")
                            .rounded(px(palette.radii.card))
                            .border_1()
                            .border_color(style::color(palette.colors.border))
                            .bg(style::color(palette.colors.card))
                            .px_3()
                            .py_2()
                            .text_size(px(13.0))
                            .text_color(style::color(palette.colors.faint))
                            .on_press(cx.listener(|this, _, window, cx| {
                                this.inline_open = true;
                                let state = this.inline_reply.clone();
                                state.update(cx, |state, cx| state.focus(window, cx));
                                cx.notify();
                            }))
                            .child(spoken("Write a reply…")),
                    )
                    .into_any_element()
                }
            })
            .when_some(remote_status, |this, status| this.child(status))
            .child(self.link_status.clone())
            .into_any_element()
    }

    /// A small pill at the bottom of the reading pane while the open message's images download,
    /// and briefly afterwards if some of them could not be loaded.
    fn remote_status(&self, palette: &snail_ui::theme::Theme) -> Option<AnyElement> {
        const BAR_WIDTH: f32 = 140.0;
        let progress = self
            .remote_progress
            .as_ref()
            .filter(|progress| progress.generation == self.generation && progress.total > 0)?;
        let label = if progress.finished {
            trn!(
                progress.total,
                "{failed} of {count} image couldn’t be loaded",
                "{failed} of {count} images couldn’t be loaded",
                failed = progress.failed
            )
        } else {
            tr!(
                "Loading images · {done} of {total}",
                done = progress.done,
                total = progress.total
            )
        };
        let fraction = progress.done as f32 / progress.total as f32;
        // Clear of the undo toast, which sits centred at the bottom of the window.
        let bottom = if self.undo.is_some() { 60.0 } else { 16.0 };
        Some(
            div()
                .id("remote-status")
                .absolute()
                .left(px(16.0))
                .bottom(px(bottom))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .px_3()
                .py(px(7.0))
                .rounded(px(palette.radii.card))
                .bg(style::color(palette.colors.ink))
                .text_color(style::color(palette.colors.canvas))
                .text_size(px(11.0))
                .opacity(0.92)
                .child(spoken(label))
                .when(!progress.finished, |this| {
                    this.child(
                        div()
                            .w(px(BAR_WIDTH))
                            .h(px(2.0))
                            .rounded(px(1.0))
                            .bg(style::color(palette.colors.secondary))
                            .child(
                                div()
                                    .h_full()
                                    .w(px(BAR_WIDTH * fraction))
                                    .rounded(px(1.0))
                                    .bg(style::color(palette.colors.accent)),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    fn inline_reply_draft(&self, cx: &App) -> Option<snail_core::compose::Draft> {
        let id = self.selection.cursor()?;
        let parsed = self.mail.parsed(id)?;
        let mut draft = self.mail.reply_draft(
            self.mail.account_of(id),
            &parsed,
            false,
            Some(&self.reading_selection),
        );
        self.mail.complete_sender(&mut draft);
        let self_addr = draft.from_addr.clone();
        if let Some(signature) = self
            .mail
            .signature_for(self_addr.as_deref())
            .or_else(|| crate::settings::signature_for(self_addr.as_deref(), cx))
        {
            draft.body_text = snail_core::compose::with_signature(&draft.body_text, &signature);
        }
        let typed = self.inline_reply.read(cx).value().to_string();
        draft.body_text = format!("{typed}{}", draft.body_text);
        Some(draft)
    }

    /// Promote the inline reply to the full compose window without losing the text (E7.5).
    fn inline_pop_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.inline_reply_draft(cx) else {
            return;
        };
        self.inline_open = false;
        let state = self.inline_reply.clone();
        state.update(cx, |state, cx| state.set_value("", window, cx));
        crate::compose::open(self.mail.clone(), draft, cx);
        cx.notify();
    }

    fn inline_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.inline_reply_draft(cx) {
            if snail_core::compose::mentions_attachment(&draft.body_text) {
                self.inline_pop_out(window, cx);
                return;
            }
            if let Ok(raw) = snail_core::compose::build_raw(&draft) {
                if self
                    .mail
                    .enqueue_send_as(&raw, draft.from_addr.as_deref())
                    .is_some()
                {
                    self.sync.update(cx, |hub, cx| hub.sync_now(cx));
                }
            }
        }
        self.inline_open = false;
        let state = self.inline_reply.clone();
        state.update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    fn empty_state(palette: &snail_ui::theme::Theme, cx: &App, state: EmptyState) -> AnyElement {
        let copy = snail_ui::empty::copy(state);
        let glyph = match copy.icon {
            snail_ui::empty::IconHint::Envelope => Icon::Envelope,
            snail_ui::empty::IconHint::Search => Icon::Search,
            snail_ui::empty::IconHint::CloudOff => Icon::Overflow,
            snail_ui::empty::IconHint::Alert => Icon::Bell,
            snail_ui::empty::IconHint::Calendar => Icon::Calendar,
            snail_ui::empty::IconHint::Shield => Icon::Shield,
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                icon(glyph)
                    .w(px(28.0))
                    .h(px(28.0))
                    .text_color(style::color(palette.colors.faint)),
            )
            .child(style::text(copy.title, TextRole::ListHeaderTitle, cx))
            .child(style::text(copy.body, TextRole::ReadingMeta, cx))
            .into_any_element()
    }
}

fn plain_body(text: String) -> BodyKind {
    let folded = snail_core::mime::fold_plain_quotes(&text);
    BodyKind::Plain {
        visible: folded.visible,
        quoted: folded.quoted,
        expanded: false,
    }
}

fn linked_plain_body(text: String, width: f32, window: &Window, cx: &mut App) -> BodyKind {
    let folded = snail_core::mime::fold_plain_quotes(&text);
    if let Some(document) =
        snail_core::html::linked_plain_document(&folded.visible, folded.quoted.as_deref())
    {
        let images = crate::html_view::Images::default();
        let has_quotes = folded.quoted.is_some();
        if let Ok(view) = crate::html_view::layout_document(
            &document,
            width,
            window,
            &images,
            None,
            !has_quotes,
            cx,
        ) {
            return BodyKind::Html {
                document,
                view,
                images,
                quotes_collapsed: has_quotes,
                has_quotes,
                linked_plain: true,
            };
        }
    }
    BodyKind::Plain {
        visible: folded.visible,
        quoted: folded.quoted,
        expanded: false,
    }
}

fn current_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

fn relative_sync_time(timestamp: i64) -> String {
    let elapsed = current_epoch().saturating_sub(timestamp);
    if elapsed < 60 {
        tr("just now").into()
    } else if elapsed < 3_600 {
        tr!("{count} min ago", count = elapsed / 60)
    } else if elapsed < 86_400 {
        tr!("{count} hr ago", count = elapsed / 3_600)
    } else {
        trn!(elapsed / 86_400, "{count} day ago", "{count} days ago")
    }
}

fn sync_status_label(status: &SyncStatus) -> &'static str {
    match status {
        SyncStatus::Starting => "waiting",
        SyncStatus::Syncing { .. } => "syncing",
        SyncStatus::UpToDate { .. } => "up to date",
        SyncStatus::Offline(_) => "offline",
        SyncStatus::Retrying(_) => "retrying",
        SyncStatus::Attention(_) => "needs attention",
        SyncStatus::NeedsSignIn { .. } => "sign in required",
        SyncStatus::NoClient => "setup required",
    }
}

fn sync_dot_color(status: &SyncStatus) -> Hsla {
    match status {
        SyncStatus::UpToDate { .. } => rgb(0x0f766e).into(),
        SyncStatus::Syncing { .. } | SyncStatus::Retrying(_) => rgb(0xa16207).into(),
        SyncStatus::Offline(_) | SyncStatus::Starting => rgb(0x8a837b).into(),
        SyncStatus::Attention(_) | SyncStatus::NeedsSignIn { .. } | SyncStatus::NoClient => {
            rgb(0xc2410c).into()
        }
    }
}

fn short_date(epoch: Option<i64>) -> String {
    let Some(epoch) = epoch else {
        return String::new();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let delta = now - epoch;
    if delta < 60 {
        tr("now").into()
    } else if delta < 3600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3600)
    } else if delta < 7 * 86_400 {
        format!("{}d", delta / 86_400)
    } else {
        format!("{}w", delta / (7 * 86_400))
    }
}

/// The list row's timestamp in the local zone: the time today, "Yesterday", then the date.
fn row_timestamp(epoch: i64) -> String {
    use chrono::{Local, Offset, TimeZone};
    let offset = |at: i64| {
        Local
            .timestamp_opt(at, 0)
            .single()
            .map(|local| local.offset().fix().local_minus_utc())
            .unwrap_or(0)
    };
    let now = current_epoch();
    snail_ui::dates::row_timestamp(epoch, offset(epoch), now, offset(now))
}

fn reading_timestamp(epoch: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|value| words::date(&value, "%a, %b %-d · %-I:%M %p"))
        .unwrap_or_else(|| tr("unknown date").into())
}

fn human_bytes(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= MIB {
        tr!("{number} MB", number = words::decimal(bytes / MIB, 1))
    } else if bytes >= KIB {
        tr!("{number} KB", number = words::decimal(bytes / KIB, 0))
    } else {
        format!("{} B", bytes as usize)
    }
}

fn attachment_name(index: usize, attachment: &snail_core::mime::Attachment) -> String {
    attachment
        .filename
        .clone()
        .unwrap_or_else(|| format!("attachment-{}", index + 1))
}

pub(crate) fn safe_attachment_name(name: &str) -> String {
    let basename = std::path::Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment");
    let safe: String = basename
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\' | ':') {
                '_'
            } else {
                character
            }
        })
        .collect();
    if safe.trim().is_empty() {
        tr("attachment").into()
    } else {
        safe
    }
}

fn avatar(identity: &str, name: &str, size: f32, cx: &App) -> AnyElement {
    let colors = snail_ui::avatar::palette(identity);
    div()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .bg(rgb(colors.background))
        .text_color(rgb(colors.foreground))
        .flex()
        .items_center()
        .justify_center()
        .child(style::text(initials(name), TextRole::MailboxPill, cx))
        .into_any_element()
}

fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let draw_started = Instant::now();
        // Turn background reading data into GPUI elements, apply remote images, then re-lay out.
        self.apply_pending_reading(window, cx);
        self.apply_pending_images(window, cx);
        self.apply_pending_relayout(window, cx);
        // A background search can move the cursor without a key or mouse handler; make the reading
        // follow it (E9.3).
        if self.selection.cursor().is_some() && self.reading_id != self.selection.cursor() {
            self.load_reading(cx);
        }
        // The undo bar auto-expires (E8.5): keep ticking while it is up, then clear it.
        if let Some(bar) = &self.undo {
            if bar.at.elapsed() >= Duration::from_secs(6) {
                self.undo = None;
            } else {
                cx.on_next_frame(window, |this, _window, cx| {
                    if this
                        .undo
                        .as_ref()
                        .is_some_and(|bar| bar.at.elapsed() >= Duration::from_secs(6))
                    {
                        this.undo = None;
                    }
                    cx.notify();
                });
            }
        }
        let palette = style::palette(cx);
        let compact_mail = content_width(window) < COMPACT_BELOW || self.list_collapsed;
        self.tick_mail_scroll_benchmark();

        // No account yet, or a reconnect in progress: the connect flow replaces the mailbox.
        let onboarding =
            if self.workspace == WorkspaceMode::Mail && self.sync.read(cx).needs_onboarding() {
                if self.onboarding.is_none() {
                    let hub = self.sync.clone();
                    let onboarding = cx.new(|cx| Onboarding::new(hub, window, cx));
                    // C1.2: no account at all; Calendar works on this computer.
                    self._onboarding_sub = Some(cx.subscribe(
                        &onboarding,
                        |this, _onboarding, _: &UseWithoutAccount, cx| {
                            this.use_without_account(cx);
                        },
                    ));
                    self.onboarding = Some(onboarding);
                }
                self.onboarding.clone()
            } else {
                self.onboarding = None;
                self._onboarding_sub = None;
                None
            };
        let onboarding_open = onboarding.is_some();

        let overlay = if self.overlay.visible {
            self.overlay.tick();
            cx.on_next_frame(window, |this, _window, cx| {
                this.overlay.tick();
                cx.notify();
            });
            let mut lines = self.overlay.lines(&crate::startup::summary());
            if self.mail_scroll_bench {
                lines.push(format!(
                    "E5.12  {} rows · 4000 px/s · draw p50 {:.2} ms{}",
                    self.rows.len(),
                    self.mail_draws.percentile_ms(50.0).unwrap_or(f64::NAN),
                    if self.mail_scroll_bench_reported {
                        " · complete"
                    } else {
                        ""
                    }
                ));
            }
            Some(
                div()
                    .absolute()
                    .top(px(8.0))
                    .right(px(8.0))
                    .p_2()
                    .rounded(px(6.0))
                    .bg(rgba(0x191919e6))
                    .text_color(rgb(0xededed))
                    .text_size(px(11.0))
                    .children(lines.into_iter().map(|line| div().child(line))),
            )
        } else {
            None
        };

        let undo = self
            .undo
            .as_ref()
            .filter(|bar| bar.at.elapsed() < Duration::from_secs(6))
            .map(|bar| (bar.label.clone(), !bar.ops.is_empty()));
        // The "move to mailbox" picker, floating above the undo bar (E8.4).
        let move_picker = self.move_picker.as_ref().map(|picker| {
            let mut card = div()
                .id("move-picker")
                .w(px(320.0))
                .max_h(px(380.0))
                .overflow_y_scroll()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border))
                .bg(style::color(palette.colors.card))
                .p_2()
                .flex()
                .flex_col()
                .gap_1();
            card = card.child(div().px_3().py_1().child(style::text(
                if picker.copy { "Copy to" } else { "Move to" },
                TextRole::SectionLabel,
                cx,
            )));
            for (index, (id, name)) in picker.mailboxes.iter().enumerate() {
                let id = *id;
                let name = name.clone();
                let highlighted = index == picker.selected;
                card = card.child(
                    div()
                        .id(("move-target", id as u64))
                        .px_3()
                        .py_2()
                        .rounded(px(palette.radii.button))
                        .when(highlighted, |this| {
                            this.bg(style::color(palette.colors.accent_tint))
                        })
                        .child(style::text(name, TextRole::SidebarItem, cx))
                        .on_press(cx.listener(move |this, _event, window, cx| {
                            this.select_move_target(id, window, cx);
                        })),
                );
            }
            div()
                .absolute()
                .bottom(px(56.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(card)
        });
        let tag_picker = self.tag_picker_overlay(cx);
        let command_palette = self.palette_overlay(cx);
        let fallback_menu = self.fallback_menu_overlay(cx);
        let month_picker = if self.workspace == WorkspaceMode::Mail {
            self.month_picker_overlay(compact_mail, cx)
        } else {
            None
        };
        let detached_reminder_undo = (self.workspace != WorkspaceMode::Calendar
            || self.quick_add.is_some())
        .then(|| self.calendar.read(cx).reminder_undo())
        .flatten()
        .map(|(_, label)| label);
        let root_context = match self.workspace {
            WorkspaceMode::Mail => "Global List Reading",
            WorkspaceMode::Calendar if self.calendar.read(cx).has_editor() => {
                "Global Calendar Editor"
            }
            WorkspaceMode::Calendar => "Global Calendar",
            WorkspaceMode::Feeds => "Global Feeds",
            WorkspaceMode::Settings => "Global",
        };
        let root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::ground(palette, palette.colors.canvas))
            .text_color(style::color(palette.colors.ink))
            .key_context(root_context)
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<everyday::MailDrag>, window, cx| {
                    if crate::drag_out::leaves(&event.event, window, cx) {
                        let row = event.drag(cx).row;
                        if let Some(files) = this.drag_message_file(row, cx) {
                            crate::drag_out::start(files, window, cx);
                        }
                    }
                },
            ))
            .on_drag_move(
                |event: &DragMoveEvent<everyday::AttachmentDrag>, window, cx| {
                    if crate::drag_out::leaves(&event.event, window, cx)
                        && let Some(files) = event.drag(cx).clone().file(cx)
                    {
                        crate::drag_out::start(files, window, cx);
                    }
                },
            )
            .id("shell")
            .role(Role::Group)
            .aria_label(tr("Snail"))
            .track_focus(&self.focus)
            // gpui-base deliberately propagates its own Escape action when the input has
            // nothing internal to dismiss. Bridge that third-party action back into Snail's
            // single generic command so palettes, searches and editors close while typing.
            .on_action(cx.listener(move |this, _: &InputEscape, window, cx| {
                if this.quick_add.is_some()
                    || this.app_menu_open
                    || this.palette_open
                    || this.move_picker.is_some()
                    || this.tag_picker.is_some()
                    || this.calendar.read(cx).has_editor()
                    || this.search.is_some()
                {
                    window.dispatch_action(Box::new(RunCommand(CommandId::Cancel)), cx);
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(move |this, action: &RunCommand, window, cx| {
                if onboarding_open
                    && !matches!(
                        action.0,
                        CommandId::OpenPalette
                            | CommandId::PalettePrevious
                            | CommandId::PaletteNext
                            | CommandId::PaletteConfirm
                            | CommandId::Cancel
                            | CommandId::CycleAppearance
                            | CommandId::TextLarger
                            | CommandId::TextSmaller
                            | CommandId::TextActualSize
                            | CommandId::ToggleDiagnostics
                            | CommandId::ShowCompressionActivity
                            | CommandId::ShowMail
                            | CommandId::ShowCalendar
                            | CommandId::ShowFeeds
                            | CommandId::ShowSettings
                            | CommandId::QuickAddReminder
                            | CommandId::GoToReminder
                            | CommandId::Quit
                    )
                {
                    return;
                }
                if this.execute_command(action.0, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(self.titlebar(palette, window, cx))
            .children(crate::notices::Notices::global(cx))
            .child(match self.workspace {
                WorkspaceMode::Calendar => {
                    div().flex().flex_1().min_h_0().child(self.calendar.clone())
                }
                WorkspaceMode::Feeds => div().flex().flex_1().min_h_0().child(self.feeds.clone()),
                WorkspaceMode::Settings => div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.settings_workspace.clone()),
                WorkspaceMode::Mail => match onboarding {
                    Some(onboarding) => div().flex().flex_1().min_h_0().child(onboarding),
                    None if compact_mail && self.reading.is_some() => {
                        div().flex().flex_1().min_h_0().child(
                            style::content_panel(palette)
                                .flex()
                                .child(self.reading_pane(palette, cx)),
                        )
                    }
                    None if compact_mail => div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .child(self.left_rail(palette, cx))
                        .child(
                            style::content_panel(palette)
                                .flex()
                                .child(self.list(palette, cx)),
                        ),
                    // Xcalibur sets the list and the message in one panel beside the rail.
                    None => div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .child(self.left_rail(palette, cx))
                        .child(
                            style::content_panel(palette)
                                .flex()
                                .child(self.list(palette, cx))
                                .child(self.reading_pane(palette, cx)),
                        ),
                },
            })
            .when_some(overlay, |this, overlay| this.child(overlay))
            .when_some(month_picker, |this, picker| this.child(picker))
            .when_some(fallback_menu, |this, menu| this.child(menu))
            .when_some(undo, |this, (label, has_ops)| {
                this.child(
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
                                .child(spoken(label))
                                .when(has_ops, |this| {
                                    this.child(
                                        div()
                                            .id("shell-undo")
                                            .text_color(style::color(palette.colors.accent))
                                            .on_press(cx.listener(|this, _, window, cx| {
                                                this.undo_last(window, cx)
                                            }))
                                            .child(spoken("Undo")),
                                    )
                                }),
                        ),
                )
            })
            .when_some(move_picker, |this, picker| this.child(picker))
            .children(tag_picker)
            .when_some(command_palette, |this, palette| this.child(palette))
            .when_some(
                self.compression.as_ref().map(|(panel, _)| panel.clone()),
                |this, panel| this.child(panel),
            )
            .when_some(
                self.quick_add.as_ref().map(|(panel, _)| panel.clone()),
                |this, panel| this.child(panel),
            )
            .when_some(detached_reminder_undo, |this, label| {
                this.child(
                    div()
                        .absolute()
                        .bottom(px(48.0))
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
                                .child(spoken(label))
                                .child(
                                    div()
                                        .id("linked-reminder-undo")
                                        .cursor_pointer()
                                        .text_color(style::color(palette.colors.accent))
                                        .on_press(cx.listener(|this, _, _, cx| {
                                            this.calendar.update(cx, |calendar, cx| {
                                                calendar.try_undo_reminder(cx)
                                            });
                                        }))
                                        .child(spoken("Undo")),
                                ),
                        ),
                )
            });
        self.mail_draws.push(draw_started.elapsed());
        root
    }
}

#[cfg(test)]
mod tests {
    use super::{human_bytes, safe_attachment_name};

    #[test]
    fn attachment_sizes_use_readable_binary_units() {
        assert_eq!(human_bytes(8), "8 B");
        assert_eq!(human_bytes(2 * 1024), "2 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024 / 2), "1.5 MB");
    }

    #[test]
    fn attachment_names_cannot_escape_the_destination() {
        assert_eq!(safe_attachment_name("../../report.pdf"), "report.pdf");
        assert_eq!(
            safe_attachment_name("invoice:final.pdf"),
            "invoice_final.pdf"
        );
        assert_eq!(safe_attachment_name(""), "attachment");
    }
}
