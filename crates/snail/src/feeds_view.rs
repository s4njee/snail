//! The Feeds workspace (backlog-rss M1): sources, article list and reader, in Mail's layout.
//!
//! Reads go through `FeedsModel` on the background executor and land here generation-guarded,
//! like the mail list. Nothing is fetched until the workspace is first opened (product decision
//! 6), so switching the experimental flag on contacts no site by itself.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_ui::commands::CommandId;
use snail_ui::text::TextRole;

use crate::feeds_model::{
    Article, Candidate, DirectoryFeed, Enclosure, FeedItemQuery, FeedItemRow, FeedRow, FeedScope,
    FeedSettings, FeedsModel, Sources, now_epoch,
};
use crate::icons::{Icon, icon};
use crate::style;

/// Items loaded into one list. Older ones are a search away.
const LIST_LIMIT: u32 = 2_000;
/// Height of one article row: feed line, title, two lines of summary.
const ROW_HEIGHT: f32 = 96.0;
/// The refresh loop never sleeps longer than this, so a new feed's schedule is picked up.
const MAX_SLEEP: u64 = 15 * 60;
const MIN_SLEEP: u64 = 30;
/// Thumbnails are decoded at this size (twice the drawn size, for HiDPI).
const THUMB_PX: u32 = 112;
/// Remote images fetched at once for an open article.
const IMAGE_WORKERS: usize = 4;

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
}

impl EventEmitter<FeedsEvent> for FeedsWorkspace {}

