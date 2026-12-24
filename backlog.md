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
uncompressed length. New incoming Gmail messages use zstd with a frame checksum, at the level E23
configures (level 9 by default; this epic originally chose 3). Reads auto-detect legacy
uncompressed objects and return exactly the original bytes. Decompression is bounded by the
recorded length and the provider's message-size metadata; malformed, oversized, truncated, or
checksum-invalid objects are reported as corrupt rather than passed to the MIME or PGP parser.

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

- [x] **20.1 — Persist the per-account history policy.** Add the typed setting, backward-compatible
      JSON defaults, Settings model plumbing, and tests for missing, valid, and invalid values.
      Done (2026-12-04): `OfflineHistory {RecentDays(u32), All}` in snail-core, stored per account
      in the `offline-history` settings section, read leniently (missing, `0` or unreadable → 30
      days); `SyncOptions::for_history` replaces the hard-coded default per Gmail account.
- [x] **20.2 — Add the account UI.** Render Last 30 days / All mail, confirmation copy, pause and
      resume controls, progress, measured storage, and accessible status text.
      Done: Settings → Accounts card for each Gmail account: Last 30 days / All mail, the
      confirmation, Pause / Resume / Retry, progress, measured storage, and Remove downloaded
      history. Status is plain text (GPUI has no accessibility tree to annotate yet).
- [x] **20.3 — Split live sync from historical backfill.** Establish the live Gmail cursor first
      and run a separately persisted, newest-first historical job so new messages never wait for
      the archive to finish.
      Done: the job keeps its own `sync_state` row (`gmail-history`) and only runs once the live
      cursor exists. A live pass ends with one slice, and between passes `SyncHub` runs quiet
      history-only jobs, which never touch the live cursor or the sync status.
- [x] **20.4 — Make full enumeration resumable and unbounded.** Remove the date term for All mail,
      page until Gmail is exhausted, checkpoint every slice, deduplicate existing IDs, tolerate
      messages deleted between list and fetch, and restart cleanly after a query change.
      Done: `history_step_with` (unit-tested against a fake Gmail): no date term (`-in:chats`, or
      the mailbox selection), pages to the end, checkpoints every 50, skips stored ids, counts
      vanished ones, and restarts after a query change or an expired page token.
- [x] **20.5 — Implement the versioned zstd object envelope.** Hash uncompressed bytes, write zstd
      at the configured level (E23.1: level 9 by default, was level 3 here) with checksum, keep raw
      when compression would grow the object, transparently read both new and legacy formats, and
      enforce decompression limits.
      Done: a 16-byte header (`\x89SNLOB\r\n`, version, codec, level, length) plus one checksummed
      zstd frame at level 9 (Fast 3 / Balanced 9 / Smallest 19 in Settings → Advanced). Objects are
      kept raw when that is smaller, legacy files are read as they are, every read is
      hash-verified, and output is bounded by the recorded length.
- [x] **20.6 — Route Gmail imports through compressed storage.** Preserve exact RFC 822 bytes and
      keep MIME parsing, HTML rendering, PGP verification/decryption, attachment access, search,
      reply, forward, and resend behavior unchanged.
      Done: every writer already went through `CacheStore::put`/`get`, so imports, drafts, the
      outbox and feeds are all compressed. `tests/e20_storage.rs` proves HTML, inline images, large
      attachments and the GnuPG/Thunderbird multipart/signed fixtures read back byte-identical with
      identical canonical signed entities. There is no cryptographic round trip, because Snail has
      no key-generation fixture.
- [x] **20.7 — Migrate existing raw-message objects.** Add a resumable low-priority converter with
      atomic replacement, reference deduplication, round-trip/hash verification, progress, and
      crash-restart tests.
      Done: `migrate_objects_step` walks every object (a superset of Gmail `raw_hash`) in hash
      order, 64 at a time every 0.5 s from 20 s after launch. It verifies each round trip before an
      atomic replace and keeps its cursor in `meta`, with resume tests. Checked in the app: 150
      legacy objects, 1.43 MB → 176 KB. There are no literal kill-at-fsync tests; atomicity comes
      from `atomic_write` and its own tests.
- [x] **20.8 — Protect retained mail from cache maintenance.** Narrow Clear cache to transient
      data, add a separately confirmed Remove downloaded history action, and make reference-aware
      garbage collection safe for shared objects and pending sends.
      Done: Clear cache drops aliases, unreferenced objects and stale temp files (with a 15-minute
      grace). Mail, drafts, queued sends and feed articles stay. Remove downloaded history is
      confirmed separately, deletes local mail older than 30 days and the objects only it used, and
      never queues a Gmail operation. Account removal now shares the same reference-aware GC.
- [x] **20.9 — Add resource and lifecycle controls.** Prioritize live activity, bound memory and
      worker concurrency, pause on low disk, and resume across offline, sleep, auth refresh,
      process restart, and application upgrade.
      Done: the free-space check (`disk.rs`: statvfs / GetDiskFreeSpaceExW) pauses below max(2 GiB,
      5%) until Resume. History only runs when no live sync is due, imports stay batch-bounded, and
      every slice is durable. Schema v16 adds a `(mailbox_id, unread)` index after the benchmark
      found mailbox recounts growing with the store. Sleep/wake and a real auth refresh were not
      exercised by hand.
