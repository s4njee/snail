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
  <a href="docs/SCREENSHOTS.md">Screenshot gallery</a>
  &nbsp;·&nbsp;
  <a href="#build-from-source">Build from source</a>
  &nbsp;·&nbsp;
  <a href="docs/MAIL_ACCOUNTS.md">Connect a mail account</a>
</p>

[![Snail Mail showing two accounts, the inbox, and an open message in the reading pane](docs/screenshots/mail-inbox.png)](docs/screenshots/mail-inbox.png)

Snail is an offline-first desktop app. Search messages you’ve already synced, review appointments alongside reminders, and catch up on RSS without leaving the app. Built in Rust with GPUI and SQLite, it stores your synced mail and search index locally.

## What you can do

| Workspace | Highlights |
| --- | --- |
| [Mail](docs/SCREENSHOTS.md#mail) | Browse multiple accounts, search downloaded mail, compose and schedule messages, and control remote images. Supports Gmail, iCloud, and other compatible IMAP/SMTP accounts. |
| [Calendar and reminders](docs/SCREENSHOTS.md#calendar-and-reminders) | Switch between Month, Week, 3-day, Day, Agenda, and Timeline. Connect Google Calendar or CalDAV, subscribe to ICS calendars, or keep a local calendar. Organize reminders into projects or capture them with Quick Add. |
| [Feeds](docs/SCREENSHOTS.md#feeds) | Read RSS and Atom feeds, follow podcasts, and import or export subscriptions with OPML. No mail account required. |
| [Settings](docs/SCREENSHOTS.md#settings) | Manage accounts, appearance, signatures, keyboard shortcuts, and local storage. Configure OpenPGP and other mail preferences. |

| Calendar and reminders | Feeds | Settings |
| --- | --- | --- |
| [![Week view with color-coded events and reminders](docs/screenshots/calendar-week.png)](docs/screenshots/calendar-week.png) | [![An article from the bundled BBC Top Stories feed](docs/screenshots/feeds-reader.png)](docs/screenshots/feeds-reader.png) | [![Account settings with sync and offline-history controls](docs/screenshots/settings-accounts.png)](docs/screenshots/settings-accounts.png) |

The [screenshot gallery](docs/SCREENSHOTS.md) shows a running development build with demo mail, calendar events, and reminders. The Feeds captures use articles fetched from the bundled BBC and New York Times subscriptions. [Compare Dark and Blackbird](docs/SCREENSHOTS.md#dark-themes) across all four workspaces.

## Build from source

Snail is in active development. Get the [platform prerequisites](BUILDING.md) first, then run:

```sh
git clone https://github.com/s4njee/snail.git
cd snail
cargo build --workspace --locked
cargo run --locked -p snail
```

Use **Settings → Accounts** to connect your provider. Some providers require an app password or OAuth client configuration. See the [account setup guide](docs/MAIL_ACCOUNTS.md) and [Windows guide](docs/WINDOWS.md).

To run the workspace tests:

```sh
cargo test --workspace --locked
```

## Documentation

- [Offline mail and local history](docs/OFFLINE_HISTORY.md)
- [Mail search](docs/MAIL_SEARCH.md) and [mail privacy](docs/MAIL_PRIVACY.md)
- [Reminder sync and provider support](docs/REMINDER_SYNC.md)
- [Packaging and distribution](docs/DISTRIBUTION.md)
