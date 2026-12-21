# Run after the current Snail exits. Positional arguments are paths, not shell expressions.
set -eu
PATH=/usr/bin:/bin
export PATH
old_pid=$1
stage=$2
digest=$3
appimage=$4
for _ in $(seq 1 120); do
    if ! kill -0 "$old_pid" 2>/dev/null; then break; fi
    sleep 1
done
if kill -0 "$old_pid" 2>/dev/null; then exit 1; fi
[ -f "$appimage" ] && [ ! -L "$appimage" ]
work=$(mktemp "$(dirname "$appimage")/.snail-update.XXXXXXXX")
trap 'rm -f -- "$work"' EXIT
cp -- "$stage" "$work"
actual=$(sha256sum < "$work")
[ "${actual%% *}" = "$digest" ]
chmod 0755 "$work"
mv -fT -- "$work" "$appimage"
