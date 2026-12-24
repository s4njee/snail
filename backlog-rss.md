# Snail — Feeds backlog

A full RSS and Atom reader as a fourth workspace, **Feeds**, next to Mail, Calendar and Settings.
Written 2026-12-04. Epics are numbered R1–R11 so they do not clash with `plan.md`'s E numbers or
`backlog-prod.md`'s D numbers.

## Summary

Feeds lets the user subscribe to sites, blogs, podcasts, YouTube channels and newsletters, read
them in the same reading pane as mail, and keep everything local and offline like the rest of
Snail. It works with no account at all. Later it can sync with a feed service (FreshRSS, Miniflux,
Feedbin, Inoreader) so reading state matches the user's phone.

"Full-featured" means matching what people expect from the dedicated readers they would otherwise
use: **NetNewsWire**, **Reeder**, **Feedbin**, **Inoreader**, and Thunderbird's built-in feeds.
That list sets the bar; the stories below say where Snail matches it and where it chooses not to.

## Why it belongs in Snail

- **It is the same job as mail.** Both are "things people publish to me, which I read, triage and
  keep." Snail already has the hard parts: a local store with full-text search, a sanitizing HTML
  renderer, per-sender remote-content control, a background scheduler with backoff, offline
  support, the command palette and keyboard model.
- **Newsletters sit between the two.** Many newsletters publish both an email and a feed. Snail can
  move a newsletter out of the Inbox and into Feeds (R9), which no mail client or feed reader does
  on its own.
- **It changes an earlier decision.** `backlog-prod.md` listed RSS under "Declined: not mail."
  This backlog reverses that (owner, 2026-12-04). The `plan.md` premise of fewer features still
  applies to *how* Feeds is built: no plugin system, no recommendation engine, no social features.

## Guardrails

- **Local first.** Subscriptions, articles and read state live in Snail's store. A sync service is
  optional and added later (R10).
- **Private by default.** Fetching a feed sends no cookies and no referrer, with an honest
  User-Agent. Article content is sanitized exactly as mail is: no scripts, no forms, no
  third-party iframes.
- **Behind a flag until R1–R5 are done.** `experimental.feeds` in Settings → Advanced, off by
  default, like E21. The workspace button, palette entries and keyboard shortcuts appear only
  when it is on. *(The flag came off with M2. Settings → Feeds → *Show Feeds* turns the
  workspace off.)*
- **Additive storage.** New tables in a schema migration. Nothing in the mail tables changes, so
  the branch rebases cleanly onto `main`.
- **No naming clash.** `crates/snail/src/rss.rs` already exists: it measures resident memory (RSS)
  for the dev overlay. The new module is `feeds`, everywhere.

## Product decisions (recommended defaults, for the owner to confirm)

1. **Parsing: use the `feed-rs` crate** (MIT/Apache-2.0). It reads RSS 0.9x/1.0/2.0, Atom 1.0
   and JSON Feed 1.1 into one model. Hand-rolling on `quick-xml` (already a dependency) is
   possible, but real-world feeds are messy, and `feed-rs` has years of fixes for that. Check its
   behaviour on entity expansion and huge documents before adopting it (R11.4).
2. **Remote images load by default in Feeds**, unlike Mail. A feed's images are usually its
   content, not tracking. Known tracking pixels are still removed, requests carry no cookies or
   referrer, and each feed has a switch to block images. A global switch blocks them everywhere.
3. **Read articles are kept for 30 days; starred and unread ones are kept until read or
   unstarred.** Configurable per feed.
4. **One sync service at a time** (R10). Local-only feeds keep working next to it.
5. **Podcasts: list episodes and hand playback to the system player first**; a built-in player is
   a later story. `gpui-pre-media` (already in the tree) is macOS screen-capture bindings, not a
   player.
6. **Feeds is never empty (owner requirement, 2026-12-04).** The first time Feeds opens, the user
   is already subscribed to a few well-known news feeds, BBC News and The New York Times among
   them, in a *News* folder (R2.7). Removing them is one click, and they are never re-added.
   Nothing is fetched until Feeds is opened, so turning the flag on does not contact BBC or NYT by
   itself.

## Layout

