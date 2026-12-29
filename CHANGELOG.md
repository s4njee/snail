# Changelog

What changed in each release of Snail, for the people who use it. The newest is at the top.
How releases are numbered and when they come out is in
[Distributing Snail](docs/DISTRIBUTION.md#release-rhythm).

## Unreleased

On `main`, and not in a download yet.

### Added

- **Mail filters.** File, archive, trash, flag or quieten new Inbox mail by sender, recipient,
  subject, mailing list or attachment. A filter can also run on a folder you already have, and Snail
  can make the same filter in Gmail.
- **From addresses.** Give an account several addresses, each with its own name, reply-to and
  signature, and pick one in Compose. Snail can read the addresses set up in Gmail.
- **Save all…** writes every attachment of a message into one folder.
- **Keep running in the tray** (Windows). Snail can stay in the notification area when you close its
  window, and start when you sign in, so mail, Send Later and alerts go on. Both are off until you
  turn them on in Settings → General.
- **Copy diagnostics** in Settings → Advanced copies the version, the last crash and recent log
  lines for a bug report, without mail addresses. A crash is written to a file beside the log.
  Nothing is sent.
- Open `.ics` files from the desktop or from a message, and follow `webcal:` links.
- Export a calendar for a range of days.
- In Feeds, mark articles above or below the current one as read, change a feed's address, follow
  Bluesky profiles, and open `feed:` links and `.opml` files.

### Changed

- Snail copies its mail database before an update changes it, keeps the last two copies, and puts
  the copy back if the update fails.
- Snail checks its database for damage and repairs it at the next start, keeping every draft, unsent
  message, snooze and reminder that can still be read. If the database can't be opened, it says so
  and stops. Before, it carried on with an empty one that was lost when you quit.
- A message that breaks the renderer is shown as plain text, and a failure while syncing no longer
  stops Snail.
- A reply goes to the sender's Reply-To address, and starts from the address the message was sent to.
- The line above quoted text shows a readable date.
- Sent mail carries the From address's name when it has one.

### Fixed

- A mail with thousands of messages attached inside one another could close Snail.
- With a very large mailbox, the window took up to ten seconds to appear. It now opens at once and
  the mail follows.
- Long reminder lists and hundreds of feeds scroll smoothly, and repeating dates such as "every 1st"
  no longer stall quick add.
- Arrow keys, Enter, Space and Delete did nothing in the reminder list.
- Reply all kept only some recipients. It now keeps the people in Cc.
- Importing a calendar file into a Google or CalDAV calendar passed on its guests, so the server could
  email them an invitation. Guests are now left out.

## 0.1.0 Preview 2 (2026-12-21)

[Download](https://github.com/s4njee/snail/releases/tag/v0.1.0-preview.2)

### Added

- **More mail accounts.** Set up IMAP and SMTP accounts by looking up their settings, with presets for
  Fastmail, Yahoo and Proton Bridge, and Microsoft accounts through your own client ID.
- **Everyday mail actions.** All Inboxes and Flagged, quick filters and sorting, message windows,
  source view, `.eml`, print and PDF, forward as attachment, edit as new and redirect.
- **Inbox hygiene.** Unsubscribe, block a sender, mute a thread, snooze a message, and Follow Up.
- **Compose.** Send Later, drafts kept on the server, inline images, spell check, and a reminder about a missing
  attachment.
- Contacts from Google and iCloud, with a sender card and address suggestions.
- Notifications for each account and folder, with Archive, Mark as read and Reply.
- Signing, encrypting and checking mail with S/MIME.
- Tracker removal, cleaned links and Gmail's sender-authentication results.
- Reminder sync with Google Tasks and CalDAV, and import from Todoist and VTODO files.
- The Xcalibur theme.
- The application licences and font notices in every package.

### Fixed

- New mail with an old Date header can now notify you.

## 0.1.0 Preview 1 (2026-12-05)

[Download](https://github.com/s4njee/snail/releases/tag/v0.1.0-preview.1)

The first public build, for macOS, Linux and Windows: mail, calendar, reminders and feeds in one app,
with offline search.
