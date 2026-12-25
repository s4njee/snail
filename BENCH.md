# Benchmarks

Recorded results, with the machine, the fixture and the command. Budgets live in plan.md §4.

## Machines

| Machine | Details |
|---|---|
| Mac | Apple Silicon, macOS 26.5, Rust 1.97.1 |
| Linux | AMD Ryzen 9 7900X (12 cores, 24 threads), CachyOS (kernel 7.3), Rust 1.98.1 |
| Cloud container | 4 virtual cores of an Intel Xeon at 2.10 GHz, 16 GB RAM, Ubuntu 24.04, Rust 1.97.1. No GPU: windows are drawn by Mesa's software Vulkan under Xvfb. Shared hardware, slower than any computer Snail is meant for, so a pass here is worth more than a miss |

## E2.9 / E0.9 — store, 2026-09-21

Fixture: `snail --generate-fixture` — 2 accounts, 16 mailboxes, **200,000 messages**, 20,000 events,
generated in ~3.0 s. On disk: **96 MB** (DB + cache).

Command: `SNAIL_CONFIG_DIR=… SNAIL_CACHE_DIR=… snail --bench-store`

| Metric | Result | Budget (§4) |
|---|---|---|
| Cold open | **2.0 ms** | < 400 ms startup, of which this is one part |
| Mailbox page query (100 rows) p50 / p99 | **0.11 / 3.80 ms** | not gated until the list budget (E5.12) |
| Thread assembly | **0.58 ms** | — |
| Unread counts, 8 mailboxes | **0.23 ms** | — |

**Finding:** the first `unread_count` implementation used `count(*)` and took **138 ms** for eight
mailboxes on the fixture. The sidebar reads the stored `mailbox.unread` counter instead; the
`count(*)` path is kept as `recount_mailbox` for rebuilds and full resyncs. The list budget
(`< 2 ms` draw p50) is a paint-time budget and lands in E5.12; these are query times.

## E4 — real-mail backfill, 2026-09-21

`snail --backfill-gmail --limit 100` (credentials from the environment, nothing printed) against the
real account: **669,881 messages**, the last 30 days enumerated and **100 inserted**, head captured
before enumeration per E4.2. **9.5 MB** of raw MIME in the content-addressed cache. Subsequent
`--bench-store` on that store: cold open 1.3 ms, page 0.01/0.02 ms, thread 0.03 ms, unread counts
0.03 ms.

**Gap found and stated:** the raw fetch carries no labels, so backfilled messages have no mailbox
yet; filing by label is the sync loop's job (E4.7/E8.6).

## E9 — search, 2026-09-21

Fixture: `snail --generate-fixture` — 200,000 messages, generated in **11.1 s** (up from ~3.0 s: the
v4 FTS5 triggers index every insert). On disk the store grows by the FTS index; the plain-text body
is capped at `mime::SEARCH_TEXT_CHARS`.

Command: `SNAIL_CONFIG_DIR=… SNAIL_CACHE_DIR=… snail --bench-store`

| Metric | Result | Budget (§4) |
|---|---|---|
| **Search, `almanac` + `is:unread`**, 300 results | **22.3 ms** | **< 50 ms** first results (E9.3) |

**Finding:** the FTS5 external-content index keeps up: 22 ms for a term plus a flag over 200k
messages, comfortably inside the 50 ms budget. The cache-side cost is the trigger on insert, which
roughly quadrupled fixture generation — acceptable for a backfill that runs once.


## E4 — label → mailbox filing, 2026-09-21

After adding `messages.get?format=minimal` for labels + thread, `--backfill-gmail --limit 150` on the
real account: **150/150 inserted, Inbox 149 (113 unread), Sent 1, 148 threads**. Gmail's archive is
"none of the system folders" (E8.6), and trash wins over a still-present INBOX.

**A real quota 403 fired** on a back-to-back run (`403 usageLimits`, "Units per minute per user"),
correctly classified retryable. The first version aborted; it now retries with exponential backoff
(1s → 32s) and the re-run completed. The per-user quota is shared with the user's phone (E16.4), so
this is the normal case, not an exception.

