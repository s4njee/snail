# New-mail notifications

Open **Settings → Accounts**. Each mail account has a **New mail notifications** switch and a
**Choose notification mailboxes** button. By default, Snail notifies you about unread mail in
each account's Inbox. To hear only about work, turn off mail notifications on your personal
account and leave Inbox selected on the work account.

You can select other synced incoming folders and Gmail labels. One message that matches
several selected labels produces one alert. The switches affect future alerts. They do not
change mail sync or badge counts. First syncs, old mail, muted conversations, blocked
senders, and snoozed mail do not produce new-mail alerts.

## Act on a message

- **Archive** and **Mark as read** update Snail and queue the same server actions as in the
  mail window. You can undo them in Snail during the normal undo window.
- **Reply** opens an unsent draft from the account that received the message.
- Clicking the notification body opens the message. A burst of mail is grouped into one
  summary without single-message actions.

The macOS build must run from the app bundle. The Windows installer registers new-mail
actions so they can open Snail after it exits. In the Windows portable build and on Linux,
Snail must still be running. On Windows, **Settings → General** can keep it running in the tray
when you close the window, and start it when you sign in. On Linux, the desktop notification service must support action
buttons. The operating system may require you to expand a notification to see the buttons.

## Quiet hours

Use Focus, Do Not Disturb, or your desktop's notification settings. Snail posts ordinary
system notifications and does not add a separate schedule or bypass the system's quiet mode.
