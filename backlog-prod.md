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

**Snail when this backlog was written.** Gmail (REST) and iCloud (IMAP/SMTP) accounts; local SQLite store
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

**Status.** Desktop activation, the signed update client and distribution recipes are in the tree.
See [Distributing Snail](docs/DISTRIBUTION.md) for the publishing and clean-machine checks.

**Verdict: Adopt.**

- [ ] **D1.1 — Signed builds.** The release scripts now cover a Developer ID-signed and notarized
      macOS DMG, an Authenticode-signed Windows installer in addition to the ZIP, and Linux
      Flatpak and AppImage packages. The first publisher-signed build and clean-machine install
      are still outstanding. They require the publisher's keys and native release hosts.
- [x] **D1.2 — Updates.** A build with a release key checks the signed feed on launch and daily.
      Settings → Advanced shows authenticated release notes and can stage an installer for the
      next quit. Direct macOS, Windows and AppImage packages support this path. Flatpak and the
      portable Windows ZIP are updated by their normal distribution route. Installers replace
      app files only. The next launch uses the normal store migrations. Feed signing, tampered
      packages, and the Linux replacement helper have fixture coverage. A live signed release
      and clean-machine update still need to be verified.
- [x] **D1.3 — Default mail app.** Register for `mailto:` on macOS, Windows and Linux. First-run
      account setup offers the choice once. A link opens an unsent draft with To, Cc, Subject and
      Body using RFC 6068 decoding. Verified with the Linux desktop handler.
- [x] **D1.4 — Open `.eml` files.** A file opens in a separate read-only message window without
      importing it into an account. Verified through the Linux file association, including a
      filename with spaces.
- [x] **D1.5 — Unread badge everywhere.** Use the macOS Dock, a Windows taskbar overlay, or the
      Unity LauncherEntry signal on Linux. Verified the Linux signal and cross-checked Windows
      and macOS bindings. The badge is displayed where the OS or launcher supports it.

**Release gate still to verify:** a fresh machine installs the publisher-signed package without
a security warning, Snail updates from a real release feed, and the OS opens a filled-in Compose
window from a browser's `mailto:` link.

## D2 — Accounts beyond Gmail and iCloud · **P0 / P1**

Apple Mail and Thunderbird both take any IMAP account, Microsoft 365 / Outlook.com, Yahoo and
others, and both fill in server settings from the address. Thunderbird uses its ISPDB and
`autoconfig` files; Apple Mail uses its own provider list.

**Status.** First run and Settings now use the existing IMAP/SMTP sync engine for additional mail
providers. See [Mail account setup](docs/MAIL_ACCOUNTS.md) for directions and release checks.

**Verdict: Adopt** for generic IMAP and Microsoft; **Decline** for Exchange protocols.

- [x] **D2.1 — Any IMAP/SMTP account (P0).** Secure SRV discovery, Mozilla ISPDB and HTTPS
      autoconfig, with an editable manual form. Setup checks both IMAP and SMTP before saving.
      Folder mapping prefers SPECIAL-USE flags and does not depend on English folder names.
- [x] **D2.2 — Microsoft 365 and Outlook.com (P1).** Delegated IMAP/SMTP OAuth2 with browser
      sign-in, PKCE, refresh-token storage and XOAUTH2. Use a registered Microsoft Entra desktop
      client ID and a mailbox that allows both protocols. Live personal and work-account consent
      and send/receive are still release checks.
- [x] **D2.3 — Fastmail, Yahoo, Proton Bridge (P1).** Presets supply server names, ports and
      TLS modes. Fastmail and Yahoo use their app passwords. Bridge uses its own password
      and a one-time import of its public TLS certificate for the local connection.
- [x] **D2.4 — Account health in Settings (P1).** Show per-account connection state, last
      successful sync, and a plain-language failure. Reconnect updates credentials in place for
      Gmail, iCloud, IMAP, Microsoft and calendar-only servers.

**Verified locally.** Dovecot and a disposable SMTP server confirm that setup negotiates STARTTLS
before authenticating, a wrong password is rejected, and reconnect retains the account
and mailbox IDs. The hosted providers were not signed into as part of this check.

- **Declined: Exchange EWS and ActiveSync.** Microsoft mail uses IMAP and SMTP with OAuth.

## D3 — Everyday mail actions · **P1**

The things people do without thinking in Apple Mail and Thunderbird, and stop at in Snail.

