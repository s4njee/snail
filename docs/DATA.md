# Where Snail keeps your data

Everything is on your computer. Snail has no server of its own.

| | macOS | Linux | Windows |
|---|---|---|---|
| Settings and database | `~/Library/Application Support/dev.snail.app` | `~/.config/dev.snail.app` | `%APPDATA%\dev.snail.app` |
| Stored mail, attachments, episodes, logs | `~/Library/Caches/dev.snail.app` | `~/.cache/dev.snail.app` | `%LOCALAPPDATA%\dev.snail.app` |
| Passwords and sign-in tokens | Keychain, service `dev.snail.app` | Secret Service, `dev.snail.app` | Credential Manager, `dev.snail.app` |

`SNAIL_CONFIG_DIR`, `SNAIL_CACHE_DIR` and `SNAIL_LOG_DIR` move the folders. On Linux without a
Secret Service, an encrypted `secrets.enc` in the settings folder can hold the passwords instead
(Settings, Advanced).

The settings folder holds:

- `snail.sqlite`: accounts, message lists and search, calendars, contacts, reminders, feeds,
  filters, drafts and mail waiting to be sent.
- one `.json` file for each group of settings.
- `backups`: up to two copies of the database, each made just before an upgrade changed it, and the
  last damaged database if there was one.

Start at login (Settings, General) adds one entry outside these folders:
`~/Library/LaunchAgents/dev.snail.app.login.plist` on a Mac, `~/.config/autostart/dev.snail.app.desktop`
on Linux, or the `Snail` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Turning it
off, or removing all data, removes the entry.

## Upgrades and damage

Before a new version changes the database, it copies it to `backups`. If the change fails, the
copy goes back and Snail says so, so the version you had still works. If there is no room for a
copy, Snail changes nothing and asks what to do.

To go back to an older version by hand, quit Snail, and replace `snail.sqlite` with the newest
`snail-v…` file from `backups`. Delete `snail.sqlite-wal` and `snail.sqlite-shm` if they are there.

Once a week Snail reads the whole database looking for damage. A damaged database is repaired at
the next launch: everything readable moves to a new one, your accounts fetch what is missing, and
the damaged file stays in `backups`. If nothing in it can be read, Snail uses the newest copy.
Mail that was waiting to be sent in that copy is not sent, because it may have gone already.

## Crash reports

A crash writes `crash-<time>.txt` to `logs` in the cache folder. The newest five are kept and
nothing is uploaded. Settings, Advanced, Copy diagnostics puts the latest one on the clipboard with
the version, counts of accounts and messages, and the end of the log. Email addresses and links are
taken out. Server names are not. Read it before you paste it anywhere public.

## Removing everything

Settings, Advanced, Remove all data deletes both folders and every saved password, and asks Google
to end Snail's access. Do this before uninstalling, because uninstalling leaves your data in place.
Mail, calendars and contacts on your servers stay. Reminders, calendars and feeds that are only in
Snail are lost, so export them first (Export calendars and reminders in the same pane, and OPML in
Feeds).
