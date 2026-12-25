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
- Open `.ics` files from the desktop or from a message, and follow `webcal:` links.
- Export a calendar for a range of days.
- In Feeds, mark articles above or below the current one as read, change a feed's address, follow
  Bluesky profiles, and open `feed:` links and `.opml` files.

- **Move from Thunderbird.** Bring over accounts, signatures, Local Folders and POP mail, address books and
  filters. Snail can also use Thunderbird's shortcuts.
- **Mail on this computer.** Make folders that aren't on any server, import mbox files into them, and move
  or copy mail between accounts.
- **Gmail with an app password**, for mail without a Google Cloud client.
- **Tags** on IMAP accounts, saved searches, message templates and read receipts.
- **Filters on the mail server**, where it has ManageSieve, so they work while Snail is closed.
- **Keep running** in the tray or Dock when the window closes, and start at login.
- **Contacts** can be added, edited and imported, and come from CardDAV servers too.
- **Invitations.** Invite guests by mail, answer an invitation from the message, and see the answers.
- **Feed services.** Sync feeds with FreshRSS, Miniflux, Feedbin, The Old Reader, BazQux and other servers with
  the Google Reader API.
- In Feeds: site icons, a choice of article width, and marking articles read as you scroll.
- **German and French.** Both were translated by a machine, so please report what reads wrong.
- **Text size** for the interface and for messages, full use by keyboard, and descriptions for screen readers.
- Pictures and PDFs open under the message, and attachments can be dragged out of Snail.
- A SOCKS proxy, and private certificates for mail and calendar servers.
- Next unread message (**N**).
- Copy diagnostics for a problem report, and Remove all data.

### Changed

- A reply goes to the sender's Reply-To address, and starts from the address the message was sent to.
- The line above quoted text shows a readable date.
- Sent mail carries the From address's name when it has one.
- Snail starts on Linux without Vulkan, using OpenGL. Without either, it says which driver to install.
- Feeds wait while you are offline, and refresh half as often on battery.
- HTML mail wraps text beside pictures, and uses the sender's dark colours in a dark theme.

### Fixed

- Typing Chinese, Korean or accented text through an input method on Linux with X11 closed Snail.
- A connection lost while sending could deliver a message twice.
- Editing a repeating or shared event on a CalDAV server could lose its organizer and its changed days.
- Gmail didn't notice mail that was deleted elsewhere while Snail was offline for a long time.
- A conversation you started was shown as two on IMAP accounts.
- Undoing a move also undid a star or read mark set after it.
- An all-day alert was lost on a day when the clocks change at midnight.
- The day's list in Calendar stopped after four events.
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
