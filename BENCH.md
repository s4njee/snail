# Benchmarks

Recorded results, with the machine, the fixture and the command. Budgets live in plan.md §4.

## Machines

| Machine | Details |
|---|---|
| Mac | Apple Silicon, macOS 26.5, Rust 1.97.1 |
| Linux | AMD Ryzen 9 7900X (12 cores, 24 threads), CachyOS (kernel 7.3), Rust 1.98.1 |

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