- [x] **20.10 — Surface honest storage telemetry.** Report discovered/processed message counts,
      logical bytes, physical bytes, ratio, migration progress, and failures per account.
      Done: per account, discovered/processed/downloaded/skipped/vanished counts, original vs
      on-disk bytes and ratio, plus a measured total per account; in Advanced, totals for every
      object and the migration's progress. Failures are shown on the card.
- [ ] **20.11 — Verify at mailbox scale.** Add a synthetic benchmark of at least 500,000 messages
      plus an opt-in live Gmail soak test; record throughput, peak RSS, SQLite size, object-store
      size, restart time, and foreground interaction latency.
      Partly: `tests/e20_bench.rs` runs the real history state machine over a synthetic Gmail
      (default 500k, with a restart halfway) and reports throughput, peak RSS, SQLite size,
      object-store size and ratio, restart time, message-open latency and the migration rate
      (results below). The opt-in live Gmail soak test is not written yet.
- [x] **20.12 — Document recovery and limits.** Explain that Gmail is the source of truth, this is
      not a backup, Spam/Trash behavior, expected poor savings for compressed attachments, disk
      pause behavior, and how to remove or rebuild the local archive.
      Done: `docs/OFFLINE_HISTORY.md`.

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
- A trained zstd dictionary or cross-message solid archive: now E23 (monthly packs, optional
  dictionaries), with xz in E24 and the deciding benchmark in E25.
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
- **HTML mail** keeps its white page ground (E6), as in Dark. *(Changed 2026-12-24, backlogv2
  S5.3: mail that brings its own dark colours is shown in them; the rest stays on white.)*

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


## E23 — Mail archive: decades of mail, compressed, on this computer

### Summary

Keep every message of a mailbox on this computer, for decades, in as little space as is
reasonable, without making a message slower to open. E20 brings the complete Gmail history down
and stores each raw message as its own zstd object. This epic builds the long-term layer on top:

- **zstd level 9 by default** for every stored message, recent or old, with the codec and level
  configurable in Settings → Storage.
- **Monthly archive packs.** Once a month is old enough to have settled, its messages move out of
  loose per-message objects into one pack file per account and month, made of independently
  decompressible frames. A pack compresses several times better than loose objects (measured
  below) and one message still opens by decompressing a single small frame.
- **Full history for every account kind**, not only Gmail: iCloud and other IMAP mailboxes drop
  their `SINCE` window when the account is set to All mail.
- **The archive stays the user's:** verify it, repair it from the provider, and export it to
  mbox or `.eml` without Snail.

E24 adds xz as an optional "smallest" codec for packs. E25 benchmarks all of this against the
owner's complete Gmail mailbox once it is downloaded, and its results set the shipped defaults.

### Why

Snail downloads 30 days today (`newer_than:30d` for Gmail, `SINCE` for IMAP), and stores each
raw message uncompressed (`snail-core/src/cache.rs` writes plain files named by SHA-256). That
keeps a laptop's cache small, but it means mail older than a month is not searchable or readable
offline, and a full mailbox would be stored at its full size.

Mail is very compressible, and much more so in bulk: newsletters, receipts and notifications
repeat the same templates thousands of times, and one message alone cannot exploit that.

### What the numbers say (owner's cache, 2026-12-04)

Measured with the `zstd` and `xz` command-line tools on the owner's current cache: 5,402
objects, 522.6 MB of raw RFC 822 mail, median message 84 KB, p90 149 KB, largest 9 MB; objects
over 1 MB are only 3% of the bytes. Per-message sizes include the same "store raw if it would
grow" rule the E20 envelope uses. Times include starting a process per file, so they are only
rough.

