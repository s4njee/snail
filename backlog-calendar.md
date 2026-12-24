# Snail — Calendar backlog

Make Snail's Calendar a full-featured, standalone daily driver: a calendar that works with no
mail account, a **Reminders** list as capable as Todoist, and a **Timeline** view that lays the
day out as one line of events and to-dos. Written 2026-12-04. Epics are numbered C1–C8 so they do
not clash with `plan.md`'s E numbers, `backlog-prod.md`'s D numbers or `backlog-rss.md`'s R
numbers.

## Summary

Calendar today (plan.md E11–E13) syncs Google Calendar and iCloud, has Month, Week, 3-day, Day and
Agenda views, an event editor with recurrence, alerts and RSVP, and a small local task list. It is
good at showing events from a mail account. It is not yet something a person would open first
thing every morning to run their day.

"Daily driver" means three things:

1. **It stands on its own.** No mail account is needed. Local calendars, ICS import and
   subscriptions, any CalDAV server, and the keyboard and settings people expect (C1, C2).
2. **To-dos are first class.** The bar is **Todoist**: quick add in plain language, an Inbox,
   projects, priorities, labels, recurring to-dos, alerts, Today and Upcoming, and filters (C3,
   C4). Apple Reminders, TickTick and Things set the same bar from other angles.
3. **The day is a plan, not a grid.** A **Timeline** view puts the day's events and timed to-dos on
   one vertical line, shows the free time between them, and lets the user drag unscheduled to-dos
   into the gaps (C5). Apps like Structured and Sunsama made this way of planning popular; Snail
   builds its own version in its own design language.

## Why it belongs in Snail

- **The pieces are already here.** Events, recurrence expansion (E13.4), a durable alert scheduler
  that survives sleep (E13.7), local tasks (E13.9), the command palette and full-text search all
  exist. This backlog joins them up and fills the gaps.
- **Mail and Calendar in one store is the advantage.** A message can become a to-do that links
  back to it, an invitation lands on the Timeline, and the Day can show the mail that needs a
  reply. No standalone to-do app can do that without an integration.
- **Tasks have to be Snail's own anyway.** E13.9 found that Apple disabled Reminders over CalDAV
  and Google Tasks is a separate API, so the to-do list is local first. If it is local, it should
  be good.
- **It keeps `plan.md`'s premise.** Fewer features, done well: no team features, no AI
  scheduling, no gamification (see *Declined*).

## Guardrails

- **Local first.** Calendars, reminders and plans work offline with no account. Sync is optional
  and comes later (C6).
- **Additive storage.** New tables and columns in schema migrations. Existing `task` rows migrate
  into reminders without loss (C3.1). Event alerts keep working throughout.
- **One date engine.** Reminders, the Timeline and quick add use the calendar's existing civil-date,
  time-zone and RRULE code in `snail-core` and `snail-ui`. No second recurrence implementation.
- **Honest about sync.** A reminder that only lives on this computer says so. Where a sync service
  cannot hold a field (Google Tasks has no priority), the UI says what will not sync before the
  user turns sync on.
- **Keyboard first, mouse friendly.** Every story names its shortcut or palette command. Drag and
  drop is never the only way to do something.

## Product decisions (recommended defaults, for the owner to confirm)

1. **Name the to-dos "Reminders" and rename event reminders to "Alerts".** "Reminders" is the
   user's word and Apple's. Today the event editor calls its notifications "reminders" (E13.6);
   Apple Calendar calls them *Alerts*, which frees the word. The `reminder` table for event alerts
   keeps its name in the store.
2. **Reminders live in the Calendar workspace, not a new one.** The sidebar gets a *Reminders*
   section (Inbox, Today, Upcoming, projects), and the list opens in the main pane where the grid
   is. Timeline needs events and reminders side by side, which is easiest in one workspace. Quick
   add works from anywhere in the app (C3.3).
3. **Quick add parses plain English, written in `snail-core`, no crate.** Todoist's grammar:
   dates and times ("tomorrow 9am", "next fri", "in 3 days"), recurrence ("every weekday",
   "every 2 weeks on mon", "every! 3 days" for *after completion*), `#project`, `@label`,
   `p1`–`p4`, `{deadline}` and durations ("for 30m"). Recognised words are highlighted as you type
   and can be turned back into plain text with one key. English only at first; the parser is
   table-driven so other languages can follow.
