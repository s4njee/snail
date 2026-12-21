#!/usr/bin/env bash
# Usage: scripts/package-linux.sh flatpak|appimage [--release]
# Build on the oldest supported distro (or supply a compatible SNAIL_LINUX_BIN).
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
kind="${1:-}"
release="${2:-}"
[[ $# -le 2 && ( "$kind" == flatpak || "$kind" == appimage ) && ( -z "$release" || "$release" == --release ) ]] || {
    echo "usage: $0 flatpak|appimage [--release]" >&2; exit 2;
}
[[ "$(uname -s)" == Linux ]] || { echo "Linux packaging requires Linux." >&2; exit 1; }
case "$(uname -m)" in x86_64) arch=x86_64 ;; aarch64) arch=aarch64 ;; *) exit 1 ;; esac
if [[ "$release" == --release ]]; then
    : "${SNAIL_LINUX_GPG_KEY:?Set the publishing GPG key ID}"
    : "${SNAIL_UPDATE_PUBLIC_KEY:?Set the release Ed25519 public key}"
    [[ "$SNAIL_UPDATE_PUBLIC_KEY" =~ ^[a-fA-F0-9]{64}$ ]] || { echo "Invalid update public key" >&2; exit 1; }
fi
version="$(awk -F'"' '/^\[workspace\.package\]/{found=1} found && /^version/{print $2; exit}' Cargo.toml)"
case "$kind" in
    flatpak) for tool in flatpak flatpak-builder; do command -v "$tool" >/dev/null; done ;;
    appimage) for tool in linuxdeploy appimagetool; do command -v "$tool" >/dev/null; done ;;
esac
if [[ -z "${SNAIL_LINUX_BIN:-}" ]]; then
    cargo build --locked --release --bin snail
    bin="${CARGO_TARGET_DIR:-$root/target}/release/snail"
else
    [[ -z "$release" ]] || { echo "Release builds must embed this release’s update key when built." >&2; exit 1; }
    bin="$SNAIL_LINUX_BIN"
fi
[[ -x "$bin" ]] || { echo "No Snail executable at $bin" >&2; exit 1; }
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p dist
app_id=dev.snail.app
install -m755 "$bin" "$stage/snail"
cp "packaging/linux/$app_id."{desktop,png,json,metainfo.xml} "$stage/"
mkdir -p "$stage/licenses/font-licenses"
cp LICENSE-MIT LICENSE-APACHE "$stage/licenses/"
cp crates/snail/assets/fonts/*.txt "$stage/licenses/font-licenses/"
case "$kind" in
    flatpak)
        argv=(--force-clean --disable-download --repo="$stage/repo")
        keys=()
        if [[ "$release" == --release ]]; then
            argv+=("--gpg-sign=$SNAIL_LINUX_GPG_KEY")
            gpg --export "$SNAIL_LINUX_GPG_KEY" > "$stage/flatpak-publisher.gpg"
            keys+=("--gpg-keys=$stage/flatpak-publisher.gpg")
        fi
        flatpak-builder "${argv[@]}" "$stage/build" "$stage/$app_id.json"
        name="snail-$version-linux-$arch.flatpak"
        flatpak build-bundle "${keys[@]}" "$stage/repo" "$stage/$name" "$app_id" master
        if [[ "$release" == --release ]]; then
            # Export the signed OSTree repo as well as the offline single-file bundle.
            tar -C "$stage/repo" -czf "$stage/snail-$version-linux-$arch-flatpak-repo.tar.gz" .
            mv -f "$stage/snail-$version-linux-$arch-flatpak-repo.tar.gz" dist/
        fi
        ;;
    appimage)
        linuxdeploy --appdir "$stage/AppDir" --executable "$stage/snail" \
            --desktop-file "$stage/$app_id.desktop" --icon-file "$stage/$app_id.png"
        mkdir -p "$stage/AppDir/usr/share/licenses"
        cp -R "$stage/licenses" "$stage/AppDir/usr/share/licenses/snail"
        name="snail-$version-linux-$arch.AppImage"
        argv=()
        if [[ "$release" == --release ]]; then argv+=(--sign --sign-key "$SNAIL_LINUX_GPG_KEY"); fi
        ARCH="$arch" appimagetool "${argv[@]}" "$stage/AppDir" "$stage/$name"
        ;;
esac
mv -f "$stage/$name" "dist/$name"
(cd dist && sha256sum "$name" > "$name.sha256")
printf '%s\n' "$root/dist/$name"
