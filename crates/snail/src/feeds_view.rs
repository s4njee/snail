//! The Feeds workspace (backlog-rss M1): sources, article list and reader, in Mail's layout.
//!
//! Reads go through `FeedsModel` on the background executor and land here generation-guarded,
//! like the mail list. Nothing is fetched until the workspace is first opened (product decision
//! 6), so switching the experimental flag on contacts no site by itself.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::{Press as _, spoken};
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_ui::commands::CommandId;
use snail_ui::text::TextRole;

use crate::feeds_model::{
    Article, Candidate, DirectoryFeed, Enclosure, FeedFolderRow, FeedItemQuery, FeedItemRow,
    FeedMute, FeedRow, FeedScope, FeedSettings, FeedsModel, FullArticleState, MuteAction, Sources,
    now_epoch,
};
use crate::icons::{Icon, icon};
use crate::notify::NotificationBackend as _;
use crate::style;

/// Items loaded into one list. Older ones are a search away.
mod episodes;
use episodes::{Episodes, tip};

const LIST_LIMIT: u32 = 2_000;
/// Height of one article row: feed line, title, two lines of summary.
const ROW_HEIGHT: f32 = 96.0;
/// The refresh loop never sleeps longer than this, so a new feed's schedule is picked up.
const MAX_SLEEP: u64 = 15 * 60;
const MIN_SLEEP: u64 = 30;
/// Articles published longer ago than this aren't announced when they arrive (R7.1).
const NOTIFY_MAX_AGE_SECS: i64 = 2 * 24 * 60 * 60;
/// Thumbnails are decoded at this size (twice the drawn size, for HiDPI).
const THUMB_PX: u32 = 112;
/// A site icon beside a feed or an article.
const ICON_SIZE: f32 = 14.0;
/// Remote images fetched at once for an open article.
const IMAGE_WORKERS: usize = 4;

/// One item of the sources column. Numbers are indices into `Sources`.
enum SourceRow {
    /// Today, All Unread and Starred.
    Views,
    Folder(usize),
    Feed(usize),
    Label(&'static str),
    /// Empty space under the last feed, to drop one on.
    End,
}

/// About how tall a source is, for the scroll bar until each has been measured.
const SOURCE_ROW_HEIGHT: f32 = 28.0;

/// What the sources column can select.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Today,
    AllUnread,
    Starred,
    Folder(i64),
    Feed(i64),
}

impl Source {
    fn scope(self) -> FeedScope {
        match self {
            Self::Today => FeedScope::Today {
                since: crate::feeds_model::today_since(),
            },
            Self::AllUnread => FeedScope::AllUnread,
            Self::Starred => FeedScope::Starred,
            Self::Folder(id) => FeedScope::Folder(id),
            Self::Feed(id) => FeedScope::Feed(id),
        }
    }
}

/// Asks the shell to do what only it can.
pub enum FeedsEvent {
    /// "Email this article" (R4.3): open Compose with this subject and body.
    EmailArticle { subject: String, body: String },
    /// The unread count across every feed changed, for the app badge (R7.2).
    UnreadChanged(i64),
    /// Feeds archived mail or put it back (R9.2): Mail's lists are stale.
    MailMoved,
    /// "Open in Mail" on a newsletter issue (R9.2).
    OpenMessage(i64),
}

impl EventEmitter<FeedsEvent> for FeedsWorkspace {}

/// Where the reader stands with the item's full article (R5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullStatus {
    /// Not asked for yet.
    NotTried,
    Loading,
    /// Extracted and stored; `Reader::showing_full` says which version is on screen.
    Ready,
    /// Only an excerpt was on the page (R5.4).
    Teaser,
    /// The link points at a private address (R5.3).
    Blocked,
    Failed,
}

impl FullStatus {
    fn from_state(state: Option<FullArticleState>) -> Self {
        match state {
            None => Self::NotTried,
            Some(FullArticleState::Ok) => Self::Ready,
            Some(FullArticleState::Teaser) => Self::Teaser,
            Some(FullArticleState::Blocked) => Self::Blocked,
            Some(FullArticleState::Failed) => Self::Failed,
        }
    }
}

/// The open article.
struct Reader {
    id: i64,
    row: FeedItemRow,
    /// The body the feed sent.
    feed_document: snail_core::html::SanitizedDocument,
    /// The extracted article, once there is one.
    full_document: Option<snail_core::html::SanitizedDocument>,
    showing_full: bool,
    full: FullStatus,
    /// The feed's address: downloads from a feed on a private network may stay there (R5.3).
    feed_url: String,
    /// The message a newsletter issue mirrors (R9.2).
    mail_message_id: Option<i64>,
    /// Podcast artwork: the episode's own, else the feed's (R8.1).
    artwork: Option<String>,
    view: Option<crate::html_view::HtmlView>,
    /// The document and width that could not be laid out in time: its text is shown instead, and
    /// the same is not tried again at every frame.
    too_slow: Option<(bool, f32)>,
    images: crate::html_view::Images,
    enclosures: Vec<Enclosure>,
    paywalled: bool,
    load_images: bool,
    images_requested: bool,
    /// The feed sent no body at all.
    empty: bool,
}

impl Reader {
    fn document(&self) -> &snail_core::html::SanitizedDocument {
        match &self.full_document {
            Some(full) if self.showing_full => full,
            _ => &self.feed_document,
        }
    }

    /// Whether the body on screen is only the feed's headline.
    fn headline_only(&self) -> bool {
        self.empty && !(self.showing_full && self.full_document.is_some())
    }
}

struct PendingImage {
    generation: u64,
    token: String,
    width: f32,
    height: f32,
    bgra: Vec<u8>,
}

enum AddState {
    Idle,
    Searching,
    Choices(Vec<Candidate>),
    Error(String),
}

struct AddSheet {
    input: Entity<InputState>,
    state: AddState,
    /// The folder new subscriptions go into.
    folder: Option<String>,
    topic: usize,
    _sub: Subscription,
}

struct SettingsSheet {
    feed: FeedRow,
    title: Entity<InputState>,
    address: Entity<InputState>,
    new_folder: Entity<InputState>,
    folder_id: Option<i64>,
    refresh_minutes: Option<u32>,
    load_images: bool,
    oldest_first: bool,
    retention_days: Option<i64>,
    full_article: bool,
    notify: bool,
    /// A newsletter read from Mail: archive its issues from the Inbox (R9.2).
    mail_archive: bool,
    /// The site keeps articles behind a paywall, so *Always load full article* is not offered.
    paywalled: bool,
    mute_input: Entity<InputState>,
    confirm_unsubscribe: bool,
}

/// Which side of the current article to mark read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Above,
    Below,
}

/// The unread rows between two positions of the list's top edge, going down.
fn scrolled_past(
    items: &[FeedItemRow],
    before: usize,
    top: usize,
    kept: &HashSet<i64>,
) -> Vec<FeedItemRow> {
    let end = top.min(items.len());
    items
        .get(before..end)
        .unwrap_or_default()
        .iter()
        .filter(|row| !row.read && !kept.contains(&row.id))
        .cloned()
        .collect()
}

/// The unread articles on one side of `items[cursor]`. `all` is the whole source in the same
/// order, when the list shows only its start: what comes after the list's last article is below.
fn unread_beside(
    items: &[FeedItemRow],
    cursor: usize,
    side: Side,
    all: Option<&[FeedItemRow]>,
) -> Vec<i64> {
    let listed = match side {
        Side::Above => &items[..cursor],
        Side::Below => &items[cursor + 1..],
    };
    let last = items.last().map(|item| item.id);
    let beyond = all
        .and_then(|all| {
            let at = all.iter().position(|item| Some(item.id) == last)?;
            Some(&all[at + 1..])
        })
        .unwrap_or_default();
    listed
        .iter()
        .chain(beyond)
        .filter(|item| !item.read)
        .map(|item| item.id)
        .collect()
}

struct FolderSheet {
    id: i64,
    name: Entity<InputState>,
    confirm_delete: bool,
}

struct UndoBar {
    ids: Vec<i64>,
    label: String,
    at: Instant,
}

/// A decoded list thumbnail, or a fetch in flight or failed.
#[derive(Clone)]
enum Thumb {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

/// What stands before a source's name: one of Snail's glyphs, or the site's own icon.
enum Mark {
    Glyph(Icon),
    Picture(Arc<RenderImage>),
}

impl From<Icon> for Mark {
    fn from(glyph: Icon) -> Self {
        Self::Glyph(glyph)
    }
}

/// A feed being dragged onto a folder (R2.4).
#[derive(Clone)]
struct DraggedFeed {
    id: i64,
    title: String,
}

struct DraggedFeedPreview(String);

impl Render for DraggedFeedPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div()
            .px_3()
            .py_1()
            .rounded(px(palette.radii.button))
            .border_1()
            .border_color(style::color(palette.colors.accent))
            .bg(style::color(palette.colors.accent_tint))
            .child(style::text(self.0.clone(), TextRole::SidebarItem, cx))
    }
}

pub struct FeedsWorkspace {
    model: FeedsModel,
    focus: FocusHandle,
    activated: bool,
    sources: Sources,
    /// Scrolling and row heights of the sources column, one item for each `SourceRow`.
    source_rows: ListState,
    selected: Source,
    collapsed: HashSet<i64>,
    items: Arc<Vec<FeedItemRow>>,
    list_scroll: UniformListScrollHandle,
    list_generation: u64,
    list_loading: bool,
    cursor: Option<i64>,
    reader: Option<Reader>,
    reader_scroll: ScrollHandle,
    generation: u64,
    pending_images: Vec<PendingImage>,
    html_width: Option<f32>,
    /// A pending re-layout after the reader changed width. Notifying from paint, where the width
    /// is measured, does not draw another frame, so it is scheduled (as Mail does).
    relayout: Option<Task<()>>,
    refreshing: bool,
    last_refresh: Option<i64>,
    /// Each feed's site icon (R4.1).
    site_icons: Arc<Mutex<HashMap<i64, Thumb>>>,
    /// The first article in view when the list was last drawn, to see what scrolls past (R4.4).
    list_top: Option<usize>,
    /// Articles set back to unread by hand: scrolling past them leaves them so.
    kept_unread: HashSet<i64>,
    /// The last refresh found no network, so the feeds are waiting for it (R3.3).
    offline: bool,
    status: Option<String>,
    defaults_banner: bool,
    add: Option<AddSheet>,
    settings: Option<SettingsSheet>,
    folder_sheet: Option<FolderSheet>,
    mark_menu: bool,
    more_menu: bool,
    undo: Option<UndoBar>,
    search_input: Entity<InputState>,
    search: String,
    /// Every muted phrase, for the feed sheet (R6.2).
    mutes: Vec<FeedMute>,
    /// The unread total the shell last heard, so the badge updates only on a change.
    announced_unread: Option<i64>,
    /// When the running refresh began: articles fetched since are the ones to announce.
    refresh_started: i64,
    /// A newsletter pass is running, and another was asked for meanwhile (R9).
    mail_syncing: bool,
    mail_sync_again: bool,
    thumbs: Arc<Mutex<HashMap<String, Thumb>>>,
    /// Episodes being saved to a chosen place (R8.1), by address.
    downloading: Vec<String>,
    /// The player and managed downloads (R8.2, R8.3).
    episodes: Episodes,
    wanted_thumbs: Arc<Mutex<Vec<String>>>,
    _search_sub: Subscription,
    _loop: Option<Task<()>>,
    /// Development: `SNAIL_OPEN_FEEDS=article` opens the first article once the list loads.
    dev_open_article: bool,
}

