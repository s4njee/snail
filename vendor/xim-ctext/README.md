# xim-ctext, replaced

GPUI talks to input methods on X11 through `zed-xim`, which decodes their text with `xim-ctext`
0.3.0. That crate reads only UTF-8, plain ASCII and one run of Japanese, and `zed-xim` panics on
anything it refuses. With IBus that is every Chinese and Korean word and every accented letter:
Snail closed at the first key (found 2026-12-24 with `ibus-libpinyin`, backlogv2 S4.5).

This is a new implementation of the same three functions that reads all of the format Xlib writes
and never fails. `[patch.crates-io]` in the workspace puts it in place.

Remove it when `zed-xim` or `xim-ctext` decode this themselves. To check: type `nihao` in Compose
with `ibus-libpinyin` on X11.

`src/xlib.tsv` is a sample of what Xlib 1.8 (`Xutf8TextListToTextProperty`) writes: a text, a tab,
the bytes in hex.
