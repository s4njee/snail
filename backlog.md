# Snail — backlog

## E20 — Complete Gmail history with transparent zstd storage

### Summary

Add a per-account option to keep the user's complete Gmail history available offline instead of
only the last 30 days. Raw RFC 822 messages must be stored as independently compressed zstd
objects, with resumable background backfill, visible progress, safe migration of existing cached
messages, and no change to the bytes returned to MIME, PGP, search, or compose code.

The default remains **Last 30 days**. A user can opt a Gmail account into **All mail**. “All mail”
means every message in the enabled Inbox, Sent, Drafts, and Archive collections, regardless of
date. Spam and Trash remain excluded unless those collections are explicitly enabled. Gmail stays
the source of truth: this is an offline replica, not a backup or an export format.

### Why

The current first-sync query is `newer_than:30d`, and `SyncOptions::default()` hard-codes that
window. That is a sensible default, but it prevents a long-lived Gmail account from being fully
searchable and readable offline. The existing content-addressed store also writes complete raw
messages without compression. For a mailbox containing hundreds of thousands of messages, both
limitations matter.

Email is often highly compressible, but attachment formats such as JPEG, ZIP, MP4, and PDF may
not be. The UI must therefore report measured logical and physical sizes rather than promise a
fixed savings percentage.

### User experience

In **Settings → Accounts**, each Gmail account gets an **Offline history** choice:

- **Last 30 days** — the existing behavior and the default for new and existing accounts.
- **All mail** — download and retain the complete history for enabled mail collections.

Choosing **All mail** shows a confirmation that the initial download may take days, uses Gmail
quota and network bandwidth, and can consume substantial disk space even with compression. Once
confirmed, sync starts immediately in the background. The application remains fully usable.

The account card and sync-status panel show:

- `Discovering messages…`, then `Downloaded 84,210 of 312,804`;
- logical bytes, bytes on disk, and the observed compression ratio;
- running, paused, complete, or failed state and the last actionable error;
- **Pause**, **Resume**, and **Retry** actions.

Changing back to **Last 30 days** stops the historical backfill but does not silently delete
already downloaded mail. A separate, confirmed **Remove downloaded history** action removes local
messages older than 30 days and their unreferenced objects. It never deletes mail from Gmail.

The existing **Clear cache** action must not remove retained offline mail. It is narrowed to
transient images and other regenerable UI data. Removing offline mail is a distinct destructive
action with account and message-count context.

### Architecture and product decisions

#### History policy and coverage

Persist an account-scoped history policy, represented as a typed enum rather than `0` or a magic
number:

```rust
enum OfflineHistory {
    RecentDays(u32),
    All,
}
```

The JSON setting defaults to `RecentDays(30)` when absent so the feature is backward compatible.
The sync worker receives the selected policy instead of constructing `SyncOptions::default()`
inside a pass.

Do not overload the live Gmail `historyId` cursor with the long-running archive job. Add durable
per-account backfill state containing at least:

- policy/query fingerprint and status (`running`, `paused`, `complete`, `failed`);
- the Gmail page token and IDs remaining in the current page;
- head `historyId` captured before enumeration;
- discovered, processed, downloaded, skipped, and failed counts;
- logical and physical byte totals;
- timestamps and the last error.

Live history sync and historical backfill run as separate jobs. Capture the Gmail head first,
establish live change tracking from that head, and then enumerate older mail newest-first. This
keeps new mail current even if a complete backfill takes days or the original history window
expires. Inserts remain idempotent through the existing `(account_id, provider, gmail_id)` unique
key.

The historical query omits `newer_than`, preserves the enabled-mailbox filters, and uses Gmail
pagination without a global message limit. A changed mailbox selection or history policy gets a
new query fingerprint and a fresh enumeration cursor; already stored Gmail IDs are skipped.

#### Compressed object format

Keep SHA-256 identity based on the original, uncompressed bytes. This preserves deduplication and
all existing database references. Store each raw message as its own zstd frame rather than one
large archive so reads, repairs, deletion, and crash recovery remain message-granular.

Add a small versioned Snail object envelope containing a magic value, format version, codec, and
uncompressed length. New incoming Gmail messages use zstd level 3 with a frame checksum. Reads
auto-detect legacy uncompressed objects and return exactly the original bytes. Decompression is
bounded by the recorded length and the provider's message-size metadata; malformed, oversized,
truncated, or checksum-invalid objects are reported as corrupt rather than passed to the MIME or
PGP parser.

All writes remain atomic (`temp + rename`). A crash can leave either the old valid object or the
new valid object, never a half-written replacement. If compression does not reduce an object's
size after envelope overhead, the envelope may store it as `raw`; this avoids expanding already
compressed attachments while retaining one transparent read path. Storage metrics count actual
bytes, not estimates.

