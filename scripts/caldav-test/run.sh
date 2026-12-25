#!/usr/bin/env bash
# Runs the live CalDAV and CardDAV tests against a throwaway Radicale server.
# Needs openssl and Radicale (`pip install radicale`); set RADICALE to its path if it is not on PATH.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
dir="$(mktemp -d)"
server=
trap '[ -z "$server" ] || kill "$server"; rm -rf "$dir"' EXIT

openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost \
  -addext subjectAltName=DNS:localhost -keyout "$dir/key.pem" -out "$dir/cert.pem" 2>/dev/null
echo "me:secret" >"$dir/users"
port="${PORT:-15232}"
cat >"$dir/config" <<CONFIG
[server]
hosts = localhost:$port
ssl = True
certificate = $dir/cert.pem
key = $dir/key.pem
[auth]
type = htpasswd
htpasswd_filename = $dir/users
htpasswd_encryption = plain
delay = 0
[storage]
filesystem_folder = $dir/data
[logging]
level = warning
CONFIG
"${RADICALE:-radicale}" --config "$dir/config" 2>"$dir/log" &
server=$!
for _ in $(seq 50); do
  curl -sk -o /dev/null "https://localhost:$port/" && break
  sleep 0.2
done
# A list of tasks, which Snail reads and writes but does not make itself.
curl -sk -u me:secret -X MKCALENDAR "https://localhost:$port/me/tasks/" --data-binary '<?xml version="1.0"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:set><D:prop>
<D:displayname>Errands</D:displayname><C:supported-calendar-component-set><C:comp name="VTODO"/>
</C:supported-calendar-component-set></D:prop></D:set></C:mkcalendar>'
# An address book with one person in it.
curl -sk -u me:secret -X MKCOL "https://localhost:$port/me/people/" --data-binary '<?xml version="1.0"?>
<D:mkcol xmlns:D="DAV:" xmlns:R="urn:ietf:params:xml:ns:carddav"><D:set><D:prop><D:resourcetype>
<D:collection/><R:addressbook/></D:resourcetype><D:displayname>People</D:displayname></D:prop></D:set>
</D:mkcol>'
curl -sk -u me:secret -X PUT "https://localhost:$port/me/people/ada.vcf" -H 'Content-Type: text/vcard' \
  --data-binary $'BEGIN:VCARD\r\nVERSION:3.0\r\nUID:ada\r\nFN:Ada Lovelace\r\nN:Lovelace;Ada;;;\r\nEMAIL:ada@example.test\r\nNOTE:Likes tea\r\nEND:VCARD\r\n'
cd "$root"
SNAIL_TEST_DAV="https://localhost:$port/" \
  cargo test -p snail-services --test dav_live -- --ignored --test-threads 1 "$@" || {
  cat "$dir/log"
  exit 1
}
