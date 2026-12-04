#!/usr/bin/env bash
# Install Snail's desktop entry and icon for the current user on Linux, so the launcher, taskbar
# and Wayland window switcher show Snail's icon instead of a generic one. Wayland has no
# per-window icon: the compositor looks up `<app id>.desktop` (the window's app id is
# `dev.snail.app`) and uses its Icon.
#
# Usage: scripts/install-linux.sh [path/to/snail]
#   The binary defaults to target/release/snail, then target/debug/snail. It is not copied:
#   the desktop entry runs it where it is, so rebuild and relaunch as usual.
#   Remove with: scripts/install-linux.sh --uninstall

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_ID="dev.snail.app"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
DESKTOP_DIR="$DATA/applications"
ICON_ROOT="$DATA/icons/hicolor"
SIZES=(16 24 32 48 64 128 256 512)

refresh() {
    command -v update-desktop-database >/dev/null 2>&1 &&
        update-desktop-database -q "$DESKTOP_DIR" || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 &&
        gtk-update-icon-cache -q -t -f "$ICON_ROOT" 2>/dev/null || true
    # KDE Plasma reads a cache of desktop entries; rebuild it so the icon appears without a
    # logout.
    for tool in kbuildsycoca6 kbuildsycoca5; do
        if command -v "$tool" >/dev/null 2>&1; then
            "$tool" --noincremental >/dev/null 2>&1 || true
            break
        fi
    done
}

if [[ "${1:-}" == "--uninstall" ]]; then
    rm -f "$DESKTOP_DIR/$APP_ID.desktop"
    for size in "${SIZES[@]}"; do
        rm -f "$ICON_ROOT/${size}x${size}/apps/$APP_ID.png"
    done
    refresh
    echo "removed Snail's desktop entry and icons"
    exit 0
fi

if [[ "$(uname -s)" != "Linux" ]]; then
    echo "install-linux.sh is for Linux; on macOS use scripts/bundle.sh" >&2
    exit 1
fi

BIN="${1:-}"
if [[ -z "$BIN" ]]; then
    for candidate in "$ROOT/target/release/snail" "$ROOT/target/debug/snail"; do
        if [[ -x "$candidate" ]]; then
            BIN="$candidate"
            break
        fi
    done
fi
[[ -n "$BIN" && -x "$BIN" ]] || {
    echo "no snail binary found; build one (cargo build --release) or pass its path" >&2
    exit 1
}
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

ICON_SRC="$ROOT/packaging/linux/$APP_ID.png"
mkdir -p "$DESKTOP_DIR"
mkdir -p "$ICON_ROOT/512x512/apps"
cp "$ICON_SRC" "$ICON_ROOT/512x512/apps/$APP_ID.png"
# Smaller sizes look sharper than the desktop scaling the 512px one down; made when
# ImageMagick is available.
MAGICK=""
command -v magick >/dev/null 2>&1 && MAGICK="magick"
[[ -z "$MAGICK" ]] && command -v convert >/dev/null 2>&1 && MAGICK="convert"
if [[ -n "$MAGICK" ]]; then
    for size in "${SIZES[@]}"; do
        [[ "$size" == 512 ]] && continue
        mkdir -p "$ICON_ROOT/${size}x${size}/apps"
        "$MAGICK" "$ICON_SRC" -filter Lanczos -resize "${size}x${size}" \
            "$ICON_ROOT/${size}x${size}/apps/$APP_ID.png"
    done
fi

# The entry runs this binary; quote the path in case it has spaces.
sed "s|^Exec=.*|Exec=\"$BIN\" %U|" "$ROOT/packaging/linux/$APP_ID.desktop" \
    >"$DESKTOP_DIR/$APP_ID.desktop"
chmod 644 "$DESKTOP_DIR/$APP_ID.desktop"
refresh

echo "installed $DESKTOP_DIR/$APP_ID.desktop (runs $BIN)"
echo "installed icons under $ICON_ROOT/*/apps/$APP_ID.png"
echo "restart Snail for its window to pick up the icon"
