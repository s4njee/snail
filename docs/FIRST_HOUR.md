# Your first hour with Snail

This page takes you from the download to a working inbox and calendar. You can stop after any step.
On a Mac, use **Cmd** where this page says **Ctrl**.

## 1. Install and open it

Get the package for your computer from [GitHub Releases](https://github.com/s4njee/snail/releases).
The previews aren't signed by an identified publisher yet, so macOS and Windows may warn you.

- **macOS:** unzip it, move Snail to Applications and open it. If macOS refuses, look for
  **Open Anyway** in System Settings, under Privacy & Security.
- **Windows:** extract the whole ZIP, then open `snail.exe`.
- **Linux:** extract the archive and run `./snail`. You need a working Vulkan driver. Without one,
  Snail can't start.

The previews don't update themselves. Check the releases page for new versions.

## 2. Connect your mail

Snail asks for an account when it first opens. What you need depends on your provider.

| Provider | Have this ready |
| --- | --- |
| iCloud | An app-specific password from [account.apple.com](https://account.apple.com/), under Sign-In and Security |
| Fastmail or Yahoo | An app password from the provider's security settings |
| Proton | Proton Bridge running on this computer, its password and its exported certificate |
| Other IMAP provider | Your address and password. Snail looks up the servers, or you can type them in |
| Gmail | An app password, from your Google Account's security settings. It needs 2-Step Verification, and brings mail only. Your own Google Cloud client brings the calendar and contacts too, and takes a while to set up |
| Microsoft 365 or Outlook.com | Your own Microsoft client ID. See [the steps](MAIL_ACCOUNTS.md#microsoft-365-and-outlookcom) |

Microsoft, and Gmail with its calendar, need extra setup because the downloads don't include a sign-in client for
them. If you'd rather look around first, choose **Use Calendar on this computer**. You can add mail
later in **Settings → Accounts**.

Next, choose the folders and calendars to sync, then press **Start syncing**. Snail downloads the last
30 days of mail to begin with. Your older mail stays on the server. To keep all of it on this
computer, change **Offline history** to **All mail** in **Settings → Accounts**.

## 3. Read and file some mail

**All Inboxes** at the top of the sidebar combines your accounts. Open a message and try these:

| Key | What it does |
| --- | --- |
| Up and Down | Move through the list |
| E | Archive the conversation |
| M | Move to a folder |
| U | Mark read or unread |
| Ctrl+Backspace | Move to Trash |
| Ctrl+R | Reply |
| C | Write a new message |

Undo appears for a few seconds after you file something.

Pictures from the internet are off, because loading them tells the sender you opened the message.
**Load images** shows them once. **Always load images from this sender** remembers your choice.

**More** on a message holds the rest, including **Remind Me…**, **Mute thread**, **Block sender** and
**Filter messages like this…**.

## 4. Find something

Press **Ctrl+F** and type. Snail searches the mail on this computer, and offers people, subjects and
folders as you go. You can narrow a search:

- `from:alice has:attachment`
- `subject:invoice after:2026-10-01`
- `in:Archive is:unread`

With Gmail and iCloud, a button below the results searches the server for older mail. With other
providers, search covers only what Snail has downloaded.

**Ctrl+K** is different: it finds commands. Type what you want to do, and it shows the
shortcut too.

## 5. Send a message

Press **C**, write, and send with **Ctrl+Shift+D**. You then have a few seconds to cancel. Set how long
in **Settings → General**. **Send Later…** picks a time, but Snail must be open and online when that
time comes.

Add a signature, a reply-to address or another address in **Settings → From addresses**.

## 6. Set up your calendar

**Ctrl+2** opens Calendar, and **Ctrl+1** goes back to Mail. Google and iCloud calendars come with
those accounts. For anything else, use the add button in the calendar sidebar to make a calendar,
subscribe to one, import a file or connect a CalDAV server.

Press **N** for a new event. For a reminder, press **Ctrl+Shift+T** anywhere and type something like
`Call the dentist tomorrow at 10am`. **Settings → Calendar** has working hours, alerts and time zones.

## 7. Before you rely on it

- **Snail works only while it's running.** Filters, Send Later, snoozed mail and new-mail notifications
  wait until it runs again. **Settings → General** can keep it running when you close the window, and start
  it when you log in.
- **It isn't a backup.** Snail copies what's on the server, so mail deleted there is deleted here too.
  Folders on this computer are the other way round: nothing else has a copy of them.
  **Settings → Storage → Export all mail…** saves the mail on this computer as a standard mbox file.
- **Your mail isn't encrypted on disk.** Use your system's disk encryption and screen lock.
- **This is a preview.** Keep your current mail app installed while you try it. Both can use the same
  account at once.

## If something goes wrong

- **An account stops syncing.** **Settings → Accounts** shows the error, with **Reconnect** if the
  password or sign-in was refused.
- **A message looks wrong.** Try **Open in browser**, or **Prefer plain text**.
- **Anything else.** [Report it](https://github.com/s4njee/snail/issues/new/choose). The form says what
  to include.

More: [all documentation](README.md) · [Coming from Thunderbird](FROM_THUNDERBIRD.md)
