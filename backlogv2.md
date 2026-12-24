# Snail — backlog v2: a viable alternative to Thunderbird

What stands between Snail and a release a Thunderbird user can switch to and stay on. Written
2026-12-21 from the working tree on `experimental/mail-by-month`, including its uncommitted work.

This file sets the order of work. It does not replace the detail in the other backlogs: where an
item already has a story (`backlog-prod.md` D-items, `plan.md` E-items, `backlog-calendar.md`
C-items), it is referenced by its ID and not rewritten.

## The bar

"Viable alternative" does not mean feature parity. Thunderbird has twenty years of features and
Snail's premise is still *fewer, done well*. It means a Thunderbird user passes three tests:

1. **Install.** They download Snail, the OS opens it without a security warning, it runs on their
   hardware, and it updates itself.
2. **Switch.** Their accounts connect without developer setup. Their old mail, address book,
   filters and calendars either come across or have a stated answer.
3. **Stay.** A month of daily use without losing mail, hitting an unreadable message, or missing
   something they used every day.

**Priority** follows the tests, not the feature area:

- **P0, blocks a public beta:** fails test 1, or risks someone's mail.
- **P1, blocks calling it an alternative:** fails test 2, or fails test 3 within the first month.
- **P2, after 1.0:** real, but nobody leaves over it.

Each gap keeps `backlog-prod.md`'s verdicts: **Adopt**, **Adapt** (meet the need more narrowly),
or **Decline** (with the reason).

## Where Snail stands

Reviewed: the four backlogs, `plan.md`, the docs, and a search of the 128,000 lines of Rust in
`crates/` for each capability below. The workspace type-checks cleanly with all targets
(`cargo check --workspace --locked --all-targets`, 3 dead-code warnings). The test suite was not
run for this review.

**Already ahead of Thunderbird.** These are the reasons to switch, and should lead the pitch:

- Offline-first local search with suggestions, and compressed full history (E20, E23).
- Privacy defaults: remote images blocked per sender, tracking pixels and link parameters
  stripped, link-mismatch warning, sender authentication.
- Snooze, Send Later, Undo Send, mute thread, one-click unsubscribe, follow-up, block sender.
- Mail, calendar, reminders with a Timeline, and feeds in one window.

**At parity for most people.** Generic IMAP/SMTP with autoconfig (SRV, ISPDB, HTTPS), Microsoft
OAuth, IMAP IDLE, server drafts, server folder management, quick filters, OpenPGP and S/MIME,
spell check, print and PDF, `mailto:` and `.eml` handling, notifications with actions, signed
update client, RSVP from mail, CalDAV tasks.

**Behind, and it matters.** In rough order of how many people each one stops:

| Gap | Evidence | Section |
|---|---|---|
| The published preview is not this code | `HEAD` equals `main`; 79 modified and 83 untracked files (about 18,000 added lines) are uncommitted; `v0.1.0-preview.1` was cut on 2026-12-05, before D2–D9 | S0 |
| Gmail sign-in is capped at 100 users for life | `plan.md` §6.1–6.2; the client ID is a build-time variable (`snail-services/build.rs`) | S2 |
| Builds are unsigned | macOS is ad-hoc signed, Windows unsigned (`docs/DISTRIBUTION.md`) | S1 |
| Linux needs a Vulkan driver, with no fallback | `BUILDING.md`; no software path in the code | S1 |
| No screen-reader support, no localisation, no text-size setting | no accessibility or i18n code in `crates/`; D10 is entirely open | S4 |
| No panic capture, no store backup before migration | no `panic::set_hook`, no backup code; D11 is entirely open | S3 |
| HTML mail is laid out by a deliberate CSS subset | `docs/html-css-subset.md`: no `position`, flexbox or grid | S5 |
| Nothing imports from Thunderbird | declined in `plan.md`; mbox *export* exists (`archive/export.rs`), import does not | S6 |
| No tags on IMAP accounts | no IMAP keyword handling in the code | S7 |
| Contacts are read-only and limited to Google and iCloud | `snail-services/src/contacts.rs:140` | S8 |
| Self-hosted servers with a private certificate cannot connect | certificate trust exists only for Proton Bridge on loopback (`bridge_tls.rs`) | S7 |
| Snail must be open for Send Later, snooze and notifications | no tray, background or launch-at-login code | S7 |
| No `LICENSE` file | `Cargo.toml` says `MIT OR Apache-2.0`; the repository has no licence text | S0 |