## E26.6 — CPU use levels, 2026-12-04

Machine: Linux. Corpus: 4,000 pre-E20 messages of about 40 KB of mail-like text (160 MB),
rewritten by the object migration at each level the way the background worker does it: worker
threads per level, background priority (`SCHED_IDLE`), and Low's duty cycle. Meanwhile the main
thread opens a stored message every 50 ms. CPU share is the process's user + system time over
wall time (`getrusage`), so 100% is one core. The E20 500k benchmark was running at about 20%
of one core at the same time.

Command: `cargo test --release -p snail-core --test e26_cpu -- --ignored --nocapture`

| Level | Workers | Wall | CPU share | Throughput | Open p50 / p95 |
|---|---|---|---|---|---|
| Low | 1 | 10.5 s | **25%** | 15.6 MB/s | 0.06 / 0.11 ms |
| Balanced | 1 | 2.9 s | 94% | 57.3 MB/s | 0.06 / 0.11 ms |
| Fast | 12 | 0.4 s | 796% | 408.6 MB/s | 0.05 / 0.07 ms |
| Maximum | 24 | 0.3 s | 1601% | 648.2 MB/s | 0.04 / 0.04 ms |

**Findings:**

- **Low holds its target.** The duty cycle rests 3*t* after a batch that used *t* of thread CPU
  time, which keeps Low at exactly a quarter of a core. A fixed `max % of CPU` slider would hold
  the same way, so E26's slider stays an option rather than a need.
- **Balanced uses one core when it is free.** Opening a message during the rewrite takes the
  same time at every level, because the files are in the page cache and the worker runs at idle
  priority. These are opens from a warm cache: the E20.11 foreground numbers on a full mailbox
  are still to come with the 500k run.
- **Fast and Maximum scale.** On this corpus the runs are too short to show the ceiling: 12
  workers reached 8 cores, and 24 reached 16. Each round of the migration spawns its workers
  afresh, which costs little next to the compression.

## S9.1 — startup, list, message open and search, 2026-12-24

Machine: cloud container. macOS, Windows and Linux on real hardware are still to do.

Command: `scripts/bench-app.py --runs 3`. It generates the 200,000-message fixture and opens the
real window.

| Metric | Result | Budget, macOS / Linux |
|---|---|---|
| Start to first frame | 773 ms (slowest 810) | < 400 / 800 ms |
| Start to 200,000 rows listed | 970 ms | < 600 / 1,200 ms |
| List scroll at 4,000 px/s, view build p50 / p99 | 0.48 / 0.77 ms | < 2 / 4 ms, < 8 / 16 ms |
| Memory, started | 191 MB | < 250 / 300 MB |
| Memory, 200,000 rows listed and scrolled | 253 MB | < 250 / 300 MB |
| Search, 300 results | 31.4 ms | < 50 / 120 ms |

The scroll figure is the time to build the shell's view, not the whole frame. The main thread
spent about 7.4 ms on each mouse-wheel step in the mail list, layout and painting included.

Message open: `cargo test --release -p snail --bin snail open_bench -- --ignored --nocapture`
takes a stored message through SQLite, the object cache, MIME, sanitizing and layout, 30 times.
The Linux budget is 100 ms, and painting adds one frame.

| Message | p50 | p99 |
|---|---|---|
| The six fixtures in `e6-regressions` | 0.6 to 2.6 ms | 5.7 ms at most |
| Newsletter, 10 stories | 5.9 ms | 7.4 ms |
| Newsletter, 60 stories | 31.9 ms | 37.9 ms |

**Finding:** everything is within the Linux budgets, with first frame closest to its limit: its
slowest run was over. Layout is about 80% of the time to open a long newsletter.

## S9.2 / E20.11 — half a million messages, 2026-12-24

Machine: cloud container. Synthetic mail: 500,000 messages, 10.1 GB of originals.

Command: `SNAIL_E20_BENCH_MESSAGES=500000 SNAIL_E20_BENCH_DIR=… cargo test --release
-p snail-core --test e20_bench -- --ignored --nocapture`

