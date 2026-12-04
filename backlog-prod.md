# Snail — production backlog

What stands between Snail and a build other people can install and use every day, measured
against the two clients people will compare it with: **Apple Mail** (macOS) and **Thunderbird**
(desktop). Written 2026-12-03 from the state of the code on `experimental/mail-by-month`.

## How to read this

**The premise still holds.** `plan.md` says *fewer features* and calls Thunderbird the anti-goal.
So this is not a list of everything those two do. Each gap gets a verdict:

- **Adopt:** people will notice it missing on day one, and doing it well fits Snail.
- **Adapt:** the need is real, but Snail should meet it more narrowly than they do.
- **Decline:** deliberately left out, with the reason.

**Priority:**

- **P0, ship blocker:** don't hand the app to anyone else without it.
- **P1, first-week annoyance:** someone switching from Apple Mail or Thunderbird hits it within a
  week.
- **P2, later:** worth doing, but not a reason to wait.

**One decision first.** `plan.md` calls Snail *a personal tool, not a product*, and drops signed
installers, onboarding and crash reporting on that basis. Deploying it to others reverses that
decision. D1 and D11 assume the reversal; if Snail stays personal, most of D1 drops to P2.

**Snail today, in one paragraph.** Gmail (REST) and iCloud (IMAP/SMTP) accounts; local SQLite store
with a 30-day backfill; custom HTML renderer with remote images blocked per sender, tracking pixels
stripped and a link-mismatch (phishing) check; threading, triage with undo, undo send, an offline
outbox; full-text search; OpenPGP sign/encrypt/verify; a calendar with five views, editor,
recurrence and reminders; command palette and keyboard shortcuts; light, dark and two Blackbird
themes; notifications and a macOS Dock badge; experimental browse-by-month (E21). Packaging is a
macOS `.app` script and a Windows ZIP script; there is nothing for Linux.

---

## D1 — Install, update and system integration · **P0**

Apple Mail is the system mail app; Thunderbird ships signed installers, updates itself and offers
to become the default mail client on first run.

**Snail today:** an unsigned macOS bundle script, a Windows packaging script (E19, unfinished),
nothing for Linux. No update mechanism. Not registered for `mailto:` links or `.eml` files, so
clicking an email link elsewhere opens another client.

**Verdict: Adopt.**

- [ ] **D1.1 — Signed builds.** macOS: Developer ID signing and notarization, shipped as a DMG.
      Windows: a signed installer (Authenticode) as well as the ZIP. Linux: Flatpak first, with an
      AppImage as the fallback, and a `.desktop` file and icon.
- [ ] **D1.2 — Updates.** Check a signed release feed on launch and daily, show what changed, and
      install on the next quit. macOS can use Sparkle's appcast format; Windows and Linux can reuse
      the feed. Updates must never touch the store without its migration path (see D11.2).
- [ ] **D1.3 — Default mail app.** Register for `mailto:` (Info.plist `CFBundleURLTypes`, the
      Windows `mailto` protocol handler, `x-scheme-handler/mailto` in the `.desktop` file). Offer
      to become the default once, from onboarding, never nagging. A `mailto:` URL opens Compose
      with To, Cc, Subject and Body filled in (RFC 6068).
- [ ] **D1.4 — Open `.eml` files.** Double-clicking a `.eml` in Finder, Explorer or a file manager
      opens it in a reading window, without importing it into an account.
- [ ] **D1.5 — Unread badge everywhere.** macOS has it. Add a Windows taskbar overlay icon, and on
      Linux the launcher count (`com.canonical.Unity.LauncherEntry`), which GNOME and KDE both
      honour.

**Done when** a fresh machine installs Snail without a security warning, Snail updates itself, and
a `mailto:` link in a browser opens a filled-in Compose window.

## D2 — Accounts beyond Gmail and iCloud · **P0 / P1**