**Status.** See [Everyday mail actions](docs/MAIL_ACTIONS.md) for shortcuts and platform details.

- [x] **D3.1 — All Inboxes and Flagged.** Built-in views combine the matching mail across accounts.
- [x] **D3.2 — Drag and drop.** Moving messages between folders of the same account and dropping
      files into Compose are implemented. Native drag-out is wired on macOS and Wayland. Windows
      and X11 still need an outbound native drag backend. Explicit attachment saving works there.
      *(Done. X11 tried against a GTK window; the Windows side uses the shell's own drag and has
      only been compiled.)*
- [x] **D3.3 — Select all and Mark all as read.** Select the displayed rows or mark all locally
      matching messages as read, including collapsed threads, with one undo.
- [x] **D3.4 — Open a message in its own window.** Double-click a row to open Reply, Forward, and
      Archive in a standalone reader.
- [x] **D3.5 — Print and Save as PDF.** Export headers and the sanitized rendered body. Use the
      macOS system print panel, Linux print portal, or the registered Windows PDF handler.
- [x] **D3.6 — Forward as attachment, Redirect and Edit as new.** Redirect uses a separate SMTP
      envelope and adds Resent headers. Gmail REST can forward a message as an attachment instead.
- [x] **D3.7 — View source.** See raw headers and source, with text copy and the original bytes
      available through .eml export.
- [x] **D3.8 — Save as .eml.** Saving writes the original bytes. Native .eml drag-out uses the
      same backend as D3.2, so drag-out on X11 and Windows remains open.
      *(Done with D3.2.)*
- [x] **D3.9 — Manage folders on the server.** Create, rename, move and delete IMAP folders and
      Gmail labels. Verified the IMAP operations against Dovecot. Live Gmail still needs testing.
- [x] **D3.10 — Quick filters and sort.** Unread, Flagged, and Has attachment combine with the
      current mailbox and query. Sort by date, sender, or original message size.
- [x] **D3.11 — Junk.** Move messages into and out of IMAP Junk and Gmail Spam. Spam classification
      stays with the server.

## D4 — Compose · **P0 / P1**

- [x] **D4.1 — Spell check (P0, Adopt).** Both clients underline misspellings and suggest fixes;
      Snail's editor has none. Use the platform checker where there is one (`NSSpellChecker` on
      macOS, the Windows spell-checking API) and Hunspell via Enchant on Linux, with the system's
      languages. Underline, suggestions on right-click, *Learn word*.
- [x] **D4.2 — Drafts on the server (P1, Adopt).** Save drafts to
      Gmail's drafts API and to the IMAP Drafts folder, so a draft started on the phone is here and
      the other way round.
- [x] **D4.3 — Send Later (P1, Adapt).** Apple Mail has *Send Later*. Gmail's API has no scheduled
      send, so Snail holds the message in its outbox until the time comes, and says plainly that
      it sends only while Snail is running.
- [x] **D4.4 — Attachment reminder (P1, Adopt).** Thunderbird warns when the text says "attached"
      but nothing is. Cheap, and saves a follow-up email.
- [x] **D4.5 — Quote the selection when replying (P1, Adopt).** Select text in a message, then
      press Reply, and only that text is quoted.
- [x] **D4.6 — Paste and drop images inline (P2, Adopt).** As inline `cid:` parts, with a size
      warning.
- **Usage and platform notes:** [Compose](docs/COMPOSE.md).
- **Declined: Mail Drop.** It is Apple's iCloud service for large attachments and is not available
  to third-party clients. Snail's 20 MB check (E4.20) gives the user the reason instead.
- **Declined: stationery.** Templates are listed under "Ideas to revisit" instead.

## D5 — Inbox hygiene · **P1**

Apple Mail added these over its last few releases; they are how people keep a busy inbox
manageable without writing rules.

- [x] **D5.1 — Unsubscribe (Adopt).** Show Apple Mail's *Unsubscribe* banner when a message has
      `List-Unsubscribe`. Use RFC 8058 one-click POST where offered, else the `mailto:`, and only
      ever open a web link with confirmation.
      *(Built with backlog-rss R9, and available with Feeds disabled. One-click POSTs only to a public
      `https:` address; `mailto:` opens a draft with the list's subject and body for you to send;
      a web link opens only after you confirm. `http:` targets are ignored.)*
