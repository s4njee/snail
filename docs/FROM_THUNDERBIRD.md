# Coming from Thunderbird

Snail does the same everyday job with fewer parts. This page says what to bring over, where things
went, and what Snail doesn't do. It describes the current source, which is ahead of Preview 2:
[the changelog](../CHANGELOG.md) lists the differences.

## Check these first

Stay with Thunderbird for now if any of these matters to you:

- Your account is on **Exchange** with IMAP turned off.
- You download mail with **POP**. Snail can bring over the mail you have, but can't fetch new POP mail.
- You depend on a **screen reader**. Snail describes its controls, but nobody who uses one has tried it.
- You rely on **add-ons**, or need Snail in a language other than English, German or French.

You can try Snail without giving anything up. With IMAP, both apps can use the same account at once,
and reading or filing a message in one shows up in the other. Leave Thunderbird installed until
you're sure.

## Bring your things over

Choose **Settings → Accounts → Add account → From Thunderbird**. Snail reads Thunderbird's profile on this
computer and changes nothing in it.

| From Thunderbird | What to do |
| --- | --- |
| **IMAP accounts** | Choose **Set up** beside each one and enter its password. Mail and folders come from the server. |
| **Signatures and identities** | They follow when the account connects. Change them in **Settings → From addresses**. |
| **Local Folders and POP mail** | Offered in the same list. They become folders on this computer. An mbox file can be imported from **Settings → Accounts** too. |
| **Address books** | Offered in the same list. **Settings → Contacts** also imports vCard, CSV and LDIF files. |
| **Filters** | Offered for an account you have connected. Snail lists what it couldn't translate, with the reason. |
| **Calendars on a server** | Connect the same CalDAV account or subscribe to the same address. |
| **Calendars on your computer** | Export each as `.ics` in Thunderbird, then choose **Import a calendar file…** in Snail's calendar sidebar. |
| **Tasks** | Connect the CalDAV task list, or import an `.ics` file that has tasks in it. See [Reminder sync](REMINDER_SYNC.md). |
| **Feeds** | Export them as OPML in Thunderbird, then choose **Import OPML…** in Feeds. |
| **OpenPGP keys** | Export the key to a file, then import it in Snail. Snail doesn't store keys, so you import them again each time it starts. |
| **S/MIME certificates** | Export a `.p12` file and import it. These also last until you quit. |

Importing the same thing again adds only what is new.

## Where things went

| In Thunderbird | In Snail |
| --- | --- |
| **Unified folders** | **All Inboxes** and **Flagged** cover every account. Other folders stay under their own account. |
| **Quick Filter bar** | The **Unread**, **Flagged** and **Has attachment** chips above the list. To filter by text, use search. |
| **Global search** | **Ctrl+F**. Words like `from:`, `subject:`, `in:` and `has:attachment` narrow it. |
| **Saved searches** | Search, then save it. Saved searches are listed in the sidebar. |
| **Tags** | The same tags, on servers that keep them. **T** opens the list. On Gmail they are labels. |
| **Stars** | **Flagged**. It's the same mark, so your starred mail is already flagged. |
| **Local Folders** | Folders under **On this computer**. Move mail there from any account. It is then only on this computer, so back it up. |
| **Message filters** | **Settings → Filters**. Only the first match is used, every condition you fill in must match, and there are no regular expressions. Some mail servers can run them for you while Snail is closed. |
| **Junk controls** | **Move to Junk** uses your provider's junk folder. Snail has no spam filter of its own to train. |
| **Tabs** | Double-click a message for its own window. |
| **Templates and read receipts** | Both are in Compose. When someone asks you for a receipt, Snail asks before it sends one. |
| **Connection settings (proxy)** | **Settings → Advanced**. |
| **Offline settings for a folder** | **Settings → Accounts**: choose the folders, then **Last 30 days** or **All mail**. |
| **Account Settings** | **Settings → Accounts**, and **From addresses** for names and signatures. |
| **Send Later (Outbox)** | **Send Later…** takes a time. Queued mail is listed in the sidebar. |
| **Calendar and Tasks tabs** | **Ctrl+2**, with tasks as Reminders beside your events. |

Snail keeps only the last 30 days of mail on your computer until you choose **All mail**. Search
covers what is on your computer, so change this first if you often look for old mail. Gmail and iCloud
can also search the server.

## Shortcuts that differ

To keep Thunderbird's keys, choose them in **Settings → Keyboard**. Otherwise several single keys do
something else in Snail, so check these before you start typing. On a Mac, use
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
| Junk | J | No shortcut. Use **More** |
| Search all mail | Ctrl+K | Ctrl+F |
| Find a command | None | Ctrl+K |
| Find in the open message | Ctrl+F | Not available |

**M** and **F** are the ones to watch: they move and forward in Snail. Reply (**Ctrl+R**), Reply All
(**Ctrl+Shift+R**), Print (**Ctrl+P**), Open (**Ctrl+O**) and View Source (**Ctrl+U**) are the same.
**Settings → Keyboard** lists every shortcut. Apart from Quick Add and Thunderbird's keys, they can't be changed.

Thunderbird's keys are from its
[shortcut list](https://support.mozilla.org/en-US/kb/keyboard-shortcuts-thunderbird).

## What Snail doesn't do

**Not today:**

- fetch mail while it is closed. Closing the window can keep it running, but quitting stops it
- change keys one by one
- find text in the open message
- unpack `winmail.dat` attachments from old Outlook versions
- write right-to-left text comfortably, although it reads it

**No plans for:** POP accounts, Exchange's own protocol, add-ons, newsgroups and chat, tabs, a spam
filter that learns, customisable toolbars, a primary password, and settings
managed by an organisation.

## What you may like

- Snooze a message, mute a thread, unsubscribe from a newsletter, and get a nudge when nobody replies.
- Undo Send, and sending at a time you choose.
- Trackers removed from mail, and tracking codes removed from links.
- Mail, calendar, reminders and feeds in one window, with a Timeline of your day.

If you go back, nothing is lost. Your mail is still on the server, and **Settings → Storage → Export
all mail…** writes an mbox file that Thunderbird can import.

Missing something you used every day? [Tell us](https://github.com/s4njee/snail/issues/new/choose).