Apple Mail and Thunderbird both take any IMAP account, Microsoft 365 / Outlook.com, Yahoo and
others, and both fill in server settings from the address. Thunderbird uses its ISPDB and
`autoconfig` files; Apple Mail uses its own provider list.

**Snail today:** only Gmail and iCloud. The E4 IMAP/SMTP engine is already generic (it is tested
against Dovecot), so most of the work is setup and authentication, not sync.

**Verdict: Adopt** for generic IMAP and Microsoft; **Decline** for Exchange protocols.

- [ ] **D2.1 — Any IMAP/SMTP account (P0).** Address and password, with settings discovered from
      RFC 6186 SRV records (done for iCloud), then Mozilla's ISPDB and `autoconfig.<domain>`,
      then a manual form. Folder mapping uses SPECIAL-USE flags, as iCloud does.
- [ ] **D2.2 — Microsoft 365 and Outlook.com (P1).** OAuth2 with XOAUTH2 over IMAP and SMTP.
      `mail-send` already speaks XOAUTH2; `async-imap` needs an `Authenticator`. Basic-auth app
      passwords are being retired by Microsoft, so OAuth is the only lasting route.
- [ ] **D2.3 — Fastmail, Yahoo, Proton Bridge (P1).** These are generic IMAP with app passwords,
      plus one known-provider entry each so setup is one field.
- [ ] **D2.4 — Account health in Settings (P1).** Last sync, last error and the connection in
      plain words ("iCloud refused the password: create a new app-specific password"), with a
      Reconnect button. Much of this exists; make it consistent across account kinds.
- **Declined: Exchange EWS and ActiveSync.** Microsoft is moving clients to Graph and IMAP/OAuth,
  and EWS is a large protocol for a shrinking audience.

## D3 — Everyday mail actions · **P1**

The things people do without thinking in Apple Mail and Thunderbird, and stop at in Snail.

- [ ] **D3.1 — All Inboxes and Flagged (Adopt).** Apple Mail's *All Inboxes* and *Flagged*
      mailboxes, and Thunderbird's unified folders. The sidebar lists each account's Inbox
      separately today. These two are built-in views, not user-defined smart folders (see Declined).
- [ ] **D3.2 — Drag and drop (Adopt).** Drag messages onto a mailbox to move them, drag an
      attachment out to the desktop, and drag files into Compose to attach them.
- [ ] **D3.3 — Select all and Mark all as read (Adopt).** For a mailbox and for search results,
      with one undo.
- [ ] **D3.4 — Open a message in its own window (Adopt).** Double-click, as in both clients, with
      Reply, Forward and Archive in the window.
- [ ] **D3.5 — Print and Save as PDF (Adopt).** From the reading pane, with the headers and the
      rendered body; on macOS, through the system print panel.
- [ ] **D3.6 — Forward as attachment, Redirect and Edit as new (Adopt).** Both clients have all
      three. Redirect resends the original with `Resent-*` headers.
- [ ] **D3.7 — View source (Adopt).** Raw headers and source (Thunderbird's Ctrl+U, Apple Mail's
      *Raw Source*). Useful for diagnosing delivery problems and spam.
- [ ] **D3.8 — Save as `.eml` (Adopt).** Save, or drag out, a message as an `.eml` file.
- [ ] **D3.9 — Manage folders on the server (Adopt).** Create, rename, move and delete IMAP folders
      and Gmail labels. Today Snail only discovers them.
- [ ] **D3.10 — Quick filters and sort (Adapt).** Apple Mail's filter button and Thunderbird's quick
      filter bar: one-click *Unread*, *Flagged*, *Has attachment*, ANDed with the current mailbox,
      reusing E21's scope plumbing. Sort by date (default), sender or size. No column-picker list
      view.
- [ ] **D3.11 — Junk (Adopt).** *Move to Junk* / *Not Junk* actions, a visible Junk mailbox for
      iCloud and IMAP, and Gmail's `SPAM` label pushed both ways. Snail does not filter spam
      itself: the provider already does, and a local Bayesian filter is Thunderbird scope.