Raw RFC 822 bytes are the compression boundary. SQLite metadata and FTS5 text stay directly
queryable and are not zstd-compressed. This means total disk use will not fall by the raw-message
compression ratio, and the UI copy must not imply otherwise.

#### Existing objects and storage separation

On upgrade, reads of the current uncompressed object layout continue to work immediately. A
low-priority, resumable migration rewrites incoming Gmail `raw_hash` objects into the new envelope
in bounded batches. It records its cursor, yields to interactive reads and live sync, verifies a
round trip before replacing an object, and is safe to rerun. Objects shared by multiple rows are
rewritten once.

Separate retained mail objects from transient cache data at the API and UI level even if they
continue to live under the platform cache directory to avoid cloud backup. Garbage collection
must use references from messages and pending outbound operations. Never delete an object while
it is referenced, and never treat locally composed/outbox bytes as safely refetchable.

#### Scheduling and resource safety

Historical work uses the existing Gmail retry, offline, and adaptive-concurrency behavior, but it
has a lower scheduling priority than new-mail sync, sends, triage, and an on-demand message open.
Process small durable slices so quit, crash, sleep, network loss, auth refresh, and restart resume
without starting over.

Before and during backfill, check available disk space. Pause with an actionable message before
the volume falls below the larger of 2 GiB or 5% free. Never delete existing data to make room.
Compression and MIME parsing run off the UI thread, with bounded buffers and concurrency so a
large message or a fast connection cannot cause unbounded memory growth.

### Stories

- [ ] **20.1 — Persist the per-account history policy.** Add the typed setting, backward-compatible
      JSON defaults, Settings model plumbing, and tests for missing, valid, and invalid values.
- [ ] **20.2 — Add the account UI.** Render Last 30 days / All mail, confirmation copy, pause and
      resume controls, progress, measured storage, and accessible status text.
- [ ] **20.3 — Split live sync from historical backfill.** Establish the live Gmail cursor first
      and run a separately persisted, newest-first historical job so new messages never wait for
      the archive to finish.
- [ ] **20.4 — Make full enumeration resumable and unbounded.** Remove the date term for All mail,
      page until Gmail is exhausted, checkpoint every slice, deduplicate existing IDs, tolerate
      messages deleted between list and fetch, and restart cleanly after a query change.
- [ ] **20.5 — Implement the versioned zstd object envelope.** Hash uncompressed bytes, write zstd
      level 3 with checksum, keep raw when compression would grow the object, transparently read
      both new and legacy formats, and enforce decompression limits.
- [ ] **20.6 — Route Gmail imports through compressed storage.** Preserve exact RFC 822 bytes and
      keep MIME parsing, HTML rendering, PGP verification/decryption, attachment access, search,
      reply, forward, and resend behavior unchanged.
- [ ] **20.7 — Migrate existing raw-message objects.** Add a resumable low-priority converter with
      atomic replacement, reference deduplication, round-trip/hash verification, progress, and
      crash-restart tests.
- [ ] **20.8 — Protect retained mail from cache maintenance.** Narrow Clear cache to transient
      data, add a separately confirmed Remove downloaded history action, and make reference-aware
      garbage collection safe for shared objects and pending sends.
- [ ] **20.9 — Add resource and lifecycle controls.** Prioritize live activity, bound memory and
      worker concurrency, pause on low disk, and resume across offline, sleep, auth refresh,
      process restart, and application upgrade.
- [ ] **20.10 — Surface honest storage telemetry.** Report discovered/processed message counts,
      logical bytes, physical bytes, ratio, migration progress, and failures per account.
- [ ] **20.11 — Verify at mailbox scale.** Add a synthetic benchmark of at least 500,000 messages
      plus an opt-in live Gmail soak test; record throughput, peak RSS, SQLite size, object-store
      size, restart time, and foreground interaction latency.
- [ ] **20.12 — Document recovery and limits.** Explain that Gmail is the source of truth, this is
      not a backup, Spam/Trash behavior, expected poor savings for compressed attachments, disk
      pause behavior, and how to remove or rebuild the local archive.

### Acceptance criteria

- A Gmail account with messages older than 30 days can select **All mail** and eventually reach a
  durable `complete` state with every in-scope Gmail message represented locally.
- Mail arriving during a multi-day historical backfill appears on the normal live-sync cadence.
- Quitting or killing Snail at any backfill or migration checkpoint loses at most the current
  slice; relaunch resumes without re-enumerating completed pages or duplicating messages.
- Every newly fetched raw Gmail message is stored in the versioned envelope and uses zstd unless
  raw storage is smaller. Reading it returns byte-for-byte identical RFC 822 content.
- Legacy uncompressed objects remain readable throughout the upgrade, and the migration can be
  interrupted and rerun without corruption or leaked objects.
