//! Episodes in Feeds (backlog-rss R8.2, R8.3): the player bar along the bottom of the workspace,
//! and the Play / Download / Remove buttons on an episode in the reader.
//!
//! Audio plays in Snail from a managed download; Play downloads first when needed. Where an
//! episode stopped is saved every few seconds of playback and on pause, seek and close, so it
//! resumes there. Video still opens in the system's player.

use crate::crash::SpawnGuarded as _;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::tr;
use snail_ui::words::tr;
use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_ui::text::TextRole;

use super::{FeedsWorkspace, Thumb};
use crate::feeds_model::{DownloadProgress, Enclosure, Episode};
use crate::icons::{Icon, icon};
use crate::player::{self, Engine, Status};
use crate::{settings, style};

/// Seconds of playback between saves of where an episode stands.
const SAVE_EVERY: f64 = 10.0;
/// How often the bar and download progress update.
const POLL: Duration = Duration::from_millis(500);
/// This close to the end, an episode counts as played and starts again from the top.
const NEAR_END: f64 = 5.0;
const BACK_SECS: f64 = 15.0;
const FORWARD_SECS: f64 = 30.0;

/// The episode in the player bar.
pub(super) struct NowPlaying {
    url: String,
    item_id: i64,
    feed_url: String,
    title: String,
    feed_title: String,
    artwork: Option<String>,
    /// The feed's idea of the length, until the file gives its own.
    duration_hint: Option<f64>,
    /// Where to start once the file is here.
    start: f64,
    /// The engine load this episode is, once it has one.
    load: Option<u64>,
    status: Status,
    saved_position: f64,
    saved_finished: bool,
    /// Downloading (R8.3) before it can play.
    waiting: bool,
}

impl NowPlaying {
    fn position(&self) -> f64 {
        if self.load.is_some() {
            self.status.position
        } else {
            self.start
        }
    }

    fn duration(&self) -> Option<f64> {
        self.status.duration.or(self.duration_hint)
    }
}

/// Everything the workspace holds about episodes.
#[derive(Default)]
pub(super) struct Episodes {
    engine: Option<Engine>,
    now: Option<NowPlaying>,
    /// Downloads running, by enclosure URL.
    downloads: HashMap<String, Arc<DownloadProgress>>,
    /// What the store knows about the reader's episodes, by enclosure URL.
    known: HashMap<String, Episode>,
    polling: bool,
    /// Where the seek bar was painted, to turn a click into a position.
    seek_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Development (`SNAIL_OPEN_FEEDS=episode:<id>`): load the next episode opened, paused.
    pub(super) dev_load_paused: bool,
}

