<p align="center">
  <img src="packaging/linux/dev.snail.app.png" alt="" width="84">
</p>

<h1 align="center">Snail</h1>

<p align="center"><strong>Mail, calendar, reminders, and feeds in one desktop app.</strong></p>

<p align="center">
  <a href="https://github.com/s4njee/snail/actions/workflows/ci.yml"><img src="https://github.com/s4njee/snail/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-1.97.1-9d442e?logo=rust&amp;logoColor=white" alt="Rust 1.97.1"></a>
  <a href="BUILDING.md"><img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-375b73" alt="macOS, Linux, and Windows"></a>
</p>

<p align="center">
  <a href="#downloads">Download Snail</a>
  &nbsp;·&nbsp;
  <a href="#what-you-can-do">Features</a>
  &nbsp;·&nbsp;
  <a href="#themes">Themes</a>
  &nbsp;·&nbsp;
  <a href="#build-from-source">Build from source</a>
  &nbsp;·&nbsp;
  <a href="docs/README.md">Documentation</a>
  &nbsp;·&nbsp;
  <a href="docs/SCREENSHOTS.md">Screenshot gallery</a>
</p>

[![Snail Mail in the Blackbird theme, showing the inbox and an open message in the reading pane](docs/screenshots/mail-blackbird.png)](docs/screenshots/mail-blackbird.png)

Snail is an offline-first desktop app for reading mail, planning your day, and following the sites you care about. Search the messages you’ve already downloaded without sending your query to a mail provider, see what’s due alongside your appointments, and catch up on RSS when you’re ready. Snail is built in Rust with GPUI and SQLite for macOS, Linux, and Windows.

## Downloads