- PGP signature verification produces the same result before and after compression, proving that
  canonical message bytes are not changed.
- Clear cache leaves retained offline mail readable. Remove downloaded history requires explicit
  confirmation and never performs a Gmail delete or label mutation.
- Backfill automatically pauses before the configured low-disk floor, explains why, and resumes
  after space is available and the user chooses Resume.
- Network loss, 429/5xx backoff, token refresh, sleep/wake, and a vanished Gmail message do not
  reset progress or wedge the account.
- The 500,000-message benchmark completes with bounded memory, no UI-thread file/network work,
  and no regression to the existing foreground sync and message-open performance budgets.
- Linux, macOS, and Windows build and pass codec compatibility fixtures containing the same
  compressed objects.

### Test plan

- Golden fixtures for empty, tiny, highly compressible, incompressible, large, truncated,
  checksum-invalid, wrong-length, unknown-version, and legacy raw objects.
- Property test: `decode(encode(bytes)) == bytes`, including arbitrary RFC 822-like byte strings.
- Migration kill tests before write, during temp write, after fsync, and after rename.
- Backfill state-machine tests for pagination, duplicate IDs, 404 between list/fetch, query-policy
  change, pause/resume, restart, low disk, 429, auth expiry, and live changes during backfill.
- Reference-GC tests for shared hashes, an account removal, partial-history removal, and pending
  send payloads.
- End-to-end fixtures for plain text, HTML, large attachments, inline images, multipart/signed,
  and multipart/encrypted messages read from compressed storage.
- Manual cross-platform QA of settings, progress/error states, sleep/wake, filesystem exhaustion,
  and a complete remove/re-download cycle.

### Out of scope

- A standalone backup/export format or a promise that local data survives deletion from Gmail.
- Changing the default away from 30 days.
- Compressing SQLite, FTS5, logs, calendars, or settings.
- A trained zstd dictionary or cross-message solid archive.
- Provider-wide rollout to iCloud/IMAP in this epic. The object codec should be reusable, but the
  complete-history policy ships for Gmail first.
- Downloading Spam and Trash without the user explicitly enabling those collections.

### Likely implementation areas

- `crates/snail-core/src/cache.rs` — object envelope, codec, integrity, metrics, migration support.
- `crates/snail-core/src/store/schema.rs` and `store/mod.rs` — durable archive state, coverage,
  statistics, reference-aware pruning, and migration cursors.
- `crates/snail-core/src/providers/gmail.rs` — all-history query and resumable enumeration.
- `crates/snail-services/src/sync.rs` — separate live and historical jobs, prioritization, retry,
  and progress reporting.
- `crates/snail/src/settings.rs`, `settings_model.rs`, and `settings_view.rs` — policy, controls,
  telemetry, confirmations, and maintenance behavior.
- `crates/snail/src/sync_model.rs` — pass the configured policy and expose backfill lifecycle.
- `crates/snail-core/Cargo.toml` — pinned zstd implementation with all three target builds covered.


## E21 — Mail by month: browse mail through the calendar *(experimental)*

> **Status: experimental.** Develop on the `experimental/mail-by-month` branch and do not merge it
> into `main` until the UI direction has been tested in daily use. Keep the feature behind an
> `experimental.mail_by_month` setting, off by default. Keep changes to core types (store queries,
> the month-range helper) small and additive so the branch can be rebased onto `main` easily. The
> "Other filtering ideas" section at the end of this epic follows the same rule: each idea gets its
> own `experimental/<name>` branch and flag.

### Summary

Let the user pick a **month and year** and see the mail from that period, with the calendar events
from the same period shown alongside it. Most mail clients only offer a date filter buried in
search syntax. Snail has mail and calendar in the same local store, so it can treat time as a
first-class way to navigate: "show me March 2019, what I was doing, and who I was talking to."

This epic is the first of the "unusual features" track. It reuses existing pieces:
`SearchQuery::after/before` and the `after:` / `before:` operators in
`crates/snail-ui/src/search.rs`, the calendar month grid, and local event range queries.

### Why

People remember *when* things happened more easily than the exact words in a message: "the
apartment emails were around when we moved in, spring 2021." At the moment, finding those
messages means knowing the search syntax and scrolling a list sorted by mailbox. A month picker
turns that memory into one click. Showing the events from the same month helps the user
recognize which messages matter.

### UI options considered

The UI is still open. These are the candidates, with a recommendation at the end.

**A. Month picker in the mail list header (a "time scope").**
A `📅 Any time ▾` chip sits next to the mailbox title. It opens a popover containing a year
stepper (`‹ 2021 ›`) and a 4×3 grid of months. Each month cell is shaded by message volume, like
a heatmap, and shows its count on hover. Choosing a month scopes the current mailbox, or All Mail,
to that month. The chip then reads `March 2021 ✕`. `‹` and `›` next to the chip step one month
at a time.
- Pro: small, easy to find, and works within the current layout. The scope could also combine
  with any search.