4. **A date-only reminder floats; a timed one keeps its zone.** "Pay rent on the 1st" is due on the
   1st wherever the user is. "Call at 15:00" is 15:00 in the zone it was set in, shown in local
   time, as events are (E12.13).
5. **Timeline is a sixth view, next to Day.** It does not replace Day, which stays the time grid.
   Settings can make Timeline the default for *Today*.
6. **Durations make planning work.** A reminder can have a duration ("for 45m"). Giving it a start
   time puts it on the Timeline as a block; without one, it waits in the day's tray. Scheduling a
   reminder never creates a calendar event unless the user asks (C5.6).
7. **Sync order: local, then CalDAV VTODO, then Google Tasks, then a Todoist import.** CalDAV
   VTODO (Fastmail, Nextcloud, Radicale; not iCloud) holds almost every field. Google Tasks holds
   few. Todoist has a good API, but syncing two full to-do apps both ways is a product in itself,
   so Snail imports from Todoist once rather than syncing with it (C6).

## Layout

The sidebar stays the calendar's, with a Reminders section added. The main pane shows whichever
view or list is selected.

```
┌ Titlebar: Mail · Calendar · Feeds · Settings ──────── ‹ Today › · Timeline Day Week Month ┐
│ ┌ Sidebar ──────────┐ ┌ Timeline · Thursday 4 December ─────────┐ ┌ Day tray ───────────┐ │
│ │  mini-month       │ │ 07:00 ○ Rise                            │ │ UNSCHEDULED          │ │
│ │                   │ │        │                                │ │ □ Expense report 30m │ │
│ │ REMINDERS         │ │ 09:00 ● Standup · 15m        Join       │ │ □ Call the bank      │ │
│ │  Inbox         4  │ │        │  1 h 45 free                   │ │ □ Read RFC 8058 20m  │ │
│ │  Today         6  │ │ 11:00 □ Draft Q1 plan · 1h  p1  #Work   │ │                      │ │
│ │  Upcoming         │ │        │                                │ │ OVERDUE              │ │
│ │  #Work        12  │ │ 12:00 ● Lunch with Sam · 1h             │ │ □ Renew passport  p2 │ │
│ │  #Home         5  │ │        │  ▲ now 12:40                   │ │                      │ │
│ │                   │ │ 15:00 □ Gym · 1h            every Thu   │ │ DUE TODAY, NO TIME   │ │
│ │ CALENDARS         │ │        │  3 h free                      │ │ □ Pay rent           │ │
│ │  ■ Work           │ │ 22:30 ○ Wind down                       │ │                      │ │
│ │  ■ Personal       │ │                                         │ │ [+ Add to today]     │ │
│ └───────────────────┘ └─────────────────────────────────────────┘ └──────────────────────┘ │
└────────────────────────────────────────────────────────────────────────────────────────────┘
```

`●` is an event, `□` a reminder with a time, `○` the day's start and end anchors. The tray's
reminders can be dragged onto the line, or scheduled with a key (C5.4).

```
┌ Reminders · Today ─────────────────────────────────────────────────────────────┐
│ [ Add a reminder: "Call the bank tomorrow 10am #Home p2"                     ] │
│ OVERDUE                                                          Reschedule ▾  │
│ □ Renew passport                                   Mon   p2   #Home             │
│ TODAY                                                                          │
│ □ Draft Q1 plan                     11:00 · 1h          p1   #Work  @deep       │
│ □ Pay rent                                       every 1st      #Home           │
│   □ Transfer from savings                                                       │
│ □ Reply to Alex  ✉                                      p3   #Work              │
└────────────────────────────────────────────────────────────────────────────────┘
```

`✉` marks a reminder made from a message; clicking it opens the message in Mail (C3.9).

---

## C1 — Standalone: no account needed · **M1**

**Today:** every calendar and task belongs to an account (`calendar.account_id`,
`task.account_id`), so a person with no Google or iCloud account has an empty, read-only
Calendar.