| Metric | Result |
|---|---|
| Complete history download, server simulated in-process | 1,063 s, 470 messages/s |
| Slowest slice | 1.2 s |
| Reopen and resume halfway | 3.3 ms |
| Originals on disk | 5,983 MB, 1.69× |
| SQLite | 2,630 MB |
| Message open, p50 / p99 / max | 0.11 / 1.47 / 2.35 ms |
| Converting old uncompressed objects | 378/s |
| Peak memory of the download | 18 MB |

Other work ran on the machine during the download (builds and the app itself), so its rate is a
lower bound.

The same store in the app:

| Metric | Result | Budget, Linux |
|---|---|---|
| Mailbox page p50 / p99 | 0.08 / 0.42 ms | none |
| Start to first frame, three launches | **3.6, 10.4 and 10.6 s** | 800 ms |
| Memory with 166,667 threads listed and scrolled | **404 MB** | 300 MB |

**Findings:** the store and the download hold up at this size. The window does not: at launch,
Settings adds up each account's storage (`account_storage`) while holding the store, and the
first frame waits for it. Fixing that is separate work.
## S9.3 — first sync of 100,000 messages over IMAP, 2026-12-24

Machine: cloud container, with Dovecot on the same machine, so there is no network delay. One
folder of 100,000 messages, 536 MB.

Command: `cargo test --release -p snail-services --test s9_first_sync -- --ignored --nocapture`,
which fills the folder first. The file's header has the settings.

| | Last 30 days (default) | All mail |
|---|---|---|
| Messages downloaded | 1,701 | 100,000 |
| Newest screenful listed | 0.62 s | **0.37 s** |
| Everything downloaded | 8.4 s | **952 s** |
| Peak memory | 17 MB | 26 MB |

These are the sync engine in a test process, without a window, which adds about 250 MB (S9.1).
A compiler ran at low priority during part of the all-mail run.

**Finding:** new mail is readable at once, and memory stays flat. The rate falls from 174 messages
a second to 92 as the folder fills, because each pass lists every message on the server and in the
store again before it picks the next ones. Remembering where the last pass stopped is separate
work.

## R11.3 — 1,000 feeds and 200,000 articles, 2026-12-24

Machine: cloud container. A third of the articles are unread.

Command: `cargo test --release -p snail-core --test r11_bench -- --ignored --nocapture`. It fails
while a list is over its budget.

| List | Rows | p50 | Slowest | Budget |
|---|---|---|---|---|
| One feed | 200 | 0.6 ms | 1.0 ms | 50 ms |
| One feed, unread only | 67 | **121 ms** | 127 ms | 50 ms |
| A folder of 50 feeds | 2,000 | **58 ms** | 110 ms | 50 ms |
| Today | 1,001 | 2.4 ms | 2.8 ms | 50 ms |
| All Unread | 2,000 | 5.9 ms | 6.2 ms | 50 ms |
| Search, one word | 200 | 0.7 ms | 89 ms | none |
| Today, unread and starred counts | | 129 ms | 136 ms | none |
| The source list, with unread counts | 1,000 | **118.5 s** | one run | none |

Refresh: `cargo test --release -p snail-services --test r11_refresh -- --ignored --nocapture`
(Linux only) serves the feeds from 1,000 loopback addresses, with a 300 ms delay on most, 3 s on
one in fifty, and no answer from one in two hundred.

| Metric | Result | Budget |
|---|---|---|
| All 1,000 feeds, 199,000 articles stored | 89.4 s | 5 min |
| Listing one feed meanwhile, p50 / p99 / slowest | 0.5 / 34.7 / 107.9 ms | no stalls |
| Listing All Unread meanwhile, p50 / p99 / slowest | 8.1 / 13.4 / 33.1 ms | no stalls |

Scrolling the article list, as main-thread time for each mouse-wheel step: **110 ms** with 1,000
feeds in the sidebar, 8 ms with 20, and 7.4 ms in the mail list.

**Findings:**

- **The source list walks every unread article once per feed.** SQLite picks the index on read
  state for each feed's unread count. Writing the condition as `+i.read = 0` makes it use the
  index on the feed: 0.3 s for the same query in the `sqlite3` shell, and 6 ms instead of 160 for
  one feed's unread articles. The fix is separate work.