## Decisions to make first

Each of these reverses something `plan.md` decided when Snail was a personal tool. They are the
owner's to make, and several have lead times, so they come before the work.

1. **Snail is a product.** `backlog-prod.md` already assumed this for D1 and D11. Say so in
   `plan.md`'s preamble so the two documents stop disagreeing. *Recommended: yes.*
2. **Google verification.** Without it, the 101st Gmail user cannot sign in, and the cap never
   resets. `plan.md` §6.2 prices the fix at a domain, a privacy policy, and an annual CASA
   assessment (it estimated $600–700 a year). The alternative for Gmail is IMAP with an app
   password, which Snail's IMAP engine can already serve but which loses the REST sync and is
   unavailable on many Workspace accounts. *Recommended: start verification now, because it is
   the longest lead time in this file, and ship the app-password route as the fallback (S2.3).*
3. **Microsoft publisher verification.** A built-in Entra client ID from an unverified publisher
   will be blocked from user consent in many work tenants. Check the current rule, then verify
   the publisher. *Recommended: yes; it needs the same domain as Google's.*
4. **Signing identities.** An Apple Developer ID and a Windows code-signing certificate, both in
   the name people will see in the security prompt. *Recommended: yes; D1.1 is otherwise done.*
5. **Message filters.** `plan.md` says no rules engine. Thunderbird users sort mail with filters
   more than with any other feature. *Recommended: Adapt, as S7.1 describes.* **Decided 2026-12-22 (owner): yes.**
6. **Import and local-only mail.** `plan.md` says no mbox import because "the mail is on the
   server". For Thunderbird users it often is not: Local Folders and POP accounts hold mail that
   exists nowhere else. *Recommended: Adapt, as S6.2 describes.*
7. **Screen-reader support.** This depends on GPUI, not on Snail. Decide after the S4.1 spike
   whether 1.0 waits for it or ships with a stated limitation. *Answered by the spike on
   2026-12-24: the pinned GPUI already speaks to all three systems, so Snail labels its views now.
   What is missing is listed in `docs/ACCESSIBILITY.md`.*

---

## S0 — Land what exists · **P0**