- [x] **D5.2 — Block sender (Adapt).** Snail puts matching mail in the local Blocked Mail view.
      Gmail accounts can opt in to a separate server-side Trash filter for future matches.
- [x] **D5.3 — Mute thread (Adopt).** New replies in a muted thread arrive read and send no
      notification.
- [x] **D5.4 — Remind Me (Adapt).** Apple Mail's *Remind Me* brings a message back to the top of the
      Inbox at a chosen time. Gmail's API does not expose snoozing, so Snail does this locally: hide
      until the time, then resurface it unread. Other devices will not see the snooze, and Snail
      says so.
- [x] **D5.5 — Follow up (P2, Adapt).** Apple Mail suggests following up on sent mail that got no
      reply. This builds on E21's "waiting on" idea and should stay opt-in.
- **Usage:** [Inbox hygiene](docs/INBOX_HYGIENE.md).
- **Declined: rules and filters engine.** `plan.md` rules it out. D5.1–D5.3 cover what most people
  use rules for.
- **Declined: VIPs.** Also ruled out by `plan.md`.

## D6 — Privacy and security · **P1 / P2**

**Snail today:** this is already a strength. Remote images are blocked per sender, tracking pixels
are stripped, links whose text and target disagree raise a warning, and OpenPGP works.

- [x] **D6.1 — Show what was blocked (P1, Adapt).** Apple Mail's Mail Privacy Protection hides
      your IP and loads remote content privately through Apple's relay. Snail has no relay and
      should not run one. Instead, when the user does load remote images, fetch them with no
      cookies or referrer, strip known tracking parameters from links, and show "2 trackers
      blocked" so the protection is visible.
- [x] **D6.2 — Show the real link (P1, Adopt).** Thunderbird shows a link's destination in a status
      line on hover. Do the same, alongside the existing mismatch warning.
- [x] **D6.3 — Sender authentication (P2, Adopt).** Read `Authentication-Results` (DKIM, SPF,
      DMARC) written by the receiving server, and mark a failing sender who claims to be a
      well-known domain. In Snail, warnings are currently limited to Gmail's receiving trace.
- [x] **D6.4 — S/MIME (P2, Adapt).** Verify and decrypt, then sign and encrypt. Certificates and
      private keys imported into Snail are session-only.
- [x] **D6.5 — App lock (P2, Declined).** The operating system's account lock covers it.

See [Mail privacy and security](docs/MAIL_PRIVACY.md) for the behavior and its limits.

## D7 — Contacts · **P1**

Apple Mail uses the system Contacts app; Thunderbird has an address book with CardDAV sync.

**Snail today:** addresses are collected from mail for autocomplete; there is no address book and
no sync.

**Verdict: Adapt.** Snail syncs contacts for names, autocomplete and avatars. Existing contacts
are edited in the provider's own app.

- [x] **D7.1 — Read-only sync.** Google People API for Gmail accounts and CardDAV for iCloud (the
      same discovery pattern as CalDAV), on the same cadence as the calendar. Google access is
      opt-in and separate from mail sign-in.
- [x] **D7.2 — Sender card.** Clicking a sender shows the contact (name, other addresses, phone)
      with *Copy address*, *New message* and, from E21, *Mail with this person*.
- [x] **D7.3 — Add to contacts.** Write back only this one action, for Google and iCloud.
- **Declined: a full address book editor.** It is Thunderbird scope, and the providers' own apps
  do it better.

See [Contacts setup and behavior](docs/CONTACTS.md).

## D8 — Search · **P1**

Thunderbird can search on the server; Apple Mail searches IMAP servers and Spotlight.

**Snail today:** local full-text search over the 30-day window, plus E21's one-off Gmail listing
for a single month.