## D4 — Compose · **P0 / P1**

- [ ] **D4.1 — Spell check (P0, Adopt).** Both clients underline misspellings and suggest fixes;
      Snail's editor has none. Use the platform checker where there is one (`NSSpellChecker` on
      macOS, the Windows spell-checking API) and Hunspell via Enchant on Linux, with the system's
      languages. Underline, suggestions on right-click, *Learn word*.
- [ ] **D4.2 — Drafts on the server (P1, Adopt).** Drafts are local only today. Save them to
      Gmail's drafts API and to the IMAP Drafts folder, so a draft started on the phone is here and
      the other way round.
- [ ] **D4.3 — Send Later (P1, Adapt).** Apple Mail has *Send Later*. Gmail's API has no scheduled
      send, so Snail holds the message in its outbox until the time comes, and says plainly that
      it sends only while Snail is running.
- [ ] **D4.4 — Attachment reminder (P1, Adopt).** Thunderbird warns when the text says "attached"
      but nothing is. Cheap, and saves a follow-up email.
- [ ] **D4.5 — Quote the selection when replying (P1, Adopt).** Select text in a message, then
      press Reply, and only that text is quoted.
- [ ] **D4.6 — Paste and drop images inline (P2, Adopt).** As inline `cid:` parts, with a size
      warning.
- **Declined: Mail Drop.** It is Apple's iCloud service for large attachments and is not available
  to third-party clients. Snail's 20 MB check (E4.20) gives the user the reason instead.
- **Declined: stationery.** Templates are listed under "Ideas to revisit" instead.

## D5 — Inbox hygiene · **P1**

Apple Mail added these over its last few releases; they are how people keep a busy inbox
manageable without writing rules.

- [x] **D5.1 — Unsubscribe (Adopt).** Show Apple Mail's *Unsubscribe* banner when a message has
      `List-Unsubscribe`. Use RFC 8058 one-click POST where offered, else the `mailto:`, and only
      ever open a web link with confirmation.
      *(Done with backlog-rss R9: the newsletter banner. One-click POSTs only to a public
      `https:` address; `mailto:` opens a draft with the list's subject and body for you to send;
      a web link opens only after you confirm. `http:` targets are ignored. Unit-tested, not yet
      clicked through.)*
- [ ] **D5.2 — Block sender (Adapt).** Apple Mail moves mail from blocked senders to Trash. Snail
      keeps a local block list applied as mail arrives, and for Gmail can offer to create a
      server filter so other devices agree.
- [ ] **D5.3 — Mute thread (Adopt).** New replies in a muted thread arrive read and send no
      notification.
- [ ] **D5.4 — Remind Me (Adapt).** Apple Mail's *Remind Me* brings a message back to the top of the
      Inbox at a chosen time. Gmail's API does not expose snoozing, so Snail does this locally: hide
      until the time, then resurface it unread. Other devices will not see the snooze, and Snail
      says so.
- [ ] **D5.5 — Follow up (P2, Adapt).** Apple Mail suggests following up on sent mail that got no
      reply. This builds on E21's "waiting on" idea and should stay opt-in.
- **Declined: rules and filters engine.** `plan.md` rules it out. D5.1–D5.3 cover what most people
  use rules for.
- **Declined: VIPs.** Also ruled out by `plan.md`.

## D6 — Privacy and security · **P1 / P2**

**Snail today:** this is already a strength. Remote images are blocked per sender, tracking pixels
are stripped, links whose text and target disagree raise a warning, and OpenPGP works.

- [ ] **D6.1 — Show what was blocked (P1, Adapt).** Apple Mail's Mail Privacy Protection hides
      your IP and loads remote content privately through Apple's relay. Snail has no relay and
      should not run one. Instead, when the user does load remote images, fetch them with no
      cookies or referrer, strip known tracking parameters from links, and show "2 trackers
      blocked" so the protection is visible.
