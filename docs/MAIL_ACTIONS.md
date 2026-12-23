# Everyday mail actions

**All Inboxes** combines the synced Inboxes across accounts. **Flagged** shows starred and flagged messages across accounts. The Unread, Flagged, and Has attachment chips combine with the current mailbox and search. The sort chip cycles through newest first, sender, and largest first. Messages whose size isn't available sort last.

With the list focused, **Ctrl+A / Cmd+A** selects its displayed rows. **Mark all read** covers all locally matching messages, including hidden messages in a collapsed thread and matches beyond the displayed search page. One Undo reverses the batch. You can drag selected messages to a folder on the same account. For Gmail, moving from one user label to another adds the destination label and removes the source label.

Double-click a message to read it in a separate window with Reply, Forward, and Archive. In the main reader, **More** opens actions for that message.

- **View source** opens the raw headers and source. **Save .eml** writes the original bytes unchanged.
- **Print** and **Save PDF** use the mail reader's sanitized layout, visible headers, and embedded images. Neither fetches remote images. Print opens the macOS system panel or the Linux print portal. Windows invokes the installed PDF handler's print action. If the system print integration isn't available, Snail opens the PDF so it can be printed from a viewer.
- **Forward as attachment** adds the original message as a `message/rfc822` attachment, omitting blind-copy headers. **Edit as new** opens a new draft with the original recipients, subject, editable text, and regular attachments. It does not carry over the thread identity.
- **Redirect** preserves the original visible headers and body and adds a fresh Resent block. It is available through an SMTP account, which can deliver to a separate set of recipients. Gmail's API doesn't expose that separate envelope. An SMTP provider can still reject a redirect under its sending policy. [RFC 5322 resent fields](https://www.rfc-editor.org/rfc/rfc5322.html#section-3.6.6)
- **Move to Junk** and **Not Junk** use the IMAP server's Junk folder or Gmail's Spam label. Snail doesn't run its own spam classifier.

When a message has several attachments, **Save all…** writes them into one folder and never replaces a file that is already there. Selecting a calendar (`.ics`) attachment previews its events so you can add them to a calendar.

## Filters

**Settings → Filters** holds each account's filters. **More → Filter messages like this…** starts one from the open message. A filter matches when everything filled in is found: part of the sender, the To or Cc line, the subject or the mailing list's name or List-ID, and whether there is an attachment. It can move the message to a folder, archive it, move it to Trash, mark it read, flag it, or skip its notification. Filters are tried from the top, and only the first that matches is used.

Filters run in Snail on mail that reaches the Inbox after the filter is added, so Snail has to be open. A message you put back in the Inbox stays there. **Run on a folder…** applies them to mail you already have, with Undo. For a Gmail account, **Also create in Gmail…** makes the same filter on the server. Google asks for permission each time, and Gmail matches whole words where Snail matches any part of the text. Remove a filter from Gmail before editing or deleting it.

## From addresses

**Settings → From addresses** lists every address each account can send from, with its own name, reply-to address and signature. **Read from Gmail** adds the addresses set up in Gmail. For other accounts, add them by hand; the mail provider decides whether to accept them. Click the From line in Compose to change it. A reply starts from the address the message was sent to.

Drop local files into Compose to attach them. On macOS and Wayland, drag a message row or attachment out of Snail to export it through the native desktop. On X11 and Windows, use **Save .eml** or the attachment's download button for outbound copies.

Open **Manage folders** in the mail sidebar to create, rename, move, or delete IMAP folders or Gmail labels. Use a complete path to move a folder or nest a label. Snail confirms server deletion and protects built-in folders. Deleting a Gmail label leaves messages in Gmail. Deleting an IMAP folder can delete its messages on the server. [Gmail label methods](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.labels)
