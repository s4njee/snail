# Mail search

## Search locally or on the server

Snail searches this computer as you type. The suggestions under the results heading include
people, subjects, and mailboxes. Selecting one fills in a filter and keeps any filters you
already entered.

Use **Search Gmail** or **Search iCloud** at the bottom of the results to look beyond locally
stored mail. Only that explicit action sends the search to the selected account.

- Gmail translates the query into [Gmail search terms](https://developers.google.com/workspace/gmail/api/guides/filtering).
  Use **More server results** to page through matches. A page can contain only messages Snail
  already has, even when more matches are available.
- iCloud searches with [IMAP](https://www.rfc-editor.org/rfc/rfc3501.html) in the selected mailbox
  or across ordinary server folders. It shows a limited set of matches, so narrow a broad search
  if needed. The attachment filter stays local because standard IMAP SEARCH cannot apply it.

Both providers return header listings first. Opening a server result reads the original in a
separate window without importing it, downloading it for offline use, or marking it read.
Remote images stay blocked in that window.

## Find mail with Spotlight or Windows Search

Under **Settings → General**, choose a local folder already included in Spotlight or Windows
Search. This option is off until you choose a folder. Avoid choosing a shared or cloud-synced
folder if the subject and sender information should stay on this device.

Snail makes small HTML search cards for up to 5,000 recent locally available messages. The files
contain only subject, sender, and an opaque link to the original. They contain no message body,
preview, recipients, or attachments. Drafts, junk, trash, and locally blocked or snoozed messages
are not exported. Open the result card and click **Open in Snail**. On Windows, the installer
registers that link handler. The portable ZIP does not register it.

The operating system controls when the files appear. On macOS, make sure the chosen folder is
not excluded from [Spotlight indexing](https://support.apple.com/en-us/102321). On Windows, add it
under [Search indexing settings](https://support.microsoft.com/en-us/windows/experience/performance-optimization/search-indexing-in-windows)
if needed. **Turn off and remove cards** removes Snail’s files and disables the links. The
operating system may take time to remove stale results.