- [ ] **D6.2 — Show the real link (P1, Adopt).** Thunderbird shows a link's destination in a status
      line on hover. Do the same, alongside the existing mismatch warning.
- [ ] **D6.3 — Sender authentication (P2, Adopt).** Read `Authentication-Results` (DKIM, SPF,
      DMARC) written by the receiving server, and mark a failing sender who claims to be a
      well-known domain. Never claim "verified" from Snail's own checks.
- [ ] **D6.4 — S/MIME (P2, Adapt).** Both clients support it, and some workplaces require it. If it
      is added, do it the same way as OpenPGP: verify and decrypt first, then sign and encrypt.
- [ ] **D6.5 — App lock (P2, Decline for now).** The operating system's account lock covers it.

## D7 — Contacts · **P1**

Apple Mail uses the system Contacts app; Thunderbird has an address book with CardDAV sync.

**Snail today:** addresses are collected from mail for autocomplete; there is no address book and
no sync.

**Verdict: Adapt.** Sync contacts read-only for names, autocomplete and avatars; leave editing to
the provider's own app.

- [ ] **D7.1 — Read-only sync.** Google People API for Gmail accounts and CardDAV for iCloud (the
      same discovery as CalDAV), on the same cadence as the calendar.
- [ ] **D7.2 — Sender card.** Clicking a sender shows the contact (name, other addresses, phone)
      with *Copy address*, *New message* and, from E21, *Mail with this person*.
- [ ] **D7.3 — Add to contacts.** Write back only this one action, for Google and iCloud.
- **Declined: a full address book editor.** It is Thunderbird scope, and the providers' own apps
  do it better.

## D8 — Search · **P1**

Thunderbird can search on the server; Apple Mail searches IMAP servers and Spotlight.

**Snail today:** local full-text search over the 30-day window, plus E21's one-off Gmail listing
for a single month.

- [ ] **D8.1 — Search on the server (Adopt).** When local results run out, offer *Search Gmail* (the
      `q=` syntax maps from Snail's) or *Search iCloud* (IMAP `SEARCH`), and show results as E21.4
      does: listed, not stored, opened on demand. This matters until E20 brings full history.
- [ ] **D8.2 — Suggestions as you type (Adopt).** Apple Mail suggests people, subjects and
      mailboxes while you type. Snail's palette already ranks candidates; reuse it.
- [ ] **D8.3 — System search (P2, Adapt).** Spotlight on macOS and Windows Search, for subject and
      sender only, so message bodies never leave the store.

## D9 — Notifications · **P1**

- [ ] **D9.1 — Actions (Adopt).** *Archive*, *Mark as read* and *Reply* in the notification, as Apple
      Mail has. The macOS and Windows notification APIs support actions; Linux supports them through
      the freedesktop spec.
- [ ] **D9.2 — Per-account and per-mailbox switches (Adopt).** For example, notify for the work
      Inbox only.
- [ ] **D9.3 — Quiet hours (P2, Adapt).** Respect the system's Focus / Do Not Disturb, and add
      nothing of Snail's own.

## D10 — Accessibility and international use · **P0**

Apple Mail inherits VoiceOver, Dynamic Type and localization from macOS. Thunderbird has
screen-reader support and dozens of languages.

- [ ] **D10.1 — Screen reader (P0).** GPUI's platform accessibility support is limited; check
      where it stands upstream and expose roles and labels for the list, reading pane, buttons and
      Compose. Without this, Snail is unusable for screen-reader users.
- [ ] **D10.2 — Text size (P0, Adopt).** A setting for interface and message text size, plus
      Cmd/Ctrl `+` / `-` in the reading pane, as Apple Mail has.
- [ ] **D10.3 — Contrast fixes found this session (P0).** Dark's filled buttons are 3.29:1 (white on
      `#5b8ee0`), below AA for 12 px text; the theme test pins it. Light's `soft` timestamp grey is
      3.52:1 on its ground. Fix both and remove the pinned exceptions.
