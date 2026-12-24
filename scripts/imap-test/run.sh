#!/usr/bin/env bash
# Start (or stop) the Dovecot test server used by `cargo test -p snail-services --test imap_dovecot`.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
image=snail-imap-test
name=snail-imap-test
if [[ "${1:-}" == "stop" ]]; then
  docker rm -f "$name" >/dev/null 2>&1 || true
  exit 0
fi
docker build -q -t "$image" "$here" >/dev/null
docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" -p 127.0.0.1:14143:143 -p 127.0.0.1:14993:993 -p 127.0.0.1:14190:4190 "$image" >/dev/null
for _ in $(seq 50); do
  if (exec 3<>/dev/tcp/127.0.0.1/14143) 2>/dev/null; then
    echo "IMAP test server on 127.0.0.1:14143 (plain) and :14993 (TLS), filters on :14190"
    exit 0
  fi
  sleep 0.2
done
echo "IMAP test server did not come up" >&2
docker logs "$name" >&2
exit 1
