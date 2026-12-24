# Offline history and stored mail

How Snail keeps Gmail mail on your computer, what "All mail" does, and how to remove or rebuild
it (backlog E20).

## Gmail is the source of truth

Snail's copy of your mail is an **offline replica**, not a backup. Mail you delete in Gmail is
deleted here on the next sync. If Gmail loses a message, Snail's copy is not a recovery path. To keep
a separate copy, use Google Takeout, or **Settings → Storage → Export all mail…**, which writes the
mail on this computer as a standard mbox file.

## Last 30 days and All mail

Each Gmail account has an **Offline history** choice in **Settings → Accounts**.

- **Last 30 days** is the default for every account. The first sync downloads the last 30 days.
  After that, new mail arrives as it comes in.
- **All mail** downloads every message in the mailboxes you have enabled, whatever its date.
  Snail asks you to confirm first, because the download:
  - can take hours or days for a large mailbox;
  - uses your Gmail API quota and your network;
  - can take several gigabytes of disk even compressed.

How the All mail download works:

- It runs as its own job. The live sync is set up first, so new mail keeps arriving on the normal
  schedule however long the download takes.
- It runs between live syncs, newest mail first, in small slices of 50 messages.
- It saves its place after every slice. Quitting, crashing, sleeping or losing the network costs
  at most the slice in flight, and the next launch continues where it stopped.
- Messages already stored are skipped, not fetched again.
- If the mailbox selection changes, the download starts listing again from the top. Mail already
  downloaded is still skipped.

Spam and Trash are not downloaded. Gmail's message list leaves them out. Chat transcripts
(`in:chats`) are left out too.

### Pause, Resume and Retry

The account card shows what the download is doing, for example "Discovering messages…" or
"Downloading older mail: 84,210 of 312,804".

- **Pause** stops after the current slice.
- **Resume** continues from the saved place.
- **Retry** appears when Gmail refused the download, for example a Workspace policy or a bad
  request. It continues the download the same way Resume does.

Short problems don't stop the download: throttling (429), server errors and network loss are
retried with the usual backoff. The card shows the last error while it retries.

### Low disk space

Before every slice, Snail checks the disk that holds its cache. If the free space would fall
below **2 GiB or 5% of the disk, whichever is larger**, the download pauses and says why. Snail
never deletes anything to make room. Free some space, then press **Resume**.

## How mail is stored

Each message's original bytes (its RFC 822 source) are stored on their own, compressed with
**zstd**. The default level is 9. You can change it in **Settings → Storage**:

| Choice | Loose objects | Monthly packs |
| --- | --- | --- |
| Faster | zstd 3 | zstd 3 |
| Balanced (default) | zstd 9 | zstd 9 |
| Smaller | zstd 19 | zstd 19 |
| Smallest | zstd 9 | xz preset 9 (0–9, optionally extreme) |
| Custom | zstd 1–19 | the same |

The choice applies to mail stored from then on; Recompress rewrites packs already written. Every
zstd level reads equally fast. xz (E24) packs real mail about 4% smaller than zstd 19, but an
archived message takes about 6 ms to open instead of 0.5 ms, and whole months read back about
ten times slower. It comes from the pure-Rust `lzma-rust2`, pinned exactly and built without
unsafe code; `deny.toml` keeps C liblzma out.

- **Identical bytes.** Reading a stored message returns exactly the bytes Gmail sent. Every
  read checks them against the SHA-256 of the original, so a damaged file is reported as damaged
  and never shown as mail. PGP signatures check the same before and after compression.
- **Poor savings for some attachments.** Photos, ZIP files, videos and most PDFs are already
  compressed, and compressing them again saves almost nothing. When compression would not make
  a message smaller, it is stored uncompressed inside the same envelope. Settings shows measured
  sizes (the originals, the bytes on disk, and their ratio), never an estimate.
- **What is not compressed.** Only message originals are compressed. The SQLite database and its
  search index are not, so total disk use falls by less than the ratio shown.
- **Mail stored before compression.** Mail stored by older versions of Snail stays readable as
  it is. A low-priority background job rewrites it into the compressed format, a small batch at
  a time, starting a little after launch. Each object is replaced in one atomic step, only after
  its compressed copy reads back with the same hash. The job saves its progress and can be
  interrupted at any point. **Settings → Advanced** shows its progress.

The format is a 16-byte header followed by one zstd frame with a checksum: the magic
`\x89SNLOB\r\n`, a version, the codec, the level, and the original length. Files without the
header are read as plain originals.

## Clear cache never removes mail

**Settings → Advanced → Clear cache** removes only remote images and other objects nothing
refers to. It keeps everything a stored message, draft, queued send or feed article points at.
Objects written in the last 15 minutes are kept too, so mail being stored at that moment is
safe.

## Removing downloaded history

**Remove downloaded history…** appears on a Gmail account's card when it has mail older than 30
days. Before it does anything, it asks you to confirm and says how many messages it will remove.
Then it:

- switches the account back to **Last 30 days**, so the download doesn't bring the mail back;
- deletes this account's local messages dated more than 30 days ago;
- deletes stored originals that nothing else uses.

It never deletes or relabels anything in Gmail. It keeps messages with a change still waiting to
reach Gmail, and local copies of mail you just sent.

## Rebuilding the local copy

- **The whole account:** **Settings → Advanced → Force full resync** discards the account's sync
  cursors. The live sync rebuilds from Gmail, and an All mail download lists again from the top.
  Stored messages are kept and skipped, so this costs list calls, not downloads.
- **From scratch:** remove the account and add it again. Removing it deletes its local mail and
  any originals no other account uses.

