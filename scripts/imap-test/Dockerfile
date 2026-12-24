# A throwaway IMAP server for Snail's IMAP integration tests (plan.md E4).
#
# Dovecot with iCloud's folder names and special-use flags, one static user, plaintext auth on 143
# and implicit TLS (self-signed) on 993, and ManageSieve on 4190. It advertises CONDSTORE, QRESYNC, IDLE, UIDPLUS and MOVE;
# the tests turn MOVE off on the client side to exercise iCloud's COPY + EXPUNGE path.
#
#   scripts/imap-test/run.sh            # build if needed, start on 127.0.0.1:14143 / :14993 / :14190
#   scripts/imap-test/run.sh stop
FROM debian:12
RUN apt-get update \
 && apt-get install -y --no-install-recommends dovecot-imapd dovecot-managesieved ssl-cert \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 vmail
COPY dovecot.conf /etc/dovecot/dovecot.conf
EXPOSE 143 993 4190
CMD ["dovecot", "-F"]