impl FeedsWorkspace {
    pub fn new(model: FeedsModel, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Search articles"))
                .clean_on_escape()
        });
        let search_sub = cx.subscribe(&search_input, |this: &mut Self, state, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.search = state.read(cx).value().trim().to_string();
                this.reload(cx);
            }
        });
        Self {
            model,
            focus: cx.focus_handle(),
            activated: false,
            sources: Sources::default(),
            source_rows: ListState::new(0, ListAlignment::Top, px(200.0)),
            selected: Source::Today,
            collapsed: HashSet::new(),
            items: Arc::new(Vec::new()),
            list_scroll: UniformListScrollHandle::new(),
            list_generation: 0,
            list_loading: true,
            cursor: None,
            reader: None,
            reader_scroll: ScrollHandle::new(),
            generation: 0,
            pending_images: Vec::new(),
            html_width: None,
            relayout: None,
            refreshing: false,
            last_refresh: None,
            site_icons: Arc::default(),
            list_top: None,
            kept_unread: HashSet::new(),
            offline: false,
            status: None,
            defaults_banner: false,
            add: None,
            settings: None,
            folder_sheet: None,
            mark_menu: false,
            more_menu: false,
            undo: None,
            search_input,
            search: String::new(),
            mutes: Vec::new(),
            announced_unread: None,
            refresh_started: 0,
            mail_syncing: false,
            mail_sync_again: false,
            thumbs: Arc::default(),
            downloading: Vec::new(),
            episodes: Episodes::default(),
            wanted_thumbs: Arc::default(),
            _search_sub: search_sub,
            _loop: None,
            dev_open_article: false,
        }
    }

    /// The workspace was shown. The first time, subscribe to the defaults (R2.7) and start
    /// the refresh loop; every time, take focus so its shortcuts work.
    pub fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.add.is_none() && self.settings.is_none() && self.folder_sheet.is_none() {
            window.focus(&self.focus, cx);
        }
        if self.activated {
            return;
        }
        self.activated = true;
        let model = self.model.clone();
        let setup = cx.background_executor().spawn_guarded(async move {
            let added = model.apply_defaults();
            let banner = model.defaults_banner_pending();
            (added, banner)
        });
        cx.spawn(async move |this, cx| {
            let (added, banner) = setup.await;
            this.update(cx, |this, cx| {
                if added > 0 {
                    log::info!("feeds: subscribed to {added} default feed(s)");
                }
                this.defaults_banner = banner;
                this.reload(cx);
                this.start_loop(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Development hook (`SNAIL_OPEN_FEEDS`): `add` opens the Add Feed sheet, `article` opens
    /// the first article, `feed:<id>` that feed's first article, `episode:<id>` that and its
    /// episode in the player, paused, `sheet:<id>` that feed's settings, so the workspace can be
    /// checked without input.
    pub fn dev_open(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(window, cx);
        match value.split_once(':') {
            Some(("feed", id)) => {
                if let Ok(id) = id.parse() {
                    self.selected = Source::Feed(id);
                    self.dev_open_article = true;
                }
            }
            Some(("episode", id)) => {
                if let Ok(id) = id.parse() {
                    self.selected = Source::Feed(id);
                    self.dev_open_article = true;
                    self.episodes.dev_load_paused = true;
                }
            }
            Some(("sheet", id)) => {
                if let Ok(id) = id.parse() {
                    self.sources = self.model.sources();
                    self.open_settings(id, window, cx);
                }
            }
            _ => match value {
                "add" => self.open_add(window, cx),
                "article" => self.dev_open_article = true,
                _ => {}
            },
        }
    }

    /// Feeds and folders by name, for the palette (R6.4).
    pub fn palette_targets(
        &self,
    ) -> (
        Vec<snail_ui::palette::NamedTarget>,
        Vec<snail_ui::palette::NamedTarget>,
    ) {
        let named = |id, title: &str| snail_ui::palette::NamedTarget {
            id,
            title: title.to_string(),
        };
        (
            self.sources
                .feeds
                .iter()
                .map(|feed| named(feed.id, &feed.title))
                .collect(),
            self.sources
                .folders
                .iter()
                .map(|folder| named(folder.id, &folder.name))
                .collect(),
        )
    }

    /// Show a feed or a folder (the palette's "Go to feed…").
    pub fn show_source(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(window, cx);
        if !self.search.is_empty() {
            self.search_input
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.search.clear();
        }
        if let Source::Folder(id) = source {
            self.collapsed.remove(&id);
        }
        self.select_source(source, cx);
    }

    /// Search articles for `text` (the palette's "Search articles for …", R6.1).
    pub fn search_for(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(window, cx);
        self.search_input.update(cx, |state, cx| {
            state.set_value(text.to_string(), window, cx)
        });
        self.search = text.trim().to_string();
        self.reload(cx);
    }

    /// The sources column's names and counts, without fetching anything: for the palette and
    /// the badge before Feeds is first opened.
    pub fn load_sources(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.sources() });
        cx.spawn(async move |this, cx| {
            let sources = task.await;
            this.update(cx, |this, cx| {
                if this.sources.feeds.is_empty() {
                    this.sources = sources;
                    this.fetch_site_icons(cx);
                    this.announce_unread(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn is_open_sheet(&self) -> bool {
        self.add.is_some() || self.settings.is_some() || self.folder_sheet.is_some()
    }

    // ----- loading -------------------------------------------------------------------------

    fn query(&self) -> FeedItemQuery {
        let searching = !self.search.is_empty();
        let scope = if searching {
            match self.selected {
                Source::Folder(_) | Source::Feed(_) | Source::Starred => self.selected.scope(),
                Source::Today | Source::AllUnread => FeedScope::All,
            }
        } else {
            self.selected.scope()
        };
        let oldest_first = match self.selected {
            Source::Feed(id) => self
                .sources
                .feeds
                .iter()
                .find(|feed| feed.id == id)
                .is_some_and(|feed| feed.oldest_first),
            _ => false,
        };
        let mut query = FeedItemQuery::new(scope);
        query.oldest_first = oldest_first;
        if searching {
            apply_search(&mut query, &self.search);
        }
        query
    }

    /// Reload the sources and the list, keeping the open article.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.list_generation = self.list_generation.wrapping_add(1);
        let generation = self.list_generation;
        let model = self.model.clone();
        let query = self.query();
        let task = cx.background_executor().spawn_guarded(async move {
            let sources = model.sources();
            let items = model.items(&query, LIST_LIMIT);
            (sources, items)
        });
        cx.spawn(async move |this, cx| {
            let (sources, items) = task.await;
            this.update(cx, |this, cx| {
                if this.list_generation != generation {
                    return;
                }
                // A feed or folder that went away falls back to Today.
                let still_there = match this.selected {
                    Source::Feed(id) => sources.feeds.iter().any(|feed| feed.id == id),
                    Source::Folder(id) => sources.folders.iter().any(|folder| folder.id == id),
                    _ => true,
                };
                this.sources = sources;
                this.fetch_site_icons(cx);
                this.announce_unread(cx);
                this.items = Arc::new(items);
                this.list_top = None;
                this.list_loading = false;
                if this.dev_open_article
                    && let Some(first) = this.items.first().map(|item| item.id)
                {
                    this.dev_open_article = false;
                    this.select_item(first, cx);
                }
                if !still_there {
                    this.selected = Source::Today;
                    this.reload(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn select_source(&mut self, source: Source, cx: &mut Context<Self>) {
        if self.selected == source {
            return;
        }
        self.selected = source;
        self.mark_menu = false;
        self.list_loading = true;
        self.items = Arc::new(Vec::new());
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.reload(cx);
        cx.notify();
    }

    // ----- refreshing ----------------------------------------------------------------------

    fn start_loop(&mut self, cx: &mut Context<Self>) {
        self._loop = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(model) = this.update(cx, |this, cx| {
                    this.refreshing = true;
                    this.refresh_started = now_epoch();
                    cx.notify();
                    this.model.clone()
                }) else {
                    return;
                };
                let (reports, wait) = cx
                    .background_executor()
                    .spawn_guarded(async move {
                        let reports = model.refresh_due();
                        (reports, model.seconds_until_due())
                    })
                    .await;
                if this
                    .update(cx, |this, cx| this.after_refresh(reports, cx))
                    .is_err()
                {
                    return;
                }
                let sleep = wait
                    .map(|seconds| seconds.max(0) as u64)
                    .unwrap_or(MAX_SLEEP)
                    .clamp(MIN_SLEEP, MAX_SLEEP);
                cx.background_executor()
                    .timer(Duration::from_secs(sleep))
                    .await;
            }
        }));
    }

    /// Refresh now (R3.4): the selected feed or folder, or everything.
    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.refresh_started = now_epoch();
        let scope = match self.selected {
            Source::Feed(id) => Some(FeedScope::Feed(id)),
            Source::Folder(id) => Some(FeedScope::Folder(id)),
            _ => None,
        };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.refresh_now(scope) });
        cx.spawn(async move |this, cx| {
            let reports = task.await;
            this.update(cx, |this, cx| this.after_refresh(reports, cx))
                .ok();
        })
        .detach();
        cx.notify();
    }

    fn after_refresh(
        &mut self,
        reports: Vec<crate::feeds_model::RefreshReport>,
        cx: &mut Context<Self>,
    ) {
        self.refreshing = false;
        self.offline = reports.iter().any(|report| report.offline);
        if !self.offline {
            self.last_refresh = Some(now_epoch());
        }
        if !reports.is_empty() {
            let new: usize = reports.iter().map(|report| report.new_items).sum();
            let failed = reports
                .iter()
                .filter(|report| report.error.is_some())
                .count();
            log::info!(
                "feeds: refreshed {} feed(s), {new} new item(s), {failed} failed",
                reports.len()
            );
            self.reload(cx);
            if new > 0 {
                self.after_new_items(cx);
            }
        }
        cx.notify();
    }

    /// New articles arrived: announce those from feeds that notify (R7.1), then fetch full
    /// text for feeds that always load it (R5.2), so it is there offline.
    fn after_new_items(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        // Late arrivals that are days old are not news.
        let since = self.refresh_started;
        let oldest = now_epoch() - NOTIFY_MAX_AGE_SECS;
        let notify = cx.background_executor().spawn_guarded({
            let model = model.clone();
            async move {
                let mut rows = model.items_to_notify(since);
                rows.retain(|row| row.published >= oldest);
                rows
            }
        });
        cx.spawn(async move |this, cx| {
            let fresh = notify.await;
            this.update(cx, |_this, cx| {
                for note in crate::notify::new_articles(&fresh) {
                    cx.post_notification(note);
                }
            })
            .ok();
            let fetched = cx
                .background_executor()
                .spawn_guarded(async move { model.fetch_pending_full_articles() })
                .await;
            if fetched > 0 {
                log::info!("feeds: fetched {fetched} full article(s)");
            }
        })
        .detach();
    }

    /// Open an article from a notification (R7.1): show its feed and select it.
    pub fn open_item(&mut self, id: i64, _window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.article(id).map(|article| article.detail.row.feed_id)
        });
        cx.spawn(async move |this, cx| {
            let feed_id = task.await;
            this.update(cx, |this, cx| {
                if let Some(feed_id) = feed_id {
                    this.selected = Source::Feed(feed_id);
                }
                this.search.clear();
                this.reload(cx);
                this.select_item(id, cx);
            })
            .ok();
        })
        .detach();
    }

    /// "Mark as read" on a notification (R7.1).
    pub fn mark_read_from_notification(&mut self, id: i64, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.set_read(&[id], true) });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
        })
        .detach();
    }

    /// Mail synced: classify new mail and bring new newsletter issues in (R9). One pass at a
    /// time; a sync during a pass runs another after it.
    pub fn sync_mail(&mut self, cx: &mut Context<Self>) {
        if self.mail_syncing {
            self.mail_sync_again = true;
            return;
        }
        self.mail_syncing = true;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.sync_mail() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.mail_syncing = false;
                if result.new_items > 0 {
                    this.reload(cx);
                }
                if result.archived > 0 {
                    cx.emit(FeedsEvent::MailMoved);
                }
                if std::mem::take(&mut this.mail_sync_again) {
                    this.sync_mail(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Settings → Feeds changed something this workspace shows: images, or muted phrases.
    pub fn settings_changed(&mut self, cx: &mut Context<Self>) {
        self.load_mutes(cx);
        self.reload(cx);
    }

    // ----- articles ------------------------------------------------------------------------

    fn select_item(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.cursor == Some(id) && self.reader.is_some() {
            return;
        }
        self.cursor = Some(id);
        self.generation = self.generation.wrapping_add(1);
        self.pending_images.clear();
        let generation = self.generation;
        if let Some(index) = self.items.iter().position(|item| item.id == id) {
            self.list_scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let article = model.article(id)?;
            // Mark read when opened (R4.4's default).
            if !article.detail.row.read {
                model.set_read(&[id], true);
            }
            let html = article
                .detail
                .body_html
                .clone()
                .filter(|html| !html.trim().is_empty());
            let empty = html.is_none();
            let document = if article.detail.mail_message_id.is_some() {
                // A newsletter brings its own layout, as it does in Mail.
                crate::html_view::prepare_document(&html.unwrap_or_default())
            } else {
                article_document(&html.unwrap_or_else(|| {
                    tr("<p>This feed sends only a headline. Open it in your browser to read it.</p>").into()
                }))
            };
            let full = article.detail.full_html.as_deref().map(article_document);
            Some((article, document, full, empty))
        });
        cx.spawn(async move |this, cx| {
            let Some((article, document, full, empty)) = task.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.open_reader(article, document, full, empty, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn open_reader(
        &mut self,
        article: Article,
        document: snail_core::html::SanitizedDocument,
        full_document: Option<snail_core::html::SanitizedDocument>,
        empty: bool,
        cx: &mut Context<Self>,
    ) {
        let Article { detail, paywalled } = article;
        let was_unread = !detail.row.read;
        let mut row = detail.row.clone();
        row.read = true;
        self.set_row(row.id, |item| item.read = true);
        if was_unread {
            self.adjust_unread(row.feed_id, -1, row.published, cx);
        }
        self.reader_scroll.set_offset(point(px(0.0), px(0.0)));
        let full = if full_document.is_some() {
            FullStatus::Ready
        } else {
            FullStatus::from_state(detail.full_state)
        };
        let load_images = detail.load_images && crate::settings::feeds(cx).load_images;
        // Episodes show artwork (R8.1); it comes through the list's thumbnail cache.
        let artwork = row
            .thumbnail_url
            .clone()
            .or_else(|| detail.feed_icon_url.clone())
            .filter(|_| load_images && !detail.enclosures.is_empty());
        if let Some(url) = &artwork {
            let mut thumbs = self.thumbs.lock().unwrap_or_else(|p| p.into_inner());
            if !thumbs.contains_key(url) {
                thumbs.insert(url.clone(), Thumb::Loading);
                self.wanted_thumbs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(url.clone());
            }
        }
        let fetch_now = detail.feed_full_article
            && full == FullStatus::NotTried
            && !paywalled
            && row.link.is_some();
        self.reader = Some(Reader {
            id: row.id,
            row,
            feed_document: document,
            showing_full: full_document.is_some(),
            full_document,
            full,
            feed_url: detail.feed_url.clone(),
            mail_message_id: detail.mail_message_id,
            artwork,
            view: None,
            too_slow: None,
            images: crate::html_view::Images::default(),
            enclosures: detail.enclosures,
            paywalled,
            // Settings → Feeds can turn pictures off everywhere; each feed can too.
            load_images,
            images_requested: false,
            empty,
        });
        self.load_episodes(cx);
        self.dev_load_episode(cx);
        if fetch_now {
            self.load_full_article(cx);
        }
        cx.notify();
    }

    /// `F` and the *Full article* button (R5.2): fetch the item's full article, or switch
    /// between it and the feed's version once it is here.
    fn load_full_article(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        if reader.paywalled || reader.row.link.is_none() || reader.full == FullStatus::Loading {
            return;
        }
        if reader.full_document.is_some() {
            reader.showing_full = !reader.showing_full;
            reader.view = None;
            reader.images_requested = false;
            self.reader_scroll.set_offset(point(px(0.0), px(0.0)));
            cx.notify();
            return;
        }
        reader.full = FullStatus::Loading;
        let id = reader.id;
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let state = model.load_full_article(id);
            let document = model
                .article(id)
                .and_then(|article| article.detail.full_html)
                .map(|html| article_document(&html));
            (state, document)
        });
        cx.spawn(async move |this, cx| {
            let (state, document) = task.await;
            this.update(cx, |this, cx| {
                let Some(reader) = this.reader.as_mut().filter(|reader| reader.id == id) else {
                    return;
                };
                reader.full = FullStatus::from_state(Some(state));
                if let Some(document) = document {
                    reader.full = FullStatus::Ready;
                    reader.full_document = Some(document);
                    reader.showing_full = true;
                    reader.view = None;
                    reader.images_requested = false;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn set_row(&mut self, id: i64, change: impl FnOnce(&mut FeedItemRow)) {
        if let Some(row) = Arc::make_mut(&mut self.items)
            .iter_mut()
            .find(|row| row.id == id)
        {
            change(row);
        }
    }

    /// Keep the counts honest without a reload: one item's read state changed.
    fn adjust_unread(&mut self, feed_id: i64, delta: i64, published: i64, cx: &mut Context<Self>) {
        if let Some(feed) = self
            .sources
            .feeds
            .iter_mut()
            .find(|feed| feed.id == feed_id)
        {
            feed.unread = (feed.unread + delta).max(0);
        }
        let counts = &mut self.sources.counts;
        counts.unread = (counts.unread + delta).max(0);
        if published >= crate::feeds_model::today_since() {
            counts.today = (counts.today + delta).max(0);
        }
        self.announce_unread(cx);
    }

    /// Tell the shell when the unread total changes, for the app badge (R7.2).
    fn announce_unread(&mut self, cx: &mut Context<Self>) {
        let unread = self.sources.counts.unread;
        if self.announced_unread != Some(unread) {
            self.announced_unread = Some(unread);
            cx.emit(FeedsEvent::UnreadChanged(unread));
        }
    }

    fn cursor_index(&self) -> Option<usize> {
        let cursor = self.cursor?;
        self.items.iter().position(|item| item.id == cursor)
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        let next = match self.cursor_index() {
            Some(index) => {
                (index as isize + delta).clamp(0, self.items.len() as isize - 1) as usize
            }
            None => 0,
        };
        let id = self.items[next].id;
        self.select_item(id, cx);
    }

    fn next_unread(&mut self, cx: &mut Context<Self>) {
        let start = self.cursor_index().map(|index| index + 1).unwrap_or(0);
        let found = self
            .items
            .iter()
            .skip(start)
            .chain(self.items.iter().take(start))
            .find(|item| !item.read && Some(item.id) != self.cursor)
            .map(|item| item.id);
        match found {
            Some(id) => self.select_item(id, cx),
            None => {
                self.status = Some(tr("No more unread articles here").into());
                cx.notify();
            }
        }
    }

    /// `P` (R6.3): the nearest unread article above the cursor, wrapping round.
    fn previous_unread(&mut self, cx: &mut Context<Self>) {
        let end = self.cursor_index().unwrap_or(self.items.len());
        let found = self.items[..end]
            .iter()
            .rev()
            .chain(self.items[end..].iter().rev())
            .find(|item| !item.read && Some(item.id) != self.cursor)
            .map(|item| item.id);
        match found {
            Some(id) => self.select_item(id, cx),
            None => {
                self.status = Some(tr("No more unread articles here").into());
                cx.notify();
            }
        }
    }

    /// `Space` (R6.3): scroll the article down a screen; at its end, go to the next unread.
    fn scroll_or_next_unread(&mut self, cx: &mut Context<Self>) {
        if self.reader.is_none() {
            self.next_unread(cx);
            return;
        }
        let offset = self.reader_scroll.offset();
        let max = self.reader_scroll.max_offset().y;
        let page = style::units(self.reader_scroll.bounds().size.height);
        let top = style::units(-offset.y);
        let bottom = style::units(max);
        if top + 1.0 >= bottom {
            self.next_unread(cx);
            return;
        }
        let next = (top + (page - 48.0).max(48.0)).min(bottom);
        self.reader_scroll.set_offset(point(offset.x, px(-next)));
        cx.notify();
    }

    fn toggle_read(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.cursor else { return };
        let Some(row) = self.items.iter().find(|item| item.id == id).cloned() else {
            return;
        };
        let read = !row.read;
        if read {
            self.kept_unread.remove(&id);
        } else {
            self.kept_unread.insert(id);
        }
        self.set_row(id, |item| item.read = read);
        if let Some(reader) = self.reader.as_mut().filter(|reader| reader.id == id) {
            reader.row.read = read;
        }
        self.adjust_unread(row.feed_id, if read { -1 } else { 1 }, row.published, cx);
        let model = self.model.clone();
        cx.background_executor()
            .spawn_guarded(async move { model.set_read(&[id], read) })
            .detach();
        cx.notify();
    }

    fn toggle_star(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.cursor else { return };
        let Some(row) = self.items.iter().find(|item| item.id == id).cloned() else {
            return;
        };
        let starred = !row.starred;
        self.set_row(id, |item| item.starred = starred);
        if let Some(reader) = self.reader.as_mut().filter(|reader| reader.id == id) {
            reader.row.starred = starred;
        }
        self.sources.counts.starred += if starred { 1 } else { -1 };
        let model = self.model.clone();
        cx.background_executor()
            .spawn_guarded(async move { model.set_starred(id, starred) })
            .detach();
        cx.notify();
    }

    fn open_in_browser(&self, cx: &mut App) {
        if let Some(link) = self
            .reader
            .as_ref()
            .and_then(|reader| reader.row.link.clone())
            .or_else(|| {
                let cursor = self.cursor?;
                self.items
                    .iter()
                    .find(|item| item.id == cursor)
                    .and_then(|item| item.link.clone())
            })
        {
            cx.open_url(&link);
        }
    }

    fn copy_link(&mut self, cx: &mut Context<Self>) {
        if let Some(link) = self
            .reader
            .as_ref()
            .and_then(|reader| reader.row.link.clone())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(link));
            self.status = Some(tr("Link copied").into());
            cx.notify();
        }
    }

    fn email_article(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let title = reader
            .row
            .title
            .clone()
            .unwrap_or_else(|| tr("An article").into());
        let excerpt = reader
            .row
            .summary
            .clone()
            .filter(|summary| !summary.is_empty())
            .map(|summary| format!("{summary}\n\n"))
            .unwrap_or_default();
        let link = reader.row.link.clone().unwrap_or_default();
        let body = format!("{title}\n{}\n\n{excerpt}{link}\n", reader.row.feed_title);
        cx.emit(FeedsEvent::EmailArticle {
            subject: title,
            body,
        });
    }

    /// Mark every unread item in the selected source read, optionally only older ones (R4.4).
    /// Mark the articles that have just scrolled off the top as read, when Settings → Feeds says
    /// so (R4.4). Runs in render, which a scroll of the list causes.
    fn note_scrolled_past(&mut self, cx: &mut Context<Self>) {
        let row_height = {
            let state = self.list_scroll.0.borrow();
            match state.last_item_size {
                Some(size) if !self.items.is_empty() => {
                    f32::from(size.contents.height) / self.items.len() as f32
                }
                _ => return,
            }
        };
        if row_height <= 0.0 {
            return;
        }
        let offset = -f32::from(self.list_scroll.0.borrow().base_handle.offset().y);
        let top = ((offset.max(0.0) / row_height) as usize).min(self.items.len());
        let before = self.list_top.replace(top);
        if !crate::settings::feeds(cx).read_on_scroll {
            return;
        }
        let Some(before) = before else { return };
        let passed: Vec<FeedItemRow> = scrolled_past(&self.items, before, top, &self.kept_unread);
        if passed.is_empty() {
            return;
        }
        let ids: Vec<i64> = passed.iter().map(|row| row.id).collect();
        for row in Arc::make_mut(&mut self.items)[before..top].iter_mut() {
            row.read |= ids.contains(&row.id);
        }
        for row in passed {
            self.adjust_unread(row.feed_id, -1, row.published, cx);
        }
        let model = self.model.clone();
        cx.background_executor()
            .spawn_guarded(async move { model.set_read(&ids, true) })
            .detach();
    }

    fn mark_all_read(&mut self, older_than: Option<i64>, cx: &mut Context<Self>) {
        self.mark_menu = false;
        let scope = self.selected.scope();
        let before = older_than.map(|seconds| now_epoch() - seconds);
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let ids = model.unread_ids(scope, before);
            model.set_read(&ids, true);
            ids
        });
        cx.spawn(async move |this, cx| {
            let ids = task.await;
            this.update(cx, |this, cx| {
                if ids.is_empty() {
                    this.status = Some(tr("Nothing unread here").into());
                } else {
                    this.undo = Some(UndoBar {
                        label: match older_than {
                            None => trn!(
                                ids.len(),
                                "Marked {count} article as read",
                                "Marked {count} articles as read"
                            ),
                            Some(seconds) if seconds >= 7 * 86_400 => trn!(
                                ids.len(),
                                "Marked {count} article older than a week as read",
                                "Marked {count} articles older than a week as read"
                            ),
                            Some(_) => trn!(
                                ids.len(),
                                "Marked {count} article older than a day as read",
                                "Marked {count} articles older than a day as read"
                            ),
                        },
                        ids,
                        at: Instant::now(),
                    });
                }
                this.reload(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Mark what is listed above or below the current article as read (R4.4). The article itself
    /// keeps its state.
    fn mark_beside_read(&mut self, side: Side, cx: &mut Context<Self>) {
        self.mark_menu = false;
        let Some(cursor) = self.cursor_index() else {
            self.status = Some(tr("Pick an article first").into());
            cx.notify();
            return;
        };
        let items = self.items.clone();
        // The list holds a limited number of articles; the rest of a long source is below it.
        let rest =
            (side == Side::Below && items.len() >= LIST_LIMIT as usize).then(|| self.query());
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let all = rest.map(|query| model.items(&query, u32::MAX));
            let ids = unread_beside(&items, cursor, side, all.as_deref());
            model.set_read(&ids, true);
            ids
        });
        cx.spawn(async move |this, cx| {
            let ids = task.await;
            this.update(cx, |this, cx| {
                if ids.is_empty() {
                    this.status = Some(
                        match side {
                            Side::Above => tr("Nothing unread above"),
                            Side::Below => tr("Nothing unread below"),
                        }
                        .into(),
                    );
                } else {
                    this.undo = Some(UndoBar {
                        label: match side {
                            Side::Above => trn!(
                                ids.len(),
                                "Marked {count} article above as read",
                                "Marked {count} articles above as read"
                            ),
                            Side::Below => trn!(
                                ids.len(),
                                "Marked {count} article below as read",
                                "Marked {count} articles below as read"
                            ),
                        },
                        ids,
                        at: Instant::now(),
                    });
                }
                this.reload(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn undo_mark_all(&mut self, cx: &mut Context<Self>) {
        let Some(undo) = self.undo.take() else { return };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.set_read(&undo.ids, false) });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
        })
        .detach();
        cx.notify();
    }

    // ----- commands ------------------------------------------------------------------------

    /// Run a Feeds command (R6.3). Returns whether it was handled.
    pub fn run(&mut self, id: CommandId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.is_open_sheet() && !matches!(id, CommandId::Cancel) {
            return false;
        }
        match id {
            CommandId::FeedsPreviousArticle => self.step(-1, cx),
            CommandId::FeedsNextArticle => self.step(1, cx),
            CommandId::FeedsNextUnread => self.next_unread(cx),
            CommandId::FeedsPreviousUnread => self.previous_unread(cx),
            CommandId::FeedsScrollOrNextUnread => self.scroll_or_next_unread(cx),
            CommandId::FeedsToggleRead => self.toggle_read(cx),
            CommandId::FeedsToggleStar => self.toggle_star(cx),
            CommandId::FeedsOpenInBrowser => self.open_in_browser(cx),
            CommandId::FeedsFullArticle => self.load_full_article(cx),
            CommandId::FeedsRefresh => self.refresh_now(cx),
            CommandId::FeedsMarkAllRead => self.mark_all_read(None, cx),
            CommandId::FeedsMarkAboveRead => self.mark_beside_read(Side::Above, cx),
            CommandId::FeedsMarkBelowRead => self.mark_beside_read(Side::Below, cx),
            CommandId::FeedsAddFeed => self.open_add(window, cx),
            CommandId::FocusSearch => {
                self.search_input
                    .update(cx, |state, cx| state.focus(window, cx));
            }
            CommandId::Cancel => return self.cancel(window, cx),
            _ => return false,
        }
        cx.notify();
        true
    }

    /// Escape: close the innermost sheet or menu. Returns whether anything closed.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let closed = if self.add.take().is_some()
            || self.settings.take().is_some()
            || self.folder_sheet.take().is_some()
        {
            true
        } else if self.mark_menu || self.more_menu {
            self.mark_menu = false;
            self.more_menu = false;
            true
        } else if !self.search.is_empty() {
            self.search_input
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.search.clear();
            self.reload(cx);
            true
        } else {
            false
        };
        if closed {
            window.focus(&self.focus, cx);
            cx.notify();
        }
        closed
    }

    // ----- add feed (R2.1, R2.8) -----------------------------------------------------------

    pub fn open_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_add_address("", window, cx);
    }

    /// The Add Feed sheet with an address filled in: a `feed:` link another app opened (R2.6).
    /// The user still chooses to subscribe.
    pub fn open_add_address(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Website or feed address, e.g. bbc.co.uk"))
                .default_value(url)
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.discover(cx);
                }
            },
        );
        input.update(cx, |state, cx| state.focus(window, cx));
        let folder = match self.selected {
            Source::Folder(id) => self
                .sources
                .folders
                .iter()
                .find(|folder| folder.id == id)
                .map(|folder| folder.name.clone()),
            _ => None,
        };
        self.add = Some(AddSheet {
            input,
            state: AddState::Idle,
            folder,
            topic: 0,
            _sub: sub,
        });
        self.more_menu = false;
        cx.notify();
    }

    fn discover(&mut self, cx: &mut Context<Self>) {
        let Some(add) = self.add.as_mut() else { return };
        let text = add.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        add.state = AddState::Searching;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.discover(&text) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(add) = this.add.as_mut() else { return };
                match result {
                    Ok(candidates) if candidates.len() == 1 => {
                        let candidate = candidates.into_iter().next().expect("one candidate");
                        // The feed names itself once fetched; only a name the user chose is kept.
                        this.subscribe(candidate.url, None, cx);
                    }
                    Ok(candidates) => add.state = AddState::Choices(candidates),
                    Err(error) => add.state = AddState::Error(words::error_text(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn subscribe(&mut self, url: String, title: Option<String>, cx: &mut Context<Self>) {
        let folder = self.add.as_ref().and_then(|add| add.folder.clone());
        if let Some(add) = self.add.as_mut() {
            add.state = AddState::Searching;
        }
        let model = self.model.clone();
        let label = title.clone().unwrap_or_else(|| url.clone());
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.subscribe(&url, title, folder) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(id) => {
                        this.add = None;
                        this.status = Some(tr!("Subscribed to {label}", label = label));
                        this.selected = Source::Feed(id);
                        this.list_loading = true;
                        this.reload(cx);
                    }
                    Err(error) => {
                        if let Some(add) = this.add.as_mut() {
                            add.state = AddState::Error(words::error_text(&error));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // ----- feed and folder settings (R2.4, R2.5) -------------------------------------------

    fn open_settings(&mut self, feed_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(feed) = self
            .sources
            .feeds
            .iter()
            .find(|feed| feed.id == feed_id)
            .cloned()
        else {
            return;
        };
        let title = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder(tr("Name"));
            state.set_value(feed.title.clone(), window, cx);
            state
        });
        let address = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Feed address"))
                .default_value(feed.url.clone())
        });
        let new_folder = cx.new(|cx| InputState::new(window, cx).placeholder(tr("New folder")));
        let mute_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("A word or phrase")));
        self.settings = Some(SettingsSheet {
            folder_id: feed.folder_id,
            refresh_minutes: feed.refresh_minutes,
            load_images: feed.load_images,
            oldest_first: feed.oldest_first,
            retention_days: feed.retention_days,
            full_article: feed.full_article,
            notify: feed.notify,
            mail_archive: feed.mail_archive,
            paywalled: self.model.is_paywalled(&feed.url),
            mute_input,
            confirm_unsubscribe: false,
            feed,
            title,
            address,
            new_folder,
        });
        self.load_mutes(cx);
        cx.notify();
    }

    /// Load the muted phrases (R6.2) for the feed sheet and the Settings pane.
    fn load_mutes(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.mutes() });
        cx.spawn(async move |this, cx| {
            let mutes = task.await;
            this.update(cx, |this, cx| {
                this.mutes = mutes;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Mute what the feed sheet's phrase box holds, for that feed.
    fn add_feed_mute(&mut self, action: MuteAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.settings.as_ref() else {
            return;
        };
        let phrase = sheet.mute_input.read(cx).value().trim().to_string();
        if phrase.is_empty() {
            return;
        }
        let feed_id = sheet.feed.id;
        sheet
            .mute_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.change_mutes(Some((Some(feed_id), phrase, action)), None, cx);
    }

    /// Add or remove a muted phrase, then reload what it changed.
    fn change_mutes(
        &mut self,
        add: Option<(Option<i64>, String, MuteAction)>,
        remove: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            let mut error = None;
            if let Some((feed_id, phrase, action)) = add
                && let Err(failed) = model.add_mute(feed_id, &phrase, action)
            {
                error = Some(failed.to_string());
            }
            if let Some(id) = remove {
                model.remove_mute(id);
            }
            (model.mutes(), error)
        });
        cx.spawn(async move |this, cx| {
            let (mutes, error) = task.await;
            this.update(cx, |this, cx| {
                this.mutes = mutes;
                if let Some(error) = error {
                    this.status = Some(error);
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.settings.take() else {
            return;
        };
        let title = sheet.title.read(cx).value().trim().to_string();
        let new_folder = sheet.new_folder.read(cx).value().trim().to_string();
        let address = sheet.address.read(cx).value().trim().to_string();
        let new_address =
            (sheet.feed.mail_list.is_none() && !address.is_empty() && address != sheet.feed.url)
                .then_some(address);
        if new_address.is_some() {
            self.status = Some(tr("Checking the new address…").into());
        }
        // An empty name, or the feed's own name left as it was, means "use the feed's name".
        let custom_title = if title.is_empty()
            || (title == sheet.feed.title && sheet.feed.custom_title.is_none())
        {
            None
        } else {
            Some(title)
        };
        let settings = FeedSettings {
            custom_title,
            folder_id: sheet.folder_id,
            refresh_minutes: sheet.refresh_minutes,
            load_images: sheet.load_images,
            retention_days: sheet.retention_days,
            oldest_first: sheet.oldest_first,
            full_article: sheet.full_article && !sheet.paywalled,
            notify: sheet.notify,
        };
        let model = self.model.clone();
        let id = sheet.feed.id;
        let archive = (sheet.feed.mail_list.is_some()
            && sheet.mail_archive != sheet.feed.mail_archive)
            .then_some(sheet.mail_archive);
        let task = cx.background_executor().spawn_guarded(async move {
            let mut settings = settings;
            if !new_folder.is_empty() {
                settings.folder_id = model.create_folder(&new_folder).ok();
            }
            model.set_settings(id, &settings);
            let moved = archive.map(|on| model.set_mail_archive(id, on));
            let address = new_address.map(|address| model.change_address(id, &address));
            (moved, address)
        });
        cx.spawn(async move |this, cx| {
            let (moved, address) = task.await;
            this.update(cx, |this, cx| {
                match address {
                    None => {}
                    Some(Ok(())) => this.status = Some(tr("Changed the feed's address").into()),
                    Some(Err(error)) => {
                        this.status =
                            Some(tr!("Couldn't change the address: {error}", error = error))
                    }
                }
                match moved {
                    Some(Ok(0)) | None => {}
                    Some(Ok(count)) => {
                        this.status = Some(if archive == Some(true) {
                            trn!(
                                count,
                                "Archived {count} message from the Inbox",
                                "Archived {count} messages from the Inbox"
                            )
                        } else {
                            trn!(
                                count,
                                "Put {count} message back in the Inbox",
                                "Put {count} messages back in the Inbox"
                            )
                        });
                        cx.emit(FeedsEvent::MailMoved);
                    }
                    Some(Err(error)) => {
                        this.status = Some(tr!("Couldn't move mail: {error}", error = error))
                    }
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn unsubscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.settings.take() else {
            return;
        };
        let model = self.model.clone();
        let id = sheet.feed.id;
        if self
            .reader
            .as_ref()
            .is_some_and(|reader| reader.row.feed_id == id)
        {
            self.reader = None;
            self.cursor = None;
        }
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.unsubscribe(id) });
        let mail = sheet.feed.mail_list.is_some();
        self.status = Some(if mail {
            tr!("Removed {title} from Feeds", title = sheet.feed.title)
        } else {
            tr!("Unsubscribed from {title}", title = sheet.feed.title)
        });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| {
                if mail {
                    cx.emit(FeedsEvent::MailMoved);
                }
                this.reload(cx)
            })
            .ok();
        })
        .detach();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn open_folder_sheet(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(folder) = self
            .sources
            .folders
            .iter()
            .find(|folder| folder.id == id)
            .cloned()
        else {
            return;
        };
        let name = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder(tr("Folder name"));
            state.set_value(folder.name.clone(), window, cx);
            state
        });
        self.folder_sheet = Some(FolderSheet {
            id,
            name,
            confirm_delete: false,
        });
        cx.notify();
    }

    fn save_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.folder_sheet.take() else {
            return;
        };
        let name = sheet.name.read(cx).value().trim().to_string();
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            if !name.is_empty() {
                let _ = model.rename_folder(sheet.id, &name);
            }
        });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
        })
        .detach();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn delete_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.folder_sheet.take() else {
            return;
        };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.delete_folder(sheet.id) });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
        })
        .detach();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn move_feed(&mut self, feed_id: i64, folder_id: Option<i64>, cx: &mut Context<Self>) {
        if let Some(feed) = self
            .sources
            .feeds
            .iter_mut()
            .find(|feed| feed.id == feed_id)
        {
            feed.folder_id = folder_id;
        }
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.move_to_folder(feed_id, folder_id) });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
        })
        .detach();
        cx.notify();
    }

    // ----- defaults banner, OPML -----------------------------------------------------------

    fn keep_defaults(&mut self, cx: &mut Context<Self>) {
        self.defaults_banner = false;
        let model = self.model.clone();
        cx.background_executor()
            .spawn_guarded(async move { model.dismiss_defaults_banner() })
            .detach();
        cx.notify();
    }

    fn remove_defaults(&mut self, cx: &mut Context<Self>) {
        self.defaults_banner = false;
        self.reader = None;
        self.cursor = None;
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.dismiss_defaults_banner();
            model.remove_defaults()
        });
        cx.spawn(async move |this, cx| {
            let removed = task.await;
            this.update(cx, |this, cx| {
                this.status = Some(trn!(
                    removed,
                    "Removed {count} default feed",
                    "Removed {count} default feeds"
                ));
                this.selected = Source::Today;
                this.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Download an episode (R8.1): ask where, then save it in the background.
    fn download_enclosure(&mut self, feed_url: &str, url: &str, cx: &mut Context<Self>) {
        if self.downloading.iter().any(|busy| busy == url) {
            return;
        }
        let name = enclosure_file_name(url);
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Download episode"))
            .set_file_name(&name)
            .save_file()
        else {
            return;
        };
        self.downloading.push(url.to_string());
        self.status = Some(tr!("Downloading {name}…", name = name));
        let model = self.model.clone();
        let (feed_url, url) = (feed_url.to_string(), url.to_string());
        let task = cx.background_executor().spawn_guarded({
            let url = url.clone();
            async move {
                model
                    .save_enclosure_copy(&feed_url, &url, &path)
                    .map(|bytes| (path, bytes))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.downloading.retain(|busy| *busy != url);
                this.status = Some(match result {
                    Ok((path, bytes)) => tr!(
                        "Saved {name} ({size})",
                        name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or(name),
                        size = size_label(bytes)
                    ),
                    Err(error) => tr!("Couldn't download: {error}", error = error),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn import_opml(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.more_menu = false;
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Import subscriptions"))
            .add_filter("OPML", &["opml", "xml"])
            .pick_file()
        else {
            return;
        };
        self.import_opml_file(path, window, cx);
    }

    /// Import an OPML file, then show Feeds. Importing comes first so that a list opened before
    /// Feeds ever was replaces the default feeds (R2.7).
    pub fn import_opml_file(
        &mut self,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.import_opml(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.activate(window, cx);
                this.status = Some(match result {
                    Ok(report) => {
                        let mut text = trn!(
                            report.added,
                            "Imported {count} feed",
                            "Imported {count} feeds"
                        );
                        if report.already_subscribed > 0 {
                            text.push_str(&tr!(
                                ", {count} already here",
                                count = report.already_subscribed
                            ));
                        }
                        if !report.skipped.is_empty() {
                            text.push_str(&tr!(
                                ", skipped {names}",
                                names = report.skipped.join(", ")
                            ));
                        }
                        text
                    }
                    Err(error) => tr!("Couldn't import: {error}", error = error),
                });
                this.reload(cx);
                // The new feeds are due now; the loop is asleep, so fetch them here.
                this.refresh_now(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn export_opml(&mut self, folder: Option<i64>, cx: &mut Context<Self>) {
        self.more_menu = false;
        self.folder_sheet = None;
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr("Export subscriptions"))
            .set_file_name("Snail feeds.opml")
            .save_file()
        else {
            return;
        };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.export_opml(&path, folder) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.status = Some(match result {
                    Ok(()) => tr("Subscriptions exported").into(),
                    Err(error) => tr!("Couldn't export: {error}", error = error),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // ----- reader layout and images --------------------------------------------------------

    fn layout_width(&self) -> f32 {
        self.html_width
            .unwrap_or(snail_ui::layout::DEFAULT_DOCUMENT_WIDTH)
    }

    fn note_width(&mut self, content_width: f32, cx: &mut Context<Self>) {
        let width = snail_ui::layout::document_width(content_width);
        let changed = self
            .html_width
            .is_none_or(|previous| snail_ui::layout::width_changed(previous, width));
        if changed {
            self.html_width = Some(width);
            let stale = self
                .reader
                .as_ref()
                .and_then(|reader| reader.view.as_ref())
                .is_some_and(|view| snail_ui::layout::width_changed(view.width(), width));
            if stale {
                let delay = std::time::Duration::from_millis(120);
                self.relayout = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    this.update(cx, |_, cx| cx.notify()).ok();
                }));
            }
        }
    }

    /// Lay the article out (first time, after a resize, or after images land). Runs in render.
    fn layout_reader(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.layout_width();
        let generation = self.generation;
        let mut applied = false;
        let pending = std::mem::take(&mut self.pending_images);
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        for image in pending {
            if image.generation != generation {
                continue;
            }
            let render = crate::html_view::render_image(image.width, image.height, image.bgra);
            reader
                .images
                .insert_remote(&image.token, image.width, image.height, render);
            applied = true;
        }
        let needs = applied
            || match (&reader.view, reader.too_slow) {
                (Some(view), _) => snail_ui::layout::width_changed(view.width(), width),
                (None, Some((full, tried))) => {
                    full != reader.showing_full || snail_ui::layout::width_changed(tried, width)
                }
                (None, None) => true,
            };
        if needs {
            let selection = reader.view.as_ref().map(|view| view.selection());
            match crate::html_view::layout_document(
                reader.document(),
                width,
                window,
                &reader.images,
                selection,
                true,
                cx,
            ) {
                Ok(view) => {
                    reader.view = Some(view);
                    reader.too_slow = None;
                }
                Err(error) => {
                    reader.too_slow = Some((reader.showing_full, width));
                    log::warn!("feeds: could not lay out article: {error:?}");
                }
            }
        }
        if let Some(view) = reader.view.as_mut() {
            let colors = &style::palette(cx).colors;
            view.adopt_colors(crate::html_view::ReaderColors {
                text: colors.ink,
                link: colors.accent,
                fill: colors.sunken,
                line: colors.border_soft,
            });
        }
        if !reader.images_requested {
            reader.images_requested = true;
            if reader.load_images {
                let urls: Vec<(String, String)> = reader
                    .document()
                    .remote_resources
                    .iter()
                    .filter(|resource| !reader.images.contains(&resource.token))
                    .map(|resource| (resource.token.clone(), resource.url.clone()))
                    .collect();
                self.fetch_images(urls, cx);
            }
        }
    }

    fn fetch_images(&mut self, urls: Vec<(String, String)>, cx: &mut Context<Self>) {
        use futures::StreamExt as _;
        if urls.is_empty() {
            return;
        }
        let generation = self.generation;
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(urls)));
        let (sender, mut receiver) = futures::channel::mpsc::unbounded::<PendingImage>();
        for _ in 0..IMAGE_WORKERS {
            let queue = queue.clone();
            let sender = sender.clone();
            let model = self.model.clone();
            cx.background_executor()
                .spawn_guarded(async move {
                    loop {
                        let job = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
                        let Some((token, url)) = job else { break };
                        let Some((width, height, bgra)) = model
                            .fetch_image(&url)
                            .and_then(|bytes| crate::html_view::decode_to_bgra(&bytes))
                        else {
                            continue;
                        };
                        if sender
                            .unbounded_send(PendingImage {
                                generation,
                                token,
                                width,
                                height,
                                bgra,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
        }
        drop(sender);
        cx.spawn(async move |this, cx| {
            while let Some(image) = receiver.next().await {
                let alive = this
                    .update(cx, |this, cx| {
                        if this.generation != image.generation {
                            return false;
                        }
                        this.pending_images.push(image);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Fetch thumbnails the list asked for while it was drawn.
    /// Look for the icons of feeds that have none yet, a few at a time. With pictures off,
    /// nothing is asked of any site.
    fn fetch_site_icons(&mut self, cx: &mut Context<Self>) {
        if !crate::settings::feeds(cx).load_images {
            return;
        }
        let wanted: std::collections::VecDeque<FeedRow> = {
            let mut icons = self.site_icons.lock().unwrap_or_else(|p| p.into_inner());
            self.sources
                .feeds
                .iter()
                // A feed says where its site is once it has been fetched.
                .filter(|feed| feed.last_success_at.is_some())
                .filter(|feed| feed.mail_list.is_none() && !icons.contains_key(&feed.id))
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .inspect(|feed| {
                    icons.insert(feed.id, Thumb::Loading);
                })
                .collect()
        };
        let workers = IMAGE_WORKERS.min(wanted.len());
        let queue = Arc::new(Mutex::new(wanted));
        for _ in 0..workers {
            let queue = queue.clone();
            let icons = self.site_icons.clone();
            let model = self.model.clone();
            cx.spawn(async move |this, cx| {
                loop {
                    let job = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
                    let Some(feed) = job else { return };
                    let model = model.clone();
                    let id = feed.id;
                    let icon = cx
                        .background_executor()
                        .spawn_guarded(async move {
                            model.site_icon(&feed).and_then(|bytes| site_icon(&bytes))
                        })
                        .await;
                    let found = icon.is_some();
                    icons
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(id, icon.map_or(Thumb::Failed, Thumb::Ready));
                    if found && this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            })
            .detach();
        }
    }

    fn site_icon(&self, feed_id: i64) -> Option<Arc<RenderImage>> {
        match self
            .site_icons
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&feed_id)
        {
            Some(Thumb::Ready(image)) => Some(image.clone()),
            _ => None,
        }
    }

    fn fetch_wanted_thumbs(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<String> =
            std::mem::take(&mut *self.wanted_thumbs.lock().unwrap_or_else(|p| p.into_inner()));
        if wanted.is_empty() {
            return;
        }
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(wanted)));
        for _ in 0..IMAGE_WORKERS {
            let queue = queue.clone();
            let thumbs = self.thumbs.clone();
            let model = self.model.clone();
            let task = cx.background_executor().spawn_guarded(async move {
                let mut any = false;
                loop {
                    let job = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
                    let Some(url) = job else { break };
                    let thumb = model
                        .fetch_image(&url)
                        .and_then(|bytes| thumbnail(&bytes))
                        .map(Thumb::Ready)
                        .unwrap_or(Thumb::Failed);
                    thumbs
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(url, thumb);
                    any = true;
                }
                any
            });
            cx.spawn(async move |this, cx| {
                if task.await {
                    this.update(cx, |_this, cx| cx.notify()).ok();
                }
            })
            .detach();
        }
    }
}

/// Decode and shrink an image for the list.
/// Mail's search syntax, read for articles (R6.1): `from:` is the feed or the author,
/// `subject:` the title, `in:` a feed or folder, plus `is:unread`, `is:read`, `is:starred`,
/// `before:` and `after:`. `has:attachment` means an episode or other enclosure is not
/// supported and is ignored.
pub fn apply_search(query: &mut FeedItemQuery, text: &str) {
    let parsed = snail_ui::search::parse(text, now_epoch());
    query.terms = parsed.terms;
    query.phrases = parsed.phrases;
    query.from = parsed.from;
    query.title = parsed.subject;
    query.source = parsed.mailbox;
    query.unread = parsed.unread;
    query.starred = parsed.starred;
    query.after = parsed.after;
    query.before = parsed.before;
}

/// The reader's spacing. Mail brings its own CSS; articles are bare paragraphs and headings,
/// which the renderer otherwise sets edge to edge.
const ARTICLE_CSS: &str = "<style>body{line-height:1.5}\
p,ul,ol,blockquote,figure,pre,table{margin:0 0 0.9em}\
h1,h2,h3,h4,h5,h6{margin:1.1em 0 0.45em}li{margin:0 0 0.3em}</style>";

fn article_document(html: &str) -> snail_core::html::SanitizedDocument {
    crate::html_view::prepare_document(&format!("{ARTICLE_CSS}{html}"))
}

/// A file name for a downloaded episode: the last part of its address, else "episode".
fn enclosure_file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let path = path.split_once("://").map_or(path, |(_, rest)| rest);
    // The host is not a file name.
    let path = path.split_once('/').map_or("", |(_, rest)| rest);
    path.rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(|segment| segment.replace("%20", " ").replace('\\', "_"))
        .unwrap_or_else(|| tr("episode").into())
}

fn thumbnail(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    Some(render_rgba(
        decoded.thumbnail(THUMB_PX, THUMB_PX).to_rgba8(),
    ))
}

/// A site's icon, small enough to stay sharp at [`ICON_SIZE`] on any screen.
fn site_icon(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let largest = (ICON_SIZE * 3.0) as u32;
    let small = if decoded.width().max(decoded.height()) > largest {
        decoded.resize(largest, largest, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    Some(render_rgba(small.to_rgba8()))
}

fn render_rgba(mut rgba: image::RgbaImage) -> Arc<RenderImage> {
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]))
}

/// "3 min ago", "2 h ago", "Mar 4".
pub fn ago(epoch: i64) -> String {
    let seconds = (now_epoch() - epoch).max(0);
    match seconds {
        0..60 => tr("just now").into(),
        60..3600 => tr!("{count} min ago", count = seconds / 60),
        3600..86_400 => tr!("{count} h ago", count = seconds / 3600),
        _ => {
            use chrono::TimeZone;
            chrono::Local
                .timestamp_opt(epoch, 0)
                .single()
                .map(|at| words::date(&at, "%b %-d"))
                .unwrap_or_default()
        }
    }
}

fn row_time(epoch: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(at) = Local.timestamp_opt(epoch, 0).single() else {
        return String::new();
    };
    let now = Local::now();
    if at.date_naive() == now.date_naive() {
        words::date(&at, "%-I:%M %p")
    } else if (now - at).num_days() < 7 {
        words::date(&at, "%a")
    } else {
        words::date(&at, "%b %-d")
    }
}

fn reading_time(epoch: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|value| words::date(&value, "%a, %b %-d · %-I:%M %p"))
        .unwrap_or_default()
}

fn duration_label(seconds: u64) -> String {
    let (hours, minutes) = (seconds / 3600, (seconds % 3600) / 60);
    if hours > 0 {
        tr!("{hours} h {minutes} min", hours = hours, minutes = minutes)
    } else {
        tr!("{minutes} min", minutes = minutes.max(1))
    }
}

fn size_label(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        tr!("{number} MB", number = words::decimal(bytes as f64 / MB, 1))
    } else {
        tr!("{number} KB", number = (bytes / 1024).max(1))
    }
}

/// The feed's health in plain words (R3.5).
fn health(feed: &FeedRow) -> Option<String> {
    if feed.dead {
        return Some(tr("The site says this feed is gone.").into());
    }
    if let Some(error) = &feed.last_error {
        return Some(words::kept_error_text(error));
    }
    if let Some(last) = feed.last_new_item_at.or(feed.last_success_at)
        && now_epoch() - last > 180 * 86_400
    {
        use chrono::TimeZone;
        let when = chrono::Local
            .timestamp_opt(last, 0)
            .single()
            .map(|at| words::date(&at, "%B %Y"))
            .unwrap_or_default();
        return Some(tr!("Not updated since {when}.", when = when));
    }
    None
}

const REFRESH_CHOICES: [(Option<u32>, &str); 6] = [
    (None, "Automatic"),
    (Some(15), "15 min"),
    (Some(60), "1 hour"),
    (Some(240), "4 hours"),
    (Some(720), "12 hours"),
    (Some(1440), "1 day"),
];

const RETENTION_CHOICES: [(Option<i64>, &str); 4] = [
    (Some(7), "1 week"),
    (None, "30 days"),
    (Some(90), "90 days"),
    (Some(36_500), "Forever"),
];

// ----- rendering ---------------------------------------------------------------------------

impl FeedsWorkspace {
    fn chip(
        &self,
        id: impl Into<ElementId>,
        label: impl crate::style::Words,
        selected: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        div()
            .id(id)
            .chosen(selected)
            .h(px(28.0))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(palette.radii.button))
            .border_1()
            .cursor_pointer()
            .when(selected, |this| {
                this.border_color(style::color(palette.colors.accent))
                    .bg(style::color(palette.colors.accent_tint))
            })
            .when(!selected, |this| {
                this.border_color(style::color(palette.colors.border_soft))
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
            })
            .child(style::text(label, TextRole::ButtonLabel, cx))
    }

    fn button(
        &self,
        id: impl Into<ElementId>,
        label: impl crate::style::Words,
        filled: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        let label = label.words();
        let outline = label.clone();
        div()
            .id(id)
            .h(px(30.0))
            .px_3()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .when(filled, |this| {
                this.bg(style::color(palette.colors.accent_fill))
                    .hover(|this| this.bg(style::color(palette.colors.accent_fill_hover)))
                    .child(style::text(label, TextRole::ButtonLabelFilled, cx))
            })
            .when(!filled, |this| {
                this.border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .bg(style::color(palette.colors.card))
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .child(style::text(outline, TextRole::ButtonLabel, cx))
            })
    }

    fn icon_button(
        &self,
        id: impl Into<ElementId>,
        glyph: Icon,
        name: impl crate::style::Words,
        cx: &App,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        div()
            .id(id)
            .named(name)
            .size(px(28.0))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .hover(|this| this.bg(style::color(palette.colors.sunken)))
            .child(icon(glyph).text_color(style::color(palette.colors.secondary)))
    }

    #[allow(clippy::too_many_arguments)]
    fn source_row(
        &self,
        id: impl Into<ElementId>,
        source: Source,
        mark: impl Into<Mark>,
        label: String,
        count: i64,
        indent: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        let selected = self.selected == source;
        let role = if selected {
            TextRole::SidebarItemSelected
        } else {
            TextRole::SidebarItem
        };
        div()
            .id(id)
            .chosen(selected)
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .when(indent, |this| this.pl(px(22.0)))
            .rounded(px(palette.radii.button))
            .cursor_pointer()
            .when(selected, |this| {
                this.bg(style::color(palette.colors.accent_tint_deep))
            })
            .when(!selected, |this| {
                this.hover(|this| this.bg(style::color(palette.colors.sunken)))
            })
            .on_press(cx.listener(move |this, _, _, cx| this.select_source(source, cx)))
            .child(match mark.into() {
                Mark::Glyph(glyph) => icon(glyph)
                    .text_color(style::color(if selected {
                        palette.colors.accent
                    } else {
                        palette.colors.muted
                    }))
                    .into_any_element(),
                // As wide as a glyph, so the names line up.
                Mark::Picture(picture) => div()
                    .flex_none()
                    .w(px(16.0))
                    .flex()
                    .justify_center()
                    .child(site_picture(picture))
                    .into_any_element(),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(style::text(label, role, cx).truncate()),
            )
            .when(count > 0, |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(style::color(if selected {
                            palette.colors.accent
                        } else {
                            palette.colors.soft
                        }))
                        .child(count.to_string()),
                )
            })
    }

    fn feed_row(&self, feed: &FeedRow, indent: bool, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let feed_id = feed.id;
        let selected = self.selected == Source::Feed(feed_id);
        let troubled = feed.dead || feed.error_count >= 3;
        let drag = DraggedFeed {
            id: feed.id,
            title: feed.title.clone(),
        };
        self.source_row(
            ("feed-source", feed_id as u64),
            Source::Feed(feed_id),
            match self.site_icon(feed_id) {
                _ if troubled => Icon::Bell.into(),
                Some(picture) => Mark::Picture(picture),
                None => Icon::List.into(),
            },
            feed.title.clone(),
            feed.unread,
            indent,
            cx,
        )
        .group("feed-row")
        .on_drag(drag, |drag, _, _, cx| {
            cx.new(|_| DraggedFeedPreview(drag.title.clone()))
        })
        .child(
            self.icon_button(
                ("feed-settings", feed_id as u64),
                Icon::Overflow,
                "Feed settings",
                cx,
            )
            .size(px(20.0))
            .when(!selected, |this| {
                this.invisible()
                    .group_hover("feed-row", |this| this.visible())
            })
            .on_press(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.open_settings(feed_id, window, cx);
            })),
        )
        .when(troubled, |this| {
            this.text_color(style::color(palette.colors.danger))
        })
        .into_any_element()
    }

    fn source_row_list(&self, dragging: bool) -> Vec<SourceRow> {
        let mut rows = vec![SourceRow::Views];
        for (index, folder) in self.sources.folders.iter().enumerate() {
            rows.push(SourceRow::Folder(index));
            if !self.collapsed.contains(&folder.id) {
                rows.extend(self.feeds_in(Some(folder.id)).map(SourceRow::Feed));
            }
        }
        let loose: Vec<usize> = self.feeds_in(None).collect();
        // The column header already says "Feeds": label this area only when it sits under
        // folders, and while a feed is dragged with nowhere loose yet, say what dropping does.
        if loose.is_empty() {
            if dragging {
                rows.push(SourceRow::Label(tr(
                    "Drop here to take it out of its folder",
                )));
            }
        } else if !self.sources.folders.is_empty() {
            rows.push(SourceRow::Label(tr("Other feeds")));
        }
        rows.extend(loose.into_iter().map(SourceRow::Feed));
        rows.push(SourceRow::End);
        rows
    }

    /// Indices into `Sources::feeds` of a folder's feeds, or of the feeds in no folder.
    fn feeds_in(&self, folder: Option<i64>) -> impl Iterator<Item = usize> + '_ {
        self.sources
            .feeds
            .iter()
            .enumerate()
            .filter(move |(_, feed)| feed.folder_id == folder)
            .map(|(index, _)| index)
    }

    /// The Today, All Unread and Starred rows.
    fn view_rows(&self, cx: &mut Context<Self>) -> AnyElement {
        let counts = self.sources.counts;
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .pb(px(12.0))
            .child(self.source_row(
                "feeds-today",
                Source::Today,
                Icon::Clock,
                tr("Today").into(),
                counts.today,
                false,
                cx,
            ))
            .child(self.source_row(
                "feeds-unread",
                Source::AllUnread,
                Icon::Inbox,
                tr("All Unread").into(),
                counts.unread,
                false,
                cx,
            ))
            .child(self.source_row(
                "feeds-starred",
                Source::Starred,
                Icon::Bell,
                tr("Starred").into(),
                counts.starred,
                false,
                cx,
            ))
            .into_any_element()
    }

    fn folder_row(&self, folder: &FeedFolderRow, cx: &mut Context<Self>) -> AnyElement {
        let folder_id = folder.id;
        let unread: i64 = self
            .feeds_in(Some(folder_id))
            .map(|index| self.sources.feeds[index].unread)
            .sum();
        let selected = self.selected == Source::Folder(folder_id);
        self.source_row(
            ("folder-source", folder_id as u64),
            Source::Folder(folder_id),
            if self.collapsed.contains(&folder_id) {
                Icon::ChevronRight
            } else {
                Icon::ChevronDown
            },
            folder.name.clone(),
            unread,
            false,
            cx,
        )
        .group("folder-row")
        .drag_over::<DraggedFeed>(|this, _, _, cx| {
            let palette = style::palette(cx);
            this.bg(style::color(palette.colors.accent_tint))
        })
        .on_drop(cx.listener(move |this, dragged: &DraggedFeed, _, cx| {
            this.move_feed(dragged.id, Some(folder_id), cx);
        }))
        .child(
            self.icon_button(
                ("folder-toggle", folder_id as u64),
                Icon::List,
                "Show or hide this folder’s feeds",
                cx,
            )
            .size(px(20.0))
            .invisible()
            .group_hover("folder-row", |this| this.visible())
            .on_press(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if !this.collapsed.remove(&folder_id) {
                    this.collapsed.insert(folder_id);
                }
                cx.notify();
            })),
        )
        .child(
            self.icon_button(
                ("folder-settings", folder_id as u64),
                Icon::Overflow,
                "Folder settings",
                cx,
            )
            .size(px(20.0))
            .when(!selected, |this| {
                this.invisible()
                    .group_hover("folder-row", |this| this.visible())
            })
            .on_press(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.open_folder_sheet(folder_id, window, cx);
            })),
        )
        .into_any_element()
    }

    /// A part of the area under the folders, where dropping a feed takes it out of its folder.
    fn loose_area(&self, id: impl Into<ElementId>, cx: &mut Context<Self>) -> Stateful<Div> {
        let palette = style::palette(cx);
        div()
            .id(id)
            .rounded(px(palette.radii.button))
            .drag_over::<DraggedFeed>(|this, _, _, cx| {
                let palette = style::palette(cx);
                this.bg(style::color(palette.colors.accent_tint))
            })
            .on_drop(cx.listener(|this, dragged: &DraggedFeed, _, cx| {
                this.move_feed(dragged.id, None, cx);
            }))
    }

    fn sources_item(&self, row: &SourceRow, cx: &mut Context<Self>) -> AnyElement {
        match row {
            SourceRow::Views => self.view_rows(cx),
            SourceRow::Folder(index) => self.folder_row(&self.sources.folders[*index], cx),
            SourceRow::Feed(index) => {
                let feed = &self.sources.feeds[*index];
                let row = self.feed_row(feed, feed.folder_id.is_some(), cx);
                if feed.folder_id.is_some() {
                    row
                } else {
                    self.loose_area(("feeds-no-folder", feed.id as u64), cx)
                        .child(row)
                        .into_any_element()
                }
            }
            SourceRow::Label(label) => self
                .loose_area("feeds-no-folder-label", cx)
                .px_2()
                .pt_2()
                .child(style::text(*label, TextRole::SectionLabel, cx))
                .into_any_element(),
            SourceRow::End => self
                .loose_area("feeds-no-folder-end", cx)
                .h(px(32.0))
                .into_any_element(),
        }
    }

    fn sources_column(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let rows = self.source_row_list(cx.has_active_drag());
        if self.source_rows.item_count() != rows.len() {
            let top = self.source_rows.logical_scroll_top();
            self.source_rows
                .reset_with_uniform_height(rows.len(), px(SOURCE_ROW_HEIGHT));
            self.source_rows.scroll_to(top);
        }
        // Only the rows on screen are built: some people follow a thousand feeds.
        let column = list(
            self.source_rows.clone(),
            cx.processor(move |this, index: usize, _window, cx| {
                div()
                    .w_full()
                    .px_2()
                    .pb(px(2.0))
                    .children(rows.get(index).map(|row| this.sources_item(row, cx)))
                    .into_any_element()
            }),
        )
        .flex_1()
        .min_h_0();

        let status = if self.refreshing {
            tr("Refreshing…").to_string()
        } else if let Some(status) = &self.status {
            status.clone()
        } else if self.offline {
            tr("You're offline").to_string()
        } else if let Some(error) = &self.sources.service_error {
            tr!("Couldn’t sync. {error}", error = error)
        } else if let Some(at) = self.last_refresh {
            tr!("Updated {when}", when = ago(at))
        } else {
            String::new()
        };
        let failing = self
            .sources
            .feeds
            .iter()
            .filter(|feed| feed.dead || feed.error_count >= 3)
            .count();

        div()
            .flex_none()
            .w(px(palette.metrics.sidebar_w))
            .h_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.chrome))
            .border_r_1()
            .border_color(style::sidebar_edge(palette))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_3()
                    .child(style::text("Feeds", TextRole::SectionLabel, cx))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                self.icon_button("feeds-add", Icon::Plus, "Add feed", cx)
                                    .on_press(
                                        cx.listener(|this, _, window, cx| {
                                            this.open_add(window, cx)
                                        }),
                                    ),
                            )
                            .child(
                                self.icon_button(
                                    "feeds-refresh",
                                    Icon::Repeat,
                                    "Check feeds now",
                                    cx,
                                )
                                .on_press(cx.listener(|this, _, _, cx| this.refresh_now(cx))),
                            )
                            .child(
                                self.icon_button("feeds-more", Icon::Overflow, "More", cx)
                                    .on_press(cx.listener(|this, _, _, cx| {
                                        this.more_menu = !this.more_menu;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(column)
            .child(
                div()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(style::color(palette.colors.border_hairline))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(style::text(status, TextRole::ListHeaderMeta, cx))
                    .when(failing > 0, |this| {
                        this.child(style::text(
                            trn!(
                                failing,
                                "{count} feed not updating",
                                "{count} feeds not updating"
                            ),
                            TextRole::ListHeaderMeta,
                            cx,
                        ))
                    }),
            )
            .into_any_element()
    }

    fn list_title(&self) -> String {
        if !self.search.is_empty() {
            return tr("Search").into();
        }
        match self.selected {
            Source::Today => tr("Today").into(),
            Source::AllUnread => tr("All Unread").into(),
            Source::Starred => tr("Starred").into(),
            Source::Folder(id) => self
                .sources
                .folders
                .iter()
                .find(|folder| folder.id == id)
                .map(|folder| folder.name.clone())
                .unwrap_or_default(),
            Source::Feed(id) => self
                .sources
                .feeds
                .iter()
                .find(|feed| feed.id == id)
                .map(|feed| feed.title.clone())
                .unwrap_or_default(),
        }
    }

    fn article_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let unread = self.items.iter().filter(|item| !item.read).count();
        let meta = if self.list_loading {
            tr("loading…").to_string()
        } else if !self.search.is_empty() {
            trn!(self.items.len(), "{count} result", "{count} results")
        } else {
            tr!("{count} unread", count = unread)
        };
        let feed_health = match self.selected {
            Source::Feed(id) => self
                .sources
                .feeds
                .iter()
                .find(|feed| feed.id == id)
                .and_then(health),
            _ => None,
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
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(
                        style::text(self.list_title(), TextRole::ListHeaderTitle, cx).truncate(),
                    ))
                    .child(style::text(meta, TextRole::ListHeaderMeta, cx))
                    .child(
                        self.icon_button("feeds-mark-menu", Icon::Archive, "Mark as read", cx)
                            .on_press(cx.listener(|this, _, _, cx| {
                                this.mark_menu = !this.mark_menu;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .h(px(30.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(palette.radii.control))
                    .bg(style::color(palette.colors.search_fill))
                    .child(icon(Icon::Search).text_color(style::color(palette.colors.muted)))
                    .child(div().flex_1().child(
                        reach::field(&self.search_input).with(|input| input.appearance(false)),
                    )),
            )
            .when_some(feed_health, |this, health| {
                this.child(style::text(health, TextRole::ListHeaderMeta, cx))
            });

        let banner = self.defaults_banner.then(|| {
            div()
                .m_3()
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .rounded(px(palette.radii.card))
                .bg(style::color(palette.colors.accent_tint))
                .child(style::text(
                    "Snail added a few news feeds to get you started",
                    TextRole::EventTitle,
                    cx,
                ))
                .child(style::text(
                    "BBC News and The New York Times, in the News folder. Remove any you don't want; removed feeds never come back.",
                    TextRole::ReadingMeta,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            self.button("defaults-keep", "Keep", true, cx)
                                .on_press(cx.listener(|this, _, _, cx| this.keep_defaults(cx))),
                        )
                        .child(
                            self.button("defaults-remove", "Remove all", false, cx)
                                .on_press(cx.listener(|this, _, _, cx| this.remove_defaults(cx))),
                        ),
                )
        });

        let body = if self.items.is_empty() {
            let (title, body) = if self.list_loading
                || (self.refreshing && self.sources.feeds.is_empty())
            {
                ("Loading…", "")
            } else if !self.search.is_empty() {
                ("No results", "Try other words, or search another feed.")
            } else if self.sources.feeds.is_empty() {
                (
                    "No feeds yet",
                    "Add a website or feed address with the + button.",
                )
            } else {
                match self.selected {
                    Source::Today => ("Nothing new today", "Articles published today appear here."),
                    Source::AllUnread => ("All caught up", "There are no unread articles."),
                    Source::Starred => {
                        ("No starred articles", "Star an article with S to keep it.")
                    }
                    _ => (
                        "No articles",
                        "This feed hasn't published anything Snail has seen yet.",
                    ),
                }
            };
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .child(
                    icon(Icon::List)
                        .w(px(28.0))
                        .h(px(28.0))
                        .text_color(style::color(palette.colors.faint)),
                )
                .child(style::text(title, TextRole::ListHeaderTitle, cx))
                .child(style::text(body, TextRole::ReadingMeta, cx))
                .into_any_element()
        } else {
            let items = self.items.clone();
            let cursor = self.cursor;
            let weak = cx.entity().downgrade();
            let thumbs = self.thumbs.clone();
            let wanted = self.wanted_thumbs.clone();
            let site_icons = self.site_icons.clone();
            div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list("feed-items", items.len(), move |range, window, cx| {
                        let palette = style::palette(cx);
                        let mut asked = false;
                        let rows = range
                            .map(|index| {
                                let item = &items[index];
                                let thumb = item.thumbnail_url.as_ref().and_then(|url| {
                                    let mut map = thumbs.lock().unwrap_or_else(|p| p.into_inner());
                                    match map.get(url) {
                                        Some(Thumb::Ready(image)) => Some(image.clone()),
                                        Some(_) => None,
                                        None => {
                                            map.insert(url.clone(), Thumb::Loading);
                                            wanted
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .push(url.clone());
                                            asked = true;
                                            None
                                        }
                                    }
                                });
                                article_row(
                                    palette,
                                    item,
                                    cursor == Some(item.id),
                                    thumb,
                                    match site_icons
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .get(&item.feed_id)
                                    {
                                        Some(Thumb::Ready(image)) => Some(image.clone()),
                                        _ => None,
                                    },
                                    weak.clone(),
                                    cx,
                                )
                            })
                            .collect::<Vec<_>>();
                        if asked {
                            window.request_animation_frame();
                        }
                        rows
                    })
                    .track_scroll(&self.list_scroll)
                    .size_full(),
                )
                .into_any_element()
        };

        div()
            .relative()
            .flex_none()
            .w(px(palette.metrics.list_w))
            .h_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.list_ground))
            .border_r_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(header)
            .when_some(banner, |this, banner| this.child(banner))
            .child(body)
            .when(self.mark_menu, |this| this.child(self.mark_menu(cx)))
            .into_any_element()
    }

    fn mark_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let entry =
            |id: &'static str, label: &'static str, older: Option<i64>, cx: &mut Context<Self>| {
                div()
                    .id(id)
                    .px_3()
                    .py_2()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .on_press(cx.listener(move |this, _, _, cx| this.mark_all_read(older, cx)))
                    .child(style::text(label, TextRole::SidebarItem, cx))
            };
        let beside = |id: &'static str, label: &'static str, side: Side, cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_3()
                .py_2()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                .on_press(cx.listener(move |this, _, _, cx| this.mark_beside_read(side, cx)))
                .child(style::text(label, TextRole::SidebarItem, cx))
        };
        div()
            .absolute()
            .top(px(48.0))
            .right(px(12.0))
            .w(px(220.0))
            .p_1()
            .flex()
            .flex_col()
            .rounded(px(palette.radii.modal))
            .border_1()
            .border_color(style::color(palette.colors.border_strong))
            .bg(style::color(palette.colors.card))
            .shadow_lg()
            .child(entry("mark-all", "Mark all as read", None, cx))
            .child(entry("mark-day", "Older than a day", Some(86_400), cx))
            .child(entry(
                "mark-week",
                "Older than a week",
                Some(7 * 86_400),
                cx,
            ))
            .when(self.cursor_index().is_some(), |this| {
                this.child(beside("mark-above", "Above this article", Side::Above, cx))
                    .child(beside("mark-below", "Below this article", Side::Below, cx))
            })
            .into_any_element()
    }

    fn reader_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let Some(reader) = &self.reader else {
            let (title, body) = if self.items.is_empty() {
                ("Feeds", "News, blogs and podcasts, read like mail.")
            } else {
                (
                    "No article selected",
                    "Pick an article, or press N for the next unread one.",
                )
            };
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(style::color(palette.colors.canvas))
                .child(style::text(title, TextRole::ListHeaderTitle, cx))
                .child(style::text(body, TextRole::ReadingMeta, cx))
                .into_any_element();
        };
        let row = &reader.row;
        let mut meta = vec![row.feed_title.clone()];
        if let Some(author) = row.author.as_ref().filter(|author| !author.is_empty()) {
            meta.push(author.clone());
        }
        meta.push(reading_time(row.published));
        let has_link = row.link.is_some();
        let view_height = style::message_units(self.reader_scroll.bounds().size.height);
        let visible_top = style::message_units(-self.reader_scroll.offset().y);
        let weak = cx.entity().downgrade();

        let full_label = match reader.full {
            FullStatus::Loading => Some("Loading…"),
            FullStatus::Ready if reader.showing_full => Some("Feed version"),
            FullStatus::Ready => Some("Full article"),
            FullStatus::NotTried | FullStatus::Failed => Some("Full article"),
            FullStatus::Teaser | FullStatus::Blocked => None,
        }
        .filter(|_| has_link && !reader.paywalled);
        let actions = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .when_some(reader.mail_message_id, |this, message| {
                this.child(
                    self.button("article-mail", "Open in Mail", true, cx)
                        .on_press(cx.listener(move |_this, _, _, cx| {
                            cx.emit(FeedsEvent::OpenMessage(message))
                        })),
                )
            })
            .when(has_link, |this| {
                this.child(
                    self.button("article-open", "Open in browser", true, cx)
                        .on_press(cx.listener(|this, _, _, cx| this.open_in_browser(cx))),
                )
                .when_some(full_label, |this, label| {
                    this.child(
                        self.button("article-full", label, false, cx)
                            .on_press(cx.listener(|this, _, _, cx| this.load_full_article(cx))),
                    )
                })
                .child(
                    self.button("article-copy", "Copy link", false, cx)
                        .on_press(cx.listener(|this, _, _, cx| this.copy_link(cx))),
                )
            })
            .child(
                self.button("article-email", "Email this article", false, cx)
                    .on_press(cx.listener(|this, _, _, cx| this.email_article(cx))),
            )
            .child(
                self.button(
                    "article-star",
                    if row.starred {
                        "★ Starred"
                    } else {
                        "☆ Star"
                    },
                    false,
                    cx,
                )
                .on_press(cx.listener(|this, _, _, cx| this.toggle_star(cx))),
            )
            .child(
                self.button(
                    "article-read",
                    if row.read { "Mark unread" } else { "Mark read" },
                    false,
                    cx,
                )
                .on_press(cx.listener(|this, _, _, cx| this.toggle_read(cx))),
            );

        let artwork = reader.artwork.as_ref().and_then(|url| {
            match self
                .thumbs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(url)
            {
                Some(Thumb::Ready(image)) => Some(image.clone()),
                _ => None,
            }
        });
        let enclosures = (!reader.enclosures.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(
                    reader
                        .enclosures
                        .iter()
                        .enumerate()
                        .map(|(index, enclosure)| {
                            let url = enclosure.url.clone();
                            let copy = enclosure.url.clone();
                            let mut detail = Vec::new();
                            if let Some(seconds) = enclosure.duration_secs {
                                detail.push(duration_label(seconds));
                            }
                            if let Some(bytes) = enclosure.length.filter(|bytes| *bytes > 0) {
                                detail.push(size_label(bytes));
                            }
                            let is_video = enclosure
                                .mime
                                .as_deref()
                                .is_some_and(|mime| mime.starts_with("video/"));
                            if !is_video {
                                detail.extend(self.episode_detail(enclosure));
                            }
                            let downloaded = self.episode_downloaded(&enclosure.url);
                            let downloading = self.downloading.contains(&enclosure.url);
                            let download = enclosure.url.clone();
                            let feed_url = reader.feed_url.clone();
                            let badge = match artwork.clone() {
                                Some(image) => div()
                                    .flex_none()
                                    .size(px(48.0))
                                    .rounded(px(palette.radii.control))
                                    .overflow_hidden()
                                    .child(
                                        img(ImageSource::Render(image))
                                            .size_full()
                                            .object_fit(ObjectFit::Cover),
                                    ),
                                None => div()
                                    .flex_none()
                                    .size(px(48.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        icon(if is_video { Icon::Video } else { Icon::Audio })
                                            .text_color(style::color(palette.colors.accent)),
                                    ),
                            };
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .p_3()
                                .rounded(px(palette.radii.card))
                                .border_1()
                                .border_color(style::color(palette.colors.border_soft))
                                .child(badge)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(style::text(
                                            if is_video { "Video" } else { "Episode" },
                                            TextRole::EventTitle,
                                            cx,
                                        ))
                                        .child(style::text(
                                            detail.join(" · "),
                                            TextRole::ReadingMeta,
                                            cx,
                                        )),
                                )
                                .map(|card| {
                                    if !is_video {
                                        let actions = self.episode_actions(index, enclosure, cx);
                                        return card.child(actions).when(downloaded, |card| {
                                            card.child(
                                                self.icon_button(
                                                    ("enclosure-save", index),
                                                    Icon::Download,
                                                    "Save a copy…",
                                                    cx,
                                                )
                                                .tooltip(tip("Save a copy…"))
                                                .on_press(cx.listener(move |this, _, _, cx| {
                                                    this.download_enclosure(
                                                        &feed_url, &download, cx,
                                                    )
                                                })),
                                            )
                                        });
                                    }
                                    // Video plays in the system's player (R8.1).
                                    card.child(
                                        self.button(("enclosure-play", index), "Play", true, cx)
                                            .on_press(move |_, _, cx| cx.open_url(&url)),
                                    )
                                    .child(
                                        self.button(
                                            ("enclosure-download", index),
                                            if downloading {
                                                "Downloading…"
                                            } else {
                                                "Download"
                                            },
                                            false,
                                            cx,
                                        )
                                        .on_press(
                                            cx.listener(move |this, _, _, cx| {
                                                this.download_enclosure(&feed_url, &download, cx)
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    self.button(("enclosure-copy", index), "Copy link", false, cx)
                                        .on_press(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy.clone(),
                                            ));
                                            this.status = Some(tr("Link copied").into());
                                            cx.notify();
                                        })),
                                )
                        }),
                )
        });

        let paywall_note = reader.paywalled.then(|| {
            style::text(
                "This site keeps its articles behind a paywall, so Snail shows the feed's summary. Open it in your browser to read it with your subscription.",
                TextRole::ReadingMeta,
                cx,
            )
        });
        let headline_only = reader.headline_only() && !reader.paywalled;
        let full_note = match reader.full {
            FullStatus::Teaser if !reader.paywalled => Some(
                "The site shows only an excerpt of this article, so Snail shows the feed's version. Open it in your browser to read it all.",
            ),
            FullStatus::Blocked => Some(
                "The article's link points at a private network address, so Snail didn't load it.",
            ),
            FullStatus::Failed => {
                Some("Snail couldn't load the full article. Try again, or open it in your browser.")
            }
            FullStatus::Ready if reader.showing_full => Some("Full article from the site."),
            _ => None,
        };

        // A newsletter keeps the layout it came with; an article may be held to a readable line.
        let widest = crate::settings::feeds(cx)
            .article_width
            .units()
            .filter(|_| reader.mail_message_id.is_none())
            .map(style::message_px);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.canvas))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px_6()
                    .py_5()
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_hairline))
                    .child(style::wrapping_text(
                        row.title.clone().unwrap_or_else(|| tr("(untitled)").into()),
                        TextRole::ReadingSubject,
                        cx,
                    ))
                    .child(style::text(meta.join(" · "), TextRole::ReadingMeta, cx))
                    .when(row.updated_after_read, |this| {
                        this.child(style::text(
                            "Updated since you read it",
                            TextRole::MailboxPill,
                            cx,
                        ))
                    })
                    .child(actions),
            )
            .child(
                div()
                    .id("feed-reader-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.reader_scroll)
                    .px_6()
                    .py_5()
                    .child(
                        canvas(
                            move |bounds, _window, cx| {
                                weak.update(cx, |this, cx| {
                                    this.note_width(style::message_units(bounds.size.width), cx)
                                })
                                .ok();
                            },
                            |_, _, _, _| {},
                        )
                        .w_full()
                        .when_some(widest, |this, widest| this.max_w(widest))
                        .h(px(0.0)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .when_some(widest, |this, widest| this.max_w(widest))
                            .when_some(enclosures, |this, enclosures| this.child(enclosures))
                            .when_some(paywall_note, |this, note| this.child(note))
                            .when_some(full_note, |this, note| {
                                this.child(style::text(note, TextRole::ReadingMeta, cx))
                            })
                            .when(headline_only, |this| {
                                this.child(style::text(
                                    "This feed sends only a headline. Open it in your browser to read it.",
                                    TextRole::ReadingMeta,
                                    cx,
                                ))
                            })
                            .when(!headline_only, |this| {
                                this.child(match &reader.view {
                                    Some(view) => crate::html_view::paint_themed(
                                        view,
                                        &reader.images,
                                        visible_top,
                                        view_height,
                                    )
                                    .into_any_element(),
                                    None if reader.too_slow.is_some() => {
                                        article_text(&reader.document().plain_text, cx)
                                    }
                                    None => div().into_any_element(),
                                })
                            }),
                    ),
            )
            .into_any_element()
    }

    fn sheet_frame(&self, title: &'static str, width: f32, cx: &mut Context<Self>) -> Div {
        let palette = style::palette(cx);
        div()
            .w(px(width))
            .max_h(px(620.0))
            .p_5()
            .flex()
            .flex_col()
            .gap_4()
            .rounded(px(palette.radii.modal))
            .border_1()
            .border_color(style::color(palette.colors.border_strong))
            .bg(style::color(palette.colors.card))
            .shadow_lg()
            .child(style::text(
                tr(title).to_string(),
                TextRole::ListHeaderTitle,
                cx,
            ))
    }

    fn input_box(&self, input: &Entity<InputState>, cx: &App) -> Div {
        let palette = style::palette(cx);
        div()
            .h(px(34.0))
            .px_2()
            .flex()
            .items_center()
            .rounded(px(palette.radii.control))
            .border_1()
            .border_color(style::color(palette.colors.border))
            .bg(style::color(palette.colors.canvas))
            .child(
                div()
                    .flex_1()
                    .child(reach::field(input).with(|input| input.appearance(false))),
            )
    }

    fn add_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let add = self.add.as_ref()?;
        let palette = style::palette(cx);
        let directory = FeedsModel::directory();
        let topic = directory.topics.get(add.topic);
        let state: AnyElement =
            match &add.state {
                AddState::Idle => div().into_any_element(),
                AddState::Searching => {
                    style::text("Looking for feeds…", TextRole::ReadingMeta, cx).into_any_element()
                }
                AddState::Error(error) => div()
                    .text_color(style::color(palette.colors.danger))
                    .child(style::text(error.clone(), TextRole::ReadingMeta, cx))
                    .into_any_element(),
                AddState::Choices(candidates) => div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(style::text(
                        "This site has several feeds. Pick one:",
                        TextRole::ReadingMeta,
                        cx,
                    ))
                    .children(candidates.iter().enumerate().map(|(index, candidate)| {
                        let url = candidate.url.clone();
                        div()
                            .id(("feed-choice", index))
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_col()
                            .rounded(px(palette.radii.button))
                            .cursor_pointer()
                            .hover(|this| this.bg(style::color(palette.colors.sunken)))
                            .on_press(cx.listener(move |this, _, _, cx| {
                                this.subscribe(url.clone(), None, cx)
                            }))
                            .child(style::text(
                                candidate
                                    .title
                                    .clone()
                                    .unwrap_or_else(|| candidate.url.clone()),
                                TextRole::SidebarItem,
                                cx,
                            ))
                            .child(style::text(
                                candidate.url.clone(),
                                TextRole::ListHeaderMeta,
                                cx,
                            ))
                    }))
                    .into_any_element(),
            };
        let folders = self.sources.folders.clone();
        let current_folder = add.folder.clone();
        let entries: Vec<DirectoryFeed> =
            topic.map(|topic| topic.feeds.clone()).unwrap_or_default();
        let subscribed: HashSet<String> = self
            .sources
            .feeds
            .iter()
            .map(|feed| feed.url.clone())
            .collect();

        let sheet = self
            .sheet_frame("Add feed", 620.0, cx)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().child(self.input_box(&add.input, cx)))
                    .child(
                        self.button("add-find", "Subscribe", true, cx)
                            .on_press(cx.listener(|this, _, _, cx| this.discover(cx))),
                    ),
            )
            .child(state)
            .when(!folders.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(style::text("Folder", TextRole::SectionLabel, cx))
                        .child(
                            self.chip("add-folder-none", "None", current_folder.is_none(), cx)
                                .on_press(cx.listener(|this, _, _, cx| {
                                    if let Some(add) = this.add.as_mut() {
                                        add.folder = None;
                                    }
                                    cx.notify();
                                })),
                        )
                        .children(folders.into_iter().map(|folder| {
                            let name = folder.name.clone();
                            self.chip(
                                ("add-folder", folder.id as u64),
                                folder.name.clone(),
                                current_folder.as_deref() == Some(folder.name.as_str()),
                                cx,
                            )
                            .on_press(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(add) = this.add.as_mut() {
                                        add.folder = Some(name.clone());
                                    }
                                    cx.notify();
                                },
                            ))
                        })),
                )
            })
            .child(
                div()
                    .h(px(1.0))
                    .bg(style::color(palette.colors.border_hairline)),
            )
            .child(style::text(
                "Or choose from popular feeds",
                TextRole::SectionLabel,
                cx,
            ))
            .child(div().flex().flex_wrap().gap_2().children(
                directory.topics.iter().enumerate().map(|(index, topic)| {
                    self.chip(
                        ("topic", index),
                        words::tr_known(&topic.name).into_owned(),
                        index == add.topic,
                        cx,
                    )
                    .on_press(cx.listener(move |this, _, _, cx| {
                        if let Some(add) = this.add.as_mut() {
                            add.topic = index;
                        }
                        cx.notify();
                    }))
                }),
            ))
            .child(
                div()
                    .id("directory-feeds")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .max_h(px(260.0))
                    .overflow_y_scroll()
                    .children(entries.into_iter().enumerate().map(|(index, feed)| {
                        let already = subscribed.contains(&feed.url);
                        let url = feed.url.clone();
                        let title = feed.title.clone();
                        let kind = match (feed.content.as_str(), feed.paywall) {
                            (_, true) => "Summaries · paywalled site",
                            ("full", _) => "Full articles",
                            _ => "Summaries",
                        };
                        div()
                            .id(("directory-feed", index))
                            .px_3()
                            .py_2()
                            .flex()
                            .items_center()
                            .gap_3()
                            .rounded(px(palette.radii.button))
                            .hover(|this| this.bg(style::color(palette.colors.sunken)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(style::text(
                                        feed.title.clone(),
                                        TextRole::SidebarItem,
                                        cx,
                                    ))
                                    .child(style::text(
                                        format!(
                                            "{} · {}",
                                            words::tr_known(&feed.description),
                                            tr(kind)
                                        ),
                                        TextRole::ListHeaderMeta,
                                        cx,
                                    )),
                            )
                            .child(if already {
                                style::text("Subscribed", TextRole::ListHeaderMeta, cx)
                                    .into_any_element()
                            } else {
                                self.button(("directory-add", index), "Add", false, cx)
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.subscribe(url.clone(), Some(title.clone()), cx)
                                    }))
                                    .into_any_element()
                            })
                    })),
            )
            .child(
                div().flex().justify_end().child(
                    self.button("add-close", "Done", false, cx)
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.cancel(window, cx);
                        })),
                ),
            );
        Some(self.overlay(sheet, cx))
    }

    fn settings_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sheet = self.settings.as_ref()?;
        let palette = style::palette(cx);
        let feed = &sheet.feed;
        let is_mail = feed.mail_list.is_some();
        let mut facts = Vec::new();
        if is_mail {
            facts.push(tr("A newsletter from your mail").to_string());
        }
        if feed.from_service {
            facts.push(tr("Synced with your feed service").to_string());
        }
        if let Some(at) = feed.last_success_at {
            facts.push(tr!("Last updated {when}", when = ago(at)));
        }
        if let Some(at) = feed.last_new_item_at {
            facts.push(tr!("Last new article {when}", when = ago(at)));
        }
        let problem = health(feed);
        let folder_choice = sheet.folder_id;
        let refresh_choice = sheet.refresh_minutes;
        let retention_choice = sheet.retention_days;
        let site = feed.site_url.clone();
        let feed_mutes: Vec<FeedMute> = self
            .mutes
            .iter()
            .filter(|mute| mute.feed_id == Some(feed.id))
            .cloned()
            .collect();
        let label = |text: &'static str, cx: &App| {
            div()
                .w(px(110.0))
                .flex_none()
                .child(style::text(text, TextRole::SettingsRowTitle, cx))
        };
        let frame = self
            .sheet_frame("Feed settings", 560.0, cx)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(
                        facts
                            .into_iter()
                            .map(|fact| style::text(fact, TextRole::ListHeaderMeta, cx)),
                    )
                    .when_some(problem, |this, problem| {
                        this.child(
                            div()
                                .text_color(style::color(palette.colors.danger))
                                .child(style::text(problem, TextRole::ReadingMeta, cx)),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(label("Name", cx))
                    .child(div().flex_1().child(self.input_box(&sheet.title, cx))),
            )
            // The service has the address of a feed it syncs, and decides when to check it.
            .when(!is_mail && !feed.from_service, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(label("Address", cx))
                        .child(div().flex_1().child(self.input_box(&sheet.address, cx))),
                )
            })
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_3()
                    .child(label("Folder", cx))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        self.chip(
                                            "settings-folder-none",
                                            "None",
                                            folder_choice.is_none(),
                                            cx,
                                        )
                                        .on_press(
                                            cx.listener(|this, _, _, cx| {
                                                if let Some(sheet) = this.settings.as_mut() {
                                                    sheet.folder_id = None;
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .children(self.sources.folders.iter().map(|folder| {
                                        let id = folder.id;
                                        self.chip(
                                            ("settings-folder", id as u64),
                                            folder.name.clone(),
                                            folder_choice == Some(id),
                                            cx,
                                        )
                                        .on_press(
                                            cx.listener(move |this, _, _, cx| {
                                                if let Some(sheet) = this.settings.as_mut() {
                                                    sheet.folder_id = Some(id);
                                                }
                                                cx.notify();
                                            }),
                                        )
                                    })),
                            )
                            .child(self.input_box(&sheet.new_folder, cx)),
                    ),
            )
            // Mail arrives with mail; there is nothing to check.
            .when(!is_mail && !feed.from_service, |this| {
                this.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(label("Check every", cx))
                    .child(
                        div().flex().flex_wrap().gap_2().children(
                            REFRESH_CHOICES
                                .iter()
                                .enumerate()
                                .map(|(index, (minutes, text))| {
                                    let minutes = *minutes;
                                    self.chip(
                                        ("settings-refresh", index),
                                        *text,
                                        refresh_choice == minutes,
                                        cx,
                                    )
                                    .on_press(cx.listener(
                                        move |this, _, _, cx| {
                                            if let Some(sheet) = this.settings.as_mut() {
                                                sheet.refresh_minutes = minutes;
                                            }
                                            cx.notify();
                                        },
                                    ))
                                }),
                        ),
                    ),
            )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(label("Keep read", cx))
                    .child(
                        div().flex().flex_wrap().gap_2().children(
                            RETENTION_CHOICES
                                .iter()
                                .enumerate()
                                .map(|(index, (days, text))| {
                                    let days = *days;
                                    self.chip(
                                        ("settings-retention", index),
                                        *text,
                                        retention_choice == days,
                                        cx,
                                    )
                                    .on_press(cx.listener(
                                        move |this, _, _, cx| {
                                            if let Some(sheet) = this.settings.as_mut() {
                                                sheet.retention_days = days;
                                            }
                                            cx.notify();
                                        },
                                    ))
                                }),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(label("Show", cx))
                    .child(
                        self.chip("settings-images", "Images", sheet.load_images, cx)
                            .on_press(cx.listener(|this, _, _, cx| {
                                if let Some(sheet) = this.settings.as_mut() {
                                    sheet.load_images = !sheet.load_images;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        self.chip("settings-oldest", "Oldest first", sheet.oldest_first, cx)
                            .on_press(cx.listener(|this, _, _, cx| {
                                if let Some(sheet) = this.settings.as_mut() {
                                    sheet.oldest_first = !sheet.oldest_first;
                                }
                                cx.notify();
                            })),
                    )
                    .when(is_mail, |this| {
                        this.child(
                            self.chip(
                                "settings-mail-archive",
                                "Archive from Inbox",
                                sheet.mail_archive,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| {
                                if let Some(sheet) = this.settings.as_mut() {
                                    sheet.mail_archive = !sheet.mail_archive;
                                }
                                cx.notify();
                            })),
                        )
                    })
                    .when(!sheet.paywalled && !is_mail, |this| {
                        this.child(
                            self.chip("settings-full", "Full articles", sheet.full_article, cx)
                                .on_press(cx.listener(|this, _, _, cx| {
                                    if let Some(sheet) = this.settings.as_mut() {
                                        sheet.full_article = !sheet.full_article;
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        self.chip("settings-notify", "Notifications", sheet.notify, cx)
                            .on_press(cx.listener(|this, _, _, cx| {
                                if let Some(sheet) = this.settings.as_mut() {
                                    sheet.notify = !sheet.notify;
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_3()
                    .child(label("Muted", cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .when(!feed_mutes.is_empty(), |this| {
                                this.child(div().flex().flex_wrap().gap_2().children(
                                    feed_mutes.into_iter().map(|mute| {
                                        let id = mute.id;
                                        let text = match mute.action {
                                            MuteAction::Hide => format!("{}  ×", mute.phrase),
                                            MuteAction::MarkRead => {
                                                tr!("{words} (mark read)  ×", words = mute.phrase)
                                            }
                                        };
                                        self.chip(("settings-mute", id as u64), text, false, cx)
                                            .on_press(cx.listener(move |this, _, _, cx| {
                                                this.change_mutes(None, Some(id), cx)
                                            }))
                                    }),
                                ))
                            })
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(self.input_box(&sheet.mute_input, cx)),
                                    )
                                    .child(self.button("settings-mute-hide", "Hide", false, cx).on_press(
                                        cx.listener(|this, _, window, cx| {
                                            this.add_feed_mute(MuteAction::Hide, window, cx)
                                        }),
                                    ))
                                    .child(
                                        self.button("settings-mute-read", "Mark read", false, cx)
                                            .on_press(cx.listener(|this, _, window, cx| {
                                                this.add_feed_mute(MuteAction::MarkRead, window, cx)
                                            })),
                                    ),
                            )
                            .child(style::text(
                                "Articles from this feed with the phrase in their title or text are hidden or arrive read. Phrases for every feed are in Settings → Feeds.",
                                TextRole::ListHeaderMeta,
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                self.button(
                                    "settings-unsubscribe",
                                    match (is_mail, sheet.confirm_unsubscribe) {
                                        (false, true) => "Confirm unsubscribe",
                                        (false, false) => "Unsubscribe",
                                        (true, true) => "Confirm remove",
                                        (true, false) => "Remove from Feeds",
                                    },
                                    false,
                                    cx,
                                )
                                .text_color(style::color(palette.colors.danger))
                                .on_press(cx.listener(
                                    |this, _, window, cx| {
                                        let confirm = this
                                            .settings
                                            .as_ref()
                                            .is_some_and(|sheet| sheet.confirm_unsubscribe);
                                        if confirm {
                                            this.unsubscribe(window, cx);
                                        } else if let Some(sheet) = this.settings.as_mut() {
                                            sheet.confirm_unsubscribe = true;
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .when_some(site, |this, site| {
                                this.child(
                                    self.button("settings-site", "Open site", false, cx)
                                        .on_press(move |_, _, cx| cx.open_url(&site)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                self.button("settings-cancel", "Cancel", false, cx)
                                    .on_press(cx.listener(|this, _, window, cx| {
                                        this.cancel(window, cx);
                                    })),
                            )
                            .child(self.button("settings-save", "Save", true, cx).on_press(
                                cx.listener(|this, _, window, cx| this.save_settings(window, cx)),
                            )),
                    ),
            );
        Some(self.overlay(frame, cx))
    }

    fn folder_sheet_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sheet = self.folder_sheet.as_ref()?;
        let palette = style::palette(cx);
        let id = sheet.id;
        let frame = self
            .sheet_frame("Folder", 460.0, cx)
            .child(self.input_box(&sheet.name, cx))
            .child(style::text(
                "Deleting a folder keeps its feeds; they move out of the folder.",
                TextRole::ReadingMeta,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                self.button(
                                    "folder-delete",
                                    if sheet.confirm_delete {
                                        "Confirm delete"
                                    } else {
                                        "Delete folder"
                                    },
                                    false,
                                    cx,
                                )
                                .text_color(style::color(palette.colors.danger))
                                .on_press(cx.listener(
                                    |this, _, window, cx| {
                                        let confirm = this
                                            .folder_sheet
                                            .as_ref()
                                            .is_some_and(|sheet| sheet.confirm_delete);
                                        if confirm {
                                            this.delete_folder(window, cx);
                                        } else if let Some(sheet) = this.folder_sheet.as_mut() {
                                            sheet.confirm_delete = true;
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                self.button("folder-export", "Export OPML…", false, cx)
                                    .on_press(cx.listener(move |this, _, _, cx| {
                                        this.export_opml(Some(id), cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(self.button("folder-cancel", "Cancel", false, cx).on_press(
                                cx.listener(|this, _, window, cx| {
                                    this.cancel(window, cx);
                                }),
                            ))
                            .child(self.button("folder-save", "Save", true, cx).on_press(
                                cx.listener(|this, _, window, cx| this.save_folder(window, cx)),
                            )),
                    ),
            );
        Some(self.overlay(frame, cx))
    }

    fn more_menu_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.more_menu {
            return None;
        }
        let palette = style::palette(cx);
        let entry = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px_3()
                .py_2()
                .rounded(px(palette.radii.button))
                .cursor_pointer()
                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                .child(style::text(label, TextRole::SidebarItem, cx))
        };
        Some(
            div()
                .absolute()
                .top(px(44.0))
                .left(px(palette.metrics.sidebar_w - 200.0))
                .w(px(220.0))
                .p_1()
                .flex()
                .flex_col()
                .rounded(px(palette.radii.modal))
                .border_1()
                .border_color(style::color(palette.colors.border_strong))
                .bg(style::color(palette.colors.card))
                .shadow_lg()
                .child(
                    entry("more-add", "Add feed…")
                        .on_press(cx.listener(|this, _, window, cx| this.open_add(window, cx))),
                )
                .child(entry("more-folder", "New folder").on_press(cx.listener(
                    |this, _, window, cx| {
                        this.more_menu = false;
                        let model = this.model.clone();
                        let existing: HashSet<String> = this
                            .sources
                            .folders
                            .iter()
                            .map(|folder| folder.name.to_lowercase())
                            .collect();
                        let name = (1..)
                            .map(|n| {
                                if n == 1 {
                                    tr("New folder").to_string()
                                } else {
                                    tr!("New folder {n}", n = n)
                                }
                            })
                            .find(|name| !existing.contains(&name.to_lowercase()))
                            .unwrap_or_else(|| tr("New folder").into());
                        let task = cx.background_executor().spawn_guarded(async move {
                            let created = model.create_folder(&name);
                            (created, name)
                        });
                        cx.spawn_in(window, async move |this, cx| {
                            let (created, name) = task.await;
                            this.update_in(cx, |this, window, cx| {
                                this.reload(cx);
                                if let Ok(id) = created {
                                    // Known before the reload lands, so the sheet can open now.
                                    this.sources.folders.push(FeedFolderRow { id, name });
                                    this.open_folder_sheet(id, window, cx);
                                }
                            })
                            .ok();
                        })
                        .detach();
                        cx.notify();
                    },
                )))
                .child(
                    entry("more-import", "Import OPML…")
                        .on_press(cx.listener(|this, _, window, cx| this.import_opml(window, cx))),
                )
                .child(
                    entry("more-export", "Export OPML…")
                        .on_press(cx.listener(|this, _, _, cx| this.export_opml(None, cx))),
                )
                .into_any_element(),
        )
    }

    fn overlay(&self, content: Div, cx: &mut Context<Self>) -> AnyElement {
        reach::dialog("feeds-overlay", "Feeds")
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000033))
            .on_click(cx.listener(|this, _, window, cx| {
                this.cancel(window, cx);
            }))
            .child(
                div()
                    .id("feeds-sheet")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(content),
            )
            .into_any_element()
    }

    fn undo_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let undo = self.undo.as_ref()?;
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
                        .px_4()
                        .py_2()
                        .flex()
                        .items_center()
                        .gap_4()
                        .rounded(px(palette.radii.modal))
                        .bg(style::color(palette.colors.ink))
                        .shadow_lg()
                        .child(
                            div()
                                .text_color(style::color(palette.colors.canvas))
                                .text_size(px(13.0))
                                .child(undo.label.clone()),
                        )
                        .child(
                            div()
                                .id("feeds-undo")
                                .cursor_pointer()
                                .text_color(style::color(palette.colors.accent_tint))
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .on_press(cx.listener(|this, _, _, cx| this.undo_mark_all(cx)))
                                .child(spoken("Undo")),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// An article's words alone, as Mail shows a plain message.
fn article_text(text: &str, cx: &App) -> AnyElement {
    crate::reach::article(crate::reach::paragraphs(text))
        .child(
            gpui_kit::component::text::TextView::html(
                "plain-article-body",
                snail_core::html::literal_plain_html(text),
            )
            .selectable(true)
            .scrollable(false)
            .font_family(style::family_name(snail_ui::text::Family::Serif, cx))
            .text_size(style::message_px(15.0))
            .line_height(style::message_px(25.5)),
        )
        .into_any_element()
}

fn site_picture(picture: Arc<RenderImage>) -> Img {
    img(ImageSource::Render(picture))
        .flex_none()
        .size(px(ICON_SIZE))
        .object_fit(ObjectFit::Contain)
}

fn article_row(
    palette: &snail_ui::theme::Theme,
    item: &FeedItemRow,
    selected: bool,
    thumb: Option<Arc<RenderImage>>,
    site_icon: Option<Arc<RenderImage>>,
    weak: WeakEntity<FeedsWorkspace>,
    cx: &App,
) -> AnyElement {
    let id = item.id;
    let single_line = snail_ui::preview::single_line;
    let unread = !item.read;
    let mut source = item.feed_title.clone();
    if let Some(author) = item.author.as_ref().filter(|author| !author.is_empty()) {
        source = format!("{source} · {author}");
    }
    div()
        .id(("feed-item", id as u64))
        .in_list(
            format!(
                "{}{}, {}",
                if unread { tr("Unread, ") } else { "" },
                single_line(item.title.as_deref().unwrap_or(tr("Untitled"))),
                single_line(&source)
            ),
            selected,
        )
        .relative()
        .w_full()
        .h(px(ROW_HEIGHT))
        .overflow_hidden()
        .flex()
        .gap_2()
        .px_4()
        .py_2()
        .border_b_1()
        .border_color(style::color(palette.colors.border_hairline))
        .when(selected, |this| {
            this.bg(style::color(palette.colors.accent_tint))
        })
        .when(!selected, |this| {
            this.hover(|this| this.bg(rgba(0x00000008)))
        })
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            weak.update(cx, |this, cx| this.select_item(id, cx)).ok();
        })
        .when(selected && !palette.panels, |this| {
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
                .mt(px(5.0))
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
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .children(site_icon.map(site_picture))
                                .child(
                                    style::text(single_line(&source), TextRole::RowTimestamp, cx)
                                        .min_w_0()
                                        .truncate(),
                                ),
                        )
                        .when(item.starred, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.0))
                                    .text_color(style::color(palette.colors.accent))
                                    .child("★"),
                            )
                        })
                        .when(item.has_enclosures, |this| {
                            this.child(
                                icon(Icon::Audio)
                                    .w(px(12.0))
                                    .h(px(12.0))
                                    .text_color(style::color(palette.colors.muted)),
                            )
                        })
                        .child(div().flex_none().child(style::text(
                            row_time(item.published),
                            TextRole::RowTimestamp,
                            cx,
                        ))),
                )
                .child(
                    style::text(
                        single_line(item.title.as_deref().unwrap_or(tr("(untitled)"))),
                        if unread {
                            TextRole::RowSubjectUnread
                        } else {
                            TextRole::RowSubjectRead
                        },
                        cx,
                    )
                    .line_clamp(2)
                    .text_ellipsis(),
                )
                .child(
                    style::text(
                        single_line(item.summary.as_deref().unwrap_or_default()),
                        TextRole::RowPreview,
                        cx,
                    )
                    .line_clamp(1)
                    .text_ellipsis(),
                ),
        )
        .when_some(thumb, |this, thumb| {
            this.child(
                div()
                    .flex_none()
                    .size(px(56.0))
                    .mt(px(2.0))
                    .rounded(px(palette.radii.control))
                    .overflow_hidden()
                    .child(
                        img(ImageSource::Render(thumb))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    ),
            )
        })
        .into_any_element()
}

impl Render for FeedsWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.layout_reader(window, cx);
        self.note_scrolled_past(cx);
        self.fetch_wanted_thumbs(cx);
        if let Some(undo) = &self.undo {
            let left = Duration::from_secs(6).saturating_sub(undo.at.elapsed());
            if left.is_zero() {
                self.undo = None;
            } else {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(left).await;
                    this.update(cx, |_this, cx| cx.notify()).ok();
                })
                .detach();
            }
        }
        let overlay = self
            .add_sheet(cx)
            .or_else(|| self.settings_sheet(cx))
            .or_else(|| self.folder_sheet_view(cx));
        let more = self.more_menu_view(cx);
        let undo = self.undo_view(cx);
        let player_bar = self.player_bar(cx);
        let palette = style::palette(cx);
        div()
            .id("feeds-workspace")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .id("feeds")
            .role(Role::Group)
            .aria_label(tr("Feeds"))
            .track_focus(&self.focus)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(palette.panels, |row| {
                        row.bg(style::color(palette.colors.chrome))
                    })
                    .child(self.sources_column(cx))
                    .child(
                        style::content_panel(palette)
                            .flex()
                            .child(self.article_list(cx))
                            .child(self.reader_pane(cx)),
                    ),
            )
            .when_some(player_bar, |this, bar| this.child(bar))
            .when_some(more, |this, more| this.child(more))
            .when_some(undo, |this, undo| this.child(undo))
            .when_some(overlay, |this, overlay| this.child(overlay))
    }
}

#[cfg(test)]
mod tests {
    use super::{FeedItemRow, Side, scrolled_past, unread_beside};
    use std::collections::HashSet;

    fn item(id: i64, read: bool) -> FeedItemRow {
        FeedItemRow {
            id,
            feed_id: 1,
            feed_title: "Feed".into(),
            title: None,
            author: None,
            link: None,
            published: 100 - id,
            summary: None,
            thumbnail_url: None,
            read,
            starred: false,
            updated_after_read: false,
            has_enclosures: false,
        }
    }

    #[test]
    fn scrolling_marks_what_passed_the_top_and_nothing_kept_unread() {
        let items = [
            item(1, false),
            item(2, true),
            item(3, false),
            item(4, false),
            item(5, false),
        ];
        let kept = HashSet::from([3]);
        let ids = |before, top| -> Vec<i64> {
            scrolled_past(&items, before, top, &kept)
                .iter()
                .map(|row| row.id)
                .collect()
        };
        assert_eq!(ids(0, 4), [1, 4]);
        assert_eq!(ids(3, 4), [4]);
        assert!(ids(4, 1).is_empty(), "scrolling back marks nothing");
        assert_eq!(ids(4, 90), [5]);
    }

    #[test]
    fn marking_beside_an_article_leaves_it_and_the_other_side_alone() {
        let list = [
            item(1, false),
            item(2, true),
            item(3, false),
            item(4, false),
        ];
        assert_eq!(unread_beside(&list, 2, Side::Above, None), [1]);
        assert_eq!(unread_beside(&list, 2, Side::Below, None), [4]);
        assert!(unread_beside(&list, 0, Side::Above, None).is_empty());
        assert!(unread_beside(&list, 3, Side::Below, None).is_empty());
    }

    #[test]
    fn marking_below_reaches_past_the_end_of_the_list() {
        let list = [item(1, false), item(2, false), item(3, false)];
        // An article that arrived since the list loaded sits above it, and is left alone.
        let all = [
            item(0, false),
            item(1, false),
            item(2, false),
            item(3, false),
            item(4, true),
            item(5, false),
        ];
        assert_eq!(unread_beside(&list, 1, Side::Below, Some(&all)), [3, 5]);
    }
}
