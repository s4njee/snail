#!/usr/bin/env bash
# Offline packaging smoke test. Never uses, changes, or publishes with real release credentials.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
for file in scripts/bundle.sh scripts/package-linux.sh scripts/install-linux.sh crates/snail/src/updates/install-{appimage,mac}.sh; do
    bash -n "$file"
done
if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate packaging/linux/dev.snail.app.desktop
fi
python3 - <<'PY'
from pathlib import Path
import plistlib, json
bundle=Path('scripts/bundle.sh').read_text().split("<<PLIST\n",1)[1].split("\nPLIST",1)[0]
meta=plistlib.loads(bundle.encode())
assert 'mailto' in meta['CFBundleURLTypes'][0]['CFBundleURLSchemes']
assert any('snail-mail' in kind['CFBundleURLSchemes'] for kind in meta['CFBundleURLTypes'])
assert 'public.email-message' in meta['CFBundleDocumentTypes'][0]['LSItemContentTypes']
desktop=Path("packaging/linux/dev.snail.app.desktop").read_text()
assert "MimeType=x-scheme-handler/mailto;message/rfc822;" in desktop
for kind in ('text/calendar', 'text/x-opml', 'x-scheme-handler/feed', 'x-scheme-handler/webcal'):
    assert kind + ';' in desktop, kind
assert any('webcal' in kind['CFBundleURLSchemes'] for kind in meta['CFBundleURLTypes'])
assert {'eml', 'ics', 'opml'} <= {ext for kind in meta['CFBundleDocumentTypes'] for ext in kind['CFBundleTypeExtensions']}
assert "Exec=snail %U" in desktop
manifest=json.loads(Path('packaging/linux/dev.snail.app.json').read_bytes())
assert manifest['app-id']=='dev.snail.app'
assert any(source.get('path')=='snail' for source in manifest['modules'][0]['sources'])
installer=Path("packaging/windows/snail.iss").read_text()
assert 'RegisteredApplications' in installer and 'URL Protocol' in installer
assert r'Software\Classes\snail-mail\shell\open\command' in installer
for name in ('.ics', '.opml', 'webcal', 'feed'):
    assert f'ValueName: "{name}"' in installer, name
assert 'UserChoice' not in '\n'.join(line for line in installer.splitlines() if not line.startswith(';'))
PY
openssl genpkey -algorithm ED25519 -out "$stage/test-key.pem"
openssl pkey -in "$stage/test-key.pem" -pubout -out "$stage/test-pub.pem"
pub="$(scripts/sign-release-feed.py --key "$stage/test-key.pem" --print-public-key)"
printf 'Standalone release package\n' > "$stage/snail.AppImage"
printf 'Test notes\n' > "$stage/notes"
scripts/sign-release-feed.py --key "$stage/test-key.pem" --public-key "$pub" --version 1.2.3 \
    --notes "$stage/notes" --asset-base https://example.test/v1.2.3 \
    --release-url https://example.test/releases/v1.2.3 \
    --artifact "linux-x86_64=$stage/snail.AppImage" --output "$stage/envelope.json"
python3 - "$stage" <<'PY'
import base64, hashlib, json, sys
from pathlib import Path
stage=Path(sys.argv[1])
env=json.loads((stage/"envelope.json").read_bytes())
raw=base64.b64decode(env["payload"])
(stage/"payload").write_bytes(raw)
(stage/"signature").write_bytes(base64.b64decode(env["signature"]))
m=json.loads(raw)
assert m["app"]=="dev.snail.app" and m["version"]=="1.2.3"
assert m["artifacts"]["linux-x86_64"]["sha256"]==hashlib.sha256((stage/"snail.AppImage").read_bytes()).hexdigest()
PY
openssl pkeyutl -verify -pubin -inkey "$stage/test-pub.pem" -rawin -in "$stage/payload" -sigfile "$stage/signature"
if [[ "$(uname -s)" == Linux ]]; then
    # The on-quit helper must leave the installed file unchanged on a hash failure.
    file="$stage/installed Snail.AppImage"
    printf 'original install\n' > "$file"
    digest="$(sha256sum < "$stage/snail.AppImage")"; digest="${digest%% *}"
    if sh crates/snail/src/updates/install-appimage.sh 99999999 "$stage/snail.AppImage" 00000 "$file"; then
        echo "Wrong digest was accepted" >&2; exit 1
    fi
    grep -qx 'original install' "$file"
    sh crates/snail/src/updates/install-appimage.sh 99999999 "$stage/snail.AppImage" "$digest" "$file"
    cmp "$stage/snail.AppImage" "$file"
fi
echo "Desktop metadata, publisher envelope, and Linux update helper checks passed."
