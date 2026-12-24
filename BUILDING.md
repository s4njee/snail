# Building Snail

Cross-platform is a hard requirement (plan.md preamble): macOS is the daily driver, Linux and
Windows stay green in CI and usable. This file states the **hard prerequisites**, especially the
ones that fail in ways that look like something else.

## All platforms

- Rust **1.97.1** (what the pin builds with). `gpui-kit =0.6.4` / `gpui-pre =0.3.5`, exact pins.
- `cargo build --workspace` pulls `rusqlite`'s **bundled** SQLite (a C compile, with FTS5 enabled).

## macOS

- **Full Xcode, not just the Command Line Tools.** GPUI's Metal shader compiler ships inside Xcode;
  Command Line Tools alone fails at build time.
- Vendored OpenSSL for S/MIME builds with the system Perl and Xcode's C toolchain.

## Linux

Snail draws with Vulkan, or with OpenGL where there is no Vulkan driver. Mesa's software drivers
(lavapipe and llvmpipe) are enough for a virtual machine or old hardware, only slower. With
neither, Snail cannot open a window; it says so through `zenity`, `kdialog` or `xmessage`, or in a
notification, and ends. To see that message:
`VK_DRIVER_FILES=/nonexistent __EGL_VENDOR_LIBRARY_FILENAMES=/nonexistent snail`.

Build dependencies (Debian/Ubuntu names; `apt-get install`):

```
libvulkan1                # the loader, NOT the Vulkan SDK
libxkbcommon-dev libxkbcommon-x11-dev
libwayland-dev libx11-dev libx11-xcb-dev libxcb1-dev
libxcb-randr0-dev libxcb-shm0-dev libxcb-xfixes0-dev libxcb-xkb-dev
libxcb-composite0-dev libxcb-damage0-dev libxcb-present-dev
libxrandr-dev libxi-dev libxcursor-dev libxext-dev
libfontconfig1-dev libfreetype6-dev
libasound2-dev libssl-dev libsqlite3-dev libzstd-dev
libdbus-1-dev            # keyring's Secret Service backend (libdbus-sys)
pkg-config cmake clang libclang-dev
```

Runtime:

- A **Vulkan driver** (Mesa `v3d`/`radv`/`anv`, or proprietary) for full speed: `vulkaninfo` should
  show an adapter other than `llvmpipe`.
- `xdg-desktop-portal` and a backend (`xdg-desktop-portal-gtk` or `-wlr`) for **file dialogs**;
  attachments depend on it. Without a portal, Snail shows a real error rather than failing silently.
- A Secret Service daemon (`gnome-keyring`, KWallet) for the keychain. Without one, Snail reports a
  clear error and offers the encrypted-file fallback (E3.8).

## Windows

- Visual Studio 2022's **Desktop development with C++** workload, including the current MSVC
  x64/x86 build tools and a Windows 11 SDK (`x86_64-pc-windows-msvc`). The 2026-09-21 reference
  machine builds without the optional Spectre libraries; the portable release audit will decide
  whether those remain a release-toolchain requirement.
- Vendored OpenSSL for S/MIME needs Perl on `PATH` (such as Strawberry Perl) and the MSVC
  C toolchain. `rusqlite` bundled and `keyring`'s `windows-native` backend need no extra packages.
- Install the pinned compiler with
  `rustup toolchain install 1.97.1-x86_64-pc-windows-msvc --profile minimal`, then run
  `cargo build --workspace --locked` and `cargo test --workspace --locked` from PowerShell.
- A personal Gmail build reads its Desktop OAuth client from the gitignored
  `.secrets\google-oauth.json` file. See `docs/WINDOWS.md`; never commit that file.
- Build the versioned portable ZIP and checksum with `scripts\package-windows.ps1`.

## Distribution packages

See [Distributing Snail](docs/DISTRIBUTION.md) for notarized macOS DMGs, signed Windows installers,
Linux Flatpak and AppImage packages, and the Ed25519 update feed.

## Tests

Run `cargo test --workspace --locked` for the default suite. The following tests are opt-in.

| Tests | How to run |
| --- | --- |
| Dovecot IMAP sync and operations | With Docker running, start `scripts/imap-test/run.sh`. Run `cargo test --locked -p snail-services --test imap_dovecot -- --ignored --test-threads 4`, then stop the server with `scripts/imap-test/run.sh stop`. |
| IMAP and SMTP setup and reconnect | Run `scripts/imap-test/run-d2.sh` with Docker, Python 3 and OpenSSL available. The script starts and stops its own fixtures. |
| Live iCloud CalDAV | Set `SNAIL_ICLOUD_USER` and `SNAIL_ICLOUD_APP_PASSWORD` in your shell. Run `cargo test --locked -p snail-core --test caldav_live -- --ignored --nocapture`. Use a test account with a calendar. The read-only probe takes about ten minutes. |
| Default feeds and subscription directory | Run `cargo test --locked -p snail-services --test feed_defaults -- --ignored` with network access. |
| Podcast audio playback | With a working audio output, run `cargo test --locked -p snail --bin snail the_engine_plays_pauses_seeks_and_finishes -- --ignored`. |
| Large-store benchmarks | Follow the setup and commands in [e20_bench.rs](crates/snail-core/tests/e20_bench.rs), [e21_bench.rs](crates/snail-core/tests/e21_bench.rs) and [e26_cpu.rs](crates/snail-core/tests/e26_cpu.rs). The CPU test is Unix-only. |
| Startup, list, message open, feeds, calendar and IMAP benchmarks | Run [bench-app.py](scripts/bench-app.py) for the app itself. Follow the commands in [BENCH.md](BENCH.md) for the rest, on a computer that is doing nothing else. The feed refresh test is Linux-only, and the message-open test does not run on macOS. |

## Mail account setup

See [Mail account setup](docs/MAIL_ACCOUNTS.md) for IMAP/SMTP discovery, Microsoft Entra client
registration, provider presets, and the tests for setup and reconnect.