At the time of the review, most of `backlog-prod.md` existed only in the working tree. The work
landed on `main` in [PR #6](https://github.com/s4njee/snail/pull/6).

- [x] **S0.1 — Commit the working tree.** Split it into reviewable commits by area (accounts,
      mail actions, compose, hygiene, privacy, contacts, search, notifications, reminders sync),
      each building and passing tests. Push, and get CI green on all three platforms.
- [x] **S0.2 — Add the licence.** `LICENSE-MIT` and `LICENSE-APACHE` to match `Cargo.toml`, and
      include them in every package.
- [x] **S0.3 — Run the suite and record it.** Record the pass count per platform
      and the ignored tests (Dovecot, live CalDAV) with how to run them.
- [x] **S0.4 — Reconcile `plan.md`'s checkboxes.** 47 were open, including E1 shell stories that
      plainly shipped. Tick what is done so the open list is the real list.
- [x] **S0.5 — Cut Preview 2** from the landed tree and update the README's feature list.
      The four published archives passed their package checks. Their SHA-256 checksums,
      application licences and font notices were verified after download.
      [Preview 2](https://github.com/s4njee/snail/releases/tag/v0.1.0-preview.2)
      · [Release workflow](https://github.com/s4njee/snail/actions/runs/50867226206)

### Preview 2 test record

`cargo test --workspace --locked` on 2026-12-21, with Rust 1.97.1.
[GitHub Actions run](https://github.com/s4njee/snail/actions/runs/50861725592)

| Platform | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Linux x86-64 (CachyOS) | 729 | 0 | 32 |
| Linux x86-64 (GitHub Actions) | 729 | 0 | 32 |
| macOS arm64 (GitHub Actions) | 729 | 0 | 32 |
| Windows x86-64 (GitHub Actions) | 729 | 0 | 31 |

On Linux, the opt-in Dovecot suite passed all 25 tests, and the disposable IMAP/SMTP setup
test and live feed check each passed. The live CalDAV probe, audio playback and large-store
benchmarks were left opt-in. See [test commands](BUILDING.md#tests) for prerequisites and commands.

## S1 — Install and run · **P0**

- [ ] **S1.1 — Signed packages (D1.1).** The scripts exist. Outstanding: the first Developer ID
      signed and notarised DMG, the first Authenticode-signed installer, and a clean-machine
      install of each. Move signing into the release workflow so a tag produces signed artefacts.
- [ ] **S1.2 — Prove the updater on a real release.** Publish a signed feed, update a clean
      install from version N to N+1 on macOS, Windows and AppImage, and confirm the store
      migrates. Fixtures cover this today; a live release does not.
- [x] **S1.3 — Linux without Vulkan.** Today a machine with no Vulkan driver cannot start Snail.
      At minimum, detect it and show a native dialog that names the problem. Then test a
      software Vulkan driver (Mesa lavapipe) as a supported slow path for VMs and old hardware.
      *(Without a Vulkan driver GPUI 0.3.5 now draws with OpenGL; with neither, a dialog of
      zenity, kdialog or xmessage, or a notification, names the driver to install. Checked with
      the drivers hidden one after the other, with zenity. Mesa's software Vulkan and OpenGL both
      run Snail; the backlog's screenshots and checks since December 2026 were made that way. A
      graphics card whose OpenGL is too old has not been tried.)*
- [ ] **S1.4 — Flathub.** Thunderbird users on Linux install from Flathub or their distribution.
      Submit the existing Flatpak manifest; it also solves updates on Linux.
- [ ] **S1.5 — Linux and Windows passes (E18.5, E18.6, E19.13).** The functional pass on GNOME
      and KDE under Wayland and X11, fractional scaling at 125/150/200 %, and the Windows
      clean-machine matrix.
- [ ] **S1.6 — More targets (P2).** Linux arm64 and Windows arm64 builds; `winget` and Homebrew
      cask entries once signing is in place.

## S2 — Sign-in that works for strangers · **P0**

- [ ] **S2.1 — Google OAuth verification** *(decision 2; long lead)*. Domain, homepage, privacy
      policy, demo video, scope justification, CASA. Until it lands, the README and first-run
      screen must say Gmail sign-in is limited.
- [ ] **S2.2 — Microsoft publisher verification** *(decision 3)*, then ship the client ID in
      release builds so users never see the client-ID field.
- [x] **S2.3 — Gmail over IMAP as a fallback.** Offer "Use an app password instead" on the Gmail
      sign-in screen, mapping Gmail's IMAP folders to labels without duplicating messages that
      carry several labels. This removes verification as a single point of failure.
      *(Built with a "Use an app password instead" button on the Google sign-in screens and a
      Gmail choice in the mail form. All Mail serves as the Archive and holds only mail that is in
      no other folder; labels are read from the message and shown as tags, so a message is stored
      once. Tested against a stand-in for Gmail's IMAP server, not against Gmail itself.)*
- [ ] **S2.4 — Live account matrix (D2, D11.3).** Sign in, sync, send, receive, move, delete and
      reconnect against: Gmail personal and Workspace, iCloud, Outlook.com, Microsoft 365,
      Fastmail, Yahoo, Proton Bridge, and three self-hosted stacks (Dovecot is covered; add
      Cyrus and one all-in-one server such as Stalwart or Mailcow). Keep the results in a
      checked-in table and rerun it before each release.
- [x] **S2.5 — Private certificates (P1).** When a server presents a certificate the system does
      not trust, show its fingerprint and let the user trust exactly that certificate for that
      account. Generalise what `bridge_tls.rs` does for Proton Bridge. Never offer "ignore
      certificate errors".
      *(Done for mail (IMAP, SMTP) and CalDAV accounts; hosted presets never get the offer. Feed
      services still need a certificate the system trusts.)*

## S3 — Do not lose mail · **P0**

A mail client that loses or corrupts mail once is uninstalled and not forgiven.

- [x] **S3.1 — Store safety (D11.2, E18.7).** Back up the store before each migration, keep two,
      roll back on failure and say so. Detect corruption and rebuild from the server while
      keeping the outbox, drafts, snoozes and local reminders. Test kill -9 during sync and a
      full disk.
      *(Done. docs/DATA.md says how it behaves. Measured on 200,000 messages: the rebuild took 17
      seconds in a debug build.)*
- [x] **S3.2 — Panic capture (D11.1, E17.6).** A panic hook that writes the panic and the last
      log lines to a file, a sync-worker or renderer panic that does not take the app down, and
      *Copy diagnostics* in Settings. Nothing is uploaded.
      *(Done. Reports go to the log folder. A panic in the window itself still ends the app, and
      the next launch says so.)*
- [ ] **S3.3 — Fuzz every untrusted parser (E17.5).** Only the pack reader and PGP parser are
      fuzzed. Add MIME, HTML and CSS, iCalendar, vCard and feeds, and run them in CI.
      *(Done but for one: `scripts/fuzz.sh` runs MIME, iCalendar, vCard, feeds, PGP and packs, and
      CI gives each two minutes. The HTML and CSS target is written but not in CI, because it
      crashes at once on deep nesting and on a colour that is not ASCII. PR 11 fixes both; add
      `html_css` to the script's list, and run the ignored `deeply_nested_html` test, once it is
      merged. The stylesheet parser in
      `html_view.rs` is in the app crate, out of its reach.)*
- [x] **S3.4 — Outbox guarantees.** A test for each provider that a message is sent exactly once
      across a crash, a network drop mid-send and a token expiry, and that the sent copy is
      filed. Settles the iCloud questions in D11.3.
      *(Done. A connection lost after the message was handed over used to be retried, which could
      deliver it twice. Snail now looks for the message in Sent and otherwise asks.
      tests/outbox.rs breaks SMTP at each point, and Gmail's API has the same tests. What iCloud
      itself does still needs a live account (D11.3).)*
- [x] **S3.5 — Destructive-action audit.** List every path that deletes on the server (expunge,
      empty Trash, folder delete, "mail deleted elsewhere" during resync) and give each a test
      that the wrong mailbox or a stale UID cannot be hit. Include the Gmail long-offline resync
      case from D11.3.
      *(Done: docs/DELETING.md lists every path with its guard and its test. New: Gmail catches up
      on deletions and labels after its history has run out, a folder replaced on the server is
      not deleted, and a calendar delete without an ETag looks first.)*
- [x] **S3.6 — Remove all local data (D11.5),** including keychain entries, and document where
      data lives.
      *(Done: Settings, Advanced, Remove all data, and docs/DATA.md.)*

## S4 — Accessibility and languages · **P0 / P1**

Thunderbird works with screen readers and ships in dozens of languages. Snail has neither, and
this is the section most dependent on code Snail does not own.

- [x] **S4.1 — Screen-reader spike (P0 to decide, D10.1).** Find out what the pinned GPUI
      (`gpui-pre 0.3.5`) exposes to VoiceOver, NVDA and Orca, and what upstream plans. Output: a
      dated decision for decision 7, and either a labelling plan or a stated limitation in the
      README.
      *(Done 2026-12-24. GPUI 0.3.5 carries AccessKit for AT-SPI, Windows and macOS; only ids and
      roles were missing, so the answer is to label the views, not to state a limitation. See
      docs/ACCESSIBILITY.md.)*
- [x] **S4.2 — Text size (P0, D10.2).** A setting for interface and message text, and
      Cmd/Ctrl `+` / `-` in the reading pane. There is no such setting today.
      *(Done: Settings, Appearance has an interface size and a message text size, 80% to 200%.
      Checked at 150% in Mail and Calendar on Linux.)*
- [x] **S4.3 — Contrast (P0, D10.3).** Fix the two pinned failures and delete the exceptions in
      `snail-ui/src/theme.rs`.
      *(Done, for the timestamp and label tones of Light and Dark on every ground too, not only
      the two pinned pairs.)*
- [x] **S4.4 — Keyboard reach and focus ring (P1, D10.4, C8.4, R11.6).** Every control reachable
      and visibly focused, in all three workspaces.
      *(Done: Tab reaches every control in all three workspaces with a ring, F6 leaves a box where
      Tab indents, and Tab stays inside a dialog. Tried on Linux; Windows and macOS not run.)*
- [ ] **S4.5 — Input methods (P0 to verify).** Confirm that CJK IME composition, dead keys and
      emoji input work in Compose, search and Quick Add on all three platforms. A client that
      cannot type Japanese is not usable in Japan regardless of translation.
      *(Linux done 2026-12-24 on X11 with IBus: Chinese (libpinyin), Korean (hangul), dead keys and Enter during a
      composition work in Compose, search and Quick Add. Before that the first Chinese, Korean or
      accented word from an input method closed Snail; vendor/xim-ctext replaces the decoder that
      panicked. Still to try: a Japanese engine, Wayland, Windows and macOS.)*
- [x] **S4.6 — Localisation scaffolding (P1, D10.5).** Move strings out of the views into
      message catalogues, format dates and numbers by locale, and ship two complete languages
      to prove the pipeline. German and French are a sensible first pair given where
      Thunderbird's users are (my assumption; check download statistics).
      *(Every text goes through the translations in crates/snail-ui/src/words.rs, with a Language
      setting that follows the computer by default. German and French are complete but written by
      a machine; nobody who speaks them has read them all. The app was used in both on Linux:
      every workspace and Settings page, and the main forms. Quick Add still reads English only.
      The right to left part of D10.5 is separate work. See docs/TRANSLATING.md.)*
- [ ] **S4.7 — Right-to-left mail (P1).** Bidi text and `dir="rtl"` in the reader and Compose.
      Interface mirroring can wait for an RTL translation. *(Done in the reader, for HTML and
      plain-text mail. In Compose the subject aligns right and sent HTML carries `dir="auto"`; the
      message body still aligns left and its caret is misplaced in right-to-left text, because the
      pinned GPUI's multi-line editor supports neither.)*

## S5 — Every message is readable · **P0 / P1**

Thunderbird renders mail with a browser engine, so it shows everything. Snail's renderer is a
deliberate subset, which is a security strength and a fidelity risk. The risk needs a number
and a way out.

- [x] **S5.1 — Escape hatch (P0).** *Open in browser* for the current message: write the
      sanitised HTML to a temporary file with remote content still blocked unless the user has
      allowed that sender. *(It was already there: the reader's Open in browser button.)*
- [ ] **S5.2 — Measure fidelity (P0).** Run the renderer over a corpus of real mail (whatever the
      owner's store has downloaded of an account `BENCH.md` puts at about 670,000 messages) and
      report how many messages use each unsupported feature and how many of those degrade
      visibly. Publish the number and pick a target. *(The tool is built: `snail render-report`,
      see `docs/html-css-subset.md`. It still has to be run on the owner's store.)*
- [x] **S5.3 — Close the largest gaps the corpus shows (P1).** Likely candidates: `float` for
      image-beside-text layouts, `max-width` media queries so responsive newsletters take their
      narrow layout, and `@media (prefers-color-scheme)` or a dark-mode adaptation for HTML mail.
      *(All three candidates are done. The width queries already worked. Mail without dark colours
      of its own stays on white. S5.2's numbers may add more.)*
- [x] **S5.4 — Attachments (P1).** Save all, open with the default app, and inline preview for
      images and PDFs.
      *(Done. Clicking an image or PDF shows it under the message, page by page; Open still hands
      it to the default app. A PDF is drawn by a separate, short-lived copy of Snail (hayro, safe
      Rust).)*
- [x] **S5.5 — Odd mail (P1).** A fixture set for `multipart/related` nesting, TNEF
      (`winmail.dat`), `message/rfc822` attachments, calendar invitations from Outlook and
      Google, broken charsets, and very large messages.
      *(Done: 43 messages in `snail-core/tests/fixtures/odd-mail`, checked by
      `tests/parser_corpus`. `winmail.dat` is kept whole as an attachment; Snail does not unpack
      it.)*

## S6 — Switching from Thunderbird · **P1**

- [x] **S6.1 — Import accounts from a Thunderbird profile.** Find the default profile, read
      server settings, identities and signatures from `prefs.js`, and pre-fill Snail's account
      forms. Passwords are not imported: the user signs in again, which OAuth requires anyway.
      *(Done. Settings → Accounts → Add account → From Thunderbird lists the profile's accounts;
      Set up fills in the form, and names, reply-to addresses and signatures follow once it
      connects. First run offers the same accounts. Address books are imported from there too.
      Tried on a made-up profile, not on a real one.)*
- [x] **S6.2 — Local mail** *(decision 6)*. Add an **On This Computer** account that holds mail
      Snail does not sync anywhere, stored in the existing archive packs. Import mbox files and
      Thunderbird's Local Folders into it, and allow moving messages into it from any account.
      This is also the answer for POP users (see Declined).
      *(Done. Folders on this computer hang off the same local account as local calendars.
      Settings → Accounts imports mbox files, .eml messages and Thunderbird's folders, and the
      Thunderbird import offers Local Folders and a POP account's mail. Importing again adds only
      what is new. Manage folders makes, renames and deletes them, and their Trash is emptied by
      hand only.)*
- [x] **S6.3 — Address book import.** vCard and CSV into a local address book, which requires
      S8.2.
      *(Done. Settings → Contacts → Import a file reads vCard, CSV (Thunderbird, Google and
      Outlook headings) and Thunderbird's LDIF. Importing the same file again adds nothing.)*
- [x] **S6.4 — Filter import.** Read `msgFilterRules.dat` into S7.1's rules, and list what could
      not be translated.
      *(Done, from the same place, for an account already connected. An any-of filter becomes one
      filter for each condition. What cannot come along is listed with the reason.)*
- [x] **S6.5 — Calendar import (C1.4).** `.ics` import and export.
- [x] **S6.6 — "Coming from Thunderbird" guide.** One page mapping concepts (tags, Local Folders,
      unified folders, quick filter, saved searches, the shortcuts that differ) and stating
      plainly what Snail does not do. *Done: `docs/FROM_THUNDERBIRD.md`. Update it as features land.*
- [x] **S6.7 — Thunderbird shortcut preset (P2).** The Keyboard pane already reads from one
      command catalogue; add a preset.
      *(Done: Settings, Keyboard, Thunderbird. Number keys for tags and marking a thread read are
      not included.)*

## S7 — Mail features Thunderbird users rely on · **P1**

- [x] **S7.1 — Message filters (Adapt)** *(decision 5)*. Local rules run on arrival and on demand
      over a folder. Conditions: from, to, subject, list ID, has attachment. Actions: move, mark
      read, flag, tag, delete, skip notification. No scripting, no regular expressions, no
      ordering puzzles: first match wins. Where the server can do it (Gmail filters, which
      Block Sender already uses), offer to create the rule there so it works when Snail is
      closed. *Done.*
- [x] **S7.2 — Identities.** Several From addresses per account, each with a name, signature and
      reply-to. A From picker in Compose, across accounts. Reply from the address the message
      was sent to. Read Gmail's send-as list.
- [x] **S7.3 — Tags on IMAP (Adapt).** Show and set IMAP keywords through the label interface
      Gmail accounts already use, including Thunderbird's `$label1`–`$label5` so existing tags
      appear with their names.
      *(Done. The picker (T) also puts Gmail labels on a message without moving it, and a filter
      can tag, which finishes S7.1. A server that keeps no keywords refuses the tag and it comes
      off again.)*
- [x] **S7.4 — Keep working when the window is closed.** An option to close to the tray or menu
      bar and to start at login, so Send Later, snooze and notifications do not depend on a
      visible window. The Send Later text already admits this limitation.
      *(Done: Settings, General. Closing the window keeps Snail in the tray on Linux and Windows
      and in the Dock on a Mac, and Start at login opens it hidden. Tested on Linux; the Windows
      code has only been compiled, and the Mac code is untested.)*
- [x] **S7.5 — Move and copy between accounts.** Drag and drop moves within one account today.
      *(Done. Move (m), Copy (Shift-m) and drag and drop reach every account's folders. Mail for
      another server is uploaded on the next sync, and a moved original goes to the Trash only
      once the server has the copy. Tested against Dovecot; Gmail's upload has not run against
      Gmail.)*
- [x] **S7.6 — Finish drag-out (D3.2, D3.8)** on Windows and X11.
      *(Done. X11 tried against a GTK window; the Windows side uses the shell's own drag and has
      only been compiled.)*
- [x] **S7.7 — Saved searches (P2, Adapt).** Pin a search to the sidebar. This is the narrow
      form of the smart folders `plan.md` declined.
      *(Save search above the results keeps the typed words and pressed filters in the sidebar.)*
- [x] **S7.8 — Templates and read receipts (P2).** Both are in `backlog-prod.md`'s "Ideas to
      revisit". Receipts: request on send, answer only when asked, never automatically.
      *(Templates open from the compose window and stay on this computer. A receipt can be
      requested per message. A request from someone else shows two buttons, and nothing is sent
      until one is pressed.)*
- [x] **S7.9 — Proxy support (P2).** Honour the system proxy and a SOCKS setting for IMAP and
      SMTP. Only feeds, CardDAV and PDF fetches mention a proxy today.
      *(Settings, General, Internet connection. The computer's own proxy is used by default, and a
      SOCKS5 proxy carries everything: web requests, IMAP and SMTP. Of the system's settings, only
      a SOCKS proxy applies to mail servers. A SOCKS proxy set only in the macOS network settings
      is not read, so it has to be entered here.)*
- [x] **S7.10 — Server-side rules through ManageSieve (P2).** For Fastmail, Dovecot and similar,
      once S7.1 exists.
      *(Settings, Filters, Also run on the server, for accounts set up with their own mail
      servers. Tested against Dovecot. Snail asks before switching off a script it did not write
      and switches it back on afterwards. Fastmail takes Sieve only through its website, so it is
      not offered there.)*

## S8 — Calendar and contacts · **P1**

Thunderbird users are disproportionately on Fastmail, Nextcloud and self-hosted servers (my
assumption), where open standards matter more than Google and Apple integrations.

- [ ] **S8.1 — Verify generic CalDAV (C1.6).** Built, never tested against a live server. Test
      against Fastmail, Nextcloud and Radicale, including tasks.
      *(Radicale 3.9 done: calendars, events, conflicts, deletions and tasks, by
      `scripts/caldav-test/run.sh`. An account with no calendars yet can now be connected. Still to do: Fastmail
      and Nextcloud, which need live accounts.)*
- [x] **S8.2 — Generic CardDAV and a local address book (Adapt).** Contacts sync only for Google
      and iCloud. Add any CardDAV server, and a local book that can be edited: name, addresses,
      phone, note. This reverses D7's "no address book editor" in its narrowest form, because
      imported contacts with no server need somewhere to live.
      *(Done. Settings → Contacts lists every contact and edits the ones on this computer (name,
      addresses, phones, note). A calendar server's address books are read too, also when a
      provider gives contacts an address of their own. Both are offered when writing from any
      account, and a sender can be added to the book on this computer. Checked live on Radicale.)*
- [x] **S8.3 — Calendar management (C1.3).** Create, rename and recolour calendars where the
      provider allows.
      *(Done. A new calendar can go to a Google or CalDAV account (`calendar_management.rs`), and
      a new name or colour is sent to the provider first. When it refuses, the change stays on
      this computer and Snail says so. Checked live on Radicale; Google against a stand-in
      server only, and iCloud not at all.)*
- [ ] **S8.4 — Invitation round trip.** Send an invitation from Snail and answer one in Snail,
      with the other side on Outlook, Google Calendar and Thunderbird. Confirm each side shows
      the right state.
      *(Built 2026-12-24; open until the live round trips are done. Google and CalDAV servers that schedule
      write to guests themselves; for every other calendar Snail now mails invitations, changes
      and cancellations, sends answers as text/calendar replies from the invited address, and
      notes answers that come from the guest. Editing one day of a shared series no longer loses
      the organizer, other changed days or other apps' properties; checked against Radicale. Still
      to be tried with real accounts: Google Calendar, Outlook and Thunderbird as the other
      side.)*
- [ ] **S8.5 — Free/busy (P2).** Only if S8.4 shows people asking for it.

## S9 — Performance at Thunderbird scale · **P1**

Thunderbird users have large, old mailboxes. Snail's store benchmarks are strong, but the
budgets in `plan.md` §4 have not been measured end to end.

- [ ] **S9.1 — Budgets (E17.1–E17.4).** Startup, list scroll, message open and search against
      the 200,000-message fixture on all three platforms, recorded in `BENCH.md`.
      *(Partly: `scripts/bench-app.py` and `open_bench.rs` measure all four, and a Linux cloud
      container is within the Linux budgets. macOS, Windows and Linux on real hardware are not
      measured.)*
- [x] **S9.2 — Half a million messages (E20.11).** The synthetic benchmark, plus memory.
      *(Measured in a cloud container, with results in `BENCH.md`. The download holds up: 18
      minutes in 18 MB of memory. The window does not yet: up to 10 s to the first frame, and
      404 MB with the list open.)*
- [x] **S9.3 — First sync of a large IMAP account.** A 100,000-message folder on Dovecot: time
      to first usable inbox, time to complete, memory, and the same numbers for Thunderbird on
      the same machine. Publish the comparison if it is favourable.
      *(Measured with `s9_first_sync.rs` in a cloud container: 0.4 s to a screenful of new mail,
      16 minutes for all 100,000. Each pass lists the whole folder again, which is the next thing
      to fix. Thunderbird was timed too; publishing that is for Sanjee to decide.)*
- [ ] **S9.4 — Idle cost.** CPU and battery with three accounts idle for an hour.

## S10 — Being a project people can rely on · **P1**

- [ ] **S10.1 — A website** with downloads, a privacy policy and a contact address. Google and
      Microsoft verification both require it.
- [x] **S10.2 — `SECURITY.md`** with a disclosure address and a response commitment, and a short
      threat model: what the sanitiser, the image policy and the keychain do and do not protect
      against. *Done. The report form needs private vulnerability reporting turned on in the
      repository's settings; until then `SECURITY.md` gives a fallback.*
- [x] **S10.3 — User documentation in one place.** The `docs/` pages are good and scattered.
      Give them an index and a "first hour" guide. *Done: `docs/README.md`, `docs/FIRST_HOUR.md`.*
- [ ] **S10.4 — Release rhythm.** A changelog, a stated cadence, and a stable and preview
      channel (the update feed already supports a separate endpoint). *The changelog and the
      cadence are written (`docs/DISTRIBUTION.md`). The channels wait for signed releases (S1.1,
      S1.2).*
- [x] **S10.5 — Issue intake.** Templates that ask for *Copy diagnostics* output (S3.2). *Done, with
      the log as the fallback.*
- [x] **S10.6 — GPUI dependency watch.** Snail pins pre-release GPUI. Record the upgrade
      procedure and which upstream issues Snail is waiting on: accessibility, the OpenGL path,
      fractional scaling.
      *(Done: docs/GPUI.md lists what is pinned, each workaround with the place it lives, a
      monthly check and how to upgrade. GPUI Kit 1.0 came out on 14 December 2026; that upgrade is
      a pull request of its own.)*

---

## Declined against Thunderbird, and why

| Thunderbird feature | Verdict | Reason |
|---|---|---|
| POP3 accounts | Decline | Snail's store is a replica of a server. POP users get S6.2: import their mail locally and connect the account over IMAP, which nearly every provider now offers. |
| Exchange (EWS) | Decline | Microsoft mail uses IMAP and SMTP with OAuth (D2.2). Tenants that disable IMAP cannot use Snail; say so in the docs. Microsoft is retiring EWS in Exchange Online, so if this gap proves large the answer is Microsoft Graph, not EWS. |
| Add-ons and extensions | Decline | Security and maintenance cost. S7 covers what the most-used add-ons provide. |
| Newsgroups and chat | Decline | Not mail. |
| Tabs | Decline | Message windows (D3.4) and workspaces cover it. |
| Adaptive junk filter | Decline | Classification stays with the server (D3.11). |
| Full address book (lists, photos, custom fields, LDAP) | Decline | S8.2 is deliberately small. |
| Customisable toolbars and column layouts | Decline | One good layout, with density and sort. |
| Primary password | Decline | Credentials are in the OS keychain. |
| Enterprise policies | Decline | Revisit only if an organisation asks. |

## Not on the critical path

Work in the other backlogs that is worth doing and should not delay anything above:

- **E21** mail-by-month experiments, **E24–E27** (xz codec, archive benchmark, compression
  activity, Xcalibur theme), and **E23.7** dictionaries.
- **R10.1a** Inoreader (the other feed services sync since 2026-12-23) and the rest of the open
  R-items. Feeds is already beyond what
  Thunderbird's feed reader does.
- **C8** quick-add corpus and budgets, beyond what S4.4 and S8 name.
- AI summaries, categories and anything else in `backlog-prod.md`'s declined table.

## Milestones

**Preview 2 — the code people can see is the code that exists.**
S0 complete; S3.1 and S3.2; S4.2 and S4.3; S5.1. Decisions 1–6 made, and S2.1, S2.2 and S10.1
started because they have lead times.
*Exit:* a tagged build from committed code, CI green on three platforms, and no known way to
lose the store on upgrade.

**Public beta — a stranger can install it and sign in.**
S1.1–S1.5; S2 complete, or S2.3 shipped with S2.1 in progress; S3 complete; S4.1 decided and
S4.5 verified; S5.2; S10.2 and S10.5.
*Exit:* a signed install and one self-update on each platform; the live account matrix passes;
ten outside users run it for two weeks with no mail lost.

**1.0 — a Thunderbird user can switch.**
S6.1–S6.6; S7.1–S7.6; S8.1–S8.4; S4.4, S4.6 and S4.7; S5.3–S5.5; S9; the rest of S10.
*Exit:* five long-time Thunderbird users migrate using only the guide (S6.6), use Snail as their
only client for a month, and each can name what they miss. Nothing they name is P0 or P1 here.

**After 1.0.** The P2 items, then whatever those five people named.