```
┌ Titlebar: Mail · Calendar · Feeds · Settings ──────────────── + Add feed  ⟳  Search ┐
│ ┌ Sources ───────────┐ ┌ Articles ───────────────────┐ ┌ Reader ─────────────────┐ │
│ │ Today          12  │ │ ● Ars Technica · 2h         │ │ Title                   │ │
│ │ All Unread    148  │ │   Headline of the article   │ │ Feed · Author · Date    │ │
│ │ Starred         9  │ │   First line of summary…    │ │ ─────────────────────── │ │
│ │ ▾ Tech             │ │ ○ The Verge · 3h            │ │ Article body (E6        │ │
│ │   Ars Technica  14 │ │   …                         │ │ renderer, sanitized)    │ │
│ │   The Verge      8 │ │                             │ │                         │ │
│ │ ▾ Newsletters      │ │                             │ │ [Open in browser]       │ │
│ │   (from Mail)    3 │ │                             │ │ [Full article] [★]      │ │
│ └────────────────────┘ └─────────────────────────────┘ └─────────────────────────┘ │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

The three panes reuse Mail's layout, widths, compact-mode rules and list virtualization, so Feeds
inherits the titlebar and theme work (E22) and the Linux menu fixes for free.

---

## R1 — Workspace and store · **M1**

- [x] **R1.1 — The Feeds workspace.** `WorkspaceMode::Feeds`, a titlebar button between Calendar
      and Settings, `Ctrl/Cmd+3` (Settings stays on `Ctrl/Cmd+,`), and its own key context
      (`Feeds`) so mail shortcuts do not fire there.
      *(Done; behind `experimental.feeds` (Settings → Feeds), `Ctrl/Cmd+3`, root key context `Global
      Feeds` with `CommandContext::Feeds`.)*
- [x] **R1.2 — Schema.** A migration adding `feed` (URL, site URL, title, icon, folder, fetch
      state: ETag, Last-Modified, next fetch time, error count, last error, HTTP status),
      `feed_folder`, `feed_item` (feed, stable id, title, author, link, published and updated
      times, summary, content hash, enclosure list, read, starred, fetched-at) and an FTS5 index
      over item title, author and text. Content bodies live in the existing content-addressed
      cache, like mail.
      *(Done; migration v12 also adds `feed_tombstone` for removed defaults, and stores the item's
      plain text for FTS.)*
- [x] **R1.3 — Item identity.** An item is keyed by the feed's `guid` / Atom `id` / JSON `id`.
      When a feed has none, fall back to the link, then to a hash of title and date. An updated
      item (same id, new content) replaces the body and stays read, unless it was edited after the
      user read it and the feed says so (`updated`), in which case it shows an "Updated" marker.
      *(Done; with no id the key is a SHA-256 of the link and title, never feed-rs's random UUID.
      The date is left out because feed-rs's ID hook does not see it.)*
- [x] **R1.4 — Built-in views.** *Today* (published in the last 24 hours), *All Unread* and
      *Starred*, with counts, at the top of the sources list. These are fixed views, not
      user-defined smart folders (see Declined).
      *(Done; Today is since local midnight rather than a rolling 24 hours, and every count is
      unread, like mail.)*
- [x] **R1.5 — Feeds model.** A `feeds_model` that views read through, like `mail_model`, so no
      view reaches the store (the architecture test in `store` enforces this).
      *(Done; `feeds_view.rs` is in the architecture test.)*

## R2 — Subscribe, discover and organize · **M1**

- [x] **R2.1 — Add a feed.** Paste or drop a URL. If it is a feed, subscribe. If it is a web page,
      discover its feeds from `<link rel="alternate">` tags, then common paths (`/feed`,
      `/rss.xml`, `/atom.xml`, `/index.xml`), and let the user pick when there are several.
      *(Done; pasting only — dropping a URL on the window is not wired yet.)*
- [x] **R2.2 — Site helpers.** Turn a YouTube channel or playlist URL, a subreddit, a Mastodon
      profile, a GitHub repository (releases, commits) or a Bluesky profile into its public feed
      URL, so "add this page" just works for them.
      *(Done; YouTube channels and playlists, subreddits and users, GitHub releases and commits,
      Mastodon and Bluesky profiles.)*
- [x] **R2.3 — OPML import and export.** Import with folders, skipping duplicates and reporting
      the ones that failed. Export everything, or one folder. This is how people move in from
      NetNewsWire, Reeder or Feedly.
      *(Done; nested folders are flattened into their outermost folder.)*
- [x] **R2.4 — Folders.** Create, rename and delete folders; drag feeds between them; one level of
      nesting, as NetNewsWire does.
      *(Done; drop a feed on a folder, or on the area under the folders to take it out.)*
- [x] **R2.5 — Feed settings.** Rename, change URL, folder, refresh interval, images on/off,
      full article on/off (R5), notifications on/off (R7), retention, and Unsubscribe.
      *(Done; a changed address is checked for a feed first, and the articles are kept.)*
- [x] **R2.6 — System integration.** Handle `feed:` and `feeds:` URLs and `.opml` files from the
      OS, so a browser's subscribe link opens the Add Feed sheet.
      *(Done; a link fills in the Add Feed sheet and a file asks before importing, so nothing is
      subscribed to without a click. Seen on Linux; the macOS and Windows registrations are only
      checked by `scripts/test-distribution.sh`.)*
- [x] **R2.7 — Default feeds.** On the first open of Feeds, subscribe to a starter set in a *News*
      folder:

      | Feed | URL (check before shipping) |
      |---|---|
      | BBC Top Stories | `https://feeds.bbci.co.uk/news/rss.xml` |
      | BBC World | `https://feeds.bbci.co.uk/news/world/rss.xml` |
      | NYT Home Page | `https://rss.nytimes.com/services/xml/rss/nyt/HomePage.xml` |
      | NYT World | `https://rss.nytimes.com/services/xml/rss/nyt/World.xml` |

      A one-time banner says "Snail added a few news feeds to get you started" with *Keep* and
      *Remove all*. Feeds the user removes are remembered and never come back, including after an
      app update that changes the list. The list is a bundled OPML file
      (`crates/snail/assets/feeds/defaults.opml`), so changing it needs no code. An OPML import
      before Feeds is first opened replaces it.
      *(Done; a name from the defaults, an OPML file or the directory is kept as the user's name, so
      a fetch never renames the feed. Importing before the first open cannot happen yet, since
      import lives inside Feeds; R2.6's `.opml` handling makes it possible.)*
- [x] **R2.8 — Feed directory.** *Add feed* also offers a short, bundled, curated list by topic
      (World news, Technology, Science, Business, Sport), including more BBC and NYT sections
      (Technology, Business, Science) and other well-known publishers with public feeds. The
      default set from R2.7 is the top of the *World news* topic. Each entry shows the
      publisher, a one-line description and whether it sends full articles or summaries.
      *(Done; 19 feeds in `crates/snail/assets/feeds/directory.json`, each marked full or summary
      and paywalled or not. NYT Sports was dropped because its feed is empty; The Guardian's sport
      feed replaces it.)*
- [ ] **R2.9 — Keep the defaults working.** An ignored-by-default test (`--ignored`, like
      `e21_bench`) fetches every feed in `defaults.opml` and the directory and fails if one is
      gone, redirects permanently or stops parsing, so a dead default is caught before release
      rather than by users. Ships with R11.1 fixture copies of the BBC and NYT feeds, so normal CI
      still never reaches the network.
      *(Partly: `cargo test -p snail-services --test feed_defaults -- --ignored` checks all 19 live
      (they passed on 2026-12-04), and offline tests check the files' shape. R11.1 has
      hand-written fixtures but no copies of the BBC and NYT feeds yet.)*

## R3 — Fetching and refresh · **M1**

- [x] **R3.1 — Polite fetching.** Conditional GET with `If-None-Match` and `If-Modified-Since`;
      gzip, deflate and brotli; at most 2 requests per host and 8 overall; a 30-second timeout;
      a 10 MB response cap. User-Agent: `Snail/<version> (+<project URL>)`.
      *(Done; User-Agent is `Snail/<version> (desktop feed reader)` until there is a public project
      URL. No cookies, no referrer.)*
- [x] **R3.2 — Status codes.** 301 and 308 update the stored URL; 302 and 307 do not. 304 counts
      as a successful fetch with nothing new. 410 Gone marks the feed dead and stops fetching.
      429 and 503 honour `Retry-After`. Other errors back off exponentially, up to a day.
      *(Done; error backoff starts at 5 minutes.)*
- [x] **R3.3 — Adaptive schedule.** Default every 30 minutes. Feeds that rarely change are checked
      less often (up to every 24 hours), and the feed's own hints are respected: RSS `ttl`,
      `skipHours` and `skipDays`, and `sy:updatePeriod`. Never more often than every 15 minutes.
      Feeds pause when offline and slow down on battery, like mail.
      *(Done: each feed's next fetch time is stored with the feed, so it survives restarts. A feed
      that can't be reached while the computer is offline stays due with no error counted; one
      probe answers for the whole pass, and feeds on the user's own network are still tried. On
      battery every interval doubles.)*
- [x] **R3.4 — Refresh now.** A refresh button and `R`, for one feed, a folder or everything, with
      progress in the sidebar footer, like mail sync.
      *(Done.)*
- [x] **R3.5 — Feed health.** Show the last successful fetch and the last error in plain words
      ("The site says this feed is gone", "Not updated since March"). Offer to unsubscribe from
      feeds that are gone, or silent for six months.
      *(Done; the feed sheet shows the health line next to Unsubscribe, and the sidebar footer
      counts failing feeds.)*
- [x] **R3.6 — Parsing robustness.** Relative URLs resolved against `xml:base` and the feed URL;
      HTML-escaped and CDATA content; missing or local-time dates (fall back to first-seen time,
      never "1970"); non-UTF-8 encodings; duplicate items within one fetch.
      *(Done; dates before 1995 are dropped and dates in the future are clamped to now, and only
      XML's own five entities are expanded.)*

## R4 — Article list and reader · **M1**

- [x] **R4.1 — Article list.** Feed name and icon, title, time, first line of the summary and a
      thumbnail when there is one. Unread dot, star. Sort newest first, with an oldest-first
      option per feed. The same `uniform_list` virtualization as mail, so 100,000 items scroll
      smoothly.
      *(Done: the icon comes from the site's page, then /favicon.ico, then the feed's own picture.
      It is kept in the cache by site, never asked for with pictures turned off, and never for
      newsletters. SVG icons are skipped. Scrolling at 100,000 items is measured under R11.3.)*
- [x] **R4.2 — Reader.** Title, feed, author, date and a link to the original, then the content
      through the E6 renderer: the same sanitizer, layout, web fonts and theme-aware text.
      Relative links and image URLs are resolved against the item link.
      *(Done; articles are recoloured to the theme like a reader mode (`HtmlView::adopt_colors`)
      rather than drawn on mail's white paper.)*
- [ ] **R4.3 — Reading controls.** Text size and width (shared with mail's reading settings),
      *Open in browser*, *Copy link*, *Share* (the system share sheet on macOS), and *Email this
      article* (opens Compose with the title, link and excerpt).
      *(Partly: text size follows the message text size, Settings → Feeds has the article width,
      and Open in browser, Copy link and Email this article are there. Left: Share, the macOS
      sheet, which needs a Mac to try.)*
- [x] **R4.4 — Read state.** Mark read when opened (default), or on scroll past (option); keep
      unread; *Mark all as read* for a feed, folder or view, with *older than a day / a week*
      choices and one undo; *Mark above / below as read*.
      *(Done: mark on scroll past is off by default in Settings → Feeds. An article set back to
      unread by hand stays unread when scrolled past.)*
- [x] **R4.5 — Stars.** Star and unstar; starred items are never pruned.
      *(Done.)*
- [x] **R4.6 — Images and media inside articles.** Images load per decision 2 and are cached on
      disk. YouTube and Vimeo embeds become a thumbnail that opens in the browser (iframes are
      never rendered).
      *(Done; images go through the existing tracker removal and are cached in the content cache.
      The global switch from decision 2 is not done; the per-feed one is.)*

## R5 — Full article (reader mode) · **M2**

Many feeds send only a summary. Reeder, NetNewsWire and Feedbin can fetch the full article.

- [x] **R5.1 — Extract.** Fetch the item's link and extract the main content with a Readability
      port, then render it through the same sanitizer. Evaluate the maintained Rust ports against
      a fixture set of real pages before choosing one.
      *(Done; `dom_smoothie` 0.20 (MIT), chosen after running `dom_smoothie`, `legible` and
      `readabilityrs` over 15 real pages: the first two were equally accurate at about 2 ms a
      page, `readabilityrs` lost most of Ars Technica and PBS and was 8× slower, and
      `dom_smoothie` brings 59 crates to `legible`'s 84 and shares `html5ever` with `ammonia`.
      `feeds/extract.rs`; the result goes through the article sanitizer like any body.)*
- [x] **R5.2 — When.** A *Full article* button in the reader, and a per-feed *Always load full
      article* setting. Extracted content is cached with the item.
      *(Done; `f` or the reader's *Full article* button, which then reads *Feed version* to switch
      back. Feeds set to always load fetch on open and after each refresh. The text replaces the
      item's search text, so offline search finds it, and is kept and pruned with the item.)*
- [x] **R5.3 — Safety.** Extraction never follows a link to a private or loopback address
      (`127.0.0.0/8`, `10/8`, `192.168/16`, `::1`, link-local) unless the feed itself is on one.
      Same no-cookie, no-referrer rules as feed fetching.
      *(Done; a resolver that never returns private, loopback, link-local or CGNAT addresses, plus
      a check of IP literals and `localhost` at every redirect hop. Episode downloads follow the
      same rule.)*
- [x] **R5.4 — Paywalls.** Snail never tries to get around a paywall. For sites that put
      articles behind one (The New York Times among the defaults), *Full article* is hidden and
      the reader shows the feed's summary with *Open in browser*, where the user's own
      subscription applies. Known paywalled hosts are marked in the bundled directory (R2.8);
      for other feeds, an extraction that returns only a teaser is treated the same way.
      *(Done; directory-marked hosts get no request at all. Elsewhere, under 120 words, or barely
      longer than the summary, or a 401–403, counts as a teaser and the reader says so.)*

## R6 — Search, filters and keyboard · **M2**

- [x] **R6.1 — Search.** Full-text search over feeds with the same syntax as mail where it applies
      (`from:` becomes the feed or author, `is:unread`, `is:starred`, `before:` and `after:`).
      Searching from the Feeds workspace searches articles; the palette can search both.
      *(Done; also `subject:` for the title, `in:` for a feed or folder, quoted phrases and
      `is:read`. `has:attachment` is ignored. The palette offers *Search mail for* and *Search
      articles for* whatever was typed.)*
- [x] **R6.2 — Mute keywords (Adapt).** Hide or auto-mark-read items whose title or text contains
      a phrase, globally or per feed. Inoreader and Feedbin offer this, and feed readers need it
      more than mail does. Kept to phrases only, with no conditions or actions, so it does not
      grow into the rules engine `plan.md` rules out.
      *(Done; whole words, any case, matched through the FTS index. Per feed in the feed's
      settings; for every feed in Settings → Feeds. Muted items leave lists and counts but stay
      in Starred. A new or removed phrase reapplies to what is already there.)*
- [x] **R6.3 — Keyboard.** Through the existing command registry, so it shows in Settings →
      Keyboard and the palette: `j`/`k` next and previous article, `n`/`p` next and previous
      unread, `Space` scroll, then next unread at the bottom, `m` toggle read, `s` star, `o` or
      `Enter` open in the browser, `f` full article, `r` refresh, `Shift+A` mark all read.
      *(Done; the arrow keys, `u` and `Enter` are second bindings. `g` is *Go to feed…*. Settings →
      Keyboard lists both bindings, as in "j or ↓".)*
- [x] **R6.4 — Palette.** "Go to feed…", "Add feed…", "Refresh feeds" and folder and feed names as
      palette targets, like mailboxes.
      *(Done; each feed and folder is a target, and *Go to feed…* (`g`) opens the palette on
      them.)*

## R7 — Notifications and badges · **M2**

- [x] **R7.1 — Per-feed notifications.** Off by default, on per feed. New items from that feed
      notify, grouped when several arrive together, with *Open* and *Mark as read* actions where
      the platform supports them.
      *(Done; *Notifications* in the feed's settings. More than three at once become one "From A,
      B and N other feeds". Articles more than two days old are not announced. Built and
      unit-tested, not yet seen on screen: the scratch profile has no feed set to notify.)*
- [x] **R7.2 — Badge.** A setting for whether feed unread counts join mail in the Dock and taskbar
      badge (default: no, mail only).
      *(Done; Settings → Feeds → *Count articles in the app badge*.)*

## R8 — Podcasts and other media · **M2 / M3**

- [x] **R8.1 — Enclosures (M2).** Show audio and video enclosures as an episode bar with length,
      duration (from `itunes:duration`) and *Play* (opens the system player), *Download* and
      *Copy link*. Podcast artwork from `itunes:image`.
      *(Done; *Download* asks where, then streams in the background up to 4 GB and writes the
      file only once it is complete. A duration on the iTunes object is used when the enclosure
      has none. feed-rs drops an iTunes object with no title or summary, and its duration with
      it; real episodes nearly always have one.)*
- [x] **R8.2 — Built-in audio player (M3).** Play, pause, skip, speed and position remembered per
      episode, using a cross-platform audio stack (for example `rodio` with `symphonia`). Only if
      people use R8.1 enough to want it; Snail is not trying to be a podcast app.
      *(Done; a bar along the bottom of Feeds: artwork, back 15 s, play / pause, forward 30 s, a
      seek bar, time left, speed (0.8–2×, kept between episodes) and close. `rodio` 0.23 decodes
      and plays on its own thread, which opens the sound device only on the first Play. Speed
      goes through `wsola` 0.3, because rodio's own speed raises the pitch. Measured against
      libsonic on a 200 Hz tone and on speech, wsola left the tone as clean as the input
      (−72 dB THD+N, libsonic −37 to −41 dB) and was closer on speech (2.2–3.0 dB spectral
      distance against 3.2–4.9 dB), at about 57× real time. Normal speed bypasses the stretch.
      Where an episode stopped is saved every 10 s of playback and on pause, seek and close, and
      it resumes there unless it was played to within 5 s of the end. Audio only: video still
      opens the system player. The engine is tested on the real output device with a silent
      file (play, pause, seek, 2×, finish); in the app the bar was seen with a Planet Money
      episode loaded, but not listened to or clicked through.)*
- [x] **R8.3 — Download management (M3).** Downloaded episodes count towards a storage limit, are
      shown in Settings → Advanced next to the cache, and are removed after playing (option).
      *(Done; audio downloads go to an `episodes` folder beside the cache, so *Clear cache* leaves
      them, and the cache figure no longer counts them. Play downloads first, with progress in
      the bar; the card shows *Download* / *Cancel download* / *Remove download*, how much is
      left or *Played*, and a *Save a copy…* button that copies the file where you choose.
      Settings → Advanced → *Podcast episodes* shows the count and size, a limit (1, 5 or 20 GB
      or none; 5 GB by default), *Remove episodes after playing* (off by default) and *Remove
      all*. Over the limit, finished episodes go first, then those played longest ago, never the
      one playing. Checked on screen with one downloaded episode.)*

## R9 — Newsletters from Mail · **M3**

The integration only Snail can offer: mail and feeds in one store.

- [x] **R9.1 — Spot newsletters.** In Mail, recognize newsletter senders by `List-Id`,
      `List-Unsubscribe` and `Precedence: bulk` (the same signals as E21's "sender kind" idea).
      *(Done; read from the cached message's headers into a `message_list` side table, a bounded
      batch at each sync, so no mail producer changed. A list is keyed by its `List-Id`, else by
      the sender's address. A banner over the message says *Newsletter · Field Notes*, how many
      issues are in your mail, and offers *Read in Feeds* and *Unsubscribe*. Seen on screen with
      a seeded issue.)*
- [x] **R9.2 — Read it in Feeds.** *Read in Feeds* on a newsletter creates a mail-backed source in
      Feeds: its existing and future messages appear as articles, rendered by the same renderer.
      An option archives them from the Inbox as they arrive. Undo puts everything back.
      *(Done; the source sits with the other feeds and mirrors issues at each sync, skipping
      Trash, Junk, Drafts and Sent. Issues read in Mail arrive read, and pruned ones do not come
      back. An issue has *Open in Mail*. Its sheet hides the refresh interval, offers *Archive
      from Inbox* in place of *Full articles*, and *Remove from Feeds* moves archived issues back
      to the Inbox (only those still in the archive). Archiving uses Mail's own triage, so it
      syncs like any archive. Unit-tested; on screen the source, an issue and the sheet were
      seen, with the source row created as *Read in Feeds* would, not by clicking it.)*
- [x] **R9.3 — Prefer the feed.** When a newsletter also publishes a feed (its site has a feed
      link), offer to subscribe to that instead and unsubscribe the email (with
      `List-Unsubscribe`, D5.1 in `backlog-prod.md`).
      *(Done; *Read in Feeds* first looks for a feed on the `List-Id` host and the sender's
      domain (mail-only prefixes such as `news.` dropped, and mailing services such as Mailchimp
      skipped). If there is one, the banner offers to follow it, then to unsubscribe from the
      email. Without one, it makes the mail-backed source. Not seen on screen: the seeded
      newsletter's site does not exist.)*

## R10 — Sync with a feed service · **M4**

So read state matches the phone. Local feeds keep working; one service account at a time.

- [x] **R10.1 — Google Reader API.** One client covers FreshRSS, The Old Reader, BazQux and other
      servers with this API: subscriptions, folders as labels, items, read and starred state.
      *(Done 2026-12-23, tried against the Google Reader API of real Miniflux 2.3.6 and 2.0.51
      servers. Not tried against FreshRSS, The Old Reader or BazQux themselves.)*
- [ ] **R10.1a — Inoreader.** Its API needs an app registered with Inoreader (client id and secret,
      OAuth), so it waits for that registration. The rest of the client is R10.1's.
- [x] **R10.2 — Miniflux API and Feedbin API.** Both are small, documented REST APIs. *(Done;
      Miniflux tried against real 2.3.6 and 2.0.51 servers, Feedbin only against a stand-in.)*
- [x] **R10.3 — Model.** The service becomes the source of subscriptions and state; Snail fetches
      items from the service instead of from each site. *(Done. Changes queue in
      `feed_service_op`, not `pending_op`, which belongs to mail accounts. Feeds the service does
      not have stay local and are still fetched from their sites.)*
- [x] **R10.4 — Move between local and sync.** Push local subscriptions to a new service account;
      on leaving a service, keep its subscriptions as local feeds.
- **Not planned: Feedly and NewsBlur.** Feedly's API needs a per-developer agreement for
  third-party clients; NewsBlur is a smaller audience. Revisit if asked.

## R11 — Quality, performance and safety · **ongoing**

- [x] **R11.1 — Fixture corpus.** About 50 real feeds saved as files (Atom, RSS 2.0, RSS 1.0/RDF,
      JSON Feed, podcast, YouTube, broken encodings, relative URLs, missing dates, duplicate
      guids, HTML in titles), with snapshot tests of the parsed items. Fixtures never reach the
      network in CI.
      *(Done with 50 files in `snail-core/tests/fixtures/feeds`. They are written by hand in the
      shapes real publishers and generators send, not copies of live feeds.)*
- [x] **R11.2 — HTTP tests.** A local test server checks conditional GET, redirects (301 updates,
      302 does not), 410, 429 with `Retry-After`, gzip and the size cap.
      *(Done: `snail-services/tests/feed_http.rs`.)*
- [ ] **R11.3 — Budgets.** With 1,000 feeds and 200,000 items: the article list scrolls at the
      mail list's frame budget, switching feeds shows the list within 50 ms, and a full refresh
      of 1,000 feeds finishes within 5 minutes on a normal connection without UI stalls.
      Benchmarks run like `tests/e21_bench.rs`, against a generated store.
      *(Partly: `r11_bench.rs` and `r11_refresh.rs` measure it, with results in `BENCH.md`. The
      refresh takes 89 s and most lists are well within 50 ms. Still over: one feed's unread
      articles, a folder of 50 feeds, the source list's unread counts, and scrolling, because the
      sidebar draws every feed on every frame.)*
- [x] **R11.4 — Hostile input.** Fuzz the parser (alongside the existing MIME, HTML and PGP fuzz
      targets). Prove that entity expansion ("billion laughs") and external entities are not
      processed, and that a 10 MB cap holds while streaming, not after.
      *(Done: `fuzz_targets/feed_parse.rs`, `tests/parser_corpus/feeds.rs` and `feed_http.rs`.)*
- [x] **R11.5 — Retention.** Prune read, unstarred items past their feed's retention; cap any one
      feed at 5,000 items; show Feeds' share of the store in Settings → Advanced.
      *(Done: old articles are removed once a day by the refresh, with or without a window.
      Settings → Storage counts the articles and what their text takes. Pictures share the cache
      with mail and are not counted.)*
- [x] **R11.6 — Accessibility and themes.** Every Feeds view through the theme tokens (all four
      themes) and text roles; keyboard reachable; the same contrast tests as mail.
      *(Done with backlogv2 S4.4. The view already took its colours and text from the theme.)*

---

**M3 status (2026-12-04):** done. All five stories, R8.2, R8.3 and R9.1–R9.3, are ticked, with
D5.1 from `backlog-prod.md`. Not yet tried by hand: listening to an episode in the app, *Read in
Feeds* and *Unsubscribe* clicked through, and a newsletter whose site has a feed.

## Milestones

| | What it means | Epics |
|---|---|---|
| **M1 — A local reader** | Opens with BBC and NYT already subscribed; subscribe by URL, directory or OPML, refresh politely, read in three panes, folders, Today / All Unread / Starred. Behind `experimental.feeds`. | R1–R4 |
| **M2 — Full-featured** | Full article, search, mute words, keyboard, notifications, podcast episodes. The flag comes off. | R5–R8.1 |
| **M3 — Snail's own** | Newsletters in Feeds; built-in player if wanted. | R8.2–R9 |
| **M4 — Sync** | FreshRSS, Miniflux, Feedbin and others. Inoreader waits for an app registration. | R10 |

**M1 status (2026-12-04):** usable behind the flag. 18 of 26 stories are done. Since
then all of it but two: fixture copies of the defaults (R2.9), and Share (R4.3).

**M2 status (2026-12-04):** done, and the flag is off. Feeds shows by default; Settings → Feeds
can hide it, add feed articles to the badge, stop pictures and hold the muted phrases for every
feed. All 11 stories, R5–R8.1, are ticked. Notifications are built and unit-tested but have not
been seen on screen yet. Episode *Download* is tested against a local server; the save dialog
itself has not been clicked through. The reader now sets article spacing, since multi-paragraph
full articles showed the renderer's zero paragraph margins.

## Acceptance criteria (M1–M2)

- Opening Feeds for the first time, with no other setup, shows today's BBC News and New York
  Times headlines within a few seconds. Removing them takes one click and survives updates.
- Pasting a site's home page URL subscribes to its feed in one step, or offers a choice when it
  has several.
- An OPML file exported from NetNewsWire imports with its folders intact, and exporting it again
  round-trips.
- Refreshing 1,000 feeds sends conditional requests, honours 301, 410 and `Retry-After`, and
  never blocks the UI.
- An article renders with the same safety guarantees as mail: no script runs and no form submits,
  whatever the feed contains.
- With no network, every fetched article is readable and searchable.
- Every Feeds action is reachable by keyboard and appears in the palette and Settings → Keyboard.

## Declined, and why

| Feature (who has it) | Why not |
|---|---|
| User-defined smart folders and rules (Inoreader) | `plan.md`: no smart folders, no rules engine. R1.4's fixed views and R6.2's mute words cover the common needs. |
| WebSub / PubSubHubbub push | It needs a public callback URL, which a desktop app does not have. Polling with conditional GET is cheap. |
| AI summaries and "for you" ranking (Inoreader, Feedly) | No model that keeps content local yet; and a ranked feed is the opposite of a reader's chronological list. Revisit with an on-device model. |
| Social features: comments, sharing to a public profile (Feedly, Inoreader) | Not a reader's job. *Share* and *Email this article* cover passing things on. |
| Website-to-feed scraping for sites without feeds (Inoreader, Feedly) | Brittle and often against sites' terms. R2.2 covers big sites that do publish feeds. |
| Feedly sync | API access terms; see R10. |
| A web or mobile version | Snail is a desktop app; R10's sync services already have mobile apps. |

## Likely implementation areas

- `crates/snail-core/src/feeds/` — parsing (via `feed-rs`), discovery, OPML, item identity, the
  fetch state machine (pure, testable without a network).
- `crates/snail-core/src/store/` — the migration, feed and item queries, FTS, retention.
- `crates/snail-services/src/feeds.rs` — fetching with reqwest, scheduling from each feed's stored next fetch time,
  sync-service clients (R10).
- `crates/snail/src/feeds_model.rs` and `feeds_view.rs` — the model and the three-pane workspace,
  reusing `html_view.rs` for the reader.
- `crates/snail-ui/src/commands.rs` — Feeds commands and key context.
- `crates/snail/src/settings_view.rs` — the Feeds settings pane and the experimental switch.
