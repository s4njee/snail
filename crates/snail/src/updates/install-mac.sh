# Update only the running app's own bundle, keeping a rollback copy until replacement succeeds.
set -eu
old_pid=$1
staged=$2
digest=$3
target=$4
waited=0
while [ "$waited" -lt 120 ]; do
    if ! kill -0 "$old_pid" 2>/dev/null; then break; fi
    waited=$((waited+1))
    /bin/sleep 1
done
if kill -0 "$old_pid" 2>/dev/null; then exit 1; fi

[ -d "$target" ] && [ ! -L "$target" ]
workspace=$(/usr/bin/mktemp -d "$(dirname "$target")/.snail-update.XXXXXXXX")
restore() {
    if [ -d "$workspace/previous.app" ] && [ ! -e "$target" ]; then
        /bin/mv "$workspace/previous.app" "$target" || return 1
    fi
    /usr/bin/hdiutil detach "$workspace/mount" -quiet >/dev/null 2>&1 || true
    /bin/rm -rf "$workspace"
}
trap restore EXIT
trap 'exit 1' HUP INT TERM
/bin/mkdir "$workspace/mount"
/bin/cp "$staged" "$workspace/signed.dmg"
actual=$(/usr/bin/shasum -a 256 < "$workspace/signed.dmg")
[ "${actual%% *}" = "$digest" ]
/usr/bin/hdiutil attach -readonly -nobrowse -noautoopen -quiet     -mountpoint "$workspace/mount" "$workspace/signed.dmg"
/usr/bin/ditto "$workspace/mount/Snail.app" "$workspace/next.app"
/usr/bin/codesign --verify --deep --strict "$workspace/next.app"
old_team=$(/usr/bin/codesign -dv --verbose=4 "$target" 2>&1 | /usr/bin/sed -n 's/^TeamIdentifier=//p')
new_team=$(/usr/bin/codesign -dv --verbose=4 "$workspace/next.app" 2>&1 | /usr/bin/sed -n 's/^TeamIdentifier=//p')
[ -n "$old_team" ] && [ "$old_team" != "not set" ] && [ "$old_team" = "$new_team" ]
bundle=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$workspace/next.app/Contents/Info.plist")
[ "$bundle" = dev.snail.app ]
/usr/sbin/spctl --assess --type execute "$workspace/next.app"
/bin/mv "$target" "$workspace/previous.app"
/bin/mv "$workspace/next.app" "$target"
