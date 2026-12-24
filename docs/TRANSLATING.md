# Translating Snail

Snail speaks English, German and French. Settings → General → Language chooses one, or follows
the computer.

**A machine wrote the German and French texts. No native speaker has read them all yet.** A short
report of what sounds wrong is as welcome as a change to a file.

## Changing a text

The texts are ordinary gettext files:

- `crates/snail-ui/locales/de.po`
- `crates/snail-ui/locales/fr.po`

Open one in [Poedit](https://poedit.net) or any text editor. `msgid` is the English text, and stays
as it is. `msgstr` is the translation.

- Keep every `{name}` in braces. They may change places.
- Keep a space at the start or the end where the English has one.
- A counted text has two forms: `msgstr[0]` for one, `msgstr[1]` for more. In French the first is
  also for none.
- Texts such as `%A, %B %-d` are the order of a date. `%A` is the weekday, `%B` the month, `%-d`
  the day. The names of days and months come from the locale.
- `msgctxt "mailbox"` marks the names of the fixed folders. "Archive" is a folder there and a
  button elsewhere.
- An empty or `fuzzy` text shows in English.

The files are built into the app, so a change needs a build. Then:

```sh
cargo test -p snail-ui --test translations
# What is missing, ready to paste into the files:
cargo test -p snail-ui --test translations -- --ignored --nocapture
```

The tests fail when a value in braces is lost, or when the English text no longer exists. A missing
translation is not a failure. The list of missing ones includes a few that stay as they are, such
as web addresses and font names.

## Adding a language

1. Copy a `.po` file to `locales/<code>.po`, set `Language` in its head and translate it.
2. In `crates/snail-ui/src/words.rs` add the language to `Language`: its code, its own name, its
   `chrono` locale, how it counts (`plural`, two forms at most) and its decimal sign.
3. Add the file to `LOCALES` in `crates/snail-ui/tests/translations.rs`.

A language with more than two plural forms, such as Polish, needs a change to `plural` and to the
catalogue first. One that is written from right to left needs the window mirrored, which Snail
does not do.

## In the code

- `tr("Archive")` for a text, `tr!("Moved to {name}", name = folder)` for one with values,
  `trn!(n, "{count} message", "{count} messages")` for a counted one, `words::date(&day, "%b %-d")`
  for a date, `words::mailbox(&name)` for a folder.
- `style::text`, `button` and `.named` translate a `&'static str` by themselves and leave a `String`
  alone. So a text that goes through `format!` or `.into()` on its way there needs `tr`.
- Never put a sentence together from pieces. Languages order them differently.
- What is stored, compared or sent to a server stays English. Translate it where it is shown.

## What stays English

- What Quick Add understands ("tomorrow 4pm", "every weekday"), and the repeats it writes back.
- Search words such as `from:` and `is:unread`.
- The command line, the log and Copy diagnostics.
- What servers answer, and errors with a value in the middle.
- The right-click menu of plain text fields, which GPUI Component draws.
