# Security policy

## Report a vulnerability

Please don't describe a vulnerability in a public issue.

Use GitHub's private form: **[Report a vulnerability](https://github.com/s4njee/snail/security/advisories/new)**.
Only you and the maintainer can read the report. If the form isn't available, open an ordinary
issue that says you have a security report and nothing else. The maintainer will arrange a private
place to send it.

It helps to include:

- the Snail version or commit, and your operating system
- what an attacker needs, such as a message sent to you or control of a server you connect to
- the steps, or a sample message, feed or calendar file made for the purpose
- what the attacker gains

Leave out real mail, passwords and tokens.

## What to expect

Snail is maintained by one person. The aims are:

- a first reply within 7 days
- an assessment, and a plan if the report is confirmed, within 30 days
- a fix released before the details are published, with credit to you if you want it

If you hear nothing for 14 days, add a comment to the report. If a confirmed problem isn't fixed
within 90 days, you're free to publish.

## Supported versions

Fixes go to `main` and the newest release. Older previews don't receive them. The preview downloads
on GitHub don't update themselves, so watch the repository's
[releases](https://github.com/s4njee/snail/releases) for new versions.

## Threat model

Snail treats every message, attachment, feed, calendar file and server response as untrusted. It
trusts your operating system, your user account and the mail providers you choose. This section says
what each protection does and where it stops.

### HTML messages

**Protects against:** scripts, forms, frames and embedded objects in a message. The sanitizer removes
them and keeps a fixed list of tags, attributes and CSS properties. Snail draws the result itself
and has no browser engine or JavaScript. Links open only for `http`, `https` and `mailto`, and Snail
asks first when a link's text looks like one address and its target is another.

**Does not protect against:** a convincing lie. A message can still imitate a company in words and
layout. A bug in the sanitizer, the image decoders or the font decoder is also possible, and is
exactly the kind of report we want. **Open in browser** hands the sanitized message to your browser
with a policy that blocks scripts and remote content.

### PDF previews

A PDF is drawn by a separate, short-lived copy of Snail, so a damaged file ends that copy and not the app.
That copy still runs as you: it isn't a sandbox.

### Invitations

An answer to your invitation is applied only when the message comes from the address of that guest. The
From address of a message can be forged, so this stops mistakes and not a determined sender.

### Remote images and tracking

**Protects against:** a sender learning that you opened a message. Remote images and web fonts are
off by default. When you load them, for one message, one sender or all mail, Snail still skips known
trackers and tiny images. It sends no cookies or referrer, and refuses addresses on your own network.

**Does not protect against:** what any download reveals. Once you load remote content, the server
sees your IP address, the time and your language. There is no relay. Snail can't recognise every
tracker, and a link you click can still identify you.
See [Mail privacy and security](docs/MAIL_PRIVACY.md).

### Passwords and tokens

**Protects against:** credentials being read from Snail's own files. Passwords and sign-in tokens go
to macOS Keychain, Windows Credential Manager or the Linux Secret Service, not to the database or
settings files. On Linux without a Secret Service, you can choose a file encrypted with a passphrase
that you enter each session.

**Does not protect against:** other software running as you. Depending on the system, a program with
your user's access may be able to ask the keychain for the same secrets.

### Mail stored on your computer

**Not encrypted by Snail.** The database, search index and stored messages can be read by anyone who
can read your files, and Snail has no app lock or password of its own. Use full-disk encryption and
a screen lock. Attachments you open and messages you open in the browser are written to the system's
temporary folder, and Snail doesn't delete them.

### Connections

Mail, contacts and calendar accounts need an encrypted connection with a valid certificate. Snail
doesn't fall back to an unencrypted mail login. Feeds and subscribed pages may use plain HTTP when their
address does. Proton Bridge has its own certificate, which you choose yourself, and works only on the
same computer.

For a mail or CalDAV server with a private certificate, Snail shows the certificate and asks. It then
accepts that one certificate for that server and no other.

Mail, feeds and pictures can go through a SOCKS proxy that you choose. Whoever runs the proxy can see which
servers you use. Filters that run on the mail server are sent over the same encrypted sign-in as your mail.

TLS protects mail on its way to your provider. Your provider can still read it, unless the message
itself is encrypted.

### OpenPGP and S/MIME

Snail decrypts messages in memory and doesn't save the decrypted text to its store. A valid
signature shows which key signed a message. It doesn't show that the key belongs to the person you
have in mind, so check fingerprints. Subjects, senders, recipients and dates aren't encrypted.
Finding a key through WKD isn't proof of who owns it.

### Updates

Builds with the updater accept only a release feed signed with the project's Ed25519 key, and check
each download's hash before installing. The current GitHub previews don't include the updater, and
aren't signed by an identified publisher. `SHA256SUMS` detects a damaged download. It doesn't prove
who made it, because it is published in the same place.

### Out of scope

- malware or another person already using your account on the computer
- a mail, calendar or feed provider that is malicious or has been broken into, beyond what it can do
  to Snail itself
- problems in a dependency that don't affect Snail. Please report those to that project.