- [x] **C1.1 — Local calendars.** An "On this computer" source with any number of calendars the
      user creates, renames, recolours and deletes. Events in them have every feature synced
      events have: recurrence, alerts, the editor and drag to move. Stored like synced calendars,
      with a local provider whose writes never leave the machine.
      *(Done. Local calendars hang off a hidden `kind='local'` account, "On this computer";
      provider `local`, written straight to the store with no pending op
      (`store/calendars.rs`). New calendar and per-calendar sheet (right-click or ⋯) in
      `calendar_view/manage.rs`; events get recurrence, alerts and the editor like synced
      ones. Reminders now live on the local account too, so they work without any account.)*
- [x] **C1.2 — First run without mail.** Opening Snail with no account offers *Use Calendar on
      this computer* as well as *Add an account*, and lands in Calendar with a local "Personal"
      calendar ready. Mail shows a calm empty state, not an error.
      *(Done. The connect screen has a *No account* card; *Use Calendar on this computer*
      makes "Personal" and opens Calendar, and Snail opens on Calendar from then on while no
      mail account exists. Adding the first event with no writable calendar also makes
      "Personal". Mail still shows the connect screen, which is the calm state.)*
- [x] **C1.3 — Create, rename and recolour calendars where the provider allows.** Google allows
      all three. iCloud creation stays out (E11.19), but renaming and recolouring are tried and,
      if refused, kept as a local display override.
      *(Partly done. Any calendar can be renamed and given one of the five theme colours;
      local and subscribed calendars take the new name, provider calendars keep it as a local
      display override (`calendar.display_name`, `calendar.swatch`, migration v15). Not done:
      writing the name or colour back to Google or iCloud, and creating calendars on Google.)*
      *(Done with backlogv2 S8.3. iCloud calendars still can't be made here (E11.19).)*
- [x] **C1.4 — Import and export ICS.** Import a `.ics` file (or several events from one) into
      a chosen calendar, with a preview and duplicate detection by `UID`. Export a calendar or a
      date range to `.ics`. Opening a `.ics` from the file manager or a mail attachment offers
      the same import.
      *(Done. Import from the sidebar's + menu: preview (event count, unreadable
      events), pick a calendar or a new one named after the file, duplicates skipped by `UID`;
      moved occurrences keep their series. Export a calendar, or a range of days, from its
      sheet; a series with an occurrence in the range is exported whole. Opening an `.ics` from
      the file manager or a mail attachment shows the same preview. Importing into a provider
      calendar leaves out the guests, or the server would email them all an invitation.)*
