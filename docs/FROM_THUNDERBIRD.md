# Coming from Thunderbird

Snail does the same everyday job with fewer parts. This page says what to bring over, where things
went, and what Snail doesn't do. It describes the current source, which is ahead of Preview 2:
[the changelog](../CHANGELOG.md) lists the differences.

## Check these first

Stay with Thunderbird for now if any of these matters to you:

- You have mail only on your computer, in **Local Folders** or a **POP** account. Snail can't
  import it.
- Your account is on **Exchange** with IMAP turned off, or on a server with a private or self-signed
  certificate.
- You use a **screen reader**, or need Snail in a language other than English.
- You rely on **tags** outside Gmail, on **add-ons**, or on mail arriving while the app is closed.

You can try Snail without giving anything up. With IMAP, both apps can use the same account at once,
and reading or filing a message in one shows up in the other. Leave Thunderbird installed until
you're sure.

## Bring your things over

There is no automatic import. Most of it takes a few minutes by hand.

| From Thunderbird | What to do |
| --- | --- |
| **IMAP accounts** | Add each one in Snail. Mail and folders come from the server. See [the first hour](FIRST_HOUR.md#2-connect-your-mail). |
| **Local Folders and POP mail** | Snail can't import it. If your IMAP account has room, copy the folders to it in Thunderbird, check that they arrived, and they'll appear in Snail. Keep the originals. |
| **Address books** | Snail has no address book of its own. It reads Google and iCloud contacts, so import your contacts there. With other accounts, it suggests addresses from your mail. |
| **Calendars on a server** | Connect the same CalDAV account or subscribe to the same address. |
| **Calendars on your computer** | Export each as `.ics` in Thunderbird, then choose **Import a calendar file…** in Snail's calendar sidebar. |
| **Tasks** | Connect the CalDAV task list, or import an `.ics` file that has tasks in it. See [Reminder sync](REMINDER_SYNC.md). |
| **Filters** | Make them again in **Settings → Filters**. |
| **Signatures and identities** | Add them in **Settings → From addresses**. |
| **Feeds** | Export them as OPML in Thunderbird, then choose **Import OPML…** in Feeds. |
| **OpenPGP keys** | Export the key to a file, then import it in Snail. Snail doesn't store keys, so you import them again each time it starts. |
| **S/MIME certificates** | Export a `.p12` file and import it. These also last until you quit. |

## Where things went

| In Thunderbird | In Snail |
| --- | --- |
| **Unified folders** | **All Inboxes** and **Flagged** cover every account. Other folders stay under their own account. |
| **Quick Filter bar** | The **Unread**, **Flagged** and **Has attachment** chips above the list. To filter by text, use search. |
| **Global search** | **Ctrl+F**. Words like `from:`, `subject:`, `in:` and `has:attachment` narrow it. |
| **Saved searches** | Not available. |
| **Tags** | Gmail labels work as folders. On other accounts, Snail doesn't show or change tags. They stay on the server. |
| **Stars** | **Flagged**. It's the same mark, so your starred mail is already flagged. |
| **Local Folders** | Not available. Everything Snail shows is also on a server, except drafts you choose not to sync and local calendars. |
| **Message filters** | **Settings → Filters**. Only the first match is used, every condition you fill in must match, and there are no regular expressions. |
| **Junk controls** | **Move to Junk** uses your provider's junk folder. Snail has no spam filter of its own to train. |
| **Tabs** | Double-click a message for its own window. |
| **Offline settings for a folder** | **Settings → Accounts**: choose the folders, then **Last 30 days** or **All mail**. |
| **Account Settings** | **Settings → Accounts**, and **From addresses** for names and signatures. |
| **Send Later (Outbox)** | **Send Later…** takes a time. Queued mail is listed in the sidebar. |
| **Calendar and Tasks tabs** | **Ctrl+2**, with tasks as Reminders beside your events. |

Snail keeps only the last 30 days of mail on your computer until you choose **All mail**. Search
covers what is on your computer, so change this first if you often look for old mail. Gmail and iCloud
can also search the server.

## Shortcuts that differ

Several single keys do something else in Snail, so check these before you start typing. On a Mac, use
**Cmd** for **Ctrl**.

| To do this | Thunderbird | Snail |
| --- | --- | --- |
| New message | Ctrl+N | C |
| Forward | Ctrl+L | F |
| Send | Ctrl+Enter | Ctrl+Shift+D |
| Archive | A | Ctrl+Shift+A, or E for the conversation |
| Delete | Delete | Ctrl+Backspace |
| Mark read or unread | M | U |
| Mark all read | Shift+C | Ctrl+Shift+U |
| Star or flag | S | Ctrl+Alt+F |
| Move to a folder | Drag it | M, or drag it |
| Next message | F | Down |
| Next unread message | N | No shortcut. Use the **Unread** chip |
| Junk | J | No shortcut. Use **More** |
| Search all mail | Ctrl+K | Ctrl+F |
| Find a command | None | Ctrl+K |
| Find in the open message | Ctrl+F | Not available |

**M** and **F** are the ones to watch: they move and forward in Snail. Reply (**Ctrl+R**), Reply All
(**Ctrl+Shift+R**), Print (**Ctrl+P**), Open (**Ctrl+O**) and View Source (**Ctrl+U**) are the same.
**Settings → Keyboard** lists every shortcut. Apart from Quick Add, they can't be changed.

Thunderbird's keys are from its
[shortcut list](https://support.mozilla.org/en-US/kb/keyboard-shortcuts-thunderbird).

## What Snail doesn't do

**Not today:**

- import mail, accounts or settings from Thunderbird
- show or set tags on IMAP accounts
- save a search as a folder
- move or copy mail between accounts
- run in the background after you close the window, on macOS and Linux (Windows has it, in
  **Settings → General**)
- accept a private or self-signed certificate, apart from Proton Bridge
- edit or delete contacts, or read contacts from other CardDAV servers
- change the text size
- work with screen readers
- appear in languages other than English
- offer templates or read receipts

**No plans for:** POP accounts, Exchange's own protocol, add-ons, newsgroups and chat, tabs, a spam
filter that learns, a full address book, customisable toolbars, a primary password, and settings
managed by an organisation.

## What you may like

- Snooze a message, mute a thread, unsubscribe from a newsletter, and get a nudge when nobody replies.
- Undo Send, and sending at a time you choose.
- Trackers removed from mail, and tracking codes removed from links.
- Mail, calendar, reminders and feeds in one window, with a Timeline of your day.

If you go back, nothing is lost. Your mail is still on the server, and **Settings → Storage → Export
all mail…** writes an mbox file that Thunderbird can import.

Missing something you used every day? [Tell us](https://github.com/s4njee/snail/issues/new/choose).
