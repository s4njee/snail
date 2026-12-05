# Reminder sync and imports

Open **Settings → Calendar → Reminder sync and import**. Inbox and projects that you haven't linked stay local. Imports make local copies and don't turn on sync.

## Link a task list

- **CalDAV.** Add the CalDAV account in **Settings → Accounts**, then use **Find task lists**. Snail shows writable collections that advertise VTODO support. Select one and choose a new or existing Snail project. A collection can contain both events and tasks. Snail reads only VTODOs for reminder sync and only VEVENTs for Calendar.
- **Google Tasks.** For a connected Google account, choose **Grant Google Tasks access**, then use the same account in the consent window. The Google Tasks API must be enabled for your OAuth client. This grant is separate from Gmail and Calendar. Select a task list and a Snail project. Dates remain civil dates, so a task due on December 4 doesn't shift to December 3 in a time zone west of UTC. Google doesn't store the times or other local-only fields listed in the setup panel. [Google's Tasks API scope guide](https://developers.google.com/workspace/tasks/auth)
- **Pause reminder sync** keeps both copies and the connection, but stops transfers for that list. To retry a sync, use **Sync now**. If both versions changed, choose which to keep in the same panel. A task assigned to you from another Google app is read-only in Snail's sync.

A linked project's existing reminders are uploaded at first sync. If you only want to bring in tasks from the server, start with **New project**. In either direction, deleting a linked reminder also deletes the linked copy when there are no conflicting edits or local-only details to review. Pausing sync does not delete anything.

## One-time Todoist import

- Use **Open Todoist CSV…** for a project export, or enter a personal API token and use **Fetch from Todoist** for a read-only snapshot of the projects, sections, and tasks visible to the token. Completed tasks that are no longer in the snapshot aren't downloaded. The token is stored temporarily in the keychain and removed after the request, even if it fails. [Todoist's CSV guide](https://www.todoist.com/help/account-and-billing/security/import-or-export-a-project-as-a-csv-file-in-todoist-YC8YvN) · [Todoist API](https://developer.todoist.com/api/v1/)
- Review the import count and choose **Import into Snail**. Existing import receipts are skipped. Snail displays one level of subtasks. Deeper subtasks attach to their top-level parent. If Snail can't interpret a date or repeat phrase, it copies the original into notes so you can edit it later.

## Move a list from Apple Reminders

Snail can't connect to the updated iCloud Reminders store over CalDAV. Apple's Reminders app can display additional accounts, but Apple doesn't support dragging an entire list across accounts. Keep the original list until you've checked the copy. [Apple's account setup guide](https://support.apple.com/guide/reminders/add-and-remove-accounts-remnd5faf3ad/mac) · [Apple's list organization guide](https://support.apple.com/en-lamr/guide/reminders/remnee767c58/mac)

1. Set up a VTODO-capable CalDAV account, such as a Nextcloud account with Tasks enabled, and make an empty list in a CalDAV task client. If the destination account appears in Apple Reminders, try moving or copying a single reminder to the destination list. If that isn't available, recreate the reminders in the destination client using the original list as a reference. Check a timed and a repeating task first, since not all Apple-specific fields transfer. [Nextcloud CalDAV documentation](https://docs.nextcloud.com/server/stable/admin_manual/groupware/calendar.html)
2. To keep using the CalDAV service, connect that account in Snail and link the list to a new project. For a one-time move, use an iCalendar export from a task client that includes VTODO records. An .ics file containing only events is not a reminder export. [Thunderbird's iCalendar export guide](https://support.mozilla.org/en-US/kb/exporting-and-sharing-a-calendar)
3. In Snail, choose **Open VTODO .ics…**, review the import count, and choose **Import into Snail**. Confirm a few titles, due dates, and completed reminders before removing any originals.