- **The sidebar draws all 1,000 feeds on every frame.** The article list itself is virtualized
  and costs the same as the mail list.
- The article list holds at most 2,000 rows at a time, so 200,000 are never scrolled at once.

## C8.2 — calendar and reminders, 2026-12-24

Machine: cloud container.

Commands: `cargo test --release -p snail-core --test c8_bench -- --ignored --nocapture` and
`cargo test --release -p snail-ui --test c8_timeline_bench -- --ignored --nocapture`. The first
fails while a case is over its budget.

| Metric | Result | Budget |
|---|---|---|
| Quick add, a keystroke in ordinary text, slowest | 0.014 ms | 1 ms |
| Quick add, the keystroke that completes "every weekday" | **16 to 23 ms** | 1 ms |
| Quick add, the keystroke that completes "every 1st" | **59 to 71 ms** | 1 ms |
| Timeline, a day of 50 items, p50 / p99 | 0.014 / 0.054 ms | 2 ms |
| A year of an endless weekly / weekday / monthly event, p50 | **33 / 20 / 60 ms** | 3 ms (ours) |
| The same weekly event with an end after 52 times | 0.026 ms | 3 ms (ours) |
| 10,000 reminders, read from the store, p50 | 25 ms | none |
| 10,000 reminders, one mouse-wheel step to a new picture | **2.2 s** | 1 frame |
| 10,000 reminders, memory with the window open | 909 MB | < 300 MB |

**Findings:**

- **An endless repeating rule is expanded far past the dates asked for** to read one year or find
  one date, in quick add and in every calendar view. Stopping at the end of the range asked for
  is separate work.
- **The reminder list builds all 10,000 rows on every frame.** It is not virtualized as the mail
  list is.

## E25.1 — archive codecs and layouts, 2026-12-24

Machine: cloud container. **Synthetic mail**, so this shows the tool working and settles no
default. Its attachments are random bytes, which hold every ratio near 1.7. The defaults in E23
and E24 need a run on real mail.

Command: `snail archive bench --sample 32 --opens 200` on the S9.2 store: 1,584 messages, 32.2 MB
of mail, from 8 of 115 account-months. It took 4 min 42 s.