- [x] **C1.5 — Subscribe to a calendar URL.** `webcal://` and `https://` ICS feeds (public
      holidays, sports fixtures, school terms, a shared team calendar), read-only, refreshed on
      the feed's own `REFRESH-INTERVAL` or daily, with the same polite fetching as Feeds (ETag,
      backoff). A short built-in list of holiday calendars by country.
      *(Done. `snail-services/src/calendar_subscriptions.rs` with the Feeds fetcher
      (conditional GET, Retry-After; a failure waits 6 h and keeps the old events).
      `REFRESH-INTERVAL`/`X-PUBLISHED-TTL` honoured, at least hourly, daily by default,
      checked every 15 min. Eleven holiday calendars (GOV.UK plus Google's public ones), each
      checked to answer and three parsed. Checked live in the app with GOV.UK's bank
      holidays.)*
- [ ] **C1.6 — Any CalDAV server.** The iCloud CalDAV code (E11.12–E11.18) is generic RFC 4791
      with iCloud quirks. Expose it as *Other CalDAV account* with server URL, username and
      password, and test against Fastmail, Nextcloud and Radicale.
      *(Built, not yet tested against a live server. *Connect a CalDAV server…* in Calendar's
      + menu and Settings → Accounts; account kind `caldav`, the address is the server with
      the username in it, the password in the keychain
      (`snail-services/src/caldav_account.rs`). Discovery tries a given path (Nextcloud's
      `/remote.php/dav/`) before `/.well-known/caldav`. Calendars sync in the normal pass; a
      refused password shows as needs sign-in. Still to do: try Fastmail, Nextcloud and
      Radicale (Radicale needs HTTPS in front, since Snail refuses plain http).)*
      *(Radicale is tested, see backlogv2 S8.1; Fastmail and Nextcloud are not.)*
- [x] **C1.7 — Move and copy events between calendars**, including from a synced calendar to a
      local one and back, through the editor's calendar picker and by drag onto a sidebar
      calendar.
      *(Done. Changing the calendar in the editor moves the event; dropping an event from the
      grid onto a sidebar calendar moves it, and with Alt held copies it. The whole series
      moves with its moved occurrences; a copy gets a new UID and no attendees, so nobody is
      invited twice. Read-only calendars can be copied from, not moved from. Moves to or from
      Google and iCloud are queued like any edit; a series with moved occurrences going to a
      provider is untested.)*
- [x] **C1.8 — Data stays the user's.** *Export everything* writes all calendars as ICS and all
      reminders as JSON and CSV, so leaving Snail is easy.
      *(Done. Settings → Advanced → *Export calendars and reminders*: a new folder with one
      `.ics` per calendar plus `reminders.json` and `reminders.csv`.)*

## C2 — Everyday calendar polish · **M1**

The Calendar has its own keyboard commands, event search and settings. Timeline is the single-day
planning view described in C5.

- [x] **C2.1 — Keyboard.** `N` new event, `R` new reminder, `T` today, `J`/`K` or `←`/`→` previous
      and next range, `1`–`6` or `D`/`W`/`M`/`A`/`L` for the views (L for Timeline), `G` go to
      date, `/` search, `Enter` open, `Delete` delete with undo, `E` edit, `Ctrl/Cmd+D`
      duplicate. Scoped to the Calendar workspace, as Feeds' single-letter keys are scoped to
      Feeds, so they never fire while typing. Use `↑`/`↓` to select an event. All in the
      palette and Settings → Keyboard, with a `?` cheat sheet.
- [x] **C2.2 — Event search.** Events get an FTS index (title, location, notes, attendees) and the
      search box finds past and future events, opening them at their date. The palette finds
      events by title too.
- [x] **C2.3 — Quick add for events.** The same parser as reminders (C3.3) makes events from
      "Lunch with Sam fri 12:30 for 1h at Dishoom", with the parsed parts highlighted and a
      preview of the date before saving.
- [x] **C2.4 — Calendar settings.** First day of the week, week numbers, working hours (shaded
      outside them in Week and Day), default event length, default alerts for timed and all-day
      events, show or hide declined events, and the time zone (follow the system, or pin one).
- [x] **C2.5 — A second time zone.** An optional second time column in Week, 3-day and Day, and a
      zone picker in the editor that shows the event's time in both zones as you type.
- [x] **C2.6 — Meeting links.** Detect Google Meet, Zoom, Microsoft Teams, Webex and Jitsi links
      in the location, notes and conference data, and show a **Join** button on the event, in the
      alert notification and on the Timeline. Only `https:` links to those hosts count.
- [x] **C2.7 — Duplicate, copy and paste events**, keeping alerts and attendees (attendees only
      after asking, so invitations are not sent twice).
- [x] **C2.8 — Event colours.** Per-event colour where the provider supports it (Google's colour
      ids; a local override otherwise), on top of the calendar colour.
- [x] **C2.9 — Conflicts.** A small marker when a new or moved event overlaps an accepted one,
      and a one-line "Overlaps Standup" note in the editor. Never blocks saving.
- [x] **C2.10 — Birthdays.** Use Google's birthday events for a read-only *Birthdays* calendar
      where the provider exposes them. Verified discovery, recurrence, and incremental deletion
      against a local Google API fixture. Live Google sync has not been verified.
      Building this calendar from Snail's own contacts remains follow-up work once
      `backlog-prod.md` D7.1 lands.

## C3 — Reminders: capture and organise · **M2**

Reminders are stored locally and work without a mail account. Existing tasks migrate into
Reminders. C4 covers saved query filters and C5 covers Timeline planning.

- [x] **C3.1 — The reminder model.** A migration moves `task` rows into a new `reminder_item`
      table (the old `reminder` name is taken by event alerts) with: title, notes, project,
      section, parent (sub-reminders), order, priority (p1–p4, p4 = none), labels, due date,
      optional due time and zone, optional duration, optional deadline, recurrence (RRULE plus
      *from completion*), alerts, completed at, created at, and an optional link to a message or
      event. No account needed; `account_id` goes.
- [x] **C3.2 — Inbox.** Anything added without a project lands in the Inbox, the place to triage
      from. The sidebar shows its count.
- [x] **C3.3 — Quick add from anywhere.** `Ctrl/Cmd+Shift+T` (configurable; `Ctrl/Cmd+Shift+A` is
      already Archive) opens a small quick-add field over any workspace, and `Q` does the same
      inside Calendar. Typing "Expense report tomorrow 4pm #Work p2 @admin for 30m"
      highlights each recognised part as it is typed. `Tab` accepts the suggestion under the
      cursor; `Backspace` on a highlighted part turns it back into text. `Enter` saves and keeps
      the field open for the next one; `Esc` closes it. Choose T, J or Y for the global
      shortcut in Settings → Keyboard.
- [x] **C3.4 — Projects and sections.** Projects with a colour, an optional parent (one level of
      nesting), sections inside a project, and drag or `Ctrl/Cmd+Shift+↑/↓` to reorder. Archive a
      project instead of deleting it. Use *Edit* for a project's parent and colour, and restore
      projects from the sidebar's *Archived projects* list.
- [x] **C3.5 — Sub-reminders.** Indent with `Tab` and outdent with `Shift+Tab`, collapse and
      expand, and "2/5" progress on the parent. Completing a parent asks before completing open
      children. The confirmation can complete the parent alone or the whole group.
- [x] **C3.6 — Priorities and labels.** p1–p4 with colour (red, orange, blue, none), and any
      number of labels. Both are filterable (C4.4) and shown compactly on rows.
- [x] **C3.7 — Due date, time, duration and deadline.** A due date is when you plan to do it; a
      deadline is when it must be done. Both show on rows and the deadline turns red when near.
      Duration feeds the Timeline (C5).
- [x] **C3.8 — Notes and links.** Multi-line notes with links that open in the browser. Comments
      as a running log are not needed for one person; notes cover it.
- [x] **C3.9 — From Mail.** *Add to Reminders* on a message (and `Shift+R` in Mail) makes a
      reminder titled from the subject, linked to the message, in the Inbox, with quick add
      open to set a date. The reminder shows `✉` and opens the message. This replaces
      `backlog-prod.md` D5.4's *Remind Me* idea with something sturdier: the message can be
      archived and the reminder still finds it. It is saved before quick add opens, so closing
      the panel without setting a date still leaves it in the Inbox.
- [x] **C3.10 — From events.** *Add a follow-up* on an event makes a linked reminder due after
      the event ends ("Send notes from Standup").
- [x] **C3.11 — Undo everywhere.** Complete, delete, move and reschedule all have the app's
      six-second undo bar, like mail triage.

## C4 — Reminders: views, recurrence and alerts · **M2**

Today, Upcoming, and the calendar grids use the viewing time zone. Postponing changes just the
current occurrence. The repeating schedule stays anchored, and completion history is kept unless
the one-year retention setting is enabled.

- [x] **C4.1 — Today.** Overdue, then today's reminders by time then priority, then today's
      events in a compact strip. *Reschedule* moves all overdue reminders to today, or to a day
      picked from a small calendar. Completed ones fold away under "Done today".
- [x] **C4.2 — Upcoming.** A scrolling list by day for the next weeks, with a week strip at the
      top to jump. Drag a reminder onto another day to move it. Events show alongside, dimmed, so
      the user sees how full each day is.
- [x] **C4.3 — Projects and labels as lists.** Each project shows its sections; each label shows
      everything tagged with it. Board view (sections as columns) is a later idea, not M2.
- [x] **C4.4 — Filters.** Saved filters with Todoist's query style: `today & p1`, `overdue |
      no date`, `#Work & @deep`, `due before: next week`, `assigned to: me` is declined (no
      teams). Parsed in `snail-core`, unit-tested, and listed in the sidebar.