- [ ] **D10.4 — Focus visibility (P1).** A visible focus ring on every control reachable by keyboard.
- [ ] **D10.5 — Localization (P1).** Move strings out of the views, then format dates, times and
      numbers for the locale. Add right-to-left layout in the renderer for Arabic and Hebrew mail
      (bidi text and `dir="rtl"`).

## D11 — Reliability and support · **P0**

What lets other people trust it with their mail, and lets you help them when something breaks.

- [ ] **D11.1 — Crash and panic capture (Adapt).** `plan.md` declined crash *reporting*. Keep it
      local: write panics and the last log lines to a file, and add *Copy diagnostics* in Settings
      so the user can choose to send it. Nothing is uploaded automatically.
- [ ] **D11.2 — Store safety.** Back up the store before every migration (v10 rebuilt the message
      table), keep the last two backups, and on a failed migration roll back and say so. Detect a
      corrupt store and rebuild it from the server, keeping the outbox and drafts.
- [ ] **D11.3 — Verification still owed against live accounts.**
  - iCloud: how the sent copy is filed and what the over-quota SMTP reply is (E4.17 and E4.20 work
    around both without assuming).
  - Gmail: mail deleted during an offline gap long enough to force a full resync is not removed.
  - E21: the per-day envelope's own click, and the "Keep all mail offline" link, which waits for
    E20.
- [ ] **D11.4 — The plan's unfinished milestones.** M5 has not started: performance budgets (E17),
      the Linux functional pass and fractional scaling (E18.5 and E18.6), and the Windows port
      (E19). Ship-quality on three platforms is these epics; this backlog does not repeat them.
- [ ] **D11.5 — Uninstall and data export.** Document where data lives (store, cache, keychain
      entries), and add *Remove all local data* that also clears Snail's keychain items.

---

## Declined, and why

| Feature (who has it) | Why not |
|---|---|
| Rules and filters engine (both) | `plan.md`: no rules engine. D5 covers the common cases. |
| User-defined smart mailboxes (both) | `plan.md`: no smart folders. D3.1 adds only All Inboxes and Flagged; E21's stacked scopes are the experiment. |
| VIPs (Apple Mail) | `plan.md`. |
| Import from Apple Mail, Thunderbird or mbox (Thunderbird) | `plan.md`: no local-mbox import. The mail is on the server; adding the account brings it back. |
| Exchange EWS / ActiveSync (Apple Mail) | See D2. |
| Add-ons and extensions (Thunderbird) | Security and maintenance cost; against the premise. |
| Newsgroups, chat (Thunderbird) | Not mail. (RSS was declined here too; it is now planned as its own workspace in `backlog-rss.md`.) |
| Mail Drop (Apple Mail) | Apple-only service. |
| AI summaries and Priority messages (Apple Mail) | Not without an on-device model that keeps mail local; revisit then. |
| Categories: Primary, Transactions, Updates, Promotions (Apple Mail) | Adapt later through E21's "sender kind" experiment, which has to prove its precision first. |

## Ideas to revisit

- **Templates** (Thunderbird): saved drafts used as a starting point. Cheap once D4.2 syncs drafts.
- **Multiple windows for mailboxes** (both): only if D3.4's message windows prove popular.
- **Read receipts** (both): opt-in and never automatic, if anyone asks.

## Suggested order

1. **Beta for a few people (P0):** D1.1–D1.3, D2.1, D4.1, D10.2, D10.3 and D11.1–D11.2, then
   D11.3 run against live accounts.
2. **First public release (P1):** the rest of D2, then D3, D5.1–D5.3, D7.1, D8.1, D9.1 and D10.4.
3. **After that (P2):** whatever daily use shows people miss most. Anything not on this list needs
   a reason that holds up against `plan.md`'s premise.