| Layout | Codec | Size | Ratio |
|---|---|---|---|
| One object per message | none | 522.6 MB | 1.00× |
| | zstd -3 (E20's plan) | 128.9 MB | 4.05× |
| | **zstd -9** | **119.5 MB** | **4.37×** |
| | zstd -9 + trained dictionary (110 KB, 2,000 samples) | 108.6 MB | 4.81× |
| | zstd -19 | 111.5 MB | 4.69× |
| | xz -6 / xz -9e | 109.1 / 108.4 MB | 4.79× / 4.82× |
| One solid stream (upper bound for packs) | zstd -9 | 101.4 MB | 5.16× |
| | zstd -19 --long=27 | 73.5 MB | 7.11× |
| | xz -9e | 72.8 MB | 7.18× |

Decompression of the solid stream: zstd about 2,300 MB/s, xz about 320 MB/s (single thread).

What this suggests, to be confirmed by E25 at full-mailbox scale:

- zstd -9 is a good default for loose objects: 8% smaller than -3 for little extra time.
- Per message, a trained dictionary gets zstd -9 to xz -9e's size at seven times xz's
  decompression speed. xz is not worth it for single messages.
- The big win is grouping: a month compressed as a whole is about 40% smaller than the same mail
  compressed message by message. Packs with long-range matching are where xz earns its place.
- The owner's cache is on ZFS, which already compresses: those 522.6 MB take 215 MB on disk.
  Snail's savings must be measured as physical blocks against that baseline, and Snail's
  compressed objects will not shrink further on such a filesystem.

### Product decisions (recommended defaults, for the owner to confirm)

1. **Codec default: zstd level 9** for all stored mail (owner's request). Configurable from
   zstd 1–19 and, with E24, xz presets 0–9 and "extreme" for packs only.
2. **History default.** All mail becomes the default for new accounts once E25 shows backfill
   time, disk use and responsiveness are acceptable on the owner's mailbox; until then it is
   offered at account setup with a size estimate, and 30 days stays available.
3. **When a month is packed:** 60 days after it ends, so the month a user is still triaging stays
   as loose objects that are cheap to change.
4. **Frame size in packs:** about 1 MiB of uncompressed mail per frame, subject to E25 (it trades
   ratio against open latency).
5. **A changed codec or level** applies to new writes at once; existing packs are rewritten by a
   background "Recompress" job the user starts, never silently.
6. **Gmail and IMAP stay the source of truth** for flags, labels and deletion. The archive is a
   local replica that can be exported, not a backup service.

### Architecture

#### Two tiers

- **Loose objects (hot):** E20's versioned envelope, one zstd frame per message, at the
  configured level. New mail, drafts, the outbox and recent months live here.
- **Packs (cold):** `archive/<account-id>/<YYYY-MM>.snailpack`. A pack is a sequence of frames,
  each an independently decompressible zstd (or, with E24, xz) frame holding several whole
  messages back to back, followed by a seek table (the zstd seekable format's layout) and a
  footer carrying a magic number, format version, codec, dictionary id and checksums.

SHA-256 of the uncompressed message stays the identity (`message.raw_hash`), so nothing that
reads mail changes. A new table maps each hash to where its bytes live:

```text
archive_pack(id, account_id, month, path, codec, level, dict_id, frames, bytes_logical,
             bytes_physical, created_at, verified_at)
archive_entry(raw_hash, pack_id, frame, offset, length)   -- offset within the frame
archive_tombstone(pack_id, raw_hash, deleted_at)
```

`CacheStore::get(hash)` looks for a loose object first, then an `archive_entry`, decompresses
that one frame, checks the SHA-256 of the slice and returns the bytes. A small LRU of
decompressed frames (16 MB) makes reading through a thread cheap.

#### Packing, safely

The packer is a low-priority background job, like E20's backfill. For one account-month:

1. Read the month's loose objects in `internal_date` order (related mail compresses together).
2. Write frames to a temporary pack, fsync it, and read it back to verify every hash.
3. Rename it into place, then in one SQLite transaction insert its `archive_entry` rows.
4. Only after commit, delete the loose objects it replaced (if they are not referenced elsewhere).

A crash at any step leaves either the loose objects or a complete pack with its index, never a
message that cannot be read. On start, an orphan pack with no index rows is deleted; loose
objects that an index already covers are deleted.

#### Change after packing

Labels, flags and folders live in SQLite and never touch a pack. When a packed message is deleted
or expunged, its hash gets a tombstone; when a pack's tombstoned bytes pass 25%, the packer
rewrites it. A packed message that is edited (drafts never are) becomes a new loose object.

#### Dictionaries

Optionally (story 23.7), each account trains a zstd dictionary from a sample of its own mail. It
is stored versioned (`archive_dict`), referenced by id from packs and envelopes, and never
deleted while referenced. Within 1 MiB frames a dictionary matters less than for loose objects;
E25 decides whether it is worth its complexity.

#### Resources

Packing and recompression yield to live sync, sends, search and message opens; they use one
worker thread by default, bounded memory (a frame at a time plus the zstd window), and pause on
battery and on low disk, using E20's floor. Compressing at level 9 runs off the UI thread like
every other store operation.

### Stories

- [x] **23.1 — A storage codec setting.** A typed `StorageCodec { Zstd { level }, Xz { preset,
      extreme } }` in settings, default `Zstd { level: 9 }`, with invalid values rejected and a
      missing value meaning the default. Settings → Storage shows it as Balanced (zstd 9), Faster
      (zstd 3), Smaller (zstd 19) and Custom; Smallest (xz) comes with E24.
      *Done:* `StorageCodec` in `crates/snail/src/settings.rs`, tagged by codec so E24 adds
      xz without a new settings version; an unknown codec or a level outside 1–19 reads as the
      default. Settings → Storage offers Faster, Balanced, Smaller and Custom (− / + steps).
- [x] **23.2 — Loose objects use the configured level.** E20.5's envelope writes at the setting
      (zstd 9 by default) rather than a fixed level 3; the envelope records codec and level.
      *Done in E20.5:* the envelope records codec and level; the setting feeds
      `CacheStore::set_level` at launch and on change.
- [x] **23.3 — Pack format.** Writer and reader for `.snailpack`: seekable frames, seek table,
      footer, per-frame checksum, codec and dictionary id; golden fixtures; reads reject
      truncated, oversized, unknown-version and wrong-hash packs as corrupt.
      *Done:* `crates/snail-core/src/archive/pack.rs`. Frames of about 1 MiB, then a frame and
      entry table and a 48-byte footer (magic, version, codec, level, counts, table offset and
      SHA-256 prefix). Snail's own table rather than the zstd seekable layout: the SQLite index is
      the seek table in practice, and the file's table lets Verify and recovery work without it.
      Tests cover round trips, large messages and rejection of truncated, future-version,
      foreign and bent packs; no golden files yet. Dictionary id is reserved for 23.7.
- [x] **23.4 — Index and read path.** Migration for `archive_pack`, `archive_entry` and
      `archive_tombstone`; `CacheStore::get` reads loose then packed bytes, verifying the hash;
      a bounded frame cache. MIME, HTML, PGP, attachments, reply and forward see identical bytes.
      *Done:* schema v17; `ArchiveReader` (own read-only connection, 16 MB frame LRU) behind
      `CacheStore::get`, loose first. A damaged loose copy falls back to a good packed one.
- [x] **23.5 — The packer.** Packs settled months per account, oldest first, crash-safe in the
      order above, resumable, at low priority, with progress in Settings → Storage.
      *Done:* `Store::pack_step`, run by the app's archive job every 2 s while there is work and
      every 5 min otherwise, waiting on battery and under E20's disk floor. Messages go in date
      order; the oldest month of a running Gmail history download waits. Crash order as above;
      `Store::recover_archive` runs at launch. `snail archive pack` runs it by hand.
- [x] **23.6 — Deletion and compaction.** Tombstones on delete and expunge; compaction past 25%
      dead bytes; reference-aware garbage collection that never drops an object a message, a
      draft or a pending send still points at.
      *Done:* tombstones are worked out at each compaction pass from entries no message uses
      (and cleared if the message comes back), rather than written on every delete path.
      Compaction merges a month's packs (late mail), drops dead bytes past 25%, never drops an
      entry a queued operation needs, and stops if a live damaged message has no good copy.
      Removing an account copies out messages another account shares before its packs go.
- [ ] **23.7 — Per-account dictionaries** *(gated on E25)*. Train, version, store and use a zstd
      dictionary for loose objects and packs; retrain when the mail mix drifts; old dictionaries
      kept while referenced.
- [x] **23.8 — Recompress.** When the codec or level changes, Settings offers *Recompress
      archive* with an estimate; the job rewrites packs one at a time, can be paused, and never
      leaves a month unreadable.
      *Done:* Settings → Storage offers Recompress with a size and time estimate when packs are
      at another level; it runs in the archive job one month at a time, with Pause and Resume,
      and shows live progress. Checked on a scratch profile: 68 packs rewritten 9 → 19, Verify
      clean, and an mbox export byte-identical before and after.
- [x] **23.9 — Full history for IMAP accounts.** iCloud and other IMAP accounts get the same
      Offline history choice as E20's Gmail; All mail drops `SINCE`, walks every enabled folder by
      UID ranges, resumes across restarts and survives `UIDVALIDITY` changes.
      *Done:* All mail on an iCloud account walks every enabled folder's older UIDs, newest
      first, after every folder's new mail and only once its live cursor is complete; the
      `imap-history` state resumes across restarts and restarts on a new UIDVALIDITY. Tested
      against Dovecot (`all_mail_walks_older_messages_after_new_ones_and_resumes`), not yet
      against iCloud itself.
- [x] **23.10 — Verify and repair.** *Verify archive* (Settings and `snail-cli archive verify`)
      decompresses everything and checks every hash; a damaged message is fetched again from the
      provider and repacked, and anything that cannot be repaired is listed by subject and date.
      *Done:* Verify in Settings and `snail archive verify [--repair]` checks every pack and
      loose object and lists damage by subject and date. Repair fetches Gmail messages by id and
      iCloud messages by folder and UID (every folder holding a copy), keeps a copy only if its
      SHA-256 matches, and rewrites the packs that held them. Tested against Dovecot with a
      damaged loose object and a damaged pack; Gmail repair is not yet tested against live
      Gmail. A copy whose UIDVALIDITY changed since it was stored is reported as unrepaired.
- [x] **23.11 — Export.** `snail-cli archive export --mbox|--eml <dir>` and a Settings button
      write an account, a folder or a date range as standard mbox or `.eml` files, so decades of
      mail are never locked into Snail's format.
      *Done:* `snail archive export --mbox <file> | --eml <dir>` with `--account`, `--mailbox`,
      `--since`, `--until` (`snail-cli` forwards it on Windows), and Export all mail… in
      Settings → Storage. mboxrd quoting, LF endings. A 3,000-message export reads back with the
      same count in Python's `mailbox`; not yet opened in Thunderbird.
- [x] **23.12 — Honest storage numbers.** Settings → Storage shows, per account and per year:
      messages, logical size, size on disk (allocated blocks, so filesystem compression shows),
      ratio, loose versus packed, SQLite and search index size, and what the packer is doing.
      *Done:* Settings → Storage shows per account and year: messages, original size, size on
      disk from allocated blocks, ratio, packed versus loose; the database with its message and
      search-index parts (`dbstat`); and what the packer is doing. Also `snail archive status`.

### Acceptance criteria

- With the default setting, every newly stored message is zstd level 9 compressed (or raw where
  that is smaller), and reads return byte-identical RFC 822 content.
- Months older than the packing age end up in packs; opening a packed message stays within the
  existing message-open budget (E25 sets the number) and needs no network.
- Killing Snail at any point while packing, compacting or recompressing loses no message and
  leaves no orphan after the next start.
- A deleted message disappears from the UI at once and its bytes go at the next compaction.
- Changing the codec affects only new writes until the user chooses Recompress.
- Verify finds a deliberately damaged frame, and repair restores it from the provider.
- An exported mbox of a whole account opens in Thunderbird with the same message count.
- Search, PGP verification and attachments behave the same for loose and packed mail.

### Out of scope

- Compressing SQLite or the search index (E25.4 measures whether the stored `body_text` copy
  should go instead).
- Deduplicating attachments across messages (a later epic if E25 shows it matters).
- Encrypting the archive at rest; that is the operating system's disk encryption for now.
- Cloud backup or sync of the archive between computers.

### Likely implementation areas

- `crates/snail-core/src/cache.rs` — envelope, codec setting, read path, frame cache.
- `crates/snail-core/src/archive/` (new) — pack writer/reader, packer, compaction, dictionaries,
  verify and export.
- `crates/snail-core/src/store/schema.rs` — the archive tables.
- `crates/snail-services/src/sync.rs`, `icloud_mail.rs` — full history for IMAP, scheduling.
- `crates/snail/src/settings_view.rs` — Settings → Storage.
- `crates/snail/src/bin/snail-cli.rs` — `archive verify`, `archive export`.


## E24 — xz as an optional archive codec

### Summary

Offer xz (LZMA2) as a **Smallest** choice for archive packs, for people who would rather spend
CPU than disk on decades of mail. In the measurements above xz -9e beats zstd only slightly in
packs (72.8 MB against 73.5 MB for zstd -19 with long-range matching) and decompresses about
seven times slower, so it is never the default and never used for loose objects; E25 decides
whether it ships at all.

### Product decisions (recommended, for the owner to confirm)

- xz only for packs. Loose objects stay zstd, because they are opened most and rewritten soonest.
- Offered as *Smallest (xz, slower to open old mail)* in Settings → Storage, presets 0–9 plus
  extreme, default preset 9.
- Every pack records its codec, so a store can hold zstd and xz packs at once and switching is
  just Recompress (23.8).

### Supply chain

xz's own project was compromised in 2024 (CVE-2024-3094, the liblzma backdoor). The codec must
come from a pinned, reviewed source: prefer a pure-Rust implementation if E25 shows it is fast
enough, otherwise a pinned `liblzma` crate built from vendored, checksum-verified source rather
than the system library. Either way it goes through `deny.toml` and gets a fuzz target.

### Stories

- [x] **24.1 — Choose and pin the implementation.** Compare a pure-Rust xz crate against
      `liblzma` bindings for ratio, speed and maintenance; record the choice and its provenance;
      add it to `deny.toml` with an exact version.
      *Done 2026-12-04: `lzma-rust2 =0.26.0`, features `std` + `encoder` only. Without its
      `optimization` feature the crate is `#![forbid(unsafe_code)]`. Spike on 50 MB of real mail,
      1 MiB frames: zstd 9 4.80×, zstd 19 5.26×, lzma-rust2 raw LZMA2 preset 9 5.46× (9e 5.53×),
      the same bytes as liblzma 9. It decodes at about 186 MB/s against zstd's 2,150, so one
      frame opens in 6 ms against 0.5 ms; liblzma took 5 ms. The alternatives: liblzma is C from
      the project behind the 2024 backdoor; xz-native was a month old (2.4k downloads, 65
      unsafe blocks). lzma-rust2 had 39M downloads, and its 16 unsafe blocks are all behind
      `optimization`. Turning `optimization` off cost nothing measurable. `deny.toml` bans
      lzma-sys, liblzma-sys, liblzma and xz2, and lzma-rust2's `optimization` feature; CI runs
      `cargo deny check bans`.*
- [x] **24.2 — xz frames in packs.** Each pack frame is one xz block with its own index entry, so
      a single message still needs only one block decompressed; the footer records the codec.
      *Done: each frame is a raw LZMA2 stream; the pack's checksums already cover it, so the xz
      container's own headers and CRCs would only add bytes. The footer and `archive_pack` record
      the codec: 1 is zstd, 2 is xz. The level byte holds the preset, plus 0x80 for extreme. The
      dictionary is capped at the frame's size. Decoding stops one byte past the frame's
      recorded length.*
- [x] **24.3 — The setting.** Smallest (xz) in Settings → Storage with the slower-open warning and
      the estimate from E25; xz applies to packs only.
      *Done: a Smallest pill (xz 9) with preset −/+ and Extreme, and a warning that uses the
      spike's numbers until E25 measures a whole mailbox. Loose objects stay at zstd 9.
      `storage.json` gains `{"codec":"xz","preset":9,"extreme":false}`.*
- [x] **24.4 — Mixed stores.** Reading, verifying, exporting and compacting work across zstd and
      xz packs in one store; Recompress converts in either direction.
      *Done: each pack is read with its own codec, and compaction keeps it unless Recompress has
      a target. Covered by `a_store_holds_zstd_and_xz_packs_and_recompresses_either_way`. On the
      E23 scratch profile, 68 zstd 19 packs went to xz 9; Verify was clean and the mbox export
      was byte-identical.*
- [x] **24.5 — Fuzz both decoders.** Fuzz targets for the pack reader with zstd and xz frames
      (`fuzz/`), run in CI for a fixed time.
      *Done: `fuzz/fuzz_targets/pack_read.rs` reads arbitrary files as packs, then seals
      arbitrary frame bytes into a well-formed pack for each codec so they pass the checksums
      and reach the decoders. CI runs it for 2 minutes. Fuzzing found no crash, but it led to two
      reader fixes: a frame offset that could overflow, and Verify holding every decompressed
      frame at once.*

### Acceptance criteria

- A store with xz packs reads, searches, verifies and exports exactly like a zstd one.
- Opening a message from an xz pack stays within the budget E25 sets for the slow tier.
- The xz dependency is exactly pinned, built from vendored source, and passes `cargo deny`.


## E25 — Benchmark the archive on a complete Gmail mailbox

### Summary

Once the owner's complete Gmail mailbox is downloaded (E20 All mail), measure everything this
archive design trades off, on that real mail, and use the results to set E23's and E24's
defaults. A synthetic 500,000-message run (E20.11) keeps guarding against regressions
afterwards.

### Stories

- [x] **25.1 — `snail-cli archive bench`.** Read-only: copies nothing out of the store and writes
      only to a temporary directory. For each candidate (zstd 3, 9 and 19, zstd 9 with a
      dictionary, zstd 19 with long-range matching, xz 6 and 9e) and each layout (loose, and
      packs with 256 KiB, 1 MiB and 4 MiB frames) it reports: bytes on disk, compression and
      decompression MB/s, CPU time, peak memory, and the time to open one message cold and warm
      (p50, p95, p99 over a random sample). Output as JSON plus a Markdown table for `BENCH.md`.
      *Done: `snail-core/src/archive/bench.rs`. It measures a 256 MB sample unless given `--all`.
      `BENCH.md` has a run on synthetic mail, which shows the tool works but decides nothing: the
      defaults wait for a run on real mail.*
- [ ] **25.2 — Record the full download.** For the complete Gmail backfill: messages and bytes,
      wall time, messages per second over time, Gmail 429s and retries, CPU, and disk at the
      end, split into the live and historical jobs.
- [ ] **25.3 — Responsiveness while working.** With backfill, packing and recompression running,
      measure message open, list scrolling (`--bench-mail-scroll`) and search latency against
      their existing budgets.
- [ ] **25.4 — Where the disk goes.** Split total use into packs, loose objects, SQLite, the FTS
      index and the stored `body_text`; decide whether the plain-text copy should stay now that
      raw mail is always available.
- [ ] **25.5 — The filesystem's part.** Measure on the owner's ZFS (which already compresses)
      and on a plain ext4 or APFS volume: physical blocks for raw, Snail-compressed and packed
      mail, so the UI and the defaults reflect real savings, not double counting.
- [ ] **25.6 — Decide and record.** A dated decision in `BENCH.md` and in E23/E24: the default
      codec and level, pack frame size, packing age, whether dictionaries and xz ship, and the
      open-latency budget for packed mail; then update the defaults in code.
- [ ] **25.7 — Keep it honest.** Turn the chosen numbers into a scaled synthetic benchmark in CI
      (with E20.11) that fails if ratio, open latency or packing throughput regress.

### Acceptance criteria

- Every number behind a default in E23 or E24 traces to a dated run in `BENCH.md`.
- The benchmark never modifies the store, and can be rerun on any account.
- The chosen defaults keep opening packed mail within budget on the owner's machine.


## E26 — Compression activity: an archiver icon, a live log, and a CPU limit

### Summary

Make the work behind E20 and E23 visible and controllable. A small **archiver icon** sits in
the bottom status area. It shows at a glance whether Snail is compressing, paused, or idle.
Clicking it opens a **Compression** modal with:

- a live, console-style log of what is being compressed;
- the totals so far;
- a **CPU use** control that sets how hard compression may work.

### Why

E20 compresses every newly stored message, and a background job rewrites older objects. E23
adds monthly packing and recompression. On a complete mailbox, that is hours of CPU work the
user cannot see. Today the only traces are a line in the log file and a sentence in Settings →
Advanced. Users notice fans and battery drain before they notice savings. They should be able
to see what is happening, see that it is working, and turn it down.

### Where it lives

Snail has no window-wide status bar. The bottom of the mail sidebar holds the sync footer
(`shell.rs`, `sync_footer`), so the icon goes there, at the right of that row. If a window-wide
status bar is added later, the icon moves to it unchanged.

- The icon is a new `Icon::Archiver` (a filing box with a down arrow), 16 px, in the footer's
  muted ink.
- It has four states:
  - **Idle:** muted.
  - **Working:** accent colour with a small activity dot.
  - **Paused** (by the user, low disk, or on battery): a pause badge.
  - **Problem** (a damaged object, a failed rewrite): a danger dot.
- Its tooltip summarises the state, for example "Compressing · 1,204 of 5,402 · 4.2× so far",
  "Paused on battery" or "Idle · 5,402 objects, 4.4×".
- Clicking it, or the `Show Compression Activity` command, opens the modal. The command can be
  reached from the command palette and has a keyboard shortcut.

### The modal

- **Header.** What is running now (new mail, older objects, monthly packs from E23, or
  recompression), progress with counts, and measured totals: originals, on disk, ratio and bytes
  saved. The numbers come from the same counters Settings uses (E20.10), never estimates.
- **Log.** A monospaced, scrolling, console-style view, newest line at the bottom. It follows new
  lines until the user scrolls up, then shows "Jump to latest". Example lines:

  ```text
  14:02:11  new     gmail me@…  2021-03 "Your March statement"   84.2 KB → 19.1 KB  4.4×  zstd 9   3 ms
  14:02:11  migrate 7f3a…c1      legacy object                    212 KB → 61 KB    3.5×  zstd 9   9 ms
  14:02:12  raw     gmail me@…  2019-07 "IMG_2231.jpg"            2.1 MB → 2.1 MB  1.0×  stored raw
  14:02:14  pause   low disk: 1.8 GB free, floor 2.0 GB
  14:02:20  error   9c01…44  hash mismatch; left as is
  ```

  - Each line shows the time, the job, the account, the message's month, and its subject
    truncated, or the object's hash for objects with no message.
  - Then it shows original → stored size, ratio, codec and level, and time taken.
  - Pauses, resumes, errors and settings changes get lines of their own.
- **Log controls.**
  - Filter by job and by errors only.
  - **Hide subjects** shows hashes only, for screenshots.
  - **Copy** copies the visible lines.
  - **Pause / Resume all compression.**
- **CPU use.** Four choices:
  - **Low:** one worker at background priority, and at most 25% of one core averaged.
  - **Balanced** (default): one worker at background priority, with no duty cycle.
  - **Fast:** half the cores.
  - **Maximum:** all cores, for overnight runs.

  Each choice states what it means in a short sentence. A finer **max % of CPU** slider may
  replace the four choices if E25 shows the duty cycle holds its target. The setting applies
  immediately and persists.
- **On battery.** A toggle that drops to Low while on battery power, on by default. The existing
  `system_on_battery()` probe in the scheduler supplies the state.

### Decisions

- **The log lives in memory only.** It is a ring buffer of the last 2,000 lines, kept in the app
  process, and is never written to disk: subjects are private. Warnings and errors still reach
  the rotating diagnostic log, without subjects.
- **Producers publish typed events and never block.** The cache, the history download, the
  migration job and E23's packer send typed `CompressionEvent`s on a bounded channel. If the
  buffer is full, the oldest lines are dropped. A slow or closed modal never slows compression.
- **The CPU limit has three levers:**
  - the number of worker threads;
  - OS priority: `nice` / `SCHED_IDLE` on Linux, the background QoS class on macOS, and
    `THREAD_MODE_BACKGROUND_BEGIN` on Windows;
  - a duty cycle: after a batch that took *t* of CPU time, sleep until the job's average share
    is back under the limit.

  The limit governs background compression only: the object migration, E23 packing and
  recompression. Compressing a message as it arrives stays inline, so new mail never waits;
  at Low its level drops to 3 until the backlog is clear.
- Encoding stays off the UI thread at every setting. The modal only reads counters and the ring
  buffer.

### Stories

- [x] **26.1 — Compression events.** A `CompressionEvent` type (job, account, object hash,
      optional message id, month and subject, sizes, codec, level, duration, outcome) and a
      process-wide bounded publisher. Emitted by `CacheStore::put`, the history download,
      `migrate_objects_step` and, later, E23's packer. Unit tests that a full buffer drops the
      oldest events and never blocks the producer.
      *Done 2026-12-04: `snail_core::activity`. Object lines come from the cache's inline writes
      (job `new`) and the object migration (`migrate`). Month lines come from the archive
      (`pack`, `compact`, `recompress`). Notes cover pauses, CPU level changes and errors. The
      ring keeps 2,000 lines and drops the oldest. A publish is an O(1) push under a lock that
      a reader holds only to copy new lines. Lines carry hashes, not subjects: the window looks
      subjects up by hash (`Store::object_labels`, on the v17 raw-hash index). History
      downloads appear as `new`, because they store through the same cache path.*
- [x] **26.2 — The archiver icon.** `Icon::Archiver` in light and dark themes, placed in the sync
      footer with its four states and tooltip. It updates from the event stream at most 4 times a
      second.
      *Done: `Icon::Archiver`, drawn in Lucide's style and tinted with `currentColor`, so it
      works in both themes. It sits at the right of the sync footer, polls the status at
      4 Hz, and re-renders only when its state changes; the tooltip is built when shown.*
- [x] **26.3 — The Compression modal.** The header totals, the virtualised console log with
      follow mode, filters, Hide subjects and Copy, opened from the icon and from the command.
      It is keyboard accessible: Esc closes it, the log scrolls with the keyboard, and screen
      readers get the state as text.
      *Done: `compression_view.rs`. The header shows what is running and the measured totals
      (loose objects plus packs, re-read every 30 s). The log is a `uniform_list` that follows
      new lines until you scroll up, then offers Jump to latest. It has job filters, Errors
      only, Hide subjects and Copy. It opens from the icon and from Show Compression Activity
      (⌘/Ctrl-Shift-C, View menu, palette). Esc and Close shut it, and the arrows, Page
      Up/Down, Home and End scroll it. GPUI gives screen readers only the text that is drawn,
      so every state is written out in words.*
- [x] **26.4 — Pause and resume all compression.** One switch over migration, packing and
      recompression, persisted across restarts, and shown on the icon. Incoming mail is still
      stored, as above.
      *Done: one switch in `compression.json`. The worker checks it between rounds of four
      objects per worker and between months. Inline storage of new mail is unaffected.
      Checked on the E23 scratch profile: with `paused: true` saved, a queued Recompress to
      xz did not run after a restart, and the log showed "Paused by you".*
- [x] **26.5 — CPU use control.** Implement the four levels with the thread pool, OS priority
      and duty cycle. Persist the choice in a `compression` settings section, applied live
      without a restart. Add the on-battery override.
      *Done: one `snail-compress` thread replaces the separate migration and archive tasks.
      The levers are worker threads for the object rewrite (1, 1, half the cores, all of
      them), OS background priority, and Low's duty cycle, measured with per-thread CPU time
      (`CLOCK_THREAD_CPUTIME_ID`, or `GetThreadTimes` on Windows). Changes apply at once and
      wake the worker. Low on battery is on by default; it replaces E23's skip on battery.*
- [x] **26.6 — Measure the limit.** A test harness that runs migration at each level on a fixed
      corpus and records CPU share (from `getrusage` / the process times), throughput and
      message-open latency. Low must hold near its target, and Balanced must not regress the
      E20.11 foreground numbers. Results go in `BENCH.md` with E25.
      *Done: `snail-core/tests/e26_cpu.rs`, with results in BENCH.md. On 24 threads: Low held
      25% of one core at 15.6 MB/s, Balanced 94% at 57 MB/s, Fast 8 cores, Maximum 16. Opening
      a message took 0.06 / 0.11 ms (p50 / p95) at every level. The comparison with E20.11's
      foreground numbers waits for the 500k run.*
- [x] **26.7 — Privacy and copy.** Subjects only in memory; Hide subjects remembered; the
      diagnostic log gets hashes only. Plain-language text for every state, error and setting.
      *Done: subjects and addresses are only ever in the window's memory, and are not looked up
      while Hide subjects is on (remembered). Notes reach the diagnostic log only as errors,
      and only hashes.*
- [x] **26.8 — Docs.** Extend `docs/OFFLINE_HISTORY.md` with the icon, the modal, what each CPU
      level means, and how to read the log.
      *Done: "Compression activity (E26)" in `docs/OFFLINE_HISTORY.md`.*

### Acceptance criteria

- While a migration or history download is running, the icon shows Working within a second.
  The modal's log shows each object as it is compressed, with true before and after sizes.
- Choosing Low brings Snail's background compression to about 25% of one core within a few
  seconds, and Maximum uses the configured cores. Both take effect without a restart.
- Closing the modal, or never opening it, has no measurable cost on compression throughput.
- Pausing stops all background compression after the current object, and the pause survives
  a restart. New mail is still stored readable.
- No subject or address is ever written to disk by this feature.

### Out of scope

- Charts and history across sessions (the log is the last 2,000 lines of this run).
- Per-account CPU limits.
- Controlling Gmail download bandwidth; E20's quota and concurrency rules still govern it.

## E27 — Xcalibur theme: xxplorer's Dark, its accents and its tints

### Summary

Add **Xcalibur**, the Dark theme of xxplorer and the rest of the xcalibur suite, so Snail reads as
part of that suite. The values come from the suite's shared kit (`mkit_dark` in
`~/Projects/xcalibur/crates/gui/blackbird/src/theme.rs`); `snail_ui::theme::XCALIBUR` names the
kit token beside each one, and `xcalibur_tokens` pins them.

### What it is

- **Colours.** A near-black window (`#080808`) that the titlebar and sidebars sit on, the content
  in a `#161616` panel, `#242424` raised surfaces, text from `#fafafa` down to `#808080` (4.58:1),
  and grey borders that the kit draws opaque and Snail draws as white at the same strength.
- **Shape.** OpenCode's, as xxplorer paints it (`Theme::panels`): the list and reader, the calendar
  grid, the feeds and the Settings page are a rounded 10 px panel set 8 px into the window; the
  sidebars have no edge; selections are a neutral white-over-grey fill with no accent bar.
- **Accent.** Its own blue: `#3b5cf6` fills buttons, toggles and today; `#a2bcff` is links and
  focus. Settings → Appearance also offers xxplorer's eight swatches (Blue, Purple, Pink, Red,
  Orange, Yellow, Green, Graphite). A swatch fills controls exactly, with black or white on it,
  whichever reads, and is lifted just enough to clear AA where it is text.
- **Background tints.** xxplorer's Theme's own, Neutral, Blue, Violet, Green, Teal, Red and Brown:
  every ground at 45% of its brightness, leaned toward the hue by at most 2 levels; borders keep
  their strength so the panel still stands apart.
- **Type.** The suite's cuts of Inter (`Xcalibur Inter`) and OpenMono (`Xcalibur OpenMono`),
  bundled from the kit; reading keeps Newsreader.

Settings stores the choice as `{"mode": "xcalibur", "accent": "#e5484d", "tint": "red"}`, the
same spellings xxplorer's `config.toml` uses. Every swatch with every tint is checked against the
text-contrast floor (`every_xcalibur_accent_and_tint_keeps_its_contrast`).

### Out of scope

- A light Xcalibur, and xxplorer's custom accent field (only its swatches are offered).
- Applying the swatches and tints to Snail's other themes.