- Con: it is not very different from a date filter unless the calendar is shown with it.

**B. Mail overlay on the calendar.**
Add a **Show mail** toggle to the calendar Month view. Each day cell shows a small mail count or
a density bar under its events. Clicking a day's count, or a month title, switches to Mail with
that range scoped. A future Year view could use a 12-month mail heatmap as its main content.
- Pro: this is the most "calendar-integrated" option and it is visually distinctive.
- Con: it adds noise to the calendar. Users who start in Mail must switch workspaces first.

**C. Timeline scrubber on the message list.**
Add a vertical rail on the right edge of the list, with years and months, like the Photos app.
Dragging it jumps through the whole mailbox by date.
- Pro: it feels fast and fits very large mailboxes after E20.
- Con: it is navigation, not scoping. It does not answer "only show me that month", and it
  needs a list that can seek by date efficiently.

**D. "Month view" mode for mail (recommended as the target).**
This is a dedicated layout that combines A and B:

```
┌ ‹  March 2021  › ─────────────────────────── [Today] [✕ Close] ┐
│ ┌ Mini-month ──────┐  ┌ Mail · 1,204 messages ─────────────────┐ │
│ │ M  T  W  T  F  S │  │ ▸ Mar 31  Landlord — Keys handover      │ │
│ │ 1▪ 2  3▪ 4▪▪ …   │  │ ▸ Mar 30  Movers — Invoice              │ │
│ │ (▪ = mail volume)│  │ …                                       │ │
│ ├ Events ──────────┤  │                                         │ │
│ │ Mar 14 Move day  │  │                                         │ │
│ │ Mar 20 Dinner    │  │                                         │ │
│ ├ Top people ──────┤  │                                         │ │
│ │ Landlord (38)    │  │                                         │ │
│ └──────────────────┘  └─────────────────────────────────────────┘ │
└──────────────────────────────────────────────────────────────────┘
```

- The left rail has a mini-month with per-day mail density. Clicking a day narrows the list to
  that day, and clicking it again returns to the whole month. The rail also lists the month's
  events and the top correspondents for that month.
- Clicking an event narrows the list to mail from its attendees within ±3 days of the event.
- The right side is the normal message list and reader, scoped to the range.
- The header's `‹ ›` controls step one month at a time. Clicking the title opens the year/month
  picker from option A.

**Recommendation:** ship **A** first because it is cheap and uses the existing search plumbing.
Then build **D** on top of it as the headline feature, and add **B's** "open this day/month in
Mail" link from the calendar as the entry point from the other side. Leave **C** until E20 makes
very large local mailboxes common.

### Product decisions

- **Month boundaries use the user's local time zone.** Start with local midnight on the 1st and
  end before local midnight on the 1st of the next month, converted to UTC epochs. Use the same
  civil-date helpers as the calendar so DST changes do not drop or double-count mail.
- **Scope is a view state, not a saved search.** It combines with the active mailbox, account
  filter, and text search with AND. Clearing it restores the previous list position.
- **Coverage must be honest.** By default, only 30 days of mail is local (see E20). When the
  selected month is older than local coverage, show an explicit empty state, never a silent
  "0 messages": *"Mail from March 2021 isn't downloaded. [Search Gmail for this month] [Keep all
  mail offline…]"*. The first action runs a one-off provider query
  (`after:2021/03/01 before:2021/04/01`) and shows remote results without storing them. The second
  action opens the E20 setting. Months that are only partly covered show a "partial" marker.
- **Picker counts come from local data only.** Months with no local data appear as "not
  downloaded", not "empty".
- **The picker opens at the month of the selected message**, falling back to the current month.
  The year stepper is limited to the range of the oldest and newest local messages, plus a way to
  go further back using remote search.
- **Keyboard support.** A command palette entry, *Go to month…*, accepts text such as "mar 2021",
  "2021-03", or "last march". Use `[` and `]` to step months while a scope is active and `Esc` to
  clear it.

### Stories

- [x] **21.1 — Month range helper.** Add `month_range(year, month, tz) -> (i64, i64)` in core,
      shared with the calendar. Test month-end, leap years, and DST transitions in several zones.
- [x] **21.2 — Monthly and daily mail histograms.** Add store queries that return message counts
      grouped by local month for a year and by local day for a month. Filter by account and
      mailbox. Add an index on `message (date)`, or an `(account, date)` index, so these queries
      do not scan the table. Include coverage (the oldest locally complete date) in the result.
- [x] **21.3 — Time-scope chip and picker (option A).** Add the chip, the year stepper, the
      month heatmap grid, prev/next stepping, and the clear action. Wire it into
      `SearchQuery::after/before` and keep it combined with the mailbox and text search.
