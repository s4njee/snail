#!/usr/bin/env bash
# Run the D2 account lifecycle test with a disposable Dovecot and SMTP server.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here/../.."
scratch="$(mktemp -d)"
name="snail-d2-test-$$"
smtp_pid=
cleanup() {
    [[ -z "$smtp_pid" ]] || kill "$smtp_pid" 2>/dev/null || true
    docker rm -f "$name" >/dev/null 2>&1 || true
    rm -rf "$scratch"
}
trap cleanup EXIT
docker build -q -t snail-imap-test "$here" >/dev/null
docker run -d --name "$name" -p 127.0.0.1::143 snail-imap-test >/dev/null
docker exec "$name" cat /etc/ssl/certs/ssl-cert-snakeoil.pem > "$scratch/test.pem"
(umask 077; docker exec "$name" cat /etc/ssl/private/ssl-cert-snakeoil.key > "$scratch/test.key")
python3 "$here/smtp-tls.py" "$scratch/test.pem" "$scratch/test.key" "$scratch/smtp.port" &
smtp_pid=$!
for _ in $(seq 60); do
    [[ ! -s "$scratch/smtp.port" ]] || break
    sleep .1
done
SNAIL_IMAP_TEST_ADDR="$(docker port "$name" 143/tcp)" \
SNAIL_BRIDGE_TEST_CERT="$scratch/test.pem" \
SNAIL_BRIDGE_TEST_SMTP="$(cat "$scratch/smtp.port")" \
    cargo test --locked -p snail-services --test d2_accounts -- --ignored
