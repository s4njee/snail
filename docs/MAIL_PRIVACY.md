# Mail privacy and security

## Remote content and links

Mail still follows your remote-content preference. Even when you allow loading, Snail removes
known tracking-pixel URLs and remote images explicitly sized at two pixels or less in both
dimensions (including an explicitly zero dimension). The reading pane shows the number of
trackers it removed. Ordinary blocked images are not counted as trackers.

Snail connects directly to permitted public hosts without cookies or a referrer. There is no
relay. If you enable remote content, the server can still see your IP address, and Snail cannot
identify every tracker.

Snail strips known tracking parameters from ordinary web links and reports how many were
removed. It preserves recognizable signed URLs and does not try to unwrap redirects. Hover
over an HTML or plain-text link to see where Snail would send you. If a link looks like an
address but points somewhere else, Snail still asks before opening it.

## Sender authentication

For received Gmail messages, Snail can show when Gmail reported a DMARC failure for a
recognized domain that the visible sender claims to use. It also shows the SPF and DKIM
results Gmail reported when available. Snail ignores authentication headers it cannot associate
with Gmail's inbound delivery trace. A local message file, mail from another provider, or the
absence of a warning does not establish the sender's identity.

## S/MIME

Open **S/MIME certificates** in the mail sidebar. Import a PKCS#12 (`.p12` or `.pfx`)
identity for signing and decrypting, or an X.509 certificate for a recipient. Check
recipient certificates against fingerprints from a source you trust. Imports stay in memory
until you clear them or quit Snail.

Snail checks incoming signatures against system trust roots and the message's From address.
It distinguishes an untrusted certificate from a bad signature or a mismatched sender. It
shows the protected message text but does not automatically fetch content inside it or expose
protected attachments. It does not save decrypted message text to the cache.

In compose, choose S/MIME and enable signing, encryption, or both. Encryption requires a
certificate for each recipient and a sender identity so the Sent copy can be opened later.
For Bcc, send separate encrypted copies to avoid disclosing blind recipients' certificates.

Snail does not have a separate app lock. Use your operating system's account or screen lock.