- [x] **21.4 — Coverage-aware empty and partial states.** Add a not-downloaded state, a partial
      marker, a one-off remote Gmail search for the range, and a link to the E20 setting.
- [x] **21.5 — Month view layout (option D).** Add a mini-month with day density, day
      narrowing, an events list from the calendar store, a top-correspondents list, and
      month-stepping in the header.
- [x] **21.6 — Event → related mail.** Clicking an event scopes the list to mail from its
      attendees or organizer within ±3 days. Show the active narrowing as a removable chip.
- [x] **21.7 — Calendar entry point (option B, minimal).** Add "Show mail from this day/month"
      to the calendar Month view day cells and header, opening Mail with the matching scope. The
      optional per-day density overlay stays behind a toggle.
- [x] **21.8 — Command palette and keyboard.** Add *Go to month…* with natural-language parsing
      that reuses `parse_date`, `[` / `]` stepping, and `Esc` to clear.
- [x] **21.9 — Performance.** The picker and the mini-month must render from cached histograms
      within the existing list interaction budget, using a store with at least 500k messages. Do
      histogram queries off the UI thread.

*Built 2026-12-03 on `experimental/mail-by-month`, behind `experimental.mail_by_month` (Settings →
Advanced, off by default). Notes against the plan:*

- *21.1 lives in `snail_core::months`; the calendar keeps its own `CivilDate` helpers for now.*
- *21.4: "Search Gmail for this month" lists up to 50 headers for the exact local-time range
  (epoch-second `after:`/`before:`) and opens each in Gmail; nothing is stored. "Keep all mail
  offline…" waits for E20, which does not exist yet, and iCloud has no remote listing yet.
  Coverage is "connected minus the 30-day backfill"; a long offline gap that forced a Gmail full
  resync is not tracked.*
- *21.5: the month view replaces the mailbox sidebar while a month is in scope; clicking a person
  puts `from:` them in the search box, which ANDs with the month.*
- *21.6: attendees come from the event's attendee list (no organizer field is stored); an event
  with none narrows by time only.*
- *21.7: the calendar's Month view gets a **Mail** button and a hover envelope on each day.*
- *21.8: "Go to month…" (⌘⇧M / Ctrl+Shift+M) opens the picker; typing a month in the palette
  ("mar 2021", "2021-03", "last march") offers "Mail from March 2021".*
- *21.9 (`crates/snail-core/tests/e21_bench.rs`), 500k messages over ~9.5 years: every month query
  under 10 ms, worst load 15 ms; picker counts are cached per year and mailbox. With the generator's
  default dating (all 500k in one month), counts and grouping take 0.2–0.9 s off the UI thread.*
- *Checked by hand in the app (2026-12-03, test mailbox, guarded clicks and keys): the picker, choosing a
  month (12,500 Inbox messages for November 2023), a day in the mini-month (the 15th: 5,400) and
  clicking it again to widen, › stepping a day, `[` / `]` stepping months, Esc clearing the
  scope; event narrowing with a real attendee ("Around Event 0": exactly the 1,626 Inbox messages
  from that attendee) and clearing it; the calendar's **Mail** button (opened Mail scoped to
  December 2026) and the per-day envelope appearing on hover. The envelope's own click was not
  completed (the pointer was in use); it sends the same event as the Mail button with the day set.
  `[` / `]` were first bound to the message list only and did nothing once a message had focus;
  they are global (not while typing) now. `SNAIL_OPEN_MONTH=2023-11` opens a scope at launch.*

### Acceptance criteria

- The user can choose any month and year, and in two clicks see exactly the local messages whose
  date falls in that local-time month, in the current mailbox or All Mail.
- Changing the month with `‹ ›` or `[ ]` updates the list, counts, and events without a visible
  stall.
- A month outside local coverage never shows as "0 messages". It explains why and offers remote
  search and the E20 setting.
- DST-boundary and month-end fixtures produce no missing or duplicated messages.
- From a calendar day, one action opens Mail scoped to that day.
- Text search inside a month scope returns only results from that month.

### Out of scope

- Arbitrary custom date ranges in the picker. `after:` / `before:` search syntax already covers
  them.
- Storing results from the one-off remote search.
- A scrubber timeline (option C) and a mail-density Year view for the calendar. Revisit both
  after E20.

### Likely implementation areas

- `crates/snail-core/src/store/mod.rs` and `store/schema.rs` — histogram queries, date index,
  and coverage.
- `crates/snail-ui/src/search.rs` — reuse `parse_date` for *Go to month…*.
- `crates/snail-ui/src/calendar.rs` — shared civil-date and month-grid helpers.
- `crates/snail/src/mail_model.rs` and `shell.rs` — scope state, the chip and picker, and the
  month view layout.
