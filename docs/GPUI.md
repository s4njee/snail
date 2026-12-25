# Following GPUI

Snail draws with GPUI through `gpui-kit`. Both change often, so every crate of the family is pinned
exactly (`=`) in the workspace's `Cargo.toml`. This page says what is pinned, what Snail is waiting
for, and how to move to a newer version (backlogv2 S10.6).

## Where things stand (24 December 2026)

| Crate | Snail | Newest |
|---|---|---|
| `gpui-kit` | 0.6.4 | 1.1.0 |
| `gpui-pre`, `gpui-pre-platform` | 0.3.5 | 0.3.16 |
| `xim-ctext` | replaced by `vendor/xim-ctext` | 0.3.0 |

`gpui-kit` 1.0 came out on 14 December 2026. It promises semantic versioning, so breaking changes
wait for 2.0, and it uses the official `gpui` 0.3.0 instead of `gpui-pre`. The next upgrade should
go there directly: the `gpui-pre` line has no more reason to be followed. It is work of its own,
not a version bump. Known changes for Snail are the crate name behind `gpui::`, `IconName` being
non-exhaustive, `Colorize::mix` weighing its argument the other way round, and new behaviour in
multi-line paste and scrolling to the focused field.

## What Snail works around

| Missing or broken in GPUI | What Snail does | When it can go |
|---|---|---|
| On X11 the text of many input methods crashed the app | `vendor/xim-ctext`, patched in | `zed-xim` reads compound text without panicking |
| The Tab key and screen reader roles are left to the app | `reach.rs` and its helpers (`docs/ACCESSIBILITY.md`) | `gpui-kit` names and focuses all its parts, which 1.0 says it does for many |
| No letter spacing | Short labels are placed letter by letter | GPUI declined it, so probably never |
| Files cannot be dragged out on X11 and Windows | `drag_out.rs` | GPUI starts drags on every system |
| No drawing without a graphics driver | `no_graphics.rs` says what to install | GPUI gets a software renderer |
| On X11 a visible window wakes up at the rate of the screen, also when nothing changes | Nothing | GPUI waits for a change first |

No longer a problem: Snail starts without a Vulkan driver, because GPUI falls back to OpenGL.

## Looking for news

Once a month, and before every release:

1. Run `cargo info gpui-kit` and compare with the table above.
2. Read the release notes of `gpui-kit` between the two versions. They list changes in behaviour
   that still compile.
3. Go through the workarounds above and see if one can go.
4. If a security fix is in there, upgrade now. Otherwise upgrade at the start of a release cycle,
   never in its last week.

## Upgrading

1. Make a branch with only the upgrade in it. Change all pins together: one GPUI in the tree, or
   the types do not match. `cargo tree -d --depth 0 | grep gpui` must print nothing.
2. Build on all three systems. On Windows, build in release mode too: shaders are compiled there.
3. Run the whole test suite and the benchmarks, and compare them with `BENCH.md`.
4. Try by hand what tests cannot see:
   - Compose: type, undo, paste several lines, a long message, a right-to-left line.
   - An input method on X11: `nihao` with `ibus-libpinyin`, then a word in Korean.
   - Tab through Mail, Calendar, Feeds and Settings, and listen to one screen with a screen reader.
   - The window buttons, dragging the title bar, two screens with different scales.
   - Scroll a long mailbox and a long HTML message.
   - Start once with `VK_DRIVER_FILES=/nonexistent`, for the OpenGL path.
   - Drag a file into Compose and an attachment out of a message.
   - Idle cost: leave the window alone for a minute and look at the processor time.
5. Update the tables on this page.