- [x] **C4.5 — Recurring reminders.** "every day", "every weekday", "every 2 weeks on mon, thu",
      "every last fri", "every 3 months on the 15th", with an end date or count. "every!" counts
      from completion: completing "water plants every! 3 days" on Monday makes it due Thursday.
      Completing a recurring reminder logs the occurrence and moves the due date; it never
      piles up copies. Uses the RRULE engine (E13.4).
- [x] **C4.6 — Alerts on reminders.** At the due time by default for timed reminders, plus any
      number of relative or absolute alerts, through the same durable scheduler as events
      (E13.7). Notifications have **Done**, **Snooze** (10 min, 1 h, tomorrow morning) and
      **Open**.
- [x] **C4.7 — Postpone.** On any row: *Tomorrow*, *This weekend*, *Next week*, *Pick a date*, and
      `Shift+T`/`Shift+W` shortcuts. Postponing a recurring reminder moves this occurrence only.
- [x] **C4.8 — Completed history.** A *Completed* list by day, searchable, with *Uncomplete*.
      Kept forever by default (it is small), with a setting to clear history older than a year.
- [x] **C4.9 — Reminders on the calendar.** Reminders with a date show in Month, Week and Day: as
      chips in the all-day band when they have no time, and as small blocks when they do. A
      setting hides them per view. The Day rail's REMINDERS section becomes this list.