## Limits

- Complete history covers Gmail and, since E23.9, iCloud (every synced folder, oldest UIDs
  walked after each pass's new mail). Repair refetches from Gmail and iCloud.
- Recent mail is compressed message by message; settled months are packed (below). A trained
  dictionary (E23.7) and xz (E24) wait for E25's full-mailbox benchmark.
- The synthetic benchmark is `crates/snail-core/tests/e20_bench.rs`. Run it with
  `SNAIL_E20_BENCH_MESSAGES=500000 cargo test --release -p snail-core --test e20_bench -- --ignored --nocapture`.
  It reports download throughput, peak memory, SQLite size, object-store size and ratio, restart
  time, message-open latency and the migration rate.

## Monthly packs (E23)

Sixty days after a month ends, the archive job moves that month's mail for one account out of
loose objects into `<cache>/archive/<account>/<YYYY-MM>-<n>.snailpack`: about 1 MiB zstd or raw-LZMA2 frames
followed by a table and a checksummed footer (`snail-core/src/archive/pack.rs`). SQLite's
`archive_pack`, `archive_frame` and `archive_entry` say where each message's bytes are, and
`CacheStore::get` reads a loose object first and a packed one otherwise, checking SHA-256 either
way. Nothing that reads mail knows the difference.

- **Crash safety:** write and fsync a temporary pack, read it back, rename it, record it in one
  transaction, then delete the loose objects. `Store::recover_archive` runs at launch and deletes
  orphans and temporaries, forgets packs whose file is gone, and finishes interrupted clean-ups.
- **Change:** flags and labels never touch a pack. Compaction merges a month that got late mail,
  drops deleted messages once they are a quarter of a pack, and rewrites packs for Recompress.
- **Search:** unchanged. The text and FTS index live in SQLite; packs hold only the originals.
- **Your copy:** `snail archive status | pack | verify [--repair] | export --mbox <file>` (or
  `--eml <dir>`, with `--account`, `--mailbox`, `--since`, `--until`), and the same tools in
  Settings → Storage.

## Compression activity (E26)

All background compression runs on one thread at background priority, `snail-compress`
(`snail/src/compression_worker.rs`). It handles two jobs. First it rewrites objects stored
before compression existed. Then it packs settled months, compacts packs and runs Recompress.
Mail that arrives is still compressed as it is stored, so new mail never waits for this thread.

**The archiver icon** sits at the right of the sync footer, at the bottom of the mailbox list.
It has four states:

- **Idle:** muted.
- **Working:** accent colour, with a dot.
- **Paused:** a pause badge, when paused by you or by low disk space.
- **Problem:** a red dot, for a damaged object or a failed step.

Its tooltip says what is happening in one line. Clicking it, or **Show Compression Activity**
(Ctrl/⌘-Shift-C, or the command palette), opens the Compression window.

**The Compression window** has three parts.

- **The header.** What is running now, and the measured totals stored now: originals, bytes
  on disk, ratio and bytes saved.
- **The controls.**
  - **CPU use:**

    | Level | What it does |
    | --- | --- |
    | Low | One worker, held to about a quarter of one core by a duty cycle: after a batch that used *t* of CPU it rests 3*t*. While there is a backlog, new mail is stored at zstd 3. |
    | Balanced (default) | One worker at background priority, with no duty cycle. It uses a core only when nothing else wants it. |
    | Fast | Half the cores rewrite old objects. |
    | Maximum | Every core, for overnight runs. |

    Background priority is `SCHED_IDLE` on Linux (nice 19 if that is refused), the background
    QoS class on macOS, and background mode on Windows. Packing a month always uses one
    worker; the extra workers at Fast and Maximum go to the object rewrite.
  - **Low on battery** (on by default): runs at Low while the computer is on battery.
  - **Pause all compression:** stops after the objects in hand or the month being packed.
    It persists across restarts. New mail is still stored, readable and compressed.
- **The log.** The last 2,000 lines of this run, newest at the bottom. It follows new lines
  until you scroll up; then **Jump to latest** (or End) brings it back. ↑ ↓ Page Up/Down and
  Home scroll it, and Esc closes the window.

The log has three kinds of line:

```text
14:02:11  new        me@…           2021-03 “Your March statement”   84.2 KB → 19.1 KB    4.4×  zstd 9     3 ms
14:02:12  migrate    7f3a…c1                                           212 KB → 61 KB      3.5×  zstd 9     9 ms
14:02:13  recompress me@…           2019-07 1,204 messages             88 MB → 12 MB       7.3×  xz 9       2.1 s
14:02:14  note       Paused: low disk, 1.8 GB free, floor 2.0 GB.
14:02:20  error      9c01…44  does not match its fingerprint; left as is
```

- **Objects:** the job, which message the object is (account, month and subject), then
  original → stored size, ratio, codec and time taken. Objects that are not a message original
  (pictures, feed articles) show their hash instead. "stored raw" means compressing would not
  have made the object smaller.
- **Months:** one line per account-month packed, compacted or recompressed.
- **Notes and errors:** pauses, resumes, CPU level changes and errors.

Filter by job, or show **Errors only**. **Hide subjects** shows hashes only, for screenshots,
and Snail remembers the choice. **Copy** copies the lines on show.

**Privacy.** The log is kept in memory only and is never written to disk. Its lines hold
hashes and sizes. Subjects and addresses are looked up from the database for the lines on
show, and are not looked up at all while Hide subjects is on. Warnings and errors still reach
the diagnostic log, without subjects.

Settings live in `compression.json`:
`{"cpu":"balanced","low_on_battery":true,"paused":false,"hide_subjects":false}`.