- `crates/snail/src/calendar_view.rs` — the "Show mail" entry points.
- `crates/snail/src/commands.rs` — the palette command and key bindings.
- `crates/snail-core/src/providers/gmail.rs` — the one-off ranged remote query.

### Other filtering ideas to explore and test *(experimental)*

These are unusual ways to slice mail that could build on the same scope-chip and histogram
infrastructure. Each one is a hypothesis to prototype on its own `experimental/<name>` branch,
behind a flag, and to test in daily use before it gets its own epic. For each idea, record: does
it find things faster than text search, and how often does it get used after the first week?

1. **"Around this event."** Right-click any calendar event and choose *Mail around this* to see
   messages from its attendees, or mentioning its title or location, from N days before to N days
   after. Test: does it find trip, meeting, and booking threads more reliably than search?
2. **Relative anniversaries ("On this day").** Show mail from this week in previous years.
   Test: is it useful, or just a novelty? Check whether it also surfaces renewals and yearly bills.
3. **Person timeline.** Choose a contact to see a histogram of every exchange with them over
   time. Clicking a bar scopes the list to that period. Test: do bursts of activity match real
   projects and events?
4. **Conversation gaps ("waiting on").** Show threads where the user sent the last message and got
   no reply after X days, or where someone else sent the last message and the user did not reply.
   Test: count false positives from automated mail and mailing lists.
5. **Sender kind.** Filter to people only, hiding newsletters, notifications, and receipts. Use
   `List-Unsubscribe`, `Precedence`, `Auto-Submitted`, no-reply addresses, and whether the user
   has ever replied to the sender. Test: measure precision and recall on a hand-labelled sample
   of about 500 messages.
6. **Time-of-day and weekday filters.** Examples: "sent outside working hours" and "arrived on
   weekends". Test: is this useful for finding personal mail in a mixed mailbox?
7. **Attachment-type lens.** Group by attachment kind (PDFs, images, calendar invites,
   spreadsheets) as a gallery. Test: does it find documents faster than `has:attachment` plus
   scrolling?
8. **Location / travel scope.** Group mail by travel periods detected from flight or hotel
   confirmations and calendar events in other time zones. Show "Trip to Lisbon, Jun 2024" as a
   scope. Test: extraction accuracy using only local, rule-based parsing.
9. **Thread size and heat.** Filter by long threads, threads with many participants, or threads
   with a burst of replies in a short time. Test: does it surface the conversations the user
   remembers as important?
10. **Unanswered questions.** Find incoming messages containing a question addressed directly to
    the user (To:, not Cc:) that the user never replied to. Test: measure how precise a simple
    heuristic is before considering anything smarter.
11. **Stacked scopes.** Combine any of these chips, such as `March 2021` + `People only` +
    `Has PDF`, and save a combination as a smart mailbox. Test: do users build and keep saved
    combinations, or only use them once?

All of these must work **locally and offline** from the store. None may send mail content to a
third-party service. Any idea that needs more than 30 days of history should show the same
honest-coverage state as 21.4.

## E22 — Blackbird theme

### Summary

Add **Blackbird** as a third appearance next to Light and Dark: the cool blue-grey dark palette,
indigo accent, tighter corners and IBM Plex type of the Blackbird torrent client
(`~/Projects/blackbird`). It is a dark-only theme. Choosing it pins the native window chrome to
dark, the same way choosing Dark does today.

The source of truth stays in Blackbird: `design/tokens.json`, which Blackbird already turns into
web CSS and a Rust palette with `scripts/gen_tokens.py`. Snail copies the values it needs, names
the source token next to each one, and pins them with a test, so a change on either side is noticed.

### Why

Both apps are GPUI desktop apps owned by the same person. Using one visual language across them
makes Snail feel like part of the same set of tools, and Blackbird's palette is already
contrast-checked for dense, list-heavy screens, which is what Snail's mail list and calendar are.

### What Blackbird's design system is

- **Colours.** Near-black, slightly blue grounds (`bg/app #101214`, panels `#0e1012`–`#1a1e22`),
  opaque grey borders (`#1c1f23`–`#33383e`), and a seven-step text ladder (`text/primary #e8eaed` to
  `text/faint #7c828a`). Every text step clears 4.5:1 on every ground, including `faint`; Blackbird
  raised its faint tones on purpose (`deviations` in `tokens.json`).
- **Accent.** The desktop app's "Blackbird" theme uses **indigo**: a dark fill (`#35418f`) with
  light text on it (`#f4f2ff`), a pale indigo for accent text (`#9097c1`), and an indigo-tinted
  selection (`#181c2f`). The web console uses **amber** (`#f59e0b`) instead.
- **Status and labels.** Green `#3fb950`, red `#e0705a`, warm yellow `#c9a86a`, cyan `#22d3ee`,
  violet `#a78bfa`, blue `#2f9dff`, with 12% tints for chips.