- [x] **C4.10 — Search.** Reminders join the app's search and the palette ("Go to reminder…").

## C5 — Timeline: plan the day · **M3**

The view that makes the day feel planned: one vertical line with the day's start, events, timed
reminders and end, the gaps between them labelled as free time, and a tray of things still to
place.

- [x] **C5.1 — The line.** A single column for one day. Each item is a node on the line with its
      calendar or project colour, an icon, the start time, the title and the duration. Its length
      on the line follows its duration, with a minimum height so short items stay readable and a
      maximum so long ones do not push the day off screen. Overlapping items sit side by side
      using the existing column-packing (E12.2).
- [x] **C5.2 — Free time.** Gaps of 15 minutes or more show as "1 h 45 free" between items. A gap
      is a drop target and has a *+* to add a reminder or event straight into it with that start
      time.
- [x] **C5.3 — Now.** A now marker on the line (the same clock as the other views, E12.6). The
      current item shows progress and time left; finished timed reminders not ticked off get a
      soft "Did you do this?" check.
- [x] **C5.4 — The tray.** Beside the line: *Unscheduled* (due today, no time), *Overdue*, and
      the Inbox, each collapsible. Drag one onto the line to give it a start time (snapping to 5
      minutes), or select it and press `S` to place it in the next free gap that fits its
      duration. Dragging it back to the tray removes the time.
- [x] **C5.5 — Day anchors.** Optional *Start of day* and *End of day* nodes (default 07:00 and
      22:30, set in Settings) frame the line, so free time is counted inside the waking day, not
      across the night. A short summary at the top: "4 events · 6 reminders · 3 h 20 free".
- [x] **C5.6 — Time blocking to the calendar.** *Block time* on a placed reminder creates a real
      event on a chosen calendar, linked to the reminder, so other people see the time as busy.
      Off by default; never done silently.
- [x] **C5.7 — Edit on the line.** Drag a node to move it, drag its end to change the duration,
      `Space` to complete a reminder, `Enter` to open its editor. Events move with the same scope
      question as the grid (this / this and future / all, E13.5).
- [x] **C5.8 — Plan my day.** An optional morning step (from a notification or the Today button):
      review overdue and Inbox, pick what goes on today, place it, and start. Skippable, and never
      shown twice in a day.
- [x] **C5.9 — Other days.** `‹`/`›` step through days; tomorrow's Timeline can be planned the
      evening before. A 3-day Timeline is a later idea, not M3.
- [x] **C5.10 — Mail on the day.** With E21's month scope, an optional tray section lists
      today's messages flagged or marked for reply, so the Timeline can hold "answer these".
      Enable it in Calendar settings alongside the experimental Mail by Month setting. Use
      *Plan reply…* to create a reminder linked to a message.

## C6 — Sync for reminders · **M4**

Local reminders keep working next to any of these. Each sync shows, before it is turned on, which
fields it cannot hold. Use **Settings → Calendar → Reminder sync and import** to link lists or
preview an import. See [Reminder sync and imports](docs/REMINDER_SYNC.md) for setup and migration.