| Layout | Codec | On disk | Ratio | Compress | Decompress | CPU, compress / decompress | Peak memory | Open cold p50 / p95 / p99 | Open warm p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|---|
| loose | zstd 3 | 23.5 MB | 1.68× | 502.1 MB/s | 721 MB/s | 0.1 / 0.0 s | 3.8 MB | 0.05 / 0.16 / 0.91 ms | 0.01 / 0.04 / 0.68 ms |
| loose | zstd 9 | 23.5 MB | 1.69× | 87.2 MB/s | 909 MB/s | 0.4 / 0.0 s | 8.0 MB | 0.06 / 0.29 / 1.05 ms | 0.01 / 0.05 / 0.77 ms |
| loose | zstd 19 | 23.2 MB | 1.70× | 4.9 MB/s | 755 MB/s | 6.6 / 0.0 s | 11.7 MB | 0.07 / 0.49 / 1.27 ms | 0.01 / 0.06 / 0.91 ms |
| loose | zstd 9 + dictionary | 23.3 MB | 1.74× | 52.9 MB/s | 778 MB/s | 0.6 / 0.0 s | 4.1 MB | 0.08 / 0.41 / 1.06 ms | 0.01 / 0.05 / 0.74 ms |
| loose | zstd 19 --long | 23.2 MB | 1.70× | 4.2 MB/s | 774 MB/s | 7.7 / 0.0 s | 12.1 MB | 0.07 / 0.35 / 1.04 ms | 0.01 / 0.05 / 0.79 ms |
| loose | xz 6 | 23.5 MB | 1.69× | 7.4 MB/s | 32 MB/s | 4.4 / 1.0 s | 8.8 MB | 0.16 / 0.59 / 11.71 ms | 0.07 / 0.16 / 11.66 ms |
| loose | xz 9e | 23.5 MB | 1.69× | 6.0 MB/s | 32 MB/s | 5.3 / 1.0 s | 8.4 MB | 0.12 / 0.37 / 11.69 ms | 0.06 / 0.12 / 8.97 ms |
| pack, 256 KiB | zstd 3 | 18.6 MB | 1.73× | 650.5 MB/s | 1017 MB/s | 0.0 / 0.0 s | 3.1 MB | 0.23 / 0.68 / 1.22 ms | 0.12 / 0.35 / 0.92 ms |
| pack, 256 KiB | zstd 9 | 18.5 MB | 1.74× | 146.0 MB/s | 916 MB/s | 0.2 / 0.0 s | 7.4 MB | 0.21 / 0.52 / 1.01 ms | 0.11 / 0.33 / 0.98 ms |
| pack, 256 KiB | zstd 19 | 18.2 MB | 1.77× | 5.8 MB/s | 1104 MB/s | 5.5 / 0.0 s | 12.9 MB | 0.20 / 0.70 / 1.12 ms | 0.11 / 0.35 / 1.08 ms |
| pack, 256 KiB | zstd 9 + dictionary | 18.4 MB | 1.75× | 57.0 MB/s | 926 MB/s | 0.6 / 0.0 s | 3.8 MB | 0.20 / 0.60 / 1.02 ms | 0.11 / 0.48 / 1.09 ms |
| pack, 256 KiB | zstd 19 --long | 18.2 MB | 1.77× | 5.8 MB/s | 719 MB/s | 5.5 / 0.0 s | 13.1 MB | 0.16 / 0.41 / 1.04 ms | 0.11 / 0.30 / 1.03 ms |
| pack, 256 KiB | xz 6 | 18.3 MB | 1.77× | 5.8 MB/s | 35 MB/s | 5.6 / 0.9 s | 8.7 MB | 0.92 / 1.50 / 12.51 ms | 0.73 / 1.04 / 11.86 ms |
| pack, 256 KiB | xz 9e | 18.2 MB | 1.77× | 4.6 MB/s | 34 MB/s | 7.0 / 0.9 s | 8.7 MB | 0.81 / 1.61 / 12.03 ms | 0.75 / 1.52 / 12.02 ms |
| pack, 1 MiB | zstd 3 | 18.6 MB | 1.74× | 631.8 MB/s | 1025 MB/s | 0.1 / 0.0 s | 5.6 MB | 1.62 / 1.91 / 2.08 ms | 1.15 / 1.59 / 1.73 ms |
| pack, 1 MiB | zstd 9 | 18.5 MB | 1.75× | 191.4 MB/s | 983 MB/s | 0.2 / 0.0 s | 14.9 MB | 1.62 / 1.89 / 2.03 ms | 1.17 / 1.70 / 1.80 ms |
| pack, 1 MiB | zstd 19 | 18.2 MB | 1.77× | 7.1 MB/s | 698 MB/s | 4.5 / 0.0 s | 21.3 MB | 1.65 / 2.03 / 2.15 ms | 1.38 / 1.80 / 2.01 ms |
| pack, 1 MiB | zstd 9 + dictionary | 18.5 MB | 1.74× | 76.3 MB/s | 931 MB/s | 0.4 / 0.0 s | 6.3 MB | 1.68 / 1.96 / 2.23 ms | 1.26 / 1.80 / 1.91 ms |
| pack, 1 MiB | zstd 19 --long | 18.2 MB | 1.77× | 7.1 MB/s | 797 MB/s | 4.5 / 0.0 s | 21.9 MB | 1.83 / 2.16 / 2.56 ms | 1.43 / 2.04 / 2.45 ms |
| pack, 1 MiB | xz 6 | 18.2 MB | 1.78× | 4.8 MB/s | 34 MB/s | 6.7 / 0.9 s | 17.4 MB | 24.69 / 26.12 / 26.90 ms | 23.69 / 25.18 / 25.80 ms |
| pack, 1 MiB | xz 9e | 18.1 MB | 1.78× | 4.2 MB/s | 35 MB/s | 7.6 / 0.9 s | 17.4 MB | 24.68 / 26.77 / 29.18 ms | 24.33 / 26.75 / 28.09 ms |
| pack, 4 MiB | zstd 3 | 18.5 MB | 1.74× | 478.7 MB/s | 966 MB/s | 0.1 / 0.0 s | 13.3 MB | 7.75 / 9.49 / 10.66 ms | 6.10 / 7.04 / 8.00 ms |
| pack, 4 MiB | zstd 9 | 18.4 MB | 1.75× | 99.5 MB/s | 979 MB/s | 0.3 / 0.0 s | 27.0 MB | 7.74 / 9.95 / 11.28 ms | 5.97 / 7.21 / 8.02 ms |
| pack, 4 MiB | zstd 19 | 18.2 MB | 1.77× | 4.3 MB/s | 746 MB/s | 7.5 / 0.0 s | 63.4 MB | 8.93 / 10.17 / 10.47 ms | 7.29 / 8.36 / 8.69 ms |
| pack, 4 MiB | zstd 9 + dictionary | 18.6 MB | 1.74× | 47.5 MB/s | 675 MB/s | 0.7 / 0.0 s | 14.1 MB | 7.79 / 9.57 / 12.91 ms | 7.43 / 7.74 / 7.83 ms |
| pack, 4 MiB | zstd 19 --long | 18.2 MB | 1.77× | 4.0 MB/s | 700 MB/s | 8.1 / 0.0 s | 65.5 MB | 9.04 / 10.86 / 11.58 ms | 7.34 / 8.98 / 9.31 ms |
| pack, 4 MiB | xz 6 | 18.1 MB | 1.79× | 3.2 MB/s | 43 MB/s | 10.0 / 0.7 s | 57.9 MB | 123.56 / 135.92 / 139.29 ms | 120.31 / 131.95 / 134.59 ms |
| pack, 4 MiB | xz 9e | 18.0 MB | 1.79× | 2.6 MB/s | 34 MB/s | 12.3 / 1.0 s | 57.9 MB | 122.67 / 134.20 / 139.66 ms | 119.56 / 130.07 / 141.17 ms |