Download [Snail 0.1.0 Preview 2](https://github.com/s4njee/snail/releases/tag/v0.1.0-preview.2).
The release includes ZIPs for Apple Silicon, Intel Macs and x86-64 Windows, a tar.gz for x86-64
Linux, and a SHA-256 checksum file. The macOS bundle is ad-hoc signed and requires manual
approval on some systems. The Windows ZIP is unsigned. Linux needs a Vulkan or OpenGL driver.

## Themes

The same calendar week in **Light**, **Dark**, and **Blackbird**. Click any screenshot to open it at full size. Switch themes under **Settings → Appearance**, where **System**, **Blackbird Light**, and **Xcalibur** are also available.

| Light | Dark | Blackbird |
| --- | --- | --- |
| [![Calendar Week view in Light, with a white background and color-coded events](docs/screenshots/calendar-week.png)](docs/screenshots/calendar-week.png) | [![The same Calendar Week view in the standard Dark theme](docs/screenshots/calendar-dark.png)](docs/screenshots/calendar-dark.png) | [![The same Calendar Week view in Blackbird](docs/screenshots/calendar-blackbird.png)](docs/screenshots/calendar-blackbird.png) |

See the [full Dark and Blackbird comparison](docs/SCREENSHOTS.md#dark-themes) for Mail, Calendar, Feeds, and Settings.

## What you can do

These features describe the current source. The [changelog](CHANGELOG.md) lists what isn’t in
Preview 2. If you use Thunderbird now, see [Coming from Thunderbird](docs/FROM_THUNDERBIRD.md).

### Mail

- **Manage multiple inboxes.** Connect iCloud or a compatible IMAP/SMTP provider with discovery or
  manual settings. Outlook.com and Microsoft 365 support IMAP and SMTP with a configured Microsoft
  OAuth client. Gmail in the public preview requires your own Google Desktop OAuth client. Use
  All Inboxes, manage server folders and choose which folders to keep offline.
- **Find messages on your terms.** Local search suggests people, subjects, and mailboxes as you type. Use **Search Gmail** or **Search iCloud** when you want to look beyond what’s on the device.
- **Write now, send later.** Compose with formatting, inline images, signatures and attachments.
  Resume server drafts, use Undo Send, or schedule a message for when Snail is running and online.
- **Triage and share.** Filter unread, flagged or attached mail. Snooze messages, mute threads,
  block senders, file new mail with filters, unsubscribe, or find messages that need a follow-up. Save original messages as
  EML, print them or export the reader view as PDF.
- **See who's writing.** Sync Google or iCloud contacts for sender cards and address completion.
  Choose which incoming folders can notify you and act on supported desktop notifications.

### Calendar and reminders

- **Choose the right scale.** Month gives you the overview, Week and 3-day show time blocks, and Day puts events and reminders side by side. Agenda lists what’s coming. Timeline shows the gaps in your day and tasks that aren’t scheduled yet.
- **Bring your own calendars.** Connect Google Calendar or CalDAV, subscribe to an ICS feed, or
  keep a calendar entirely local. Reply to supported meeting invitations from Mail.
- **Capture work quickly.** Type a reminder such as `Review printer proofs tomorrow at 10:30am`
  in Quick Add, then organize it with projects, labels, or a due date. Link a project to Google
  Tasks or a CalDAV task list, or import reminders from Todoist or a VTODO file.

### Feeds

- **Read on your schedule.** Follow RSS and Atom subscriptions, group sources into folders, and star articles for later. Use Today to catch up or All Unread to work through the backlog.
- **Bring your subscriptions with you.** Import or export an OPML file, or start with the bundled BBC and New York Times feeds. Podcast episodes can be played in Snail. Feeds works without a mail account.
- **Keep your place on your phone.** Sync feeds, read articles, and stars with FreshRSS, Miniflux, Feedbin, The Old Reader, BazQux, or another server with the Google Reader API. See [feed services](docs/FEED_SERVICES.md).

### Settings

Manage accounts, offline history, From addresses and signatures, mail filters, appearance, keyboard shortcuts, and storage. OpenPGP has its own settings pane, and the Mail sidebar has an S/MIME certificate manager.

| Calendar and reminders | Feeds | Settings |
| --- | --- | --- |
| [![Timeline showing time blocks and unscheduled reminders](docs/screenshots/calendar-timeline.png)](docs/screenshots/calendar-timeline.png) | [![An article from the bundled BBC Top Stories feed](docs/screenshots/feeds-reader.png)](docs/screenshots/feeds-reader.png) | [![Account settings with sync and offline-history controls](docs/screenshots/settings-accounts.png)](docs/screenshots/settings-accounts.png) |

The [full screenshot gallery](docs/SCREENSHOTS.md) shows a running development build. Mail, calendar, and reminders use fictional demo data. The Feeds screenshots use items fetched from public subscriptions.

## Offline data and privacy

Downloaded mail is available offline. Snail keeps its SQLite search index on the device and stores compressed copies of original messages. The offline copy is a synced replica, not a backup. For Gmail, you can keep the recent history or download all mail from selected mailboxes.

Mail blocks remote images by default and removes known tracking pixels and link parameters. Searches stay local until you explicitly search a provider. See the [offline history guide](docs/OFFLINE_HISTORY.md) and [mail privacy guide](docs/MAIL_PRIVACY.md) for details.

## Build from source

Snail is in active development. If you don’t need a source build, use the [prebuilt downloads](#downloads).

To build locally, install the [platform prerequisites](BUILDING.md) first. macOS requires full Xcode, Linux needs a Vulkan or OpenGL driver, and Windows uses the MSVC toolchain.

```sh
git clone https://github.com/s4njee/snail.git
cd snail
cargo build --workspace --locked
cargo run --locked -p snail --bin snail
```

Connect a mail provider during setup or later in **Settings → Accounts**, then choose the folders you want to sync. Some providers require an app password or OAuth client configuration. To try Snail without signing in, skip account setup and start with a local calendar or Feeds. See the [account setup guide](docs/MAIL_ACCOUNTS.md) and [Windows guide](docs/WINDOWS.md).

To run the workspace tests:

```sh
cargo test --workspace --locked
```

## Documentation

- [Your first hour](docs/FIRST_HOUR.md) and [Coming from Thunderbird](docs/FROM_THUNDERBIRD.md)
- [All documentation](docs/README.md)
- [Changelog](CHANGELOG.md)
- [Security policy](SECURITY.md) and how to report a vulnerability
- [Report a problem or ask for a feature](https://github.com/s4njee/snail/issues/new/choose)

## Licence

Snail is available under the [MIT licence](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE).