- [x] **C6.1 — CalDAV VTODO.** For CalDAV accounts whose calendars support `VTODO` (Fastmail,
      Nextcloud, Radicale), projects map to task lists. RFC 5545 holds title, notes, due, start,
      priority, categories (labels), RRULE, alarms, `RELATED-TO` (sub-reminders) and completion.
      Same etag and conflict rules as events (E11.14, E11.15, E11.21). iCloud is excluded: its
      Reminders no longer use CalDAV (E13.9).
- [x] **C6.2 — Google Tasks.** Task lists ↔ projects. Google Tasks holds title, notes, a due
      *date* (no time), completion and one level of sub-tasks. Priority, labels, durations,
      deadlines, recurrence and alerts stay local and are marked as such.
- [x] **C6.3 — Import from Todoist.** A one-time import through Todoist's API with a personal
      token the user pastes (kept in the keychain, then forgotten), or from its CSV export:
      projects, sections, sub-tasks, priorities, labels, due dates and recurrence strings run
      through Snail's own parser. Two-way Todoist sync is declined for now (decision 7).
- [x] **C6.4 — Import from Apple Reminders.** Apple's own export is not available to other apps;
      document how to move them via a CalDAV-capable service, and accept `.ics` VTODO files.

## C7 — Notifications and the day at a glance · **M3**

The morning summary, titlebar preview and reminder badge count are opt-in under
**Settings → Calendar → Notifications and the day at a glance**.

- [x] **C7.1 — Snooze event alerts.** *Snooze* on an event notification: 5 min, 10 min, or until
      it starts if the start is still in the future. The choice is stored with that occurrence's
      delivery and survives restarting Snail or refreshing an unchanged alarm from the server.
- [x] **C7.2 — Morning summary.** An optional notification at a set time: "Today: 4 events, 6
      reminders, first at 09:00", opening the Timeline. Posted once per local day, with up to
      two hours of catch-up after a short sleep. Independent of *Plan my day*.
- [x] **C7.3 — Next up.** An optional titlebar preview with the next timed event and a countdown
      in its last 15 minutes, with *Join* when it has a link.
- [x] **C7.4 — Badge.** Count open reminders due today, excluding overdue and completed items,
      alongside existing mail and optional Feeds counts (R7.2). Uses the native app badge
      on platforms supported by D1.5.

## C8 — Quality, performance and safety · **ongoing**