- [x] **D8.1 — Search on the server (Adopt).** When local results run out, offer *Search Gmail* (the
      `q=` syntax maps from Snail's) or *Search iCloud* (IMAP `SEARCH`), and show results as E21.4
      does: listed, not stored, opened on demand. This matters until E20 brings full history.
- [x] **D8.2 — Suggestions as you type (Adopt).** Apple Mail suggests people, subjects and
      mailboxes while you type. Snail's palette already ranks candidates; reuse it.
- [x] **D8.3 — System search (P2, Adapt).** Opt-in cards let Spotlight on macOS and Windows Search
      index subject and sender only. Message bodies and attachments stay in Snail.

See [Mail search](docs/MAIL_SEARCH.md) for setup and provider limits.

## D9 — Notifications · **P1**

- [x] **D9.1 — Actions (Adopt).** *Archive*, *Mark as read* and *Reply* in the notification, as Apple
      Mail has. The macOS and Windows notification APIs support actions; Linux supports them through
      the freedesktop spec.
- [x] **D9.2 — Per-account and per-mailbox switches (Adopt).** For example, notify for the work
      Inbox only.
- [x] **D9.3 — Quiet hours (P2, Adapt).** Respect the system's Focus / Do Not Disturb, and add
      nothing of Snail's own.

See [New-mail notifications](docs/MAIL_NOTIFICATIONS.md) for defaults and platform behavior.

## D10 — Accessibility and international use · **P0**

Apple Mail inherits VoiceOver, Dynamic Type and localization from macOS. Thunderbird has
screen-reader support and dozens of languages.

- [x] **D10.1 — Screen reader (P0).** GPUI's platform accessibility support is limited; check
      where it stands upstream and expose roles and labels for the list, reading pane, buttons and
      Compose. Without this, Snail is unusable for screen-reader users.
      *(Done with backlogv2 S4.1 and S4.4: list, reading pane, buttons, fields, dialogs and
      Compose have names and roles. Checked on Linux through AT-SPI; nobody has listened with NVDA
      or VoiceOver yet.)*
- [x] **D10.2 — Text size (P0, Adopt).** A setting for interface and message text size, plus
      Cmd/Ctrl `+` / `-` in the reading pane, as Apple Mail has.
      *(Done with backlogv2 S4.2.)*
- [x] **D10.3 — Contrast fixes found this session (P0).** Dark's filled buttons are 3.29:1 (white on
      `#5b8ee0`), below AA for 12 px text; the theme test pins it. Light's `soft` timestamp grey is
      3.52:1 on its ground. Fix both and remove the pinned exceptions.
      *(Done with backlogv2 S4.3.)*
- [x] **D10.4 — Focus visibility (P1).** A visible focus ring on every control reachable by keyboard.
      *(Done with backlogv2 S4.4.)*
- [ ] **D10.5 — Localization (P1).** Move strings out of the views, then format dates, times and
      numbers for the locale. Add right-to-left layout in the renderer for Arabic and Hebrew mail
      (bidi text and `dir="rtl"`).
      *(Texts, dates and numbers are done as backlogv2 S4.6; right to left mail is S4.7. Nothing
      mirrors the window for languages written from right to left.)*

## D11 — Reliability and support · **P0**

What lets other people trust it with their mail, and lets you help them when something breaks.

- [x] **D11.1 — Crash and panic capture (Adapt).** `plan.md` declined crash *reporting*. Keep it
      local: write panics and the last log lines to a file, and add *Copy diagnostics* in Settings
      so the user can choose to send it. Nothing is uploaded automatically.
      *(Done with backlogv2 S3.2.)*
- [x] **D11.2 — Store safety.** Back up the store before every migration (v10 rebuilt the message
      table), keep the last two backups, and on a failed migration roll back and say so. Detect a
      corrupt store and rebuild it from the server, keeping the outbox and drafts.
      *(Done with backlogv2 S3.1.)*
- [ ] **D11.3 — Verification still owed against live accounts.**
  - iCloud: how the sent copy is filed and what the over-quota SMTP reply is (E4.17 and E4.20 work
    around both without assuming).
  - Gmail: mail deleted during a long offline gap is now removed (backlogv2 S3.5), against a
    stand-in server; not yet seen with a live account.
  - E21: the per-day envelope's own click, and the "Keep all mail offline" link, which waits for
    E20.
- [ ] **D11.4 — The plan's unfinished milestones.** M5 has not started: performance budgets (E17),
      the Linux functional pass and fractional scaling (E18.5 and E18.6), and the Windows port
      (E19). Ship-quality on three platforms is these epics; this backlog does not repeat them.
- [x] **D11.5 — Uninstall and data export.** Document where data lives (store, cache, keychain
      entries), and add *Remove all local data* that also clears Snail's keychain items.
      *(Done with backlogv2 S3.6.)*

---

## Declined, and why

| Feature (who has it) | Why not |
|---|---|
| Rules and filters engine (both) | Reversed on 2026-12-22 for simple mail filters: `backlogv2.md` S7.1. Scripting stays out. |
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