impl FeedsWorkspace {
    /// The reader opened an item with episodes: learn their downloads and where each stopped.
    pub(super) fn load_episodes(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else {
            return;
        };
        let urls: Vec<String> = reader.enclosures.iter().map(|e| e.url.clone()).collect();
        if urls.is_empty() {
            return;
        }
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            urls.into_iter()
                .filter_map(|url| model.episode(&url).map(|episode| (url, episode)))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let found = task.await;
            this.update(cx, |this, cx| {
                this.episodes.known.extend(found);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Development: the reader opened with `dev_load_paused` set, so load its first episode.
    pub(super) fn dev_load_episode(&mut self, cx: &mut Context<Self>) {
        if !self.episodes.dev_load_paused {
            return;
        }
        let Some(enclosure) = self
            .reader
            .as_ref()
            .and_then(|reader| reader.enclosures.first().cloned())
        else {
            return;
        };
        self.play_episode(&enclosure, cx);
    }

    /// Play on an episode: start it, or pause / resume it if it is the one in the bar.
    pub(super) fn play_episode(&mut self, enclosure: &Enclosure, cx: &mut Context<Self>) {
        if self
            .episodes
            .now
            .as_ref()
            .is_some_and(|now| now.url == enclosure.url)
        {
            self.toggle_playback(cx);
            return;
        }
        let Some(reader) = &self.reader else {
            return;
        };
        let (item_id, feed_url) = (reader.id, reader.feed_url.clone());
        let title = reader
            .row
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| tr("Episode").into());
        let (feed_title, artwork) = (reader.row.feed_title.clone(), reader.artwork.clone());
        self.close_player(cx);

        let known = self.episodes.known.get(&enclosure.url);
        let duration_hint = enclosure.duration_secs.map(|secs| secs as f64);
        let start = resume_at(known, duration_hint);
        let downloaded = known.is_some_and(|episode| episode.file_name.is_some());
        self.episodes.now = Some(NowPlaying {
            url: enclosure.url.clone(),
            item_id,
            feed_url: feed_url.clone(),
            title,
            feed_title,
            artwork,
            duration_hint,
            start,
            load: None,
            status: Status::default(),
            saved_position: start,
            saved_finished: false,
            waiting: !downloaded,
        });
        if downloaded {
            self.open_now_playing(cx);
        } else {
            self.download_episode(enclosure.url.clone(), item_id, feed_url, cx);
        }
        self.ensure_episode_poll(cx);
        cx.notify();
    }

    /// The episode in the bar is on disk: hand it to the engine.
    fn open_now_playing(&mut self, cx: &mut Context<Self>) {
        let Some(now) = &self.episodes.now else {
            return;
        };
        let (url, item_id, feed_url) = (now.url.clone(), now.item_id, now.feed_url.clone());
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded({
            let url = url.clone();
            async move { model.episode_file(&url) }
        });
        cx.spawn(async move |this, cx| {
            let path = task.await;
            this.update(cx, |this, cx| {
                if path.is_none() {
                    // Removed since (Settings, or the limit): fetch it again.
                    this.episodes.known.remove(&url);
                    if let Some(now) = this.episodes.now.as_mut().filter(|now| now.url == url) {
                        now.waiting = true;
                        this.download_episode(url, item_id, feed_url, cx);
                    }
                    return;
                }
                let speed = settings::feeds(cx).playback_speed();
                this.load_into_engine(&url, path, speed);
                this.ensure_episode_poll(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_into_engine(&mut self, url: &str, path: Option<PathBuf>, speed: f32) {
        let episodes = &mut self.episodes;
        let Some(now) = episodes.now.as_mut().filter(|now| now.url == url) else {
            return;
        };
        now.waiting = false;
        let Some(path) = path else {
            now.status.error = Some(tr("The download is missing. Play again to fetch it.").into());
            episodes.known.remove(url);
            return;
        };
        if episodes.engine.is_none() {
            match Engine::start() {
                Ok(engine) => episodes.engine = Some(engine),
                Err(error) => {
                    now.status.error = Some(tr!(
                        "Snail couldn't start its player: {error}",
                        error = error
                    ));
                    return;
                }
            }
        }
        if let Some(engine) = episodes.engine.as_mut() {
            let play = !std::mem::take(&mut episodes.dev_load_paused);
            engine.set_speed(speed);
            now.load = Some(engine.load(path, now.start, play));
            now.status.playing = play;
        }
    }

    /// Download an episode into Snail's episode folder (R8.3), showing progress.
    pub(super) fn download_episode(
        &mut self,
        url: String,
        item_id: i64,
        feed_url: String,
        cx: &mut Context<Self>,
    ) {
        if self.episodes.downloads.contains_key(&url) {
            return;
        }
        let progress = Arc::new(DownloadProgress::default());
        self.episodes
            .downloads
            .insert(url.clone(), progress.clone());
        let limit = settings::feeds(cx).episode_limit_bytes();
        let playing = self.episodes.now.as_ref().map(|now| now.url.clone());
        let model = self.model.clone();
        let task = cx.background_executor().spawn_guarded({
            let url = url.clone();
            async move {
                let result = model.download_episode(
                    Some(item_id),
                    &feed_url,
                    &url,
                    limit,
                    playing.as_deref(),
                    &progress,
                );
                let cancelled = progress.cancel.load(Ordering::Relaxed);
                (result, cancelled)
            }
        });
        cx.spawn(async move |this, cx| {
            let (result, cancelled) = task.await;
            this.update(cx, |this, cx| {
                this.episodes.downloads.remove(&url);
                let waiting = this
                    .episodes
                    .now
                    .as_ref()
                    .is_some_and(|now| now.url == url && now.waiting);
                match result {
                    Ok(path) => {
                        if waiting {
                            let speed = settings::feeds(cx).playback_speed();
                            this.load_into_engine(&url, Some(path), speed);
                        }
                    }
                    Err(_) if cancelled => {
                        if waiting {
                            this.episodes.now = None;
                        }
                    }
                    Err(error) => {
                        let message = tr!("Couldn't download the episode: {error}", error = error);
                        match this.episodes.now.as_mut().filter(|_| waiting) {
                            Some(now) => {
                                now.waiting = false;
                                now.status.error = Some(message);
                            }
                            None => this.status = Some(message),
                        }
                    }
                }
                // The limit may have removed other episodes.
                this.load_episodes(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        self.ensure_episode_poll(cx);
        cx.notify();
    }

    fn cancel_download(&mut self, url: &str, cx: &mut Context<Self>) {
        if let Some(progress) = self.episodes.downloads.get(url) {
            progress.cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    /// Delete an episode's download (R8.3). Stops it first if it is playing.
    fn remove_episode_download(&mut self, url: &str, cx: &mut Context<Self>) {
        if self.episodes.now.as_ref().is_some_and(|now| now.url == url) {
            self.close_player(cx);
        }
        if let Some(episode) = self.episodes.known.get_mut(url) {
            episode.file_name = None;
            episode.bytes = 0;
        }
        let model = self.model.clone();
        let url = url.to_string();
        cx.background_executor()
            .spawn_guarded(async move { model.remove_episode_download(&url) })
            .detach();
        self.status = Some(tr("Download removed").into());
        cx.notify();
    }

    pub(super) fn toggle_playback(&mut self, cx: &mut Context<Self>) {
        let (Some(engine), Some(now)) = (&self.episodes.engine, self.episodes.now.as_mut()) else {
            return;
        };
        if now.waiting || now.load.is_none() {
            return;
        }
        if now.status.playing {
            engine.pause();
            now.status.playing = false;
            self.save_episode_position(cx);
        } else {
            engine.play();
            now.status.playing = true;
            now.status.finished = false;
        }
        self.ensure_episode_poll(cx);
        cx.notify();
    }

    fn skip_episode(&mut self, seconds: f64, cx: &mut Context<Self>) {
        let Some(position) = self.episodes.now.as_ref().map(NowPlaying::position) else {
            return;
        };
        self.seek_episode(position + seconds, cx);
    }

    fn seek_episode(&mut self, seconds: f64, cx: &mut Context<Self>) {
        let (Some(engine), Some(now)) = (&self.episodes.engine, self.episodes.now.as_mut()) else {
            return;
        };
        if now.load.is_none() {
            return;
        }
        let seconds = match now.duration() {
            Some(duration) => seconds.clamp(0.0, duration),
            None => seconds.max(0.0),
        };
        engine.seek(seconds);
        now.status.position = seconds;
        now.status.finished = false;
        self.save_episode_position(cx);
        self.ensure_episode_poll(cx);
        cx.notify();
    }

    fn cycle_speed(&mut self, cx: &mut Context<Self>) {
        let mut feeds = settings::feeds(cx);
        let speed = player::next_speed(feeds.playback_speed());
        feeds.playback_speed_percent = (speed * 100.0).round() as u32;
        settings::set_feeds(feeds, cx);
        if let Some(engine) = &self.episodes.engine {
            engine.set_speed(speed);
        }
        cx.notify();
    }

    /// Stop and close the bar, keeping where the episode stopped.
    pub(super) fn close_player(&mut self, cx: &mut Context<Self>) {
        let waiting_on = self
            .episodes
            .now
            .as_ref()
            .filter(|now| now.waiting)
            .map(|now| now.url.clone());
        if let Some(url) = waiting_on {
            self.cancel_download(&url, cx);
        }
        self.save_episode_position(cx);
        if let Some(engine) = &self.episodes.engine {
            engine.stop();
        }
        self.episodes.now = None;
        cx.notify();
    }

    /// Write where the episode in the bar stands, if it has moved since the last save.
    fn save_episode_position(&mut self, cx: &mut Context<Self>) {
        let Some(now) = self.episodes.now.as_mut() else {
            return;
        };
        if now.load.is_none() || now.status.load != now.load.unwrap_or_default() {
            return;
        }
        let (position, finished) = (now.position(), now.status.finished);
        if (position - now.saved_position).abs() < 0.5 && finished == now.saved_finished {
            return;
        }
        now.saved_position = position;
        now.saved_finished = finished;
        let remove_played = settings::feeds(cx).remove_played;
        let duration = now.duration();
        let (url, item_id) = (now.url.clone(), now.item_id);
        if let Some(episode) = self.episodes.known.get_mut(&url) {
            episode.position_secs = position;
            episode.finished = finished;
            if finished && remove_played {
                episode.file_name = None;
            }
        }
        let model = self.model.clone();
        cx.background_executor()
            .spawn_guarded(async move {
                model.save_episode_position(
                    &url,
                    Some(item_id),
                    position,
                    duration,
                    finished,
                    remove_played,
                );
            })
            .detach();
    }

    fn ensure_episode_poll(&mut self, cx: &mut Context<Self>) {
        if self.episodes.polling {
            return;
        }
        self.episodes.polling = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let more = this
                    .update(cx, |this, cx| this.poll_episodes(cx))
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    /// One tick: read the engine, save the position now and then. `false`: nothing to watch.
    fn poll_episodes(&mut self, cx: &mut Context<Self>) -> bool {
        let mut active = !self.episodes.downloads.is_empty();
        let mut save = false;
        if let Some(now) = self.episodes.now.as_mut() {
            match (&self.episodes.engine, now.load) {
                (Some(engine), Some(load)) => {
                    let status = engine.status();
                    if status.load == load {
                        let was_playing = now.status.playing;
                        now.status = status;
                        save = (now.status.position - now.saved_position).abs() >= SAVE_EVERY
                            || (was_playing && !now.status.playing)
                            || (now.status.finished && !now.saved_finished);
                        active |= now.status.playing;
                    } else {
                        // The engine has not taken the load yet.
                        active = true;
                    }
                }
                _ => active |= now.waiting,
            }
        }
        if save {
            self.save_episode_position(cx);
        }
        if !active {
            self.episodes.polling = false;
        }
        cx.notify();
        active
    }

    // ----- rendering ------------------------------------------------------------------------

    /// More words for an episode's card: downloaded, how much is left, or played.
    pub(super) fn episode_detail(&self, enclosure: &Enclosure) -> Vec<String> {
        let mut detail = Vec::new();
        if let Some(progress) = self.episodes.downloads.get(&enclosure.url) {
            detail.push(download_label(progress));
            return detail;
        }
        let Some(episode) = self.episodes.known.get(&enclosure.url) else {
            return detail;
        };
        let duration = episode
            .duration_secs
            .or(enclosure.duration_secs.map(|secs| secs as f64));
        if episode.finished {
            detail.push(tr("Played").into());
        } else if episode.position_secs >= 1.0 {
            match duration {
                Some(duration) if duration > episode.position_secs => detail.push(tr!(
                    "{time} left",
                    time = super::duration_label((duration - episode.position_secs) as u64)
                )),
                _ => detail.push(tr!(
                    "Stopped at {time}",
                    time = clock(episode.position_secs)
                )),
            }
        }
        if episode.file_name.is_some() {
            detail.push(tr("Downloaded").into());
        }
        detail
    }

    pub(super) fn episode_downloaded(&self, url: &str) -> bool {
        self.episodes
            .known
            .get(url)
            .is_some_and(|episode| episode.file_name.is_some())
    }

    /// The buttons on an audio episode's card.
    pub(super) fn episode_actions(
        &self,
        index: usize,
        enclosure: &Enclosure,
        cx: &mut Context<Self>,
    ) -> Div {
        let url = enclosure.url.clone();
        let current = self
            .episodes
            .now
            .as_ref()
            .filter(|now| now.url == enclosure.url);
        let known = self.episodes.known.get(&enclosure.url);
        let downloaded = known.is_some_and(|episode| episode.file_name.is_some());
        let play_label = match (current, known) {
            (Some(now), _) if now.status.playing || now.waiting => "Pause",
            (Some(now), _) if now.position() >= 1.0 && !now.status.finished => "Resume",
            (Some(_), _) => "Play",
            (None, Some(episode)) if !episode.finished && episode.position_secs >= 1.0 => "Resume",
            _ => "Play",
        };
        let play = {
            let enclosure = enclosure.clone();
            self.button(("enclosure-play", index), play_label, true, cx)
                .on_press(cx.listener(move |this, _, _, cx| this.play_episode(&enclosure, cx)))
        };
        let download = match self.episodes.downloads.get(&url) {
            Some(_) => self
                .button(("enclosure-download", index), "Cancel download", false, cx)
                .on_press(cx.listener({
                    let url = url.clone();
                    move |this, _, _, cx| this.cancel_download(&url, cx)
                })),
            None if downloaded => self
                .button(("enclosure-download", index), "Remove download", false, cx)
                .on_press(cx.listener({
                    let url = url.clone();
                    move |this, _, _, cx| this.remove_episode_download(&url, cx)
                })),
            None => self
                .button(("enclosure-download", index), "Download", false, cx)
                .on_press(cx.listener({
                    let url = url.clone();
                    move |this, _, _, cx| {
                        let Some(reader) = &this.reader else {
                            return;
                        };
                        let (item_id, feed_url) = (reader.id, reader.feed_url.clone());
                        this.download_episode(url.clone(), item_id, feed_url, cx);
                    }
                })),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(play)
            .child(download)
    }

    /// The bar along the bottom while an episode is open (R8.2).
    pub(super) fn player_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let now = self.episodes.now.as_ref()?;
        let palette = style::palette(cx);
        let artwork = now.artwork.as_ref().and_then(|url| {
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
        let badge = div()
            .flex_none()
            .size(px(40.0))
            .rounded(px(palette.radii.control))
            .overflow_hidden()
            .bg(style::color(palette.colors.sunken))
            .flex()
            .items_center()
            .justify_center()
            .child(match artwork {
                Some(image) => img(ImageSource::Render(image))
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element(),
                None => icon(Icon::Audio)
                    .text_color(style::color(palette.colors.accent))
                    .into_any_element(),
            });
        let titles = div()
            .flex_none()
            .w(px(240.0))
            .min_w_0()
            .flex()
            .flex_col()
            .child(style::text(now.title.clone(), TextRole::RowSubjectRead, cx).truncate())
            .child(style::text(now.feed_title.clone(), TextRole::ReadingMeta, cx).truncate());

        let position = now.position();
        let duration = now.duration();
        let download = self.episodes.downloads.get(&now.url);
        let fraction = match (download, duration) {
            (Some(progress), _) => download_fraction(progress),
            (None, Some(duration)) if duration > 0.0 => (position / duration) as f32,
            _ => 0.0,
        }
        .clamp(0.0, 1.0);
        let ready = now.load.is_some() && now.status.error.is_none();
        let (left, right) = match (&now.status.error, download) {
            (Some(_), _) => (String::new(), String::new()),
            (None, Some(progress)) => (download_label(progress), String::new()),
            (None, None) if now.waiting || !ready => (tr("Loading…").into(), String::new()),
            (None, None) => (
                clock(position),
                duration.map_or_else(String::new, |duration| {
                    format!("−{}", clock((duration - position).max(0.0)))
                }),
            ),
        };

        let seek_bounds = self.episodes.seek_bounds.clone();
        let seek_click = seek_bounds.clone();
        let track = div()
            .relative()
            .w_full()
            .h(px(4.0))
            .rounded_full()
            .bg(style::color(palette.colors.border_soft))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .h_full()
                    .w(relative(fraction))
                    .rounded_full()
                    .bg(style::color(if download.is_some() {
                        palette.colors.muted
                    } else {
                        palette.colors.accent
                    })),
            );
        let seek = div()
            .id("episode-seek")
            .relative()
            .flex_1()
            .min_w(px(80.0))
            .h(px(24.0))
            .flex()
            .items_center()
            .when(ready, |this| this.cursor_pointer())
            .child(track)
            .child(
                canvas(
                    move |bounds, _window, _cx| seek_bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when(ready, |this| {
                this.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        let Some(bounds) = seek_click.get() else {
                            return;
                        };
                        let Some(duration) =
                            this.episodes.now.as_ref().and_then(NowPlaying::duration)
                        else {
                            return;
                        };
                        let width = f32::from(bounds.size.width).max(1.0);
                        let at =
                            (f32::from(event.position.x - bounds.origin.x) / width).clamp(0.0, 1.0);
                        this.seek_episode(duration * f64::from(at), cx);
                    }),
                )
            });

        let playing = now.status.playing && !now.status.finished;
        let time = |text: String, cx: &App| {
            div()
                .flex_none()
                .min_w(px(52.0))
                .flex()
                .justify_center()
                .child(style::text(text, TextRole::RowTimestamp, cx))
        };
        let middle = match &now.status.error {
            Some(error) => div()
                .flex_1()
                .min_w_0()
                .child(style::text(error.clone(), TextRole::ReadingMeta, cx).truncate())
                .into_any_element(),
            None => div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(time(left, cx))
                .child(seek)
                .child(time(right, cx))
                .into_any_element(),
        };
        let speed = settings::feeds(cx).playback_speed();
        Some(
            div()
                .id("episode-bar")
                .flex_none()
                .h(px(60.0))
                .px_4()
                .flex()
                .items_center()
                .gap_3()
                .border_t_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.chrome))
                .child(badge)
                .child(titles)
                .child(
                    self.icon_button("episode-back", Icon::SkipBack, "Skip back", cx)
                        .tooltip(tip("Back 15 seconds"))
                        .on_press(cx.listener(|this, _, _, cx| this.skip_episode(-BACK_SECS, cx))),
                )
                .child(
                    div()
                        .id("episode-play")
                        .named(if playing { "Pause" } else { "Play" })
                        .flex_none()
                        .size(px(36.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .bg(style::color(palette.colors.accent_fill))
                        .hover(|this| this.bg(style::color(palette.colors.accent_fill_hover)))
                        .child(
                            icon(if playing { Icon::Pause } else { Icon::Play })
                                .text_color(style::color(palette.colors.on_accent)),
                        )
                        .tooltip(tip(if playing { "Pause" } else { "Play" }))
                        .on_press(cx.listener(|this, _, _, cx| this.toggle_playback(cx))),
                )
                .child(
                    self.icon_button("episode-forward", Icon::SkipForward, "Skip forward", cx)
                        .tooltip(tip("Forward 30 seconds"))
                        .on_press(
                            cx.listener(|this, _, _, cx| this.skip_episode(FORWARD_SECS, cx)),
                        ),
                )
                .child(middle)
                .child(
                    self.button("episode-speed", player::speed_label(speed), false, cx)
                        .tooltip(tip("Playback speed"))
                        .on_press(cx.listener(|this, _, _, cx| this.cycle_speed(cx))),
                )
                .child(
                    self.icon_button("episode-close", Icon::Close, "Close player", cx)
                        .tooltip(tip("Close the player"))
                        .on_press(cx.listener(|this, _, _, cx| this.close_player(cx))),
                )
                .into_any_element(),
        )
    }
}

/// A plain-text tooltip.
pub(super) fn tip(text: &'static str) -> impl Fn(&mut Window, &mut App) -> AnyView {
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tr(text)).build(window, cx)
}

/// Where an episode picks up: where it stopped, unless it was played or nearly so.
fn resume_at(known: Option<&Episode>, duration_hint: Option<f64>) -> f64 {
    let Some(episode) = known.filter(|episode| !episode.finished) else {
        return 0.0;
    };
    let position = episode.position_secs.max(0.0);
    match episode.duration_secs.or(duration_hint) {
        Some(duration) if position > duration - NEAR_END => 0.0,
        _ => position,
    }
}

fn download_fraction(progress: &DownloadProgress) -> f32 {
    let total = progress.total.load(Ordering::Relaxed);
    if total == 0 {
        return 0.0;
    }
    progress.done.load(Ordering::Relaxed) as f32 / total as f32
}

/// "Downloading 42%", or the bytes so far when the server gave no length.
fn download_label(progress: &DownloadProgress) -> String {
    let (done, total) = (
        progress.done.load(Ordering::Relaxed),
        progress.total.load(Ordering::Relaxed),
    );
    if total > 0 {
        tr!(
            "Downloading {percent}%",
            percent = done * 100 / total.max(1)
        )
    } else {
        tr!("Downloading {size}", size = super::size_label(done))
    }
}

/// "4:05", "1:02:09".
fn clock(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::{Episode, clock, resume_at};

    #[test]
    fn clocks_read_like_a_player() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(245.6), "4:05");
        assert_eq!(clock(3729.0), "1:02:09");
    }

    #[test]
    fn an_episode_resumes_where_it_stopped_unless_it_was_played() {
        let mut episode = Episode {
            position_secs: 600.0,
            duration_secs: Some(1800.0),
            ..Episode::default()
        };
        assert_eq!(resume_at(Some(&episode), None), 600.0);
        episode.position_secs = 1797.0;
        assert_eq!(resume_at(Some(&episode), None), 0.0);
        episode.position_secs = 600.0;
        episode.finished = true;
        assert_eq!(resume_at(Some(&episode), None), 0.0);
        assert_eq!(resume_at(None, Some(100.0)), 0.0);
    }
}