- [x] **C8.1 — Parser corpus.** A test file of a few hundred quick-add phrases with their expected
      parse, run in CI, including the awkward ones: "every other tuesday", "mon 9", "next month",
      "in 2 hours", "tomorrow at noon", "12/03" (day or month first by locale), DST days, and
      words that look like dates inside titles ("May newsletter").
      *(Done: 403 phrases in `snail-core/tests/fixtures/quick-add.txt`. Two behave differently from
      this list: "12/03" is always day first, because the parser is not told the locale, and "in 2
      hours" stays in the title, because it is told the date but not the time.)*
- [ ] **C8.2 — Budgets.** Quick add parses and highlights in under 1 ms per keystroke. Timeline
      lays out a day of 50 items in under 2 ms. Reminder lists of 10,000 items scroll at full
      frame rate (virtualized like the mail list).
      *(Partly: `c8_bench.rs` and `c8_timeline_bench.rs` measure it, with results in `BENCH.md`.
      The Timeline is within budget, and so is quick add except while it reads some repeating
      dates, "every 1st" at 60 ms. The reminder list is not virtualized yet: 10,000 rows take
      2 s for each scroll step.)*
- [x] **C8.3 — Time-zone and DST tests** for floating and zoned reminders, recurring reminders
      across DST in both directions, "every! N days" across a DST change, and alerts while the
      laptop was asleep (E13.7's rules).
      *(Done: tests in snail-services/src/reminders.rs cover both clock changes, a time that comes
      twice, travelling, counting from completion, sleeping through alerts and weekly events. They
      found one defect, now fixed: an all-day alert at a midnight the clocks skip was lost.)*
- [x] **C8.4 — Accessibility.** The Timeline and lists are reachable and operable by keyboard
      alone, with focus rings and screen-reader labels ("Draft Q1 plan, 11:00 for 1 hour,
      priority 1, Work").
      *(Done with backlogv2 S4.4: an item reads as "Reminder: Draft plan, 11:00 for 1 hour,
      priority 1, Work". Moving through a month with the arrows is not announced yet.)*
- [x] **C8.5 — Fixture data.** The fixture store gains local calendars, projects, recurring
      reminders and a full day, so screenshots and benchmarks need no account.
      *(Done: snail --generate-fixture also makes two local calendars, three projects, repeating
      reminders and a full schedule for today.)*

---

## Milestones

| | What it means | Epics |
|---|---|---|
| **M1 — Standalone calendar** | Works with no account: local calendars, ICS import and subscriptions, any CalDAV, keyboard, search, settings, Join links. | C1, C2 |
| **M2 — Reminders** | Todoist-level to-dos: quick add, Inbox, projects, priorities, labels, recurring reminders, alerts, Today, Upcoming, filters, from Mail. | C3, C4 |
| **M3 — Timeline** | The day as one line with free time and a tray; plan my day; snooze, morning summary and next up. | C5, C7 |
| **M4 — Sync** | CalDAV VTODO, Google Tasks, and a Todoist import. | C6 |

C8 runs alongside every milestone. M2 does not depend on M1 except for C2.1's shortcuts; M3 needs
M2's durations and tray data.

## Acceptance criteria

- **M1:** on a machine with no account, Snail opens to a usable calendar; the user can create a
  calendar, add a recurring event with an alert, import a `.ics`, subscribe to a holidays feed
  and find the event by search, all by keyboard. A Fastmail or Nextcloud CalDAV account syncs.
- **M2:** typing "Pay rent every 1st 9am #Home p1" in quick add from Mail makes the right
  reminder; it alerts at 09:00 on the 1st with Done and Snooze; completing it moves it to the
  next month; a message turned into a reminder opens again from it after being archived; all
  existing tasks are still there after the migration.
- **M3:** the Timeline for a real day shows events and timed reminders in order with correct free
  time; dragging an unscheduled 30-minute reminder into a 45-minute gap places it there; `S`
  places it in the next gap that fits; the now marker and progress match the other views.
- **M4:** a reminder edited on Nextcloud's web app shows the change in Snail after the next sync,
  and the reverse; a Todoist export imports with projects, sub-tasks, priorities and recurrence.

## Declined, and why

- **Shared projects, assigning and comments.** Team features need a server Snail does not have.
  One person's day is the scope.
- **Location-based reminders.** Desktop machines have no reliable location, and asking for it is
  a privacy cost for little gain.
- **AI scheduling and auto-planning.** The Timeline helps the user place things; it does not
  decide for them. `S` (next free gap) is the most automatic it gets.
- **Karma, streaks and productivity scores.** Gamification is not Snail's tone.
- **Habit tracking and focus timers.** Recurring reminders cover habits well enough; a timer is
  another app.
- **Two-way Todoist sync (for now).** See decision 7. Reconsider after C6.1 and C6.2 show how much
  mapping two-way sync really needs.
- **Creating calendars on iCloud.** Unchanged from E11.19.

## Likely implementation areas

- `crates/snail-core/src/store/schema.rs` — migrations: local provider, `calendar_subscription`,
  `reminder_item`, `project`, `section`, `reminder_label`, event FTS, alert snoozes; moving
  `task` rows.
- `crates/snail-core/src/store/` — a `reminders.rs` and `projects.rs` beside `feeds.rs`.
- `crates/snail-core/src/quickadd.rs` (new) — the plain-English parser shared by reminders and
  events, and `filters.rs` for C4.4's queries.
- `crates/snail-core/src/calendar.rs`, `ical.rs` — ICS import/export, VTODO mapping, recurrence
  from completion.
- `crates/snail-services/src/calendar_sync.rs` — generic CalDAV accounts, subscription fetching,
  VTODO sync; `reminders.rs` — alerts and snoozes for reminders.
- `crates/snail-ui/src/calendar.rs` — Timeline layout (node heights, gaps, free-time maths, tray
  placement), pure and unit-tested like the grid geometry (E12.1).
- `crates/snail/src/calendar_view.rs` — already 3,000 lines; split the Timeline, the reminder
  lists and quick add into `calendar_view/` submodules, as `feeds_view/` and `shell/` do.
- `crates/snail/src/calendar_model.rs` — the model boundary for all of the above.
- `crates/snail-ui/src/commands.rs` — the new commands and shortcuts.