/// The open article.
struct Reader {
    id: i64,
    row: FeedItemRow,
    document: snail_core::html::SanitizedDocument,
    view: Option<crate::html_view::HtmlView>,
    images: crate::html_view::Images,
    enclosures: Vec<Enclosure>,
    paywalled: bool,
    load_images: bool,
    images_requested: bool,
    /// The feed sent no body at all.
    empty: bool,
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
    new_folder: Entity<InputState>,
    folder_id: Option<i64>,
    refresh_minutes: Option<u32>,
    load_images: bool,
    oldest_first: bool,
    retention_days: Option<i64>,
    confirm_unsubscribe: bool,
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
    thumbs: Arc<Mutex<HashMap<String, Thumb>>>,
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
                .placeholder("Search articles")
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
            thumbs: Arc::default(),
            wanted_thumbs: Arc::default(),
            _search_sub: search_sub,
            _loop: None,
            dev_open_article: false,
        }
    }

    /// The workspace was shown. The first time, subscribe to the defaults (R2.7), prune old items
    /// and start the refresh loop; every time, take focus so its shortcuts work.
    pub fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.add.is_none() && self.settings.is_none() && self.folder_sheet.is_none() {
            window.focus(&self.focus, cx);
        }
        if self.activated {
            return;
        }
        self.activated = true;
        let model = self.model.clone();
        let setup = cx.background_executor().spawn(async move {
            model.prune();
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
    /// the first article, so the workspace can be checked without input.
    pub fn dev_open(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(window, cx);
        match value {
            "add" => self.open_add(window, cx),
            "article" => self.dev_open_article = true,
            _ => {}
        }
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
        FeedItemQuery {
            scope,
            unread_only: false,
            oldest_first,
            terms: self.search.split_whitespace().map(str::to_string).collect(),
        }
    }

    /// Reload the sources and the list, keeping the open article.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.list_generation = self.list_generation.wrapping_add(1);
        let generation = self.list_generation;
        let model = self.model.clone();
        let query = self.query();
        let task = cx.background_executor().spawn(async move {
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
                this.items = Arc::new(items);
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
                    cx.notify();
                    this.model.clone()
                }) else {
                    return;
                };
                let (reports, wait) = cx
                    .background_executor()
                    .spawn(async move {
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
        let scope = match self.selected {
            Source::Feed(id) => Some(FeedScope::Feed(id)),
            Source::Folder(id) => Some(FeedScope::Folder(id)),
            _ => None,
        };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn(async move { model.refresh_now(scope) });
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
        self.last_refresh = Some(now_epoch());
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
        }
        cx.notify();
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
        let task = cx.background_executor().spawn(async move {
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
            let document = crate::html_view::prepare_document(&html.unwrap_or_else(|| {
                "<p>This feed sends only a headline. Open it in your browser to read it.</p>".into()
            }));
            Some((article, document, empty))
        });
        cx.spawn(async move |this, cx| {
            let Some((article, document, empty)) = task.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.open_reader(article, document, empty, cx);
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
        empty: bool,
        cx: &mut Context<Self>,
    ) {
        let Article { detail, paywalled } = article;
        let was_unread = !detail.row.read;
        let mut row = detail.row.clone();
        row.read = true;
        self.set_row(row.id, |item| item.read = true);
        if was_unread {
            self.adjust_unread(row.feed_id, -1, row.published);
        }
        self.reader_scroll.set_offset(point(px(0.0), px(0.0)));
        self.reader = Some(Reader {
            id: row.id,
            row,
            document,
            view: None,
            images: crate::html_view::Images::default(),
            enclosures: detail.enclosures,
            paywalled,
            load_images: detail.load_images,
            images_requested: false,
            empty,
        });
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
    fn adjust_unread(&mut self, feed_id: i64, delta: i64, published: i64) {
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
                self.status = Some("No more unread articles here".into());
                cx.notify();
            }
        }
    }

    fn toggle_read(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.cursor else { return };
        let Some(row) = self.items.iter().find(|item| item.id == id).cloned() else {
            return;
        };
        let read = !row.read;
        self.set_row(id, |item| item.read = read);
        if let Some(reader) = self.reader.as_mut().filter(|reader| reader.id == id) {
            reader.row.read = read;
        }
        self.adjust_unread(row.feed_id, if read { -1 } else { 1 }, row.published);
        let model = self.model.clone();
        cx.background_executor()
            .spawn(async move { model.set_read(&[id], read) })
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
            .spawn(async move { model.set_starred(id, starred) })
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
            self.status = Some("Link copied".into());
            cx.notify();
        }
    }

    fn email_article(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let title = reader
            .row
            .title
            .clone()
            .unwrap_or_else(|| "An article".into());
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
    fn mark_all_read(&mut self, older_than: Option<i64>, cx: &mut Context<Self>) {
        self.mark_menu = false;
        let scope = self.selected.scope();
        let before = older_than.map(|seconds| now_epoch() - seconds);
        let label = match older_than {
            Some(seconds) if seconds >= 7 * 86_400 => "older than a week",
            Some(_) => "older than a day",
            None => "",
        };
        let model = self.model.clone();
        let task = cx.background_executor().spawn(async move {
            let ids = model.unread_ids(scope, before);
            model.set_read(&ids, true);
            ids
        });
        let label = label.to_string();
        cx.spawn(async move |this, cx| {
            let ids = task.await;
            this.update(cx, |this, cx| {
                if ids.is_empty() {
                    this.status = Some("Nothing unread here".into());
                } else {
                    let noun = if ids.len() == 1 {
                        "article"
                    } else {
                        "articles"
                    };
                    let qualifier = if label.is_empty() {
                        String::new()
                    } else {
                        format!(" {label}")
                    };
                    this.undo = Some(UndoBar {
                        label: format!("Marked {} {noun}{qualifier} as read", ids.len()),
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
            .spawn(async move { model.set_read(&undo.ids, false) });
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
            CommandId::FeedsToggleRead => self.toggle_read(cx),
            CommandId::FeedsToggleStar => self.toggle_star(cx),
            CommandId::FeedsOpenInBrowser => self.open_in_browser(cx),
            CommandId::FeedsRefresh => self.refresh_now(cx),
            CommandId::FeedsMarkAllRead => self.mark_all_read(None, cx),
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
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Website or feed address, e.g. bbc.co.uk")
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
            .spawn(async move { model.discover(&text) });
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
                    Err(error) => add.state = AddState::Error(error.to_string()),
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
            .spawn(async move { model.subscribe(&url, title, folder) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(id) => {
                        this.add = None;
                        this.status = Some(format!("Subscribed to {label}"));
                        this.selected = Source::Feed(id);
                        this.list_loading = true;
                        this.reload(cx);
                    }
                    Err(error) => {
                        if let Some(add) = this.add.as_mut() {
                            add.state = AddState::Error(error.to_string());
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
            let mut state = InputState::new(window, cx).placeholder("Name");
            state.set_value(feed.title.clone(), window, cx);
            state
        });
        let new_folder = cx.new(|cx| InputState::new(window, cx).placeholder("New folder"));
        self.settings = Some(SettingsSheet {
            folder_id: feed.folder_id,
            refresh_minutes: feed.refresh_minutes,
            load_images: feed.load_images,
            oldest_first: feed.oldest_first,
            retention_days: feed.retention_days,
            confirm_unsubscribe: false,
            feed,
            title,
            new_folder,
        });
        cx.notify();
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.settings.take() else {
            return;
        };
        let title = sheet.title.read(cx).value().trim().to_string();
        let new_folder = sheet.new_folder.read(cx).value().trim().to_string();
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
        };
        let model = self.model.clone();
        let id = sheet.feed.id;
        let task = cx.background_executor().spawn(async move {
            let mut settings = settings;
            if !new_folder.is_empty() {
                settings.folder_id = model.create_folder(&new_folder).ok();
            }
            model.set_settings(id, &settings);
        });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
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
            .spawn(async move { model.unsubscribe(id) });
        self.status = Some(format!("Unsubscribed from {}", sheet.feed.title));
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.reload(cx)).ok();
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
            let mut state = InputState::new(window, cx).placeholder("Folder name");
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
        let task = cx.background_executor().spawn(async move {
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
            .spawn(async move { model.delete_folder(sheet.id) });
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
            .spawn(async move { model.move_to_folder(feed_id, folder_id) });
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
            .spawn(async move { model.dismiss_defaults_banner() })
            .detach();
        cx.notify();
    }

    fn remove_defaults(&mut self, cx: &mut Context<Self>) {
        self.defaults_banner = false;
        self.reader = None;
        self.cursor = None;
        let model = self.model.clone();
        let task = cx.background_executor().spawn(async move {
            model.dismiss_defaults_banner();
            model.remove_defaults()
        });
        cx.spawn(async move |this, cx| {
            let removed = task.await;
            this.update(cx, |this, cx| {
                this.status = Some(format!(
                    "Removed {removed} default feed{}",
                    if removed == 1 { "" } else { "s" }
                ));
                this.selected = Source::Today;
                this.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn import_opml(&mut self, cx: &mut Context<Self>) {
        self.more_menu = false;
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import subscriptions")
            .add_filter("OPML", &["opml", "xml"])
            .pick_file()
        else {
            return;
        };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn(async move { model.import_opml(&path) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.status = Some(match result {
                    Ok(report) => {
                        let mut text = format!("Imported {} feed(s)", report.added);
                        if report.already_subscribed > 0 {
                            text.push_str(&format!(", {} already here", report.already_subscribed));
                        }
                        if !report.skipped.is_empty() {
                            text.push_str(&format!(", skipped {}", report.skipped.join(", ")));
                        }
                        text
                    }
                    Err(error) => format!("Couldn't import: {error}"),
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
            .set_title("Export subscriptions")
            .set_file_name("Snail feeds.opml")
            .save_file()
        else {
            return;
        };
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn(async move { model.export_opml(&path, folder) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.status = Some(match result {
                    Ok(()) => "Subscriptions exported".into(),
                    Err(error) => format!("Couldn't export: {error}"),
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
            || reader
                .view
                .as_ref()
                .is_none_or(|view| snail_ui::layout::width_changed(view.width(), width));
        if needs {
            let selection = reader.view.as_ref().map(|view| view.selection());
            match crate::html_view::layout_document(
                &reader.document,
                width,
                window,
                &reader.images,
                selection,
                true,
                cx,
            ) {
                Ok(view) => reader.view = Some(view),
                Err(error) => log::warn!("feeds: could not lay out article: {error:?}"),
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
                    .document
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
                .spawn(async move {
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
            let task = cx.background_executor().spawn(async move {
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
fn thumbnail(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let small = decoded.thumbnail(THUMB_PX, THUMB_PX);
    let mut rgba = small.to_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// "3 min ago", "2 h ago", "Mar 4".
fn ago(epoch: i64) -> String {
    let seconds = (now_epoch() - epoch).max(0);
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86_400 => format!("{} h ago", seconds / 3600),
        _ => {
            use chrono::TimeZone;
            chrono::Local
                .timestamp_opt(epoch, 0)
                .single()
                .map(|at| at.format("%b %-d").to_string())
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
        at.format("%-I:%M %p").to_string()
    } else if (now - at).num_days() < 7 {
        at.format("%a").to_string()
    } else {
        at.format("%b %-d").to_string()
    }
}

fn reading_time(epoch: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|value| value.format("%a, %b %-d · %-I:%M %p").to_string())
        .unwrap_or_default()
}

fn duration_label(seconds: u64) -> String {
    let (hours, minutes) = (seconds / 3600, (seconds % 3600) / 60);
    if hours > 0 {
        format!("{hours} h {minutes} min")
    } else {
        format!("{} min", minutes.max(1))
    }
}

fn size_label(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

/// The feed's health in plain words (R3.5).
fn health(feed: &FeedRow) -> Option<String> {
    if feed.dead {
        return Some("The site says this feed is gone.".into());
    }
    if let Some(error) = &feed.last_error {
        return Some(error.clone());
    }
    if let Some(last) = feed.last_new_item_at.or(feed.last_success_at)
        && now_epoch() - last > 180 * 86_400
    {
        use chrono::TimeZone;
        let when = chrono::Local
            .timestamp_opt(last, 0)
            .single()
            .map(|at| at.format("%B %Y").to_string())
            .unwrap_or_default();
        return Some(format!("Not updated since {when}."));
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
        label: impl Into<SharedString>,
        selected: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        div()
            .id(id)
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
            .child(style::text(label.into(), TextRole::ButtonLabel, cx))
    }

    fn button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        filled: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let palette = style::palette(cx);
        let label: SharedString = label.into();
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

    fn icon_button(&self, id: impl Into<ElementId>, glyph: Icon, cx: &App) -> Stateful<Div> {
        let palette = style::palette(cx);
        div()
            .id(id)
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
        glyph: Icon,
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
            .on_click(cx.listener(move |this, _, _, cx| this.select_source(source, cx)))
            .child(icon(glyph).text_color(style::color(if selected {
                palette.colors.accent
            } else {
                palette.colors.muted
            })))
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
            if troubled { Icon::Bell } else { Icon::List },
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
            self.icon_button(("feed-settings", feed_id as u64), Icon::Overflow, cx)
                .size(px(20.0))
                .when(!selected, |this| {
                    this.invisible()
                        .group_hover("feed-row", |this| this.visible())
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_settings(feed_id, window, cx);
                })),
        )
        .when(troubled, |this| {
            this.text_color(style::color(palette.colors.danger))
        })
        .into_any_element()
    }

    fn sources_column(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = style::palette(cx);
        let counts = self.sources.counts;
        let mut column = div()
            .id("feeds-sources")
            .flex()
            .flex_col()
            .gap(px(2.0))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pb_2()
            .child(self.source_row(
                "feeds-today",
                Source::Today,
                Icon::Clock,
                "Today".into(),
                counts.today,
                false,
                cx,
            ))
            .child(self.source_row(
                "feeds-unread",
                Source::AllUnread,
                Icon::Inbox,
                "All Unread".into(),
                counts.unread,
                false,
                cx,
            ))
            .child(self.source_row(
                "feeds-starred",
                Source::Starred,
                Icon::Bell,
                "Starred".into(),
                counts.starred,
                false,
                cx,
            ))
            .child(div().h(px(10.0)));

        for folder in &self.sources.folders {
            let folder_id = folder.id;
            let collapsed = self.collapsed.contains(&folder_id);
            let feeds: Vec<&FeedRow> = self
                .sources
                .feeds
                .iter()
                .filter(|feed| feed.folder_id == Some(folder_id))
                .collect();
            let unread: i64 = feeds.iter().map(|feed| feed.unread).sum();
            let selected = self.selected == Source::Folder(folder_id);
            column = column.child(
                self.source_row(
                    ("folder-source", folder_id as u64),
                    Source::Folder(folder_id),
                    if collapsed {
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
                    self.icon_button(("folder-toggle", folder_id as u64), Icon::List, cx)
                        .size(px(20.0))
                        .invisible()
                        .group_hover("folder-row", |this| this.visible())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if !this.collapsed.remove(&folder_id) {
                                this.collapsed.insert(folder_id);
                            }
                            cx.notify();
                        })),
                )
                .child(
                    self.icon_button(("folder-settings", folder_id as u64), Icon::Overflow, cx)
                        .size(px(20.0))
                        .when(!selected, |this| {
                            this.invisible()
                                .group_hover("folder-row", |this| this.visible())
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_folder_sheet(folder_id, window, cx);
                        })),
                ),
            );
            if !collapsed {
                for feed in feeds {
                    column = column.child(self.feed_row(feed, true, cx));
                }
            }
        }
        let loose: Vec<&FeedRow> = self
            .sources
            .feeds
            .iter()
            .filter(|feed| feed.folder_id.is_none())
            .collect();
        let mut loose_area = div()
            .id("feeds-no-folder")
            .flex()
            .flex_col()
            .gap(px(2.0))
            .min_h(px(32.0))
            .rounded(px(palette.radii.button))
            .drag_over::<DraggedFeed>(|this, _, _, cx| {
                let palette = style::palette(cx);
                this.bg(style::color(palette.colors.accent_tint))
            })
            .on_drop(cx.listener(|this, dragged: &DraggedFeed, _, cx| {
                this.move_feed(dragged.id, None, cx);
            }));
        // The column header already says "Feeds": label this area only when it sits under
        // folders, and while a feed is dragged with nowhere loose yet, say what dropping does.
        let label = if loose.is_empty() {
            cx.has_active_drag()
                .then_some("Drop here to take it out of its folder")
        } else {
            (!self.sources.folders.is_empty()).then_some("Other feeds")
        };
        if let Some(label) = label {
            loose_area = loose_area.child(div().px_2().pt_2().child(style::text(
                label,
                TextRole::SectionLabel,
                cx,
            )));
        }
        for feed in loose {
            loose_area = loose_area.child(self.feed_row(feed, false, cx));
        }
        column = column.child(loose_area);

        let status = if self.refreshing {
            "Refreshing…".to_string()
        } else if let Some(status) = &self.status {
            status.clone()
        } else if let Some(at) = self.last_refresh {
            format!("Updated {}", ago(at))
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
            .border_color(style::color(palette.colors.border_soft))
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
                            .child(self.icon_button("feeds-add", Icon::Plus, cx).on_click(
                                cx.listener(|this, _, window, cx| this.open_add(window, cx)),
                            ))
                            .child(
                                self.icon_button("feeds-refresh", Icon::Repeat, cx)
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh_now(cx))),
                            )
                            .child(self.icon_button("feeds-more", Icon::Overflow, cx).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.more_menu = !this.more_menu;
                                    cx.notify();
                                }),
                            )),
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
                            format!(
                                "{failing} feed{} not updating",
                                if failing == 1 { "" } else { "s" }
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
            return "Search".into();
        }
        match self.selected {
            Source::Today => "Today".into(),
            Source::AllUnread => "All Unread".into(),
            Source::Starred => "Starred".into(),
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
            "loading…".to_string()
        } else if !self.search.is_empty() {
            format!("{} results", self.items.len())
        } else {
            format!("{unread} unread")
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
                        self.icon_button("feeds-mark-menu", Icon::Archive, cx)
                            .on_click(cx.listener(|this, _, _, cx| {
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
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.search_input).appearance(false)),
                    ),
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
                                .on_click(cx.listener(|this, _, _, cx| this.keep_defaults(cx))),
                        )
                        .child(
                            self.button("defaults-remove", "Remove all", false, cx)
                                .on_click(cx.listener(|this, _, _, cx| this.remove_defaults(cx))),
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
                    .on_click(cx.listener(move |this, _, _, cx| this.mark_all_read(older, cx)))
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
        let view_height: f32 = self.reader_scroll.bounds().size.height.into();
        let visible_top: f32 = (-self.reader_scroll.offset().y).into();
        let weak = cx.entity().downgrade();

        let actions = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .when(has_link, |this| {
                this.child(
                    self.button("article-open", "Open in browser", true, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.open_in_browser(cx))),
                )
                .child(
                    self.button("article-copy", "Copy link", false, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.copy_link(cx))),
                )
            })
            .child(
                self.button("article-email", "Email this article", false, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.email_article(cx))),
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
                .on_click(cx.listener(|this, _, _, cx| this.toggle_star(cx))),
            )
            .child(
                self.button(
                    "article-read",
                    if row.read { "Mark unread" } else { "Mark read" },
                    false,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_read(cx))),
            );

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
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .p_3()
                                .rounded(px(palette.radii.card))
                                .border_1()
                                .border_color(style::color(palette.colors.border_soft))
                                .child(
                                    icon(if is_video { Icon::Video } else { Icon::Audio })
                                        .text_color(style::color(palette.colors.accent)),
                                )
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
                                .child(
                                    self.button(("enclosure-play", index), "Play", true, cx)
                                        .on_click(move |_, _, cx| cx.open_url(&url)),
                                )
                                .child(
                                    self.button(("enclosure-copy", index), "Copy link", false, cx)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy.clone(),
                                            ));
                                            this.status = Some("Link copied".into());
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
        let headline_only = reader.empty && !reader.paywalled;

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
                        row.title.clone().unwrap_or_else(|| "(untitled)".into()),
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
                                    this.note_width(bounds.size.width.into(), cx)
                                })
                                .ok();
                            },
                            |_, _, _, _| {},
                        )
                        .w_full()
                        .h(px(0.0)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .when_some(enclosures, |this, enclosures| this.child(enclosures))
                            .when_some(paywall_note, |this, note| this.child(note))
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
                                    None => div().into_any_element(),
                                })
                            }),
                    ),
            )
            .into_any_element()
    }

    fn sheet_frame(&self, title: &str, width: f32, cx: &mut Context<Self>) -> Div {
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
                title.to_string(),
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
            .child(div().flex_1().child(Input::new(input).appearance(false)))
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
                            .on_click(cx.listener(move |this, _, _, cx| {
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
                            .on_click(cx.listener(|this, _, _, cx| this.discover(cx))),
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
                                .on_click(cx.listener(|this, _, _, cx| {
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
                            .on_click(cx.listener(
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
                    self.chip(("topic", index), topic.name.clone(), index == add.topic, cx)
                        .on_click(cx.listener(move |this, _, _, cx| {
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
                                        format!("{} · {kind}", feed.description),
                                        TextRole::ListHeaderMeta,
                                        cx,
                                    )),
                            )
                            .child(if already {
                                style::text("Subscribed", TextRole::ListHeaderMeta, cx)
                                    .into_any_element()
                            } else {
                                self.button(("directory-add", index), "Add", false, cx)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.subscribe(url.clone(), Some(title.clone()), cx)
                                    }))
                                    .into_any_element()
                            })
                    })),
            )
            .child(
                div().flex().justify_end().child(
                    self.button("add-close", "Done", false, cx)
                        .on_click(cx.listener(|this, _, window, cx| {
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
        let mut facts = vec![feed.url.clone()];
        if let Some(at) = feed.last_success_at {
            facts.push(format!("Last updated {}", ago(at)));
        }
        if let Some(at) = feed.last_new_item_at {
            facts.push(format!("Last new article {}", ago(at)));
        }
        let problem = health(feed);
        let folder_choice = sheet.folder_id;
        let refresh_choice = sheet.refresh_minutes;
        let retention_choice = sheet.retention_days;
        let site = feed.site_url.clone();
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
                                        .on_click(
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
                                        .on_click(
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
            .child(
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
                                    .on_click(cx.listener(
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
                                    .on_click(cx.listener(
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(sheet) = this.settings.as_mut() {
                                    sheet.load_images = !sheet.load_images;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        self.chip("settings-oldest", "Oldest first", sheet.oldest_first, cx)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(sheet) = this.settings.as_mut() {
                                    sheet.oldest_first = !sheet.oldest_first;
                                }
                                cx.notify();
                            })),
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
                                    if sheet.confirm_unsubscribe {
                                        "Confirm unsubscribe"
                                    } else {
                                        "Unsubscribe"
                                    },
                                    false,
                                    cx,
                                )
                                .text_color(style::color(palette.colors.danger))
                                .on_click(cx.listener(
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
                                        .on_click(move |_, _, cx| cx.open_url(&site)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                self.button("settings-cancel", "Cancel", false, cx)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel(window, cx);
                                    })),
                            )
                            .child(self.button("settings-save", "Save", true, cx).on_click(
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
                                .on_click(cx.listener(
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.export_opml(Some(id), cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(self.button("folder-cancel", "Cancel", false, cx).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.cancel(window, cx);
                                }),
                            ))
                            .child(self.button("folder-save", "Save", true, cx).on_click(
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
                        .on_click(cx.listener(|this, _, window, cx| this.open_add(window, cx))),
                )
                .child(entry("more-folder", "New folder").on_click(cx.listener(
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
                                    "New folder".to_string()
                                } else {
                                    format!("New folder {n}")
                                }
                            })
                            .find(|name| !existing.contains(&name.to_lowercase()))
                            .unwrap_or_else(|| "New folder".into());
                        let task = cx.background_executor().spawn(async move {
                            let created = model.create_folder(&name);
                            (created, name)
                        });
                        cx.spawn_in(window, async move |this, cx| {
                            let (created, name) = task.await;
                            this.update_in(cx, |this, window, cx| {
                                this.reload(cx);
                                if let Ok(id) = created {
                                    // Known before the reload lands, so the sheet can open now.
                                    this.sources
                                        .folders
                                        .push(crate::feeds_model::FeedFolderRow { id, name });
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
                        .on_click(cx.listener(|this, _, _, cx| this.import_opml(cx))),
                )
                .child(
                    entry("more-export", "Export OPML…")
                        .on_click(cx.listener(|this, _, _, cx| this.export_opml(None, cx))),
                )
                .into_any_element(),
        )
    }

    fn overlay(&self, content: Div, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("feeds-overlay")
            .absolute()
            .inset_0()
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
                                .on_click(cx.listener(|this, _, _, cx| this.undo_mark_all(cx)))
                                .child("Undo"),
                        ),
                )
                .into_any_element(),
        )
    }
}

fn article_row(
    palette: &snail_ui::theme::Theme,
    item: &FeedItemRow,
    selected: bool,
    thumb: Option<Arc<RenderImage>>,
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
        .when(selected, |this| {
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
                            div().flex_1().min_w_0().child(
                                style::text(single_line(&source), TextRole::RowTimestamp, cx)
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
                        single_line(item.title.as_deref().unwrap_or("(untitled)")),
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
        div()
            .id("feeds-workspace")
            .relative()
            .size_full()
            .flex()
            .track_focus(&self.focus)
            .child(self.sources_column(cx))
            .child(self.article_list(cx))
            .child(self.reader_pane(cx))
            .when_some(more, |this, more| this.child(more))
            .when_some(undo, |this, undo| this.child(undo))
            .when_some(overlay, |this, overlay| this.child(overlay))
    }
}