- **Shape.** Small radii: 2–4 px for chips, controls and cards in the console; 7 px toolbar
  controls, 8 px labels and an 11 px window in the desktop app. Shadows are deep and black
  (`0 24px 60px` at 50–60%).
- **Type.** IBM Plex Sans for UI and IBM Plex Mono for numbers, with tabular numerals and wide
  letter-spacing on small capitals. Its sizes (11–13 px for most text) are already close to
  Snail's, so no type-scale change is needed.
- **Geometry.** A 52 px toolbar (the same as Snail's titlebar), a 228 px sidebar (Snail: 232) and
  26–30 px rows.

### How Snail's themes work today

- `snail-ui/src/theme.rs` holds `LIGHT` and `DARK` as one `Colors` struct each, plus `Radii`,
  `Metrics` and shadows in a `Theme`. Views never write raw colours; they read tokens.
- `snail/src/style.rs` has `ThemePref { System, Light, Dark }`, picks a `Mode`, and installs the
  `Theme` plus a mapped gpui-kit theme as a global. Settings → Appearance and the Cycle appearance
  command (`shell.rs`) list the choices.
- `snail-ui/src/text.rs` maps every text role to a `Family` (`Ui`, `Serif`, `Mono`) that
  `style::family` resolves to Instrument Sans, Newsreader and DM Mono.
- Tests in `theme.rs` check contrast floors, surface order, and that borders are translucent.

### Token mapping

| Snail token | Blackbird source | Value |
|---|---|---|
| `desk` | `bg/canvas` | `#0b0c0d` |
| `canvas` | `bg/app` | `#101214` |
| `chrome` | `bg/desktop-toolbar` | `#131619` |
| `sunken` | `bg/desktop-sidebar` | `#16191c` |
| `card` | `bg/elevated` | `#1a1e22` |
| `ink` | `text/primary` | `#e8eaed` |
| `body_ink` | `text/body` | `#d6d9dd` |
| `secondary` | `text/secondary` | `#b6bbc1` |
| `muted` | `text/muted` | `#9aa0a7` |
| `soft` | `text/dim` | `#8b9199` |
| `faint` | `text/faint` | `#7c828a` (4.84:1 on canvas, so it passes AA) |
| `accent` (accent-coloured text, links) | `accent/text-indigo` | `#9097c1` (6.60:1) |
| `accent_fill` *(new)* | `accent/alternate-indigo` | `#35418f` |
| `on_accent` *(new)* | `text/on-accent-light` | `#f4f2ff` (8.24:1 on the fill) |
| `accent_hover` | fill lightened, as Blackbird's `control_hover` step | to be measured |
| `accent_tint` | `indigo/selection` | `#181c2f` |
| `accent_tint_deep` | `indigo/sidebar-active` | `mix(indigo, bg/panel, 0.3)` |
| `accent_text` | `accent/text-indigo` | `#9097c1` (5.93:1 on the tint) |
| `border_hairline` | `border/subtle` | white at 14/255 |
| `border_soft` | `border/row` | white at about 20/255 |
| `border` | `border/default` | white at 25/255 |
| `border_strong` | `border/strong` | white at 41/255 |
| `search_fill` | `bg/control` | white at 14/255 |
| `toggle_off` | `border/checkbox` | `#3a3f45` |
| `caret` | `text/faint` | `#7c828a` |
| `danger`, `classes` | `status/error` | `#e0705a` |
| `ok`, `work` | `progress/complete` | `#3fb950` |
| `syncing`, `home` | `status/warn` | `#c9a86a` |
| `personal` | `accent/alternate-blue` | `#2f9dff` |
| `birthdays` | `label/apps` | `#a78bfa` |
| `offline` | `status/stopped` | `#5d6369` |
| `*_tint` | the same colour at 12% | alpha 31/255 |

Snail keeps borders translucent (white over the ground) so they look right on every surface;
the values above are Blackbird's opaque greys converted to the alpha that gives the same colour on
`canvas`.

### The one structural change: a separate accent fill

Snail uses one `accent` colour for both accent **text** and **filled** controls (New message,
primary buttons, today in the calendar, 16 places), and paints the label on a fill either in
`canvas` (shell, compose) or in hard-coded white (`TextColor::Inverted`). Blackbird's indigo cannot
do both jobs: `canvas` text on the indigo fill is 2.06:1. So:

- Add `accent_fill` and `on_accent` to `Colors`. In `LIGHT` and `DARK` they equal today's values
  (`accent`, and the label colour each place uses now), so Light and Dark do not change.
- Change the 16 `.bg(colors.accent)` fills to `accent_fill`, and both `canvas`-on-accent labels
  and `TextColor::Inverted` to `on_accent`.

This also makes the amber variant possible later. Amber needs dark text on its fill (white on
amber fails), which is exactly what `on_accent` expresses.

### Product decisions (owner, 2026-12-03)

- **Accent: indigo**, as Blackbird's own desktop theme of that name uses (decided). Amber can be a later
  variant once `accent_fill`/`on_accent` exist.
- **Type (decided): IBM Plex Sans and Mono for UI and monospace roles; keep Newsreader** for message bodies,
  notes and signatures. Blackbird has no serif, and reading long mail in a sans is a different
  product choice from adopting a palette. Blackbird bundles Plex Sans Regular and SemiBold and Plex
  Mono Regular and Medium (OFL); Snail also needs **Plex Sans Medium**, since it uses weight 500
  widely.
- **Shape: Blackbird desktop radii.** Window 11, buttons 7, chips and labels 8, controls, cards and
  menus 4, micro 2. Layout metrics (pane widths, titlebar) stay Snail's.
- **Picker:** `ThemePref` gains `Blackbird` (serialised as `"blackbird"`). Settings → Appearance
  lists System, Light, Dark, Blackbird; Cycle appearance goes System → Light → Dark → Blackbird.
- **HTML mail** keeps its white page ground (E6), as in Dark.

### Stories

- [x] **22.1 — Split the accent.** Add `accent_fill` and `on_accent` to `Colors`, set them in
  `LIGHT`/`DARK` so nothing changes visually, and move the 16 fills, the `canvas` labels and
  `TextColor::Inverted` onto them. Screenshot Light and Dark before and after.
- [x] **22.2 — The Blackbird palette.** Add `BLACKBIRD` and `BLACKBIRD_THEME` to `theme.rs` from the
  mapping above, each value commented with its `tokens.json` name. Make the contrast, surface-order
  and translucency tests run over all three themes; turn "faint is below AA" into a per-theme fact
  (it is true for Light and Dark, false for Blackbird).
- [x] **22.3 — Radii per theme.** `Theme` already carries `Radii`; give Blackbird its own. Audit
  the few views that hard-code a radius instead of reading `palette.radii`.
- [x] **22.4 — Fonts per theme.** Make `style::family` resolve through the active theme, so
  Blackbird maps `Ui → IBM Plex Sans` and `Mono → IBM Plex Mono` and leaves `Serif` alone. Bundle
  the Plex files with their licence in `assets/fonts/LICENSES.md`. Check letter-spaced roles
  (E1.5) still measure correctly with Plex.
- [x] **22.5 — Choose it.** `ThemePref::Blackbird`: pin dark native chrome, map the gpui-kit
  component theme from the Blackbird colours, add it to Settings → Appearance and the cycle
  command, and keep older settings files loading.
- [x] **22.6 — Keep it in sync.** A test that reads a vendored copy of Blackbird's `tokens.json`
  (or a checked-in subset) and fails if a mapped value drifts, with a note on how to refresh it.
- [x] **22.7 — Check every screen.** Mail (list, reading, compose, palette, fallback menu),
  calendar (all five views, editor), settings and onboarding, at 1× and 2×. Compare with
  Blackbird's `docs/design/desktop.dc.html` for ground, borders and selection.

*Done 2026-12-03 on `blackbird-theme`. Differences from the plan above: Blackbird's borders are
slightly blue, so its translucent borders use a blue-grey (`#787c8c`) rather than white to land on
the same greys; Radii gained `panel` (Settings' account cards) and `modal` (palette and event
editor), so those stop hard-coding corners; Blackbird now bundles Plex Sans Medium, so nothing was
downloaded. Two things changed in Light and Dark on purpose: the New message label is drawn in the
on-accent colour (it used the grey secondary text, about 2:1 on the blue), and its `+` icon now
shows (an svg takes its own text colour, and it had none). The event editor's corner went from 14
to 13 px to match the palette. Found, not fixed: Dark's white-on-blue buttons are 3.29:1, below AA
for 12 px text; `filled_button_labels_are_readable` pins it.*

### Acceptance criteria

- Light and Dark look exactly as before (22.1 is a pure refactor for them).
- Blackbird can be chosen from Settings and from Cycle appearance, survives a restart, and switches
  live without reopening windows.
- Every text pair Snail checks clears 4.5:1 in Blackbird, and the token-sync test passes.
- No view paints a raw colour; every Blackbird value traces back to a `tokens.json` name.

### Out of scope

- ~~A light Blackbird variant (Blackbird has none).~~ Added on request as **Blackbird Light**
  (owner, 2026-12-03): derived from the dark tokens, same indigo, Plex and corners; status hues
  darkened to read on white, and `faint` raised to AA like Blackbird's.
- Blackbird's amber web-console accent, until someone asks for it (22.1 makes it a small change).
- Changing Snail's layout metrics or type scale to Blackbird's table density.