**Finding:** opening one message costs more the larger the frame, and xz costs far more than
zstd at every size: 0.05 ms for a loose zstd 3 file, 1.6 ms from a 1 MiB zstd frame, 25 ms from a
1 MiB xz frame.

## S9.4 — idle cost, 2026-12-24

A release build on the cloud container, window open on the Inbox, with three IMAP accounts on a local
Dovecot, each holding its own connection for new mail. Processor time from `/proc`, for the whole
program.

| State | One core | Wake-ups a second |
|---|---|---|
| Three accounts connected, one hour | 0.76 % | 109 |
| No sync, window open, 30 s | 0.87 % | — |
| No sync, minimized, 30 s | 0.23 % | — |

This is inside §4's floor of 1 % and over its target of 0.5 %. Most of it (0.49 %, 72 wake-ups) is
GPUI's X11 loop, which ticks while a window is showing. Memory was 206 MB after 38 minutes. Battery
use needs a laptop, and was not measured.

## After the first fixes, 2026-12-24

Machine: cloud container, with the same stores and commands as the S9.2, R11.3 and C8.2 runs above.

| Metric | Before | After | Budget |
|---|---|---|---|
| 500,000 messages, start to first frame | 3.6 to 12.5 s | **0.16 s** | 800 ms |
| 500,000 messages, memory after opening | 387 MB | 338 MB | 300 MB |
| 1,000 feeds, main-thread time for a scroll step | 110 ms | **4 to 6 ms** | as mail, 7.4 ms |
| 10,000 reminders, a scroll step to a new picture | 2.2 s | **0.13 s** | as mail, 0.14 s |
| 10,000 reminders, memory | 909 MB | 201 MB | 300 MB |
| Quick add, slowest keystroke | 71 ms | **0.021 ms** | 1 ms |
| A year of an endless event, slowest p50 | 60 ms | **0.08 ms** | 3 ms (ours) |

The picture times include about 0.1 s of taking and comparing screenshots, so mail's figure is the
floor. With 500,000 messages, the message list itself still follows the first frame by several
seconds.
