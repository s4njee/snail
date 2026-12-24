# Keyboard and screen readers

Snail describes its windows to the screen reader of the system it runs on: Orca on Linux, NVDA
and Narrator on Windows, VoiceOver on macOS. There is nothing to turn on.

## By keyboard

- `Tab` and `Shift+Tab` go from control to control, with a ring around the one that has the
  keyboard. `Enter` or `Space` presses it.
- In the body of a message, a note or a signature `Tab` indents. `F6` and `Shift+F6` always go on.
- In a dialog `Tab` stays inside until you close it with `Esc`.
- Lists have the keyboard as a whole: the arrows (or `J` and `K`) go through messages and
  articles. In a month `Tab` stops at the chosen day only, and the arrows go from day to day.
- In a reminder list `Ctrl+]` and `Ctrl+[` (`Cmd` on macOS) make a reminder part of the one above
  it, and back.

## What is read out

Buttons, switches and fields by name; a message as "sender, subject, date"; the text of a message
or article in paragraphs, with its links as links; an event or reminder with its time, length,
place, priority and calendar.

## What does not work yet

- The arrows move the chosen day in a month without the new day being announced. The Agenda reads
  as a plain list.
- A remote picture's alternative text is not read.
- Dragging, and the seek bar of an episode, need a mouse. Messages, events and reminders can also
  be moved with their buttons and forms, and an episode has buttons to skip back and forward.
- GPUI Component, which draws the text fields, tells a screen reader what a field holds but not
  where the cursor is in it.

## What was checked

On Linux, on 24 December 2026, through the interface Orca uses (AT-SPI): every workspace, every
settings pane and the main forms, for controls without a name and for whether pressing them works.
Nobody has listened to it with Orca, NVDA or VoiceOver yet, and on Windows and macOS it has not
been run at all.

## For whoever changes a view

Use `on_press` from `crates/snail/src/reach.rs` instead of `on_click`, `reach::field` instead of
`Input::new`, `reach::dialog` for the ground behind a dialog, and `.named(…)` on whatever shows
only a picture or a symbol. A test fails when a view goes around them.
